"""
Shared scaffolding for the Acki Nacki → Ethereum bridge Circuit 4 (event)
proving E2E orchestrators.
"""

import json
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.request

from helper import common

# `python/` directory (this file lives at python/helper/bridge_e2e.py).
_PY_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# ── Addresses ─────────────────────────────────────────────────────────────────
# tvm-cli v3 requires `<dapp_id>::<account_id>` for CLI args / `account` queries.
# ABI payload `address` fields (e.g. `dest`) still take legacy `0:<acc_id>`.
USDC_BRIDGE_ADDRESS_LEGACY = "0:1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c"
EXCHANGE_ACCOUNT_ID = "1a" * 32
EXCHANGE_DAPP_ID = "0" * 64
EXCHANGE_ADDRESS = f"{EXCHANGE_DAPP_ID}::{EXCHANGE_ACCOUNT_ID}"
GIVER_ADDRESS_LEGACY       = "0:1111111111111111111111111111111111111111111111111111111111111111"

USDC_BRIDGE_ADDRESS = common.to_dapp_address(USDC_BRIDGE_ADDRESS_LEGACY)
GIVER_ADDRESS       = common.to_dapp_address(GIVER_ADDRESS_LEGACY)

USDC_BRIDGE_DAPP_ID, USDC_BRIDGE_ACCOUNT_ID = USDC_BRIDGE_ADDRESS.split("::", 1)

# ── ABIs / TVCs (bundled under python/contracts/) ─────────────────────────────
CONTRACTS_DIR    = os.path.join(_PY_DIR, "contracts")
EXCHANGE_ABI = os.path.join(CONTRACTS_DIR, "Exchange.abi.json")
EXCHANGE_KEYS = os.path.join(CONTRACTS_DIR, "Exchange.keys.json")
EXCHANGE_KEYS_SHELLNET = os.path.join(CONTRACTS_DIR, "Exchange.shellnet.keys.json")
USDC_BRIDGE_ABI  = os.path.join(CONTRACTS_DIR, "USDCBridge.abi.json")
USDC_BRIDGE_KEYS = os.path.join(CONTRACTS_DIR, "USDCBridge.keys.json")
GIVER_ABI        = os.path.join(CONTRACTS_DIR, "GiverV3.abi.json")
GIVER_KEY_PATH   = os.path.join(CONTRACTS_DIR, "GiverV3.keys.json")
MSIG_ABI         = os.path.join(CONTRACTS_DIR, "UpdateCustodianMultisigWallet.abi.json")
MSIG_TVC_STEM    = os.path.join(CONTRACTS_DIR, "UpdateCustodianMultisigWallet")

# Both tracked key files are public local-network fixtures.
USDC_BRIDGE_KEYS_SHELLNET = os.path.join(CONTRACTS_DIR, "USDCBridge.shellnet.keys.json")
# Local devnet setup can replace the files. Reject copies of either published
# key even after that happens.
PUBLIC_BRIDGE_KEYS = {
    "6d035eea4793ef1ea3892114b768c6c5fed21f8727610ac9933c876ead9dd256",
    "3deb27eeaaad4d49e466009c417936fcbfd8f9f969eac3386260edd123a20042",
}


def bridge_key_path(is_shellnet, override):
    if not is_shellnet:
        return override or USDC_BRIDGE_KEYS
    fixtures = {os.path.realpath(path) for path in (USDC_BRIDGE_KEYS, USDC_BRIDGE_KEYS_SHELLNET)}
    if not override or os.path.realpath(override) in fixtures:
        raise SystemExit(
            "On shellnet set USDC_BRIDGE_KEY_PATH to a private key file on the owner's machine. "
            "The tracked bridge keys are public local-network fixtures."
        )
    try:
        with open(override) as key_file:
            key = json.load(key_file)
        if not isinstance(key, dict) or not all(
            isinstance(key.get(field), str) and re.fullmatch(r"[a-fA-F0-9]{64}", key[field])
            for field in ("public", "secret")
        ):
            raise ValueError("expected a TVM key pair")
        if key["public"].lower() in PUBLIC_BRIDGE_KEYS:
            raise SystemExit("USDC_BRIDGE_KEY_PATH contains a public local-network fixture")
        for path in fixtures:
            with open(path) as fixture:
                if json.load(fixture)["public"].lower() == key["public"].lower():
                    raise SystemExit("USDC_BRIDGE_KEY_PATH contains a public local-network fixture")
    except (OSError, ValueError, KeyError) as error:
        raise SystemExit(f"Cannot use USDC_BRIDGE_KEY_PATH: {error}") from None
    return override


# ── Withdrawal parameters ─────────────────────────────────────────────────────
WITHDRAWAL_AMOUNT  = 1_000_000
# Two ECC currencies are in play:
#   - ECC[2] Shell  → giver→multisig fund tx; bootstraps vmshell (gas).
#   - ECC[3] USDC   → the only token USDCBridge.initiateWithdrawal accepts.
ECC_ID_FOR_BURN    = 2   # Shell — gas bootstrap (giver has it at genesis)
USDC_TOKEN_ID      = 3   # ECC[3] — token attached to initiateWithdrawal
DST_CHAIN_ID       = int(os.environ.get("DST_CHAIN_ID", "11155111"), 0)
RECIPIENT_HEX      = "742d35cc6634c0532925a3b844bc454e4438f44e"

# External-address dst for the WithdrawalInitiated event:
#   makeAddrExtern(WithdrawalInitiatedEmit=618=0x26a, bitCntAddress=256)
WITHDRAWAL_EVENT_DST = ":000000000000000000000000000000000000000000000000000000000000026a"

# ── History-window math constants ─────────────────────────────────────────────
W           = 128   #HISTORY_PROOF_WINDOW_SIZE
P           = 4     #THINNING_FACTOR_P
MAX_LAYERS  = 10


# ── Tracing ───────────────────────────────────────────────────────────────────

class Tracer:
    """Monotonic-elapsed log prefix carrier. Each orchestrator instantiates one
    at top of `main()` so the T+ counter zeroes at the start of the run."""

    def __init__(self):
        self._t0 = time.time()

    def t_prefix(self) -> str:
        elapsed = int(time.time() - self._t0)
        m, s = divmod(elapsed, 60)
        return f"[T+{m:02d}:{s:02d}]"

    def log_phase(self, msg: str):
        print(f"\n{self.t_prefix()} === {msg} ===", flush=True)

    def log(self, msg: str):
        print(f"{self.t_prefix()} {msg}", flush=True)


# ── GraphQL client ────────────────────────────────────────────────────────────

class GqlClient:
    """Configured GraphQL caller. Shellnet's reverse proxy 403s the default
    Python User-Agent — pass a custom UA. Bump `timeout` for the public
    endpoint (over the wire) vs local devnet."""

    def __init__(self, url: str, user_agent: str = "bridge-e2e-orchestrator/1.0",
                 timeout: int = 15):
        self.url = url
        self.user_agent = user_agent
        self.timeout = timeout

    def _gql(self, query: str):
        req = urllib.request.Request(
            self.url,
            data=json.dumps({"query": query}).encode(),
            headers={"Content-Type": "application/json", "User-Agent": self.user_agent},
        )
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            return json.loads(resp.read().decode())

    def fetch_bridge_extouts(self, limit: int = 500):
        """Fetch recent ExtOut messages from USDCBridge with all fields needed
        for downstream Circuit 4 witness construction in one round-trip.

        v3 GQL schema: `blockchain.account(account_id:, dapp_id:)` (the old
        `account(address:)` form was removed)."""
        q = f'''{{
          blockchain {{
            account(account_id: "{USDC_BRIDGE_ACCOUNT_ID}", dapp_id: "{USDC_BRIDGE_DAPP_ID}") {{
              messages(msg_type: [ExtOut], last: {limit}) {{
                edges {{ node {{
                  id boc body src dst created_at
                  block_id src_dapp_id
                  src_transaction {{ id block_id }}
                }} }}
              }}
            }}
          }}
        }}'''
        data = self._gql(q)
        edges = (data.get("data") or {}).get("blockchain", {}).get("account", {}) \
            .get("messages", {}).get("edges", []) or []
        nodes = []
        for e in edges:
            n = e["node"]
            # Message.block_id is null on ExtOut in this schema; fall back to
            # the owning transaction's block_id, which is populated.
            if not n.get("block_id"):
                tx = n.get("src_transaction") or {}
                tx_block_id = tx.get("block_id") if isinstance(tx, dict) else None
                if tx_block_id:
                    n["block_id"] = tx_block_id
            nodes.append(n)
        return nodes

    def fetch_account_dapp_id(self, account_id: str, dapp_id: str) -> str:
        """v3 GQL takes split account_id / dapp_id; returns the on-chain
        dapp_id (often the same as the input for zerostate-deployed
        contracts, but surfaced for parity with the exporter's
        expectations)."""
        q = f'''{{ blockchain {{
            account(account_id: "{account_id}", dapp_id: "{dapp_id}") {{
                info {{ dapp_id }}
            }}
        }} }}'''
        data = self._gql(q)
        info = (data.get("data") or {}).get("blockchain", {}).get("account", {}).get("info") or {}
        resolved = info.get("dapp_id") or ""
        if not isinstance(resolved, str) or (resolved and not re.fullmatch(r"[a-fA-F0-9]{64}", resolved)):
            raise RuntimeError("GraphQL returned an invalid account dapp_id")
        return resolved

    def find_block_by_hash(self, block_hash: str):
        """Resolve a block via direct `block(hash:)` lookup.

        Note: what `Message.src_transaction.block_id` actually returns is
        the block's `hash` field (BOC hash), NOT its consensus `block_id`.
        The block's real `block_id` and `envelope_hash` come from this
        lookup."""
        q = f'''{{
          blockchain {{
            block(hash: "{block_hash}") {{
              hash block_id seq_no height envelope_hash key_block
            }}
          }}
        }}'''
        data = self._gql(q)
        return (data.get("data") or {}).get("blockchain", {}).get("block")

    def fetch_latest_block_seq_no(self) -> int:
        q = '{ blockchain { blocks(last: 1) { edges { node { seq_no } } } } }'
        try:
            data = self._gql(q)
            edges = data["data"]["blockchain"]["blocks"]["edges"]
            return int(edges[-1]["node"]["seq_no"])
        except Exception:
            return -1


# ── tvm-cli body encoding ─────────────────────────────────────────────────────

def encode_initiate_withdrawal_body(dst_chain_id: int, recipient_hex: str) -> str:
    params = json.dumps({
        "dstChainId": str(dst_chain_id),
        "recipient":  recipient_hex,
    })
    cmd = (f"{common.TVM_CLI} -j body --abi {USDC_BRIDGE_ABI} "
           f"initiateWithdrawal '{params}'")
    out = subprocess.check_output(cmd, shell=True, stderr=subprocess.STDOUT).decode().strip()
    return json.loads(out)["Message"]


def require_bridged_headroom(amount: int, chain_id: int = DST_CHAIN_ID) -> None:
    """Refuse before sending ECC when the destination chain has no inventory."""
    limits = common.run_getter(
        USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, "getDepositLimits", {"chainId": str(chain_id)},
    )
    try:
        outstanding = int(limits["outstanding"])
    except (KeyError, TypeError, ValueError) as error:
        raise RuntimeError(f"getDepositLimits({chain_id}) failed: {limits!r}") from error
    if amount > outstanding:
        raise RuntimeError(f"getDepositLimits({chain_id}): outstanding={outstanding}; finalize a deposit on this chain before withdrawing {amount}")
    window = common.run_getter(
        USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, "getWithdrawalWindow",
        {"chainId": str(chain_id), "tokenId": USDC_TOKEN_ID},
    )
    try:
        daily_limit, used = int(window["dailyLimit"]), int(window["used"])
    except (KeyError, TypeError, ValueError) as error:
        raise RuntimeError(f"getWithdrawalWindow({chain_id}) failed: {window!r}") from error
    if amount > daily_limit or used > daily_limit - amount:
        raise RuntimeError(
            f"getWithdrawalWindow({chain_id}): dailyLimit={daily_limit}, used={used}; "
            f"initiateWithdrawal of {amount} would be refunded with 247 (ERR_DAILY_LIMIT) "
            "until the rolling 24-hour window has room."
        )
    raw = common.run_getter(
        USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, "getTotalBridged",
        {"tokenId": USDC_TOKEN_ID},
    )
    if not isinstance(raw, dict) or "minted" not in raw or "burned" not in raw:
        raise RuntimeError(
            f"USDCBridge.getTotalBridged({USDC_TOKEN_ID}) returned unexpected payload: {raw!r}"
        )
    minted = int(str(raw["minted"]))
    burned = int(str(raw["burned"]))
    if burned > minted or amount > minted - burned:
        raise RuntimeError(
            f"USDCBridge.getTotalBridged({USDC_TOKEN_ID}) minted={minted} burned={burned}; "
            f"initiateWithdrawal of {amount} µUSDC would refuse with 233 "
            "(ERR_BURN_EXCEEDS_BRIDGED). mintAndSend does not add bridged inventory; "
            "a prior finalizeDeposit must cover the amount."
        )


def require_evm_bridge(chain_id: int = DST_CHAIN_ID) -> int:
    """Refuse before sending ECC when no EVM bridge is bound to the chain."""
    raw = common.run_getter(
        USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, "getEvmBridge", {"dstChainId": str(chain_id)},
    )
    try:
        bridge = int(str(raw["value0"]), 0)
    except (KeyError, TypeError, ValueError) as error:
        raise RuntimeError(f"getEvmBridge({chain_id}) failed: {raw!r}") from error
    if bridge == 0:
        raise RuntimeError(
            f"getEvmBridge({chain_id}) is unset; initiateWithdrawal would refund with 239 "
            "(ERR_NO_EVM_BRIDGE). The owner sets it with setEvmBridge."
        )
    return bridge


def withdrawal_params(dst_chain_id: int, recipient_hex: str, expected_bridge: str | None = None):
    require_bridged_headroom(WITHDRAWAL_AMOUNT, dst_chain_id)
    bridge = require_evm_bridge(dst_chain_id)
    if expected_bridge is not None and (
        not re.fullmatch(r"(?:0[xX])?[a-fA-F0-9]{40}", expected_bridge)
        or int(expected_bridge, 16) != bridge
    ):
        raise RuntimeError(f"BRIDGE_ADDRESS does not match getEvmBridge({dst_chain_id}) = 0x{bridge:040x}")
    payload = encode_initiate_withdrawal_body(dst_chain_id, recipient_hex)
    return {
        "dest":    USDC_BRIDGE_ADDRESS_LEGACY,   # ABI `address` field — legacy form
        "value":   "1000000000",
        "cc":      {str(USDC_TOKEN_ID): str(WITHDRAWAL_AMOUNT)},   # ECC[3] USDC required by USDCBridge
        "bounce":  True,
        "flags":   1,
        "payload": payload,
    }


def call_initiate_withdrawal(msig_address: str, msig_abi: str, msig_key_path: str,
                             dst_chain_id: int, recipient_hex: str):
    params = withdrawal_params(dst_chain_id, recipient_hex)
    return common.call_contract(
        msig_address, msig_abi, msig_key_path,
        "sendTransaction", params, True,
    )


# ── Pipeline stages ───────────────────────────────────────────────────────────

def capture_event_metadata(tracer: Tracer, gql: GqlClient,
                           baseline_msg_ids: set,
                           event_indexer_timeout_s: int) -> dict:
    """Wait for a newly-emitted WithdrawalInitiated event to surface, then
    resolve its block via GQL. Returns the merged metadata dict consumed by
    `bridge-event-private-witness-export`."""
    tracer.log_phase("Waiting for emitted WithdrawalInitiated event")
    deadline = time.time() + event_indexer_timeout_s
    target = None
    last_log = -1
    while time.time() < deadline:
        nodes = gql.fetch_bridge_extouts(limit=500)
        matched = [
            n for n in nodes
            if n.get("dst") == WITHDRAWAL_EVENT_DST
            and n.get("id") not in baseline_msg_ids
        ]
        if len(matched) != last_log:
            tracer.log(f"  matched={len(matched)} new event(s)")
            last_log = len(matched)
        if matched:
            matched.sort(key=lambda n: n.get("created_at") or 0)
            target = matched[-1]
            break
        time.sleep(2)

    if target is None:
        raise RuntimeError("did not observe a WithdrawalInitiated event within "
                           f"{event_indexer_timeout_s}s")

    tracer.log(f"  event message id:    {target['id']}")
    tracer.log(f"  src_transaction.block_id (== Block.hash): {target['block_id']}")
    tracer.log(f"  src_dapp_id:         {target.get('src_dapp_id')}")

    # `target['block_id']` is actually the block's `hash` field — use it for
    # the direct `block(hash:)` lookup to obtain the real consensus block_id
    # and envelope_hash.
    block = gql.find_block_by_hash(target["block_id"])
    if block is None:
        raise RuntimeError(f"block(hash:{target['block_id']}) returned null")
    tracer.log(f"  block seq_no={block['seq_no']} height={block['height']} "
               f"key_block={block['key_block']}")

    # Pull USDCBridge's own dapp_id. Workchain root has empty dapp_id —
    # pad to 32 zero bytes which is what the exporter's hex parser accepts.
    account_dapp_id_hex = gql.fetch_account_dapp_id(USDC_BRIDGE_ACCOUNT_ID, USDC_BRIDGE_DAPP_ID)
    if not account_dapp_id_hex:
        account_dapp_id_hex = "0" * 64
    tracer.log(f"  account_dapp_id:  {account_dapp_id_hex}")

    account_id_hex = USDC_BRIDGE_ACCOUNT_ID
    assert len(account_id_hex) == 64

    return {
        "event_boc_b64":   target["boc"],
        "block_id":        block["block_id"],   # consensus block_id from block lookup
        "block_hash":      block["hash"],
        "block_seq_no":    int(block["seq_no"]),
        "block_height":    int(block["height"]),
        "envelope_hash":   block["envelope_hash"],
        "account_dapp_id": account_dapp_id_hex,
        "account_id":      account_id_hex,
        "message_id":      target["id"],
    }


def wait_for_verifier_state(tracer: Tracer, gql: GqlClient, prover_dir: str,
                            min_seq_no: int, timeout_s: int) -> int:
    """Block until the verifier daemon has ingested at least up to
    `min_seq_no` (i.e. its state file reports
    `stored_last_seen_block_seq_no >= min_seq_no`)."""
    state_path = os.path.join(prover_dir, "state", "verifier_state.json")
    tracer.log_phase(f"Waiting for verifier state to reach seq_no >= {min_seq_no}")
    tracer.log(f"  state file: {state_path}")
    deadline = time.time() + timeout_s
    last_log_seq = -1
    while time.time() < deadline:
        try:
            with open(state_path) as f:
                state = json.load(f)
            current = int(state.get("stored_last_seen_block_seq_no", 0))
            if current != last_log_seq:
                latest = gql.fetch_latest_block_seq_no()
                tracer.log(f"  verifier at seq_no={current}, chain at seq_no={latest}")
                last_log_seq = current
            if current >= min_seq_no:
                tracer.log(f"  verifier reached seq_no={current} (>= {min_seq_no})")
                return current
        except FileNotFoundError:
            tracer.log("  state file not present yet — daemon may still be starting")
        except json.JSONDecodeError:
            # Mid-write race — try again next tick.
            pass
        time.sleep(5)
    raise TimeoutError(
        f"verifier state did not reach seq_no {min_seq_no} within "
        f"{timeout_s}s — is bridge-verifier-daemon running?"
    )


def run_rust_bin(tracer: Tracer, prover_dir: str, name: str, args: list,
                 timeout_s: int, parse_last_json: bool = True):
    """Invoke a release Rust binary, log its progress, return either the
    parsed last-non-empty-line JSON summary (default) or the raw stdout."""
    bin_path = os.path.join(prover_dir, "target", "release", name)
    if not os.path.isfile(bin_path):
        raise FileNotFoundError(
            f"{bin_path} not found — did you `cargo build --release -p {name}` "
            f"in {prover_dir}?"
        )
    cmd = [bin_path] + args
    tracer.log(f"  $ {' '.join(cmd)}")
    proc = subprocess.run(
        cmd, capture_output=True, text=True, timeout=timeout_s,
        cwd=prover_dir,
    )
    if proc.returncode != 0:
        # Stderr carries tracing output; stdout would normally have the JSON.
        print(proc.stderr, file=sys.stderr)
        raise RuntimeError(f"{name} exited with code {proc.returncode}")

    if not parse_last_json:
        return proc.stdout

    last_non_empty = next(
        (ln for ln in reversed(proc.stdout.splitlines()) if ln.strip()),
        None,
    )
    if not last_non_empty:
        raise RuntimeError(f"{name} produced no stdout")
    try:
        return json.loads(last_non_empty)
    except json.JSONDecodeError as e:
        raise RuntimeError(
            f"{name} last stdout line is not valid JSON: {last_non_empty[:200]!r} "
            f"({e})"
        )


def wait_for_daemon_result(tracer: Tracer, prover_dir: str, seq_no: int,
                           timeout_s: int) -> dict:
    """Wait for `proofs/proof_event_NNNNNN.result.json` to appear in
    `prover_dir` and parse it."""
    path = os.path.join(prover_dir, "proofs", f"proof_event_{seq_no:06d}.result.json")
    tracer.log_phase("Waiting for verifier daemon's result file")
    tracer.log(f"  path: {path}")
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        if os.path.exists(path):
            try:
                with open(path) as f:
                    return json.load(f)
            except json.JSONDecodeError:
                # Mid-write race; the daemon writes the file in one go but
                # be defensive — retry on next tick.
                pass
        time.sleep(0.5)
    raise TimeoutError(
        f"daemon result file did not appear within {timeout_s}s: {path}"
    )


def run_event_proving_steps(tracer: Tracer, prover_dir: str, work_dir: str,
                            gql_endpoint: str, meta: dict,
                            rust_bin_timeout_s: int,
                            daemon_result_timeout_s: int,
                            seq_no: int = 0) -> dict:
    """Steps 5–9 of the pipeline: export partial witness → build full witness
    → produce Circuit 4 proof → wait for daemon verdict. Returns the parsed
    daemon result JSON.

    Identical between local & shellnet drivers (only the timeouts and
    `gql_endpoint` differ)."""
    work_event_dir = os.path.join(work_dir, f"event_{seq_no:06d}")
    os.makedirs(work_event_dir, exist_ok=True)
    partial_path = os.path.join(work_event_dir, "partial.json")
    witness_path = os.path.join(work_event_dir, "witness.json")
    proofs_dir   = os.path.join(prover_dir, "proofs")
    tracer.log(f"  work dir:    {work_event_dir}")
    tracer.log(f"  proofs dir:  {proofs_dir}")

    tracer.log_phase("Step 5: bridge-event-private-witness-export")
    run_rust_bin(
        tracer, prover_dir,
        "bridge-event-private-witness-export",
        [
            "--event-boc-b64",   meta["event_boc_b64"],
            "--block-id",        meta["block_id"],
            "--block-seq-no",    str(meta["block_seq_no"]),
            "--account-dapp-id", meta["account_dapp_id"],
            "--account-id",      meta["account_id"],
            "--envelope-hash",   meta["envelope_hash"],
            "--out",             partial_path,
        ],
        timeout_s=rust_bin_timeout_s,
        parse_last_json=False,  # this binary writes only a file + tracing
    )
    assert os.path.isfile(partial_path), f"exporter did not produce {partial_path}"
    tracer.log(f"  wrote {partial_path}")

    tracer.log_phase("Step 6: bridge-event-witness-builder")
    wb_summary = run_rust_bin(
        tracer, prover_dir,
        "bridge-event-witness-builder",
        [
            "--partial-witness", partial_path,
            "--out",             witness_path,
            "--state",           os.path.join(prover_dir, "state/verifier_state.json"),
            "--gql-endpoint",    gql_endpoint,
            "--layer-idx",       "0",
        ],
        timeout_s=rust_bin_timeout_s,
    )
    tracer.log(f"  summary: {json.dumps(wb_summary, indent=2)}")
    assert os.path.isfile(witness_path), f"witness-builder did not produce {witness_path}"

    tracer.log_phase(f"Step 7: bridge-event-halo2-prover (seq_no={seq_no})")
    ep_summary = run_rust_bin(
        tracer, prover_dir,
        "bridge-event-halo2-prover",
        [
            "--fixture",  witness_path,
            "--out-dir",  proofs_dir,
            "--seq-no",   str(seq_no),
        ],
        timeout_s=rust_bin_timeout_s,
    )
    tracer.log(f"  summary: schema={ep_summary.get('schema_version')}, "
               f"self_verified={ep_summary.get('self_verified')}, "
               f"proof_file={ep_summary.get('proof_file')}")
    if not ep_summary.get("self_verified"):
        tracer.log("  WARNING: prover-side self-verify FAILED — daemon will reject too")

    result = wait_for_daemon_result(tracer, prover_dir, seq_no, daemon_result_timeout_s)
    return {
        "work_event_dir": work_event_dir,
        "proofs_dir":     proofs_dir,
        "seq_no":         seq_no,
        "result":         result,
    }


def compute_target_seq(event_seq: int) -> tuple[int, int, int]:
    """Returns `(key_block_seq, thinned_kb_seq, target_seq)` derived from the
    event's block seq_no.

    The L1 key block at seq_no `H` summarises blocks `[H-W, H-1]`. With
    thinning, the verifier persists L1 roots only at (W*P)-aligned key blocks
    — `target_seq = thinned_kb_seq` is what the verifier daemon must reach
    before Circuit 4 can prove."""
    key_block_seq  = ((event_seq // W) + 1) * W
    thinned_kb_seq = ((event_seq // (W * P)) + 1) * (W * P)
    return key_block_seq, thinned_kb_seq, thinned_kb_seq


# ── USDCBridge owner-key materialization & validation ────────────────────────

def materialize_usdc_bridge_key_from_node_config(tracer: Tracer, prover_dir: str,
                                                 usdc_bridge_key_path: str):
    """Copy `USDCBridge.keys.json` out of the local acki-nacki checkout into
    the bundled path. The local devnet's owner key isn't stable across
    `make run`s. Skipped when the caller pinned `USDC_BRIDGE_KEY_PATH`
    (shellnet path).
    """
    acki_nacki_root = os.environ.get(
        "ACKI_NACKI_ROOT",
        os.path.abspath(os.path.join(prover_dir, "..", "acki-nacki")),
    )
    src = os.path.join(acki_nacki_root, "config", "USDCBridge.keys.json")
    if not os.path.isfile(src):
        raise FileNotFoundError(
            f"USDCBridge owner key missing at {src}; the local cluster's "
            f"acki-nacki checkout was expected at {acki_nacki_root} "
            "(override with ACKI_NACKI_ROOT, or pin USDC_BRIDGE_KEY_PATH)"
        )
    if os.path.realpath(src) == os.path.realpath(usdc_bridge_key_path):
        tracer.log(f"  USDCBridge key already points at {src} — skip copy")
        return
    shutil.copyfile(src, usdc_bridge_key_path)
    tracer.log(f"  copied {src}")
    tracer.log(f"       → {usdc_bridge_key_path}")


def validate_usdc_bridge_key(tracer: Tracer, usdc_bridge_key_path: str, *,
                             overridden: bool):
    """Cross-check the local USDCBridge keypair against the on-chain owner
    pubkey via `USDCBridge.getOwnerPubkey()`. Failure here would otherwise
    surface much later as an opaque 120s timeout waiting for the ECC[3]
    credit, with `exit_code 209` only visible in node logs.
    """
    try:
        with open(usdc_bridge_key_path) as f:
            local_pub_hex = json.load(f)["public"].lower()
    except (OSError, KeyError, json.JSONDecodeError) as e:
        raise RuntimeError(
            f"cannot read local USDCBridge key at {usdc_bridge_key_path}: {e}"
        ) from e

    raw = common.run_getter(USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, "getOwnerPubkey")
    if not isinstance(raw, dict) or "value0" not in raw:
        raise RuntimeError(
            f"USDCBridge.getOwnerPubkey returned unexpected payload: {raw!r}"
        )
    on_chain_pub_int = int(str(raw["value0"]), 0)
    on_chain_pub_hex = f"{on_chain_pub_int:064x}"

    if on_chain_pub_hex != local_pub_hex:
        hint = (
            "set USDC_BRIDGE_KEY_PATH to the current owner key on the owner's machine"
            if overridden
            else "rerun against a fresh local devnet, or unset "
                 "USDC_BRIDGE_KEY_PATH to let the orchestrator auto-sync"
        )
        raise RuntimeError(
            "USDCBridge owner key mismatch — settlement would bounce with "
            f"TVM exit_code 209.\n"
            f"  local  ({usdc_bridge_key_path}): {local_pub_hex}\n"
            f"  on-chain (getOwnerPubkey):       {on_chain_pub_hex}\n"
            f"  hint: {hint}"
        )
    tracer.log(f"  USDCBridge owner key OK ({local_pub_hex[:16]}…)")


def prepare_exchange_key(tracer, *, is_shellnet: bool):
    """Resolve only the Exchange owner key; never reuse the dedicated bridge key."""
    overridden = os.environ.get("EXCHANGE_KEY_PATH")
    path = overridden or (EXCHANGE_KEYS_SHELLNET if is_shellnet else EXCHANGE_KEYS)
    if not overridden and not is_shellnet:
        root = os.environ.get("ACKI_NACKI_ROOT", os.path.abspath(
            os.path.join(_PY_DIR, "..", "..", "..", "..", "acki-nacki")))
        source = os.path.join(root, "config", "Exchange.keys.json")
        if os.path.realpath(source) != os.path.realpath(path):
            with open(source, "rb") as src:
                descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                with os.fdopen(descriptor, "wb") as dst:
                    os.fchmod(dst.fileno(), 0o600)
                    shutil.copyfileobj(src, dst)
    with open(path) as stream:
        local = int(json.load(stream)["public"], 16)
    owner = common.run_getter(EXCHANGE_ADDRESS, EXCHANGE_ABI, "getOwnerPubkey")
    if int(str(owner["value0"]), 0) != local:
        raise RuntimeError("Exchange owner key mismatch; set EXCHANGE_KEY_PATH to its owner key")
    return path
