# eth-light-client-relayer

Polls Ethereum beacon `finality_update` **and** `light_client/updates` (current
512-committee), proves a light-client **step** with a real committee
(`COMMITTEE_JSON_PATH` → `export_step_vk_blob`), and calls
`EthBeaconLightClient.submitUpdate` on Acki Nacki.

`finalizeDeposit` flip (owner): `scripts/ursus/flip_deposit_to_light_client.md`.
A watcher in a task of its own asks the beacon node every slot and takes
every checkpoint it finalizes into a queue on disk as it appears
(`<state file>.steps/`); a version signed by fewer than 342 of the committee
waits for a better signed one. The daemon proves the oldest queued
checkpoints in the background, `--parallel-proofs` at once (default 2), and
sends them oldest first. A checkpoint that fails is tried again until it is
on chain, and one the contract already has (its send ran, the answer was
lost) is recorded from `getHead` and `isProvenExecutionBlockHash`; each failed try adds one to
`eth_lc_relayer_checkpoint_failures_total{stage="prove"|"submit"|"rotate"}` at
`GET /metrics` (`--metrics-addr`, `ETH_LC_RELAYER_METRICS_ADDR`), which also carries the
rounds by outcome, the time of the last good one, the queue, the head and the proof times
(`src/metrics.rs`, `docs/eth-light-client.md` §4.7). Ancestry
admits the blocks behind a proven one, headers oldest first, up to 32 per
call. Across checkpoints the daemon missed (it or the beacon node was down)
it sends them back from the next checkpoint, from the headers of
`ETH_RPC_URL`, which it needs to start;
between adjacent checkpoints only with `--submit-ancestry` (default off).
`arbitrum-anchors` sends the span for the epoch each Arbitrum assertion
landed in, which is all the Arbitrum path needs; its own `--metrics-addr`
(`ARBITRUM_ANCHORS_METRICS_ADDR`) serves `arbitrum_anchors_*`
(`src/arbitrum_metrics.rs`).

Both daemons limit retries of a stalled `submitAncestry` batch to three potentially
paid attempts. Each attempt signs once. A confirmation timeout counts because the
light client may already have paid for execution. A failed sender check or an expiry
before broadcast costs no attempt. After three lost confirmations, check the block
hash on chain before retrying manually. The light client keeps a proven hash for
14 days. To submit a span manually, run
`eth-lc-relayer submit-ancestry --checkpoint-hash <newer> --older-anchor-hash
<older>`. `ancestry-one` only reports whether a block sits on a checkpoint's
parent chain, which is necessary for a span to carry it, not sufficient.
Committee rotate: once the contract holds period P and the beacon serves
`updates?start_period=P`, the daemon proves the rotate P→P+1 in the
background (`export_shard_snark`, `export_step_snark`, `rotate_tree_n8`;
`--shard-prover-bin`, `--step-snark-prover-bin`, `--rotate-prover-bin`)
and sends `submitRotate` when the bundle passes its checks against the
contract (`docs/eth-light-client.md` §3.3). It may prepare the next committee early, but
only the current committee and the previous one within its two-hour grace may sign.
With `--no-rotate`, arrange a manual rotation every sync period (about 27 hours)
unless another relayer submits the proof. Submit the rotation proof before the boundary
when possible. If only the previous committee is installed, the daemon keeps its queue
and reports `RotateRequired`. The previous committee remains valid for the first two hours
of the new period. During that window, submit the proof or, if owner rotation is enabled,
use `bridge-owner set-committee`. Once trust expires, proving stops until the owner
installs a verified checkpoint with `bridge-owner re-anchor-checkpoint`. The JSON tuple, hash byte
order, age checks and required independent verification are in `docs/eth-light-client.md`
§Recovery and historical block authentication. The owner must verify the tuple against
the canonical chain before running `bridge-owner re-anchor-checkpoint`. Old blocks are filled only by ancestry from an authorized checkpoint;
standalone late step proofs are refused. Rejected late checkpoints do not exclude newer steps
from the same signing period.
The nodes need tvm-sdk#284's decider (tvm-sdk `v3.1.0.an`).

Every long-running command writes only into the three directories it is
given (bridge-audit#132): `--state-dir` (the state file, its lock and the
temporary file of its atomic write), `--work-dir` (one subdirectory per step
prove, gone once the bundle is read back, and `rotate-<P>/` per rotate, kept
until the contract has moved past P) and `--log-dir` (the command's own log, a
file per day beside stdout, and every prover's transcript). `daemon` reads
them from `ETH_LC_RELAYER_{STATE,WORK,LOG}_DIR`, `arbitrum-anchors` from
`ARBITRUM_ANCHORS_{STATE,WORK,LOG}_DIR`. The one exception is the rotate: its
stages write their proving keys to `<prover-dir>/rotate-keys/` (about 40 GB)
on the first rotate after a binary upgrade. Nothing goes to the system temp
directory or `$HOME`. The contract ABIs are built in; no `*_ABI_PATH` is read.

## Owner operations

Keep owner keys on a separate machine. Build there from this crate with
`cargo build --release --locked --features live-submit --bin bridge-owner`.
The commands use `AN_GRAPHQL_URL`, `AN_LIGHT_CLIENT`, `AN_SENDER` and the light-client
owner's `AN_KEYS_PATH`. The equivalent flags are `--an-graphql-url`, `--an-light-client`,
`--an-sender` and `--an-keys-path`. Set these in the owner's environment only.
Use a fresh sender key. The daemon, `submit-one`, `submit-rotate` and
`submit-ancestry` check the selected light client's `getConfig().ownerPubkey`.
With a connected bridge they also check `getOwnerPubkey()` and every client
returned by `getLightClient` for Ethereum mainnet (1), Sepolia (11155111) and
Hoodi (560048). `arbitrum-anchors` checks the same bridge and registered clients
plus the L2 parent. A shadow client without a bridge checks only its own owner
and logs a warning. A zero bridge with `AN_USDC_BRIDGE` set stops daemon startup.

Both daemons check at startup and again before sending, including clients
deployed since startup. A matching owner key stops the daemon. A failed read
or zero owner key blocks submission. During operation the daemon retries the
check and keeps the completed step proof in memory for the next tick.
A node that cannot read an account now (no state, a bare 404, no answer) is
asked twice more within three seconds. An account missing from its thread's
finalized state, which a just-deployed light client can be, blocks submission
the same way and does not stop a daemon at startup; `arbitrum-anchors` waits
at startup while its bridge or verifier is missing or unreadable. The sender check's
error names the account, with its chain for a light client the bridge
registers, the address, the thread and the height. A daemon stops once an
account it reads (its light client, the bridge, a light client the bridge
registers, the Arbitrum verifier) is still missing after its thread has moved
1,000 blocks on over at least five minutes, or after 10 minutes when the node
reports no height; the error names the address, the thread and the height.
`submit-one`, `submit-rotate` and `submit-ancestry` fail on the first such
error. `eth_lc_relayer_account_unreadable_since_timestamp_seconds` and
`arbitrum_anchors_account_unreadable_since_timestamp_seconds` hold the Unix time
since which such an account has not been readable, 0 while all are; after 10
minutes this is also logged as an error, every 10 minutes.
If the SDK rejects an already expired message before sending (501), both
daemons retry after checking the sender again. This costs no ancestry attempt.
A timeout waiting for the transaction (including 507) can follow an executed
call and counts against the paid ancestry budget.
If the transaction aborts in the action phase with compute exit code 0, the
daemon retries `submitUpdate` or `submitRotate` with the same proof while it
is still current. The aborted transaction does not advance the committee.
For a failed deployment see [light client recovery](../../docker/README.md#recover-an-incomplete-light-client-deployment).

- Run `bridge-owner set-gloas-fork-slot --slot <slot>` after deployment.
- Run `bridge-owner set-fork-schedule` after deployment, after an upgrade from a light client
  older than 1.9.0, and before every Ethereum fork, once its epoch is published. It reads the
  fork versions from `--beacon-url` and `--independent-beacon-url`, stops if the two providers
  disagree or are on another network than the light client, and replaces the contract's table.
  Past a fork the table does not hold, the light client refuses every update (`265`).
- To bootstrap, or to advance a still-active committee with owner rotation enabled, independently
  check the signing committee and period before running `bridge-owner set-committee --bundle-dir <bundle>`.
  Supply `--period <signing-period>` for attestations in the last epoch. Manual committee and
  checkpoint writes require the two-provider checks below; a bundle alone is insufficient.
- For expired trust, run `bridge-owner re-anchor-checkpoint --checkpoint <verified.json>`.
  Neither command takes `--state-dir`. The daemon reads the change from the chain and resumes
  with its existing queue. Check on-chain state before retrying an unconfirmed transaction.
For `set-committee`, `re-anchor-committee` and `re-anchor-checkpoint`, also supply:

```text
--beacon-url https://primary-beacon.example
--independent-beacon-url https://independent-beacon.example
--step-prover-bin /owner/bin/export_step_vk_blob
```

Task references (authenticated access required): `https://github.com/gosh-sh/bridge-audit/issues/198`
requires the verifier ceremony-parameter check against the established reference;
`https://github.com/gosh-sh/bridge-audit/issues/202` requires independent
authentication of initial/recovery committee and checkpoint proposals before owner-key access.
The audit repository is private. The concrete owner inputs and enforcement are described here;
the verifier gate is described in [its README](../../contracts/ethereum/verifiers/README.md).

Install Python 3 and build the matching `export_step_vk_blob` on the owner's machine.
Explicit relative prover paths such as `./export_step_vk_blob` run that file.
HTTP Basic credentials require HTTPS and are sent in an authorization header;
redirects are refused and transport errors omit provider configuration.
For credentialed providers, use protected `BEACON_URL` and `INDEPENDENT_BEACON_URL`
environment values instead of literal flags. Both URLs reach the embedded verifier through
stdin and are absent from its process arguments.
The helper's `--committee-commitment` mode computes the production Poseidon commitment
from all 512 public keys and the aggregate key without loading an SRS or proving.
The public relayer image does not need Python or these owner-side inputs.

Use beacon nodes run by **different operators**. Distinct hostnames alone do not
establish independent ownership. The first node selects a finalized block for the
requested committee period; the second must confirm that exact block and committee.
For checkpoint recovery both nodes also confirm the block named in the checkpoint,
including its slot and execution hash. No separate anchor file is required.
Genesis validators roots and genesis times for mainnet, Sepolia and Hoodi are fixed
in the checker. The accepted trust assumption is that both independent operators
do not lie together; these checks cannot protect against that joint failure.

Before reading owner keys, the command binds the exact proposal, checks both
providers' network/genesis and finalized headers, verifies the committee's SSZ
branch against the selected block root, and recomputes its Poseidon commitment. The
current signing period and the 600-slot recovery window are checked against
the clock. After connecting, `getConfig().l1ChainId` must match the verified
network before the owner call. A failed check sends nothing. The original
verified values are used for signing; the checkpoint file is not read again.
`re-anchor-committee` uses the contract's existing owner recovery operation;
its on-chain trust-window restrictions still apply.

`make test-all` runs this crate with `live-submit`, including `bridge-owner`.
The Rust CI pipeline also runs `cargo test --locked --features live-submit --bin bridge-owner`
from this crate, so the pre-key-read regression is not hidden behind the default features.
The independent SSZ/provider tests run in the hygiene pipeline.

- Before `bridge-owner flip-owner`, read the [restrictions](../../scripts/ursus/flip_deposit_to_light_client.md).
  Pass `--an-usdc-bridge` (`AN_USDC_BRIDGE`) and, for a different bridge owner,
  `--an-bridge-keys-path` (`AN_BRIDGE_KEYS_PATH`). Otherwise both calls use `AN_KEYS_PATH`.
  Before disabling anchors, the CLI checks the bridge signing key against `getOwnerPubkey()`.
  The two changes are separate transactions. If the first succeeds and the second is
  unconfirmed, check `getCommitteeState().ownerRotationEnabled`. If still enabled, rerun
  `flip-owner`. It skips already disabled anchors and finishes the light-client step.

## How it runs

```text
beacon REST ──▶ eth-lc-relayer daemon ──▶ export_step_vk_blob (prebuilt, --step-prover-bin)
   finality_update                         FINALITY_UPDATE_PATH + COMMITTEE_JSON_PATH
   updates?start_period=P-1                   real 512 keys (not OsRng)
                                              proof + public_inputs
                                                    │
                                                    ▼
                              EthBeaconLightClient.submitUpdate(proof, publicInputs)
```

CLI (`cargo run --bin eth-lc-relayer -- …`; `--features live-submit` for AN):

```bash
# 1. See the beacon head (no prove, no AN)
eth-lc-relayer beacon-watch --beacon-url https://lodestar-mainnet.chainsafe.io

# 2. Shadow loop (tests / laptop): mock prove + mock AN, no rotate prove
eth-lc-relayer daemon --beacon-url https://lodestar-mainnet.chainsafe.io \
  --mock-prove --dry-run --no-rotate \
  --state-dir ./state --work-dir ./work --log-dir ./logs

# 3. Live systemd: scripts/ursus/eth-light-client-relayer.service
#    build: cargo build --release --features live-submit
#    ExecStart has no --dry-run / --mock-prove

# 4. Real step prove on the prover host
eth-lc-relayer prove-one --beacon-url … \
  --step-prover-bin ../../eth-light-client-prover/target/release/examples/export_step_vk_blob \
  --srs-path $HOME/srs/hermez-raw-19 \
  --out-dir ./bundle --work-dir ./work --log-dir ./logs

# 4a. The step prover keeps its proving key in STEP_KEY_DIR (inherited from
#     the relayer's environment), or in step-key/ next to the SRS. The first
#     prove of a build generates it there, every later one reads it, and a key
#     another build generated is replaced. STEP_KEYGEN_ONLY=1 generates it
#     ahead of the first prove and stops.

# 5. Pin the Gloas fork slot (after deploy, and again on mainnet once Gloas
#    is scheduled; Sepolia 11296768, mainnet 16179200)
bridge-owner set-gloas-fork-slot --slot 11296768 …
#    and the fork versions (after deploy, and before every Ethereum fork)
bridge-owner set-fork-schedule --beacon-url … --independent-beacon-url … …

# 6. Submit step / rotate
eth-lc-relayer submit-one --bundle-dir ./bundle …
eth-lc-relayer submit-rotate --bundle-dir ./rotate_tree --state-dir ./state …

# 7. Is this deposit's execution hash on the checkpoint parent chain?
eth-lc-relayer ancestry-one --beacon-url … \
  --checkpoint-slot 12345678 --deposit-hash 0x…

# 8. Write the blocks between two proven anchors on-chain (the daemon does it
#    across missed checkpoints, and everywhere with --submit-ancestry; this
#    one-shot needs live-submit)
eth-lc-relayer submit-ancestry --eth-rpc-url … --checkpoint-hash 0x… \
  --older-anchor-hash 0x… \
  --an-graphql-url … --an-keys-path … \
  --an-light-client 'dapp::account' --an-sender 'dapp::account'

# 9. On the owner machine only, if the flip is intended
bridge-owner flip-owner --an-usdc-bridge 'dapp::account' …

# 10. Bridge on an Arbitrum chain: anchor the blocks that hold deposits through
#     ArbitrumBlockVerifier.proveBlock (live-submit), next to deposit-relayer
#     daemon. Sends submitAncestry for each assertion's parent-chain epoch to
#     the light client the bridge names (getLightClient). Keep --state-dir across restarts: the proofs in its state file
#     cannot be fetched again.
eth-lc-relayer arbitrum-anchors --parent-rpc-url … --arbitrum-rpc-url … \
  --bridge-address 0x… --from-block <bridge deploy block> \
  --an-graphql-url … --an-keys-path … --an-token-bridge 'dapp::account' \
  --state-dir ./anchors/state --work-dir ./anchors/work --log-dir ./anchors/logs

# 11. One proveBlock vector from the live chains, for the bench (sends nothing)
eth-lc-relayer arbitrum-vector --parent-rpc-url … --arbitrum-rpc-url … --out ./vector.json
```

`--no-rotate` turns the background rotate off; `submit-rotate --state-dir`
still sends a bundle proved elsewhere, and the next daemon tick reads
`getCommitteeState` and continues. The rotate stages need
`kzg_bn254_21.srs` and `kzg_bn254_20.srs` in `--prover-dir` (the second cut
from the first: `downsize_srs --input kzg_bn254_21.srs --output
kzg_bn254_20.srs --k 20`, built from `eth-light-client-prover`), keep their
proving keys in `<prover-dir>/rotate-keys/`, and each stage is killed after
`--rotate-timeout-secs` (default 10800).

A failed stage is started again after 10, then 20 minutes, from the beacon
node's answers fetched anew; after the third failure in a period the daemon
leaves that period's rotate alone and says so in the log. A `submitRotate`
whose outcome stays unknown is sent again on every tick until it lands or the
contract moves past it. Once the cause
is fixed, remove `<work-dir>/rotate-<P>/` and restart the daemon to prove
period P again.
Pin the Gloas slot with `bridge-owner set-gloas-fork-slot` before proving (`256` until it
is set). A later published date is the same call, including after the flip.
Write the fork schedule with `bridge-owner set-fork-schedule` too (`263` until it is set). The
daemon reads both before it proves and refuses, naming the owner command, what the contract would
refuse after the proof.
`gloas-slot-user-cell --slot <n>` prints an `updateCode` user cell that
carries the slot (`docs/eth-light-client.md` §4.5).

Standalone crate (own `Cargo.lock`). Tests:
`cd crates/eth-light-client-relayer && cargo test --locked --features live-submit` includes the owner CLI tests.
