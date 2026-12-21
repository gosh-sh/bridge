"""Fixtures of the Arbitrum Sepolia e2e (test_arbitrum_e2e.py).

Three places take part, and each has one helper here:

* the prover host, through the restricted CI key: `ProverHost` sends the dispatcher's verbs
  (tests/e2e/local-net/prover-host/ci-entry); jobs run there in containers and log to the
  run's external log volume;
* the local-network host: `LocalNet` runs python/arbitrum_e2e_an.py there for the owner calls
  and the Acki Nacki reads;
* Arbitrum Sepolia: `Arbitrum` reads it over JSON-RPC from this runner.

Every wait goes through `wait_for`, which fails with what it waited for, how long, and the
tail of the log it watched.
"""

import http.client
import json
import os
import re
import subprocess
import sys
import threading
import time
import urllib.request
from datetime import datetime, timezone

import pytest

HERE = os.path.dirname(os.path.abspath(__file__))
LOCAL_NET = os.path.dirname(HERE)
REPO = os.path.abspath(os.path.join(LOCAL_NET, "..", "..", ".."))
sys.path.insert(0, os.path.join(REPO, "scripts", "l2-block-proof-bench"))
from keccak import keccak256  # noqa: E402

ARB_RPC = os.environ.get("ARB_RPC", "https://sepolia-rollup.arbitrum.io/rpc")
# The local network this run is on, i0..i5: the pipeline's pick-network step takes it from the
# pull request's label, or from LOCAL_NETWORK for a manual run (tests/e2e/local-net/README.md).
# Runs on different networks share the prover host and the Arbitrum Sepolia key, so the network
# names the run, its tunnel ports and its deployer. Empty only when pytest runs outside the
# pipeline: then the run name, ports and key are those of a branch from before the networks were
# numbered, with the shared key itself (no lock) and a `clean` of the unnumbered runs.
NET = os.environ.get("LOCAL_NET", "")
assert NET == "" or re.fullmatch(r"i[0-5]", NET), f"LOCAL_NET is {NET!r}, not one of i0..i5"
ARB_USDC = "0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d"
# The AAVE V3 USDC market every bridge on 421614 is deployed against
# (contracts/ethereum/script/ArbitrumSepoliaAave.sol).
ARB_AAVE_POOL = "0xBfC91D59fdAA134A4ED45f7B584cAf96D7792Eff"
ARB_AUSDC = "0x460b97BD498E1157530AEb3086301d5225b91216"
ARB_CHAIN, SEPOLIA_CHAIN = 421614, 11155111
ARB_ROLLUP = "0x042b2e6c5e99d4c521bd49beed5e99651d9b0cf4"
# Sepolia's beacon chain: genesis time, seconds per slot, slots per sync-committee period.
SEPOLIA_BEACON_GENESIS, SLOT_SECS, PERIOD_SLOTS = 1655733600, 12, 8192


def env(name):
    value = os.environ.get(name, "")
    assert value, f"{name} is not set: it comes from the pipeline's secrets"
    return value


def kv(text):
    """KEY=VALUE lines of a command's answer."""
    return dict(line.split("=", 1) for line in text.splitlines() if re.match(r"^[A-Z0-9_]+=", line))


# ── a job's log and a receipt ───────────────────────────────────────────────

# `Deposit(uint256 indexed depositId, address indexed sender, uint256 amount, bytes32 anAccount,
# uint256 timestamp, address token)` of AckiNackiBridge.
DEPOSIT_TOPIC = "0x" + keccak256(b"Deposit(uint256,address,uint256,bytes32,uint256,address)").hex()


def plain(text):
    """A job's log without the colour codes tracing prints around every field name and `=`."""
    return re.sub(r"\x1b\[[0-9;]*m", "", text)


def log_lines(text, message, deposit_id):
    """The lines of a job's log that carry `message` for the deposit `deposit_id`, made plain."""
    mine = re.compile(rf"(?<!\w)deposit_id={deposit_id}(?!\w)")
    return [line for line in plain(text).splitlines() if message in line and mine.search(line)]


def field(line, name):
    """The value of `name=value` in a plain log line, or None."""
    m = re.search(rf"(?<!\w){re.escape(name)}=(\S+)", line)
    return m.group(1) if m else None


# What deposit-relayer logs when it stops working on a deposit: no later tick finalizes it.
GIVEN_UP = ("deposit parked", "deposit cannot be finalized from its receipt",
            "deposit not credited: its voucher's callback failed", "deposit needs a send from a wallet")


def given_up(text, deposit_id):
    """The lines of the deposit relayer's log in which it gives the deposit up."""
    return [line for message in GIVEN_UP for line in log_lines(text, message, deposit_id)]


def unsettled(state, deposit_id):
    """Where the deposit relayer's state file still keeps the deposit: the names of its lists
    that hold it, or that its cursor has not reached it. Empty for a deposit it is done with.
    The file leaves an empty list out."""
    held = [name for name in ("wallet_attempts", "outstanding_deposits")
            if any(entry.get("deposit_id") == deposit_id for entry in state.get(name, []))]
    held += [name for name in ("wallet_deposit_ids", "parked_deposit_ids", "unprovable_deposit_ids")
             if deposit_id in state.get(name, [])]
    processed = state.get("last_processed_deposit_id")
    if processed is None or processed < deposit_id:
        held.append("not processed yet")
    return held


def deposit_log(receipt, bridge):
    """Where the bridge's Deposit log sits among the receipt's logs, and its depositId."""
    for position, entry in enumerate(receipt["logs"]):
        if entry["address"].lower() == bridge.lower() and entry["topics"][0].lower() == DEPOSIT_TOPIC:
            return position, int(entry["topics"][1], 16)
    raise AssertionError(f"no Deposit log of {bridge} in the receipt")


# ── the prover host ─────────────────────────────────────────────────────────

class ProverHost:
    def __init__(self):
        key = os.path.expanduser("~/.ssh/prover_ci")
        with open(os.open(key, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as f:
            f.write(env("PROVER_HOST_SSH_KEY").replace("@", "\n"))
        self.opts = ["-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=accept-new",
                     "-o", "ServerAliveInterval=30", "-o", "LogLevel=ERROR", "-i", key,
                     "-p", env("PROVER_HOST_PORT")]
        self.addr = f"{env('PROVER_HOST_USER')}@{env('PROVER_HOST')}"

    def run(self, *argv, stdin="", timeout=600):
        """The dispatcher's answer to one verb, exit code and both streams."""
        return subprocess.run(["ssh", *self.opts, self.addr, " ".join(str(a) for a in argv)],
                              input=stdin, capture_output=True, text=True, timeout=timeout)

    def __call__(self, *argv, stdin="", timeout=600, check=True):
        p = self.run(*argv, stdin=stdin, timeout=timeout)
        if check and p.returncode != 0:
            raise AssertionError(f"prover host `{argv[0]}` exited {p.returncode}: {p.stderr.strip()[-2000:]}")
        return p.stdout

    def tunnel(self, rev):
        stop_if_lease_lost("the tunnels to the prover host")
        return subprocess.Popen(["ssh", *self.opts, "-N", "-o", "ExitOnForwardFailure=yes", *rev, self.addr])


# Set by the lease heartbeat once the local network's lease is no longer this run's (the host
# rebooted, a branch from before the networks were numbered took it over): every wait then
# fails, and the run's tunnels and its jobs on the prover host are already stopped, so it does
# nothing more to a network another run now holds.
LEASE_LOST = threading.Event()
# What the heartbeat stops when the lease is lost: the tunnels, and the run on the prover host.
TUNNELS = []
CURRENT_RUN = []


def stop_if_lease_lost(what):
    """Fails before `what` once the local network's lease is another run's (LEASE_LOST)."""
    if LEASE_LOST.is_set():
        raise AssertionError(f"{what}: the local network {NET or '(none)'} is no longer this run's (its "
                             "lease went to another run: the host rebooted, or an older branch took "
                             "it over); the run stopped")


def prover_ports(net):
    """The tunnel ports of a local network on the prover host's loopback: nginx0, qhistory and
    node0..4. ci-entry's `ports` computes the same, and its authorized_keys entry permits them
    (prover-host/permitlisten.sh)."""
    if not net:
        return 28080, 28081, [28600 + n for n in range(5)]
    base = 28100 + 10 * int(net[1:])
    return base, base + 1, [base + 2 + n for n in range(5)]


class Run:
    """One run on the prover host: arbitrum-e2e-<network>-<UTC timestamp>."""

    def __init__(self, ph, sha):
        self.ph, self.sha = ph, sha
        self.name = ("arbitrum-e2e-" + (f"{NET}-" if NET else "")
                     + datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ"))

    def job(self, name, stdin="", timeout=600, **args):
        stop_if_lease_lost(f"job {name}")
        return self.ph("job", self.name, self.sha, name, *[f"{k}={v}" for k, v in args.items()], stdin=stdin, timeout=timeout)

    def wait(self, name, secs):
        """The job's exit code, or None while it runs; 125 when its container is gone."""
        out = self.ph("wait", self.name, name, secs, check=False, timeout=secs + 120).strip().splitlines()
        code = out[-1] if out else ""
        return None if code in ("", "timeout") else int(code)

    def log(self, name, lines=5000):
        return self.ph("log", self.name, name, lines, check=False)

    def get(self, file):
        return self.ph("get", self.name, file, check=False)

    def put_log(self, name, text):
        self.ph("put-log", self.name, name, stdin=text, check=False)

    def finish(self, name, secs):
        """Waits for a job that is expected to end, and asserts it ended well."""
        code = self.wait(name, secs)
        assert code == 0, f"job {name} exited {code} (None: still running after {secs} s)\n" + tail(self.log(name, 60))


# The run's bridge lists USDC under this id (USDC_TOKEN_ID in prover-host/jobs/deploy.sh).
USDC_TOKEN_ID = 3


def usdc_owed(arb, bridge):
    """What `bridge` owes in USDC, base units: the `liabilities` of its `tokenInfo`. Every USDC
    deposit mined in the bridge adds to it, whatever a job managed to record of it."""
    return arb.words(bridge, "tokenInfo(uint32)", USDC_TOKEN_ID.to_bytes(32, "big"))[5]


def tail(text, n=40):
    lines = text.rstrip("\n").splitlines()
    return "\n".join(["--- last lines ---", *lines[-n:]])


def wait_for(what, check, timeout, interval=10, log=None):
    """Polls `check` until it returns a truthy value; fails with `what`, the wait and a log tail."""
    start = time.time()
    while True:
        stop_if_lease_lost(what)
        value = check()
        if value:
            print(f"  ✔ {what} after {time.time() - start:.0f} s")
            return value
        if time.time() - start > timeout:
            raise AssertionError(f"{what}: not within {timeout:.0f} s\n" + (tail(log()) if log else ""))
        time.sleep(interval)


class Attempts:
    """A readiness check for `wait_for`. `fetch()` is tried once per call; a transport failure
    (the server is not listening yet, the answer is cut short or is not JSON) is "not yet", not
    an error. `last` keeps the latest answer or failure as text, for the timeout message."""

    def __init__(self, fetch, accept):
        self.fetch, self.accept, self.last = fetch, accept, "no attempt yet"

    def __call__(self):
        try:
            answer = self.fetch()
        except (OSError, ValueError, AssertionError, http.client.HTTPException, subprocess.TimeoutExpired) as e:
            self.last = f"{type(e).__name__}: {e}"
            return False
        self.last = repr(answer)
        return self.accept(answer)


# ── the local-network host ──────────────────────────────────────────────────

class LocalNet:
    def __init__(self, sha):
        self.ssh = ["ssh", *os.environ.get("SSH_OPTS", "").split(), f"{env('E2E_CI_USER')}@{env('E2E_HOST')}"]
        self.sha = sha
        with open(os.path.join(LOCAL_NET, "an-on-host.sh")) as f:
            self.script = f.read()

    def __call__(self, *args, timeout=600):
        stop_if_lease_lost(f"`{' '.join(str(a) for a in args)}` on the local network")
        cmd = (f"BRIDGE_SHA='{self.sha}' ACKI_DIR='{env('ACKI_DIR')}' WORK_ROOT=$HOME/'{env('WORK_ROOT')}' "
               f"bash -s -- {' '.join(str(a) for a in args)}")
        p = subprocess.run([*self.ssh, cmd], input=self.script, capture_output=True, text=True, timeout=timeout)
        if p.returncode != 0:
            raise AssertionError(f"local network `{' '.join(str(a) for a in args)}` exited {p.returncode}:\n"
                                 f"{tail(p.stderr)}")
        return kv(p.stdout)

    def history_gql(self):
        """Starts the history-only GraphQL server on the local-network host (history-gql-on-host.sh)."""
        stop_if_lease_lost("the history-only GraphQL server")
        with open(os.path.join(LOCAL_NET, "history-gql-on-host.sh")) as f:
            script = f.read()
        p = subprocess.run([*self.ssh, f"ACKI_DIR='{env('ACKI_DIR')}' bash -s"], input=script,
                           capture_output=True, text=True, timeout=300)
        if p.returncode != 0:
            raise AssertionError(f"the history-only GraphQL server did not start (exit {p.returncode}):\n"
                                 f"{tail(p.stderr)}")
        return kv(p.stdout)

    def cat(self, path):
        return subprocess.run([*self.ssh, f"cat '{path}'"], capture_output=True, text=True, check=True).stdout

    def renew_lease(self, run_id):
        """True while the lease is this run's; False once it belongs to another run (exit 72).
        A renewal that does not get through (ssh, the network) says nothing either way."""
        with open(os.path.join(LOCAL_NET, "host-lease.sh")) as f:
            p = subprocess.run([*self.ssh, f"bash -s -- renew {run_id}"], input=f.read(),
                               capture_output=True, text=True)
        return p.returncode != 72

    def tunnel(self, fwd):
        stop_if_lease_lost("the tunnels to the local network")
        return subprocess.Popen([*self.ssh[:-1], "-N", "-o", "ExitOnForwardFailure=yes", *fwd, self.ssh[-1]])


# ── Arbitrum Sepolia ────────────────────────────────────────────────────────

class Arbitrum:
    def rpc(self, method, params):
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
        req = urllib.request.Request(ARB_RPC, body, {"content-type": "application/json", "user-agent": "bridge-e2e"})
        for attempt in range(5):
            try:
                answer = json.load(urllib.request.urlopen(req, timeout=30))
                if "error" in answer:
                    raise AssertionError(f"{method}: {answer['error']}")
                return answer["result"]
            except OSError:
                time.sleep(2 * (attempt + 1))
        raise AssertionError(f"{method}: Arbitrum Sepolia RPC did not answer")

    def call(self, to, signature, args=b"", block="latest"):
        data = "0x" + keccak256(signature.encode())[:4].hex() + args.hex()
        return int(self.rpc("eth_call", [{"to": to, "data": data}, block]), 16)

    def block(self):
        return self.rpc("eth_blockNumber", [])

    def words(self, to, signature, args=b"", block="latest"):
        data = "0x" + keccak256(signature.encode())[:4].hex() + args.hex()
        raw = self.rpc("eth_call", [{"to": to, "data": data}, block])[2:]
        return [int(raw[i:i + 64], 16) for i in range(0, len(raw), 64)]

    def raw(self, to, signature, args=b"", block="latest"):
        """The eth_call result as the node returned it, for a caller that checks its length."""
        data = "0x" + keccak256(signature.encode())[:4].hex() + args.hex()
        return self.rpc("eth_call", [{"to": to, "data": data}, block])

    def erc20(self, token, address):
        return self.call(token, "balanceOf(address)", bytes(12) + bytes.fromhex(address[2:]))

    def receipt(self, tx):
        return self.rpc("eth_getTransactionReceipt", [tx])

    def code(self, address):
        return self.rpc("eth_getCode", [address, "latest"])

    def eth(self, address):
        return int(self.rpc("eth_getBalance", [address, "latest"]), 16)

    def usdc(self, address):
        return self.call(ARB_USDC, "balanceOf(address)", bytes(12) + bytes.fromhex(address[2:]))


# ── IBridgeWithdrawalVerifier.verifyWithdrawal, called directly ─────────────

# The fields of WithdrawalPublicInputs, in the order of the struct and of the twelve public
# instances a withdrawal proof carries (proof_event_*.json, public_instances_hex).
WITHDRAWAL_PUB_FIELDS = ("tokenId", "amount", "recipientHi", "recipientLo", "dstChainId", "senderAccFr",
                         "dappFr", "accFr", "nullifier", "finalRoot", "anchorLayer", "dstBridge")
VERIFY_WITHDRAWAL = "verifyWithdrawal(bytes,(" + ",".join(["uint256"] * len(WITHDRAWAL_PUB_FIELDS)) + "))"


def withdrawal_pub(instances_hex):
    """The public inputs of a withdrawal proof by name: each instance is a 32-byte little-endian
    field element."""
    assert len(instances_hex) == len(WITHDRAWAL_PUB_FIELDS), f"{len(instances_hex)} public instances"
    values = [bytes.fromhex(h.removeprefix("0x")) for h in instances_hex]
    assert all(len(v) == 32 for v in values), "a public instance is not 32 bytes"
    return {name: int.from_bytes(v, "little") for name, v in zip(WITHDRAWAL_PUB_FIELDS, values)}


def verify_withdrawal_args(proof, pub):
    """The ABI-encoded arguments of verifyWithdrawal(bytes proof, WithdrawalPublicInputs pub): the
    offset of `proof` past the head, the twelve words of the static struct, then the length of
    `proof` and its bytes padded to a whole word."""
    head = (1 + len(WITHDRAWAL_PUB_FIELDS)) * 32
    words = [head, *(pub[name] for name in WITHDRAWAL_PUB_FIELDS), len(proof)]
    return b"".join(w.to_bytes(32, "big") for w in words) + proof + bytes(-len(proof) % 32)


def tampered(proof, at=1000):
    """`proof` with one bit of byte `at` flipped. The first 25 words (800 bytes) are the
    accumulator, the public inputs and the key digest, which the adapter compares before it
    verifies anything: a change past them is refused by the SNARK verifier alone."""
    assert 800 <= at < len(proof), f"offset {at} is not inside the SNARK part of a {len(proof)}-byte proof"
    return proof[:at] + bytes([proof[at] ^ 0x01]) + proof[at + 1:]


def abi_bool(raw):
    """The bool an eth_call returned: exactly one 32-byte word that is 0 or 1. Anything shorter,
    longer or other is not an answer of the verifier."""
    assert isinstance(raw, str) and raw.startswith("0x") and len(raw) == 2 + 64, f"not one ABI word: {raw!r}"
    value = int(raw, 16)
    assert value in (0, 1), f"not an ABI bool: {raw!r}"
    return value == 1


# ── secp256k1, to tie the deployer key to its address ───────────────────────

_P = 2**256 - 2**32 - 977
_G = (0x79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798,
      0x483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8)


def _add(a, b):
    if a is None:
        return b
    if b is None:
        return a
    if a[0] == b[0] and (a[1] + b[1]) % _P == 0:
        return None
    lam = (3 * a[0] * a[0] * pow(2 * a[1], -1, _P) if a == b else (b[1] - a[1]) * pow(b[0] - a[0], -1, _P)) % _P
    x = (lam * lam - a[0] - b[0]) % _P
    return x, (lam * (a[0] - x) - a[1]) % _P


def evm_address(private_key_hex):
    k, r, pt = int(private_key_hex, 16), None, _G
    while k:
        if k & 1:
            r = _add(r, pt)
        pt, k = _add(pt, pt), k >> 1
    return "0x" + keccak256(r[0].to_bytes(32, "big") + r[1].to_bytes(32, "big"))[-20:].hex()


# ── the run's deployer on Arbitrum Sepolia ──────────────────────────────────

class Deployer:
    """The run's deployer and depositor on Arbitrum Sepolia. Each local network has its own, so
    that runs side by side never share a nonce: keccak256 of the shared key
    ARBITRUM_SEPOLIA_E2E_PRIVATE_KEY and `local-network-<network>`, the way jobs/common.sh
    derives the relayer keys. The `top-up` job funds it from the shared key (test_13); its
    own relayer, withdrawal and burner keys are derived from it in turn. A run without a
    network deploys with the shared key itself."""

    def __init__(self):
        self.shared_key = env("ARBITRUM_SEPOLIA_E2E_PRIVATE_KEY").strip()
        self.shared_address = env("ARBITRUM_SEPOLIA_E2E_ADDRESS").lower()
        if NET:
            raw = bytes.fromhex(self.shared_key.removeprefix("0x").removeprefix("0X"))
            self.key = "0x" + keccak256(raw + f"local-network-{NET}".encode()).hex()
        else:
            self.key = self.shared_key
        self.address = evm_address(self.key)


# ── session fixtures ────────────────────────────────────────────────────────

class Context(dict):
    """What one test hands the next: addresses, hashes, balances."""


@pytest.fixture(scope="session")
def ctx():
    return Context()


@pytest.fixture(scope="session")
def sha():
    return env("CI_COMMIT_SHA")


@pytest.fixture(scope="session")
def ph():
    return ProverHost()


@pytest.fixture(scope="session")
def an(sha):
    return LocalNet(sha)


@pytest.fixture(scope="session")
def arb():
    return Arbitrum()


@pytest.fixture(scope="session")
def deployer():
    return Deployer()


@pytest.fixture(scope="session", autouse=True)
def lease_heartbeat(request):
    """The local network's host lease outlives the run-test step only while renewed: from the
    first test on, at once and every 300 s, so that no wait (the build queue of test_11 among them)
    lets it age out to a run waiting for the network. Once the lease is another run's, this run
    stops: LEASE_LOST is set, its tunnels close and its jobs on the prover host go down. With no
    local network named (E2E_HOST unset: test_00_helpers.py run by hand) there is none to renew."""
    if not os.environ.get("E2E_HOST"):
        yield None
        return
    an, ph = request.getfixturevalue("an"), request.getfixturevalue("ph")
    # The pick-network step names the lease (bridge-pr<N>-<pipeline>). Without it (pytest run by
    # hand, or a branch's own old form) the lease is renewed as before and a refusal is not acted on.
    named = bool(os.environ.get("LEASE_ID"))
    lease = os.environ.get("LEASE_ID") or f"bridge-{os.environ.get('CI_PIPELINE_NUMBER', 'manual')}"
    stop = threading.Event()

    def lost():
        LEASE_LOST.set()
        print(f"\n!!! the lease {lease} of network {NET or '(none)'} belongs to another run now: stopping", flush=True)
        for p in TUNNELS:
            p.terminate()
        for r in CURRENT_RUN:
            ph("down", r.name, check=False)

    def ours():
        try:
            return an.renew_lease(lease)
        except Exception as e:  # noqa: BLE001 - a renewal that does not get through is retried
            print(f"\n  (renewing the lease failed: {e})", flush=True)
            return True

    def heartbeat():
        if not ours() and named:
            return lost()
        while not stop.wait(300):
            if not ours() and named:
                return lost()
    threading.Thread(target=heartbeat, daemon=True).start()
    yield lease
    stop.set()


@pytest.fixture(scope="session")
def run(ph, an, sha):
    r = Run(ph, sha)
    print(f"\nrun {r.name}: logs on the prover host in run-logs/{r.name}/")
    CURRENT_RUN.append(r)
    stop = threading.Event()

    def beat():
        try:
            ph("heartbeat", r.name, check=False, timeout=60)
        except Exception as e:  # noqa: BLE001 - one missed beat of fifteen is no harm
            print(f"\n  (heartbeat to the prover host failed: {e})", flush=True)

    def heartbeat():  # the prover host removes a run silent for half an hour (ci-entry clean)
        beat()
        while not stop.wait(120):
            beat()
    threading.Thread(target=heartbeat, daemon=True).start()
    yield r
    stop.set()
    for job in ("lc-prove", "lc-bootstrap", "lc-flip", "lc-relayer", "relayer", "anchors", "deposit-relayer", "cli-deposit",
                "burst-deposit", "relayer-state"):
        text = r.log(job, 80)
        if text:
            print(f"\n----- {job} (last 80 lines)\n{text}")
    print(ph("down", r.name, check=False))


@pytest.fixture(scope="session")
def tunnels(an, ph):
    """nginx0, the history-only GraphQL server and node0..4 of the local network, through this
    runner, on the prover host's loopback at this network's ports (`prover_ports`: 28100 + 10*k
    and the six after it for network ik), where the dispatcher's proxies pick them up. The
    history-only server listens on 127.0.0.1:3001 of the local-network host and is
    127.0.0.1:18081 here."""
    nginx, qhistory, nodes = prover_ports(NET)
    fwd, rev = ["-L", "127.0.0.1:18080:127.0.0.1:80"], ["-R", f"127.0.0.1:{nginx}:127.0.0.1:18080"]
    fwd += ["-L", "127.0.0.1:18081:127.0.0.1:3001"]
    rev += ["-R", f"127.0.0.1:{qhistory}:127.0.0.1:18081"]
    for n in range(5):
        fwd += ["-L", f"127.0.0.1:1860{n}:node{n}:8600"]
        rev += ["-R", f"127.0.0.1:{nodes[n]}:127.0.0.1:1860{n}"]
    procs = [an.tunnel(fwd), ph.tunnel(rev)]
    TUNNELS.extend(procs)
    time.sleep(5)
    for p in procs:
        assert p.poll() is None, (
            f"an ssh tunnel did not come up: a port held by an earlier run of network {NET or '(none)'}, or "
            f"127.0.0.1:{nginx}-{nodes[-1]} missing from the CI key's permitlisten on the prover host "
            "(prover-host/permitlisten.sh prints the list)")
    yield procs
    for p in procs:
        p.terminate()
