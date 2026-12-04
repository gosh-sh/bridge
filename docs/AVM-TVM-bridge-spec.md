# Acki Nacki AVM ↔ TVM bridge protocol v1

**Status.** Normative design for two asset-transfer statements. Stage 1 specifies the TVM → AVM statement and its [golden return vector](../crates/bridge-circuits/tvm-return-to-avm-circuit/tests/fixtures/return_v1/). The vector exercises the encoding boundary. A deployable route additionally requires constrained circuits, pinned verification keys (VKs), verified finality, measured on-chain verification and funded contracts. The AVM → TVM statement below is the specification for the other half of the same custody cycle.

**Source revisions.** The 25 November 2026 Russian architecture uses `gosh-sh/acki-nacki@59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2` and `gosh-sh/bridge@97d4e8d1c517fbb9df90b4879f1465881af097c5`. The bridge implementation references below were checked against `78485861f965a23bca2ae3ccb2a11e94964f17ec`. These commits identify code. A deployment must separately identify both network genesis IDs, source finality rules, active node/VM profiles and custody authorities. The node revision pins `tvmlabs/tvm-sdk@89738e5304e04ce3bccc84b24141531cfd1ce52e`. [Node Cargo.toml:170](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/Cargo.toml#L170)

## Custody and settlement

One AVM reserve backs one redeemable TVM representation of a designated non-SHELL asset. Amounts count the same minimum units on both sides. A successful AVM lock atomically accepts the attached principal, increases managed reserves, allocates a source nonce and emits a lock event. Proof of that event creates one TVM issuance obligation. A successful TVM return atomically burns the representation, allocates a source nonce and emits a return event. Proof of the return reserves the same amount for the specified AVM recipient. SHELL for execution fees must be accounted for separately.

On paired finalized cuts for an initially empty route, let D be principal locked, M principal minted, B principal burned and P principal credited to AVM recipients. The reconciliation is

```text
D − P = (D − M) + (M − B) + (B − P)
```

Each term on the right must be nonnegative under these assumptions. Reconciliation also checks actual escrow, outstanding reservations and principal in transit, counting each unit exactly once. Register opening balances explicitly for a nonempty genesis. Identify fees, migrations, other issuers and reimbursements separately. A TVM-origin asset would require its own custody and issuance policy.

## Fixed types and domains

All domain tags below are literal ASCII without a terminator. Concatenation adds no framing beyond the fields shown. A byte interval is half-open. A 32-byte identifier retains all 256 bits, including leading zeroes. A TVM endpoint admits only the standard address without anycast and the workchain allowed by the route.

```text
AVM = 1                      TVM = 2
epAVM = dapp_id[32] || account_id[32]                         (64 bytes)
epTVM = emitter_or_bridge_dapp[32] || wc_i8 || account[32]    (65 bytes)
desc  = netSrc[32] || netDst[32] || srcVM_u8 || dstVM_u8
        || LE16(len(srcEp)) || srcEp || LE16(len(dstEp)) || dstEp || LE32(epoch)
route = SHA256("ANBR/ROUTE1" || desc)
originNS = SHA256("ANBR/ORIGIN1" || netSrc || srcVM_u8 || srcEp)
spentKey = SHA256("ANBR/SPENT1" || originNS || LE64(nonce))
limbs(D) = [LEu128(D[0:16]), LEu128(D[16:32])]
```

The directed descriptor is 203 bytes for either v1 direction. Encode the signed workchain as its one-byte two's complement representation. Keep both VM tags for deployments with a common genesis. The registry binds each route epoch to immutable endpoints, asset identity, issuing authority, event class/selector, decimals, amount limits and proof profiles. One source identity allocates a monotonic nonce across its routes and assets. Reject exhaustion before debit. Upgrades and migrations must preserve issued nonces and spent records, including claims proved against a different root. An identical numeric currency ID alone cannot establish cross-VM asset identity.

| Action | Exact normalized bytes | Action digest |
|---|---|---|
| AVM lock, 87 bytes | `01 01 ‖ route32 ‖ LE64(nonce) ‖ LE32(asset) ‖ LE64(q) ‖ wc_i8 ‖ account32` | `SHA256("ANBR/CLAIM1" ‖ ClaimV1)` |
| TVM return, 118 bytes | `01 02 ‖ route32 ‖ LE64(nonce) ‖ LE32(asset) ‖ LE64(q) ‖ recipientDapp32 ‖ recipientAccount32` | `SHA256("ANBR/RETURN1" ‖ ReturnV1)` |

Both require `1 ≤ q ≤ 2^64−1` and the asset/recipient allowed by the route. No decimals conversion occurs in v1. The shared offsets are version 0, operation 1, route 2, nonce 34, asset 42, amount 46 and recipient 54. On a return the second recipient component begins at 86. Parse the exact length and derive both the action and all public inputs from the same bytes. This revision selects the domain `ANBR/RETURN1` for the C4T action digest. The two action digest domains distinguish the operations. The origin namespace protects every nonce for the lifetime of that origin.

## Establishing a trusted history root

A history root authorizes multiple inclusions. Installing it and redeeming a particular event are separate state transitions. A deployment must establish a trusted genesis/checkpoint, source thread, validator set, rotation boundary, expiry and finality policy before enabling the route.

1. **C1A or C1B** authenticates a key block using the eligible Block Keeper (BK) set. The primary profile verifies the primary BLS certificate. Fallback verifies the required primary and fallback evidence for the same block ID and sequence number. The receiver checks the BK set eligible at this height and its own last-seen cursor. The signed attestation binds block ID, parent ID, sequence, envelope hash and attestation type. The producer's signature over a native image has a different purpose. A profile must justify finality of the checkpoint and its relevant ancestors/references under the selected consensus, including fallback timing. [AttestationData:320](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/src/node/associated_types.rs#L320)
2. **C2** opens L0 in the checkpoint SHA-256 tree. It commits with the node Poseidon byte hash to 331 bytes, a count followed by ten `layer_u8 ‖ root32` slots. It proves the expected old anchor's inclusion in the new maximum. Validate the layer count/order, root encoding, public BK and previous anchor. On the first update the predecessor is the bootstrap seed. Subsequently it is `latest[min(n, highestActive)]` under the reference window policy. [C2 encoding:66](../crates/bridge-circuits/historical-layer-hashes-movement-checker-circuit/src/circuit.rs#L66), [reference verifyBlock:1245](../contracts/ethereum/src/AckiNackiBridge.sol#L1245)
3. **Common checkpoint ID.** The reference inner inputs are `[idFr, BK, seq, lastSeen]` and `[idFr, BK, n, roots[10], prev]`. For v1 use two 128-bit limbs of the exact 32 signed/computed ID bytes in place of each `idFr`, giving 5 and 15 public inputs. Compare both limbs and BK. Each limb must come from the corresponding constrained bytes. An alternative combined relation may directly constrain all 32 bytes across both computations. Legacy proofs exposing only the field reduction cannot establish that equality through aggregation alone. Pin new VKs for the new relations. Open the thread identity through L1 of that same ID when the source profile requires it. [Reference reduction:163](../crates/bridge-circuits/historical-layer-hashes-movement-checker-circuit/src/circuit.rs#L163)
4. **BK rotation.** Verify the transition certificate with the authorized old set, prove the old/new set commitments at L2/L3 under that same full ID and activate at the consensus boundary. Refuse skipped mandatory rotations, stale cursors or expired sets. Write root windows, BK epoch and cursor atomically. Index accepted roots by profile, network/thread, layer and validity window. [Reference applyBkSetUpdate:1411](../contracts/ethereum/src/AckiNackiBridge.sol#L1411)

For TVM → AVM, the AVM contract verifies the proof against its own finalized TVM registry. For AVM → TVM **in one common consensus**, the destination may use the active history cursor of the parent of the executing TVM block as the anchor. Supply `unsignedBE(canonicalLE32(rootFr))` as the lower TVM stack operand and the layer `1…10` on top. A missing history callback returns false. Production and replay must see the same parent cursor. The destination mint is final when its own block finalizes under the shared policy. An expired root needs a new path. For **independent networks**, configure a finality-verifying source light client on the destination. The deployment fixes the anchor mode. A relayer cannot select a fallback mode. [Cursor membership:95](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/src/types/history_proof.rs#L95), [CHKHISTPROOF:19](https://github.com/tvmlabs/tvm-sdk/blob/89738e5304e04ce3bccc84b24141531cfd1ce52e/tvm_vm/src/executor/chk_hist_proof.rs#L19)

## TVM → AVM event statement (C4T)

The source bridge must require a nonzero recipient DApp and a nonzero recipient account under the v1 delivery profile. It must validate the route, transferred representation, amount, limits and burn authority. Debit/burn, nonce advancement and the distinct return event must belong to one successful transaction. The tracking configuration must cover the exact TVM emitter routing. Bootstrap and deployment checks must establish its code, burn semantics and authority. The proof opens the event from a validated block under those assumptions.

The reference `WithdrawalInitiated` has selector `0x728804fc`, a 20-byte EVM recipient and twelve public inputs. C4T requires its own selector, event layout, relation and VK. Freeze the TVM ABI and compiler version, including every cell descriptor, meaningful bit length, completion bit, child order, hash and depth. Decode these proven TVM cells into the 118 normalized bytes. LE fields in the action table describe the normalized representation. The BOC uses TVM ABI packing and TVM representation hashes. Compare independent compiler/runtime wire vectors before key generation. [Reference circuit:72](../crates/bridge-circuits/bridge-event-prove-circuit/src/bridge_event_prove_circuit.rs#L72)

### Stage 1 wire profile

The reference emitter uses GOSH Solidity 0.80.1. The executor captures a v1 ext-out message addressed to a 256-bit external topic with value 622. The selector for `TvmReturnV1(uint256,uint64,uint32,uint64,uint256,uint256)v2` is `0x21b0b275`. The table gives bit offsets from the beginning of the referenced body cell. ABI integers use big endian. Preserve all 32 bytes of each uint256 position, including leading zeroes.

| Body bits | Field |
|---|---|
| 0–31 | event selector |
| 32–287 | route digest |
| 288–351 | nonce |
| 352–383 | asset |
| 384–447 | amount |
| 448–703 | recipient DApp |
| 704–959 | recipient account |

For this profile the ordinary level-zero wrapper has 634 data bits, one reference (the body), descriptor bytes `01 9f`, and depth 1. Its standard source address has no anycast. The state-init bit is 0 and the body reference bit is 1. The body has descriptors `00 f0`, 960 data bits, zero references and depth 0. The wrapper representation appends the two-byte big-endian child depth and 32-byte child representation hash after its top-upped data. Created time and logical time belong to those hashed wrapper bytes. The emitter DApp belongs to the tracked message leaf and route configuration. The v1 wrapper supplies the workchain and account.

The [fixture and replay instructions](../crates/bridge-circuits/tvm-return-to-avm-circuit/tests/fixtures/return_v1/README.md) pin the compiler, executor, ABI and TVC. [vector.json](../crates/bridge-circuits/tvm-return-to-avm-circuit/tests/fixtures/return_v1/vector.json) combines the captured message with one synthetic default-thread history window. Only DATA slot 2 contains the example block leaf. The remaining 127 data entries, both service entries and the tree padding start at zero. This supplies a reproducible root for the public inputs. Checkpoint authentication is a separate acceptance step.

### C4T constraints

1. Recompute the SHA-256 representation hash of the external outbound message. Require its exact constructor and return selector. Bind the authenticated emitter DApp and account to `srcEp`, including workchain from the authenticated wrapper or a proven network constraint. Constrain body fields, claim digest and public route to that same message.
2. Compute `PB(emitterDapp32 ‖ emitterAccount32 ‖ msgHash32)` and verify a position-bound dense opening up to the tracked external outbound root. Bind this root to the event block. For a cross-thread path open the source block's L8 explicitly before crossing a reference.
3. Use the typed history path below to reach the accepted `(layer, root)`. Derive the spent key from this source's origin and the proven nonce.

```text
C4T = [2, routeLo, routeHi, layer, rootFr,
       returnHashLo, returnHashHi, spentLo, spentHi]         (9 Fr, 288 bytes)
```

Here `returnHash` is the action digest of ReturnV1. The AVM receiver computes this entire vector from its registry, the claim bytes and the selected trusted root. A proof whose public vector matches only a different recipient DApp, route, emitter, asset, amount or nonce must fail.

## AVM → TVM event statement (C4A)

The source contract accepts a creditable internal message, verifies the attached selected asset, records the lock and emits `bridge.lock` atomically. Read transferred principal from the canonical incoming message's `extra`. `MessageInput.extra` describes account balances. [SDK MessageInput:297](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/avm-contract-sdk/src/input.rs#L297)

| Element | Relation enforced inside C4A |
|---|---|
| A1. Action and event | Construct the canonical single-segment `AvmEvent` bytes E. Require kind External (0), exact UTF-8 name `bridge.lock`, and class `hash_u64_le("bridge.lock") = 0x61a1afe9845c53be`. Require the source DApp/account in the route, no topics, one field named `transfer` with union arm `dataValue` and exactly 87 ClaimV1 bytes. Both action digest and spent key consume the same assigned action fields. |
| A2. Indexed leaf | For global event index `i:u32`, compute `BLAKE3("AVM_EVENT_RECORD" ‖ LE32(i) ‖ E)`. Distinguish the global index from the event's per-execution `seq`. |
| A3. Event root | At each active level place the current digest in slot `floor(i/k^j) mod k` of the ordered k children. Compute `BLAKE3("AVM_EVENT_PROOF_NODE" ‖ child[0] ‖ … ‖ child[k−1])`. Enforce zero quotient after the last level. |
| A4. AVM header | In the 328-byte header H require `H[0:4]="AVMB"`, `H[4:6]=LE16(1)`, `H[6:8]=0`, `H[8:40]=configHash`, and `H[296:328]=eventRoot`. Compute `ACommit=BLAKE3("AVM_BLOCK_COMMITMENT" ‖ H)` in the AVM-part-present branch. |
| A5. Block ID | Place the same ACommit at L9 in the mixed block's 16-leaf SHA tree and compute the full 32-byte event block ID using the four ordered hashes below. |
| A6. History | Feed the same block ID into the first typed history edge. For a direct carrier reuse the same L8. For an indirect carrier open its own L8. Constrain the final history pair to the public pair. |

Use the canonical Cap'n Proto segment, including root pointer, data/pointer sections, union discriminant, list lengths, padding, Text terminator and canonical truncation of trailing zero words. The event envelope commits `txHash` (input message hash), `lt`, `time` and `seq`. Hard-coded offsets require equivalence to the canonical builder across admitted inputs. The application payload charge is `11 + 8 + 87 = 106` of 500 bytes. Serialized E includes envelope and pointer bytes. The remaining AVM header fields are routing [40:72], prior state [72:168], next state [168:264] and block-byte root [264:296]. Their bytes enter the header hash. Execution validity is inherited from the finalized source block. [AvmEvent schema:7](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/specs/avm-vm/event-log.capnp#L7), [canonical builder:218](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/avm-event-capnp-codec/src/lib.rs#L218), [class derivation:302](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/avm-canonical/src/lib.rs#L302), [index hash:598](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/avm-block/src/wire.rs#L598)

```text
C2zero = SHA256(64 zero bytes) = f5a5fd42d16a20302798ef6ed309979b43003d2320d9f0e8ea9831a92759fb4b
C3zero = SHA256(C2zero ‖ C2zero) = db56114e00fdd4c1f85c892bf35ac9a89289aaecb1ebd0a96cde606a748b5d71
h0  = SHA256(L8 ‖ ACommit)       h1 = SHA256(h0 ‖ C2zero)
h2  = SHA256(h1 ‖ C3zero)        Be = SHA256(R07 ‖ h2)
```

`R07` is the root of L0…L7. Each 64-byte SHA input takes two SHA-256 compression calls including padding. Pin the AVM event schema, historical `configHash`, arity k, maximum depth and circuit key as one profile. Under k=16, a 32 MiB part limit and the codec bound `N ≤ floor(maxPartBytes/16)`, depth 6 is conservative. The maximum active opening carries 90 siblings (2,880 bytes). Each internal BLAKE3 preimage has the 20-byte tag followed by 512 child bytes.

Use the fixed empty digest `Z=BLAKE3("AVM_EVENT_PROOF_NODE")` at **every** missing child position on **every** level. N=0 gives Z with no member. N=1 gives the leaf with d=0 and i=0. For N≥2 group left to right until one root remains. In-circuit constrain integer quotients and digits with `q0=i`, `qj=k*q(j+1)+aj`, `0≤aj<k`, `qd=0`. Use a prefix of active levels, a one-hot selection of the exact digit, then identity steps and zero unused witness fields. Membership needs only the validated root. A statement about exact count or range completeness additionally needs an authenticated count, e.g. open the complete part via `AVM_BLOCK_BYTES` with [264:296] zeroed, verify directory and encoded log, then constrain `i<N`, depth and padding. [Node vector for Z:1905](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/avm-block/src/tests.rs#L1905)

```text
C4A = [1, routeLo, routeHi, configLo, configHi, layer, rootFr,
       claimHashLo, claimHashHi, spentLo, spentHi]             (11 Fr, 352 bytes)
```

Private data includes the route descriptor, event envelope, i, active depth, ordered siblings, H, L8, R07 and carrier envelope/references/history openings. Compute intermediate digests inside the relation. Bind config limbs to H[8:40], action to positions 7–8, spent to 9–10 and the final pair to positions 5–6 (indices zero-based). The receiver checks its own endpoint, expected epoch/config, permitted workchain, limits and anchor. Proof authorization covers one action.

## Typed history path for both statements

`Be` is the event block, `Bc` the carrier whose history record is opened and `Bk` the checkpoint that authorizes an anchor. A direct inclusion uses `Be=Bc`. A checkpoint can occur later. The permitted path is `REF* → BLOCK → DATA → MOVE* → END`. The output digest and type of each active edge must equal the next input. Pin maximum REF and MOVE counts in the VK. Every inactive edge belongs to a suffix and preserves the digest. The archive or GraphQL supplies witness data only.

| Edge | Required opening and direction |
|---|---|
| REF from an older ID to a newer ID | Position 0 hashes `PB("acki-nacki:referenced-block:parent:v1" ‖ oldID)`. A positive position hashes `PB("acki-nacki:referenced-block:ref:v1" ‖ oldID)`. Prove the position in the ordered dense tree at L7 of the newer block, then open fixed leaf index 7 through four SHA pairs to its full ID. Prove a valid index in the reference list, either by reconstructing the bounded list or by a profile with authenticated extent and opening. |
| BLOCK from Bc to b | `b=PB(Bc ‖ envelopeHash_c ‖ trackedExtOutRoot_c)`. For the direct AVM case use the L8 from A5. For the direct TVM case bind the tracked ext-out root to the event opening. On an indirect path open L8 in the final carrier's full ID and use that carrier's envelope. |
| DATA from b to layer 1 | Prove b at slot `2+offset`, `0≤offset<128`, using eight directed binary Poseidon pairs. |
| MOVE from layer t to a later window | The target window of layer u holds `[previousHigher, previousSame, data[128]]`. Slot 0 requires source layer `t=u+1`. Slot 1 requires `t=u`. Slots 2…129 require `t=u−1` for a MOVE from a lower root. Enforce all layer bounds and the same slot bits throughout the opening. |
| END at (layer, root) | Require current layer in 1…10 and exact equality to the public pair. AVM checks its registry, TVM checks the configured anchor mode. |

Each history window has 130 semantic leaves and is padded to 256 with zero bytes32. An absent service root also takes the zero value. Positions 130…255 cannot form edges. Each internal digest is `PB(left32 ‖ right32)`. The default thread owns the global cursor at the pinned node revision. A nondefault event requires a published and verifiable path to an eligible default-thread carrier. A REF proves that the carrier names an older block. The route also needs a consensus rule establishing the referenced block's finality or a separate verified source certificate. [Window and Poseidon tree:6](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/history-proof/src/lib.rs#L6), [block and message leaves:150](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/history-proof/src/lib.rs#L150), [reference tags:195](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/history-proof/src/lib.rs#L195), [cursor thread:60](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/src/types/history_proof.rs#L60)

## Verifier and arithmetic requirements

* **Bytes and words.** Range-check every octet and every assembled u32/u64/u128. Bind the signed workchain to its byte and the profile. Encode each public field in exactly 32 little-endian bytes. Reject any encoded integer at least the BN254 scalar modulus `21888242871839275222246405745257275088548364400416034343698204186575808495617`. Digest limbs are 16-byte LE values in this field. Do not reduce complete digests modulo the scalar modulus.
* **BLAKE3.** Use standard unkeyed hashing. Constrain input length, final block length, chunk counter, CHUNK_START/CHUNK_END/ROOT and PARENT where applicable. Constrain G's 32-bit additions with carries, XORs, rotations, rounds and message permutation over the same checked words.
* **SHA-256.** Constrain big-endian word expansion, rounds, padding and bit length. Fix directions for L9 and L7 at their specified indices. Full-ID openings of the same block must constrain equality of all 32 bytes.
* **PB.** Use the node's `hash_bytes_flat` Poseidon parameters. Split the exact byte string into 31-byte chunks, right-pad each to 32 bytes and interpret it little-endian. Squeeze canonical LE32. PB96 uses lengths 31+31+31+3, PB64 uses 31+31+2. The byte sponge determines field boundaries even when the input consists of concatenated digests.
* **Indices and wiring.** Constrain boolean direction bits, contiguous active selectors, exactly one active slot per k-ary step, valid REF type/index and valid MOVE type/slot/layer. The checked action fields must feed both serialization and PI. The same index must feed the leaf and its opening. The same emitter, ID and history digest must cross component boundaries. Any witness-builder check on which soundness relies also needs a circuit constraint or an authenticated receiver check.
* **Proof envelope.** Pin statement ID/version, full circuit shape, inner and outer VK digests, transcript, SRS, field encoding, exact PI count and proof length. Reject cross-profile and trailing data. The receiver chooses the verifier from authenticated policy and constructs the instance. For recursion bind all inner keys and verify the terminal accumulator including the pairing. TVM deployment must confirm the target `gosh.zkhalo2VerifyWithVK` profile and gas. AVM must verify with an admitted deterministic Rust/Core-WASM guest and pinned transcript/key. The v1 import-free profile must implement its cryptographic operations in the guest.

## Receiving contracts and retries

The AVM interface has four responsibilities. Initialization installs the permanent deployment identity, routes, bootstrap, administrators and VK set. `submitCheckpoint` and `rotateBk` update trusted source state. `lockToTvm` records principal and emits a lock. `acceptTvmReturn`, dispatch and settlement reserve and deliver a return. Use MessageIsolated execution. State and outbound/callback/event intents belonging to one transition must be produced in one successful `MessageOutput`. Governance must version policy changes and preserve old origin, route, spent and pending-claim data. [SDK output and contract traits](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/avm-contract-sdk/src/lib.rs#L97)

On either receiving VM, parse the claim and derive `route`, action hash and `spentKey` from the permanent registry. A recorded spent key with the same action hash returns its stored status even if its VK or anchor has expired. A recorded key with a different action hash must fail. A fresh key requires an enabled route, eligible root/checkpoint, valid profile and proof, valid action fields, available per-asset limit and the required coverage. Record a new obligation only when every condition holds. Keep a paid marker permanently. A growing registry can use a sparse Merkle map whose root lives in account state. Authenticate the old leaf against the current root and exact key and commit the new root and claim status together. Keep sufficient leaf and branch data for relayers to reconstruct witnesses.

| Transition | Required evidence and effect |
|---|---|
| Absent → Claimable | Reserve q from available AVM backing or allocate the TVM issuance entitlement. Store the full spent key, action digest, asset, q and complete recipient. |
| Claimable → InFlight | Allocate an attempt, record the fixed delivery details and generate outbound/callback intents atomically. Keep TVM issuance status separate from asynchronous delivery. |
| InFlight → Paid | Authenticate a terminal credit of this attempt to the required recipient under the route's receipt policy. Check the cause, amount and asset. Keep the paid tombstone. Define placeholder eligibility before enabling the route. |
| InFlight → Claimable | Authenticate the exact failure and returned principal for this attempt. Restore its entitlement once. On partial return reconcile principal and fees before allowing any outstanding amount to move. A previously minted and returned TVM token is resent from inventory. |
| InFlight → InFlight | Missing callbacks, timeouts, retries and ambiguous results preserve the attempt. Require positive evidence before another payment. |

For the AVM settlement profile, place spent key and attempt in the outbound body and request a callback by outbound index. The VM materializes the timestamps and the causal message hash. Archive the canonical outbound bytes. Match an authenticated VM callback, caller, recipient, cause, asset, amount and attempt by recomputing the original message hash from those bytes. The success path must establish actual credit under the receiver/placeholder policy. A failure callback may carry an empty body. Correlate its header and returned extra with the original attempt. On TVM bind mint/transfer callbacks to the authorized sender and persistent issuance/delivery ID. Migration must reconcile routes, pending attempts, reserves, spent roots and callback ABI before enabling the next version. [AVM callback header:40](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/avm-contract-sdk/src/input.rs#L40), [materialized success callback:1660](https://github.com/gosh-sh/acki-nacki/blob/59729d9e1fa1e9c154a01af95b44dd3e8e64a9c2/node/libs/avm-effect-materializer/src/lib.rs#L1660)

## Acceptance evidence

The following are completion criteria for enabling the full protocol. Stage 1's encoding vector is one input to this process.

| Boundary | Required evidence |
|---|---|
| Source network | Pin genesis, actual node and VM versions, deployment identities/code, tracked TVM emitter, source finality and BK transitions, eligible threads, anchor source and governance. Pin asset/issuer, fee funding, limits, root availability and placeholder policy. |
| Wire and digests | Cross-check TVM runtime BOCs and AVM canonical builder segments against independent decoders and circuit assignments. For ClaimV1 with route bytes 00…1f, nonce 257, asset 3, q 1,000,001, wc −1 and account bytes 20…3f, expect `d096f035b2271b99239bdd4b3f6ac5d6b8bad3e3c53ab35aeb0c08650e024ae3`. That synthetic route tests encoding. Include the C2zero/C3zero and return vectors above. |
| AVM log | Compare logs with 0, 1, 2, 16, 17, 256 and 257 events, execution boundaries, reused Z, event indices with high bytes, historical config changes, and rejection of altered names/classes/fields. |
| Block and history | Exercise a mixed block with both nonzero and zero L8, a TVM-only block with empty L9, all four SHA levels, default and nondefault carriers, parent/ref tags, positions 0/1/2…129, a window change, expired anchors and rotation. Mutating a digest, index, edge type or layer must fail. |
| Action and account | Exercise distinct DApps with one account ID, nonzero high/low address bytes, amounts 0, 1, max and overflow, wrong routes/emitters/assets, insufficient backing, duplicate proofs through different recent roots, partial/failed delivery and unknown outcomes. Validate conservation and permanent replay protection through migration. |
| Proof and resource limits | Generate real proofs with deployment VKs and verify on both VMs, including worst supported REF/MOVE paths and BK rotation. Measure rows, SRS degree, proving time/RAM, proof bytes, message/witness size, guest memory and FUEL, TVM gas and key size. If AVM verification exceeds admission limits, qualify a separately pinned recursive or bounded multi-step verifier. Authenticate intermediate state and complete the final verification before reserving funds. |
| End to end | Execute lock → proven TVM issuance → burn → proven AVM reserve release on one configured pair of deployments. Verify final balances and emitted events. Repeat with alternate anchors, relayer restart, root/config rotation and an authenticated return on a failed delivery. |
