"""
A NACKL deposit the bridge refuses when its voucher confirms it, and its second
finalization, on a live Acki Nacki network that is thrown away afterwards (the
local devnet).

The test leaves the bridge changed for good: a token registration cannot be
taken back, the test chain stays open for withdrawals to an EVM bridge that
does not exist, and what is left of the NACKL lock leaves the bridge only
through a deposit. So it refuses to run on shellnet or any other network that
is kept: it starts only with `MODE=local` set, and only against a node of this
machine — `NETWORK` and `GRAPHQL_URL` have to name a loopback address, as the
local devnet's do.

No Ethereum node: every deposit is a synthetic block whose receipt trie holds
the `Deposit` log (`scripts/deposit-receipt/vectors.py`), and the owner admits
its block hash, standing in for the anchor writer. What this runs on the
network is what the TVM tests cannot: the voucher account, the bridge's
`release` deleting it, and a new voucher deployed at the same address.

  0. before the first owner call the test chain must be one the bridge has
     never been told about — no payout bridge, no trusted source, neither
     token registered, nothing outstanding, no light client and no L2 verifier,
     and its anchors the owner's to write — and the test bridge's address must
     be trusted under no chain: the calls of step 1 would otherwise redirect a
     live chain's withdrawals, or register a token for good before the first
     anchor or the trust is refused. Choose another REFUSAL_TEST_CHAIN_ID on a
     network that has run the test; the test bridge's address follows it;
  1. the owner registers NACKL for a test chain, trusts a test EVM bridge and
     names it as the chain's payout bridge; a multisig gets NACKL from the
     giver and locks 5 NACKL for that chain;
  2. two deposits from that chain, 5 and 3 NACKL, are finalized at the same
     moment. Each fits the lock, both do not: the bridge pays the one whose
     voucher confirms first and refuses the other — `DepositRefused` from the
     bridge transaction that ran that deposit's own confirmation, nothing
     paid, the voucher account gone. Two sends that did not overlap end
     differently: the bridge refuses the later one before accept with 236 and
     deploys no voucher. The step is then repeated with two new deposits, up
     to RACE_ATTEMPTS times;
  3. while the lock is short, `finalizeDeposit` of the refused deposit is
     refused with 236;
  4. the multisig locks what is missing, the same proof is finalized again,
     the deposit is paid and its voucher stays;
  5. with its amount locked once more, another `finalizeDeposit` of it ends at
     the existing voucher: the voucher's transaction for it aborts, and nothing
     is paid.

Env vars: MODE (required: local), NETWORK, GRAPHQL_URL, PROVER_DIR, WORK_DIR,
USDC_BRIDGE_KEY_PATH, BRIDGE_READY_TIMEOUT_SECS, SETTLE_TIMEOUT_SECS,
RACE_ATTEMPTS, REFUSAL_TEST_CHAIN_ID.
"""

import hashlib
import ipaddress
import json
import os
import sys
import threading
import time
import urllib.parse

_HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, _HERE)
os.environ["PATH"] = os.path.join(_HERE, "bin") + os.pathsep + os.environ.get("PATH", "")

from helper import common  # noqa: E402
from helper import bridge_e2e as be  # noqa: E402
from helper.bridge_e2e import (  # noqa: E402
    GIVER_ABI, GIVER_ADDRESS, GIVER_KEY_PATH, MSIG_ABI,
    USDC_BRIDGE_ABI, USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ADDRESS_LEGACY, USDC_BRIDGE_KEYS,
    encode_initiate_withdrawal_body,
    materialize_usdc_bridge_key_from_node_config, validate_usdc_bridge_key,
)
from helper.msig import deploy_multisig  # noqa: E402

REPO = os.path.abspath(os.path.join(_HERE, "..", "..", ".."))
sys.path.insert(0, os.path.join(REPO, "scripts", "deposit-receipt"))
import vectors  # noqa: E402

VOUCHER_STEM = os.path.join(REPO, "contracts/an/0.81.0_compiled/exchange/DepositVoucher")

# No default: the test is asked for by name, never started by an unset variable. `main` checks
# it, so that importing this module — test discovery does — is not a run.
MODE = os.environ.get("MODE", "").lower()
# The calls and the reads go to one network.
DEFAULT_NETWORK = "http://127.0.0.1:80"
DEFAULT_GRAPHQL = "http://localhost/graphql"
PROVER_DIR = os.environ.get("PROVER_DIR", os.path.dirname(_HERE))
WORK_DIR = os.environ.get("WORK_DIR", os.path.join(PROVER_DIR, "work-local"))
GRAPHQL_URL = os.environ.get("GRAPHQL_URL", DEFAULT_GRAPHQL)
USDC_BRIDGE_KEY_PATH_OVERRIDE = os.environ.get("USDC_BRIDGE_KEY_PATH")
USDC_BRIDGE_KEY_PATH = USDC_BRIDGE_KEY_PATH_OVERRIDE or USDC_BRIDGE_KEYS
BRIDGE_READY_TIMEOUT_SECS = float(os.environ.get("BRIDGE_READY_TIMEOUT_SECS", "180"))
# An owner call, a lock, a payout or a release each wait for a block to finalize.
SETTLE_TIMEOUT_SECS = float(os.environ.get("SETTLE_TIMEOUT_SECS", "180"))
RACE_ATTEMPTS = int(os.environ.get("RACE_ATTEMPTS", "5"))

# A chain id and addresses nothing else on the network uses: the lock counted
# for this chain is this test's alone. `chain_in_use` checks it before the
# first owner call. The bridge trusts an address under one chain only, so the
# test bridge's address carries the chain id: another chain id, another address.
CHAIN = int(os.environ.get("REFUSAL_TEST_CHAIN_ID", "153153"))
if not 0 < CHAIN < 1 << 144:
    raise SystemExit(f"REFUSAL_TEST_CHAIN_ID {CHAIN} does not fit in the test bridge's address")
EVM_BRIDGE = 0x1530 << 144 | CHAIN
EVM_NACKL = 0x1530000000000000000000000000000000000001
EVM_RECIPIENT = "15" * 20
NACKL_ID = 1
USDC_ID = 3
NACKL = 1_000_000_000
LOCK = 5 * NACKL
FIRST, SECOND = 5 * NACKL, 3 * NACKL
FUNDING = 20 * NACKL
DEPOSIT_REFUSED_DST = ":000000000000000000000000000000000000000000000000000000000000026d"
ERR_CHAIN_BALANCE_EXCEEDED = 236

tracer: be.Tracer


def fail(what: str):
    tracer.log_phase("FAIL")
    tracer.log(f"  {what}")
    sys.exit(1)


def wait_for(what: str, check, timeout: float = SETTLE_TIMEOUT_SECS):
    """Polls `check` until it is true. A read of the bridge that fails is looked at again, like a
    value that is not there yet."""
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            value = check()
        except Unread as e:
            value, last = None, e
        if value:
            return value
        time.sleep(3)
    fail(f"{what}: not within {timeout:.0f} s" + (f" (last failed read: {last})" if last else ""))


def on_this_machine(url: str) -> bool:
    """Whether `url` names a loopback address: `localhost` or an IP address in a loopback range."""
    host = urllib.parse.urlsplit(url if "://" in url else f"//{url}").hostname or ""
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


class Unread(RuntimeError):
    """A read of the bridge that did not answer what was asked."""


def uint(v) -> int:
    if v is None:
        raise Unread("a number is missing from the bridge's answer")
    return int(str(v), 0)


def no_account(address) -> bool:
    """Whether `address`, as a getter answers it, names no contract: the empty address (`""`) or
    the zero one. Anything that is neither that nor an account id is not an answer."""
    if address == "":
        return True
    account = str(address).rsplit(":", 1)[-1]
    if len(account) != 64:
        raise Unread(f"{address!r} is not an address")
    try:
        return int(account, 16) == 0
    except ValueError:
        raise Unread(f"{address!r} is not an address") from None


def bridge_getter(method: str, params: dict, *fields: str) -> dict:
    """The getter's answer, with every one of `fields` in it. A call that failed comes back from
    `tvm-cli -j` as a JSON object too, `{"Error": ...}`: it is not an answer, and neither is one
    without a field the caller reads."""
    out = common.run_getter(USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, method, params)
    if not isinstance(out, dict) or "Error" in out or any(out.get(f) is None for f in fields):
        raise Unread(f"{method} answered {out!r}")
    return out


def owner_call(method: str, params: dict):
    result = common.call_contract(USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, USDC_BRIDGE_KEY_PATH, method, params)
    if not common.is_ok(result):
        fail(f"{method}: {result}")


def accepted(block_hash: str) -> bool:
    out = bridge_getter("isAcceptedBlockHash", {"chainId": str(CHAIN), "blockHash": block_hash}, "value0")
    return out["value0"] in (True, "true")


def locked() -> int:
    """The NACKL the bridge counts as locked for the test chain."""
    return uint(bridge_getter("getTokenWithdrawalConfig",
                              {"chainId": str(CHAIN), "tokenId": NACKL_ID}, "outstanding")["outstanding"])


def chain_in_use() -> list:
    """What the bridge already holds for the test chain; empty for a chain it has never been
    told about. `setEvmBridge` redirects every later withdrawal to the chain, `setBridgeToken`
    replaces a token's lane and `setTrustedL1Bridge` admits a source: none of them may touch
    a chain somebody uses. Every read has to succeed and carry the field read from it: a failed
    read is `Unread`, never an empty chain."""
    found = []
    payout = uint(bridge_getter("getEvmBridge", {"dstChainId": str(CHAIN)}, "value0")["value0"])
    if payout:
        found.append(f"payout bridge {payout:#042x}")
    trusted = bridge_getter("getTrustedL1Bridges", {"chainId": str(CHAIN)}, "value0")["value0"]
    if not isinstance(trusted, dict):
        raise Unread(f"getTrustedL1Bridges answered {trusted!r}")
    if trusted:
        found.append(f"trusted source bridges {sorted(trusted)}")
    # `setTrustedL1Bridge` exits with 228 while the test bridge is trusted under another chain,
    # and by then `setBridgeToken` has registered NACKL for good. An address trusted under no
    # chain answers `null`, so this read cannot go through `bridge_getter`.
    bound = common.run_getter(USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, "getTrustedL1BridgeChain",
                              {"l1Bridge": str(EVM_BRIDGE)})
    if not isinstance(bound, dict) or "Error" in bound or "value0" not in bound:
        raise Unread(f"getTrustedL1BridgeChain answered {bound!r}")
    if bound["value0"] is not None:
        found.append(f"test bridge {EVM_BRIDGE:#042x} trusted under chain {uint(bound['value0'])}")
    for name, token in (("NACKL", NACKL_ID), ("USDC", USDC_ID)):
        lane = bridge_getter("getTokenWithdrawalConfig", {"chainId": str(CHAIN), "tokenId": token},
                             "listed", "outstanding")
        if lane["listed"] not in (False, "false"):
            found.append(f"{name} registered (EVM token {lane.get('evmToken')})")
        if uint(lane["outstanding"]):
            found.append(f"{lane['outstanding']} of {name} outstanding")
    limits = bridge_getter("getDepositLimits", {"chainId": str(CHAIN)}, "outstanding")
    if uint(limits["outstanding"]):
        found.append("USDC principal counted for the chain")
    # The test anchors its deposits' blocks as the owner. A chain with a light client or an L2
    # verifier is somebody's, and one whose anchors the owner may no longer write would refuse
    # the first `setAcceptedBlockHash` — after the token is registered for good.
    light_client = bridge_getter("getLightClient", {"l1ChainId": str(CHAIN)}, "value0")["value0"]
    if not no_account(light_client):
        found.append(f"light client {light_client}")
    verifier = bridge_getter("getL2Verifier", {"l2ChainId": str(CHAIN)}, "verifier")["verifier"]
    if not no_account(verifier):
        found.append(f"L2 verifier {verifier}")
    owner_anchors = bridge_getter("isOwnerAnchorsEnabled", {"chainId": str(CHAIN)}, "value0")["value0"]
    if owner_anchors not in (True, "true"):
        found.append("the owner may not write its anchors")
    return found


def account(address: str):
    """The account as `tvm-cli -j account` answers it, or `None` for one that does not exist.
    Only the node's explicit missing-account reply can indicate voucher removal.
    Retry unavailable state and generic HTTP errors, including a bare 404."""
    out = common.get_account(address)
    if isinstance(out, dict) and "Error" not in out:
        return out
    if isinstance(out, dict) and str(out["Error"]).startswith(
        "failed to get account: Account not found: account_id "
    ):
        return None
    raise Unread(f"account {address} answered {out!r}")


def is_active(address: str) -> bool:
    return (account(address) or {}).get("acc_type") == "Active"


def nackl_of(address: str) -> int:
    return int(((account(address) or {}).get("ecc_balance") or {}).get(str(NACKL_ID), 0))


def read(fn):
    """`fn()`, asked again while the network cannot be read, for SETTLE_TIMEOUT_SECS at most.
    Unlike `wait_for`, a value that is false or zero is an answer."""
    deadline = time.time() + SETTLE_TIMEOUT_SECS
    while True:
        try:
            return fn()
        except Unread as e:
            if time.time() >= deadline:
                fail(f"the network could not be read within {SETTLE_TIMEOUT_SECS:.0f} s: {e}")
            time.sleep(3)


def deposit_hash(deposit_id: int) -> int:
    """`tvm.hash(abi.encode(depositId, contractAddr, dappId = 0, chainId))`, the hash the voucher
    address is derived from: three words in the root cell, the fourth in the cell it references."""
    w = [v.to_bytes(32, "big") for v in (deposit_id, EVM_BRIDGE, 0, CHAIN)]
    tail = hashlib.sha256(bytes([0, 64]) + w[3]).digest()
    root = hashlib.sha256(bytes([1, 192]) + w[0] + w[1] + w[2] + (0).to_bytes(2, "big") + tail).digest()
    return int.from_bytes(root, "big")


def voucher_address(deposit_id: int, zero_key: str) -> str:
    """Where the bridge deploys the voucher of `deposit_id`: the tracked voucher code, a zero
    public key and the deposit hash, as `abi.encodeStateInit` builds it. `genaddr` without
    `--save` leaves the tracked `.tvc` alone."""
    data = json.dumps({"_depositHash": f"0x{deposit_hash(deposit_id):064x}"})
    out = common.execute_cli_cmd(
        f"genaddr --abi {VOUCHER_STEM}.abi.json --setkey {zero_key} --data '{data}' {VOUCHER_STEM}.tvc")
    return common.to_dapp_address(out["raw_address"])


class Deposit:
    """A `Deposit` log of the test EVM bridge in a block of its own, and its `finalizeDeposit`."""

    def __init__(self, deposit_id: int, amount: int, recipient: int, zero_key: str):
        self.id, self.amount = deposit_id, amount
        log = vectors.deposit_log(EVM_BRIDGE, deposit_id, amount, recipient, EVM_NACKL)
        v = vectors.synthetic(vectors.receipt([log]), number=9_000_000 + deposit_id)
        self.block_hash = v["blockHash"]
        self.params = os.path.join(WORK_DIR, f"finalizeDeposit.refusal.{deposit_id}.json")
        with open(self.params, "w") as f:
            json.dump({"chainId": str(CHAIN), "header": v["header"], "txIndex": v["txIndex"],
                       "receiptProof": v["receiptProof"], "logIndex": 0}, f)
        self.voucher = voucher_address(deposit_id, zero_key)

    def finalize(self) -> dict:
        """Unsigned: `finalizeDeposit` is permissionless. The proof goes in a file; it is too
        long for a command line on some hosts."""
        result = common.execute_cli_cmd_without_exit(
            f"callx --abi {USDC_BRIDGE_ABI} --addr {USDC_BRIDGE_ADDRESS} -m finalizeDeposit {self.params}")
        return result if isinstance(result, dict) else {"Error": {"message": "no JSON answer"}}

    def name(self) -> str:
        return f"deposit {self.id} of {self.amount // NACKL} NACKL"


def refused_before_accept(result: dict) -> bool:
    return common.is_error(result) and (
        common.is_tvm_error(result, ERR_CHAIN_BALANCE_EXCEEDED)
        or f'"exit_code": {ERR_CHAIN_BALANCE_EXCEEDED}' in json.dumps(result))


def finalize_together(deposits: list) -> list:
    """Sends every deposit's `finalizeDeposit` at the same moment; the answers, in order."""
    start = threading.Barrier(len(deposits))
    answers = [None] * len(deposits)

    def send(i: int):
        start.wait()
        answers[i] = deposits[i].finalize()
    threads = [threading.Thread(target=send, args=(i,)) for i in range(len(deposits))]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return answers


def gql_blockchain(gql: be.GqlClient, what: str) -> dict:
    """`{ blockchain { <what> } }`; an answer without `blockchain`, or with `errors` beside partial data, is
    a failed read, never "nothing"."""
    answer = gql._gql("{ blockchain { %s } }" % what)
    if isinstance(answer, dict) and answer.get("errors"):
        raise Unread(f"GraphQL: `{what}` answered with errors: {answer['errors']}")
    try:
        found = answer["data"]["blockchain"]
    except (KeyError, TypeError):
        found = None
    if not isinstance(found, dict):
        raise Unread(f"GraphQL: unexpected answer to `{what}`: {answer}")
    return found


def out_messages(gql: be.GqlClient, tx: str):
    """The messages transaction `tx` sent, or None while the index does not show the transaction
    with every one of them: a message it has not indexed yet comes back as null in the list."""
    found = gql_blockchain(gql, 'transaction(hash: "%s") { hash: id out_messages { hash: id dst } }'
                           % tx).get("transaction")
    if not found:
        return None
    sent = found.get("out_messages") or []
    if not isinstance(sent, list) or not all(isinstance(m, dict) for m in sent):
        return None
    return sent


def handled_by(gql: be.GqlClient, message: str):
    """The transaction that handled `message`, or None while the index does not show it."""
    found = gql_blockchain(gql, 'message(hash: "%s") { hash: id dst_transaction { hash: id aborted } }'
                           % message).get("message")
    return (found or {}).get("dst_transaction")


def bridge_transaction(answer: dict) -> str:
    """The bridge transaction a `finalizeDeposit` answer names: `tx_hash` in the answer tvm-cli
    prints for a sent message."""
    tx = answer.get("tx_hash") or answer.get("transaction_id")
    if not tx:
        fail(f"the finalizeDeposit answer names no transaction: {answer}")
    return tx


def next_transaction(gql: be.GqlClient, tx: str, to: str):
    """The transaction of account `to` for the message transaction `tx` sent it — that message
    and no other — or None while the index does not show it yet. The queries are the ones the
    CLI follows a confirmation with."""
    account = to.replace("::", ":").split(":")[-1]
    sent = out_messages(gql, tx)
    if sent is None:
        return None
    ours = [m["hash"] for m in sent if (m.get("dst") or "").endswith(account)]
    if not ours:
        return None
    if len(ours) != 1:
        fail(f"transaction {tx} sent {to} {len(ours)} messages, not one")
    return handled_by(gql, ours[0])


def voucher_transaction_for(gql: be.GqlClient, bridge_tx: str, voucher: str):
    """The voucher's transaction for the deploy the `finalizeDeposit` transaction `bridge_tx`
    sent it, or None while the index does not show it yet."""
    return next_transaction(gql, bridge_tx, voucher)


def voucher_deploys(gql: be.GqlClient, voucher: str):
    """The deploys in the voucher account's history, oldest first, read with the query the CLI
    follows a refusal with (crates/ackinacki-bridge/src/deposit/an.rs, `transactions`), deleted
    account included; None while the index shows none. A deploy takes the account from NonExist
    or Uninit to Active and does not abort — the transactions the CLI takes for one."""
    h = voucher.replace("::", ":").split(":")[-1]
    found = gql_blockchain(
        gql, 'account(account_id: "%s", dapp_id: "%s") { transactions(first: 50, archive: true) '
             '{ edges { node { hash: id now aborted orig_status_name end_status_name out_msgs } cursor } '
             'pageInfo { hasNextPage endCursor } } }' % (h, h)).get("account")
    page = (found or {}).get("transactions")
    if not isinstance(page, dict) or not isinstance(page.get("edges"), list):
        return None
    if (page.get("pageInfo") or {}).get("hasNextPage"):
        fail(f"the voucher {voucher} has more than one page of transactions: {page}")
    nodes = [e.get("node") for e in page["edges"]]
    if not all(isinstance(n, dict) and isinstance(n.get("aborted"), bool) and n.get("orig_status_name")
               and n.get("end_status_name") for n in nodes):
        return None
    deploys = [n["hash"] for n in nodes if n["orig_status_name"] in ("NonExist", "Uninit")
               and n["end_status_name"] == "Active" and not n["aborted"]]
    return deploys or None


def refusal_of(gql: be.GqlClient, bridge_tx: str, voucher: str):
    """The `DepositRefused` this deposit's own confirmation ended with, or None while the
    index does not show it yet: the `finalizeDeposit` transaction `bridge_tx` deployed the
    voucher, the voucher's deploy sent the bridge the confirmation, and the bridge transaction
    that ran it emitted the event. Another deposit's refusal is on none of these."""
    deploy = voucher_transaction_for(gql, bridge_tx, voucher)
    if not deploy:
        return None
    if deploy.get("aborted") is not False:
        fail(f"the voucher {voucher} was not deployed: transaction {deploy}")
    confirmation = next_transaction(gql, deploy["hash"], USDC_BRIDGE_ADDRESS_LEGACY)
    if not confirmation:
        return None
    if confirmation.get("aborted") is not False:
        fail(f"the bridge transaction that ran the confirmation aborted: {confirmation}")
    sent = out_messages(gql, confirmation["hash"])
    if sent is None:
        return None
    events = [m["hash"] for m in sent if (m.get("dst") or "").endswith(DEPOSIT_REFUSED_DST)]
    if len(events) != 1:
        fail(f"the confirmation {confirmation['hash']} emitted {len(events)} DepositRefused, "
             f"not one: {sent}")
    return events[0]


def lock(msig: str, msig_keys: str, amount: int):
    """The multisig locks `amount` NACKL on the bridge for the test chain."""
    before = read(locked)
    result = common.call_contract(msig, MSIG_ABI, msig_keys, "sendTransaction", {
        "dest": USDC_BRIDGE_ADDRESS_LEGACY,
        "value": "1000000000",
        "cc": {str(NACKL_ID): str(amount)},
        "bounce": True,
        "flags": 1,
        "payload": encode_initiate_withdrawal_body(CHAIN, EVM_RECIPIENT),
    })
    if not common.is_ok(result):
        fail(f"locking {amount} NACKL: {result}")
    wait_for(f"the bridge counts {amount} more NACKL locked", lambda: locked() == before + amount)


def main():
    global tracer
    if MODE != "local":
        raise SystemExit(f"set MODE=local to run this test (got {MODE!r}): it leaves owner settings on the bridge "
                         "that cannot be taken back, and runs only on a network that is thrown away")
    tracer = be.Tracer()
    os.makedirs(WORK_DIR, exist_ok=True)
    network = os.getenv("NETWORK", DEFAULT_NETWORK)
    # Before anything is sent anywhere: the owner calls go to NETWORK, the reads to GRAPHQL_URL.
    for name, url in (("NETWORK", network), ("GRAPHQL_URL", GRAPHQL_URL)):
        if not on_this_machine(url):
            raise SystemExit(f"{name}={url} is not a node of this machine: this test leaves owner settings on "
                             "the bridge that cannot be taken back, and runs only against a local devnet")
    os.environ["NETWORK"] = network
    common.NETWORK = network
    common.set_config({"async_call": "false"})
    common.setup()
    gql = be.GqlClient(GRAPHQL_URL)

    tracer.log_phase(f"Prechecks ({MODE})")
    tracer.log(f"  NETWORK: {network}, GRAPHQL_URL: {GRAPHQL_URL}, test chain {CHAIN}")
    # Before anything is registered or locked: the refusal and the voucher's transactions are
    # read from this endpoint, with these three queries, and a test that cannot read them must
    # not change the network.
    try:
        answers = gql.fetch_latest_block_seq_no() >= 0
        out_messages(gql, "0" * 64)
        handled_by(gql, "0" * 64)
        voucher_deploys(gql, "0:" + "0" * 64)
    except Exception as e:  # noqa: BLE001 — any failure to read is the same refusal to start
        raise SystemExit(f"GraphQL at {GRAPHQL_URL} cannot be read: {e}")
    if not answers:
        raise SystemExit(f"GraphQL at {GRAPHQL_URL} does not answer with the network's blocks")
    wait_for(f"USDCBridge active at {USDC_BRIDGE_ADDRESS}",
             lambda: is_active(USDC_BRIDGE_ADDRESS), BRIDGE_READY_TIMEOUT_SECS)
    tracer.log(f"  USDCBridge {bridge_getter('getVersion', {})}")
    if USDC_BRIDGE_KEY_PATH_OVERRIDE is None:
        materialize_usdc_bridge_key_from_node_config(tracer, PROVER_DIR, USDC_BRIDGE_KEY_PATH)
    validate_usdc_bridge_key(tracer, USDC_BRIDGE_KEY_PATH, overridden=USDC_BRIDGE_KEY_PATH_OVERRIDE is not None)
    in_use = chain_in_use()
    if in_use:
        raise SystemExit(f"chain {CHAIN} is not this test's to configure, the bridge already holds for it: "
                         f"{'; '.join(in_use)}. A network that has run the test needs another "
                         "REFUSAL_TEST_CHAIN_ID")
    zero_key = os.path.join(WORK_DIR, "zero.keys.json")
    with open(zero_key, "w") as f:
        json.dump({"public": "0" * 64, "secret": "0" * 64}, f)

    tracer.log_phase(f"The owner opens the NACKL lane of chain {CHAIN}")
    owner_call("setBridgeToken", {"chainId": str(CHAIN), "evmToken": str(EVM_NACKL), "tokenId": NACKL_ID,
                                  "dailyLimit": str(1000 * NACKL),
                                  "depositsEnabled": True})
    owner_call("setNacklMaxTvl", {"chainId": str(CHAIN), "maxTvl": str(1000 * NACKL)})
    owner_call("setTrustedL1Bridge", {"chainId": str(CHAIN), "l1Bridge": str(EVM_BRIDGE), "allowed": True})
    owner_call("setEvmBridge", {"dstChainId": str(CHAIN), "evmBridge": str(EVM_BRIDGE)})
    wait_for("the lane registered, trusted and bound", lambda: (
        bridge_getter("getTokenDepositConfig", {"chainId": str(CHAIN), "evmToken": str(EVM_NACKL)}, "listed")
        ["listed"] in (True, "true")
        and bridge_getter("isTrustedL1Bridge", {"chainId": str(CHAIN), "l1Bridge": str(EVM_BRIDGE)}, "value0")
        ["value0"] in (True, "true")
        and uint(bridge_getter("getEvmBridge", {"dstChainId": str(CHAIN)}, "value0")["value0"]) == EVM_BRIDGE))

    msig_keys = os.path.join(WORK_DIR, "msig_refused_deposit.keys.json")
    address, _abi = deploy_multisig(
        tracer, gql, work_dir=WORK_DIR, msig_key_path=msig_keys,
        usdc_bridge_key_path=USDC_BRIDGE_KEY_PATH, is_shellnet=False,
        verbose_faucet=False, mint=False,
    )
    # A multisig lives in its own dapp: keep the address the helper returns.
    msig = address if "::" in address else common.to_dapp_address(address)
    account = msig.split("::")[1]
    recipient = int(account, 16)
    common.call_contract(GIVER_ADDRESS, GIVER_ABI, GIVER_KEY_PATH, "sendCurrencyWithFlag",
                         {"dest": "0:" + account, "value": "1000000000",
                          "ecc": {str(NACKL_ID): str(FUNDING)}, "flag": "1", "bounce": False})
    wait_for("the giver's NACKL on the multisig", lambda: nackl_of(msig) >= FUNDING)

    tracer.log_phase(f"The multisig locks {LOCK // NACKL} NACKL for chain {CHAIN}")
    lock(msig, msig_keys, LOCK)

    paid = refused = None
    for attempt in range(RACE_ATTEMPTS):
        tracer.log_phase(f"Two deposits finalized at the same moment (attempt {attempt + 1} of {RACE_ATTEMPTS})")
        left = read(locked)
        if left != LOCK:
            lock(msig, msig_keys, LOCK - left)
        pair = [Deposit(2 * attempt + 1, FIRST, recipient, zero_key),
                Deposit(2 * attempt + 2, SECOND, recipient, zero_key)]
        for d in pair:
            owner_call("setAcceptedBlockHash", {"chainId": str(CHAIN), "blockHash": d.block_hash,
                                                "accepted": True})
        wait_for("both blocks accepted", lambda: all(accepted(d.block_hash) for d in pair))
        held = read(lambda: nackl_of(msig))
        answers = finalize_together(pair)
        for d, a in zip(pair, answers):
            tracer.log(f"  {d.name()}: {'accepted' if common.is_ok(a) else a}")
        late = [d for d, a in zip(pair, answers) if refused_before_accept(a)]
        if any(common.is_error(a) and not refused_before_accept(a) for a in answers):
            fail(f"finalizeDeposit failed otherwise than with {ERR_CHAIN_BALANCE_EXCEEDED}: {answers}")
        if len(late) == 2:
            fail("both deposits were refused before accept although each fits the lock")
        # Exactly one of them is paid either way: the lock holds one and not both.
        wait_for("one deposit paid", lambda: nackl_of(msig) - held in (FIRST, SECOND))
        got = read(lambda: nackl_of(msig)) - held
        paid, other = (pair[0], pair[1]) if got == FIRST else (pair[1], pair[0])
        sent = answers[pair.index(other)]
        left = read(locked)
        if left != LOCK - paid.amount:
            fail(f"{paid.name()} was paid, but {left} is locked, not {LOCK - paid.amount}")
        if late:
            tracer.log(f"  the sends did not overlap: {other.name()} was refused before accept, "
                       "no voucher was deployed; again with new deposits")
            if read(lambda: is_active(other.voucher)):
                fail(f"{other.name()} was refused before accept, yet its voucher {other.voucher} exists")
            continue
        # The event of this deposit and no other: followed from its own finalizeDeposit.
        event = wait_for(f"DepositRefused for {other.name()}",
                         lambda: refusal_of(gql, bridge_transaction(sent), other.voucher))
        tracer.log(f"  DepositRefused {event}")
        refused = other
        break
    if refused is None:
        fail(f"the two sends never overlapped in {RACE_ATTEMPTS} attempts: the refusal was not reached")

    tracer.log_phase(f"{refused.name()} was refused and its voucher released")
    first_deploy = wait_for("the voucher's transaction for the refused finalizeDeposit",
                            lambda: voucher_transaction_for(gql, bridge_transaction(sent),
                                                            refused.voucher))["hash"]
    wait_for(f"the released voucher {refused.voucher} gone",
             lambda: not is_active(refused.voucher))
    if not read(lambda: is_active(paid.voucher)):
        fail(f"the voucher {paid.voucher} of the paid {paid.name()} is gone too")
    if read(lambda: nackl_of(msig)) - held != paid.amount:
        fail(f"the multisig got more than {paid.name()}'s {paid.amount}: the refused deposit was paid")
    # The CLI reads the refusal from the history of the account the bridge just deleted.
    deploys = wait_for(f"the deleted voucher {refused.voucher} listing its deploy",
                       lambda: voucher_deploys(gql, refused.voucher))
    if deploys != [first_deploy]:
        fail(f"the deleted voucher's history lists the deploys {deploys}, not {first_deploy}")
    held, lock_left = read(lambda: nackl_of(msig)), read(locked)
    tracer.log(f"  nothing paid for it; {lock_left} locked, it needs {refused.amount}")

    tracer.log_phase("finalizeDeposit while the lock is short")
    answer = refused.finalize()
    if not refused_before_accept(answer):
        fail(f"expected {ERR_CHAIN_BALANCE_EXCEEDED} before accept, got {answer}")
    if read(lambda: is_active(refused.voucher)):
        fail("a finalizeDeposit refused before accept deployed a voucher")

    tracer.log_phase(f"The multisig locks the missing {(refused.amount - lock_left) // NACKL} NACKL")
    lock(msig, msig_keys, refused.amount - lock_left)
    held = read(lambda: nackl_of(msig))

    tracer.log_phase("The same proof is finalized again")
    answer = refused.finalize()
    if not common.is_ok(answer):
        fail(f"finalizeDeposit of the released deposit: {answer}")
    wait_for(f"{refused.name()} paid", lambda: nackl_of(msig) - held == refused.amount)
    wait_for("its voucher deployed again and kept", lambda: is_active(refused.voucher))
    second_deploy = wait_for("the voucher's transaction for the second finalizeDeposit",
                             lambda: voucher_transaction_for(gql, bridge_transaction(answer),
                                                             refused.voucher))["hash"]
    # Both lives, the older first: the CLI takes the last deploy for the voucher that stands.
    deploys = wait_for("the voucher's history listing both deploys",
                       lambda: (voucher_deploys(gql, refused.voucher) or [None])[-1] == second_deploy
                       and voucher_deploys(gql, refused.voucher))
    if deploys != [first_deploy, second_deploy]:
        fail(f"the voucher's history lists the deploys {deploys}, not {[first_deploy, second_deploy]}")
    left = read(locked)
    if left != 0:
        fail(f"{left} NACKL still locked after both deposits were paid")

    tracer.log_phase("One more finalizeDeposit of the paid deposit")
    # With nothing locked the bridge would refuse it before accept (236) and prove nothing
    # about the voucher: lock its amount again, so the send reaches the existing voucher.
    lock(msig, msig_keys, refused.amount)
    held = read(lambda: nackl_of(msig))
    answer = refused.finalize()
    if not common.is_ok(answer):
        fail(f"a repeated finalizeDeposit must end at the existing voucher, got {answer}")
    # That answer is the bridge's own transaction. The voucher handles the bridge's message in
    # another one, later: until it has, the books cannot have moved, whatever the bridge does.
    # The message is followed by its hash, from this bridge transaction: a transaction the
    # index shows late — the deploy that was paid — cannot be taken for it.
    bridge_tx = bridge_transaction(answer)
    outcome = wait_for("the voucher's transaction for the repeated finalizeDeposit",
                       lambda: voucher_transaction_for(gql, bridge_tx, refused.voucher))
    # The constructor of an existing voucher does not run again: its transaction aborts, and an
    # aborted transaction sends no confirmation — the bridge has nothing to pay or refuse.
    if outcome.get("aborted") is not True:
        fail(f"the existing voucher ran the repeated deploy: transaction {outcome}")
    if read(lambda: nackl_of(msig)) != held or read(locked) != refused.amount:
        fail("a repeated finalizeDeposit of a paid deposit changed the books")

    tracer.log_phase("PASS — a refused deposit loses its voucher, is finalized again and is paid once")
    tracer.log(f"  paid first: {paid.name()}; refused, then paid: {refused.name()}")


if __name__ == "__main__":
    main()
