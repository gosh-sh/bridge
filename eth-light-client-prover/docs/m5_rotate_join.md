# M5 — rotate ↔ step join: trustless committee chain (`submitRotate`)

**Status: contract wired; rotate VkBlob emit HARDWARE-BLOCKED.** The
`EthBeaconLightClient` now has the `submitRotate(proof, publicInputs)` method and
the `disableOwnerRotation()` switch for proof-checked routine sync-committee
updates. Owner recovery and upgrades remain trusted; the switch does not revoke
those powers. The one missing piece is
the **rotate circuit's VkBlob**, whose keygen is memory-bound beyond our largest
box — see §Hardware blocker.

## Why a rotate proof is needed at all

`submitUpdate` (the step path) only trusts a finality update signed by a committee
whose Poseidon commitment equals `_currentCommittee`. That is what stops a prover
from inventing a committee that signs. But it just moves the question one level
up: **how does `_currentCommittee` advance each period without trusting the
owner?** That is the rotate proof's job — it is the only permissionless writer of
`_currentCommittee`.

Trust reduces to a single weak-subjectivity checkpoint: bootstrap
`_currentCommittee` once from a trusted source, then every subsequent committee is
proven the legitimate successor of the previous one. After
`disableOwnerRotation()` the *routine* owner path is gone; `submitRotate` is the
only permissionless writer. The owner retains `reAnchorCommittee` as an
committee-only recovery hop; `reAnchorCheckpoint` installs the owner-verified finalized
checkpoint and current committee atomically. See `docs/eth-light-client.md` for recovery.

## Trust model (R2 — self-contained rotate, chosen)

The rotate proof is **self-contained**, so the contract stays simple and step is
untouched. It establishes, all in-circuit:

1. the committee whose Poseidon commitment is **PI #0** signed an attested beacon
   header with a supermajority (the same BLS aggregate + domain check the step
   circuit does);
2. the committee whose commitment is **PI #1** occupies that *signed* state's
   `next_sync_committee` slot — `htr(SyncCommittee)` (`committee.rs`) +
   `next_sync_committee_branch` @ gindex **87** (`rotate.rs`,
   `NEXT_SYNC_COMMITTEE_GINDEX`) reconstruct the attested `state_root`.

So *proving PI #0 == the current trusted committee is itself proof that PI #1 is
its legitimate successor*. No `state_root` needs to cross the ABI, and the step
VkBlob / fixtures / embed shipped in [`m5_eth_beacon_light_client.md`](m5_eth_beacon_light_client.md)
are **not disturbed**.

> Rejected alternative **R1** (light rotate = SSZ-anchor only, current `rotate.rs`):
> rotate exposes `state_root` and the contract checks it against a step-accepted
> `state_root`. This needs the **step** circuit to also expose its attested
> `state_root` (PI 8 → 10) → a step VkBlob + fixture + embed re-emit. R2 avoids
> that ripple by folding the current-committee signature into rotate. The extra
> BLS cost is moot: rotate is memory-bound on the SSZ committee root regardless
> (§Hardware blocker).

## Public-input layout (8 rotate PIs after 12 accumulator limbs)

The outer instance column is 20 × 32 B LE Fr: 12 KZG accumulator limbs, then

```text
[12] current_committee_commitment   — Poseidon commitment to the SIGNING committee
[13] next_committee_commitment      — Poseidon commitment to the successor committee
[14] period                         — attested_slot / 8192 + 1 (the period installed)
[15] gloas_fork_slot                — picks next_sync_committee gindex 87 | 2946
[16] attested_slot                  — signed header; period = attested_slot / 8192 + 1
[17] genesis_validators_root_hi     — the network the folded step was signed on
[18] genesis_validators_root_lo
[19] fork_version                   — the version it was signed under, big-endian number
```

Decoded by `EthBeaconLightClient._parseRotatePublicInputs` (little-endian, same as
the step / deposit decoders). Commitments are full-width Poseidon outputs;
`period` and `attested_slot` are `u64`. `NUM_ROTATE_PUBLIC_INPUTS = 8`. The circuit takes
`[17..19]` from the folded step proof and requires that proof's finalized slot to be in the
sync-committee period of `attested_slot`.

## Contract surface (`EthBeaconLightClient.sol`)

```solidity
function submitRotate(bytes proof, bytes publicInputs) public;   // permissionless
function setCommitteeCommitment(uint256 commitment, uint64 period) // owner, bootstrap-only
    public;                                                        //   (gated by _ownerRotationEnabled)
function disableOwnerRotation() public;                           // owner, disables routine updates
function reAnchorCommittee(uint256 commitment, uint64 period) public; // owner, WS hatch after disable
function getCommitteeState() external view returns (uint256, uint256, uint64, bool, uint64);
```

`submitRotate` logic:

1. parse 20 Fr (12 accumulator limbs + 8 rotate PIs), require the Gloas fork slot, the
   network's genesis validators root and the fork version of `getForkSchedule()` at
   `attested_slot`;
2. `require(_currentCommittee != 0)` (fail-closed) and
   `require(currentCommitteeCommitment == _currentCommittee)` — chain to trusted;
3. `require(nextCommitteeCommitment != _currentCommittee)` (`ERR_SELF_ROTATION`,
   253) — a hand-off has to move the committee; the proof for `next == current`
   exists at every period boundary and would file the committee in force as
   the next period's;
4. `require(attestedSlot / 8192 + 1 == period)` (`ERR_BAD_PUBLIC_INPUTS`, 240).
   There is no end-of-period window: a `/updates` best update is a valid
   hand-off;
5. `tvm.accept()` then `require(gosh.zkhalo2VerifyWithVK(ROTATE_VK_BLOB, publicInputs, proof))`;
6. record the head in `_prevCommitteeHeadSlot`, advance
   `_currentCommittee = next`, store `_committeePeriod = period` and
   `_committees[period] = next`, and drop the committees older than the
   last three periods (retention only; signer authorization is current period plus a two-hour grace); emit `CommitteeRotated` with that period.

The previous committee may advance the head only until two hours after its Ethereum period ends: a step is accepted from the committee held for its attested slot's
period or the next one.

The **trust-reduction switch** mirrors `USDCBridge`'s
per-chain `_ownerAnchorsDisabled` / `disableOwnerAnchors`: while `_ownerRotationEnabled` the
owner may `setCommitteeCommitment` directly (checkpoint bootstrap / syncing before
the VkBlob exists); `disableOwnerRotation()` clears it with no direct re-enable
function, leaving `submitRotate` the only permissionless writer;
`reAnchorCommittee` is the committee-only hatch; `reAnchorCheckpoint` installs a fresh owner-verified finalized checkpoint and its current committee.
The light client's normal migration preserves the disabled flag, but its owner
retains arbitrary code upgrades. The bridge's current migration resets its
owner-anchor flags, and its owner can replace a recorded client. Neither switch
removes owner trust; see [the retained owner authority](../../docs/eth-light-client.md#35-the-trust-switches).

## Hardware blocker (why the VkBlob is not emitted yet)

`ROTATE_VK_BLOB` is an **empty placeholder**, so `submitRotate` reverts until it is
populated + the contract redeployed (the blob lives in code). Populating it needs
a rotate `keygen_vk`, which synthesizes the circuit once — and the rotate circuit
contains the **SSZ committee root** (`htr(SyncCommittee)` over 512 pubkeys ≈ 1023
SHA-256 blocks), whose *assignment* (independent of `2^k` padding) is memory-bound:

| Box | RAM | Result at k≈26 |
|-----|-----|----------------|
| n14 (our largest) | 125 GB + 128 GB swap | **thrashes** — assignment exceeds RAM, swaps to death |
| dev host | 125 GB | same |

This is the exact reason `tests/rotate_mock_prover.rs::full_rotate_in_circuit` is
`#[ignore]`. **Chosen unblock: recursive-aggregation split** (no special hardware
needed) — see [`m6_rotate_recursive.md`](m6_rotate_recursive.md). The committee SHA
root factors exactly (balanced tree) into N shard proofs (~127 SHA each, fit @
k20) + a cheap snark-verifier aggregation; **brick #1 (sharding) is green on n14**
(`tests/rotate_shard_mock_prover.rs`, validated byte-for-byte against the
monolithic root incl. live mainnet data). Alternatives considered: a ≥256–512 GB
box (one-shot monolithic keygen — works but needs hardware we don't have) and a
Poseidon-only committee anchor (mainnet doesn't expose one).

Once emitted, wiring is a drop-in: add `examples/export_rotate_vk_blob.rs`
(mirror of `export_step_vk_blob.rs`), `scripts/embed_rotate_vk_blob.py`, a
`tvm-sdk` `rotate_light_client` opcode fixture + test (mirror of
`step_light_client`), then `embed` + redeploy.

## What is done vs pending

| Piece | State |
|-------|-------|
| `submitRotate` + parse + attested-slot window + committee chain | ✅ contract |
| `disableOwnerRotation()` trust-reduction switch + `getCommitteeState` | ✅ contract |
| `reAnchorCommittee` WS hatch (after disable; no exec-hash write) | ✅ contract |
| Bootstrap `setCommitteeCommitment(commitment, period)` gated by `_ownerRotationEnabled` | ✅ contract |
| R2 self-contained trust model + PI layout | ✅ designed |
| Rotate circuit full instance exposure (`pack_rotate_instances` + BLS-in-rotate) | ⏳ (rotate.rs is SSZ-anchor-only today) |
| Rotate real proof + `ROTATE_VK_BLOB` emit | ⛔ hardware-blocked (see above) |
| tvm-sdk `rotate_light_client` opcode fixture | ⏳ after emit |

## Compile / deploy

Same as [`m5_eth_beacon_light_client.md`](m5_eth_beacon_light_client.md) §Compile
(operator Mac, `sold` on `origin/halo2_verify`). The `submitRotate` call-site uses
the same `gosh.zkhalo2VerifyWithVK(bytes,bytes,bytes)→bool` builtin already
validated there.
