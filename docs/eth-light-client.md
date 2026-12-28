# Ethereum beacon light client on Acki Nacki

**Genre:** design and deployment reference (how it works, what runs where, how the pieces
talk). Operations are in the runbooks linked below; proof-system internals are in
`eth-light-client-prover/docs/`.

**Checked against:** branch `github/eth-light-client-prover-m6` at `675cbd5` (bridge PR #36) with
PR #42 (`feature/node-3917-sepolia-lite-client-shadow`) on top. `file:line` citations refer to
that tree. For current owner operations and sender checks see
`crates/eth-light-client-relayer/src/bin/bridge-owner.rs` and `AnInterfaceSubmitter::check_sender`. When code and this text disagree, the code wins.

**Related:** [`eth_light_client_trustless_deposit_plan.md`](eth_light_client_trustless_deposit_plan.md)
(why: the trust model this replaces),
[`crates/eth-light-client-relayer/deploy/shellnet-shadow/README.md`](../crates/eth-light-client-relayer/deploy/shellnet-shadow/README.md)
(shadow deployment kit), [`scripts/ursus/eth_lc_shellnet_e2e.md`](../scripts/ursus/eth_lc_shellnet_e2e.md)
(production E2E), [`scripts/ursus/flip_deposit_to_light_client.md`](../scripts/ursus/flip_deposit_to_light_client.md)
(the owner controls and flip), `eth-light-client-prover/docs/m5_eth_beacon_light_client.md` (circuits).

## 1. What it is

On the ETH → AN deposit path, `finalizeDeposit` proves on Acki Nacki that a `Deposit` receipt sits
in the block whose header the caller supplies, and hashes that header itself, but a receipt proof
cannot say whether that block is on Ethereum's canonical, finalized chain.
`USDCBridge.finalizeDeposit` therefore only accepts deposits whose block hash is already in its
`_acceptedBlockHash` map. Today that map has three writers: a trusted key (the owner,
`setAcceptedBlockHash`), the light client for Ethereum, and the Arbitrum block verifier for an
Arbitrum chain. The light client replaces the owner for Ethereum with a proof of Ethereum finality.

"Light client" is three things, and none of them lives on Ethereum:

| Piece | Where it runs | What it is |
|---|---|---|
| **`EthBeaconLightClient`** | Acki Nacki, one contract per deployment | TVM Solidity contract. Holds the latest finalized Ethereum header (slot, beacon root, execution block hash) and the commitment of the current sync committee. Accepts a ZK proof that a newer finalized header was signed by that committee, then pushes the finalized execution block hash into `USDCBridge`. This is the source of truth. |
| **`eth-lc-relayer`** | a relayer host we run | Rust daemon. Polls a beacon node, runs the prover, sends the proof to the contract. It has no authority: a wrong proof is rejected by the contract, and anyone with a beacon node and enough RAM could run a second one. |
| **`eth-light-client-prover`** | spawned by the daemon on the same host | Halo2/BN254 circuits. The step circuit checks the Altair sync-committee BLS signature and the merkle branches from the signed header down to the execution block hash. Proofs verify on Acki Nacki through the node opcode `ZKHALO2VERIFYWITHVK` against the verification key embedded in the contract (`VK_BLOB`). |

The Ethereum side is read only: a beacon node REST API and, optionally, an execution JSON-RPC.
There is no Ethereum contract, no Ethereum key and nothing to deploy there.

The contract is written in TVM Solidity (`sold` compiler, `TvmCell`, `tvm.accept()`, the `gosh`
builtins), not EVM Solidity. The EVM contracts of the bridge under `contracts/ethereum/` are a
different language dialect and a different chain.

## 2. Components

| Component | Source | Runs on | Notes |
|---|---|---|---|
| `EthBeaconLightClient` | `contracts/an/EthBeaconLightClient.sol`, `contracts/an/EthKeccak.sol` | Acki Nacki | Compiled with `sold` (Linux release `gosh_0.81.0` or newer, `--tvm-version gosh`). **This copy is not what shellnet runs**, and there is no patch that turns one into the other. Shellnet runs the variant maintained in `acki-nacki` `contracts/exchange`: sink as the `0:1a1a…` constant with a constructor sender check, versus the settable `_usdcBridge` here, which also means an extra field in the `updateCode` migration cell. The two have also drifted on ancestry: this copy still hashes with the software `EthKeccak.hash` and still takes `submitAncestry` newest-first, at most 32 headers, so the payload the relayer now builds fails on it — the shadow kit cannot exercise on-chain ancestry until the copy is ported. The standalone copy still accepts only the committee in force on `submitUpdate` and still requires a strictly later period on `submitRotate` (`ERR_STALE_PERIOD`, 245). The placed `exchange/` client authorizes the current Ethereum committee and the previous one for two hours after its period ends; it may also retain a prepared next commitment, which cannot sign early. Historical roots require ancestry from an authorized checkpoint. Both refuse a hand-off that does not change the committee (`ERR_SELF_ROTATION`, 253), both check the Gloas fork slot and the signing domain (§3.2), though only the `exchange/` copy carries its fork schedule across `updateCode`, and both carry `_piForm`, `provenQueue` and the rotate decider. What this repo hands over is not a patch: `contracts/an/place.json` places our own `contracts/an/exchange/EthKeccak.sol` and `contracts/an/exchange/EthBeaconLightClient.sol` onto `contracts/exchange/` wholesale. `scripts/check_place_manifest.py` checks that manifest, not the contents of the files it places. |
| `ZKHALO2VERIFYWITHVK` | tvm-sdk (node VM) | every Acki Nacki node | Verifies a SHPLONK proof against a caller-supplied VkBlob (dispatch `0xC7 0x4A`, see `AGENTS.md`). The rotate proof additionally needs the KZG accumulation decider of tvm-sdk PR #284, released in tvm-sdk tag `v3.1.0.an` (the tag `acki-nacki` `dev` pins). A node built against an older tvm-sdk accepts a rotate proof without checking the inner proofs it aggregates. |
| `USDCBridge` | `contracts/an/exchange/eccBridge.sol` (this repo) | Acki Nacki | Consumer. The zerostate installs the light-client code (`setLightClientCode`), the owner deploys it from the bridge per source chain (`deployLightClient`), and the bridge derives each address from that code salted with the chain id (`getLightClient(l1ChainId)`). Writers besides the owner's `setAcceptedBlockHash`: `acceptBlockHashFromLightClient`, `forgetBlockHashFromLightClient` (sender must be that address; idempotent `delete`), and `acceptBlockHashFromL2Verifier` (`eccBridge.sol:1016`) from the `ArbitrumBlockVerifier` deployed for an Arbitrum chain (`deployL2Verifier`), which admits a block only once its parent-chain block is accepted. `disableOwnerAnchorsOn(chainId)` refuses `setAcceptedBlockHash` for one chain that has a light client or an L2 verifier (`:755-757`, through `_disableOwnerAnchors` at `:759-769`); every other chain keeps the owner writer. |
| `eth-lc-relayer` | `crates/eth-light-client-relayer/` | relayer host | `cargo build --release --features live-submit` for a binary that talks to Acki Nacki; without the feature it can only `--dry-run`. |
| `bridge-owner` | `crates/eth-light-client-relayer/src/bin/bridge-owner.rs` | owner's machine | Build with `cargo build --release --locked --features live-submit --bin bridge-owner`. It reads no daemon state. |
| Step prover | `eth-light-client-prover/examples/export_step_vk_blob.rs` | relayer host, child process of the daemon | The binary `--step-prover-bin` names (`LIGHT_CLIENT_STEP_PROVER_BIN`, prebuilt with `cargo build --release --example export_step_vk_blob`), started with the witness passed through environment variables (`generate_step` in `crates/eth-light-client-relayer/src/prover.rs`). |
| Rotate prover | `eth-light-client-prover/examples/export_shard_snark.rs`, `export_step_snark.rs`, `rotate_tree_n8.rs` | relayer host, child processes of the daemon | Three stages, one binary each: `--shard-prover-bin` (`LIGHT_CLIENT_SHARD_PROVER_BIN`), `--step-snark-prover-bin` (`LIGHT_CLIENT_STEP_SNARK_PROVER_BIN`), `--rotate-prover-bin` (`LIGHT_CLIENT_ROTATE_PROVER_BIN`), all prebuilt with `cargo build --release --features aggregation --example <name>`. The shard stage proves the next committee in 8 shards, the step stage proves the hand-off update signed by the current committee, the tree stage aggregates the nine and writes the bundle `submitRotate` takes (`src/rotate.rs`). |
| Hermez KZG SRS, k=19, k=20 and k=21 | files `kzg_bn254_19.srs` (step), `kzg_bn254_21.srs` (rotate; the release asset of that name) and `kzg_bn254_20.srs` (the rotate's shard stage; cut from the k=21 file with `eth-light-client-prover`'s `downsize_srs --input kzg_bn254_21.srs --output kzg_bn254_20.srs --k 20`, which keeps the ceremony) | relayer host | Same ceremony the opcode is keyed to. Public mirrors have been unreliable; copy from an existing relayer host (`deploy/shellnet-shadow/install-srs.sh` pins the sha256). |
| Beacon node | external | Ethereum | Must serve the light-client REST endpoints (`finality_update`, `updates`). Public ChainSafe Lodestar and Nimbus endpoints do; publicnode does not serve `updates`. |
| Execution node | external, optional | Ethereum | Only for epoch ancestry (`submitAncestry`), see §3.4. |
| Giver | shellnet zerostate giver | Acki Nacki shellnet | Funds the contract on test networks (`deploy/shellnet-shadow/fund-account.sh`). |

## 3. How it works

### 3.1 Overview

```mermaid
flowchart LR
  subgraph ETH["Ethereum (Sepolia or mainnet), read only"]
    BN["Beacon node<br/>REST API"]
    EN["Execution node<br/>JSON-RPC, optional"]
  end
  subgraph RH["Relayer host"]
    D["eth-lc-relayer daemon"]
    P["Step prover<br/>export_step_vk_blob binary"]
    S[("state file, bundles,<br/>SRS k=19, sender key")]
  end
  subgraph AN["Acki Nacki network"]
    N["Node VM<br/>ZKHALO2VERIFYWITHVK"]
    LC["EthBeaconLightClient<br/>TVM Solidity"]
    UB["USDCBridge"]
  end
  subgraph DEP["Deposit path, existing"]
    DR["deposit-relayer / user"]
    AA["eth-lc-relayer arbitrum-anchors"]
  end
  BN -- "finality_update, updates,<br/>genesis, config/spec" --> D
  EN -. "eth_getBlockByHash per span header<br/>(ancestry across missed checkpoints)" .-> D
  D -- "witness JSON + env" --> P
  P -- "proof + public inputs" --> D
  D --- S
  O["Owner machine<br/>bridge-owner"] -- "committee, Gloas, fork schedule, checkpoint, rotation switch" --> LC
  O -- "disableOwnerAnchorsOn" --> UB
  D -- "submitUpdate / submitRotate<br/>(signed external message)" --> LC
  EN -. "eth_getBlockByNumber<br/>(the assertion's epoch)" .-> AA
  AA -- "submitAncestry<br/>(signed external message)" --> LC
  LC -- "zkhalo2VerifyWithVK(VK_BLOB, pi, proof)" --> N
  LC -- "acceptBlockHashFromLightClient<br/>(internal message)" --> UB
  UB ~~~ DR
  DR -- "finalizeDeposit(chainId, header,<br/>txIndex, receiptProof, logIndex)" --> UB
```

Data moves left to right. Ethereum is never written to. Acki Nacki is written to only through
signed external messages from the relayer, and the contract itself decides what to accept.

### 3.2 One step update

Every Ethereum epoch (32 slots, 6.4 minutes) the beacon chain finalizes a new checkpoint. The
daemon turns each one into a `submitUpdate`. The beacon node serves only its latest
`finality_update`, so a watcher in a task of its own asks for it every slot (12 s,
`src/watcher.rs`) and takes it into a queue on disk (`<state file>.steps/`, `src/step_queue.rs`)
when it is a checkpoint the queue and the contract do not have. Proving, sending, the daemon's
backoff and the rotate run in the daemon's loop beside it and never delay it. A version signed by
fewer than 342 of the 512 committee members is not taken, since the contract would refuse it; the
watcher waits for the same checkpoint signed by more. Step proofs run in the background for the
oldest queued checkpoints, `--parallel-proofs` at once (default 2), and each round of the loop
waits up to `--poll-secs` for the oldest one, then sends it. Checkpoints go on chain oldest first,
and a restart proves what the previous run had queued.

A checkpoint whose proof fails, or which Acki Nacki does not take, stays at the front and is tried
again for as long as it takes: the light client cannot move past a checkpoint that is not on
chain. A proof the contract ran and refused (the error carries an exit code) is dropped and the
checkpoint proven anew against what the contract holds then, so a proof pinned to a Gloas slot the
owner has since changed does not stop the light client. A send that never reached the contract (an
HTTP 4xx or 5xx from the gateway, a timeout, a dropped connection) goes again with the same proof.
A send that runs on chain but whose answer is lost leaves the checkpoint on the head, and every
resend is then refused as stale: after any send that does not come back accepted, the daemon reads
`getHead` and `isProvenExecutionBlockHash`, and records a checkpoint the head has reached and whose
hash is proven as on chain. The exit code of a refused message comes from the node's answer
(`node_error.extensions.details.exit_code` in the SDK's error).
Each failed try adds one to the counter `eth_lc_relayer_checkpoint_failures_total`, with
`stage="prove"`, `stage="submit"`, or `stage="rotate"` while the checkpoint waits at a period
boundary for the committee rotate, served at `GET /metrics` when `--metrics-addr` is set (§4.7). The
daemon exits with an ERROR if its watcher stops, so that its supervisor starts it again.
Checkpoints the daemon never saw, because it or the beacon node was down, are logged as an ERROR
and their blocks are closed with `submitAncestry` (§3.4).

```mermaid
sequenceDiagram
  autonumber
  participant B as Beacon node
  participant R as eth-lc-relayer
  participant P as Step prover
  participant LC as EthBeaconLightClient
  participant UB as USDCBridge
  loop every slot, in the watcher task
    R->>B: GET /eth/v1/beacon/light_client/finality_update
    B-->>R: attested + finalized headers, sync_aggregate
    Note over R: a new checkpoint signed by at least 342 goes into the queue on disk
  end
  Note over R: oldest queued checkpoint, P = period of its signature slot
  R->>B: GET /eth/v1/beacon/light_client/updates?start_period=P-1&count=1
  B-->>R: next_sync_committee of P-1, the committee that signed (512 pubkeys)
  R->>B: GET /eth/v1/beacon/genesis, GET /eth/v1/config/spec (cached for an hour)
  R->>P: FINALITY_UPDATE_PATH, COMMITTEE_JSON_PATH,<br/>BEACON_FORK_VERSION, BEACON_GENESIS_VALIDATORS_ROOT,<br/>BEACON_GLOAS_FORK_SLOT
  P-->>R: step_proof.bin + step_public_inputs.bin (in the background, --parallel-proofs at once)
  R->>LC: submitUpdate(proof, publicInputs), signed external message
  LC->>LC: parse PI, participation >= 342 of 512, fork slot, finalized <= attested, slot advances, committee
  LC->>LC: tvm.accept(), then zkhalo2VerifyWithVK(VK_BLOB, publicInputs, proof)
  LC-->>UB: acceptBlockHashFromLightClient(chainId, _piForm(execHash)), only when usdcBridge is set
  LC-->>R: HeadUpdated event
  R->>LC: rePushAnchor(execHash)
  opt checkpoints missed before this one, or --submit-ancestry
    R->>LC: submitAncestry(headerRlps, oldest first, 2 to 33), back from this checkpoint
    LC-->>UB: acceptBlockHashFromLightClient(chainId, _piForm(key)) per block behind it
  end
```

What the contract checks, in order (`contracts/an/exchange/EthBeaconLightClient.sol`, the copy
shellnet runs): the public inputs parse; at least 342 of 512 committee members signed (also
enforced in-circuit); a committee is anchored at all; the Gloas fork slot is set (`ERR_FORK_SLOT_UNSET`,
256) and the proof was made for it (`ERR_WRONG_FORK_SLOT`, 255); the update was signed on the
contract's own network (`ERR_WRONG_NETWORK`, 264) under the fork version its fork schedule has at the
attested slot (`ERR_FORK_SCHEDULE_UNSET`, 263, while the schedule is empty; `ERR_WRONG_FORK_VERSION`,
265); the finalized slot is not after
the attested one (`ERR_BAD_PUBLIC_INPUTS`, 240); the finalized slot moves the head
forward (`ERR_STALE_UPDATE`, 244), and the attested slot is not in the future (261); then the proof's
committee commitment equals one the contract holds for the attested slot's period or the next
one (the last header of a period is signed in the next); then that committee is the current one by Ethereum time, or its predecessor within the first
two hours of the current period, read from the Acki Nacki block time and the network's beacon genesis time (`ERR_COMMITTEE_TOO_OLD`, 259; a network other than mainnet, Sepolia
or Hoodi fails `ERR_UNKNOWN_L1`, 260); then `tvm.accept()` and the opcode. The
contract retains at most three commitments (`KEPT_COMMITTEES`): previous, current and a
prepared next committee. Storage retention does not authorize an expired or future signer. The slot test comes before
the committee test, so a stale update from a wrong committee fails `ERR_STALE_UPDATE` (244), not
`ERR_WRONG_COMMITTEE` (242).
The contract pays for the verification itself, which is why it holds a balance and why a bad
proof only wastes the contract's gas. `submitUpdate` is permissionless: the proof is the
authorization.

The 14 public inputs (`STEP_INSTANCE_LEN` in `eth-light-client-prover/src/step.rs`), each a 32-byte little-endian
field element:

| # | Word | Meaning |
|---|---|---|
| 0 | `attested_slot` | slot of the header the committee signed |
| 1 | `finalized_slot` | slot of the finalized checkpoint the header points to |
| 2, 3 | `finalized_beacon_root` hi, lo | beacon block root of the checkpoint, two 16-byte halves |
| 4 | `participation` | number of committee bits set |
| 5 | `committee_commitment` | Poseidon commitment to the 512 signer keys (what `setCommitteeCommitment` and `submitRotate` anchor) |
| 6, 7 | `execution_block_hash` hi, lo | the finalized execution (EL) block hash, the value the deposit path consumes |
| 8, 9 | `attested_state_root` hi, lo | signed state root, used by the rotate join |
| 10 | `gloas_fork_slot` | first Gloas slot the proof assumed (`GLOAS_FORK_EPOCH × 32`, `2^64 − 1` if not scheduled); must equal `getGloasForkSlot()` |
| 11, 12 | `genesis_validators_root` hi, lo | the network the committee signed on; must equal the root the contract has for its `l1ChainId` |
| 13 | `fork_version` | the four bytes read as a big-endian number (`0x90000076`); must equal what `getForkSchedule()` has at `attested_slot` |

Gloas (ePBS) moves the fields the circuit proves against: the finalized checkpoint from
generalized index 169 to 735, the next sync committee from 87 to 2946, and the execution block
hash from 812 to 2856, where it is the payload bid's `parent_block_hash` rather than the
payload's own `block_hash`. The circuits choose the index per header by comparing its slot with
`gloas_fork_slot`, so one verification key covers both sides of the fork; the rotate proof
exposes the same slot after `period`. The owner sets it with `setGloasForkSlot` or in the
`updateCode` user cell (`abi.encode(uint64)`); until then `submitUpdate` and `submitRotate` fail
with exit code 256, and a proof for a different slot fails with 255.

The signing domain (`genesis_validators_root`, `fork_version`) is public, in the step proof and,
taken from the step proof it folds, in the rotate proof (words 17 to 19). The circuits accept any
values, so one verification key serves mainnet, Sepolia and Hoodi, and the contract decides which
are right: the root is a constant per `l1ChainId`, the version comes from the fork schedule the
owner writes with `setForkSchedule`. The relayer resolves both from the beacon node
(`crates/eth-light-client-relayer/src/source.rs`) and passes them to the prover.

The committee signs with the version of the slot before `signature_slot`, while the contract looks
the version up at `attested_slot`. An update attested before a fork and signed after the fork's
first slot is therefore refused; the daemon does not take such an update and waits for the next one,
which carries the same checkpoint.

The rotate circuit also requires the finalized slot of the folded step to be in the same
sync-committee period as its attested slot. A beacon node's best update of a period satisfies this
unless nothing was finalized in the period; the daemon refuses such an update before proving, and
the owner moves the committee instead.

### 3.3 Sync-committee periods, bootstrap and rotation

The 512-member sync committee changes every 256 epochs (8192 slots, about 27.3 hours). The
contract only accepts proofs signed by the committee whose commitment it holds, so somebody has
to move that commitment forward once per period.

```mermaid
flowchart TD
  A["Fresh contract<br/>committee unset, head 0"] -->|"owner: setCommitteeCommitment(C, P)<br/>from the first proven bundle (bridge-owner set-committee)"| B["Anchored at period P<br/>weak-subjectivity checkpoint"]
  B -->|"submitUpdate every epoch"| B
  B -->|"first finality_update of period P+1"| C{"how is the committee advanced?"}
  C -->|"production: submitRotate(proof)<br/>rotate circuit + tvm-sdk#284 decider on the nodes"| D["Period P+1, proven"]
  C -->|"manual: bridge-owner set-committee<br/>setCommitteeCommitment from the step of P+1"| E["Period P+1, owner-asserted (logged)"]
  C -->|"signer expired after its period + 2h:<br/>owner reAnchorCheckpoint"| F["Period P+n, re-anchored"]
  D --> G["continue stepping"]
  E --> G
  F --> G
```

- **Bootstrap** is the one trusted step of the whole design (weak subjectivity, as in every
  beacon light client): the owner writes the commitment of a committee it believes is honest,
  `setCommitteeCommitment` (`EthBeaconLightClient.sol:458`). The owner CLI takes it from public
  input word 5 of a freshly proven bundle (`bridge-owner set-committee`).
- **Rotate** (`submitRotate`, `EthBeaconLightClient.sol`) proves that the next committee
  is the one the current committee signed for, so the chain of committees becomes trustless.
  The attested header's period is bound to `attestedSlot / 8192 + 1`; a beacon
  `/updates` best update (start of the old period) is a valid hand-off. The
  replaced committee stays until the next rotate and can still advance the head
  for the period it served, so an early rotate does not freeze the rest
  of a period. A rotate can land at the start of a period, so a relayer is
  sure to keep a lagging checkpoint only while nobody rotates; one whose
  committee was dropped is skipped and its blocks go to the span behind the next. The daemon
  starts the rotate of period P as soon as the contract holds P and the
  beacon serves `/updates?start_period=P`: it fetches that update and the
  one of P−1 (whose next committee is the current one), and runs the three
  rotate stages in the background while steps of P keep going. The stages write into
  `<work-dir>/rotate-<P>/`, so restart resumes completed stages. The daemon checks the
  current committee, period, fork slot and pinned rotate verification key before submission.
  The signing committee may act only during its Ethereum period and the next two hours.
  A prepared next committee cannot sign before its period begins (261). Expiry is measured
  from genesis and period number, never from message arrival; historical rotations cannot
  restart an expired client. The daemon reads `getTrustState` before work, stops proving and
  retains the queue while trust is inactive, and resumes after owner recovery. Checkpoints
  rejected with 259 or a dropped committee's 242 are removed with their blocks still owed;
  a checkpoint behind the on-chain head (244) becomes ancestry work without excluding newer
  steps signed by the same committee. After owner recovery the daemon adopts the trusted
  on-chain head and owes the gap back to the oldest pending checkpoint.

  A stage that fails is started again after 10 minutes, then after 20, each time from the
  beacon node's answers fetched anew; the third failure in a period leaves that period's
  rotate alone, and the log says so. A `submitRotate` whose outcome stays unknown (the wait
  timed out, the node did not answer) does not hold up the steps of P: it is sent again on
  the following ticks until it lands or the contract moves past it. A bundle proven for another Gloas fork
  slot than the contract's `getGloasForkSlot` is not sent; it is proven again. One whose fork version
  the contract's `getForkSchedule` does not have at its attested slot is kept until the owner runs
  `bridge-owner set-fork-schedule`. To prove a
  period again by hand once the cause is fixed, stop the daemon, remove
  `<work-dir>/rotate-<P>/` and start it again.
- **Missed rotation.** The daemon reports `RotateRequired`, retains the queue and waits
  for the contract to advance. It continues normal rotate retries unless started with
  `--no-rotate`. While trust and owner rotation are active, the owner can independently
  check a new signing committee and run `bridge-owner set-committee --bundle-dir <bundle>`.
  Supply `--period` for the final epoch. After expiry use checkpoint recovery.
  The [owner CLI preflight](../crates/eth-light-client-relayer/README.md#owner-operations)
  requires two beacon providers run by different operators. It verifies network identity, finalized headers, the committee SSZ branch
  and the production Poseidon commitment before reading the owner's key.
- **Recovery checkpoint:** `reAnchorCheckpoint(committeeCommitment, period, finalizedSlot,
  finalizedBeaconRoot, executionBlockHash)` atomically installs an owner-verified finalized
  Ethereum checkpoint and the current committee. Both hashes use Ethereum byte order;
  `committeeCommitment` is the numeric Poseidon field element. The owner must independently
  verify that the finalized header, execution hash and current committee belong to the same
  canonical Ethereum chain; this call trusts that complete tuple and does not verify an SSZ
  committee proof. The period must equal the wall-clock period, the checkpoint must be at most
  two hours old and cannot move the finalized head backwards. Equal-slot recovery requires
  identical roots. It emits `CheckpointReAnchored` (708) and increments `reAnchorsApplied`.
  The operation is available before and after `disableOwnerRotation`; it does not re-enable
  routine owner rotation. Committee-only `reAnchorCommittee` / `setCommitteeCommitment`
  refuse an expired initialized client with 262: after an outage they cannot replace the
  required complete checkpoint tuple. While trust is active, committee-only resets remain
  available under their existing owner-rotation rules and clear ancestry authorization.

### Recovery and historical block authentication

Each signing committee expires at `genesis + (period + 1) * 98304 + 7200` (exclusive).
During its own period it can authenticate new finalized heads; in the next period its
remaining grace is exactly two hours. There is no future-signer authorization. Clock checks
use Acki Nacki block time and the configured Ethereum genesis; an unsupported chain is 260.
The step/rotate proof format and verification keys are unchanged.

`submitUpdate` never registers a root behind the current finalized head. Historical blocks
must be linked by `submitAncestry` to a root authorized by a valid new step, by
`reAnchorCheckpoint`, or by an earlier successful ancestry walk from such a root. Every RLP
parent link is checked with Keccak. A forged intermediate header reverts the whole call.
At most 33 headers (32 new predecessors) fit in one call, and callers may chain those calls.
An unproven endpoint is 249; a cached endpoint without this provenance is 262. When trust
has expired, ancestry also refuses with 259 until recovery. Previously accepted blocks remain
available for deposit proofs within the existing retention window; expiry does not erase them.

Owner committee resets and upgrades clear ancestry authorization, while retaining the old
accepted hashes for already proven deposits. After an upgrade install a fresh recovery
checkpoint before starting a new ancestry walk. A valid advancing step also works if the
committee retained by migration is eligible at the time of the upgrade. Migration from
1.8.0 or the earlier 1.8.1 build with code hash `4b383b84…` carries only the latest installed
committee, which may be the prepared next committee after an early rotation. In that case,
prepare a verified checkpoint for the current period and install it as part of the upgrade.
Upgrades from this release preserve the held committee set. The fork schedule is preserved from
1.9.0 on; after an upgrade from an earlier version it is empty, and every proof reverts 263 until
`bridge-owner set-fork-schedule`. To upgrade from an earlier version, stop `eth-lc-relayer daemon`,
call `updateCode`, run `bridge-owner set-fork-schedule`, remove `<work-dir>/rotate-*` (stages of the
earlier circuit) and start the relayer and prover binaries of the same release. `eccBridge` builds
the initial data of the clients it deploys, so before `deployLightClient` upgrade the bridge to the
build of the same release and call `setLightClientCode` with the new code. Owner
recovery replaces the ancestry authorization set; old cached endpoints do not acquire it
merely because they remain in the 14-day window. Ancestry checks the fixed window relative
to the finalized head, so deposits older than that window require a separate retention decision.

On the owner machine, independently verify the checkpoint tuple, and write a file containing:

```json
{
  "committeeCommitment": "0x<verified Poseidon commitment>",
  "period": 1500,
  "finalizedSlot": 12288000,
  "finalizedBeaconRoot": "0x<verified finalized beacon root>",
  "executionBlockHash": "0x<verified execution block hash>"
}
```

The numbers above illustrate the format; use the current period and a finalized slot no more
than two hours old. Get the current committee from the same canonical chain; at a period
boundary it may differ from the finalized header's committee. Check independent full-node
sources before signing. Both providers must run under different operators. The first
selects a finalized committee block and the second confirms that same block and committee.
Both also confirm the exact block, slot and execution hash in the checkpoint file.
Network genesis roots are fixed in the checker; no separate anchor manifest is needed.
The remaining risk that both operators lie together is accepted:

```bash
bridge-owner re-anchor-checkpoint --checkpoint verified.json \
  --beacon-url https://primary-beacon.example \
  --independent-beacon-url https://independent-beacon.example \
  --step-prover-bin /owner/bin/export_step_vk_blob \
  --an-graphql-url <endpoint> --an-keys-path <owner-keys.json> \
  --an-light-client <client> --an-sender <sender>
```

Build the [owner CLI](../crates/eth-light-client-relayer/README.md#owner-operations) with
`live-submit`. It never accesses daemon state. Keep the existing state directory and
an execution RPC that serves the headers of the gap. The daemon adopts the
new on-chain checkpoint and backfills from it. A request rejected with 262 is rebased to the
current authorized head; an expired client keeps owed spans until recovery. If the command's
confirmation is lost, inspect `getTrustState`/`getHead` and retry only after checking the tuple.

### 3.4 From a checkpoint to a deposit

A step proves one execution block per epoch, the checkpoint. The contract records it in its own
`_provenEthSlot` map (hash → Ethereum slot) and pushes it into `USDCBridge` through an internal message
(`_pushExecHash`, `_notifySink`). A hash older than 14 days behind head (`PROVEN_WINDOW_SLOTS`) is not
live. The other 31 blocks of the epoch are covered by **ancestry**: `submitAncestry(headerRlps)`
hashes each RLP header with the `gosh.keccak256` builtin and links them by RLP `parentHash`. The
payload is oldest first, 2 to 33 headers: the last one must already be proven, and every header
before it is pushed. Every block names its parent's hash, so the chain of hashes back from a
proven block is all the proof the others need; a call's oldest header is proven for the next call,
so calls of 32 blocks reach back over any distance inside the window. An admitted block gets the
proven block's slot minus its distance from it, never earlier than its own slot, and one already
outside the window is not admitted.
`eth-lc-relayer arbitrum-anchors` sends the span for the epoch each Arbitrum assertion landed in,
once the light client's head has passed that epoch (`src/arbitrum.rs`). The daemon sends it for
the blocks between two checkpoints it put on chain one after the other when checkpoints are
missing between them, in calls of up to 32 blocks back from the newer one, several per tick, from
the headers of `ETH_RPC_URL` (required). With `--submit-ancestry` (default off) it does the same
between adjacent checkpoints, which admits every block of the followed chain.

**Ancestry now fits the gas limit.** The software `EthKeccak.hash` is gone; one 642-byte Sepolia
header cost **64.68 M** gas through it and costs **4,722** through the `KECCAK256` instruction
(opcode `0xC7 0x4B`). Measured on a locally built node, compute and action phase both, with the
client at exactly its `MIN_BALANCE` floor: **748,015** gas for a 5-header span and **1,976,017**
for a full 33-header span, against the **10 M** per-transaction limit (p20/p21). Those measurements predate the committee deadline and ancestry-provenance checks.
The current call hashes its authorized endpoint before `tvm.accept()`; remeasure gas on the target node. A span whose far end is not a proven anchor
is refused inside that pre-accept credit and costs the light client nothing; one whose *middle* is
forged still costs it the walk (1,917,462 gas measured), the same exposure `submitUpdate` has
carried since 1.4.1. The walk goes back from the proven end, so a forged header breaks at the
first link it checks.
This needs a node whose VM carries the instruction and a `sold` built against that SDK; against
an older node the light client throws on an unknown opcode. `EthKeccak.sol` keeps only
`rlpParentHash`, which is now where most of the gas goes.

**What a span needs.** Its newest header proven and inside the window. The contract also still
accepts a skipped checkpoint behind the head with its own proof and its own slot (the signer may
be the committee in force or the one the last rotation replaced); the daemon does not send those,
it closes missed checkpoints with ancestry instead. Both `daemon` and `arbitrum-anchors` keep
the span queued if they cannot verify the sender before signing. These checks do not count
toward the three `submitAncestry` attempts. A timeout after broadcast can count as an attempt.
The daemon gives up if the headers stay unfetchable past the grace period, it exhausts the
attempts, or the older checkpoint is missing from the chain behind the newer one. It logs both
ends at ERROR level. Until the block is anchored, `finalizeDeposit` fails with
`ERR_UNKNOWN_BLOCK` (224). The owner can use `setAcceptedBlockHash` only while owner anchors
are enabled for that chain.
First `EthKeccak` defects found on shellnet 2026-09-11
([PR #36](https://github.com/gosh-sh/bridge/pull/36)).

`rePushAnchor` (`EthBeaconLightClient.sol:404`) re-sends an already proven hash to the bridge.
The push is `bounce: true`; a bounce (bridge not yet configured, wrong address) emits
`AnchorPushBounced` and the daemon retries with `rePushAnchor` on the next accepted update.

**Anchor keys are not Ethereum byte order.** The step circuit splits a 32-byte hash with
`node_hi_lo`, which reads each 16-byte half little-endian, so the contract *stores* everything by
`(LE(h[0..16]) << 128) | LE(h[16..32])`. A block explorer's `0xaf0919eb…` is stored as
`0xa3e073c2…`. Keccak inside the VM returns Ethereum order, so `submitAncestry` re-packs through
`_piForm` before touching `_provenEthSlot`, and the daemon re-packs through `anchor_key_hex`
before calling `rePushAnchor`. Calling either with the explorer's order silently misses the map:
`ERR_UNKNOWN_CHECKPOINT` / `ERR_NOT_PROVEN` (compute phase, exit 252).

The bridge is keyed differently. `finalizeDeposit` computes the block hash on Acki Nacki as
`keccak256(header)` of the RLP header it is given, which is the hash in Ethereum byte order, and
that is the word it looks up in `_acceptedBlockHash`. `_piForm` is its own inverse, so `acceptBlockHashFromLightClient` and
`forgetBlockHashFromLightClient` are sent `_piForm(stored)`, the Ethereum-order hash. Everything
on the light client itself — `rePushAnchor`, `getHead`, `isProvenExecutionBlockHash` and its own
`isAcceptedBlockHash` — still speaks the stored key. For the same block, the light client's
`isAcceptedBlockHash` is asked the stored key and the bridge's the Ethereum-order hash.

The light client does not change `finalizeDeposit`: it still reads `_acceptedBlockHash`. Only the
writer of that map changes.

### 3.5 The trust switches

The retained owner authority described here was checked against `98df1a9`:
`contracts/an/exchange/eccBridge.sol:599` (direct writer), `:615` / `:625`
(client code and deployment), `:671` (flip), `:915` / `:954` (upgrade and reset);
`contracts/an/exchange/EthBeaconLightClient.sol:763` (rotation flip), `:795`
(re-anchor), `:827` / `:855` (upgrade and migration). These citations refer to
that commit rather than the older tree cited at the top of this document.

Two switches disable routine owner anchor writes and routine owner committee updates.
Both contracts retain their owner keys and upgrade authority. Only the owner runs
`bridge-owner flip-owner`, off the relayer host. It checks that the bridge's
`getLightClient(l1ChainId)` matches `AN_LIGHT_CLIENT` for the chain the client reports.
It checks the light-client owner key and that a committee exists before either transaction.
If owner anchors are still enabled, it checks the bridge signing key against `getOwnerPubkey()`.
It disables the bridge's owner anchors for that L1, then disables owner rotation on the
light client. Use `AN_KEYS_PATH` for the light-client owner and `AN_BRIDGE_KEYS_PATH`
for a separate bridge owner. The flip remains outside the production deployment procedure.

**Gloas fork slot.** `setGloasForkSlot` is owner-callable for the contract's
lifetime, including after `disableOwnerRotation`. A `u64::MAX` pin is a
setting: when a network publishes Gloas, `set-gloas-fork-slot` updates it.
The daemon still returns `ProofFailed` (and names `setGloasForkSlot`) when
the beacon spec slot disagrees with the pin, instead of proving into 255.
Slot table in §4.5.

**Fork schedule.** `setForkSchedule` replaces the whole table of fork versions and is
owner-callable for the contract's lifetime, including after `disableOwnerRotation`. It has to
hold an Ethereum fork before the fork activates: from then on the committees sign under the new
version, and every `submitUpdate` and `submitRotate` reverts 265 until the owner writes it. An
entry for a future slot changes nothing until that slot, so write it as soon as the network
publishes the fork's epoch, and again if the network moves the epoch: between the slot written
earlier and the real fork every proof reverts 265. `bridge-owner set-fork-schedule` reads the table from two beacon
providers and sends it only if they agree. If the call comes late, the daemon keeps its queue and
catches up, as long as the committee has not expired (§3.3). A wrong version stops the light client
but cannot make it accept a header no committee signed; the owner can already replace the code
with `updateCode`.

```mermaid
stateDiagram-v2
  direction LR
  state "USDCBridge anchors" as UBA {
    OwnerAnchors: owner and proofs write _acceptedBlockHash
    ProofAnchors: only proofs write that chain, LC on L1, verifier on Arbitrum
    OwnerAnchors --> ProofAnchors: disableOwnerAnchorsOn(chainId)
    ProofAnchors --> OwnerAnchors: bridge updateCode resets flags
  }
  state "EthBeaconLightClient committee" as LCC {
    OwnerRotation: owner may setCommitteeCommitment
    ProofRotation: submitRotate only, reAnchorCommittee armed
    OwnerRotation --> ProofRotation: disableOwnerRotation
  }
```

Before the flip the bridge owner can admit hashes directly. Afterwards,
`setAcceptedBlockHash` rejects writes for the flipped chain with 225, while
other chains keep their own settings. Routine writes then come from that
chain's recorded light client or L2 verifier, under the proof checks of its current code.

**Both owners remain trusted after the flip.** The bridge owner can still call
`updateCode`, which clears the owner-anchor flags and recorded clients. The owner
can also install different code with `setLightClientCode` and replace a flipped
chain's client with `deployLightClient`; changing the stored code alone does not
replace the writer. The light-client owner retains the logged weak-subjectivity
recovery `reAnchorCheckpoint` / `reAnchorCommittee` and can replace its code with `updateCode`.
`disableOwnerRotation` survives that client's normal migration. However, an
owner who retains `updateCode` can install arbitrary replacement code, including
code that changes or removes any of these checks. The current implementation
cannot constrain that future code; preserving flags during migration does not
change this. The flips apply to the installed code and do not revoke upgrade
authority or remove either owner from the trust model.
After a bridge upgrade, restore configuration and repeat the flips intended for
each chain, then check `isOwnerAnchorsEnabled(chainId)`.

**Do not flip yet.** The flip is per chain: `disableOwnerAnchorsOn(chainId)` turns the
owner writer off for one chain and needs a light client or an L2 verifier deployed for it (226 otherwise,
227 for chain id 0), while the no-argument `disableOwnerAnchors` does the same for the
chain deployed last. After an upgrade, `onCodeUpgrade` clears the installed code and
every recorded client: `setLightClientCode` has to run first, then `deployLightClient`
for each chain — it derives the address from the code salted with that chain id and
records it, so pass the chain the existing client was initialized with. An Arbitrum chain with an `ArbitrumBlockVerifier` (`deployL2Verifier`, fed by `eth-lc-relayer arbitrum-anchors`) gets anchors from it and can be flipped; every other L2 source chain on the deposit allowlist keeps `setAcceptedBlockHash`. The remaining
hole is L1 itself: the light client writes every checkpoint of its `l1ChainId`, and the
blocks between two of them reach it only by ancestry (§3.4), which the daemon sends across
missed checkpoints and, with `--submit-ancestry`, between adjacent ones. Without that flag a
deposit in any other L1 block fails `finalizeDeposit` with `ERR_UNKNOWN_BLOCK` (224). The daemon never flips either switch. `deposit-relayer` walks past a failed id and retries it with
backoff; `--skip-after-attempts` still parks one that keeps failing.

## 4. Deployment

### 4.1 Topology

Labels are roles, not machines. Ports are the software defaults; public providers sit behind
HTTPS on 443.

```mermaid
flowchart LR
  subgraph EXT["Ethereum side, external, read only"]
    BN["Beacon node REST<br/>public provider :443<br/>self-hosted :5052 Lighthouse and Nimbus, :9596 Lodestar, :5051 Teku"]
    EN["Execution JSON-RPC, optional<br/>public :443, self-hosted :8545"]
  end
  subgraph RH["Relayer host, no inbound ports"]
    direction TB
    SVC["systemd unit: eth-lc-relayer daemon<br/>outbound HTTPS only"]
    PRV["prover subprocess<br/>export_step_vk_blob (LIGHT_CLIENT_STEP_PROVER_BIN)"]
    FS[("ETH_LC_ROOT/<br/>config/ env file, sender key (0600)<br/>state/ state json, work/, logs/<br/>bundles/ srs/ contracts/ bin/")]
    SVC --> PRV
    SVC --- FS
  end
  subgraph ANN["Acki Nacki network"]
    direction TB
    GW["Public gateway :443<br/>/graphql for the relayer (tvm_client)<br/>REST for tvm-cli --url host"]
    NODE["Block Keeper node<br/>API :8600 (api_addr), gossip :10000/udp, node QUIC :8500/udp<br/>VM opcode ZKHALO2VERIFYWITHVK"]
    LC["EthBeaconLightClient<br/>self-rooted address account_id::account_id"]
    UB["USDCBridge, existing"]
    GIV["Giver, test networks only<br/>funds the contract"]
    GW --> NODE
    NODE --> LC
    LC --> UB
    GIV -.-> LC
  end
  SVC -- "GET light_client/finality_update<br/>GET light_client/updates<br/>GET beacon/genesis, config/spec" --> BN
  SVC -. "eth_getBlockByHash" .-> EN
  ADMIN["Separate owner machine<br/>bridge-owner"] -- "committee, Gloas, fork schedule, checkpoint, flip" --> GW
  SVC -- "signed external messages:<br/>submitUpdate, submitRotate, rePushAnchor,<br/>submitAncestry across missed checkpoints" --> GW
```

### 4.2 Ports and endpoints

| Hop | Protocol / port | Endpoint | Used by | Source |
|---|---|---|---|---|
| relayer → beacon node | HTTPS 443 (public), HTTP on the client's REST port when self-hosted | `GET /eth/v1/beacon/light_client/finality_update` | every poll | `src/source.rs:1` |
| | | `GET /eth/v1/beacon/light_client/updates?start_period=&count=1` | once per period, before a prove | `src/source.rs:248` |
| | | `GET /eth/v1/beacon/genesis`, `GET /eth/v1/config/spec` | at most once an hour | `src/source.rs` |
| relayer → execution node | HTTPS 443 (public), 8545 self-hosted default | JSON-RPC `eth_getBlockByHash` | ancestry, one call per span header | `src/source.rs:340` |
| relayer → Acki Nacki | HTTPS 443 | `/graphql` on the network gateway (`AN_GRAPHQL_URL`); tvm_client sends signed external messages and reads accounts | every submit | `src/an_config.rs:15` |
| operator → Acki Nacki | HTTPS 443 | `tvm-cli --url <gateway host>` (REST) for deploy, funding, getters | deploy kit | `deploy/shellnet-shadow/lib.sh` |
| self-hosted Acki Nacki node | TCP 8600 Block Keeper API (`api_addr`), UDP 10000 gossip, UDP 8500 node QUIC, gql-server TCP 3000 (`--listen`) | | | `acki-nacki` repo: `node/src/config/network_config.rs`, `gql-server/src/defaults.rs:4` |
| relayer host inbound | the address in `ETH_LC_RELAYER_METRICS_ADDR` for `daemon` and in `ARBITRUM_ANCHORS_METRICS_ADDR` for `arbitrum-anchors` (`--metrics-addr`), none when unset; 9468 and 9469 in `docker/compose.yaml` | `GET /metrics`, Prometheus text (§4.7) | each scrape | `src/bin/eth-lc-relayer.rs` |

Beacon client REST defaults are the clients' documented defaults (Lighthouse and Nimbus 5052,
Lodestar 9596, Teku 5051, Prysm gateway 3500). Light-client data serving must be enabled on a
self-hosted node; the flag name differs per client.

### 4.3 Files on the relayer host

Layout of `ETH_LC_ROOT` as the shadow kit creates it (`deploy/shellnet-shadow/lib.sh`); the
production unit in `scripts/ursus/` uses the same pieces under a different prefix.

| Path | Content | Sensitivity |
|---|---|---|
| `bin/` | `eth-lc-relayer` (built with `live-submit`), `tvm-cli` 3.0.6, `sold` | public |
| `src/bridge/` | this repository, for `build.sh`; the daemon runs the prebuilt prover binary it is given, never `cargo` | public |
| `srs/kzg_bn254_19.srs` | Hermez SRS, mode 0444 | public, integrity matters (sha256 pinned in `install-srs.sh`) |
| `contracts/` | compiled `EthBeaconLightClient.tvc`, `.abi.json` | public |
| `config/eth-lc-relayer.env` | endpoints, addresses, paths (see §4.4) | 0600, no secrets besides paths |
| `config/*.keys.json` | unprivileged sender key only | 0600, never committed, never pasted anywhere |
| `state/eth-lc-relayer-state.json` | last finalized slot, committee period, `genesis_validators_root` pin (`src/state.rs:16`); its lock and the temporary file of its atomic write beside it. `state/` is `--state-dir` (bridge-audit#132) | operational; losing it is safe (the contract is the truth, the file is re-derived) |
| `work/` (`--work-dir`) | one directory per step prove while it runs, gone with the bundle; `rotate-<period>/` per rotate, with its inputs and the output of each finished stage, kept until the contract has moved past that period; never the system temp directory | recomputable |
| `logs/` (`--log-dir`) | the daemon's own log, a file per day beside stdout, and the provers' transcripts `step-<slot>-<time>-{stdout,stderr}.log`, `rotate-<period>-<stage>-<time>-{stdout,stderr}.log` | operational |

### 4.4 Configuration

All settings are environment variables read by the `daemon` subcommand (each has a matching
`--flag`; `eth-lc-relayer daemon --help`).

| Variable | Meaning | Production | Shadow |
|---|---|---|---|
| `BEACON_URL` | beacon REST base URL | mainnet node with light-client endpoints | Sepolia public Lodestar |
| `LIGHT_CLIENT_STEP_PROVER_BIN` | prebuilt `export_step_vk_blob` example, checked at startup | required | required |
| `LIGHT_CLIENT_SHARD_PROVER_BIN`, `LIGHT_CLIENT_STEP_SNARK_PROVER_BIN`, `LIGHT_CLIENT_ROTATE_PROVER_BIN` | prebuilt `export_shard_snark`, `export_step_snark`, `rotate_tree_n8` examples (`--features aggregation`), checked at startup | required unless `--no-rotate` | not needed (`--no-rotate`) |
| `LIGHT_CLIENT_PROVER_DIR` | working directory of the rotate stages; holds `kzg_bn254_21.srs` and `kzg_bn254_20.srs` (both checked at startup) and `rotate-keys/`, the proving keys the stages write on their first run and reuse while the binaries stay the same | required (rotate) | optional (`--no-rotate`) |
| `STEP_SRS_PATH` | `kzg_bn254_19.srs` | required | required |
| `STEP_KEY_DIR` | where the step prover keeps its proving key, `step-key/` next to the SRS when unset. The first proof of a build generates it there and every later one reads it; a key another build generated is replaced | `/data/params/step-key` in the image | |
| `LIGHT_CLIENT_PARALLEL_PROOFS` | step proofs at once (`--parallel-proofs`, 1 to 16) | 2 | 2 |
| `ETH_LC_RELAYER_METRICS_ADDR` | where `GET /metrics` is served (`--metrics-addr`), with the `eth_lc_relayer_*` metrics of §4.7; no metrics when unset | `0.0.0.0:9468` in `docker/compose.yaml` | unset |
| `AN_GRAPHQL_URL` | Acki Nacki GraphQL endpoint (HTTPS unless `--allow-insecure-graphql`) | network gateway | shellnet gateway |
| `AN_KEYS_PATH` | sender key checked at startup against the light client and its bridge, if connected | non-owner | non-owner |
| `AN_LIGHT_CLIENT`, `AN_SENDER` | light client address as `dapp_id::account_id` (self-rooted deploy: both halves equal) | | |
| `AN_USDC_BRIDGE` | `USDCBridge` address (its ABI and the light client's are built in; no `*_ABI_PATH`) | set | empty |
| `ETH_LC_RELAYER_STATE_DIR`, `ETH_LC_RELAYER_WORK_DIR`, `ETH_LC_RELAYER_LOG_DIR` | the three directories (`--state-dir`, `--work-dir`, `--log-dir`), see §4.3 | required | required |
| `ETH_RPC_URL` | execution JSON-RPC of the followed chain: the headers `submitAncestry` sends across missed checkpoints. The daemon does not start without it | required | required |
| `SUBMIT_ANCESTRY` | send `submitAncestry` between adjacent checkpoints too; `arbitrum-anchors` sends the spans the Arbitrum path needs | unset | unset |
| daemon flags | | `--rotate-timeout-secs` (default 10800) per stage | `--no-rotate` |

### 4.5 Procedure

Production (`scripts/ursus/eth_lc_shellnet_e2e.md`, `scripts/ursus/flip_deposit_to_light_client.md`):

1. Nodes run a tvm-sdk with the rotate decider (PR #284).
2. The bridge is `eccBridge` from the zerostate, which installs the light-client code
   (`setLightClientCode`). The address follows per chain from `deployLightClient`, not from
   the code alone. Keep the bridge owner key off the relayer host.
3. With the bridge owner key, pass the desired light-client owner pubkey to `deployLightClient(pubkey, l1ChainId, 0, 0)` on the bridge. The owners may differ. The light client's constructor accepts only the
   bridge as sender, so a copy deployed with `sold` or `tvm-cli deploy` is not the one the bridge
   listens to. The getter returns `0:<account>`; set `AN_LIGHT_CLIENT` to `<bridge_dapp_id>::<account>`
   (§4.4). `deployLightClient` sends it 10 vmshell; keep it funded (§5).
4. Build the relayer with `--features live-submit`; install the SRS; fill the env file.
5. Pin the Gloas fork slot **before** any proof.
   `bridge-owner set-gloas-fork-slot --slot <n>`. Until `getGloasForkSlot`
   reports `isSet=true`, every `submitUpdate` and `submitRotate` reverts 256.
   `updateCode` can pass `abi.encode(uint64 gloasForkSlot)` in the user cell
   (`eth-lc-relayer gloas-slot-user-cell --slot <n>` prints that cell).
   The daemon reads that getter before every prove and uses it, not the beacon
   spec's `GLOAS_FORK_EPOCH`. A published epoch the contract does not hold
   would otherwise spend a full step prove and come back 255. After the flip
   the same `set-gloas-fork-slot` call still works: the daemon returns
   `ProofFailed` and names `setGloasForkSlot` instead of proving into 255.

   | Network | `--slot` | `getGloasForkSlot()` |
   |---|---|---|
   | Sepolia (Gloas live 2026-10-06) | `11296768` | `(11296768, true)` |
   | Ethereum mainnet (Gloas from epoch 505600) | `16179200` | `(16179200, true)` |
   | A network with Gloas unscheduled | `18446744073709551615` (`u64::MAX`) | `(18446744073709551615, true)` — proofs work against that pin; when a real slot is published, `set-gloas-fork-slot` updates it, including after `disableOwnerRotation`. The committed mainnet step and rotate proofs carry `u64::MAX` in PI #10 and pass on `tvm-debugger`; none has been verified on a live network yet. |
   | Fresh deploy, never set | — | `(0, false)` — every step/rotate reverts 256 |

   Then write the fork schedule: `bridge-owner set-fork-schedule` with `BEACON_URL` and
   `INDEPENDENT_BEACON_URL` naming providers of different operators. Until it is set, every
   `submitUpdate` and `submitRotate` reverts 263. Run it again before every Ethereum fork (§3.5).
6. Run `eth-lc-relayer prove-one`, check the signing committee independently, and bootstrap
   on the owner's machine with `bridge-owner set-committee --bundle-dir <bundle>`.
   Use the sender key for `eth-lc-relayer submit-one` and check `getHead`.
7. Start the systemd unit with a dedicated sender key. See §3.5 for owner controls.

Shadow (`crates/eth-light-client-relayer/deploy/shellnet-shadow/README.md`): a private light
client built from the exchange source and deployed with the kit scripts (`build.sh`, `install-srs.sh`, `compile-contract.sh`,
`deploy-contract.sh`, `status.sh`) instead of step 3, then steps 4 and 5; no `USDCBridge`, unit
started with `--no-rotate`. Nothing it does reaches the bridge.

### 4.6 Modes

| | Production | Shadow |
|---|---|---|
| Contract | the one `USDCBridge` points at | a private one, `usdcBridge` unset |
| Period change | `submitRotate` (proof) | manual `bridge-owner set-committee` |
| Owner flip | outside deployment (§3.5) | never |
| Reaches `finalizeDeposit` | yes | no |
| Needs tvm-sdk #284 on nodes | yes | no |
| Purpose | trustless canonicality for deposits | prove the pipeline beacon → proof → opcode → head on a live network |

### 4.7 Metrics

`eth-lc-relayer daemon --metrics-addr <addr>` serves the Prometheus text format at `GET /metrics`.
Every name, with its type and labels, is in the table at the top of
`crates/eth-light-client-relayer/src/metrics.rs`; dashboards and alert rules may key on them.

| Question | Metrics |
|---|---|
| Does the loop run, and how do its rounds end? | `eth_lc_relayer_ticks_total{outcome}`, `eth_lc_relayer_last_tick_timestamp_seconds`, `eth_lc_relayer_last_successful_tick_timestamp_seconds` |
| Does the light client keep up with the beacon chain? | `eth_lc_relayer_beacon_finalized_slot`, `eth_lc_relayer_last_finalized_slot`, `eth_lc_relayer_queued_checkpoints`, `eth_lc_relayer_last_committee_period` |
| Does the beacon node answer? | `eth_lc_relayer_beacon_polls_total{outcome}`, `eth_lc_relayer_missed_checkpoints_total` |
| What fails, and where? | `eth_lc_relayer_checkpoint_failures_total{stage}`, `eth_lc_relayer_an_calls_total{function,outcome}` |
| How long do the provers take? | `eth_lc_relayer_step_proof_duration_seconds{outcome}`, `eth_lc_relayer_step_proofs_running`, `eth_lc_relayer_rotate_proof_duration_seconds{outcome}`, `eth_lc_relayer_rotate_running` |
| Are blocks left without an anchor? | `eth_lc_relayer_owed_spans`, `eth_lc_relayer_ancestry_spans_total{outcome}` |
| Can the daemon read the accounts it needs? | `eth_lc_relayer_account_unreadable_since_timestamp_seconds` |

A round that ends as `proving` counts as a good one: a prover that hangs shows in the queue and
the head, not in the time of the last good round. Suggested alert rules; the thresholds are
recommendations, not tested values. Gate each condition except target health with
`and on(job, instance) (up == 1)`, using the scrape target labels in your deployment.

| Condition | Meaning |
|---|---|
| `up == 0` for the daemon's scrape target | the daemon is down or cannot be reached |
| `changes(eth_lc_relayer_start_timestamp_seconds[30m]) > 2` | the daemon keeps restarting |
| `time() - (eth_lc_relayer_last_successful_tick_timestamp_seconds or eth_lc_relayer_start_timestamp_seconds) > 900` | no round has ended well for 15 minutes: every one fails, or the loop hangs. The `or` covers a daemon that has had no good round since it started |
| `changes(eth_lc_relayer_last_finalized_slot[30m]) == 0 and (eth_lc_relayer_last_finalized_slot == eth_lc_relayer_last_finalized_slot offset 30m)` | the light client's head has not moved for half an hour; a checkpoint comes every 6.4 minutes |
| `eth_lc_relayer_queued_checkpoints > 5` for 15 minutes | checkpoints wait more than half an hour to get on chain |
| `increase(eth_lc_relayer_beacon_polls_total{outcome="ok"}[10m]) == 0` | the beacon node does not answer; no checkpoint is taken meanwhile, and the rounds still end as `unchanged` |
| `increase(eth_lc_relayer_ticks_total{outcome="rotate_required"}[15m]) > 0` | the head stands at a period boundary: check rotation progress and remaining trust time |
| `increase(eth_lc_relayer_ancestry_spans_total{outcome="given_up"}[1h]) > 0` | a span was given up: its blocks need the owner's `setAcceptedBlockHash` (§3.4) |
| `increase(eth_lc_relayer_missed_checkpoints_total[1h]) > 0` | the watcher missed a checkpoint while the daemon ran, or over a stop shorter than the hour; a span closes its blocks |
| `increase(eth_lc_relayer_step_proof_duration_seconds_count{outcome="failed"}[1h]) > 2` | the step prover keeps failing |
| `eth_lc_relayer_account_unreadable_since_timestamp_seconds > 0` and `time() - eth_lc_relayer_account_unreadable_since_timestamp_seconds > 900` | the daemon's light client, the bridge or a light client the bridge registers has not been readable for 15 minutes and nothing that needs it is signed ([recovery](../docker/README.md#recover-an-incomplete-light-client-deployment)) |

Every counter is there at zero from the start, so `increase()` sees the first event of a kind.
The exception is an event counted before the first scrape after a start: the checkpoints missed
over a long stop are in `eth_lc_relayer_missed_checkpoints_total` when it is first read, and are
no increase.

`eth-lc-relayer arbitrum-anchors` has its own `--metrics-addr` (`ARBITRUM_ANCHORS_METRICS_ADDR`)
and its own names, `arbitrum_anchors_*`, in `src/arbitrum_metrics.rs` next to the daemon's; its
alert rules are in the deposit relayer's runbook
([§9](../crates/deposit-relayer-daemon/docs/operator_runbook.md#9-deposits-from-an-arbitrum-chain-arbitrum-anchors)).

## 5. Operating numbers

Measured on a 48-thread host with the shadow deployment against Sepolia (September 2026):

| Quantity | Value |
|---|---|
| Step proof, k=19 | about 7 min wall with keygen (4.5 of them), which only the first proof of a build does; about 3 min with the stored key. About 25 GB RSS each, `--parallel-proofs` at once (default 2) |
| Rotate proof | three stages, run one after another: shards 39 min / 41.6 GB RSS, step snark 6 min / 26 GB, tree 42 min / 49.8 GB (Sepolia, period 1403→1404, 3 November 2026). These include the proving keys written on the first run (about 15 min of the total); `rotate-keys/` then holds about 40 GB |
| `eth-lc-relayer` container memory | the step proofs keep running while a rotate stage does: about 25 GB per parallel step proof plus about 50 GB for the tree stage, so about 100 GB RSS with the default two and 75 GB with `LIGHT_CLIENT_PARALLEL_PROOFS=1` (summed, not measured together). A container memory limit has to sit above that, or the kernel kills the rotate stage |
| Submit cadence | one `submitUpdate` per Ethereum epoch (6.4 min); head lags Ethereum finality by about one epoch |
| Period hop | every 8192 slots, about 27.3 h |
| Contract gas | about 0.57 shell per accepted update on shellnet; fund ahead of that burn |
| Proven-hash window | 14 days of Ethereum slots (`PROVEN_WINDOW_SLOTS = 100_800`, getter `provenWindowSlots()`). Hashes older than `head - 14d` are not `isProven`, are deleted from the FIFO (at most 128 examined and 32 deleted per transaction), and the sink is told `forgetBlockHashFromLightClient`. |
| Daemon memory at rest | about 14 GB of page cache, the proof is the peak |

## 6. Verifying a deployment

- `getHead()` (`EthBeaconLightClient.sol:583`) returns `finalizedSlot`, `finalizedBeaconRoot`,
  `executionBlockHash`, `committeeCommitment`, `updatesApplied`; `getCommitteeState()`
  returns the committee, **`prevCommittee`**, period, `ownerRotationEnabled`, `reAnchorsApplied` —
  five values, with `prevCommittee` second, so read them by name and not by position. The period
  is the last rotate proof's, which the circuit binds to its attested slot. `getCommittees()`
  (1.8.0) returns every committee held, by the period it serves.
- Roots come back in the contract's encoding: `(hi << 128) | lo` over little-endian 16-byte
  halves. For `executionBlockHash` that is the *stored* key, not the word `finalizeDeposit`
  looks up: the bridge holds the Ethereum-order hash (§3.4). Byte-reverse each half of a `getHead` root to get the
  Ethereum hex, which is also what to ask the bridge's `isAcceptedBlockHash` about;
  `deploy/shellnet-shadow/status.sh` prints both.
- Check any recorded execution hash against an independent Ethereum node:
  `eth_getBlockByHash` must return a block, and `eth_getBlockByNumber` for that height must
  return the same hash.
- Journal lines to expect: `checkpoint queued` and `submitUpdate accepted` once per epoch
  (6.4 minutes), with consecutive slots 32 apart; `step proof started` for each;
  `checkpoint not on chain yet; trying again` (WARN) with the `stage` and the reason for each failed
  try, and `checkpoint signed by too few of the committee` (WARN) while the beacon node serves a
  thinly signed version;
  `submitRotate accepted`
  (production) once per period; `rePushAnchor accepted`. `checkpoints missed` (ERROR) names the
  slots around a gap, and `submitAncestry accepted … reached_older=true` closes it; `span given
  up` (ERROR) names blocks that need the owner. From `arbitrum-anchors`: `submitAncestry sent
  for the assertion's parent-chain block`.
- The state file is pinned to the first `genesis_validators_root` it sees
  (`src/watcher.rs:65`); pointing a daemon at another network fails instead of mixing heads.

## 7. Known limits

- `submitRotate` needs the tvm-sdk #284 decider in the node VM; networks without it run
  step-only with manual committee changes.
- An Ethereum fork stops the light client until the owner has written its version with
  `bridge-owner set-fork-schedule` (§3.5).
- Any change to the step circuit changes `VK_BLOB`; the contract is upgraded in place with
  `updateCode` (`EthBeaconLightClient.sol`), which carries head, committee and the proven
  FIFO across the upgrade (this encoding is not compatible with the old
  `mapping(uint256 => bool)`). The tvm-sdk opcode fixtures must be re-emitted with the same blob
  (`scripts/check_rotate_vkblob_accumulator.sh`).
- Public beacon providers differ in what they serve; a production deployment wants its own
  beacon node with light-client data enabled.
