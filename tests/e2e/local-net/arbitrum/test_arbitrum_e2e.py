"""Arbitrum Sepolia e2e: a fresh AckiNackiBridge on Arbitrum Sepolia, 2 USDC and 3 NACKL
deposited through it to the local Acki Nacki network, and USDC and 5 NACKL withdrawn, all
paid by the relayers, every step of the CLI's own. `ackinacki-bridge deposit send` makes each
deposit and stops once it is confirmed; the deposit relayer finalizes it.
`ackinacki-bridge withdraw send` makes each burn; daemon-withdraw-live finds both, proves them
and pays them out with withdrawByProof. Then the CLI proves each transfer again —
`deposit proof --tx-hash`, `withdraw proof --tx-hash` — and finds it finalized or paid when it
sends: success, already_finalized and already_paid.

Two more deposits, 0.01 USDC each, go through EventBurst, a contract that emits a burst of logs
and then deposits in the same transaction, so the bridge's Deposit log sits behind them in the
receipt and the receipt check on Acki Nacki costs more. Behind 110 logs the deposit relayer still
finalizes by an external message; behind 200 the check no longer fits an external message's gas
credit, and the relayer sends finalizeDeposit from the operator's wallet, which pays for it. The
USDC withdrawal takes back everything the three USDC deposits brought, 2.02 USDC, and these two
deposits are checked only after it is paid: a failure in them must not leave the run's USDC in its bridge.

Nothing is accepted by hand. The one trusted input on the Acki Nacki side is the Sepolia
light client's committee, proven from the beacon chain and set once (section 5); then the
owner's anchor and rotation powers are switched off and asserted off. From there Sepolia
blocks are accepted only through the light client's proofs, and Arbitrum blocks only through
ArbitrumBlockVerifier from those Sepolia blocks.

The run is ordered for time. The bridge's genesis is the network's start (seq_no 0), so it is
deployed and the deposit sent as soon as the network is up; the light client is set up while
the deposit waits for its Arbitrum assertion (half an hour at least), and daemon-live proves
the network's 16384-block bundles from the start. The withdrawal does not wait for the deposit:
its USDC are minted by the owner for 421614 and burned right away, so the burn lands in the
first bundle, and daemon-withdraw-live pays it out of what the USDC deposits brought. The NACKL
burn locks its 5 NACKL on the Acki Nacki bridge before the NACKL deposit is finalized, which
unlocks 3 of them.

The tests run in file order and pytest stops at the first failure (-x): each one is a step
of the scenario and asserts what that step must have produced, from the chains or from the
logs of the job that did it. A failure names the step, what it waited for and the tail of
the log; every log of the run stays on the prover host in run-logs/<run>/.
"""

import hashlib
import json
import os
import re
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone

from conftest import (ARB_AAVE_POOL, ARB_AUSDC, ARB_CHAIN, ARB_ROLLUP, ARB_USDC, NET, PERIOD_SLOTS, REPO,
                      SEPOLIA_BEACON_GENESIS, SEPOLIA_CHAIN, SLOT_SECS, VERIFY_WITHDRAWAL, Attempts,
                      abi_bool, deposit_log, env, evm_address, field, given_up, keccak256, kv, log_lines,
                      tail, tampered, unsettled, usdc_owed, verify_withdrawal_args, wait_for, withdrawal_pub)

AMOUNT = 2_000_000          # base units: the CLI's USDC deposit, 2 USDC
# The run's deployer gets gas from the shared key once it has less than DEPLOYER_ETH_MIN: up to
# DEPLOYER_ETH. A network's first run takes ~0.006 (a bridge, NACKL, EventBurst, the relayers'
# gas, the deposits); a later one ~0.002, its relayer keys being funded already.
DEPLOYER_ETH_MIN = 6 * 10**15
DEPLOYER_ETH = 9 * 10**15
NACKL = 1_000_000_000
NACKL_SUPPLY = 1000 * NACKL
NACKL_OUT = 5 * NACKL
NACKL_IN = 3 * NACKL
BURST_AMOUNT = 10_000       # base units: each of the two deposits behind a burst of logs, 0.01 USDC
EVENTS_EXTERNAL = 110       # logs before a deposit an external message still finalizes
# Logs before a deposit only the operator's wallet can pay for: its receipt check is estimated
# about a quarter over an external message's gas credit, and its finalizeDeposit about a third
# under the size the relayer allows a message.
EVENTS_WALLET = 200
WITHDRAW_AMOUNT = AMOUNT + 2 * BURST_AMOUNT   # what the three USDC deposits bring; the withdrawal takes it back
# The two deposits behind a burst of logs: how each is finalized, and the logs before it.
BURSTS = (("external", EVENTS_EXTERNAL), ("wallet", EVENTS_WALLET))
# deposit-relayer's log line for a finalizeDeposit it sent from the wallet.
HANDED = "handed finalizeDeposit from the operator's wallet to the node"
# How long burst-deposit may run: it bounds each transaction it sends (cast send --timeout 300) and
# sends four, the contract's deployment included.
BURST_JOB_SECS = 1500
GENESIS_SECS = 600          # the genesis at seq_no 0 reads only the BK set from the chain
ANCHOR_SECS = 7200          # one or two Arbitrum Sepolia assertion intervals, plus the parent block
COVERAGE_SECS = 7800        # the next 16384-block boundary (~90 min) and its proof
LC_PROOF_SECS = 3600        # the step key's generation, or one light-client step proof
RUN_SECS = 2 * 3600         # how long a run may take, for the committee-period check (green runs: ~104 min)
# What a run still needs after its queues (the build of test_11, the shared key's lock of test_13):
# checked again at the end of test_13, before the run spends anything on Arbitrum Sepolia.
REST_SECS = 105 * 60
# What eth-lc-relayer logs once Sepolia's committee period has moved on: with no rotate proof and no
# manual committee update in the e2e, its light client cannot follow, and no later Sepolia block is accepted.
PERIOD_ENDED = "committee period advanced"
# The local network's GraphQL behind nginx0, on this runner's end of the tunnels fixture.
GRAPHQL = "http://127.0.0.1:18080/graphql"
# The history-only GraphQL server (history-gql-on-host.sh), on this runner's end of the tunnels:
# the block manager's history proofs store and an empty main database.
GRAPHQL_HISTORY = "http://127.0.0.1:18081/graphql"
HISTORY_SECS = 300          # the history-only server's start, and the store reaching block 128
NET_UP_WAIT_SECS = 5400     # for a place on the prover host while three other runs are up there
# Thread 0, as the prover names it (DEFAULT_THREAD_ID_HEX).
THREAD0 = "0" * 68
# Block 128 with its history proofs: the first L1 root, which the witness of a withdrawal
# anchored at layer 2 reads; the store has to hold the chain from there.
Q_BLOCK_128 = ('{ blockchain { blockByHeight(thread_id: "%s", height: 128) '
               '{ height history_proofs { layer root_hash } } } }' % THREAD0)
# The latest block of the main database: none on the history-only server.
Q_LAST_BLOCK = "{ blockchain { blocks(last: 1) { edges { node { seq_no } } } } }"


# ── 0 · the run ─────────────────────────────────────────────────────────────


def test_00_clean_previous_deployment(ph):
    """Every earlier deployment of this local network is gone; earlier runs' logs stay, and so
    do the runs of the other networks."""
    # An older dispatcher takes no network: its `clean` would remove every run on the host.
    assert not NET or ph("ping").strip().endswith("networks"), (
        "the prover host's ci-entry predates the numbered local networks: install the current "
        "tests/e2e/local-net/prover-host/ci-entry there first")
    first = ph("clean", NET) if NET else ph("clean")
    print(f"  network {NET or '(none)'}: " + first.strip())
    again = (ph("clean", NET) if NET else ph("clean")).strip()
    assert re.search(r"removed containers=0 networks=0 run-dirs=0", again), \
        f"a second clean still found something: {again}"


def test_01_deployer_key_matches_its_address(arb, ctx, deployer):
    """The key in ARBITRUM_SEPOLIA_E2E_PRIVATE_KEY signs for ARBITRUM_SEPOLIA_E2E_ADDRESS. The
    run's deployer (this network's own key, derived from it) holds gas and at least the 2.02 USDC
    the round trip moves, or the shared key has what test_13 tops it up with."""
    shared = deployer.shared_address
    assert evm_address(deployer.shared_key) == shared, \
        "ARBITRUM_SEPOLIA_E2E_PRIVATE_KEY is not the key of ARBITRUM_SEPOLIA_E2E_ADDRESS"
    address = deployer.address
    eth, usdc = arb.eth(address), arb.usdc(address)
    print(f"  deployer of network {NET or '(none)'} {address}: {eth / 1e18:.5f} ETH, {usdc / 1e6} USDC")
    if NET:
        shared_eth, shared_usdc = arb.eth(shared), arb.usdc(shared)
        print(f"  shared key {shared}: {shared_eth / 1e18:.5f} ETH, {shared_usdc / 1e6} USDC")
        if eth < DEPLOYER_ETH_MIN:
            assert shared_eth >= DEPLOYER_ETH - eth + 10**15, (
                f"the shared key {shared} has {shared_eth / 1e18} ETH on Arbitrum Sepolia; this network's "
                f"deployer needs {(DEPLOYER_ETH - eth) / 1e18} from it")
        if usdc < WITHDRAW_AMOUNT:
            assert shared_usdc >= WITHDRAW_AMOUNT - usdc, (
                f"the shared key {shared} has {shared_usdc / 1e6} USDC on Arbitrum Sepolia; this network's "
                f"deployer needs {(WITHDRAW_AMOUNT - usdc) / 1e6} from it (tests/e2e/local-net/README.md, "
                "funding)")
    else:
        assert eth >= 5 * 10**15, f"{address} has {eth / 1e18} ETH on Arbitrum Sepolia; a run needs ~0.005"
        assert usdc >= WITHDRAW_AMOUNT, \
            f"{address} has {usdc / 1e6} USDC on Arbitrum Sepolia; the run moves {WITHDRAW_AMOUNT / 1e6}"
        ctx.update(usdc_before=usdc)
    ctx.update(address=address)


# ── 1 · the network ─────────────────────────────────────────────────────────


def committee_left(needed):
    """Asserts that the Sepolia sync committee stays the same for `needed` more seconds."""
    slot = int((time.time() - SEPOLIA_BEACON_GENESIS) // SLOT_SECS)
    left = (PERIOD_SLOTS - slot % PERIOD_SLOTS) * SLOT_SECS
    change = datetime.fromtimestamp(time.time() + left, timezone.utc)
    print(f"  Sepolia period {slot // PERIOD_SLOTS}, next committee at {change:%F %H:%M} UTC")
    assert left > needed, (f"the Sepolia sync committee changes in {left // 60} min, at {change:%H:%M} UTC; "
                           f"start the run after that")


def test_02_no_sepolia_committee_change_during_the_run():
    """The Sepolia sync committee stays the same for the whole run. The light client follows a
    new committee only through a rotate proof, which the e2e does not run, or by the owner's hand,
    which test_54 forbids: a run across the change would stall at the deposit's anchor."""
    committee_left(RUN_SECS)


def test_03_beacon_source_is_available_before_the_build(ph):
    """Authenticate a fresh pin without waiting for a build or sending funds."""
    print("  " + ph("beacon-preflight").strip())


def test_10_local_network_bridge_active(an):
    """The zerostate bridge is up at the version this commit ships."""
    got = an("bridge")
    assert got.get("BRIDGE_ACTIVE") == "true", f"eccBridge is not Active: {got}"
    assert got.get("BRIDGE_VERSION") == "1.24.0", f"eccBridge is {got.get('BRIDGE_VERSION')}, not 1.24.0"


def test_11_build_on_prover_host(ph, sha):
    """The commit's binaries, built once per commit on the prover host: after up to 90 minutes in
    the queue behind other networks' builds, one at a time."""
    print("  " + ph("build", sha, timeout=7800).strip().splitlines()[-1])


def test_11b_history_only_graphql_serves_the_store(an, tunnels):
    """A second GraphQL server on the local network has only the block manager's history proofs
    store: it serves block 128 with its history proofs, and its main database holds no block,
    while the network's own server has them. A block it returns can only come from the store."""
    got = an.history_gql()
    assert got.get("HISTORY_GQL") == "started", got
    print(f"  q_server_history from {got.get('HISTORY_GQL_IMAGE')}")
    # `docker compose up -d` returns before the server listens: a refused connection is "not yet".
    block = Attempts(lambda: graphql(Q_BLOCK_128, GRAPHQL_HISTORY), block_128_served)
    # q_server_history starts its GraphQL server only once the block manager has written the
    # store: a block manager that never writes one leaves the port answering nothing.
    wait_for("the history-only GraphQL serves block 128 from the store", block, HISTORY_SECS,
             log=lambda: (f"{block.last}\nq_server_history serves nothing until the block manager has "
                          "written bm-history-proofs.db; its log on the local-network host is "
                          "logs/q_server_history/qserver.log"))
    empty = Attempts(lambda: graphql(Q_LAST_BLOCK, GRAPHQL_HISTORY), lambda a: last_block_edges(a) == [])
    assert empty(), ("the history-only server has a main database with blocks, or does not answer "
                     f"the question: it is not history-only\n{empty.last}")
    main = graphql(Q_LAST_BLOCK)
    assert last_block_edges(main), f"the network's own GraphQL serves no block: {main}"


def test_12_prover_host_reaches_the_network(ph, run, tunnels):
    """Through the tunnels and the proxies, the jobs see GraphQL and every node; and behind
    qhistory they see the history-only server, not the network's own."""
    busy = ["no answer yet"]

    def up():
        p = ph.run("net-up", run.name, run.sha)
        if p.returncode == 75:  # "busy": the prover host has as many runs as it takes
            busy[0] = p.stdout.strip()
            return None
        assert p.returncode == 0, f"prover host `net-up` exited {p.returncode}: {p.stderr.strip()[-2000:]}"
        return p.stdout.strip()
    print("  " + wait_for("a place on the prover host (it takes three runs at once)", up, NET_UP_WAIT_SECS,
                          interval=60, log=lambda: busy[0]))
    run.job("probe")
    run.finish("probe", 120)
    got = kv(run.get("probe.env"))
    assert got.get("GRAPHQL_OK") == "true", "GraphQL behind nginx0 does not answer\n" + tail(run.log("probe"))
    closed = [n for n in range(5) if got.get(f"NODE{n}_8600") != "open"]
    assert not closed, f"node REST ports closed: {closed}"
    block = probe_answer(run, "probe-history-128.json")
    assert block is not None and block_128_served(block), (
        "the jobs do not reach qhistory, or it does not serve block 128: install the current "
        "tests/e2e/local-net/prover-host/ci-entry on the prover host\n"
        f"{run.get('probe-history-128.json')[:500]}\n" + tail(run.log("probe")))
    blocks = probe_answer(run, "probe-history-blocks.json")
    assert blocks is not None and last_block_edges(blocks) == [], (
        "qhistory leads to a server with a main database: the proxy points at the wrong port\n"
        f"{run.get('probe-history-blocks.json')[:500]}")
    blocks = probe_answer(run, "probe-nginx0-blocks.json")
    assert blocks is not None and last_block_edges(blocks), (
        f"nginx0 serves no blocks\n{run.get('probe-nginx0-blocks.json')[:500]}")


def test_13_deployer_funded(run, arb, ctx, deployer):
    """This network's deployer has gas and the 2.02 USDC: the `top-up` job sends what it lacks
    from the shared key, one network at a time (a lock on the prover host), so the shared key's
    nonce is never raced by a run on another network."""
    if not NET:
        return
    run.job("top-up", stdin=deployer.shared_key, TO=deployer.address,
            ETH_MIN=str(DEPLOYER_ETH_MIN), ETH_TARGET=str(DEPLOYER_ETH), USDC_MIN=str(WITHDRAW_AMOUNT))
    run.finish("top-up", 2400)
    got = kv(run.get("top-up.env"))
    print("  " + " ".join(f"{k}={v}" for k, v in got.items()))
    eth, usdc = int(got["DEPLOYER_ETH_WEI"]), int(got["DEPLOYER_USDC"])
    assert eth >= DEPLOYER_ETH_MIN, f"{deployer.address} has {eth / 1e18} ETH after the top-up"
    assert usdc >= WITHDRAW_AMOUNT, f"{deployer.address} has {usdc / 1e6} USDC after the top-up"
    # The public RPC answers from more than one node: wait until the one this runner reaches shows
    # the top-up too, so the USDC the round trip ends with is compared with the right start.
    seen = Attempts(lambda: (arb.eth(deployer.address), arb.usdc(deployer.address)),
                    lambda b: b[0] >= eth and b[1] == usdc)
    wait_for("Arbitrum Sepolia shows the deployer's top-up to this runner", seen, 300, interval=5,
             log=lambda: f"last read (wei, USDC base units): {seen.last}")
    ctx.update(usdc_before=usdc)


def test_14_no_sepolia_committee_change_for_the_rest_of_the_run(run):
    """The build queue of test_11 and the shared key's lock of test_13 may have taken their time:
    the committee window is checked again for the rest of the run, before anything is deployed."""
    committee_left(REST_SECS)
    run.job("lc-trust-preflight")
    run.finish("lc-trust-preflight", 600)


# ── 2 · contracts ───────────────────────────────────────────────────────────


def graphql(query, url=GRAPHQL):
    """The answer of the local network's GraphQL at `url` to `query`, errors included."""
    req = urllib.request.Request(url, json.dumps({"query": query}).encode(),
                                 {"content-type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=30) as answer:
            return json.load(answer)
    except urllib.error.HTTPError as e:  # a query the schema refuses can come back as HTTP 400
        body = e.read()
        try:
            return json.loads(body)
        except ValueError:
            raise AssertionError(f"GraphQL answered HTTP {e.code}: {body[:500]!r}") from e


def test_20_genesis_from_the_network(run, ctx, tunnels):
    """The bridge's genesis is the network's own start, seq_no 0, at L2 anchoring as the live
    relayer runs: zero anchor, and the BK set at 0 read from the network's GraphQL (genesis.sh).
    Nothing waits for a key block, so the bridge is deployed and the deposit sent right away."""
    # compute_bridge_anchors and daemon-live take the BK set from blockchain.latestBkSet: a
    # gql-server without it fails them both, so say that here instead of in a job log.
    got = graphql("{ blockchain { latestBkSet { height } } }")
    errors = [e.get("message", "") for e in got.get("errors") or []]
    assert not errors, ("the local network's GraphQL refuses blockchain.latestBkSet, which "
                        f"compute_bridge_anchors and daemon-live need (gql-server >= 1.5.0): {errors}")
    print(f"  blockchain.latestBkSet: {((got.get('data') or {}).get('blockchain') or {}).get('latestBkSet')}")
    run.job("genesis")
    run.finish("genesis", GENESIS_SECS)
    g = kv(run.get("genesis.env"))
    assert int(g["GENESIS_SEED_SEQNO"]) == 0 and int(g["BUNDLE_STRIDE"]) == 16384, g
    assert int(g["GENESIS_PREV_MAX_LEVEL_LAYER_HASH"], 16) == 0 and int(g["GENESIS_LAST_BK_SET_UPDATE_SEQNO"]) == 0, g
    assert int(g["GENESIS_BK_SET_COMMITMENT"], 16) != 0, g
    ctx.update(genesis=g)


def test_21_evm_contracts_deployed(run, arb, ctx, deployer):
    """A new AckiNackiBridge and its oracle and four verifiers have code on Arbitrum Sepolia,
    and the bridge holds the configuration this run gave it."""
    run.job("deploy", stdin=deployer.key)
    run.finish("deploy", 1200)
    evm = kv(run.get("evm.env"))
    bridge = evm["BRIDGE_ADDRESS"]
    print(f"  AckiNackiBridge https://sepolia.arbiscan.io/address/{bridge}")
    contracts = {"AckiNackiBridge": bridge, **{k[5:]: v for k, v in evm.items() if k.startswith("ADDR_")}}
    assert len(contracts) >= 6, f"expected the bridge, the oracle and four verifiers: {contracts}"
    empty = [name for name, a in contracts.items() if arb.code(a) in ("0x", "")]
    assert not empty, f"no code at {empty}"
    g = ctx["genesis"]
    assert arb.call(bridge, "usdc()") == int(ARB_USDC, 16), "the bridge does not take Circle's USDC"
    assert arb.call(bridge, "bundleStride()") == int(g["BUNDLE_STRIDE"])
    assert arb.call(bridge, "bridgeWithdrawalAccFr()") == int("1a" * 32, 16)
    nackl = evm["NACKL_ADDRESS"]
    assert arb.code(nackl) not in ("0x", ""), f"no code at the NACKL token {nackl}"
    assert arb.call(nackl, "owner()") == int(bridge, 16), "the bridge is not the NACKL token's minter"
    assert arb.call(nackl, "decimals()") == 9
    assert arb.words(bridge, "tokenInfo(uint32)", (1).to_bytes(32, "big"))[0] == int(nackl, 16), \
        "the bridge does not list the NACKL token under id 1"
    ctx.update(bridge=bridge, deploy_block=int(evm["BRIDGE_DEPLOY_BLOCK"]), nackl=nackl)


def test_22_l2_verifier_deployed(an, ctx):
    """The bridge deploys ArbitrumBlockVerifier for Arbitrum Sepolia from the zerostate's code."""
    got = an("verifier", ARB_CHAIN, SEPOLIA_CHAIN, ARB_ROLLUP)
    assert got.get("VERIFIER", "").startswith("0:"), f"getL2Verifier({ARB_CHAIN}) records no verifier: {got}"
    assert int(got["VERIFIER_PARENT"]) == SEPOLIA_CHAIN, got
    assert (int(got["VERIFIER_L2"]), int(got["VERIFIER_L1"])) == (ARB_CHAIN, SEPOLIA_CHAIN), got
    assert int(got["VERIFIER_ROLLUP"], 16) == int(ARB_ROLLUP, 16), got
    ctx["verifier"] = got["VERIFIER"]


def test_23_trust_set(an, arb, ctx):
    """Acki Nacki trusts the new bridge for 421614, and the bridge holds the genesis anchor."""
    got = an("trust", ctx["bridge"], ctx["nackl"])
    assert got.get("TOKEN_REGISTERED") == "true", "AN USDC token lane is not registered"
    assert got.get("NACKL_REGISTERED") == "true", "AN NACKL token lane is not registered"
    assert got.get("TRUSTED") == "true", f"isTrustedL1Bridge({ARB_CHAIN}, bridge) is false after setTrustedL1Bridge"
    assert int(got.get("EVM_BRIDGE", "0"), 16) == int(ctx["bridge"], 16), \
        f"getEvmBridge({ARB_CHAIN}) is {got.get('EVM_BRIDGE')} after setEvmBridge, want {ctx['bridge']}"
    g = ctx["genesis"]
    assert arb.call(ctx["bridge"], "storedBkSetCommitment()") == int(g["GENESIS_BK_SET_COMMITMENT"], 16)
    assert arb.call(ctx["bridge"], "storedPrevMaxLevelLayerHash()") == int(g["GENESIS_PREV_MAX_LEVEL_LAYER_HASH"], 16)
    assert arb.call(ctx["bridge"], "storedLastSeenBlockSeqNo()") == int(g["GENESIS_SEED_SEQNO"])


# ── 3 · deposit services, right away ────────────────────────────────────────


def owner_keys():
    with open(os.path.join(env("ACKI_CONFIG"), "USDCBridge.keys.json")) as f:
        return f.read().replace("\n", "")


def test_30_sender_keys_funded(run, arb, deployer, ctx):
    """daemon-live has gas of its own for verifyBlock, daemon-withdraw-live for withdrawByProof:
    two keys, so neither shares the other's nonce."""
    run.job("fund", stdin=deployer.key)
    run.finish("fund", 600)
    f = kv(run.get("fund.env"))
    owner = arb.call(ctx["bridge"], "owner()")
    assert len({owner, int(f["RELAYER_ADDRESS"], 16), int(f["WITHDRAW_ADDRESS"], 16)}) == 3
    for role in ("RELAYER", "WITHDRAW"):
        assert arb.eth(f[f"{role}_ADDRESS"]) > 0, f"{role.lower()} {f[f'{role}_ADDRESS']} has no ETH"


def test_30a_operator_wallet_deployed(an, ctx):
    """The wallet the deposit relayer finalizes from when an external message cannot pay for the
    receipt check: an UpdateCustodianMultisigWallet_v2 of one custodian, funded by the giver."""
    got = an("relayer-wallet")
    assert "::" in got.get("WALLET", ""), f"no wallet address: {got}"
    assert int(got["WALLET_BALANCE"]) > 0, f"the wallet has no balance to send from: {got}"
    ctx.update(wallet=got["WALLET"], wallet_keys=an.cat(got["WALLET_KEYS"]).replace("\n", ""),
               wallet_balance=int(got["WALLET_BALANCE"]))


def test_31_deposit_services_started(run, ctx, deployer, an):
    """daemon-live, eth-lc-relayer arbitrum-anchors and deposit-relayer daemon start from their
    images and say so in their logs. arbitrum-anchors has to run before the deposit: it takes
    the slot proofs when the deposit's batch lands, a minute or two after the deposit. The
    deposit relayer finalizes the deposits, with the operator's wallet at hand: it checks the
    wallet before its first tick and exits if the check fails. Beside daemon-live,
    daemon-withdraw-live pays out every burn that names the run's bridge."""
    # Match fund.sh without handing the deployer's key to either daemon.
    raw = bytes.fromhex(deployer.key.removeprefix("0x").removeprefix("0X"))
    run.job("relayer", stdin="\n".join("0x" + keccak256(raw + role).hex() for role in (b"relayer", b"withdraw")))
    ctx["sender_keys"] = an.cat(an("sender-keys")["SENDER_KEYS"]).replace("\n", "")
    assert json.loads(ctx["sender_keys"])["public"] != json.loads(owner_keys())["public"]
    # The ARB_RPC secret, when set, follows the keys on the job's stdin: ci-entry logs every
    # command line, so a secret never travels as a job argument.
    anchors_rpc = os.environ.get("ANCHORS_ARB_RPC", "")
    run.job("anchors", stdin=ctx["sender_keys"] + ("\n" + anchors_rpc if anchors_rpc else ""))
    # Two lines of input: the sender keys for an external finalizeDeposit, then the wallet's.
    run.job("deposit-relayer", stdin=ctx["sender_keys"] + "\n" + ctx["wallet_keys"], WALLET=ctx["wallet"])
    # The texts relayer.rs logs at startup (`startup: bridge bundleStride matches`,
    # `daemon-live starting`); its later proving output pushes them out of a log tail fast.
    wait_for("daemon-live reads the bridge's bundle stride", lambda: "bundleStride matches" in run.log("relayer"),
             600, log=lambda: run.log("relayer", 200))
    wait_for("daemon-live starts its loop", lambda: "daemon-live starting" in run.log("relayer"),
             900, log=lambda: run.log("relayer", 200))
    wait_for("daemon-withdraw-live starts", lambda: "withdraw claimer starting" in run.log("relayer"),
             300, log=lambda: run.log("relayer", 200))
    # relayer.rs logs `startup: Cold — contract at genesis, bootstrapping policy=Explicit(0)`.
    assert "Explicit(0)" in run.log("relayer"), \
        "daemon-live did not start from the genesis seed\n" + tail(run.log("relayer", 200))
    wait_for("arbitrum-anchors finds the verifier", lambda: "ArbitrumBlockVerifier of Arbitrum Sepolia" in run.log("anchors"),
             300, log=lambda: run.log("anchors"))
    wait_for("arbitrum-anchors starts", lambda: "arbitrum-anchors starting" in run.log("anchors"),
             300, log=lambda: run.log("anchors"))
    wait_for("deposit-relayer starts its loop", lambda: "deposit daemon starting" in run.log("deposit-relayer"),
             600, log=lambda: run.log("deposit-relayer"))
    # What the daemon logs when it runs without a wallet.
    assert "no --an-wallet" not in run.log("deposit-relayer"), \
        "deposit-relayer started without the operator's wallet\n" + tail(run.log("deposit-relayer"))
    for job in ("relayer", "anchors", "deposit-relayer"):
        assert run.wait(job, 1) is None, f"{job} exited\n" + tail(run.log(job))


def test_32_recipient_multisig(an, ctx):
    """An empty multisig on Acki Nacki receives the CLI's deposit, and each of the two deposits
    behind a burst of logs has a recipient of its own: a balance then says which deposit was
    credited, and one credited twice cannot stand in for one not credited."""
    got = an("msig")
    ctx.update(msig=got["MSIG"], msig_account=got["MSIG_ACCOUNT"], msig_keys=an.cat(got["MSIG_KEYS"]))
    assert int(an("ecc", ctx["msig"])["ECC3"]) == 0
    for kind, _ in BURSTS:
        got = an("msig", kind)
        ctx.update({f"{kind}_msig": got["MSIG"], f"{kind}_account": got["MSIG_ACCOUNT"]})
        assert int(an("ecc", got["MSIG"])["ECC3"]) == 0


# ── 4 · deposits: ackinacki-bridge deposit send ─────────────────────────────


def block_128_served(answer):
    """Whether `answer` to Q_BLOCK_128 is block 128 with its history proofs."""
    if not isinstance(answer, dict):
        return False
    block = ((answer.get("data") or {}).get("blockchain") or {}).get("blockByHeight") or {}
    return block.get("height") == 128 and bool(block.get("history_proofs"))


def last_block_edges(answer):
    """The edges of `answer` to Q_LAST_BLOCK; None when it carries no such list."""
    if not isinstance(answer, dict):
        return None
    edges = (((answer.get("data") or {}).get("blockchain") or {}).get("blocks") or {}).get("edges")
    return edges if isinstance(edges, list) else None


def probe_answer(run, file):
    """A raw GraphQL answer the probe job left in `file`; None when it is empty or not JSON."""
    try:
        return json.loads(run.get(file))
    except ValueError:
        return None


def steps(run, log):
    """The CLI's --json step events so far in `log`: {step: (state, detail)} of the latest of each."""
    out = {}
    for line in run.log(log).splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        if isinstance(e, dict) and e.get("event") == "step":
            out[e["step"]] = (e["state"], e.get("detail", ""))
    return out


def summary(run, log, key):
    """The CLI's --json summary in `log`: the last JSON object that carries `key`."""
    for line in reversed(run.log(log).splitlines()):
        if line.startswith("{") and f'"{key}"' in line:
            try:
                return json.loads(line)
            except ValueError:
                continue
    raise AssertionError(f"no summary with {key} in {log}\n" + tail(run.log(log)))


def step_done(run, job, step, what, timeout):
    def check():
        state = steps(run, job).get(step, ("", ""))
        assert state[0] != "failed", f"{job}: step {step} failed: {state[1]}\n" + tail(run.log(job))
        code = run.wait(job, 1)
        assert code in (None, 0), f"{job} exited {code} before {step}\n" + tail(run.log(job))
        return state if state[0] in ("done", "skipped") else None
    return wait_for(what, check, timeout, log=lambda: run.log(job))


def test_39_beacon_pin_is_current_before_deposits(run):
    """Recheck the public pin after deployment queues, before any deposit is sent."""
    run.job("lc-trust-preflight")
    run.finish("lc-trust-preflight", 600)


def test_40_deposit_sent(run, ctx, deployer):
    """`deposit send` sends approve and deposit from the run's deployer."""
    run.job("cli-deposit", stdin=deployer.key,
            TOKEN="usdc", FROM=ctx["address"], TO=ctx["msig"], AMOUNT="2")
    state = step_done(run, "cli-deposit", "deposit", "the deposit transaction is sent", 900)
    print(f"  deposit https://sepolia.arbiscan.io/tx/{state[1]}")
    ctx.update(deposit_tx=state[1])


def test_41_deposit_event_received(run, arb, ctx):
    """TC-21. The deposit is mined, confirmed, and its Deposit event is found; `deposit send` ends
    there, with nothing sent to Acki Nacki. The bridge is on the AAVE market of 421614, and the
    deposit put part of its 2 USDC into the pool."""
    state = step_done(run, "cli-deposit", "evm_confirm", "the Deposit event is received", 900)
    assert state[1].startswith("depositId"), state
    run.finish("cli-deposit", 300)
    got = summary(run, "cli-deposit", "deposit")
    assert got["deposit"]["tx_hash"] == ctx["deposit_tx"] and got.get("confirmation") is None, got
    bridge = ctx["bridge"]
    assert arb.call(bridge, "aavePool()") == int(ARB_AAVE_POOL, 16), "the bridge is not on the AAVE pool of 421614"
    assert arb.call(bridge, "aUSDC()") == int(ARB_AUSDC, 16), "the bridge does not hold the aUSDC of 421614"
    supplied = arb.call(bridge, "suppliedPrincipal()")
    assert supplied > 0, "the deposit supplied nothing to AAVE"
    ctx.update(supplied=supplied)


def test_41a_burst_deposits_sent(run, arb, ctx, deployer):
    """Two more deposits through EventBurst, each with its Deposit log behind a burst of other
    logs in the receipt: 110 for the one an external message still finalizes, 200 for the one
    that needs the operator's wallet. They leave from the deployer's key, so only now, with the
    CLI's own deposit mined.

    This step never fails. The CLI's 2 USDC are in the bridge already, and a run stopped here
    would leave them and whatever these deposits added there: what went wrong is kept for
    test_80, after the withdrawal, and the withdrawal takes back what was really deposited. The
    job writes a deposit's transaction to burst.env only once it is mined and did not revert, so
    the amount is not taken from it: a deposit mined after its receipt read failed is in the bridge
    but not in burst.env. It is the bridge's USDC liabilities, read once the job has ended."""
    txs, error = {}, None
    try:
        run.job("burst-deposit", stdin=deployer.key,
                TO_EXTERNAL=ctx["external_account"], TO_WALLET=ctx["wallet_account"], AMOUNT=BURST_AMOUNT,
                EVENTS_EXTERNAL=EVENTS_EXTERNAL, EVENTS_WALLET=EVENTS_WALLET)
        code = run.wait("burst-deposit", BURST_JOB_SECS)
        sent = kv(run.get("burst.env"))
        txs = {kind: sent[f"BURST_TX_{kind.upper()}"] for kind, _ in BURSTS if f"BURST_TX_{kind.upper()}" in sent}
        if code is None:
            error = (f"the burst-deposit job still runs after {BURST_JOB_SECS} s, past the bound of its "
                     "transactions: a deposit it makes later is not in the withdrawal\n"
                     + tail(run.log("burst-deposit", 60)))
        elif code != 0:
            error = f"the burst-deposit job exited {code}\n" + tail(run.log("burst-deposit", 60))
        elif len(txs) != len(BURSTS):
            error = f"burst.env names the deposits {sorted(txs)}, not both"
    except Exception as e:  # nothing here may stop the run before the withdrawal
        error = f"{type(e).__name__}: {e}"
    try:
        deposited = usdc_owed(arb, ctx["bridge"])
    except Exception as e:  # the job's record is the next best count
        deposited = AMOUNT + BURST_AMOUNT * len(txs)
        error = (error + "\n" if error else "") + f"the bridge's USDC liabilities could not be read: {e}"
    ctx.update(burst_txs=txs, burst_error=error, withdraw_amount=deposited)
    for kind, tx in txs.items():
        print(f"  the {kind} deposit https://sepolia.arbiscan.io/tx/{tx}")
    print(f"  in the bridge: {deposited / 1e6} USDC" + (f"; NOT BOTH SENT, checked in test_80: {error}" if error else ""))


# ── 4b · withdrawals: burns on Acki Nacki, alongside the deposits ─────────


def usdc_text(base):
    """`base` USDC base units as the CLI's --amount takes them: 2020000 → 2.02."""
    return f"{base // 10**6}.{base % 10**6:06d}".rstrip("0").rstrip(".")


def test_42_withdrawal_multisig_funded(an, ctx):
    """A second multisig gets the USDC the owner mints with mintAndSendBridged for 421614, so the
    withdrawal runs alongside the deposits instead of after them: the bridge on Arbitrum Sepolia
    already holds what the USDC deposits brought, 2.02 USDC when all three were made, and the
    withdrawal takes all of it."""
    amount = ctx["withdraw_amount"]
    got = an("msig-funded", amount)
    ctx.update(wmsig=got["MSIG"], wmsig_keys=an.cat(got["MSIG_KEYS"]))
    assert int(an("ecc", ctx["wmsig"])["ECC3"]) == amount, \
        "the withdrawal multisig does not hold the USDC minted to it"


def test_42b_nackl_withdrawal_multisig_funded(an, ctx):
    """A third multisig gets 5 NACKL from the giver."""
    got = an("msig-nackl", NACKL_OUT)
    ctx.update(nmsig=got["MSIG"], nmsig_keys=an.cat(got["MSIG_KEYS"]))
    assert int(an("ecc", ctx["nmsig"])["ECC1"]) >= NACKL_OUT


def the_claim(run, ctx, amount):
    """daemon-withdraw-live's record of this run's burn of `amount` base units (its
    withdraw-claims.json, kept in /out), or None while it has not seen it. The relayer job,
    daemon-live and daemon-withdraw-live, must keep running: it ends as soon as either stops."""
    code = run.wait("relayer", 1)
    assert code is None, f"the relayer job (daemon-live or daemon-withdraw-live) exited {code}\n" + tail(run.log("relayer", 200))
    try:
        claims = json.loads(run.get("withdraw-claims.json"))
    except ValueError:
        return None
    for claim in claims.get("withdrawals", []):
        if (claim.get("recipient") or "").lower() == ctx["address"].lower() and claim.get("amount") == str(amount):
            return claim
    return None


def claim_reaches(run, ctx, amount, what, done, timeout):
    """Waits until `done(claim)`; the failure shows the claim and the tail of the relayer job's log."""
    def show():
        return f"claim: {the_claim(run, ctx, amount)}\n" + run.log("relayer", 200)
    return wait_for(what, lambda: (lambda c: c if c and done(c) else None)(the_claim(run, ctx, amount)),
                    timeout, log=show)


def test_43_burns_by_withdraw_send(run, an, ctx):
    """`withdraw send` burns the USDC and the 5 NACKL on Acki Nacki to the run's deployer,
    each from its multisig, and stops once the bridge's
    WithdrawalInitiated is captured: nothing is proven or sent to Arbitrum Sepolia."""
    sends = {"usdc": (ctx["wmsig"], ctx["wmsig_keys"], usdc_text(ctx["withdraw_amount"])),
             "nackl": (ctx["nmsig"], ctx["nmsig_keys"], str(NACKL_OUT // NACKL))}
    run.job("cli-withdraw-send", stdin="\n".join(keys.replace("\n", "") for _, keys, _ in sends.values()),
            TO=ctx["address"], SENDS="+".join(f"{t},{f},{a}" for t, (f, _, a) in sends.items()))
    run.finish("cli-withdraw-send", 900)
    for token, ecc in (("usdc", 3), ("nackl", 1)):
        got = summary(run, f"cli-withdraw-send-{token}", "burn")
        assert got["burn"]["token_id"] == ecc and got["proof"] is None and got["submit"] is None, got
        ctx[f"{token}_burn_tx"] = got["burn"]["an_tx"]
    assert int(an("ecc", ctx["wmsig"])["ECC3"]) == 0, "the multisig still holds the USDC it burned"


def test_44_withdrawal_found_by_the_relayer(run, ctx):
    """The bridge emits WithdrawalInitiated and daemon-withdraw-live finds both burns on its next polls:
    their recipient and amount are in its record, waiting for coverage."""
    usdc = claim_reaches(run, ctx, ctx["withdraw_amount"], "daemon-withdraw-live finds the USDC burn",
                         lambda c: c.get("block_seq_no") is not None, 600)
    nackl = claim_reaches(run, ctx, NACKL_OUT, "daemon-withdraw-live finds the NACKL burn",
                          lambda c: c.get("block_seq_no") is not None, 600)
    assert usdc["state"] == "pending" and nackl["state"] == "pending", (usdc, nackl)
    ctx.update(burn_seq_no=max(usdc["block_seq_no"], nackl["block_seq_no"]))


def test_45_nackl_locked_on_acki_nacki(an, ctx):
    """The NACKL burn locked the 5 NACKL on the Acki Nacki bridge, for 421614 and for this bridge."""
    got = an("nackl", ctx["bridge"])
    assert int(got["LOCKED"]) == NACKL_OUT, f"locked for 421614: {got}"
    assert int(got["LOCKED_TO"]) == NACKL_OUT, f"locked to the bridge: {got}"
    assert int(an("ecc", ctx["nmsig"])["ECC1"]) < NACKL_OUT, "the NACKL multisig still holds the 5 NACKL"


def test_46_nackl_deposit_sent(run, arb, ctx, deployer):
    """`deposit send --token nackl` deposits 3 of the NACKL the deployer holds to the recipient
    multisig and ends once it is confirmed."""
    at = arb.block()
    ctx["nackl_supply_before"] = arb.call(ctx["nackl"], "totalSupply()", block=at)
    ctx["nackl_minted_before"] = arb.words(ctx["bridge"], "nacklState()", block=at)[0]
    run.job("cli-deposit-nackl", stdin=deployer.key,
            FROM=ctx["address"], TO=ctx["msig"], AMOUNT=str(NACKL_IN // NACKL))
    run.finish("cli-deposit-nackl", 900)
    got = summary(run, "cli-deposit-nackl", "deposit")
    assert got.get("confirmation") is None, got
    ctx.update(nackl_deposit_tx=got["deposit"]["tx_hash"])


# ── 5 · the light client, while the deposit waits for its assertion ────────


def contract_vk_blob_sha256():
    """sha256 of the VK_BLOB the light client contract verifies step proofs with."""
    path = os.path.join(REPO, "contracts", "an", "exchange", "EthBeaconLightClient.sol")
    m = re.search(r'bytes constant VK_BLOB\s*=((?:\s*hex"[0-9a-fA-F]*")+)\s*;', open(path).read())
    assert m, f"no `bytes constant VK_BLOB` literal in {path}"
    return hashlib.sha256(bytes.fromhex("".join(re.findall(r'hex"([0-9a-fA-F]*)"', m.group(1))))).hexdigest()


def test_50_light_client_key_generated(run):
    """The light client's step proving key is generated once, before anything is deployed, and its
    VK is the one the light client contract verifies with. Every proof of the run reads it."""
    run.job("lc-keygen")
    run.finish("lc-keygen", LC_PROOF_SECS)
    got = kv(run.get("lc-keygen.env"))
    print(f"  proving key {int(got['LC_PK_BYTES']) / 2**30:.1f} GiB, VK blob sha256 {got['LC_VK_BLOB_SHA256']}")
    assert got["LC_VK_BLOB_SHA256"] == contract_vk_blob_sha256(), \
        "the generated step VK is not EthBeaconLightClient's VK_BLOB: its proofs would not verify"


def test_51_light_client_proof_started(run):
    """eth-lc-relayer prove-one starts proving the latest Sepolia finality update with that key:
    its committee is the light client's one trusted input."""
    run.job("lc-prove")
    time.sleep(30)
    assert run.wait("lc-prove", 1) in (None, 0), "lc-prove exited\n" + tail(run.log("lc-prove"))


def test_52_light_client_deployed(an, ctx):
    """The bridge deploys EthBeaconLightClient for Sepolia with a separate owner and no committee yet."""
    got = an("lightclient")
    assert "::" in got.get("LC", ""), f"getLightClient({SEPOLIA_CHAIN}) names no light client: {got}"
    assert int(got["LC_L1"]) == SEPOLIA_CHAIN, got
    ctx["lc_keys"] = an.cat(got["LC_KEYS"]).replace("\n", "")
    assert int(got["LC_OWNER"], 16) == int(json.loads(ctx["lc_keys"])["public"], 16), got
    assert len({json.loads(keys)["public"] for keys in (ctx["lc_keys"], ctx["sender_keys"], owner_keys())}) == 3
    assert an("lc", got["LC"]).get("LC_COMMITTEE") == "0x" + "0" * 64, "the light client has a committee already"
    ctx["lc"] = got["LC"]


def test_53_light_client_committee_set_once(run, an, ctx):
    """The committee lc-prove proved becomes the light client's, once, with the Gloas fork slot."""
    run.finish("lc-prove", LC_PROOF_SECS)
    proved = kv(run.get("lc.env"))
    assert int(proved["LC_COMMITMENT"], 16) != 0, proved
    run.job("lc-bootstrap", stdin=ctx["lc_keys"], LC=ctx["lc"])
    run.finish("lc-bootstrap", 900)
    committee = Attempts(lambda: an("lc", ctx["lc"]),
                         lambda state: state if int(state["LC_COMMITTEE"], 16) == int(proved["LC_COMMITMENT"], 16)
                         else None)
    got = wait_for("the light client records the proven committee", committee, 120, interval=3,
                   log=lambda: committee.last)
    assert int(got["LC_PERIOD"]) == int(proved["LC_PERIOD"]), (got, proved)
    assert got["LC_GLOAS_SET"] == "true" and int(got["LC_GLOAS_SLOT"]) == 11296768, got
    print(f"  committee of period {got['LC_PERIOD']}: {got['LC_COMMITTEE']}")
    ctx["lc_period"] = int(got["LC_PERIOD"])


def test_54_owner_cannot_accept_blocks_or_change_the_committee(run, an, ctx):
    """From here on no block is accepted by hand: the owner's anchors are off for Sepolia (the
    flip in lc-flip) and for Arbitrum Sepolia, and the light client's owner rotation is off."""
    run.job("lc-flip", stdin=ctx["lc_keys"] + "\n" + owner_keys(), LC=ctx["lc"])
    run.finish("lc-flip", 900)
    assert an("disable-owner-anchors", ARB_CHAIN).get("OWNER_ANCHORS") == "false", \
        f"isOwnerAnchorsEnabled({ARB_CHAIN}) is still true after disableOwnerAnchorsOn"
    wait_for("Sepolia owner anchors and rotation are disabled",
             lambda: an("owner-anchors", SEPOLIA_CHAIN).get("OWNER_ANCHORS") == "false"
             and an("lc", ctx["lc"]).get("LC_OWNER_ROTATION") == "false", 120, interval=3)


def test_55_light_client_relayer_started(run, an, ctx):
    """eth-lc-relayer starts, and the light client accepts its first Sepolia checkpoint."""
    run.job("lc-relayer", stdin=ctx["sender_keys"], LC=ctx["lc"])
    wait_for("eth-lc-relayer gets its first checkpoint accepted",
             lambda: "submitUpdate accepted" in run.log("lc-relayer"), LC_PROOF_SECS, log=lambda: run.log("lc-relayer"))
    got = an("lc", ctx["lc"])
    assert int(got["LC_UPDATES"]) >= 1 and int(got["LC_PERIOD"]) == ctx["lc_period"], got
    for job in ("lc-relayer", "relayer", "anchors"):
        assert run.wait(job, 1) is None, f"{job} exited\n" + tail(run.log(job))


# ── 6 · the deposits land ───────────────────────────────────────────────────


def test_60_light_client_accepts_spans(run):
    """arbitrum-anchors sends the light client the Sepolia blocks of the epoch an Arbitrum
    assertion landed in (submitAncestry), between the two checkpoints around it."""
    sent = "submitAncestry sent for the assertion's parent-chain block"

    def span_sent():
        lc = run.log("lc-relayer")
        assert PERIOD_ENDED not in lc, ("Sepolia's sync committee changed during the run: the light client "
                                        "stops there and the deposit's block cannot be anchored; run again\n"
                                        + tail(lc))
        return sent in run.log("anchors")
    wait_for("arbitrum-anchors gets a span accepted", span_sent, ANCHOR_SECS, log=lambda: run.log("anchors"))
    assert "no more submitAncestry" not in run.log("anchors"), \
        "arbitrum-anchors gave a span up: its block will never be accepted\n" + tail(run.log("anchors"))


def test_61_deposit_block_anchored(run, an, arb, ctx):
    """Wait for both deposit blocks before starting the credit timeout in test_62.
    The NACKL deposit follows the burns and can fall in a later Arbitrum assertion."""
    def deposit_block(tx):
        # Another backend of the public RPC may not have the receipt yet.
        receipt = Attempts(lambda: arb.receipt(tx), lambda r: (r or {}).get("blockHash"))
        block = wait_for(f"the block hash of {tx}", receipt, 300, interval=5, log=lambda: receipt.last)
        assert re.fullmatch(r"0x[0-9a-fA-F]{64}", block), f"invalid block hash for {tx}"
        return block

    usdc = deposit_block(ctx["deposit_tx"])
    nackl = deposit_block(ctx["nackl_deposit_tx"])

    def both_anchored():
        return all(an("accepted", ARB_CHAIN, block).get("ACCEPTED") == "true"
                   for block in (usdc, nackl))

    anchors = Attempts(both_anchored, bool)
    wait_for(f"the USDC ({usdc}) and NACKL ({nackl}) blocks are accepted on Acki Nacki",
             anchors, ANCHOR_SECS, log=lambda: run.log("anchors") + "\n" + anchors.last)
    # arbitrum-anchors logs the acceptance on its next tick, up to a tick after Acki Nacki has it.
    wait_for("arbitrum-anchors sees the block accepted",
             lambda: "the bridge accepts the deposit block" in run.log("anchors"), 120,
             log=lambda: run.log("anchors"))
    assert "proveBlock sent" in run.log("anchors"), \
        "arbitrum-anchors did not get the block accepted through proveBlock\n" + tail(run.log("anchors"))


def test_62_deposits_finalized_by_the_relayer(run, an, ctx):
    """The deposit relayer builds each deposit's receipt proof and finalizes it on Acki Nacki, and
    the vouchers credit the recipient: 2 USDC and 3 NACKL."""
    def credited():
        got = an("ecc", ctx["msig"])
        return int(got["ECC3"]) == AMOUNT and int(got["ECC1"]) == NACKL_IN
    wait_for("the deposit relayer finalizes both deposits and they are credited", credited, 1800,
             log=lambda: run.log("deposit-relayer"))
    assert "daemon: finalized" in run.log("deposit-relayer"), tail(run.log("deposit-relayer"))


def test_63_deposit_proofs_find_them_finalized(run, ctx):
    """`deposit proof --tx-hash` of each deposit, once the relayer finalized it: the CLI builds the
    receipt proof, finds the deposit finalized before sending, sends nothing, confirms the credit
    and ends in success, finalize: already_finalized."""
    deposits = {"usdc": ctx["deposit_tx"], "nackl": ctx["nackl_deposit_tx"]}
    run.job("cli-deposit-proof", DEPOSITS="+".join(f"{t}:{tx}" for t, tx in deposits.items()))
    run.finish("cli-deposit-proof", 1800)
    for token in deposits:
        log = f"cli-deposit-proof-{token}"
        got = steps(run, log)
        assert got.get("prove", ("",))[0] == "done", f"{token}: the receipt proof was not built: {got}"
        finalize = got.get("finalize", ("", ""))
        assert finalize[0] == "skipped" and "finalized" in finalize[1], f"{token}: finalize {finalize}"
        assert got.get("credit", ("",))[0] == "done", f"{token}: no credit confirmed: {got}"
        done = summary(run, log, "finalize")
        assert done["finalize"] == "already_finalized" and done["confirmation"], done


def test_65_deposit_delivered(an, ctx):
    """The 2 USDC are on the recipient multisig."""
    assert int(an("ecc", ctx["msig"])["ECC3"]) == AMOUNT, "the multisig does not hold the 2 USDC"


def test_66_nackl_deposit_delivered(an, arb, ctx):
    """The 3 NACKL are on the recipient multisig, burned on Arbitrum Sepolia and unlocked from the 5
    the withdrawal locked."""
    assert int(an("ecc", ctx["msig"])["ECC1"]) == NACKL_IN, "the multisig did not receive the 3 NACKL"
    at = arb.block()
    minted = arb.words(ctx["bridge"], "nacklState()", block=at)[0] - ctx["nackl_minted_before"]
    assert arb.call(ctx["nackl"], "totalSupply()", block=at) == \
        ctx["nackl_supply_before"] - NACKL_IN + minted, "the deposit did not burn the 3 NACKL"
    assert int(an("nackl", ctx["bridge"])["LOCKED"]) == NACKL_OUT - NACKL_IN


# ── 7 · the withdrawals land ────────────────────────────────────────────────


def test_70_burn_bundle_verified(arb, ctx):
    """daemon-live gets the bundle that covers both burns verified on Arbitrum Sepolia: the next
    16384 boundary past the later burn's block."""
    covering = (ctx["burn_seq_no"] // 16384 + 1) * 16384
    wait_for(f"verifyBlock reaches {covering}",
             lambda: arb.call(ctx["bridge"], "storedLastSeenBlockSeqNo()") >= covering, COVERAGE_SECS)


def test_71_withdrawal_paid_by_the_relayer(run, ctx):
    """daemon-withdraw-live proves the USDC withdrawal (Circuit 4 and its SHPLONK aggregation) and
    pays it out with withdrawByProof: its record says paid, with the transaction."""
    claim = claim_reaches(run, ctx, ctx["withdraw_amount"], "daemon-withdraw-live pays the USDC withdrawal out",
                          lambda c: c["state"] != "pending", 5400)
    assert claim["state"] == "paid", f"the burn ended {claim['state']}, not paid by daemon-withdraw-live: {claim}"
    ctx.update(withdraw_tx=claim["tx_hash"])
    print(f"  withdrawByProof https://sepolia.arbiscan.io/tx/{claim['tx_hash']}")


def test_71b_nackl_withdrawal_paid_by_the_relayer(run, ctx):
    """daemon-withdraw-live proves the NACKL withdrawal after the USDC one and pays it out: the
    bridge mints the 5 NACKL at once, within the daily limit."""
    claim = claim_reaches(run, ctx, NACKL_OUT, "daemon-withdraw-live pays the NACKL withdrawal out",
                          lambda c: c["state"] != "pending", 1800)
    assert claim["state"] == "paid", f"the NACKL burn ended {claim['state']}, not paid at once: {claim}"
    print(f"  withdrawByProof https://sepolia.arbiscan.io/tx/{claim['tx_hash']}")


WITHDRAWAL_PAID = "0x" + keccak256(b"WithdrawalByProofExecuted(uint256,address,uint256,uint256,address)").hex()


def test_72_withdrawal_sent_from_the_relayer(run, arb, ctx):
    """The payout went to the run's deployer in a transaction daemon-withdraw-live's own
    key sent and paid the gas for, not daemon-live's."""
    receipt = arb.receipt(ctx["withdraw_tx"])
    payer = kv(run.get("fund.env"))["WITHDRAW_ADDRESS"].lower()
    assert receipt["from"].lower() == payer, f"withdrawByProof came from {receipt['from']}, not the withdrawal payer {payer}"
    paid = [l for l in receipt["logs"] if l["address"].lower() == ctx["bridge"].lower() and l["topics"][0] == WITHDRAWAL_PAID]
    assert paid, "no WithdrawalByProofExecuted in the payout"
    assert int(paid[0]["topics"][2], 16) == int(ctx["address"], 16), f"paid to {paid[0]['topics'][2]}"


WITHDRAWN_FROM_AAVE = "0x" + keccak256(b"WithdrawnFromAave(uint256,uint256)").hex()


def test_72a_withdrawal_pulled_from_aave(arb, ctx):
    """TC-22. The payout needed more than the USDC the bridge kept liquid: withdrawByProof pulled
    it back from the pool, and nothing the users are owed is booked as supplied any more."""
    bridge = ctx["bridge"].lower()
    logs = arb.receipt(ctx["withdraw_tx"])["logs"]
    pulls = [l for l in logs if l["address"].lower() == bridge and l["topics"][0] == WITHDRAWN_FROM_AAVE]
    assert pulls, "withdrawByProof did not pull from AAVE"
    assert arb.call(ctx["bridge"], "treasuryBalance()") == 0, "the bridge still owes USDC"
    assert arb.call(ctx["bridge"], "suppliedPrincipal()") == 0, \
        f"{ctx['supplied'] / 1e6} USDC were supplied; the payout left some booked"


# The ECC currency id of each token the CLI proves a burn of: the tokenId its proof commits to.
PROVEN_TOKENS = {"usdc": 3, "nackl": 1}


def test_73_withdraw_proofs_find_them_paid(run, ctx, deployer):
    """`withdraw proof --tx-hash` of each burn `withdraw send` made, once daemon-withdraw-live paid both:
    the CLI builds the Circuit 4 proof, finds the burn paid out when it sends and ends in
    success, submit.status already_paid. The USDC proof reads the blocks of its witness from the
    history-only GraphQL server (`--proof-gql-endpoint`), the NACKL proof from the network's own:
    nothing but the block manager's history proofs store stands behind the first."""
    burns = {"usdc": ctx["usdc_burn_tx"], "nackl": ctx["nackl_burn_tx"]}
    assert set(burns) == set(PROVEN_TOKENS)
    run.job("cli-withdraw", stdin=deployer.key,
            BURNS="+".join(f"{t}:{tx}" for t, tx in burns.items()), HISTORY="usdc")
    code = run.wait("cli-withdraw", 3600)
    # Each proof logs to a file of its own: a witness the history-only server could not serve
    # is named there ("enrich the witness"), not in the job's log.
    assert code == 0, f"job cli-withdraw exited {code} (None: still running after 3600 s)\n" + "\n".join(
        f"----- {log}\n{tail(run.log(log, 80))}" for log in ("cli-withdraw", "cli-withdraw-usdc", "cli-withdraw-nackl"))
    ctx["cli_proofs"] = {}
    for token, tx in burns.items():
        got = summary(run, f"cli-withdraw-{token}", "submit")
        assert got["burn"]["an_tx"] == tx.removeprefix("0x").lower(), got
        assert got["proof"] and got["proof"]["calldata_bytes"] > 0, f"{token}: no proof built: {got}"
        assert got["submit"]["status"] == "already_paid" and got["submit"]["eth_tx"] is None, got
        ctx["cli_proofs"][token] = got


def test_73a_proof_files_belong_to_their_runs(run, ctx):
    """The proof each run left for the runner is that run's own: its nullifier is the one the run
    reported, its token the run's, its anchor layer 2. One file left twice would not pass. And it
    pays what the burn withdrew: the amount, to the run's deployer, on 421614, from this
    run's bridge."""
    # What each burn withdrew, in base units: the amount its proof commits to.
    amounts = {"usdc": ctx["withdraw_amount"], "nackl": NACKL_OUT}
    files = {}
    for token, token_id in PROVEN_TOKENS.items():
        left = run.get(f"withdraw-proof-{token}.json")
        try:
            proof = json.loads(left)
        except ValueError:
            raise AssertionError(f"{token}: the job left no proof file: {left[:300]!r}\n"
                                 + tail(run.log("cli-withdraw"))) from None
        pub = withdrawal_pub(proof["public_instances_hex"])
        reported = ctx["cli_proofs"][token]["submit"]["nullifier"]
        assert pub["nullifier"] == int(reported, 16), \
            f"{token}: the proof's nullifier is {pub['nullifier']:#066x}, the run reported {reported}"
        assert pub["tokenId"] == token_id, f"{token}: the proof commits to token {pub['tokenId']}"
        assert pub["anchorLayer"] == 2, f"{token}: the proof is anchored at layer {pub['anchorLayer']}"
        assert pub["amount"] == amounts[token], f"{token}: the proof pays {pub['amount']}"
        recipient = (pub["recipientHi"] << 80) | pub["recipientLo"]
        assert recipient == int(ctx["address"], 16), f"{token}: the proof pays {recipient:#042x}"
        assert pub["dstChainId"] == ARB_CHAIN, f"{token}: the proof is for chain {pub['dstChainId']}"
        assert pub["dstBridge"] == int(ctx["bridge"], 16), f"{token}: the proof is for bridge {pub['dstBridge']:#042x}"
        files[token] = (bytes.fromhex(proof["proof_hex"].removeprefix("0x")), pub)
    assert files["usdc"][1]["nullifier"] != files["nackl"][1]["nullifier"], "the two proofs are one withdrawal"
    ctx["cli_proof_files"] = files


def test_73b_cli_proofs_verify_on_chain(arb, ctx):
    """The bridge would pay both proofs but for their spent nullifiers. The payout never got this
    far: a burn already paid is refused on its nullifier before the rest is looked at. So the
    rest is asked here, with the bridge's own views. Each proof names the Acki Nacki bridge this
    bridge trusts, ends at a layer-2 root the bridge holds (the root the witness blocks, read
    from the history store for USDC, led to), and its own withdrawal verifier accepts it."""
    bridge = ctx["bridge"]
    verifier = "0x%040x" % arb.call(bridge, "bridgeWithdrawalVerifier()")
    assert arb.code(verifier) != "0x", f"no code at the bridge's withdrawal verifier {verifier}"
    ctx["withdrawal_verifier"] = verifier
    dapp, acc = arb.call(bridge, "bridgeWithdrawalDappFr()"), arb.call(bridge, "bridgeWithdrawalAccFr()")
    for token, (proof, pub) in ctx["cli_proof_files"].items():
        assert (pub["dappFr"], pub["accFr"]) == (dapp, acc), \
            f"{token}: the proof names another Acki Nacki bridge than the one {bridge} trusts"
        known = arb.call(bridge, "isKnownLayerAnchor(uint8,uint256)",
                         (2).to_bytes(32, "big") + pub["finalRoot"].to_bytes(32, "big"))
        assert known == 1, f"{token}: the proof ends at {pub['finalRoot']:#066x}, not in the bridge's layer-2 window"
        answer = arb.raw(verifier, VERIFY_WITHDRAWAL, verify_withdrawal_args(proof, pub))
        assert abi_bool(answer) is True, f"{token}: the bridge's verifier {verifier} refuses the CLI's proof"
        print(f"  verifyWithdrawal accepts the {token} proof ({len(proof)} bytes)")


def test_73c_a_tampered_proof_is_rejected(arb, ctx):
    """The same call with one bit of the USDC proof flipped past its public inputs and key digest
    answers false: what test_73b saw accepted was the proof, checked. A revert, a timeout or an
    RPC error is not that answer and fails the step."""
    proof, pub = ctx["cli_proof_files"]["usdc"]
    answer = arb.raw(ctx["withdrawal_verifier"], VERIFY_WITHDRAWAL, verify_withdrawal_args(tampered(proof), pub))
    assert abi_bool(answer) is False, "the bridge's verifier accepts a proof with a flipped bit"


def test_73d_usdc_witness_came_from_the_history_store(run):
    """The CLI names the endpoint it read the USDC witness from, the history-only server, and
    names none for NACKL. test_12 showed what stands behind that name."""
    named = [l for l in run.log("cli-withdraw-usdc", 999999).splitlines() if "--proof-gql-endpoint" in l]
    assert any("qhistory" in l for l in named), \
        "the USDC proof did not read its witness from qhistory:\n" + "\n".join(named[-5:])
    named = [l for l in run.log("cli-withdraw-nackl", 999999).splitlines() if "--proof-gql-endpoint" in l]
    assert not named, "the NACKL proof was given a proof endpoint:\n" + "\n".join(named[-5:])


def test_74_usdc_delivered(arb, an, ctx):
    """Everything the three USDC deposits took, 2.02 USDC, is back on the run's deployer, the
    withdrawal multisig is empty, and the CLI deposit's 2 USDC stay on the recipient multisig."""
    after = arb.usdc(ctx["address"])
    assert after == ctx["usdc_before"], \
        f"{ctx['address']} holds {after / 1e6} USDC, {ctx['usdc_before'] / 1e6} before the deposit"
    assert int(an("ecc", ctx["wmsig"])["ECC3"]) == 0, "the withdrawal multisig still holds USDC"
    assert int(an("ecc", ctx["msig"])["ECC3"]) == AMOUNT, "the deposit's 2 USDC left the recipient multisig"


def test_75_nackl_minted(arb, ctx):
    """The bridge minted the 5 NACKL its proofs paid."""
    state = arb.words(ctx["bridge"], "nacklState()")
    assert state[0] == NACKL_OUT, f"nacklState: {state}"


def test_76_nackl_reconciles(arb, an, ctx):
    """NACKL supply on Arbitrum Sepolia and the lock on Acki Nacki agree: 5 out, 3 back."""
    assert arb.call(ctx["nackl"], "totalSupply()") == NACKL_SUPPLY - NACKL_IN + NACKL_OUT
    got = an("nackl", ctx["bridge"])
    assert int(got["LOCKED"]) == NACKL_OUT - NACKL_IN, got
    assert int(got["LOCKED_TO"]) == arb.words(ctx["bridge"], "nacklState()")[0], got
# The timing lines daemon-live and daemon-withdraw-live log for each proof: the attestation
# (Circuit 1A/1B), the layer-hashes proof (Circuit 2), a rotation's attestation, and every
# aggregate-proof subprocess (Primary, LayerHashes, BridgeWithdrawal). A withdrawal's whole proof,
# Circuit 4 and its aggregation, runs from "proving the withdrawal" to "proof built": the
# timestamps of the two lines.
PROOF_TIMING = re.compile(
    r"proof generated in \d+ ms|aggregate-proof subprocess \(\w+\) took \d+ ms"
    r"|wrap\+aggregate \(attestation \+ layer\) total \d+ ms"
    r"|withdraw claimer: (proving the withdrawal|proof built)")


def test_77_proof_timings(run):
    """Prints how long each proof took on the prover host, from the relayer job's log: the
    runbooks quote these figures. A bundle and the withdrawal were proven above, so their lines
    are there; a run without them is a log that lost them."""
    # The most ci-entry serves: the bundle's lines are near the start of a long log.
    lines = [l for l in run.log("relayer", 999999).splitlines() if PROOF_TIMING.search(l)]
    print("\n".join(f"  {l}" for l in lines))
    assert any("Circuit 2 proof generated" in l for l in lines), "no bundle timing in the relayer log"
    assert any("BridgeWithdrawalAggregatorVerifier" in l for l in lines), "no withdrawal timing in the relayer log"


# ── 8 · the deposits behind a burst of logs ─────────────────────────────────
# After the withdrawal is paid: these steps cannot stop the run with its USDC still in the bridge.


def relayer_log(run):
    """The deposit relayer's whole log: the lines of one deposit are hours apart."""
    return run.log("deposit-relayer", 999999)


def burst_ids(ctx):
    return tuple(ctx[f"{kind}_id"] for kind, _ in BURSTS)


def test_80_burst_deposits_sent(arb, ctx):
    """Both deposits were sent (what test_41a kept), each is mined without a revert, and its
    Deposit log sits behind the burst of other logs in its receipt."""
    assert not ctx["burst_error"], "the two deposits behind a burst of logs were not both sent:\n" + ctx["burst_error"]
    ids = {}
    for kind, events in BURSTS:
        tx = ctx["burst_txs"][kind]
        # The job saw the transaction mined; another backend of the public RPC may not have it yet.
        receipt = wait_for(f"the receipt of {tx}", lambda: arb.receipt(tx), 300, interval=5)
        assert receipt["status"] == "0x1", f"the deposit behind {events} logs reverted: {tx}"
        position, ids[kind] = deposit_log(receipt, ctx["bridge"])
        assert position >= events, f"the Deposit log of {tx} is at {position}, not behind {events} logs"
        print(f"  deposit {ids[kind]} behind {position} logs https://sepolia.arbiscan.io/tx/{tx}")
    assert ids["external"] != ids["wallet"], f"both deposits have the id {ids['wallet']}"
    ctx.update(external_id=ids["external"], wallet_id=ids["wallet"])


def test_81_burst_deposits_minted(run, an, ctx):
    """Each deposit is minted to its own recipient, 0.01 USDC and no more. Their blocks may come
    with a later assertion than the CLI's deposit, hence the wait; it ends at once if the relayer
    has exited or has given either deposit up."""
    ids = burst_ids(ctx)

    def about_them():
        log = relayer_log(run)
        return "\n".join(line for deposit in ids for line in log_lines(log, "", deposit))

    def balances():
        return {kind: int(an("ecc", ctx[f"{kind}_msig"])["ECC3"]) for kind, _ in BURSTS}

    def minted():
        assert run.wait("deposit-relayer", 1) is None, "deposit-relayer exited\n" + tail(run.log("deposit-relayer"))
        log = relayer_log(run)
        ended = [line for deposit in ids for line in given_up(log, deposit)]
        assert not ended, "deposit-relayer gave a deposit up:\n" + "\n".join(ended)
        return all(balance == BURST_AMOUNT for balance in balances().values())

    wait_for(f"deposits {ids[0]} and {ids[1]} are minted, each to its recipient", minted, ANCHOR_SECS,
             interval=60, log=lambda: f"the recipients hold {balances()}, want {BURST_AMOUNT} each\n" + about_them())


def test_82_burst_deposit_finalized_by_an_external_message(run, ctx):
    """The deposit behind 110 logs was never sent from the wallet: its receipt check fits the gas
    credit of an external message, and that is how the relayer finalized it."""
    deposit = ctx["external_id"]
    from_wallet = log_lines(relayer_log(run), HANDED, deposit)
    assert not from_wallet, \
        f"deposit {deposit}, behind {EVENTS_EXTERNAL} logs, was sent from the wallet:\n" + "\n".join(from_wallet)


def test_83_burst_deposit_finalized_from_the_wallet(run, ctx):
    """The deposit behind 200 logs took one finalizeDeposit sent from the operator's wallet: an
    external message cannot pay for its receipt check."""
    deposit = ctx["wallet_id"]
    handed = log_lines(relayer_log(run), HANDED, deposit)
    assert len(handed) == 1, f"{len(handed)} sends from the wallet for deposit {deposit}, not one:\n" + "\n".join(handed)
    ctx.update(wallet_value=int(field(handed[0], "value")))


def test_84_relayer_is_done_with_both_deposits(run, ctx):
    """The relayer itself knows both deposits are finished: its state file holds no open send
    from the wallet for either, keeps neither for a retry, a wallet or the operator, and its
    cursor is past both. A credit the recipient holds says nothing of that: a send whose callback
    the relayer could not follow would stay open in `wallet_attempts` for ever."""
    ids = burst_ids(ctx)

    def kept():
        run.job("relayer-state")
        run.finish("relayer-state", 120)
        state = json.loads(run.get("deposit-relayer-state.json"))
        return {deposit: unsettled(state, deposit) for deposit in ids}

    wait_for("the deposit relayer is done with both deposits", lambda: not any(kept().values()), 600, interval=30,
             log=lambda: f"its state still keeps {kept()}\n" + run.log("deposit-relayer"))


def test_85_operator_wallet_paid_for_its_send(an, ctx):
    """The wallet paid for the one finalizeDeposit it sent, and for nothing else: its balance is
    down by no more than three times the value the relayer attached (the value, and the fees of
    a message that long). The last test, because no run has measured what a send costs the wallet
    on a live node: a wrong bound here hides nothing above. The spend is printed to tighten it."""
    spent = ctx["wallet_balance"] - int(an("balance", ctx["wallet"])["BALANCE"])
    print(f"  the wallet spent {spent} for a send carrying {ctx['wallet_value']}")
    assert 0 < spent <= 3 * ctx["wallet_value"], \
        f"the wallet's balance changed by {spent}; its one send carried {ctx['wallet_value']}"
