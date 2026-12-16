"""
Isolated contract-only sanity test for the AN→ETH bridge (LOCAL DEVNET + SHELLNET).

No Rust binaries, no halo2 proving. Purely tvm-cli + GraphQL.

Purpose: prove the multisig deploy + USDC mint + initiateWithdrawal + emitted
WithdrawalInitiated event path works on the target cluster BEFORE running
the heavy Circuit 4 pipeline. If this test fails, the full orchestrator
cannot succeed either — this is the cheap fast-fail signal.

The driver reads `getTotalBridged(3)` before the burn and stops when the
inventory cannot cover the amount (the contract would otherwise hand the
ECC back without a burn event). In `local` mode the mint goes through
`mintAndSendBridged` (eccBridge 1.13.0), which books the amount as
bridged inventory for `DST_CHAIN_ID`, so a fresh network (zerostate
minted=0) can withdraw. In `shellnet` mode the mint is `mintAndSend`, which
adds no inventory: the withdrawal needs a deposit finalized for at least
`WITHDRAWAL_AMOUNT` first.

`initiateWithdrawal` refunds with 247 on a chain without a daily limit, and a
fresh network has none: `local` mode sets one for `DST_CHAIN_ID` with
`setBridgeToken`, in `shellnet` mode the owner must have set it.

Modes (env `MODE`, default `local`):
  local     - local devnet cluster, keys auto-materialized from
              `$ACKI_NACKI_ROOT/config/`
  shellnet  - run on the owner's machine with USDC_BRIDGE_KEY_PATH set to
              the private owner key file. The tracked keys are public fixtures
              for local networks only.

Env vars: same subset the full orchestrator honors —
  MODE (local|shellnet), PROVER_DIR, NETWORK, GRAPHQL_URL, WORK_DIR,
  USDC_BRIDGE_KEY_PATH, ACKI_NACKI_ROOT.
"""

import os
import sys
import time

_HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, _HERE)
os.environ["PATH"] = os.path.join(_HERE, "bin") + os.pathsep + os.environ.get("PATH", "")

from helper import common
from helper import bridge_e2e as be
from helper.bridge_e2e import (
    USDC_BRIDGE_ADDRESS, bridge_key_path,
    WITHDRAWAL_AMOUNT, USDC_TOKEN_ID,
    DST_CHAIN_ID, RECIPIENT_HEX,
    materialize_usdc_bridge_key_from_node_config,
    validate_usdc_bridge_key,
)
from helper.msig import deploy_multisig

# ── Mode-dependent configuration (mirrors full orchestrator) ────────────────
MODE = os.environ.get("MODE", "local").lower()
if MODE not in ("local", "shellnet"):
    raise SystemExit(f"MODE must be 'local' or 'shellnet', got {MODE!r}")
IS_SHELLNET = MODE == "shellnet"

if IS_SHELLNET:
    DEFAULT_NETWORK = "shellnet.ackinacki.org"
    DEFAULT_GRAPHQL = "https://shellnet.ackinacki.org/graphql"
    DEFAULT_WORK    = "work-shellnet"
    GQL_KWARGS = {"user_agent": "bridge-e2e-orchestrator-shellnet/1.0",
                  "timeout": 30}
    EVENT_INDEXER_TIMEOUT_S = 240
else:
    DEFAULT_NETWORK = "http://127.0.0.1:80"
    DEFAULT_GRAPHQL = "http://localhost/graphql"
    DEFAULT_WORK    = "work-local"
    GQL_KWARGS = {}
    EVENT_INDEXER_TIMEOUT_S = 180

PROVER_DIR  = os.environ.get("PROVER_DIR", os.path.dirname(_HERE))
WORK_DIR    = os.environ.get("WORK_DIR", os.path.join(PROVER_DIR, DEFAULT_WORK))
GRAPHQL_URL = os.environ.get("GRAPHQL_URL", DEFAULT_GRAPHQL)
USDC_BRIDGE_KEY_PATH_OVERRIDE = os.environ.get("USDC_BRIDGE_KEY_PATH")
# How long the bridge account may take to read as Active after the network
# is handed over (see the precheck below).
BRIDGE_READY_TIMEOUT_SECS = float(os.environ.get("BRIDGE_READY_TIMEOUT_SECS", "180"))
USDC_BRIDGE_KEY_PATH = bridge_key_path(IS_SHELLNET, USDC_BRIDGE_KEY_PATH_OVERRIDE)

MSIG_KEY_PATH = os.path.join(WORK_DIR, "msig_withdrawals_e2e.keys.json")

# What `local` mode registers for `DST_CHAIN_ID`. WithdrawalInitiated does not
# carry the EVM token, so any listed one serves: Sepolia USDC.
LOCAL_EVM_USDC = 0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238
LOCAL_DAILY_LIMIT = 10_000_000_000
LIMIT_READBACK_TIMEOUT_S = 60

tracer: be.Tracer
gql: be.GqlClient


def set_withdrawal_limit() -> None:
    """Give `DST_CHAIN_ID` a USDC daily limit and wait until the bridge reads it."""
    tracer.log_phase(f"Setting the withdrawal limit for chain {DST_CHAIN_ID}")
    result = common.call_contract(
        USDC_BRIDGE_ADDRESS, be.USDC_BRIDGE_ABI, USDC_BRIDGE_KEY_PATH, "setBridgeToken",
        {"chainId": str(DST_CHAIN_ID), "evmToken": str(LOCAL_EVM_USDC),
         "tokenId": USDC_TOKEN_ID, "maxTvl": str(LOCAL_DAILY_LIMIT),
         "dailyLimit": str(LOCAL_DAILY_LIMIT), "depositsEnabled": False},
        True,
    )
    if not isinstance(result, dict) or not common.is_ok(result):
        raise RuntimeError(f"USDCBridge.setBridgeToken({DST_CHAIN_ID}) failed: {result!r}")
    # A getter can answer from state older than the call just sent.
    deadline = time.time() + LIMIT_READBACK_TIMEOUT_S
    while True:
        window = common.run_getter(
            USDC_BRIDGE_ADDRESS, be.USDC_BRIDGE_ABI, "getWithdrawalWindow",
            {"chainId": str(DST_CHAIN_ID), "tokenId": USDC_TOKEN_ID},
        )
        if isinstance(window, dict) and window.get("dailyLimit") == str(LOCAL_DAILY_LIMIT):
            tracer.log(f"  dailyLimit={LOCAL_DAILY_LIMIT}")
            return
        if time.time() > deadline:
            raise RuntimeError(f"getWithdrawalWindow({DST_CHAIN_ID}) still reads {window!r} "
                               f"{LIMIT_READBACK_TIMEOUT_S} s after setBridgeToken")
        time.sleep(2)


def wait_for_withdrawal_event(baseline_ids: set, timeout_s: int) -> dict | None:
    """Poll USDCBridge ExtOut messages until a new WithdrawalInitiated event
    surfaces. Returns the raw GQL node dict on success, None on timeout."""
    tracer.log_phase("Waiting for emitted WithdrawalInitiated event")
    deadline = time.time() + timeout_s
    last_count = -1
    while time.time() < deadline:
        nodes = gql.fetch_bridge_extouts(limit=500)
        matched = [
            n for n in nodes
            if n.get("dst") == be.WITHDRAWAL_EVENT_DST
            and n.get("id") not in baseline_ids
        ]
        if len(matched) != last_count:
            tracer.log(f"  matched={len(matched)} new event(s)")
            last_count = len(matched)
        if matched:
            matched.sort(key=lambda n: n.get("created_at") or 0)
            return matched[-1]
        time.sleep(2)
    return None


# ── Driver ──────────────────────────────────────────────────────────────────

def prepare_withdrawal():
    global tracer, gql
    tracer = be.Tracer()
    gql = be.GqlClient(GRAPHQL_URL, **GQL_KWARGS)
    os.makedirs(WORK_DIR, exist_ok=True)

    network = os.getenv("NETWORK", DEFAULT_NETWORK)
    os.environ["NETWORK"] = network
    common.NETWORK = network
    common.set_config({"async_call": "false"})
    common.setup()
    time.sleep(1)

    tracer.log_phase(f"Prechecks ({MODE})")
    tracer.log(f"  NETWORK:     {network}")
    tracer.log(f"  PROVER_DIR:  {PROVER_DIR}")
    tracer.log(f"  GRAPHQL_URL: {GRAPHQL_URL}")
    tracer.log(f"  WORK_DIR:    {WORK_DIR}")
    tracer.log(f"  USDC_BRIDGE_KEY_PATH: {USDC_BRIDGE_KEY_PATH}")
    # A local network hands over as soon as blocks finalize and one external
    # message lands; the API node behind the endpoint can still be catching
    # up on account state for a while after that (nodes restart during
    # start-up), so the bridge is waited for, not asserted once.
    if not common.wait_account_status(USDC_BRIDGE_ADDRESS, "Active",
                                      timeout=BRIDGE_READY_TIMEOUT_SECS):
        raise SystemExit(f"USDCBridge not active at {USDC_BRIDGE_ADDRESS} "
                         f"after {BRIDGE_READY_TIMEOUT_SECS:.0f} s")
    tracer.log(f"  USDCBridge active at {USDC_BRIDGE_ADDRESS}")

    # The BK set: the daemons build it from GraphQL themselves, and the
    # isolated test does not run daemons, so nothing is materialized here.
    if not IS_SHELLNET and USDC_BRIDGE_KEY_PATH_OVERRIDE is None:
        tracer.log_phase("Materializing USDCBridge.keys.json from local cluster config")
        materialize_usdc_bridge_key_from_node_config(tracer, PROVER_DIR, USDC_BRIDGE_KEY_PATH)

    tracer.log_phase("Validating USDCBridge owner key against on-chain getOwnerPubkey")
    validate_usdc_bridge_key(tracer, USDC_BRIDGE_KEY_PATH,
                             overridden=USDC_BRIDGE_KEY_PATH_OVERRIDE is not None)

    if not IS_SHELLNET:
        set_withdrawal_limit()

    baseline = gql.fetch_bridge_extouts(limit=500)
    baseline_ids = {n["id"] for n in baseline}
    tracer.log(f"  baseline ExtOut messages from USDCBridge: {len(baseline_ids)}")

    msig_address, msig_abi = deploy_multisig(
        tracer, gql,
        work_dir=WORK_DIR, msig_key_path=MSIG_KEY_PATH,
        usdc_bridge_key_path=USDC_BRIDGE_KEY_PATH,
        is_shellnet=IS_SHELLNET, verbose_faucet=True,
        mint_bridged=not IS_SHELLNET,
    )

    return msig_address, msig_abi, baseline_ids


def main():
    try:
        msig_address, msig_abi, baseline_ids = prepare_withdrawal()
    except (Exception, SystemExit) as error:
        if not IS_SHELLNET:
            raise
        # The coordinated shellnet launchers may stop the waiting relayer
        # only when we know we have not tried to burn.
        print(f"Withdrawal preparation failed: {error}", file=sys.stderr)
        raise SystemExit(78) from error

    tracer.log_phase("Dispatching initiateWithdrawal")
    tracer.log(f"  dstChainId={DST_CHAIN_ID}, recipient=0x{RECIPIENT_HEX}, "
               f"amount={WITHDRAWAL_AMOUNT}, tokenId={USDC_TOKEN_ID}")
    call_result = be.call_initiate_withdrawal(
        msig_address, msig_abi, MSIG_KEY_PATH, DST_CHAIN_ID, RECIPIENT_HEX
    )
    if not common.is_ok(call_result):
        tracer.log(f"  call result (may still emit asynchronously): {call_result}")

    event = wait_for_withdrawal_event(baseline_ids, EVENT_INDEXER_TIMEOUT_S)
    if event is None:
        tracer.log_phase("FAIL")
        tracer.log("  No WithdrawalInitiated event observed within "
                   f"{EVENT_INDEXER_TIMEOUT_S}s")
        sys.exit(1)

    tracer.log_phase("PASS — WithdrawalInitiated event observed")
    tracer.log(f"  message id:              {event['id']}")
    tracer.log(f"  src_transaction.block_id (== Block.hash): {event['block_id']}")
    tracer.log(f"  src_dapp_id:             {event.get('src_dapp_id')}")
    tracer.log(f"  dst:                     {event['dst']}")


if __name__ == "__main__":
    main()
