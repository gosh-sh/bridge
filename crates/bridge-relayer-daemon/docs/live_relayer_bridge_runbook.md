# Live relayer runbook — shellnet to Arbitrum Sepolia (L2 anchoring)

New deployments use Arbitrum Sepolia (421614) and its Aave market.
[The local-network deployment job](../../../tests/e2e/local-net/prover-host/jobs/deploy.sh)
is a test-only `DeployShellnetE2EBridge` example. Owner deployments use
`DeployRealBridge` and the mandatory independent checkpoint gate below.

How to deploy, run and recover `relayer daemon-live`, the AN→ETH relayer that
proves Acki Nacki shellnet state and posts it to an `AckiNackiBridge` on
Arbitrum Sepolia. Withdrawals (`withdrawByProof`, Circuit 4) are paid by `relayer
daemon-withdraw-live`, a process of its own with its own key (compose service
`withdraw-live`), and covered by the withdraw runbook. For a long-running
server use the
[Docker Compose kit](../../../docker/README.md); the commands below are
the direct-CLI equivalent, for development and recovery.

Unless stated otherwise, run commands from `crates/bridge-prover-libraries/` in **bash**: the env
files find each other through `BASH_SOURCE`, and under zsh
`source L2_config/env` silently loads nothing.

## Contents

- [1. How it works](#1-how-it-works)
- [2. Prerequisites](#2-prerequisites)
- [3. Case 1 — Fresh deploy and cold start](#3-case-1--fresh-deploy-and-cold-start)
- [4. Healthy operation](#4-healthy-operation)
- [5. Restart and recovery](#5-restart-and-recovery)
- [6. Reference](#6-reference)

---

## 1. How it works

**Bundles.** The daemon proves one shellnet key block per `W² = 16384`
seq_nos (every 128th key block) and submits it with `verifyBlock`: a Circuit
1A/1B attestation proof plus a Circuit 2 layer-hashes proof, each wrapped and
aggregated by SHPLONK. At shellnet's ~3 blocks/s a window is ~90 min, and a
bundle takes ~10 min (warm cache) to ~14 min (cold) to prove
([measurements](daemon_live_performance.md)), so the prover keeps pace with the
chain. Each `verifyBlock` appends the block's layer hashes to the contract's
per-layer history windows, which withdrawals later prove against.

**BK-set rotations.** There is no rotation circuit. For each rotation block the
daemon proves the block's attestation with Circuit 1A/1B against the
**outgoing** set and submits `applyBkSetUpdate` with the block's block-id tree
leaves L2 (old set commitment) and L3 (new set commitment) — leaf positions 2
and 3, unrelated to L2 anchoring — plus three SHA-256 siblings. The contract
folds them up the 16-leaf tree and requires the result to equal the attested
`blockId` ([EVM spec §7.3](../../../docs/EVM-contracts-spec.md#73-applybksetupdate--rotate-the-bk-set-commitment)).
A rotation takes ~4–5 min to prove ([Proof times](#proof-times)). Shellnet rotates about 5 times
an hour, at most 7.

**Every set the bundles need.** The contract stores the current set
(`storedBkSetCommitment`) and every set a rotation replaced, each with its
rotation block. A `verifyBlock` for a block at or below
`N = storedLastBkSetUpdateSeqNo` must be signed by the set that signed that
block; `expectedBkSetCommitment(blockSeqNo)` names it. The contract therefore
takes rotations any number of bundles ahead of the verified ones, from any
sender. The prover holds one set: it keeps proving bundles with the outgoing
set until the next bundle it proves lies past the rotation, and only then takes
the rotation and proves the next one. `verifyBlock` takes only bundle
boundaries: at `bundleStride` 16384 a block needs at least two layers.

**One prover.** Each tick handles rotations first, then bundles, one at a
time; a rotation never runs in parallel with a bundle.

**L2 only.** `BRIDGE_ANCHOR_LEVEL` must be `2`; the `relayer` binary's built-in
default is `1`. The repo also has `./L1_config`: layer-1 anchoring with
thinning `P = 8`, one bundle per 1024 seq_nos (~5.7 min of chain time). A
bundle takes 1.75–2.4× longer to prove than that, so the prover falls further
behind with every bundle, and every withdrawal waits longer than the one
before. Use it only for a one-off test from a fresh seed; L1 anchoring is
planned to be disallowed, and the Compose kit already refuses it.

## 2. Prerequisites

### Binaries

```bash
cargo build --release --locked -p bridge-relayer-daemon --bin relayer
( cd ../bridge-evm-aggregator && cargo build --release --locked --bin aggregate-proof )
```

Build `compute_bridge_anchors` with `cargo build --release --locked -p bridge-prover-lib --bin compute_bridge_anchors`.

### SRS

`daemon-live` needs `params/kzg_bn254_{17,19,20,21,22}.srs` and does not
download them.

```bash
mkdir -p ~/.cache/halo2-kzg-srs
curl -L --fail -o ~/.cache/halo2-kzg-srs/powersOfTau28_hez_final_21.ptau \
  https://storage.googleapis.com/aptos-circuit-testing-setups/ptau/powersOfTau28_hez_final_21.ptau
# K=22 reads ~/.cache/halo2-kzg-srs/powersOfTau28_hez_final_22.ptau (~4.8 GB),
# which has no known public mirror — copy it from a machine that has it.
cargo build --release --locked -p bridge-prover-lib --bin bootstrap_hermez_srs
./target/release/bootstrap_hermez_srs --k 17 --k 19 --k 20 --k 21 --k 22
```

K=17–20 are cut from the K=20 Hermez file, which the tool downloads and checks
itself; K=21 and K=22 come from their own ceremony files.

### Disk and wallet

- `params/pk_cache/` holds the outer proving keys (Primary ~7.6 GB,
  LayerHashes ~10.5 GB). The first fallback-path attestation generates the
  Fallback key (~3–5 min). Keep at least 20 GB free: a key write that runs
  out of space leaves a truncated `.pk` that breaks every later proof
  ([details](daemon_live_performance.md)).
- Fund a dedicated relayer EOA with ETH on Arbitrum Sepolia. Keep the
  deployer, bridge owner and withdrawal payer separate from it.
  Put its key into the untracked `crates/bridge-prover-libraries/.env` as
  `RELAYER_PRIVATE_KEY=0x…`: `shellnet.common` takes it from there, carries
  no key of its own, and warns when none is set. Never share the key: the
  relayer replaces whatever transaction waits at its account's next nonce,
  so two daemons on one key replace each other's transactions.
- Check the deployer's gas estimate in a Forge simulation before broadcast.
  The relayer checks `owner()` and `pendingOwner()` again before each send.
  If either matches its signer, it exits. Correct the ownership or install
  a dedicated signer before restarting.

### GraphQL

A deploy (`compute_bridge_anchors`) and a cold start of the daemon without
`prover_bk_set.json` build the BK set from GraphQL: `BRIDGE_GQL_ENDPOINT` must
be gql-server 1.5.0 or later, serving `blockchain.latestBkSet`. A server
without it stops both at once with `needs gql-server >= 1.5.0 serving
blockchain.latestBkSet`. A restart whose state directory still fits the
contract does not query it. [§3.2](#32-check-graphql) checks a server.

### Environment

Edit `L2_config/env` as in §3.3. It sources `shellnet.common`
(RPC and GraphQL endpoints, paths, and the keys in `.env`). Every launch also needs:

| Variable | Value | Why |
|---|---|---|
| `BRIDGE_CONFIG_DIR` | `./L2_config` | config and state root |
| `BRIDGE_STATE_DIR` | `./L2_config/state` | `daemon-live` otherwise uses `./state` |

Optional: `BRIDGE_PK_CACHE_DIR=./params/pk_cache`,
`BRIDGE_DUMP_SUBMISSIONS_DIR=./submissions` (saves each `verifyBlock`
calldata for replay), `RELAYER_METRICS_ADDR`, `BRIDGE_GQL_FAILOVER_ENDPOINTS`,
`BRIDGE_RPC_REQUEST_TIMEOUT_SECS` (default 20: how long one request to one
Ethereum endpoint may take before the next endpoint is tried).

**Ethereum RPC.** `RPC_URL` is the primary endpoint and `RPC_FAILOVER_URLS`
(comma-separated, also `--rpc-failover-urls`) the fallbacks, tried in order.
The tracked `shellnet.common` points at an older deployment on Ethereum
Sepolia. Override both settings **after** sourcing it in your local
`L2_config/env`. Use Arbitrum Sepolia URLs only, and set `RPC_FAILOVER_URLS=`
if there are no fallbacks. Keep provider credentials outside the checkout.
Confirm that `cast chain-id --rpc-url "$RPC_URL"` prints `421614`.

- At start the relayer asks every endpoint for its chain id. It refuses to
  start when two disagree or none answers; one that does not answer stays in
  the list. The log line `Ethereum RPC endpoints, in order` names them by host
  only, as every relayer log line does: keys never reach the log.
- A request goes to the first endpoint that is not cooling down. An endpoint
  that times out, answers HTTP 401/403 (a rejected key), 404, 408, 429 or 5xx,
  or refuses with a rate-limit, quota or key error is skipped for 60 s
  (`WARN … endpoint failing, trying the next one`); one that cannot serve a
  particular request (an `eth_getLogs` span over its cap, which Alchemy's
  free tier answers with HTTP 400; pruned history; a block it has not seen
  yet) passes that request on and keeps its place. A revert or `nonce too
  low` is the answer and is not retried elsewhere.
- A signed transaction goes to the first endpoint that accepts it, and copies
  go to the others. Before every transaction the relayer estimates its gas,
  then reads the account's nonce from the chain; a call whose estimate
  reverts sends nothing and changes no nonce. Every transaction takes the
  nonce the chain mines next. One already waiting unmined there is replaced
  (`WARN … replacing it at the same nonce with higher fees`): 25 % above
  what the relayer last paid at that nonce, or above the current estimate
  when it does not know — after a restart — and 25 % more on every later
  attempt, up to 4 times the current estimate; past that a node refuses the
  replacement and the waiting transaction stays. Neither a lost send nor a
  restart while a transaction is stuck stalls the bridge. The replaced
  transaction can be anyone's: the relayer's key must be its own, and
  nobody sends from it by hand while a daemon runs.

To check a list of endpoints without starting the daemon (read-only: chain
id, then the bridge's full state):

```bash
cd crates/bridge-prover-libraries
set -a && source L2_config/env && set +a     # bash: the env files use BASH_SOURCE
cargo test -p bridge-relayer-daemon --lib live_endpoints -- --ignored --nocapture
```

Check before every launch:

```bash
for v in RPC_URL BRIDGE_ADDRESS RELAYER_PRIVATE_KEY BRIDGE_GQL_ENDPOINT \
         BRIDGE_AGGREGATE_PROOF_BIN BRIDGE_VERIFIERS_DIR BRIDGE_PARAMS_DIR \
         BRIDGE_CONFIG_DIR BRIDGE_STATE_DIR \
         BRIDGE_BOOTSTRAP_SEQNO; do
  [ -n "${!v:-}" ] && echo "  ok  $v" || echo "  FAIL $v"
done
[ "${BRIDGE_ANCHOR_LEVEL:-}" = 2 ] && echo "  ok  BRIDGE_ANCHOR_LEVEL=2" \
  || echo "  FAIL BRIDGE_ANCHOR_LEVEL must be 2"
```

---

## 3. Case 1 — Fresh deploy and cold start

Use this for a first deploy, and whenever the current bridge cannot continue
([§5.5](#55-when-to-redeploy)).

**The BK set at the seed.** The bridge starts at a key block S near chain
head, and the contract and the daemon both start with the BK set that signs
block S, or the incoming set after S when S rotates it. The daemon's cold
start builds it from GraphQL — the block manager's snapshot of the current set
(`blockchain.latestBkSet`) and the rotations between that snapshot and S
(`bkSetUpdates`) — and checks every step against the leaves of its block.
That same-server consistency check is not independent deployment approval.
Before an owner deployment, obtain the independently approved checkpoint and
run the mandatory attestation gate described in §3.3.

### 3.1 Pick the seed

```bash
GQL=https://shellnet.ackinacki.org/graphql
HEAD=$(curl -s "$GQL" -H 'Content-Type: application/json' \
  -d '{"query":"{ blockchain { blocks(last:1) { edges { node { seq_no } } } } }"}' \
  | jq -r '.data.blockchain.blocks.edges[-1].node.seq_no')
S=$(( HEAD / 16384 * 16384 ))      # newest W² boundary at or below head
echo "seed S=$S"
```

**S must be at or above L3\*.** The block managers behind GraphQL keep
history only from the height F their history store started at (the largest
F among them); `bkSetUpdates` and the layer hashes below it are gone. L3\* is
the first L3 boundary (a multiple of 2,097,152, ~8.2 days of blocks) at or
above that F, once their stores have no gaps. A bridge seeded below L3\*
reads rows from before F at its first L2 boundary and stops there. Nothing
checks this: ask the block managers' operator for F. The newest boundary
picked above is fine once the chain has passed L3\*; until then, wait.

### 3.2 Check GraphQL

```bash
curl -s "$GQL" -H 'Content-Type: application/json' \
  -d '{"query":"{ blockchain { latestBkSet { height } } }"}' | jq .
```

- `data.blockchain.latestBkSet.height`: the server serves the BK set; the
  height is its snapshot's anchor.
- `latestBkSet: null`: no snapshot yet. The block manager refreshes it every
  minute; the deploy waits up to 180 s for one, the daemon without a limit.
- `Unknown field "latestBkSet"`: gql-server older than 1.5.0. Neither the
  deploy nor a cold start can run against it.

### 3.3 Deploy

#### Independent checkpoint required

Before using either provider's candidate anchors, the owner must independently
approve the target network, seed and complete outgoing BK public-key set.
Obtain the checkpoint and its exact SHA-256 through an authenticated channel
independent of both GraphQL endpoints. A second URL on the same origin is
rejected, but different origins do not prove provider independence: the owner
must establish that separately. Do not generate the trusted pin from an
unreviewed response of either provider.

Build the verifier from the same reviewed checkout on the owner's machine:

```bash
(cd crates/bridge-prover-libraries &&
  cargo build --release --locked -p bridge-prover-lib --bin verify_bridge_bootstrap)
```

Export these public deployment inputs (absolute local paths):

```bash
export BRIDGE_BOOTSTRAP_VERIFIER=/absolute/path/to/verify_bridge_bootstrap
export BRIDGE_BOOTSTRAP_CHECKPOINT=/absolute/path/to/approved-checkpoint.json
export BRIDGE_BOOTSTRAP_CHECKPOINT_SHA256=<independently-approved-sha256>
export BRIDGE_BOOTSTRAP_GRAPHQL=https://primary.example/graphql
export BRIDGE_BOOTSTRAP_INDEPENDENT_GRAPHQL=https://independent.example/graphql
```

The checkpoint JSON has exactly these fields; unknown fields are rejected:

| Field | Meaning |
|---|---|
| `schema_version` | Integer `1` |
| `approval_id`, `an_network` | Owner approval reference and target AN network identity |
| `evm_chain_id` | The actual deployment chain ID, currently `421614` |
| `thread_id` | `DEFAULT_THREAD_ID_HEX` from `bridge-gql-fetcher/src/gql_client.rs` (the default 34-byte zero thread) |
| `seed_seqno` | Approved bundle boundary, within the canonical attestation sequence range |
| `anchor_level` | `1` or `2`; determines the canonical bundle stride |
| `last_bk_set_update_seqno` | Independently approved last rotation at or below the seed |
| `bk_set_commitment` | 32-byte big-endian hex uint256 for the active set after the seed |
| `prev_max_level_layer_hash` | Independently approved 32-byte big-endian layer-root uint256; zero only for genesis |
| `attested_block_id` | Pinned canonical block ID at the seed, or block 1 for genesis |
| `trusted_signers` | Complete outgoing BK set as an array of `{index, public_key}`; index is uint16 and public key is 48-byte compressed hex |

No keys in this file are secret. The approved set must come from outside the
GraphQL sources, not from either provider's `latestBkSet`. The approval must
bind the block ID, layer root, rotation cursor, full BK set and both networks.
The current canonical fetcher supports the default single-thread profile in
which height equals sequence number. Other thread profiles are refused; do
not treat a guessed height/sequence mapping as production qualification.

For both independent endpoints the verifier checks the pinned block ID and
its canonical ID tree, the outgoing BK commitment, the approved layer root,
the active deployment set and rotation cursor, and native BLS attestations
using the existing pinned verification library. Primary requires ceil(2N/3)
distinct trusted signers; fallback requires both rounds with a strict majority
in each. A seed rotation is signed by the outgoing set, while deployment uses
the approved incoming commitment. Genesis uses independently pinned and
attested block 1 to bind the initial set; its deployment anchor and cursor
remain zero. Missing attestations or source history block deployment.

`DeployRealBridge` invokes this verifier through `--ffi` before reading
`PRIVATE_KEY` or starting broadcast. The verifier receives an empty environment
and public arguments only. Its five ABI words must exactly equal the same
in-memory inputs later used by the constructor and recorded in
`deployment_real.json`. The executable is trusted release tooling: verify its
build/source provenance before using it. FFI does not authenticate an arbitrary
replacement executable. No live network is qualified by local synthetic tests.


Run these steps from the repository root on the owner's machine. Keep the
deployment `PRIVATE_KEY` off the relayer host.

1. Compute the level-2 anchors at the boundary `S` from §3.1. Use the same
   GraphQL endpoint as the daemon.

   ```bash
   (cd crates/bridge-prover-libraries &&
     cargo run --release --locked -p bridge-prover-lib --bin compute_bridge_anchors -- \
       --endpoint "$GQL" --level 2 --seed-seqno "$S")
   ```

   Treat that endpoint's output as a candidate, not an independent approval.
   Compare it with the independently approved checkpoint, then export
   `GENESIS_BK_SET_COMMITMENT`,
   `GENESIS_PREV_MAX_LEVEL_LAYER_HASH`, `GENESIS_LAST_BK_SET_UPDATE_SEQNO`,
   `BUNDLE_STRIDE` and `GENESIS_SEED_SEQNO`. Check that the seed equals `S`.

2. Set the [deployment inputs](../../../docs/aave-yield.md#deploy-inputs-that-cannot-be-changed-later)
   and an Arbitrum Sepolia `RPC_URL` (chain ID 421614). Verify `WITHDRAW_ACC_FR` against the AN bridge.
   It is fixed for the life of the EVM bridge. To check a previous deployment,
   use `cast call <old bridge> 'bridgeWithdrawalAccFr()(uint256)'`.

   ```bash
   export GENESIS_LAST_SEEN_BLOCK_SEQNO="$GENESIS_SEED_SEQNO"
   (cd contracts/ethereum &&
     forge script script/DeployRealBridge.s.sol:DeployRealBridge --ffi \
       --rpc-url "$RPC_URL" --broadcast --slow)
   ```

   Each broadcast deploys new contracts. After a timeout or partial broadcast,
   inspect `contracts/ethereum/broadcast/DeployRealBridge.s.sol/421614/run-latest.json`
   and the deployer's latest and pending nonces before retrying.
   If a separate deployer signed, complete `transferOwnership` and
   `acceptOwnership` immediately. Verify that neither `owner()` nor
   `pendingOwner()` is the funded `daemon-live` EOA.

3. With the relayer stopped, archive the previous `L2_config/state/*.json`
   outside its state directory. On the relayer host edit the local
   `crates/bridge-prover-libraries/L2_config/env` after the `source` line.
   Set `RPC_URL` and `RPC_FAILOVER_URLS` for chain 421614, `BRIDGE_ADDRESS` to
   the new `AckiNackiBridge` address, `BRIDGE_BOOTSTRAP_SEQNO` to the numeric
   value of `S`, `BRIDGE_ANCHOR_LEVEL=2` and `GENESIS_LAST_BK_SET_UPDATE_SEQNO`
   to the value from step 1. Keep these deployment settings local.

- `DeployRealBridge` defaults `PREDECESSOR_BRIDGE` to the zero address.
  To use `migrateTreasury`, name the previous bridge on the same chain
  with the same `WITHDRAW_ACC_FR`. It need not be paused and does not
  protect against replay: each withdrawal proof names the one EVM bridge that
  may pay it, the one `eccBridge.getEvmBridge(421614)` returned when it
  was burnt. The cutover is in `docs/aave-yield.md`, "Replacing a bridge on
  the same chain".
- Once the bridge is deployed, the owner of `eccBridge` on Acki Nacki
  calls `setTrustedL1Bridge(421614, <new bridge>, true)` and
  `setEvmBridge(421614, <new bridge>)`. Until `getEvmBridge(421614)`
  returns the new address, `ackinacki-bridge withdraw --bridge-address <new
  bridge>` stops before the burn, and the relayer has nothing to pay: every
  burn names the bridge `getEvmBridge` returned at the time. When a bridge
  already serves 421614, follow the cutover above instead.

### 3.4 Check the new contract

```bash
set -a; source L2_config/env; set +a
c() { cast call "$BRIDGE_ADDRESS" "$@" --rpc-url "$RPC_URL"; }
c 'storedLastSeenBlockSeqNo()(uint64)'          # = S
c 'storedLastBkSetUpdateSeqNo()(uint64)'        # = GENESIS_LAST_BK_SET_UPDATE_SEQNO
c 'storedBkSetCommitment()(uint256)'            # = GENESIS_BK_SET_COMMITMENT
c 'storedPrevBkSetCommitment()(uint256)'        # = 0
c 'expectedPrevAnchor(uint8)(uint256)' 2        # = GENESIS_PREV_MAX_LEVEL_LAYER_HASH
c 'bundleStride()(uint64)'                      # = 16384
```

Compare with the `GENESIS_*` values from `compute_bridge_anchors` in §3.3.
Start the daemon only if every value matches.

### 3.5 Start the daemon

```bash
export BRIDGE_CONFIG_DIR=./L2_config
set -a; source "$BRIDGE_CONFIG_DIR/env"; set +a
export BRIDGE_STATE_DIR="$BRIDGE_CONFIG_DIR/state" \
       BRIDGE_PK_CACHE_DIR=./params/pk_cache \
       BRIDGE_DUMP_SUBMISSIONS_DIR=./submissions
# Run the environment check from §2. For a fresh deployment, first
# archive the previous bridge's state outside this directory as in §3.3.
mkdir -p "$BRIDGE_STATE_DIR" work logs submissions
# the cursor (relayer-state.json) lives in $BRIDGE_STATE_DIR beside the prover state;
# --work-dir holds the proof scratch files, --log-dir the daily log and prover transcripts
nohup ./target/release/relayer daemon-live --work-dir ./work --log-dir ./logs \
  > "logs/live_cold_L2_config_$(date -u +%Y%m%dT%H%M%SZ).log" 2>&1 &
```

Within ~10 s the log shows (abridged):

```
INFO relayer: startup: bridge bundleStride matches chain_stride=16384
INFO relayer: startup: read on-chain state for routing chain_last_seen=<S> chain_bk_upd=<C> local_last_seen=0 local_bk_upd=0 local_initialized=false anchor_level=2 bundle_stride=16384
INFO bridge_relayer_daemon::bk_startup: startup: Cold — seeding with the contract's BK fields seed_policy=Explicit(<S>) commitment=<K> last_bk_set_update_seq_no=<C>
WARN bridge_relayer_daemon::bk_startup: building the prover BK set from GraphQL reason=there is no readable prover BK set file height=…
INFO bridge_relayer_daemon::bk_startup: built the prover BK set from GraphQL commitment=<K> height=… cursor=<C>
INFO relayer: daemon-live starting gql=https://shellnet.ackinacki.org/graphql params=./params prover_state=./L2_config/state
INFO bridge_prover_lib::live_driver: live_driver: bootstrap seed applied — seq_no=<S>, height=<S>, layers=2
```

- `C` is `GENESIS_LAST_BK_SET_UPDATE_SEQNO`, and `prover_state` must be
  `./L2_config/state`.
- `K` is the commitment `GENESIS_BK_SET_COMMITMENT` names, but printed as
  its 32 bytes in little-endian order without `0x`, while `compute_bridge_anchors`
  prints `GENESIS_BK_SET_COMMITMENT` big-endian with `0x`: the two strings
  differ. To compare, reverse the bytes of the value from §3.3:
  `echo "${GENESIS_BK_SET_COMMITMENT#0x}" | fold -w2 | tac | tr -d '\n'`.
- A contract deployed with another BK set stops here, with exit status 1:
  `the BK set built from GraphQL at height … has commitment …, but the
  contract expects …`. `BRIDGE_ADDRESS` and `BRIDGE_GQL_ENDPOINT` name
  different networks.
- `the block-keeper set failed its checks on 3 snapshots …`, exit status 1:
  GraphQL did not return every rotation between its snapshot and the
  target height — below F ([§3.1](#31-pick-the-seed)) it no longer has
  them.
- `the GraphQL server's latestBkSet answer could not be used on 3 attempts …`,
  exit status 1: the snapshot has a field or a key this release cannot read;
  check that `BRIDGE_GQL_ENDPOINT` serves the bridge's network and runs a
  supported gql-server version.
- `Resurrect` or `WarmResume` instead of `Cold` means old local state was
  not archived.
- A daemon at another anchor level than the bridge's stops with
  `bridge … has bundleStride=…, but this daemon runs at L… with stride …`;
  check `BRIDGE_ANCHOR_LEVEL`.
- A bridge deployed before `expectedBkSetCommitment(uint64)` existed stops it
  with `bridge … does not answer expectedBkSetCommitment (…): it was deployed
  before the contract kept every BK set`: such a bridge keeps one outgoing set
  and applies a rotation rule this daemon does not follow. `daemon`,
  `daemon-bridge`, `smoke-fixture`, `submit-verify-block`, `verify-fixture` and
  `verify-prover-proof` refuse it the same way. Redeploy
  ([§5.5](#55-when-to-redeploy)); if the RPC failed, start again.

**Timing.** The seed is trusted, not proven. Rotations after S are proven and
applied as they appear. The first `verifyBlock` comes once the chain passes
S + 16384 (~90 min after S), plus ~10–14 min of proving.

---

## 4. Healthy operation

A bundle, once per window:

```
INFO bridge_prover_lib::live_driver::bundle: === Processing key block at seq_no <B> ===
INFO bridge_prover_lib::live_driver::bundle: key block <B>: primary proof generated in <ms> ms
INFO bridge_prover_lib::live_driver::bundle: key block <B>: Circuit 2 proof generated in <ms> ms
INFO bridge_relayer_daemon::aggregated_source: aggregated_source: bundle wrap+aggregate (attestation + layer) total <ms> ms seq_no=<B>
INFO bridge_relayer_daemon::relayer: verified seq_no=<B> target=<T> fin_type=Primary num_layers=2 tx=Some(0x…)
```

A rotation, for each `bkSetUpdates` event:

```
INFO bridge_prover_lib::live_driver::bk_update: === bk-update drain: processing event at seq_no <N> ===
INFO bridge_prover_lib::live_driver::bk_update: bk-update <N>: primary proof generated in <ms> ms
INFO bridge_relayer_daemon::aggregated_source: aggregated_source: wrap+aggregate bk-update attestation (Poseidon) seq_no=<N> last_seen=<L>
INFO bridge_relayer_daemon::relayer: bk-set update applied seq_no=<N> tx=Some(0x…)
```

A rotation that has to wait for the next bundle — a second rotation past the
boundary of a bundle not yet verified — is not picked up at all until that
bundle is verified, and nothing is logged for it meanwhile. It is proven and
applied right after the next `verified`.

A rotation the contract already holds — applied by another sender, or by this
daemon before a restart — is not proven again: the prover takes it as it is,
one after another when there are several, at startup and while running
(`INFO … prover took a rotation already on the contract rotation=<N>`). When
the one at `storedLastBkSetUpdateSeqNo` does not lead from
`storedPrevBkSetCommitment` to `storedBkSetCommitment`, the daemon stops with
exit status 1 (`daemon: BK set diverged from the bridge — stopping`, naming
both sides). It stops the same way when the prover's BK set is not the set
Acki Nacki signs the next rotation block with (that block's leaf [2]), whether
that rotation is on the contract already or still to be proven. A supervisor starts it again; if it stops the same
way, the prover follows another BK-set history than the bridge — check that
`BRIDGE_GQL_ENDPOINT` serves the network the bridge was deployed for.

When another sender's `verifyBlock` gets ahead, the prover drops the bundle it
is working on, takes the contract's layer windows and goes on with the next
boundary (`INFO … the bridge is ahead of the prover: took its layer windows and
cursor from=<L> to=<M>`). The contract takes any later boundary, so that sender
may have left some out. `daemon-live` needs nothing
from you then, across a layer-3 boundary either: the next bundle's Circuit 2
proof goes through the boundaries left out, up to ten in a row.

Between boundaries every tick finds no bundle yet, and every 16th such tick
logs `INFO … waiting for the next bundle`. `WARN … no new bundle for much
longer than a bundle interval; check the prover and the chain` comes only
after 256 such ticks at L2 (16 at L1), about four hours: by then the prover or
the chain is stuck.

An occasional `WARN … tick failed, will back off` naming the RPC or GraphQL
endpoint is a failed read; the next tick repeats it. A request to an Ethereum
endpoint that gets no answer moves to the next endpoint after 20 s
(`BRIDGE_RPC_REQUEST_TIMEOUT_SECS`); the tick fails only when every endpoint
has failed it. `WARN … endpoint failing, trying the next one` once a minute
means the primary is down and its fallbacks carry the load.

**Snapshot.**

```bash
c() { cast call "$BRIDGE_ADDRESS" "$@" --rpc-url "$RPC_URL"; }
c 'storedLastSeenBlockSeqNo()(uint64)'      # +16384 per bundle
c 'storedLastBkSetUpdateSeqNo()(uint64)'    # last applied rotation
c 'layerWindowLen(uint8)(uint16)' 2         # history kept, up to 128 entries per layer
jq '{seen: .last_observed_on_chain.last_seen_block_seq_no,
     bkN: .last_observed_on_chain.last_bk_set_update_seq_no,
     attempts_since_progress, polls_since_progress,
     bk_update_attempts_since_progress}' \
  "$BRIDGE_STATE_DIR/relayer-state.json"
pgrep -fl 'relayer .*daemon-live'
```

Healthy: `storedLastSeenBlockSeqNo` is at most one window behind chain head,
local `seen` and `bkN` equal the chain values, and
`bk_update_attempts_since_progress` returns to 0 after each rotation.

---

## 5. Restart and recovery

### 5.1 Clean restart

```bash
kill "$(pgrep -f 'relayer .*daemon-live')"     # SIGTERM, graceful exit
pkill -f aggregate-proof                      # a stray child, if any
```

Relaunch with the same exports as [§3.5](#35-start-the-daemon), keeping the
state files. Expect `startup: WarmResume — local state matches the chain`
when the files match the contract, or `startup: WarmResume — local cursor is
behind the contract in the BK-set hold window` when a rotation has landed and
the bundle cursor has not caught up. Either way `seed_policy=Resume`. A proof
that was in progress is lost across the restart and redone (~10–14 min for a
bundle, ~4–5 min per rotation not yet on the contract).

The restart takes the BK set from `prover_bk_set.json` and does not query
`latestBkSet`. When only the file's rotation cursor is off, it is fixed in
place (`… fixing the cursor`). When the file does not fit the prover state, it is
renamed `prover_bk_set.json.mismatch-<unix time>` and the set is built from
GraphQL as on a cold start. `startup: the contract applied BK set updates the
local mirror has not` means another sender applied rotations while the
daemon was down; it takes the contract's BK fields and goes on.

### 5.2 Hard abort after failed submissions

`daemon: stuck — hard aborting` follows the third submission in a row of one
bundle or rotation that the contract refused: a revert the node simulated
before sending
(`execution reverted`, see [§5.3](#53-hard-abort-after-an-on-chain-revert))
or a failed post-submit check (`post-submit drift: …`). RPC failures do not
count — a send the RPC refused (rate limit, connection, nonce) or a receipt
that never came is logged as `… not confirmed — RPC failure, not counted
toward the abort threshold` and retried, and the next tick re-reads the chain,
so a transaction that landed anyway is picked up. The retry resends the
aggregated proof it already has (`… reusing its aggregated calldata`) rather
than spending ~2 min aggregating it again; a refused proof is aggregated
anew. Ticks that only wait for the next bundle count in
`polls_since_progress`, not toward the abort. While another sender keeps the
bridge moving, each new bundle starts the count again, so a broken prover does
not end in this abort: watch for repeated `bridge reverted` warnings.

```bash
ADDR=$(cast wallet address --private-key "$RELAYER_PRIVATE_KEY")
cast nonce "$ADDR" --rpc-url "$RPC_URL"
cast nonce "$ADDR" --rpc-url "$RPC_URL" --block pending   # equal: nothing in flight
```

Compare the snapshot ([§4](#4-healthy-operation)) with the chain: any
difference between local and on-chain cursors means something else changed
the contract — investigate before going on. Otherwise reset the counters and
restart ([§5.1](#51-clean-restart)):

```bash
jq '.last_attempt_seqno = .last_processed_seqno
  | .attempts_since_progress = 0
  | .polls_since_progress = 0
  | .bk_update_attempts_since_progress = 0' \
  "$BRIDGE_STATE_DIR/relayer-state.json" > /tmp/relayer-state.json \
  && mv /tmp/relayer-state.json "$BRIDGE_STATE_DIR/relayer-state.json"
```

If `not confirmed` warnings keep recurring, point `RPC_URL` at an
authenticated endpoint.

`chain drift` errors are not aborts: the daemon keeps retrying, and only an
operator can clear them. `chain still below the last state we saw` means the
chain has stayed for 10 minutes behind a transaction of the relayer or a
`verifyBlock` of another sender it has followed — a reorg that dropped it, or
another chain behind `RPC_URL`; a lag of a few seconds is retried silently.
`bk_set_commitment_without_update` means another contract behind
`BRIDGE_ADDRESS`: the bridge changes its BK set only with a rotation. A bridge
that another sender moved forward, however far, is not drift.

### 5.3 Hard abort after an on-chain revert

The reason ends with `execution reverted, data: "0x<selector>…"`. Fix the
cause before resetting counters:

| Selector | Error | Lane | Cause |
|---|---|---|---|
| `0x87bf1c06` | `AttestationProofRejected()` | both | An attestation public input does not match. On `applyBkSetUpdate` the inputs are `(blockId, oldCommitmentL2, blockSeqNo, attestationLastSeen)`; the proof must be against the outgoing set. |
| `0xe57f07c1` | `PrevAnchorMismatch(supplied, stored)` | verifyBlock | The bundle's Circuit 2 instance 13 does not match `expectedPrevAnchor(numLayers)`. Usually another sender's `verifyBlock` landed between the pre-check and the send; the next tick takes the contract's windows and goes on. If it repeats, the local prover state diverged from the contract ([rebuild per §5.4](#54-new-machine-contract-already-advanced): move the state aside and startup picks `Resurrect`). Populated windows keep their last hash, so `t` does not fall when later key blocks skip higher layers. |
| `0xc3438e78` | `BkSetCommitmentMismatch(supplied, stored)` | verifyBlock | The bundle was proven with the wrong set: a missed rotation, a premature switch to the incoming set, or a rotation applied by someone else. |
| `0x400c4a58` | `NotBundleBoundary(numLayers)` | verifyBlock | The block has fewer layers than a bundle boundary at the bridge's `bundleStride`: at 16384 it needs two. The daemon proves only boundaries, so it means a prover at another anchor level than the bridge's. |
| `0x33af5682` | `BlockSeqNoNotMonotonic(supplied, stored)` | verifyBlock | The block is at or below `storedLastSeenBlockSeqNo` — usually a state reset against an advanced contract. |
| `0x703a55ba` | `StaleBkSetCommitment(supplied, stored)` | applyBkSetUpdate | The rotation's old set is not the contract's current set. The daemon pre-checks this and sends nothing (`off-chain old_commitment … != on-chain …`); on-chain it means someone else applied a rotation. |
| `0xc942350c` | `BkUpdateSeqNoNotMonotonic(supplied, stored)` | applyBkSetUpdate | The rotation is already applied. |
| `0x5e38623e` | `AttestationLastSeenNotBeforeSeqNo(lastSeen, blockSeqNo)` | applyBkSetUpdate | The rotation was proven only after a bundle at or past its seq_no had been verified. |
| `0x24f0a1fa` | `BkUpdateMerkleMismatch(computedRoot, blockId)` | applyBkSetUpdate | The leaves or siblings do not belong to the attested block, or a byte-order regression. |
| `0x56048090` | `BkUpdateDisabled()` | applyBkSetUpdate | The bridge was deployed without the attestation verifiers — redeploy. |

Decode the arguments with `cast decode-error --sig '<signature>' <data>`.
With `BRIDGE_DUMP_SUBMISSIONS_DIR` set, a failing `verifyBlock` can be
replayed from its dump:

```bash
D=$(ls -t submissions/verifyBlock_seq*.json | head -1)
cast call "$BRIDGE_ADDRESS" \
  "verifyBlock(uint8,bytes,bytes,uint256,uint256,uint64,uint8,uint256[10],uint256)" \
  "$(jq -r .fin_type "$D")" "$(jq -r .attestation_proof_hex "$D")" \
  "$(jq -r .layer_hashes_proof_hex "$D")" "$(jq -r .block_id_uint256 "$D")" \
  "$(jq -r .bk_set_commitment_uint256 "$D")" "$(jq -r .block_seq_no "$D")" \
  "$(jq -r .num_layers "$D")" "[$(jq -r '.layer_hashes_uint256 | join(",")' "$D")]" \
  "$(jq -r .prev_max_level_layer_hash_uint256 "$D")" --rpc-url "$RPC_URL"
```

`applyBkSetUpdate` is not dumped.

### 5.4 New machine, contract already advanced

With no local state and a contract past its seed, startup picks `Resurrect`:
it rebuilds the prover state from the contract, builds the BK set the
contract expects from GraphQL (gql-server 1.5.0 or later), checks it against
the contract and resumes — in the rotation hold window too. Nothing has to be
prepared. Startup stops instead (`Stop`) when local state is ahead of the
chain, belongs to another contract, or has a different anchor level; archive
the state dir and investigate.

It also stops with `per-layer windows diverge byte-for-byte` when both sides
are at the same block but hold different layer roots. Either `BRIDGE_ADDRESS`
is another bridge, or the state was written by a relayer that kept proving the
boundaries another sender had left out. Check the address, then move
`prover_state.json` away and restart: startup picks `Resurrect`.

Another sender may have applied several rotations ahead of the next bundle
`B`. Startup then builds the set that signs `B`, `expectedBkSetCommitment(B)`,
not the one the latest rotation replaced, and checks it against leaf [2] of the
first rotation at or above `B`. The prover takes the rotations one at a time,
each after the bundles its outgoing set signs. A restart on those files takes
the contract's BK fields again (`the contract applied BK set updates the local
mirror has not`) and keeps the set file. While GraphQL does not show a rotation
the contract already has, startup retries with backoff (`looking up the
contract's BK fields failed, will retry … GraphQL shows none in B..=N yet`)
instead of stopping.

### 5.5 When to redeploy

- The bridge fell behind GraphQL retention: the log keeps repeating
  `required object /blockchain/blockByHeight is null` for blocks the next
  bundle needs, and the contract can no longer advance.
- Startup refuses to resume and the state cannot be reconciled.
- The bridge does not answer `expectedBkSetCommitment(uint64)`: it was deployed
  before the contract kept every BK set, and this relayer refuses it
  ([§3.5](#35-start-the-daemon)). Withdrawals from it keep working.
- The daemon stopped with `Acki Nacki chain head … is below the bridge's last
  verified block`: the chain head stayed below the bridge for 5 minutes, over
  at least 5 polls in a row. Shellnet was restarted from a new zerostate (or
  `BRIDGE_GQL_ENDPOINT` points at another network), and the new chain cannot
  extend this bridge. This stop exits with status 78 (every other failure
  exits with 1), so a supervisor can tell it apart: the shellnet-l2
  container stays up with the daemon stopped instead of restarting into the
  same stop every few minutes.

Redeploy with [§3](#3-case-1--fresh-deploy-and-cold-start) at a seed near
head. The old bridge stays frozen at its last cursor; update everything keyed
on `BRIDGE_ADDRESS`.

### 5.6 BK set larger than the circuits take

```
ERROR … daemon: BK set too large to prove — idling (runbook §5.6) error=the prover's BK set of 301 keys does not fit the attestation circuits (at most 300); the block at seqNo=<N> cannot be proven
```

Acki Nacki has more block keepers than Circuits 1A/1B take. Nothing that set
signs can be proven: no bundle, and not the rotation that would shrink it. The
daemon keeps running at its longest pause and loads no proving key; restarting
it changes nothing. Withdrawals against bundles already verified keep working,
later ones wait.

- It resumes by itself only if the contract gets a rotation to a set that fits
  before the next bundle boundary. This relayer cannot prove that rotation, and
  a boundary block signed by the large set stops the bundles for good.
- Otherwise the bridge needs circuits with a higher limit, new verifiers and a
  new deployment ([§5.5](#55-when-to-redeploy)).

Watch for it in advance: with `RELAYER_METRICS_ADDR` set, alert when
`relayer_prover_bk_set_size` comes close to `relayer_prover_bk_set_limit`. The
rotation that goes over the limit is still proven, with
`WARN … the last rotation that can be proven` in the log.

---

## 6. Reference

### Files

```
crates/bridge-prover-libraries/
├── shellnet.common              shared development env (RPC, GraphQL, paths; keys from .env)
├── L2_config/
│   ├── env                      local deployment settings from §3.3
│   └── state/                   BRIDGE_STATE_DIR: the one state directory
│       ├── relayer-state.json   relayer cursors, attempt counters, last on-chain snapshot
│       ├── prover_state.json    prover snapshot — the resume point
│       └── prover_bk_set.json   prover's current BK set, rotated on every applied rotation
├── submissions/                 verifyBlock calldata dumps (BRIDGE_DUMP_SUBMISSIONS_DIR)
├── logs/
└── params/                      SRS, inner keys, pk_cache — never delete
```

Never delete the state of a running daemon; archive it (`mv state
state.pre_<ts>`). Without `prover_bk_set.json` the daemon builds the set from
GraphQL again. A `prover_bk_set.json.mismatch-<unix time>` beside it is a file
the daemon set aside because it did not fit the prover state; it can be deleted.

### Proof times

Shellnet's `daemon-live`, 2026-11-15 to 2026-11-18 (72 hours, 48-core host shared with the other
bridge services), from its log lines `proof generated in`, `aggregate-proof subprocess … took` and
`bundle wrap+aggregate … total`:

| Step | Count | Median (range) |
|---|---:|---|
| Rotation: attestation proof (`MAX_SIGNERS` = 300, K=20) | 359 | 141 s (134–212 s) |
| Rotation: `PrimaryAggregatorVerifier` aggregation | 359 | 102 s (95–149 s) |
| **Rotation in all** | 359 | **252 s ≈ 4.2 min** (232–317 s) |
| Bundle: attestation, Circuit 2, both aggregations | 47 | 141 + 99 + 258 s ≈ 8.3 min (sum of medians) |

Rotations came about 5 an hour (at most 7), which kept `daemon-live` about 44% busy. At one rotation
every 5 minutes it would be about 93% busy and fall behind in the slow hours. A withdrawal proof on
the same cores slows it: give `withdraw-live` cores of its own. The Arbitrum local-network e2e prints
the times of its own run (`test_arbitrum_e2e.py::test_74_proof_timings`).

### BK rotation on shellnet

Rotation is controlled by `minBlockKeepers` on `BlockKeeperContractRoot`
(`0:7777…7777`). With 5 active keepers, `minBlockKeepers = 5` stops rotations
and `4` enables them; `setConfig` (owner key in
`config/BlockKeeperContractRoot.keys.json`) overwrites all six config fields
at once, so read the live values (`getConfig`) before calling it. On the
network started on 2026-10-14 rotations have been on since 2026-10-15 (on the
previous one, since the evening of 2026-10-08). Step by step, with rollback:
[`turn_on_bk_sets_on_shellnet.md`](../../../turn_on_bk_sets_on_shellnet.md).

### Server deployment and handoff

The [Compose kit](../../../docker/README.md) wraps the same steps:
read-only preflight on every start, `restart: unless-stopped`, and the kit's
`scripts/status.sh` for a snapshot. Never run two daemons on the
same bridge, key or state. Record for every deployment: the bridge address
and deploy transactions, S, `GENESIS_BK_SET_COMMITMENT`,
`GENESIS_LAST_BK_SET_UPDATE_SEQNO`, `WITHDRAW_ACC_FR`, and — at handoff — the current
`storedLastSeenBlockSeqNo`, `storedBkSetCommitment` and
`storedLastBkSetUpdateSeqNo`.
