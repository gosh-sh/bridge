# Live `withdrawByProof` E2E Runbook — shellnet → Arbitrum Sepolia (Circuit 4)

> Deploy new bridges on Arbitrum Sepolia (421614) against the AAVE market
> with `DeployShellnetE2EBridge`. Follow the [deployment steps](./live_relayer_bridge_runbook.md#33-deploy).
> [`tests/e2e/local-net/prover-host/jobs/deploy.sh`](../../../tests/e2e/local-net/prover-host/jobs/deploy.sh)
> shows how to use the output of `compute_bridge_anchors`. References to Ethereum
> Sepolia (11155111) below apply only to existing deployments.

For paying every withdrawal as it comes, run `relayer daemon-withdraw-live` (compose
service `withdraw-live`, [`docker/README.md`](../../../docker/README.md)). On the CI prover host
(a container capped at 32 CPUs, shared with `daemon-live`) it proves a withdrawal in about 3
minutes: Circuit 4 about 80 s, `aggregate-proof` 92–94 s (local-network e2e, 2026-11-18).

Operational guide for driving a full AN→ETH withdrawal E2E through the
in-process `relayer withdraw-e2e` orchestrator against a deployed
`AckiNackiBridge` on Arbitrum Sepolia. Covers first-time end-to-end demo from a
fresh deploy, follow-up withdrawals on an existing deploy, and the failure
modes we have actually hit.

**Scope of this runbook.** The event/proof/submit path: capture live
`WithdrawalInitiated` ExtOut → export partial witness → enrich against
`prover_state.json` → Circuit 4 SHPLONK aggregate → `withdrawByProof`.
**Assumes** the bundle-only path (Circuits 1A + 2 via `daemon-live`) is
already running or has just been launched — that lane is covered in
[`live_relayer_bridge_runbook.md`](./live_relayer_bridge_runbook.md), which
this doc extends.

> **Honest scope — single-operator, single-burn-in-flight (relayer
> daemon path only).** The `relayer withdraw-e2e` binary described in
> this runbook has **no per-user or per-msg-id targeting**. It
> correlates the target burn to the on-chain event by "youngest
> matching `WithdrawalInitiated` ExtOut from the shared USDCBridge
> account, minus a baseline snapshot taken at capture-stage start" —
> nothing more (`withdraw_e2e/capture.rs:73-117`). The CLI exposes
> `--bridge-account-id`, `--bridge-dapp-id`, `--event-dst`, and
> `--replay-latest`; there is no `--target-msg-id`, no
> `--target-seq-no`. `--prover-seq-no` is only a local filename stamp.
>
> Concretely this means, for the daemon path:
>
> - **Concurrent burns from different users through the same
>   `USDCBridge` race.** Both operators' `withdraw-e2e` invocations
>   see both events as new, both pop the youngest, both prove the same
>   event. The other burn is orphaned.
> - **Rapid back-to-back burns from the same operator race.** If a
>   second burn fires during the first `withdraw-e2e` capture stage,
>   the tool captures the second (youngest wins). The first is
>   orphaned in-flight.
> - **`--replay-latest` picks youngest globally.** If any newer
>   `WithdrawalInitiated` has surfaced since your burn (another
>   operator, a stray test run), you prove the wrong one.
>
> The Python driver
> [`generate_withdrawals_with_live_event_proving.py`](../../bridge-prover-libraries/python/generate_withdrawals_with_live_event_proving.py)
> that fires the burn uses the same baseline+wait pattern and logs the
> captured event's `block_seq_no` / `msg_id`, but that identity is
> **not plumbed into `withdraw-e2e`**. The two tools coordinate only by
> "shared queue was drained" convention.
>
> This runbook assumes one operator running one burn at a time,
> waiting for each `withdraw-e2e` cycle to complete before starting
> the next. That is enough for shellnet demos and stress loops; it is
> **not** enough for concurrent-operator or production use of the
> `relayer withdraw-e2e` binary.
>
> **`ackinacki-bridge withdraw` is different.** The third-party
> end-user CLI at
> `crates/bridge-prover-libraries/ackinacki-bridge/` fires its burn
> inline and then targets the resulting `WithdrawalInitiated` ExtOut
> by chain-following the multisig transaction hash — `transaction(hash:
> an_tx_hash).out_messages → dst == USDCBridge →
> message(hash).dst_transaction.out_messages → dst ==
> makeAddrExtern(618)` (`withdraw_e2e/capture.rs::capture_targeted_withdrawal_event`).
> That is multi-user-safe: two operators firing in the same second
> each see only their own tx's outbound chain, so neither can capture
> the other's event. This runbook does not cover the third-party CLI;
> see its own `README.md` for operator instructions.

> **Notation.** `seq_no` = Acki Nacki block sequence number.
> "Covering bundle" = the first bundle whose `key_seq_no ≥ event_seq_no`
> that is verified on-chain. Withdrawals can only be submitted after
> their covering bundle lands (Circuit 4 anchor-chain verifies against
> a `layer_hashes` root that `verifyBlock` has already committed).
> With `W=128, P=8`, an **L1** bundle covers `W·P = 1024` seq_nos
> (~5.7 min chain-time at 3 seq/s). An **L2** bundle covers
> `W² = 16384` seq_nos (~91 min chain-time). Case 2 covers the L2 flow.

---

## Table of Contents

- [Quick resume checklist (returning mid-flow)](#quick-resume-checklist-returning-mid-flow)
- [Timing model — why fresh-deploy demos need tight lookahead](#timing-model--why-fresh-deploy-demos-need-tight-lookahead)
- [Reference values (chain-invariant on shellnet)](#reference-values-chain-invariant-on-shellnet)
- [Binary + env prerequisites](#binary--env-prerequisites)
- [Case 1 — L1: First-time E2E from a fresh deploy (optimal sequence)](#case-1--l1-first-time-e2e-from-a-fresh-deploy-optimal-sequence)
- [Case 2 — L2: fresh deploy and steady-state operation](#case-2--l2-fresh-deploy-and-steady-state-operation)
  - [Case 2a — Fresh L2 deploy: first E2E withdrawal](#case-2a--fresh-l2-deploy-first-e2e-withdrawal)
  - [Case 2b — Sequential L2 withdrawals (steady-state / stress loop)](#case-2b--sequential-l2-withdrawals-steady-state--stress-loop)
- [Case 3 — Incidents & failure modes](#case-3--incidents--failure-modes)
  - [Case 3a — Prover subprocess timeout / OOM](#case-3a--prover-subprocess-timeout--oom)
  - [Case 3b — On-chain `withdrawByProof` revert](#case-3b--on-chain-withdrawbyproof-revert)
  - [Case 3c — USDCBridge key drift (burn side)](#case-3c--usdcbridge-key-drift-burn-side)
  - [Case 3d — `WithdrawTreasuryShortfall` — bridge treasury empty](#case-3d--withdrawtreasuryshortfall--bridge-treasury-empty)
  - [Case 3e — Anchor eviction deadline — `--anchor-layer` runway is finite](#case-3e--anchor-eviction-deadline----anchor-layer-runway-is-finite)
- [L2 timing model](#l2-timing-model)
- [Health checks](#health-checks)
- [File & state reference](#file--state-reference)

---

## Quick resume checklist (returning mid-flow)

```bash
cd crates/bridge-prover-libraries     # from the repository root

# Source the per-mode env — pick L1_config or L2_config depending on the
# lane you were running. 
export BRIDGE_CONFIG_DIR=./L1_config       # or ./L2_config for the L2 lane
set -a && source "$BRIDGE_CONFIG_DIR/env" && set +a
export BRIDGE=$BRIDGE_ADDRESS              # short alias used below
export RPC=$RPC_URL

# 1. Is the bundle daemon alive and current?
pgrep -af 'relayer daemon-live' || echo "DAEMON NOT RUNNING"
echo "chain last_seen   = $(cast call $BRIDGE 'storedLastSeenBlockSeqNo()(uint64)' --rpc-url $RPC --json | jq -r '.[0]')"
echo "prover_state mtime: $(stat -f '%Sm' state/prover_state.json 2>/dev/null || echo MISSING)"

# 2. Did the burn fire? If yes, which seq_no?
ls -lt work_dir/witness_event_*.json 2>/dev/null | head -3
ls -lt proofs/proof_event_*.json    2>/dev/null | head -3

# 3. What's the last on-chain withdrawal?
cast logs --address $BRIDGE --rpc-url $RPC \
  'event WithdrawalExecuted(uint256,address,uint256,uint256)' --from-block -5000 | tail -20
```

**Decision matrix:**

| Daemon | Event captured | Proof generated | Go to |
|---|---|---|---|
| running, current | no | no | start `withdraw-e2e --dry-run`, then fire the burn — [Case 1](#case-1--l1-first-time-e2e-from-a-fresh-deploy-optimal-sequence) Steps 4–5 (L1 one-shot) or [Case 2b](#case-2b--sequential-l2-withdrawals-steady-state--stress-loop) (L2 follow-up) |
| running, current | yes | no | run `withdraw-e2e --replay-latest` (event already captured; skip baseline) |
| running, behind | yes | no | [Case 1 Step 6 note](#step-6--watch-dry-run-complete) (L1 catch-up) — enricher retry loop absorbs the wait |
| running, current | yes | yes, revert | [Case 3b](#case-3b--on-chain-withdrawbyproof-revert) |
| not running | any | any | Fix the bundle lane first — see verifyBlock runbook Case 3–6 |

---

## Timing model — why fresh-deploy demos need tight lookahead

The Circuit 4 proof is anchored to `layer_hashes[L]` of the **covering
bundle** at anchor layer `L` — the first bundle whose layer-`L` key
seq_no is ≥ `event_seq_no` (stride = 1024 for L1, 16384 for L2).
`withdrawByProof` reverts until `verifyBlock(covering_bundle)` has
landed. End-to-end wall time =

```
t_e2e = max(0, covering_bundle_seqno − daemon_last_verified) / bundle_stride
        × prover_wall_time_per_bundle              # daemon catch-up
      + prover_wall_time_per_bundle                # covering bundle itself
      + circuit_4_prove_time + submit_time         # withdraw leg
```

Stride and per-bundle wall time depend on `L`: **L1** = `W·P = 1024`
seq_nos (~5.7 min chain-time, ~12 min prover); **L2** = `W² = 16384`
seq_nos (~91 min chain-time, ~101 min prover — see
[L2 timing model](#l2-timing-model) for the level=2 table). L1 fast-case
table (warm PK cache; C4+submit took ~5 min then, ~3 min on the CI prover host in 2026-11):

| daemon lag at burn (bundles) | catch-up | +covering | +C4+submit | **total** |
|---|---|---|---|---|
| 0 (burn during bundle 1 window) | 0 | 12 | 5 | **~17 min** |
| 1 (burn during bundle 2 window) | 12 | 12 | 5 | **~29 min** |
| 7 (Deploy #7 accident, see change log) | 84 | 12 | 5 | **~101 min** |

**Consequence for fresh demos.** The genesis anchors printed by
`compute_bridge_anchors --level {1|2} --at-head`
embed the chain-head lookahead at the time you run the tool. That
lookahead **is** the daemon's starting lag. Two rules:

1. **L1 only — run `DeployShellnetE2EBridge` immediately after
   `compute_bridge_anchors`.** Chain moves at 3 b/s (~180 seq_nos/min)
   while your seed stays fixed; a 10 min gap costs a whole bundle of
   L1 catch-up because the L1 daemon is subcritical (τ ≈ 13.5 min per
   bundle vs 5.7 min chain-time, so accumulated gap never closes).
   Under L2 this rule does not apply: L2 is supercritical and the wait
   is bounded (~1 h avg, ~2 h ceiling) independent of anchor freshness
   or daemon uptime by construction.
2. **Fire the burn during the daemon's first bundle-processing window
   (L1 only).** With `--anchor-layer auto`, `withdraw-e2e` waits through
   `--event-wait-s` and uses covering bundle 1 or 2. L2 has no analogous
   fast case — bundle 1 already costs ~101 min regardless of burn timing.

---

## Reference values (dedicated Bridge release)

After each deployment, copy the new bridge address from the Forge broadcast
and the seed from `compute_bridge_anchors` into the local
`crates/bridge-prover-libraries/L{1,2}_config/env` as `BRIDGE_ADDRESS`
and `BRIDGE_BOOTSTRAP_SEQNO`. The relayer uses its own non-owner EOA. Store its key in
the untracked `crates/bridge-prover-libraries/.env` as `RELAYER_PRIVATE_KEY`
([`shellnet.common`](../../bridge-prover-libraries/shellnet.common) carries no
key; see how to fund a wallet and deploy in
[`live_relayer_bridge_runbook.md`](./live_relayer_bridge_runbook.md#2-prerequisites)).

The withdrawal identity below applies to the dedicated Bridge release at
`0:1c…1c`, in system dapp `0`. Exchange `0:1a…1a` is not a withdrawal
source. Existing pre-split deployments need their matching legacy release;
these values do not update a deployed EVM contract. The genesis commitment
is the historical shellnet reference; read the actual genesis for a new network.

| Item | Value |
|---|---|
| Genesis `bk_set_commitment` | `0x08eb0a1892e4f75a8b5c8cff69322f95bf0437c371903998c9365fbe293ca71c` |
| `WITHDRAW_ACC_FR` (USDCBridge account_id as Fr) | `0x1c1c…1c1c` (canonical, palindromic — see below) |

**`WITHDRAW_ACC_FR` derivation** (verify against each deployment):

```bash
# Dedicated Bridge account_id is deterministically [0x1c; 32]
python3 -c "
b = bytes([0x1c]*32)
r = 21888242871839275222246405745257275088548364400416034343698204186575808495617
# LE and BE coincide for palindromic bytes → both < r → no reduction needed
print(int.from_bytes(b, 'little') == int.from_bytes(b, 'big'),
      int.from_bytes(b, 'little') < r)
print(int.from_bytes(b, 'little'))   # 12714425484881778321019559138208868313300233610344846247469852361653206391836
"

# Verify on-chain equality
cast call $BRIDGE 'bridgeWithdrawalAccFr()(uint256)' --rpc-url $RPC
# should print: 12714425484881778321019559138208868313300233610344846247469852361653206391836
cast call $BRIDGE 'bridgeWithdrawalDappFr()(uint256)' --rpc-url $RPC
# Must print: 0
```

Before signing a burn, read `eccBridge.getEvmBridge(dstChainId)` on the
dedicated AN bridge and check that its returned EVM address is the address
queried above. Verify both immutable identity fields there: the account is
`1c…1c` and the dApp is `0`. Repeat these checks after any configuration change.

If either field or the registered EVM address differs, **do not burn**. The
EVM payout rejects a mismatched identity with `WithdrawIdentityMismatch()`;
redeploying at another address does not recover an already bound burn.
Correct the deployment and its AN registration, then repeat both checks
before enabling withdrawals.

---

## Binary + env prerequisites

Working directory: `crates/bridge-prover-libraries/`.

**One-time setup (per fresh clone):**

```bash
cd crates/bridge-prover-libraries

# 1. Build the relayer (same binary as daemon-live)
cargo build --release -p bridge-relayer-daemon --bin relayer

# 2. Build the aggregator subprocess (mandatory for both lanes)
cd ../bridge-evm-aggregator && cargo build --release && cd ../bridge-prover-libraries

# 3. Build the Circuit 4 event prover
cargo build --release -p bridge-event-halo2-prover
#   -> ./target/release/bridge-event-halo2-prover (what `prove-withdraw --prover-bin` /
#      BRIDGE_WITHDRAW_PROVER_BIN names; the relayer never builds it)
```

**Configure the withdrawal destination.** The launchers source the mode's
`env` file, which overrides `RPC_URL` and `BRIDGE_ADDRESS` supplied on the
command line. Edit the local `L1_config/env` for `launch_withdraw_e2e_real.sh`
and `launch_withdraw_e2e.sh`, or `L2_config/env` for `launch_withdraw_e2e_l2.sh`.
After the `source` line, replace the old settings with the values for your deployment.

```bash
RPC_URL="${ARBITRUM_SEPOLIA_RPC:?set the endpoint in the untracked .env}"
RPC_FAILOVER_URLS=""  # Or use endpoints for the same chain.
BRIDGE_ADDRESS="<deployed Arbitrum Sepolia bridge address>"
DST_CHAIN_ID=421614
```

The Python driver defaults to Ethereum Sepolia (11155111). With that default,
an Arbitrum Sepolia deployment fails the destination check before the burn
(exit 78). For a separate burn, pass the same chain ID and bridge address on
the owner's machine. Keep `RELAYER_PRIVATE_KEY` in the relayer's untracked `.env`.

**Check the effective settings**

```bash
cd crates/bridge-prover-libraries
# BRIDGE_CONFIG_DIR must already be exported (./L1_config or ./L2_config)
set -a && source "$BRIDGE_CONFIG_DIR/env" && set +a
for v in RPC_URL BRIDGE_ADDRESS RELAYER_PRIVATE_KEY BRIDGE_GQL_ENDPOINT DST_CHAIN_ID; do
  [ -n "${!v}" ] && echo "  ok  $v" || echo "  FAIL $v"
done
cast chain-id --rpc-url "$RPC_URL"  # Must match DST_CHAIN_ID.
```

`shellnet.common` holds `RPC_URL`, `RPC_FAILOVER_URLS`,
`BRIDGE_GQL_ENDPOINT`, `BRIDGE_PARAMS_DIR`,
`BRIDGE_AGGREGATOR_DIR`, `BRIDGE_AGGREGATE_PROOF_BIN`, `BRIDGE_VERIFIERS_DIR`; `$BRIDGE_CONFIG_DIR/env` sources it
and layers on `BRIDGE_ADDRESS`, `BRIDGE_BOOTSTRAP_SEQNO`,
`BRIDGE_ANCHOR_LEVEL`, `BRIDGE_CONFIG_DIR`. `RELAYER_PRIVATE_KEY` and the RPC
API keys come from the untracked `.env` that `shellnet.common` sources. The withdraw scripts
under `scripts/launch_withdraw_e2e*.sh` source the same per-mode env
file before invoking the binary. Run the combined launchers only on the owner's
machine. Set `USDC_BRIDGE_KEY_PATH` for the dedicated Bridge key check and
`EXCHANGE_KEY_PATH` for ordinary test funding through Exchange. On the relayer
host run the waiter separately and prepare the test burn on the owner side.

The launchers check the AN key before starting `withdraw-e2e`. For a live payout,
`launch_withdraw_e2e_real.sh` requires the RPC URL, bridge address and signing key. The relayer
checks the signer against `owner()` and `pendingOwner()` before it starts waiting
for a burn and again before payout. The shellnet driver checks `BRIDGE_ADDRESS`
against `getEvmBridge(DST_CHAIN_ID)` before sending the burn. Exit 78 means the Python driver failed
during preparation, including inventory, daily limit, destination and payload
checks, and the launcher stopped the waiting relayer. If the driver fails after the burn may have been sent, the launcher
prints the PID and leaves the relayer running. Check the withdrawal event
and the relayer log before sending another burn.

The withdraw command reads `RPC_URL`, `BRIDGE_ADDRESS`, `RELAYER_PRIVATE_KEY`
via clap `env` attrs; `BRIDGE_GQL_ENDPOINT` must be aliased to
`GQL_ENDPOINT` on the command line (see Case 1).

---

## Case 1 — L1: First-time E2E from a fresh deploy (optimal sequence)

**When to use — L1 only, one-shot fresh-deploy demo.** Prove out the
`withdrawByProof` leg once, in minimum wall time (~17 min best-case).
This is a **tight sequence**: bridge Ethereum contracts deploy →
bundle-prover daemon cold-starts → burn fires, all inside one narrow
window. The L1 daemon is subcritical (see
[Timing model](#timing-model--why-fresh-deploy-demos-need-tight-lookahead))
so its lag grows forever — a second withdraw against the same L1 deploy
soon slides past the wait-time budget. For **regular, repeated**
withdrawals use L2 mode:
[Case 2a](#case-2a--fresh-l2-deploy-first-e2e-withdrawal) (first L2 cycle)
and [Case 2b](#case-2b--sequential-l2-withdrawals-steady-state--stress-loop)
(stress loop).

**The optimal sequence** — every step gates the next; do not interleave:

### Step 0 — Pre-deploy anchor freshness check

Anchors staler than ~3 min lose bundles of catch-up time. Confirm the
lookahead is tight before running forge.

```bash
cd crates/bridge-prover-libraries/bridge-prover-lib
cargo run --release --bin compute_bridge_anchors -- \
  --at-head --level 1 \
  --endpoint https://shellnet.ackinacki.org/graphql
# note the printed seed_seqno and (chain_head - seed_seqno) — should be < 200
```

On the owner's machine, export the printed `GENESIS_BK_SET_COMMITMENT`,
`GENESIS_PREV_MAX_LEVEL_LAYER_HASH`, `GENESIS_LAST_BK_SET_UPDATE_SEQNO`,
`GENESIS_SEED_SEQNO` and `BUNDLE_STRIDE`. Set
`GENESIS_LAST_SEEN_BLOCK_SEQNO="$GENESIS_SEED_SEQNO"` and export it as well.

### Step 1 — Deploy the bridge

Set the [deployment inputs](../../../docs/aave-yield.md#deploy-inputs-that-cannot-be-changed-later)
off the relayer host. Run `DeployShellnetE2EBridge` with the owner's `PRIVATE_KEY`
as in [§3.3, step 2](./live_relayer_bridge_runbook.md#33-deploy).
For this L1 example, record the new address and seed in `L1_config/env`
with `BRIDGE_ANCHOR_LEVEL=1` before starting the daemon.
If a separate deployer signs, complete `transferOwnership` and `acceptOwnership` immediately.
Verify that both `owner()` and `pendingOwner()` differ from every daemon EOA. The daemons refuse either key.

Then bind the new bridge on Acki Nacki: the owner of `eccBridge` calls
`setTrustedL1Bridge(<chain id>, <new bridge>, true)` and
`setEvmBridge(<chain id>, <new bridge>)`. Every burn names the bridge
`getEvmBridge(<chain id>)` returns at that moment, and only that bridge pays it
(`WrongDstBridge` otherwise). Until the binding is set, `ackinacki-bridge withdraw
--bridge-address <new bridge>` stops before the burn. If another bridge already
serves the chain, follow `docs/aave-yield.md`, "Replacing a bridge on the same
chain", instead.

### Step 2 — Seed the bridge treasury (fresh deploy only)

`withdrawByProof` pays USDC from `treasuryBalance` through `_payFromTreasury`.
A fresh deploy starts at zero; the crypto path can pass and the tx will
still revert with `WithdrawTreasuryShortfall(pub.amount, treasuryBalance)`
(selector `0xbb651fce`). `deposit()` raises `treasuryBalance`, and so does
the owner's `fundTreasury(amount)`, which pulls USDC without minting anything
on Acki Nacki. There is no setter.
Seed it once, then reuse across demos on the same deploy.

Full recipe in [Case 3d](#case-3d--withdrawtreasuryshortfall--bridge-treasury-empty).
Fund the wallet from Circle's Arbitrum Sepolia faucet, then approve USDC and
deposit it into the bridge.

```bash
export BRIDGE='<new_address>'
# Check the chain and the AAVE market's USDC pinned in ArbitrumSepoliaAave.sol.
cast chain-id --rpc-url "$RPC"  # 421614
cast call $BRIDGE 'usdc()(address)' --rpc-url $RPC
# expect: 0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d

export USDC=0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d         # Arbitrum Sepolia USDC
export WALLET=$(cast wallet address --private-key "$RELAYER_PRIVATE_KEY")   # dedicated sender EOA
export AMOUNT=1000000                                          # 1.000000 USDC (6 decimals)
: "${AN_RECIPIENT:?set AN_RECIPIENT to a 0x-prefixed 32-byte AN account ID you control}"

# 1. Fund $WALLET from Circle's public faucet.
#    Open https://faucet.circle.com, select Arbitrum Sepolia,
#    paste $WALLET and request USDC.
#    Confirm balance landed:
cast call $USDC 'balanceOf(address)(uint256)' $WALLET --rpc-url $RPC

# The seeding uses TWO contracts, TWO methods:
#   * USDC.approve(bridge, amount)   — ERC20 allowance on the token contract
#   * bridge.deposit(amount, …)      — the actual bridge call
# Only step 3 touches the bridge. Step 2 is a plain ERC20 approve on USDC;
# it authorizes the `usdc.transferFrom(msg.sender, ...)` that deposit()
# runs internally (AckiNackiBridge._pullExactUsdc).

# 2. USDC.approve(spender=$BRIDGE, value=$AMOUNT) — target contract is $USDC
cast send $USDC 'approve(address,uint256)' $BRIDGE $AMOUNT \
  --rpc-url $RPC --private-key $RELAYER_PRIVATE_KEY

# 3. bridge.deposit($USDC, $AMOUNT, anAccount=$AN_RECIPIENT) — target is $BRIDGE.
#    This is a real deposit; the relayer can credit the AN recipient.
cast send $BRIDGE 'deposit(address,uint256,bytes32)' \
  $USDC $AMOUNT "$AN_RECIPIENT" \
  --rpc-url $RPC --private-key $RELAYER_PRIVATE_KEY

# 4. Verify
cast call $BRIDGE 'treasuryBalance()(uint256)' --rpc-url $RPC   # -> 1000000
```

**Note on self-minting.** Circle's FiatToken has a minter allowlist, so
`cast send $USDC 'mint(…)'` from a random burner reverts with
`FiatToken: caller is not a minter`. Always fund the wallet via
Circle's faucet, never via direct `mint`.

### Step 3 — Cold-start the bundle daemon

Full procedure in the [relayer runbook Case 1](./live_relayer_bridge_runbook.md#3-case-1--fresh-deploy-and-cold-start).
Verify the log line `seed_policy=Explicit(<seed_seqno>)` appears within
30s. The daemon needs a running proof pipeline before the burn fires —
otherwise the covering bundle waits on daemon startup instead of on
Circuit 4.

### Step 4 — Start `withdraw-e2e --dry-run` in one shell

Start the tool **before** firing the burn. It snapshots a baseline of
existing `WithdrawalInitiated` msg_ids, then polls GQL every 2s for a
NEW event. When the burn fires in Step 5, capture picks it up in <2s
without any recovery flag. Baseline + wait is the tool's default and
correct shape for a planned demo (`withdraw_e2e/capture.rs:54-117`).

Once the event is captured, `run_once` enters an internal 30s-poll
retry loop against `prover_state.json` for up to 2 h
(`withdraw_e2e/driver.rs:156-212`, `ENRICH_TIMEOUT = 120 min`) —
reloading the file each attempt as the daemon writes new bundles.
That loop **is** the "wait for the covering bundle" — no manual poll
of `storedLastSeenBlockSeqNo` needed.

```bash
cd crates/bridge-prover-libraries
# BRIDGE_CONFIG_DIR must already be exported (./L1_config or ./L2_config)
set -a && source "$BRIDGE_CONFIG_DIR/env" && set +a
TS=$(date +%Y%m%d_%H%M%S)

./target/release/relayer withdraw-e2e \
  --gql-endpoint $BRIDGE_GQL_ENDPOINT \
  --prover-state-path "$BRIDGE_CONFIG_DIR/state/prover_state.json" \
  --window-size 128 \
  --bridge-account-id 1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c \
  --bridge-dapp-id    0000000000000000000000000000000000000000000000000000000000000000 \
  --anchor-layer auto \
  --event-wait-s 900 \
  --work-dir "$BRIDGE_CONFIG_DIR/work_dir" \
  --aggregate-proof-bin "$BRIDGE_AGGREGATE_PROOF_BIN" \
  --prover-out-dir "$BRIDGE_CONFIG_DIR/proofs" \
  --prover-seq-no $(date +%s) \
  --dry-run \
  2>&1 | tee logs/withdraw_dry_${BRIDGE_CONFIG_DIR##*/}_${TS}.log
```

`--event-wait-s 900` gives you 15 min to fire the burn in Step 5
(default is 5 min). The log will show
`waiting for WithdrawalInitiated ExtOut event` — that's the cue to
proceed.

### Step 5 — Fire the burn in another shell

```bash
cd crates/bridge-prover-libraries
# On the owner's machine
DST_CHAIN_ID=421614 BRIDGE_ADDRESS="${BRIDGE_ADDRESS:?set the deployed Arbitrum Sepolia address}" \
  EXCHANGE_KEY_PATH=/private/path/to/exchange-owner.keys.json \
  USDC_BRIDGE_KEY_PATH=/private/path/to/bridge-owner.keys.json \
  MODE=shellnet python3 python/test_deploy_and_withdraw_only.py
```

The script deploys a fresh Multisig (two-shot GiverV3.sendCurrencyWithFlag
17→1 on shellnet), funds its ECC[3] through `Exchange.mintAndSend` at
`0:1a…1a`, sends the withdrawal to the dedicated Bridge at `0:1c…1c`,
and polls GQL for the `WithdrawalInitiated` ExtOut. Exchange funding adds no
bridged inventory. A prior finalized deposit supplies the inventory checked by
`getTotalBridged`. The burn is refused with 233 if the inventory is short. The script prints
the captured `seq_no` + `block_hash` + `msg_id`.

The Step 4 shell picks the event up within one poll interval and moves
on to enrichment / prove.

**Timing sanity.** If the printed `seq_no` is within one bundle stride
(`< daemon_last_verified + 1024`), coverage lands in the next bundle
(~12 min). Anything worse and the wait grows linearly — see the
[timing model](#timing-model--why-fresh-deploy-demos-need-tight-lookahead).

### Step 6 — Watch dry-run complete

Expected log signature in the Step 4 shell:

```
INFO capture_next_withdrawal_event: matched dst=:...:026a, seq_no=<N>
INFO enricher: filling ...  timeout_s=7200
INFO enricher attempt        (repeats every 30s until covering bundle lands)
INFO enricher: witness ready  layer_idx=0
INFO subprocess_prover: bridge-event-halo2-prover start
INFO subprocess_prover: aggregate SHPLONK ok, calldata_len=<bytes>
INFO submit_withdraw: dry-run eth_call OK — would submit withdrawByProof(...)
```

Dry-run OK proves the proof is well-formed and the on-chain adapter
accepts it. If dry-run reverts, jump to
[Case 3b](#case-3b--on-chain-withdrawbyproof-revert) — **do not**
submit for real.

> **Note — L1 only: what if the burn fired late and the enricher is
> looping past ~60 min?** L1 is subcritical, so every minute you delay
> the burn past daemon startup adds ~1.4 bundles of catch-up. Diagnose:
>
> ```bash
> E=<event_seq_no from python output>
> L=$(cast call $BRIDGE 'storedLastSeenBlockSeqNo()(uint64)' --rpc-url $RPC --json | jq -r '.[0]')
> COVER=$(( (E + 1023) / 1024 * 1024 ))    # next W·P boundary ≥ E
> BUNDLES_TO_WAIT=$(( (COVER - L) / 1024 ))
> WALL_MIN=$(( BUNDLES_TO_WAIT * 12 ))
> echo "event=$E last_seen=$L covering=$COVER  wait ≈ ${WALL_MIN} min"
> ```
>
> - **`WALL_MIN < 60`** — let the enricher keep looping; it will succeed.
> - **`WALL_MIN ≥ 120`** — the enricher will time out. Either
>   (a) wait, kill after timeout, and rerun with `--replay-latest`
>   once the covering bundle lands; or (b) redeploy at fresh chain head
>   per the relayer runbook
>   [Case 1](./live_relayer_bridge_runbook.md#3-case-1--fresh-deploy-and-cold-start).
>   For **regular repeated** withdrawals switch to L2 (Case 2) — L2 is
>   supercritical, so daemon lag is bounded by construction.

### Step 7 — Real submit

Re-run the same command **without** `--dry-run` (drop `--event-wait-s`
too — a fresh `withdraw-e2e` invocation takes a new baseline snapshot
that will INCLUDE the prior burn's msg_id, so default capture would
never surface it. Add `--replay-latest` to skip baseline and pick the
youngest matching event):

```bash
./target/release/relayer withdraw-e2e \
  ... same flags as Step 4, minus --dry-run ... \
  --replay-latest \
  2>&1 | tee logs/withdraw_real_${BRIDGE_CONFIG_DIR##*/}_${TS}.log
```

The prover PK cache is warm from Step 6, so total wall time collapses
to `submit + confirm` (~30–60s). Look for
`withdrawByProof paid out tx_hash=0x...`.

`withdraw-e2e` sends from `RELAYER_PRIVATE_KEY`, the key `daemon-live`
sends from. Every transaction takes the account's next nonce and replaces
whatever waits there, so a daemon transaction sent while the withdrawal
waits unmined replaces it. `withdraw-e2e` then stops with
`tx confirmation error: transaction 0x… was replaced: another transaction
from 0x… took its nonce …; send it again` instead of waiting for it: run
this step again. The bridge refuses a second payout for the same
nullifier. To keep the two apart, pass another funded key with
`--private-key`.

Verify:

```bash
cast logs --address $BRIDGE --rpc-url $RPC \
  'event WithdrawalExecuted(uint256,address,uint256,uint256)' \
  --from-block -100
```

---

## Case 2 — L2: fresh deploy and steady-state operation

L2 anchoring is the **only** regime that supports repeated withdrawals
against a single deploy. Chain moves `W² = 16384` seq_no every ~91 min;
prover finishes each bundle in ~10 min (SHPLONK-wrapped), giving
`ρ = 0.15` — supercritical. Daemon lag is bounded independent of uptime.
L1 (Case 1) is subcritical and can only support a one-shot demo per
deploy — see [prover throughput analysis](../../bridge-prover-libraries/docs/prover_throughput_analysis.md).

- **[Case 2a](#case-2a--fresh-l2-deploy-first-e2e-withdrawal)** — first
  E2E withdrawal on a fresh L2 deploy (baseline sequence, ~106 min).
- **[Case 2b](#case-2b--sequential-l2-withdrawals-steady-state--stress-loop)** —
  follow-up / repeated withdrawals against the same L2 deploy after
  Case 2a succeeds. This is the only "steady-state" path — L1 cannot
  support it.

---

### Case 2a — Fresh L2 deploy: first E2E withdrawal

**When to use.** Deploying the bridge with `BRIDGE_ANCHOR_LEVEL=2` to
exercise L2-anchoring end-to-end. Everything from Case 1 applies with
the level-swaps below; those are the only L2-specific deviations.

**Level-swap summary.**

| L1 setting | L2 setting |
|---|---|
| `BRIDGE_ANCHOR_LEVEL=1` (or unset) | `BRIDGE_ANCHOR_LEVEL=2` |
| Bundle stride = `W·P = 1024` seq_nos (~5.7 min chain-time) | Bundle stride = `W² = 16384` seq_nos (~91 min chain-time) |
| `compute_bridge_anchors` picks `layer == 1` | `compute_bridge_anchors --level 2` picks `layer == 2` |
| `withdraw-e2e --anchor-layer auto` | `withdraw-e2e --anchor-layer 2 --i-know-the-wait` (strict L2) |
| Fire burn within ~5 min of daemon start | Burn timing is irrelevant to floor wait (see L2 timing model) |

### Step 1 — Deploy and bootstrap `daemon-live` under L2

Follow the relayer runbook
[Case 1](./live_relayer_bridge_runbook.md#3-case-1--fresh-deploy-and-cold-start)
for L2. Check GraphQL, run `compute_bridge_anchors --level 2` and deploy
with `DeployShellnetE2EBridge`. Set the address, seed and destination in
`L2_config/env` with `BRIDGE_CONFIG_DIR=./L2_config` and `BRIDGE_ANCHOR_LEVEL=2`
before starting `daemon-live`.

**Two withdraw-side sanity checks worth doing inline:**

```bash
# 1. Confirm the deployed contract landed on a W²-aligned seed.
export BRIDGE=<new_address>
LAST=$(cast call $BRIDGE 'storedLastSeenBlockSeqNo()(uint64)' --rpc-url $RPC --json | jq -r '.[0]')
python3 -c "print('L2-aligned:', $LAST % 16384 == 0, 'last_seen:', $LAST)"
# 2. Confirm the daemon booted L2 (search logs within 30 s of start):
#    INFO daemon-live: anchor_mode=L2, bundle_stride=16384
```

Then wait for the first L2 bundle to land (~91 min chain + ~10 min
prover ≈ 101 min worst-case, ~50 min typical depending on start
alignment vs next T₂) — `storedLastSeenBlockSeqNo` bumps by exactly
`16384`. Once it does, both `_layerWindows[1]` (L1) and
`_layerWindows[2]` (L2) are populated in a single `verifyBlock` call —
`AckiNackiBridge.sol:_appendLayerHashes` iterates all active layer slots
per successful proof (lines 902–913).

### Step 2 — Seed the bridge treasury

Identical to [Case 1 Step 2](#step-2--seed-the-bridge-treasury-fresh-deploy-only) — level-agnostic.

### Step 3 — Start `withdraw-e2e --anchor-layer 2 --i-know-the-wait --dry-run` in one shell

**Do NOT use `--anchor-layer auto`** under L2 stress testing. Auto
probes L1 first; whenever the event falls inside the L1 window that
follows the covering T₂ (the common case) it resolves to L1 and the
run silently downgrades. Force strict L2 with `--anchor-layer 2
--i-know-the-wait` (the ack is required for explicit L(n≥2) modes;
CLI enforces it — `bin/relayer.rs:483-486`).

Same "start before burning" reasoning as [Case 1 Step 4](#step-4--start-withdraw-e2e---dry-run-in-one-shell):
baseline + wait for a new event is the tool's default correct shape,
and the internal 2 h enricher retry loop absorbs the L2 chain-wait.

```bash
cd crates/bridge-prover-libraries
BRIDGE_CONFIG_DIR=./L2_config
set -a && source "$BRIDGE_CONFIG_DIR/env" && set +a
TS=$(date +%Y%m%d_%H%M%S)

./target/release/relayer withdraw-e2e \
  --gql-endpoint $BRIDGE_GQL_ENDPOINT \
  --prover-state-path "$BRIDGE_CONFIG_DIR/state/prover_state.json" \
  --window-size 128 \
  --bridge-account-id 1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c \
  --bridge-dapp-id    0000000000000000000000000000000000000000000000000000000000000000 \
  --anchor-layer 2 \
  --i-know-the-wait \
  --event-wait-s 900 \
  --work-dir "$BRIDGE_CONFIG_DIR/work_dir" \
  --aggregate-proof-bin "$BRIDGE_AGGREGATE_PROOF_BIN" \
  --prover-out-dir "$BRIDGE_CONFIG_DIR/proofs" \
  --prover-seq-no $(date +%s) \
  --dry-run \
  2>&1 | tee logs/withdraw_l2_dry_${TS}.log
```

Wait for the log line `waiting for WithdrawalInitiated ExtOut event`
before proceeding to Step 4.

### Step 4 — Fire the burn in another shell

```bash
cd crates/bridge-prover-libraries
# On the owner's machine
DST_CHAIN_ID=421614 BRIDGE_ADDRESS="${BRIDGE_ADDRESS:?set the deployed Arbitrum Sepolia address}" \
  EXCHANGE_KEY_PATH=/private/path/to/exchange-owner.keys.json \
  USDC_BRIDGE_KEY_PATH=/private/path/to/bridge-owner.keys.json \
  MODE=shellnet python3 python/test_deploy_and_withdraw_only.py
```

Same script as Case 1 — burn side is level-agnostic. Note the printed
`seq_no` for the diagnostic in Step 5.

### Step 5 — Watch dry-run complete

Expected log signature in the Step 3 shell:

```
INFO capture_next_withdrawal_event: matched dst=:...:026a, seq_no=<N>
INFO enrich_witness: anchor_layer_mode=Explicit(2), i_know_the_wait=true
INFO enricher: filling ... timeout_s=7200                    # 2 h budget
INFO enricher attempt        (repeats every 30s until covering L2 bundle lands)
INFO resolved anchor: L2 (mode=Explicit(2), auto_escalated=false)
INFO chain built: anchor_layer=L2, active_links=1, ...
INFO enricher: witness ready  layer_idx=1                    # 0-indexed → L2
INFO submit_withdraw: dry-run eth_call OK — would submit withdrawByProof(...)
```

`layer_idx=1` is the ground-truth confirmation that the witness is
L2-anchored; anything else (`layer_idx=0`) means an accidental L1
fallback happened. Under `Explicit(2)` this cannot occur by
construction — the enricher passes the level through and the slot
lookup indexes `layer_windows[1]` unconditionally.

**How long to expect.** Chain-side wait to next W²-boundary is bounded
by ~91 min; add ~10 min prover ⇒ ~50 min typical, ~101 min
worst-case. Diagnostic (optional):

```bash
E=<event_seq_no from python output>
COVER=$(( (E + 16383) / 16384 * 16384 ))    # next W²-boundary ≥ E
L=$(cast call $BRIDGE 'storedLastSeenBlockSeqNo()(uint64)' --rpc-url $RPC --json | jq -r '.[0]')
python3 -c "print(f'event={$E} last_seen={$L} covering_T2={$COVER}  wait≈{max(0,($COVER-$L))*0.5/60:.0f} min chain + ~10 min prover')"
```

**If the enricher's 2 h budget expires** (`ENRICH_TIMEOUT = 120 min`,
`withdraw_e2e/driver.rs:162`), the daemon never landed a covering L2
bundle. That's a bundle-lane issue, not a withdraw-lane issue — check
`daemon-live` logs and the verifyBlock runbook.

### Step 6 — Real submit

Same as [Case 1 Step 7](#step-7--real-submit): drop `--dry-run`, add
`--replay-latest` (the burn is already in the baseline of any new
`withdraw-e2e` run), keep everything else including `--anchor-layer 2
--i-know-the-wait`.

---

### Case 2b — Sequential L2 withdrawals (steady-state / stress loop)

**When to use.** After Case 2a's first cycle succeeds, drive 2–3
additional burns through the same L2 rails to exercise repeated L2
anchoring under real chain motion.

**Session budget.** With one bundle ~101 min end-to-end and ~5 min per
`withdraw-e2e` cycle, expect ~2 h between successful withdrawals.
Three cycles fit in a ~6 h operator session.

**Loop shape (per cycle N = 2, 3, …):**

```bash
# 1. Confirm previous WithdrawalExecuted landed
cast logs --address $BRIDGE --rpc-url $RPC \
  'event WithdrawalExecuted(uint256,address,uint256,uint256)' \
  --from-block -1000 | tail -5

# 2. Confirm treasury still funded (seed 3–5 USDC once at Case 2a Step 2)
cast call $BRIDGE 'treasuryBalance()(uint256)' --rpc-url $RPC

# 3. Start withdraw-e2e --dry-run in one shell (baseline snapshot,
#    then internal 2 h enricher wait). Same flags as Case 2a Step 3,
#    with a fresh --prover-seq-no.
./target/release/relayer withdraw-e2e \
  ... same flags as Case 2a Step 3 ... \
  --prover-seq-no $(date +%s)

# 4. Fire a fresh burn in another shell on the owner's machine.
cd crates/bridge-prover-libraries
DST_CHAIN_ID=421614 BRIDGE_ADDRESS="${BRIDGE_ADDRESS:?set the deployed Arbitrum Sepolia address}" \
  EXCHANGE_KEY_PATH=/private/path/to/exchange-owner.keys.json \
  USDC_BRIDGE_KEY_PATH=/private/path/to/bridge-owner.keys.json \
  MODE=shellnet python3 python/test_deploy_and_withdraw_only.py

# 5. Wait for the Step 3 shell to complete dry-run OK (~50–101 min).

# 6. Real submit — same as Case 2a Step 6 (drop --dry-run, add --replay-latest).
```

**What to watch between cycles.**

- Daemon should log a fresh Circuit-2 bundle every ~91 min.
- On-chain `LayerAnchorAppended` should fire **twice per bundle**
  (once for L1 slot, once for L2 slot). Missing L2 emissions signal a
  lost `verifyBlock` on the bundle lane — pause and inspect the daemon
  before continuing the loop.
- Between cycles, `storedLastSeenBlockSeqNo` should be a multiple of
  16384 modulo bundle count. Off-multiple = state divergence.

**Failure isolation.** Because the on-chain anchor path is level-opaque
(constructor stores a single genesis scalar; `_expectedPrevAnchor` uses
per-layer picks; `withdrawByProof`'s `_isKnownLayerAnchor` scans only
the window named by `anchorLayer` — see change log), any revert in
cycle N ≥ 2 is almost certainly reproducing a Case 3b failure mode,
not something L2-specific.
Start with the Case 3b catalog before diagnosing L2.

---

## Case 3 — Incidents & failure modes

When a `withdraw-e2e` run fails or reverts, one of the following four
incident patterns almost always applies. Grouped by where the failure
surfaces:

- **[Case 3a](#case-3a--prover-subprocess-timeout--oom)** — prover
  subprocess timeout / OOM (host side; before the on-chain call).
- **[Case 3b](#case-3b--on-chain-withdrawbyproof-revert)** — on-chain
  `withdrawByProof` revert (proof is well-formed; contract rejects it).
- **[Case 3c](#case-3c--usdcbridge-key-drift-burn-side)** — USDCBridge
  key drift (burn side; the AN-side script itself fails before an event
  is ever emitted).
- **[Case 3d](#case-3d--withdrawtreasuryshortfall--bridge-treasury-empty)** —
  `WithdrawTreasuryShortfall` (crypto path passes; payout leg reverts
  because the bridge treasury has no USDC).

---

### Case 3a — Prover subprocess timeout / OOM

**Symptom.** `withdraw-e2e` fails during the prove stage:

```
ERROR subprocess_prover: bridge-event-halo2-prover exited status=<code>
   OR
ERROR subprocess_prover: timeout after 1800s
```

**Checks.**

1. Params directory size — Circuit 4 needs the C4 PK (~ several GB) in
   `params/`. `du -sh params/` should be ~17 GB total.
2. Free disk on `params/` filesystem — if a prior run truncated the C4
   PK due to ENOSPC, remove the partial `.pk` and let the next run
   regenerate (adds ~5 min to that cycle).
3. RAM headroom — a cold `ackinacki-bridge withdraw` peaked at ~19 GB
   system-wide on the test host (its own process reached 9.5 GB RSS in
   Circuit 4, the aggregate-proof it waits on 12.6 GB). If host swap-thrashes,
   the 1800s timeout expires without progress.

**Recovery.** After freeing resources:

```bash
./target/release/relayer withdraw-e2e \
  ...same flags as Case 1 Step 4, plus --replay-latest... \
  --prover-timeout-s 3600
```

Bumping `--prover-timeout-s` doesn't fix a real OOM — it just delays the
inevitable. Use only when the pipeline was slow (e.g. cold PK cache), not
when the log shows repeated swap.

---

### Case 3b — On-chain `withdrawByProof` revert

**Symptom.** `withdraw-e2e --dry-run` (or real submit) fails with a
Sepolia revert. The log prints the selector.

**Decode with `cast 4byte`** or via `withdrawByProof`'s declared errors:

| Selector | Error | Root cause pattern |
|---|---|---|
| `WithdrawalProofRejected()` | SHPLONK adapter equality prelude failed, or the crypto pairing failed | The 12 inner-instance slots recovered from `proof` calldata (`instances[12..23]`, see `BridgeWithdrawalAggregatorVerifier.sol:33-44`) don't match the `WithdrawalPublicInputs` struct passed alongside — or `_verifyShplonk` returned false. Note that `acc_fr` drift and a missing/mis-selected anchor both revert earlier with the more specific `WithdrawIdentityMismatch` (`AckiNackiBridge.sol:1303`) and `UnknownAnchor` respectively, so if you're seeing `WithdrawalProofRejected` those two are already ruled out. Look for a stale/mis-packed calldata blob or a fresh keygen against the wrong VK. |
| `WrongDstBridge(uint256)` = `0x5ccdadb4` | `pub.dstBridge` is not this bridge's address | The burn on Acki Nacki named another EVM bridge (the argument): `eccBridge.getEvmBridge(dstChainId)` pointed there when it was burnt. That bridge pays it; this one never will. `daemon-withdraw` / `daemon-bridge` park such a file without submitting. |
| `WithdrawIdentityMismatch()` | `pub.dappFr`/`pub.accFr` don't match the bridge's stored withdrawal identity | The identity check in `AckiNackiBridge.withdrawByProof` runs before proof verification. `bridgeWithdrawalAccFr` (and its `dappFr` sibling) are `immutable` on this contract, so a witness "regeneration" cannot clear this — the same witness would be rejected on a rerun. The fix is on the ETH side: redeploy `AckiNackiBridge` with `(dappFr, accFr)` set to the AN-side withdrawal identity the prover is aimed at, or point the prover at the identity the currently-deployed bridge was constructed with. **This installation cannot pay out burns that have already been emitted against the "wrong" identity.** The public inputs of a Circuit-4 proof bind `accFr` (slot 7) and `dappFr` (slot 6) at proving time — these are the bridge-withdrawal identity slots, distinct from `senderAccFr` (slot 5), which is the burning account's own Fr-encoded ID and is not what the contract compares. `AckiNackiBridge.withdrawByProof` checks `pub.dappFr == bridgeWithdrawalDappFr` and `pub.accFr == bridgeWithdrawalAccFr` (both `immutable`), so a burn whose event carries identity X will never verify against a bridge deployed for identity Y. If the operator switches identities by redeploying, users whose burns were emitted before the switch have to be made whole outside this contract (custodial refund, or a fresh burn against the new identity). See [`WITHDRAW_ACC_FR` derivation](#reference-values-chain-invariant-on-shellnet). |
| `NullifierAlreadyUsed(uint256)` | Same nullifier consumed twice | The `withdraw-e2e` command was re-run against the same captured event (identical `(block_id, tokenId, amount, recipient, sender, events_pos)` 7-tuple → identical Poseidon nullifier). Fire a fresh burn — no proof-side workaround exists. `events_pos` is bound into the preimage, so two *distinct* `WithdrawalInitiated` events in the same AN block do not collide — this error truly means the same event was replayed. |
| `UnknownAnchor(uint256 finalRoot)` | `pub.finalRoot` not present in `_layerWindows[pub.anchorLayer]` | Covering bundle not yet on-chain at the given anchor layer, or the proof was built against a stale/mis-selected anchor. Wait for the bundle daemon to submit + confirm the covering bundle, then retry — or fix the anchor selection upstream. A proof whose dry-run passed earlier and now reverts here has lost its anchor to eviction — [Case 3e](#case-3e--anchor-eviction-deadline----anchor-layer-runway-is-finite). |
| `InvalidNumLayers(uint256 numLayers)` | `pub.anchorLayer` outside `1..=MAX_LAYER_HASHES` | Wrong anchor layer supplied. `MAX_LAYER_HASHES = 10` is a compile-time constant in `AckiNackiBridge.sol:65`; check the witness picked a layer inside that range. |
| `WithdrawTreasuryShortfall(uint256,uint256)` = `0xbb651fce` | `pub.amount > treasuryBalance` (`_payFromTreasury`) | Crypto path already passed; only the payout leg is blocked. Seed the treasury via `deposit()` — see [Case 3d](#case-3d--withdrawtreasuryshortfall--bridge-treasury-empty). |

**Dry-run trace (any revert):**

```bash
# Re-run the exact eth_call with --trace for a decoded reason.
# withdrawByProof takes a bytes proof plus a WithdrawalPublicInputs
# struct of 12 uint256s (the last is dstBridge), encoded as a tuple literal
# on the CLI. Selector 0xc7d38069.
cast call $BRIDGE \
  'withdrawByProof(bytes,(uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256))' \
  <calldata_hex_from_log> \
  '(<12 comma-separated pi values from log>)' \
  --rpc-url $RPC --trace
```

**Do NOT** delete `state/prover_state.json` or the witness JSON — the
proof is deterministic per `(event, prover_state)`. Fixing the on-chain
side (wait, redeploy) and re-running the same command regenerates the
same proof against the warm cache.

---

### Case 3c — Exchange funding key drift (before the burn)

If `test_deploy_and_withdraw_only.py` fails during ordinary `mintAndSend`,
check Exchange 1.0.4 at `0:1a…1a`, system dapp `0`. The dedicated Bridge
`0:1c…1c` has no such method. Use `Exchange.abi.json` and compare the
owner pubkey with `EXCHANGE_KEY_PATH` (or `Exchange.shellnet.keys.json`),
as described in [Shellnet test funding keys](../../bridge-prover-libraries/TECHNICAL_README.md#shellnet-test-funding-keys).
Obtain the matching Exchange owner key from the deployment operator;
changing a dedicated Bridge key cannot fix Exchange funding.

Compare the Exchange signing public key on the owner's machine and keep both owner
keys off relayer hosts. The tracked `python/contracts/USDCBridge*.keys.json`
files are public fixtures. Rotate any shared deployment whose Bridge owner matches one.

The user's multisig custodian signs the withdrawal message to the dedicated Bridge.
Reconcile the multisig transaction and its outgoing Bridge message before retrying.

---

### Case 3d — `WithdrawTreasuryShortfall` — bridge treasury empty

**Symptom.** Dry-run (or real submit) reverts with selector `0xbb651fce`
decoded as `WithdrawTreasuryShortfall(<pub.amount>, <treasuryBalance>)`.
`treasuryBalance == 0` on a fresh deploy is the common case; a partial
seed followed by a larger burn is the other.

**Why this happens.** In real cross-chain operation, `treasuryBalance` is
grown by users bridging IN (`deposit()`), and payouts on the AN→ETH leg
draw from that pool. Shellnet demos usually burn on the AN side without a
prior ETH→AN deposit — so the treasury never funds itself organically.
`_payFromTreasury` checks the amount owed before pulling USDC from AAVE.
Withdrawing from AAVE cannot increase the amount owed.

**Fund the wallet and deposit USDC.** On Arbitrum Sepolia,
`DeployShellnetE2EBridge.s.sol` uses the AAVE market's USDC from
`ArbitrumSepoliaAave.sol`. Select Arbitrum Sepolia at <https://faucet.circle.com>.

```bash
cd crates/bridge-prover-libraries
# BRIDGE_CONFIG_DIR must already be exported (./L1_config or ./L2_config)
set -a && source "$BRIDGE_CONFIG_DIR/env" && set +a

cast chain-id --rpc-url "$RPC_URL"  # 421614
cast call $BRIDGE_ADDRESS 'usdc()(address)' --rpc-url $RPC_URL
# expect: 0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d

export USDC=0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d   # Arbitrum Sepolia USDC
export WALLET=$(cast wallet address --private-key $RELAYER_PRIVATE_KEY)
export AMOUNT=1000000    # cover at least one burn (1.000000 USDC)
: "${AN_RECIPIENT:?set AN_RECIPIENT to a 0x-prefixed 32-byte AN account ID you control}"

# 1. Fund $WALLET from Circle's faucet.
#    Select Arbitrum Sepolia, paste $WALLET and request USDC.
cast call $USDC 'balanceOf(address)(uint256)' $WALLET --rpc-url $RPC_URL   # should show ≥ $AMOUNT

# TWO contracts, TWO methods — only step 3 touches the bridge:
#   * USDC.approve(bridge, amount)   — ERC20 allowance on the token contract
#   * bridge.deposit(amount, …)      — the actual bridge call, which pulls
#                                      via usdc.transferFrom(...) internally
#                                      (AckiNackiBridge._pullExactUsdc)

# 2. USDC.approve(spender=$BRIDGE_ADDRESS, value=$AMOUNT) — target is $USDC
cast send $USDC 'approve(address,uint256)' $BRIDGE_ADDRESS $AMOUNT \
  --rpc-url $RPC_URL --private-key $RELAYER_PRIVATE_KEY

# 3. bridge.deposit(...) — target is $BRIDGE_ADDRESS
#    This is a real deposit; use an AN account you control.
cast send $BRIDGE_ADDRESS 'deposit(address,uint256,bytes32)' \
  $USDC $AMOUNT "$AN_RECIPIENT" \
  --rpc-url $RPC_URL --private-key $RELAYER_PRIVATE_KEY

# 4. Confirm
cast call $BRIDGE_ADDRESS 'treasuryBalance()(uint256)' --rpc-url $RPC_URL   # -> AMOUNT
```

**If `deposit()` reverts `ERC20: transfer amount exceeds allowance`
despite a successful `approve`,** the wallet is holding balance of the
*wrong* USDC contract (e.g. the retired Pruvendo mock). Re-run the
`usdc()` check above and fund the correct token via Circle's faucet.

**The top-up credits a real AN destination.** `deposit()` emits a
`Deposit(depositId, msg.sender, amount, anAccount, ts)` event
that the deposit relayer can finalize, including on testnet. Set `AN_RECIPIENT`
to a `0x`-prefixed 32-byte AN account ID you control. Treasury top-ups are not
skipped by the relayer; a dummy destination can leave the credit inaccessible.

**Re-run the withdraw.** After the deposit lands, re-run the same
`withdraw-e2e` (or `replay_withdraw_shplonk.sh`) command. The proof is
deterministic per `(event, prover_state)`, so if it dry-ran successfully
against the empty treasury it will submit successfully now.

**Scaling.** Seed size to cover the burn(s) you plan to test. Default
`test_deploy_and_withdraw_only.py` fires 1 USDC — mint 10 USDC once and
you're good for the demo cycle. Excess USDC in the treasury is not lost:
it stays available for future withdraws.

---

### Case 3e — Anchor eviction deadline — `--anchor-layer` runway is finite

Checked against `98df1a95`.

**Symptom.** A withdrawal that was fine hours ago (L1 deploy) or days
ago (L2 deploy) now fails in one of three ways:

- the dry-run or the transaction reverts `UnknownAnchor(finalRoot)` for
  a proof built while its anchor was still in the window — in
  `withdraw-e2e`, `submit-withdraw`, `daemon-withdraw` or the withdraw
  leg of `daemon-bridge`;
- `withdraw-e2e --anchor-layer auto` stops in the enricher, before
  proving: `auto: L1 (K=…) and all higher active layers rolled out of
  their rolling windows. Event is older than verifier coverage.`;
- `withdraw-e2e --anchor-layer <n>` stops with `proof root … for anchor
  key block … not found in L<n> window — the block has rolled out of the
  L<n> rolling window, or the root rebuilt here is not the one the node
  published`.

**Why this happens.** `AckiNackiBridge` keeps one ring of
`HISTORY_PROOF_WINDOW = 128` anchors per layer. Every successful
`verifyBlock` calls `_appendLayerHashes`, which appends the block's hash
for each layer `1..numLayers` to that layer's ring; once a ring is full,
each append overwrites its oldest entry. `withdrawByProof` accepts
`finalRoot` only while it is in the ring that the proof's `anchorLayer`
names, so the 128th append to that layer after the anchor landed is the
proof's deadline.

The witness builder fixes the anchor by the event and the layer: `K`,
the next `W·P` boundary after the event, for L1; `T_n`, the next `W^n`
boundary, for L(n) (`l1_anchor_boundaries` and `l_n_anchor_boundaries`
in `bridge-prover-lib/src/real_chain_builder.rs`). Re-proving at the
same layer therefore targets the same evicted anchor; only a higher
layer has a later deadline. Escalating cannot pay twice: the nullifier
`Poseidon(block_id, tokenId, amount, hi, lo, sender, events_pos)` takes
no root. `--anchor-layer auto` (the default) escalates by itself, from
the local `prover_state.json`: L1 while `K` is in the L1 window,
otherwise the first of L2, L3, … up to the active layer count whose
window still holds `T_n` (`resolve_anchor_layer` in
`bridge-event-witness/src/enrich.rs`).

**Wall-clock deadlines** (≈ 3 seq/s, `W = 128`, `P = 8`). The deploy
mode is the bridge's `bundleStride()` — `W·P = 1024` on an L1 deploy,
`W² = 16384` on an L2 deploy — and the daemon submits one `verifyBlock`
per stride:

| Deploy | Bundle stride | Appends per layer | L1 anchor lives | L2 anchor lives |
|---|---|---|---|---|
| L1 (`BRIDGE_ANCHOR_LEVEL=1`) | 1024 seq, ~5.7 min | L1 every bundle; L2 every 16th (the `W²`-aligned blocks) | **~12 h** | **~8 d** |
| L2 (`BRIDGE_ANCHOR_LEVEL=2`, shellnet) | 16384 seq, ~91 min | L1 *and* L2 every bundle — every submitted block is `W²`-aligned (`numLayers ≥ 2`) | **~8 d** | **~8 d** |

On both, L3 gets one append per `W³`-aligned block (2 097 152 seq,
~8 d) and keeps an anchor for ~2.8 years, but only from the first such
block the bridge verifies: while `layerWindowLen(3)` is `0`, L2 is the
highest active layer. The clock runs only while the bridge relays — a
layer that gets no appends evicts nothing.

**The L2-deploy sharp edge.** Shellnet is an L2 deploy:
[`docker/relayer/preflight.sh`](../../../docker/relayer/preflight.sh)
refuses any `BRIDGE_ANCHOR_LEVEL` but 2. There the L1 and L2 rings
advance together, one slot per bundle, so an event's L1 anchor — when it
has one — is evicted by the same `verifyBlock` as its L2 anchor.
`--anchor-layer auto`'s L1 → L2 fallback **buys no runway on an L2
deploy**. On an L1 deploy it is real: L2 fills 16× slower than L1, the
`× (W/P) = 16` step of trade-off 3 in
[`EVM-contracts-spec.md`](../../../docs/EVM-contracts-spec.md#15-security-properties-and-observations).
On either deploy the next layer that adds runway is L3 (×128).

**Monitoring recipe.** `anchorRemainingAppends(uint8 layer, uint256
anchor)` returns `N` when the `N`-th further append to that layer
overwrites the anchor (it survives `N − 1`), and `0` when the anchor is
not in the window — evicted, or not appended yet (its key block `K` or
`T_n` is still above `storedLastSeenBlockSeqNo()`). Poll it for every
withdrawal burned on AN and not yet paid, with the layer and root its
proof carries:

```bash
# From the proof withdraw-e2e wrote under --prover-out-dir
# (<NNNNNN> is --prover-seq-no, zero-padded to six digits).
# public_instances_hex holds little-endian field elements:
# slot 9 is finalRoot, slot 10 is anchorLayer, slot 11 is dstBridge.
PROOF=proofs/proof_event_<NNNNNN>.json
ANCHOR=0x$(jq -r '.public_instances_hex[9]' "$PROOF" \
  | python3 -c 'import sys; print(bytes.fromhex(sys.stdin.read().strip())[::-1].hex())')
LAYER=$(jq -r '.public_instances_hex[10]' "$PROOF" \
  | python3 -c 'import sys; print(int.from_bytes(bytes.fromhex(sys.stdin.read().strip()), "little"))')

# Before proving, the enriched witness under --work-dir names the same
# anchor: layer_hash_hex is little-endian too, layer_idx is 0-based.
WITNESS=work_dir/event_<NNNNNN>_witness.json
ANCHOR=0x$(jq -r '.anchor.layer_hash_hex' "$WITNESS" \
  | python3 -c 'import sys; print(bytes.fromhex(sys.stdin.read().strip())[::-1].hex())')
LAYER=$(( $(jq -r '.anchor.layer_idx' "$WITNESS") + 1 ))

cast call $BRIDGE_ADDRESS \
  'anchorRemainingAppends(uint8,uint256)(uint256)' $LAYER $ANCHOR \
  --rpc-url $RPC_URL
```

The byte reversal is not optional: unreversed, the hex is a different
number, and the call answers `0` for an anchor that is alive.

**Alert threshold.** Fire when `remaining ≤ 32` — a quarter of the
window. The runway left then is 32 appends of the anchor's layer:

| Anchor | Deploy | Append interval | Runway at `remaining = 32` |
|---|---|---|---|
| L1 | L1 | 1024 seq, ~5.7 min | **~3 h** |
| L2 | L1 | 16384 seq, ~91 min | **~48 h** |
| L1 or L2 | L2 (shellnet) | 16384 seq, ~91 min | **~48 h** |

The threshold has to cover the gap between two polls plus one
`withdraw-e2e` cycle (~17 min on L1, ~106 min worst case on L2 — see the
[L1](#timing-model--why-fresh-deploy-demos-need-tight-lookahead) and
[L2](#l2-timing-model) timing models). At 32 that means polling an L1
anchor on an L1 deploy at least hourly and the others at least daily.
If you change it, keep `threshold × append interval` above that sum:
`remaining ≤ 8` is ~45 min on the L1 cadence, which an hourly poll can
miss entirely.

**Fix — on alert.** Submit the proof if there is one; re-prove one layer
up if there is none, or if it cannot land before its anchor goes.

1. **A proof exists.** Submit it now; it needs one transaction. A
   running `daemon-withdraw` or `daemon-bridge` submits what is in its
   `--proofs-dir` — check its queue is not blocked (below). Otherwise
   run `relayer submit-withdraw --proof-event <file>`, with `--dry-run`
   first. Do not send from the key of a running daemon: two senders on
   one EOA race for nonces.
2. **Re-prove — L1 anchor on an L1 deploy.** Prove against L2 once the
   event's `T₂ = ⌊e / 16384⌋ · 16384 + 16384` has landed (`e` is the
   witness's `.block_seq_no`; landed means `storedLastSeenBlockSeqNo()`
   ≥ `T₂`): the same `withdraw-e2e` command plus `--replay-latest
   --anchor-layer 2 --i-know-the-wait`. The CLI refuses an explicit
   L(n ≥ 2) without the ack, and `--replay-latest` takes the youngest
   `WithdrawalInitiated` — this burn only if no newer one exists (the
   *Honest scope* note at the top). Once the L1 anchor is gone,
   `--anchor-layer auto` picks L2 by itself.
3. **Re-prove — L2 anchor on an L1 deploy, any anchor on an L2
   deploy.** The only escalation is L3, once the event's
   `T₃ = ⌊e / 2097152⌋ · 2097152 + 2097152` has landed: `--anchor-layer
   3 --i-know-the-wait`, or `auto` after the L2 anchor is gone. `T₃` is
   less than `W³` after `T₂`, and an L2 anchor lasts at least until the
   `verifyBlock` at `T₂ + W³`, so a bridge that keeps relaying lands `T₃`
   before the L2 anchor is evicted. The contract and Circuit 4 accept
   layers up to 10 (`MAX_LAYER_HASHES`, `MAX_ANCHOR_LAYER`) and the
   witness builder builds the chain for any of them, but no run in this
   runbook has proven a withdrawal against L3. Until `T₃` has landed —
   and for good, if the bridge never verifies `T₃` itself — there is no
   fallback: prove and submit inside the ~8 d window.

**An evicted proof in the withdraw queue.** `daemon-withdraw` and
`daemon-bridge` cannot tell an anchor that has left the bridge's window
from one whose covering bundle is not on-chain yet: both revert
`UnknownAnchor`. The scan keeps such a file in `--proofs-dir`, logs a
warning, goes on to the next file and tries it again on the next scan,
without backing off; it never parks it. A file whose anchor was evicted
is therefore tried on every scan and never paid. Re-prove the
withdrawal with `--anchor-layer auto` (the nullifier does not depend on
the anchor) and move the old file out of `--proofs-dir`. If the
re-proven withdrawal was already paid some other way, the scan skips the
old file instead, as `nullifier already used`.

A proof refused with `WithdrawalWindowFull` (the EVM bridge's owner-set
rolling 24-hour withdrawal limit for the token, USDC or NACKL, has no room
for it; the nullifier stays unspent), or a NACKL proof refused with
`NacklNotMinter`, stays in `--proofs-dir` and is tried again on the next
scan; the scan goes on to the next file and does not back off.
`daemon-withdraw-live` keeps such a claim pending and retries it later. `NacklMinterGone` and
`LayerOutOfRange` park the file.

`daemon-withdraw-live` drops a proof whose anchor left the window
(`UnknownAnchor`, or a witness whose anchor rolled out) and builds the
next one with `--anchor-layer auto`, recorded as `"anchor_auto": true` on
the claim in `withdraw-claims.json`. A claim that no active layer covers
any more, once every active layer's boundary for the burn has been
verified, and a NACKL claim refused with `NacklMinterGone`, go to
`"state": "parked"` with the reason, keep their event BOC and are logged
at error level. A parked claim is not tried again; to retry it, set its
state back to `"pending"` and restart the claimer.

**Past the last layer.** A payout whose anchor has left every active
layer cannot be paid. No function in `AckiNackiBridge` pays out without
a Circuit 4 proof against an in-window anchor, and the owner functions
only move USDC between the contract and AAVE or skim what exceeds
`treasuryBalance` (spec §10.1 and §15, invariant 6). The amount stays
booked in `treasuryBalance` and keeps backing other withdrawals; the
contract has no recovery path for it, owner or self-serve.

**Ownership.** No metric watches this deadline: the relayer's metrics
cover GraphQL and the `verifyBlock` loop, not withdrawals. Whoever runs
`withdraw-e2e` for a deploy polls their own unpaid withdrawals until
they are paid.

**Related.** Trade-off 3 of the spec derives the window lengths.
`contracts/ethereum/test/WithdrawAnchorEviction.t.sol` covers the first
anchor evicted by the 129th append, a `seq_no` jump not evicting earlier
anchors, `anchorRemainingAppends` at its edges, and a payout against a
later in-window anchor after the original was evicted. Audit findings ETH-03
(window eviction) and ETH-18 (`anchorRemainingAppends`).

---

## L2 timing model

Extends [Timing model — why fresh-deploy demos need tight lookahead](#timing-model--why-fresh-deploy-demos-need-tight-lookahead).
Every "12 min" in the L1 formula becomes "~101 min" under L2. There is
no L2 fast-case analogous to L1's "burn inside bundle 1 window ≈ 17 min".

| Scenario | catch-up | +covering | +C4+submit | **total** |
|---|---|---|---|---|
| Burn during bundle-1 proving window, L1 anchor unavailable | 0 | 101 | 5 | **~106 min** |
| Burn just after bundle-1 T₂ landed | 101 | 0 | 5 | **~106 min** |
| Burn during bundle-2 proving window | 0 | 101 | 5 | **~106 min** |
| Daemon lag = 1 L2 bundle at burn time | 101 | 101 | 5 | **~207 min** |

**Enrich timeout.** `ENRICH_TIMEOUT` was bumped from 90 → 120 min in
`bridge-relayer-daemon/src/withdraw_e2e/driver.rs:172` to fit the L2
worst-case (~101 min chain + ~10 min prover + 10 min slack). Two hours
is snug — if a bundle stalls beyond that, `withdraw-e2e` errors out and
the operator must diagnose the bundle lane before retrying.

**Consequence for demos.** L2 stress testing is not a "quick demo".
Plan for a half-day session per 3-cycle run, and treat the ~50 min
typical between-cycle wait as unavoidable. L2's value is stress-testing
the deeper anchor chain — timing efficiency is not the goal.

---

## Health checks

**Prove-lane snapshot:**

```bash
# Latest captured witness
ls -lt work_dir/witness_event_*.json 2>/dev/null | head -3

# Latest generated proof
ls -lt proofs/proof_event_*.json 2>/dev/null | head -3

# Circuit 4 PK cache (should be present after first run)
ls -lh params/*event* params/*withdraw* 2>/dev/null
```

**Sepolia snapshot:**

```bash
# All-time WithdrawalExecuted events (deploys are short-lived, so scanning to genesis is cheap)
cast logs --address $BRIDGE --rpc-url $RPC \
  'event WithdrawalExecuted(uint256,address,uint256,uint256)' --from-block 0

# Bridge's escrowed balance
cast call $BRIDGE 'totalEscrowed()(uint256)' --rpc-url $RPC 2>/dev/null || \
  echo "totalEscrowed getter not exposed on this deploy — check via ERC20.balanceOf on the escrow"

# Relayer wallet
cast balance "$(cast wallet address --private-key "$RELAYER_PRIVATE_KEY")" --rpc-url $RPC --ether
```

---

## File & state reference

Everything lives under `crates/bridge-prover-libraries/`. Withdrawal E2E adds
three directories on top of the bundle-lane layout in the parent runbook:

```
crates/bridge-prover-libraries/
├── work_dir/
│   └── witness_event_<seq>.json     ← enriched witness (input to Circuit 4 prover)
├── proofs/
│   └── proof_event_<seq>.json       ← aggregated SHPLONK calldata + PI (env-gated by --prover-out-dir)
├── python/
│   └── test_deploy_and_withdraw_only.py    ← run owner steps on the owner's machine
└── logs/
    └── withdraw_<label>_<ts>.log    ← `relayer withdraw-e2e` stdout+stderr
```

**Cleanup rules:**

- `work_dir/`, `proofs/` — safe to prune between demos. Proof
  regeneration is deterministic; only cost is CPU (~3 min per proof with
  warm cache on the CI prover host).
- Keep shellnet owner keys on the owner's machine and out of the checkout.





