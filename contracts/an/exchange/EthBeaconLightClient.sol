pragma gosh-solidity >=0.80;
pragma AbiHeader expire;
pragma AbiHeader pubkey;

import "./EthKeccak.sol";
import "./eccBridge.sol";

/// @notice Sink for the canonicality anchor the light client proves. The
///         `USDCBridge` implements this so a proven finalized execution block
///         hash lands in the same `_acceptedBlockHash` set that
///         `finalizeDeposit` already consults — a trustless writer next to the
///         owner's `setAcceptedBlockHash`. Address 0 disables the push
///         (the light client still records the anchor locally).

/// @title EthBeaconLightClient
/// @notice Trustless Ethereum → Acki Nacki canonicality oracle. Consumes the
///         beacon **sync-step** proof (`eth-light-client-prover`, milestone M5)
///         via the `ZKHALO2VERIFYWITHVK` TVM opcode (0xC7 0x4A) and, for every
///         accepted finality update, advances its head and registers the
///         finalized **execution** block hash as canonical on the tracked L1.
///
///         What the step proof establishes (all bound in-circuit — see
///         `eth-light-client-prover/src/step.rs`):
///           * the finalized beacon header is the one a supermajority
///             (≥ 2/3 of 512) of a sync committee signed under
///             `DOMAIN_SYNC_COMMITTEE` with the genesis validators root in
///             PI #11/#12 and the fork version in PI #13;
///           * that committee's Poseidon commitment equals public input #5;
///           * the finalized block's execution block hash sits in the signed
///             `body_root` (PI #6/#7). Before Gloas that is the payload
///             header's `block_hash`; from Gloas on, the payload bid's
///             `parent_block_hash`;
///           * the Merkle indices were chosen by the header slots against the
///             Gloas fork slot in PI #10, which must equal `_gloasForkSlot`.
///
///         The circuit accepts any genesis validators root and fork version.
///         This contract requires the root of its own network (by
///         `_l1ChainId`) and the version its fork schedule has at the attested
///         slot (`setForkSchedule`): validator keys can be used on several
///         networks, and the committee commitment covers the keys only.
///
///         What the proof CANNOT establish, and this contract asserts from
///         outside it:
///           * that the signing committee is the *chain-anchored* one —
///             enforced by matching `committeeCommitment` to the commitment
///             this contract holds for the period the header was signed in.
///
contract EthBeaconLightClient {
    string constant version = "1.9.0";

    // Most entries `setForkSchedule` takes; an Ethereum network has a dozen.
    uint constant MAX_FORKS = 32;
    // Sync committee size on Ethereum mainnet — the supermajority denominator.
    uint256 constant SYNC_COMMITTEE_SIZE = 512;
    // 14 * 24 * 3600 / 12. A proven execution hash older than this many
    // slots behind head is not canonical. An Arbitrum deposit needs its
    // parent-chain block only until `proveBlock` reads it, which the EIP-2935
    // window already bounds to about a day.
    uint64 constant PROVEN_WINDOW_SLOTS = 100_800;
    // Sync-committee period: 256 epochs of 32 slots, about 27 hours.
    uint64 constant SLOTS_PER_PERIOD = 8192;
    uint64 constant SECONDS_PER_SLOT = 12;
    uint64 constant COMMITTEE_GRACE_SECONDS = 7200;
    uint64 constant KEPT_COMMITTEES = 3;
    // Amortized compact of the FIFO; leftover expired keys stay unreadable
    // via `_isLive` until a later tx deletes them.
    uint16 constant MAX_EVICT_PER_TX = 128;
    // Separate from the examination cap above, and the one that matters for
    // the action phase: every forget is an internal message carrying
    // `SINK_VALUE`, and so is every push. The worst case a single call can
    // queue has to fit under `MIN_BALANCE` without relying on a mint —
    // `gosh.mintshellq` is clamped to the dapp's credit and quietly yields
    // nothing when that is spent, which is also what it does on a self-rooted
    // test deployment. 32 forgets + 33 pushes = 65 vmshell against a 100
    // vmshell floor, leaving the gas of a full span (about 2) inside it.
    // Examinations stay at 128, so compaction keeps its rate; only the
    // messages are bounded.
    uint64 constant MAX_FORGETS_PER_TX = 32;
    uint64 constant SINK_VALUE = 1 vmshell;

    uint64 constant MIN_BALANCE = 100 vmshell;
    uint constant bitCntAddress = 256;
    uint128 constant HeadUpdatedEmit = 701;
    uint128 constant CommitteeRotatedEmit = 702;
    uint128 constant CommitteeReAnchoredEmit = 703;
    uint128 constant AncestryAcceptedEmit = 704;
    uint128 constant CheckpointBackfilledEmit = 705;
    uint128 constant AnchorPushBouncedEmit = 706;
    uint128 constant AnchorsExpiredEmit = 707;
    uint128 constant CheckpointReAnchoredEmit = 708;

    // Error codes (kept clear of the shared USDCBridgeErrors range 204..229).
    uint16 constant ERR_NOT_OWNER          = 209;
    uint16 constant ERR_INVALID_SENDER     = 207;
    uint16 constant ERR_INVALID_ZKPROOF    = 220;
    uint16 constant ERR_BAD_PUBLIC_INPUTS  = 240;
    uint16 constant ERR_LOW_PARTICIPATION  = 241;
    uint16 constant ERR_WRONG_COMMITTEE    = 242;
    uint16 constant ERR_COMMITTEE_UNSET    = 243;
    uint16 constant ERR_STALE_UPDATE       = 244;
    uint16 constant ERR_STALE_PERIOD       = 245;
    uint16 constant ERR_OWNER_ROTATION_DISABLED = 246;
    uint16 constant ERR_REANCHOR_NOT_ARMED = 247;
    uint16 constant ERR_REANCHOR_NOOP      = 248;
    uint16 constant ERR_UNKNOWN_CHECKPOINT = 249;
    uint16 constant ERR_BAD_ANCESTRY       = 250;
    uint16 constant ERR_ANCESTRY_TOO_LONG  = 251;
    uint16 constant ERR_NOT_PROVEN         = 252;
    uint16 constant ERR_SELF_ROTATION      = 253;
    uint16 constant ERR_ZERO_PUBKEY        = 254;
    uint16 constant ERR_WRONG_FORK_SLOT    = 255;
    uint16 constant ERR_FORK_SLOT_UNSET    = 256;
    uint16 constant ERR_ALREADY_INITIALIZED = 257;
    uint16 constant ERR_WRONG_CODE_SALT     = 258;
    uint16 constant ERR_COMMITTEE_TOO_OLD   = 259;
    uint16 constant ERR_UNKNOWN_L1          = 260;
    uint16 constant ERR_FUTURE_UPDATE       = 261;
    uint16 constant ERR_CHECKPOINT_REQUIRED = 262;
    uint16 constant ERR_FORK_SCHEDULE_UNSET = 263;
    uint16 constant ERR_WRONG_NETWORK       = 264;
    uint16 constant ERR_WRONG_FORK_VERSION  = 265;
    uint16 constant ERR_BAD_FORK_SCHEDULE   = 266;

    event HeadUpdated(
        uint64  finalizedSlot,
        uint256 finalizedBeaconRoot,
        uint256 executionBlockHash,
        uint256 committeeCommitment
    );
    event CommitteeRotated(
        uint64  period,
        uint256 fromCommitteeCommitment,
        uint256 toCommitteeCommitment
    );
    event CommitteeReAnchored(
        uint64  period,
        uint256 fromCommitteeCommitment,
        uint256 toCommitteeCommitment
    );
    /// `checkpointHash` is the proven block the span ended on.
    event AncestryAccepted(
        uint256 checkpointHash,
        uint64  hashesAdded
    );
    event CheckpointBackfilled(
        uint64  finalizedSlot,
        uint256 executionBlockHash
    );
    /// USDCBridge rejected `acceptBlockHashFromLightClient` (bounce).
    event AnchorPushBounced();
    /// Hashes dropped from the proven window (and forgotten at the sink).
    event AnchorsExpired(uint64 count);
    event CheckpointReAnchored(uint64 period, uint64 finalizedSlot, uint256 finalizedBeaconRoot,
        uint256 executionBlockHash, uint256 committeeCommitment);

    /// @notice Deposit-style struct of the 14 proven public inputs
    ///         (`step.rs::pack_step_instances`), all little-endian 32-byte Fr:
    ///           [0] attested_slot            [1] finalized_slot
    ///           [2] beacon_root_hi           [3] beacon_root_lo
    ///           [4] participation            [5] committee_commitment
    ///           [6] exec_block_hash_hi       [7] exec_block_hash_lo
    ///           [8] attested_state_root_hi   [9] attested_state_root_lo
    ///           [10] gloas_fork_slot         [11] genesis_validators_root_hi
    ///           [12] genesis_validators_root_lo
    ///           [13] fork_version (big-endian number, e.g. 0x90000076)
    ///         `committee_commitment` is the **2-level** Poseidon scheme
    ///         (`commit_sync_committee_2level`), byte-identical to the value the
    ///         rotate proof emits as `next_commit` — so the committee that a
    ///         rotate advances into is exactly what the next step recomputes.
    ///         `attested_state_root` (indices 8|9) is the state the rotate proof
    ///         anchors its `next_sync_committee` branch against (bound in-circuit).
    struct StepPI {
        uint64  attestedSlot;
        uint64  finalizedSlot;
        uint256 finalizedBeaconRoot;    // hi << 128 | lo
        uint64  participation;          // count of committee bits set (0..512)
        uint256 committeeCommitment;    // 2-level Poseidon commitment to the sync committee
        uint256 executionBlockHash;     // hi << 128 | lo
        uint256 attestedStateRoot;      // hi << 128 | lo
        uint64  gloasForkSlot;          // first Gloas slot the proof assumed
        uint256 genesisValidatorsRoot;  // hi << 128 | lo; signing domain
        uint32  forkVersion;            // signing domain
    }

    /// @notice The proven public inputs of the **rotate** circuit. The rotate
    ///         root is a recursive 2-to-1 aggregation over 8 committee shards +
    ///         a step snark (`eth-light-client-prover`, milestone M6), so its
    ///         instance column is 20 little-endian 32-byte Fr:
    ///           [0..12)  KZG accumulator limbs (lhs/rhs G1, 3×88-bit per coord)
    ///           [12] current_committee_commitment  — 2-level Poseidon commitment
    ///               to the committee that SIGNED (must equal the trusted current
    ///               one); bound in-circuit to the folded step's committee
    ///           [13] next_committee_commitment     — 2-level Poseidon commitment
    ///               to the committee proven to sit in the signed state's
    ///               `next_sync_committee` slot; becomes the new trusted one
    ///           [14] period                        — the sync-committee period the
    ///               hand-off installs: the attested slot's period plus one,
    ///               bound in-circuit to the folded step's attested slot. Stored
    ///               as `_committeePeriod`
    ///           [15] gloas_fork_slot               — picks the `next_sync_committee`
    ///               index (87 before Gloas, 2946 from it); bound to the folded
    ///               step's PI #10, must equal `_gloasForkSlot`
    ///           [16] attested_slot                 — signed header of the rotate
    ///               proof; `period` must equal `attestedSlot / 8192 + 1`. The
    ///               circuit also requires the step's finalized slot to lie in
    ///               the same period
    ///           [17] genesis_validators_root_hi    [18] genesis_validators_root_lo
    ///           [19] fork_version                  — the folded step's signing
    ///               domain, checked like its PI #11..#13
    ///
    ///         ⚠ The 12 accumulator limbs are the recursion's KZG accumulator.
    ///         `ZKHALO2VERIFYWITHVK` verifies the aggregation proof with a plain
    ///         SHPLONK check but does NOT pair the accumulator against the SRS
    ///         `[s]·G2`, so acceptance does not (yet) cryptographically enforce
    ///         the folded shard/step proofs — see `submitRotate`.
    uint256 constant ROTATE_ACCUMULATOR_LIMBS = 12;
    struct RotatePI {
        uint256 currentCommitteeCommitment;
        uint256 nextCommitteeCommitment;
        uint64  period;
        uint64  gloasForkSlot;
        uint64  attestedSlot;
        uint256 genesisValidatorsRoot;
        uint32  forkVersion;
    }

    uint256 _ownerPubkey;

    // The Ethereum chain this light client follows, used as the anchor-set key
    // so it matches `USDCBridge._acceptedBlockHash[chainId][blockHash]`.
    uint256 _l1ChainId;

    // The sink that receives every proven anchor: the bridge at its zerostate
    // address, which is also the only account allowed to deploy this contract.
    address constant USDC_BRIDGE_ADDRESS =
        address.makeAddrStd(0, 0x1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a);

    // Head (last accepted finality update).
    uint64  _finalizedSlot;
    uint256 _finalizedBeaconRoot;
    uint256 _finalizedExecutionBlockHash;
    uint64  _updatesApplied;

    // The trusted sync-committee Poseidon commitment for the current period,
    // which a rotate proof's current_commitment must equal.
    // Fail-closed: 0 rejects all updates until bootstrapped.
    uint256 _currentCommittee;
    // The trusted commitments by the period they serve: `_currentCommittee`
    // at `_committeePeriod`, and the ones rotations replaced, down to
    // `KEPT_COMMITTEES - 1` periods before it. A step proof's
    // committee_commitment (PI #5) must equal the one of the period its
    // header was signed in. That is the join that pins the aggregated signers
    // to a chain-anchored committee. An owner path clears the older ones.
    mapping(uint64 => uint256) _committees;
    mapping(uint256 => bool) _ancestryAnchors;
    mapping(uint64 => uint256) _recoveryHashes;
    mapping(uint256 => uint64) _recoveryIndex;
    // The finalized slot the head stood on when the last rotation replaced
    // the committee in force.
    // Nothing reads it; it is kept for the storage layout.
    uint64 _prevCommitteeHeadSlot;

    uint64 _committeePeriod;

    // Whether the owner may still advance the committee directly via
    // `setCommitteeCommitment`, bypassing the rotate proof. True while
    // bootstrapping (before the rotate VkBlob is emitted / while syncing from the
    // checkpoint); `disableOwnerRotation()` clears it with no direct re-enable
    // function. Normal migration preserves it, but owner-controlled recovery
    // (`reAnchorCommittee`) and arbitrary code upgrades remain available.
    // Disabling this routine path does not remove the owner from the trust model.
    bool _ownerRotationEnabled = true;

    uint64 _reAnchorsApplied;

    // First slot of the Gloas fork on the followed network (`type(uint64).max`
    // if not scheduled). The circuits accept any value and pick their Merkle
    // indices by it, so a proof is only meaningful against the network's real
    // one. Not in the `updateCode` migration cell: the owner passes it in
    // `userCell`. Fail-closed while unset.
    uint64 _gloasForkSlot;
    bool _gloasForkSlotSet;

    // Fork versions of the followed network by the first slot each applies to.
    // A proof's signing domain must carry the version in force at its attested
    // slot. Fail-closed while empty, and for a slot before the first entry.
    mapping(uint64 => uint32) _forkSchedule;

    // Canonicality registry: proven execution hashes with the Ethereum slot
    // they were admitted at. 0 = absent. Live iff slot >= head - PROVEN_WINDOW_SLOTS.
    mapping(uint256 => uint64) _provenEthSlot;
    // Insertion FIFO used to delete expired keys (lazy `_isLive` is authoritative).
    mapping(uint64 => uint256) _provenQueue;
    uint64 _provenQueueHead;
    uint64 _provenQueueTail;

    modifier onlyOwnerPubkey() {
        require(_ownerPubkey != 0 && msg.pubkey() == _ownerPubkey, ERR_NOT_OWNER);
        _;
    }

    constructor() accept {
        require(msg.sender == USDC_BRIDGE_ADDRESS, ERR_INVALID_SENDER);
    }

    /// @param pubkey                — owner key for admin / bootstrap ops.
    /// @param l1ChainId             — EIP-155 id of the followed L1 (anchor key).
    /// @param bootstrapCommittee    — weak-subjectivity sync-committee Poseidon
    ///                                commitment for the starting period. Pass 0
    ///                                to leave unset (rejects all updates until
    ///                                `setCommitteeCommitment`).
    /// @param bootstrapPeriod       — the sync-committee period `bootstrapCommittee`
    ///                                belongs to (recorded as-is on this owner
    ///                                path; `submitRotate` stores the period
    ///                                the rotate proof carries).
    function initialize(
        uint256 pubkey,
        uint256 l1ChainId,
        uint256 bootstrapCommittee,
        uint64  bootstrapPeriod
    ) public accept {
        require(msg.sender == USDC_BRIDGE_ADDRESS, ERR_INVALID_SENDER);
        require(_ownerPubkey == 0, ERR_ALREADY_INITIALIZED);
        require(pubkey != 0, ERR_ZERO_PUBKEY);
        optional(TvmCell) salt = abi.codeSalt(tvm.code());
        require(salt.hasValue() && abi.decode(salt.get(), uint256) == l1ChainId,
                ERR_WRONG_CODE_SALT);
        _ownerPubkey = pubkey;
        _l1ChainId = l1ChainId;
        _setOnlyCommittee(bootstrapCommittee, bootstrapPeriod);
    }

    modifier accept() {
        tvm.accept();
        _;
    }

    /// `MIN_BALANCE` covers the gas, not the sink messages. One call can queue
    /// up to `MAX_FORGETS_PER_TX` forgets plus one notify per header, each
    /// carrying `SINK_VALUE`. Queued messages are paid in the action phase in creation order,
    /// so a mint queued after them cannot help — the first send that crosses
    /// the balance fails with action code 37 and the whole transaction aborts
    /// after a compute phase that reported success, with the gas spent and
    /// nothing written. The relayer then resends the same valid payload until
    /// its budget runs out and gives the span up, so an honest span is lost to
    /// permissionless coverage. Mint for the worst case before anything is
    /// queued. This bites on an ordinary chain, with no attacker: expired keys
    /// are contiguous in the FIFO, so the first time a window's worth comes due
    /// the forgets arrive 128 to a transaction.
    function ensureBalanceForSinks(uint64 messages) private pure {
        uint64 needed = MIN_BALANCE + messages * SINK_VALUE;
        if (address(this).balance >= needed) { return; }
        gosh.mintshellq(needed);
    }

    function ensureBalance() private pure {
        if (address(this).balance >= MIN_BALANCE) { return; }
        gosh.mintshellq(MIN_BALANCE);
    }


    // ========================================================
    // Light-client update (consumer side of opcode 0xC7 0x4A)
    // ========================================================

    /// @notice Verifies a beacon sync-step proof and, if it advances the head,
    ///         registers the finalized execution block hash as canonical. Fully
    ///         permissionless: the proof is the authorization, a bad proof only
    ///         wastes the light client's own gas.
    /// @param proof        — SHPLONK proof bytes (no header), the `proof_cell`
    ///                        operand of ZKHALO2VERIFYWITHVK.
    /// @param publicInputs — the circuit instance column: 14 × 32-byte LE Fr in
    ///                        the `step.rs::pack_step_instances` order. Verified
    ///                        verbatim; fields read at fixed offsets.
    function submitUpdate(bytes proof, bytes publicInputs) public {
        // Cheap parse + sanity BEFORE accept (pre-accept gas budget).
        StepPI pi = _parsePublicInputs(publicInputs);
        // Supermajority is enforced in-circuit; re-assert cheaply as documented
        // defence-in-depth (3·p ≥ 2·512 ⇔ p ≥ 342).
        require(3 * uint256(pi.participation) >= 2 * SYNC_COMMITTEE_SIZE, ERR_LOW_PARTICIPATION);
        // Fail-closed until bootstrapped, and pin the signers to the anchored
        // committee (rotate ↔ step join).
        require(_currentCommittee != 0, ERR_COMMITTEE_UNSET);
        require(_gloasForkSlotSet, ERR_FORK_SLOT_UNSET);
        require(pi.gloasForkSlot == _gloasForkSlot, ERR_WRONG_FORK_SLOT);
        _requireSigningDomain(pi.genesisValidatorsRoot, pi.forkVersion, pi.attestedSlot);
        require(pi.finalizedSlot <= pi.attestedSlot, ERR_BAD_PUBLIC_INPUTS);
        require(pi.attestedSlot <= _ethereumSlot(), ERR_FUTURE_UPDATE);
        require(pi.finalizedSlot > _finalizedSlot, ERR_STALE_UPDATE);
        optional(uint64) signer = _heldSignerPeriod(pi);
        require(signer.hasValue(), ERR_WRONG_COMMITTEE);
        require(signer.get() <= _ethereumSlot() / SLOTS_PER_PERIOD, ERR_FUTURE_UPDATE);
        require(_signerFresh(signer.get()), ERR_COMMITTEE_TOO_OLD);

        // accept() must precede the halo2 verify: ZKHALO2VERIFYWITHVK is a
        // multi-second WASM extern that vastly exceeds the external-message
        // pre-accept gas limit.
        tvm.accept();
        require(
            gosh.zkhalo2VerifyWithVK(VK_BLOB, publicInputs, proof),
            ERR_INVALID_ZKPROOF
        );

        // `_evictExpired` can queue `MAX_FORGETS_PER_TX` forgets and the push one
        // notify, which is more than the bare floor; see
        // `ensureBalanceForSinks`.
        ensureBalanceForSinks(MAX_FORGETS_PER_TX + 1);

        _finalizedSlot = pi.finalizedSlot;
        _finalizedBeaconRoot = pi.finalizedBeaconRoot;
        _finalizedExecutionBlockHash = pi.executionBlockHash;
        _updatesApplied += 1;
        _evictExpired();
        _ancestryAnchors[pi.executionBlockHash] = true;
        _pushExecHash(pi.executionBlockHash, pi.finalizedSlot);
        address addrExtern = address.makeAddrExtern(HeadUpdatedEmit, bitCntAddress);
        emit HeadUpdated{dest: addrExtern}(
            pi.finalizedSlot, pi.finalizedBeaconRoot, pi.executionBlockHash, pi.committeeCommitment
        );
    }

    // ========================================================
    // Committee rotation (rotate ↔ step join — trustless committee chain)
    // ========================================================

    /// @notice Advances the trusted sync committee by verifying a **rotate**
    ///         proof. This is what makes the committee chain trustless from the
    ///         weak-subjectivity checkpoint: `submitUpdate` only trusts the
    ///         commitment this contract holds, and this is the only
    ///         permissionless way that value moves.
    ///
    ///         The rotate proof (`eth-light-client-prover` recursive rotate, M6)
    ///         establishes, all bound in-circuit, that (a) the committee whose
    ///         2-level Poseidon commitment is `current_commit` signed an attested
    ///         beacon header with a supermajority — this commitment is bound to a
    ///         folded step proof, not witnessed freely (bls-bind); and (b) the
    ///         committee whose commitment is `next_commit` occupies that signed
    ///         state's `next_sync_committee` slot (`htr(SyncCommittee)` + branch @
    ///         gindex 87, or 2946 from Gloas), anchored to the step's attested `state_root`
    ///         (bls-state-root). So proving `current_commit` == the current
    ///         trusted committee is proof `next_commit` is its legitimate
    ///         successor — no on-chain state_root plumbing needed.
    ///
    ///         ⚠ SOUNDNESS — TRUSTLESS ONLY ON A DECIDER-ENABLED NODE. The root
    ///         is a recursive 2-to-1 aggregation whose validity rests on its
    ///         12-limb KZG accumulator (PI [0..12)). A stock `ZKHALO2VERIFYWITHVK`
    ///         runs a plain SHPLONK verify and does NOT pair that accumulator
    ///         against the SRS `[s]·G2`. The opcode **decider extension**
    ///         (tvm-sdk#284: VkBlob byte 11 `accumulator_limbs = 12` ⇒ pairs
    ///         PI[0..12] vs the embedded Hermez `[s]·G2`; reference
    ///         `eth-light-client-prover/examples/rotate_decider_check.rs`) closes
    ///         this. The embedded `ROTATE_VK_BLOB` already sets that flag.
    ///         tvm-sdk#284 co-deploys with this contract, so an accepted rotate
    ///         enforces the folded shard/step proofs. Call
    ///         `disableOwnerRotation()` at the deposit flip
    ///         (`scripts/ursus/flip_deposit_to_light_client.md`).
    ///
    ///         Permissionless: the proof is the authorization.
    /// @param proof        — SHPLONK proof bytes, the `proof_cell` operand.
    /// @param publicInputs — 20 × 32-byte LE Fr: 12 accumulator limbs then
    ///                       [current_commit, next_commit, period, gloas_fork_slot,
    ///                       attested_slot, genesis_validators_root_hi,
    ///                       genesis_validators_root_lo, fork_version].
    function submitRotate(bytes proof, bytes publicInputs) public {
        RotatePI pi = _parseRotatePublicInputs(publicInputs);
        // Chain to the trusted committee; fail-closed until bootstrapped.
        require(_currentCommittee != 0, ERR_COMMITTEE_UNSET);
        require(pi.currentCommitteeCommitment == _currentCommittee, ERR_WRONG_COMMITTEE);
        require(_gloasForkSlotSet, ERR_FORK_SLOT_UNSET);
        require(pi.gloasForkSlot == _gloasForkSlot, ERR_WRONG_FORK_SLOT);
        _requireSigningDomain(pi.genesisValidatorsRoot, pi.forkVersion, pi.attestedSlot);
        // The hand-off must move the committee. The last header of a period
        // is signed in the next one, and its state's `next_sync_committee` is
        // still the signer, so a genuine proof with `next == current` exists
        // for every boundary. Without this it would pass and file the
        // committee in force as the next period's, which then refuses every
        // step the real next committee signs, and every rotate from it.
        require(pi.nextCommitteeCommitment != _currentCommittee, ERR_SELF_ROTATION);
        // The circuit binds `period` to `attestedSlot / 8192 + 1`. Repeat that
        // equality here so a malformed instance is refused before accept.
        // There is no end-of-period window: a `/updates` best update is a
        // valid hand-off, and the replaced committee can still advance the
        // head for the period it served.
        require(pi.attestedSlot / SLOTS_PER_PERIOD + 1 == pi.period, ERR_BAD_PUBLIC_INPUTS);
        // The committee chain moves forward: a hand-off filed under a period
        // not past the one in force would overwrite a held committee.
        require(pi.period > _committeePeriod, ERR_STALE_PERIOD);
        require(pi.period == _committeePeriod + 1, ERR_BAD_PUBLIC_INPUTS);
        require(pi.attestedSlot <= _ethereumSlot(), ERR_FUTURE_UPDATE);
        require(_committeePeriod <= _ethereumSlot() / SLOTS_PER_PERIOD, ERR_FUTURE_UPDATE);
        require(_signerFresh(_committeePeriod), ERR_COMMITTEE_TOO_OLD);
        tvm.accept();
        require(
            gosh.zkhalo2VerifyWithVK(ROTATE_VK_BLOB, publicInputs, proof),
            ERR_INVALID_ZKPROOF
        );

        ensureBalance();

        uint256 from = _installRotated(pi.nextCommitteeCommitment, pi.period);

        address addrExtern = address.makeAddrExtern(CommitteeRotatedEmit, bitCntAddress);
        emit CommitteeRotated{dest: addrExtern}(
            _committeePeriod, from, pi.nextCommitteeCommitment
        );
    }

    // ========================================================
    // Ancestry: the blocks behind a proven one
    // ========================================================

    /// @notice Admits the blocks behind a proven one. Headers oldest first;
    ///         the last one must already be proven, and every header before it
    ///         is admitted once it hashes to the parent hash the next one
    ///         names. Chained calls reach back any distance: each call's
    ///         oldest header is proven for the next. Permissionless: the
    ///         keccak + parent links are the authorization.
    function submitAncestry(bytes[] headerRlps) public {
        require(_trustActive(), ERR_COMMITTEE_TOO_OLD);
        require(headerRlps.length >= 2, ERR_BAD_ANCESTRY);
        require(headerRlps.length <= 33, ERR_ANCESTRY_TOO_LONG);
        // The proven end before `accept`, inside the pre-accept credit, so a
        // span that cannot admit anything is refused without the light client
        // paying for the walk. The call is permissionless and the contract
        // pays for everything after `accept`, on a reverted transaction too.
        //
        // The walk goes from the proven end back, so forged headers break at
        // the first link the walk checks, not after it has hashed all of
        // them. A payload of real headers admits real blocks: every ancestor
        // of a proven block is on the chain that block is on. This contract
        // mints its own gas, and `rePushAnchor` is permissionless and cheap
        // and reaches `ensureBalance`, so anyone can restore the floor and
        // the client cannot be stranded.
        uint last = headerRlps.length - 1;
        uint256 lastKey = _piForm(gosh.keccak256(headerRlps[last]));
        require(_isLive(lastKey), ERR_UNKNOWN_CHECKPOINT);
        require(_ancestryAnchors.exists(lastKey), ERR_CHECKPOINT_REQUIRED);
        tvm.accept();
        // Before `_evictExpired` and the walk, because both queue messages.
        ensureBalanceForSinks(MAX_FORGETS_PER_TX + uint64(headerRlps.length));
        uint64 anchorSlot = _provenEthSlot[lastKey];
        _evictExpired();
        uint64 added = 0;
        uint256 parent = EthKeccak.rlpParentHash(headerRlps[last]);
        uint i = last;
        while (i > 0) {
            i -= 1;
            uint256 h = gosh.keccak256(headerRlps[i]);
            require(h == parent, ERR_BAD_ANCESTRY);
            uint256 key = _piForm(h);
            // A block `back` blocks behind sits at least `back` slots earlier,
            // so this is never earlier than its own slot: it leaves the window
            // no sooner than it should. One already outside the window is not
            // admitted, or the sink would accept what the client has dropped.
            uint64 back = uint64(last - i);
            uint64 slot = anchorSlot > back ? anchorSlot - back : 1;
            if (_withinWindow(slot)) {
                _ancestryAnchors[key] = true;
                if (!_isLive(key)) {
                    _pushExecHash(key, slot);
                    added += 1;
                }
            }
            if (i > 0) {
                parent = EthKeccak.rlpParentHash(headerRlps[i]);
            }
        }
        ensureBalance();
        address addrExtern = address.makeAddrExtern(AncestryAcceptedEmit, bitCntAddress);
        emit AncestryAccepted{dest: addrExtern}(lastKey, added);
    }

    function _windowCutoff() private view returns (uint64) {
        if (_finalizedSlot <= PROVEN_WINDOW_SLOTS) {
            return 0;
        }
        return _finalizedSlot - PROVEN_WINDOW_SLOTS;
    }

    function _withinWindow(uint64 ethSlot) private view returns (bool) {
        return ethSlot >= _windowCutoff();
    }

    function _isLive(uint256 h) private view returns (bool) {
        uint64 s = _provenEthSlot[h];
        return s != 0 && _withinWindow(s);
    }

    function _rev16(uint256 v) private pure returns (uint256 r) {
        uint i;
        for (i = 0; i < 16; i++) {
            r = (r << 8) | (v & 0xff);
            v >>= 8;
        }
    }

    function _piForm(uint256 h) private pure returns (uint256) {
        return (_rev16(h >> 128) << 128) | _rev16(h & ((uint256(1) << 128) - 1));
    }

    function _pushExecHash(uint256 h, uint64 ethSlot) private {
        // Duplicate live writes are no-ops so `submitAncestry` can re-walk.
        if (_isLive(h)) {
            return;
        }
        require(ethSlot != 0, ERR_STALE_UPDATE);
        _provenEthSlot[h] = ethSlot;
        _provenQueue[_provenQueueHead] = h;
        _provenQueueHead += 1;
        _notifySink(h);
    }

    /// Compact the FIFO: expired hashes are deleted and forgotten at the sink;
    /// still-live hashes are re-queued. Caps work per tx so a long pause does
    /// not OOG; `_isLive` already hides anything past the cutoff.
    function _evictExpired() private {
        uint16 n = 0;
        uint64 dropped = 0;
        while (
            _provenQueueTail < _provenQueueHead
                && n < MAX_EVICT_PER_TX
                && dropped < MAX_FORGETS_PER_TX
        ) {
            uint256 h = _provenQueue[_provenQueueTail];
            delete _provenQueue[_provenQueueTail];
            _provenQueueTail += 1;
            n += 1;
            uint64 s = _provenEthSlot[h];
            if (s != 0 && _withinWindow(s)) {
                _provenQueue[_provenQueueHead] = h;
                _provenQueueHead += 1;
            } else if (s != 0) {
                delete _provenEthSlot[h];
                delete _ancestryAnchors[h];
                optional(uint64) recovery = _recoveryIndex.fetch(h);
                if (recovery.hasValue()) {
                    delete _recoveryHashes[recovery.get()];
                    delete _recoveryIndex[h];
                }
                _forgetSink(h);
                dropped += 1;
            }
        }
        if (dropped != 0) {
            address addrExtern = address.makeAddrExtern(AnchorsExpiredEmit, bitCntAddress);
            emit AnchorsExpired{dest: addrExtern}(dropped);
        }
    }

    /// @notice Re-send an already-proven hash to `USDCBridge`. Recovers a
    ///         dropped `acceptBlockHashFromLightClient` (bounce, mis-set sink,
    ///         push that landed before the bridge recognized this light
    ///         client). Does not re-prove.
    ///         `blockHash` is the stored anchor key (`_piForm` packing), not
    ///         the Ethereum byte order a block explorer shows. The bridge is
    ///         sent `_piForm(blockHash)`, the Ethereum-order hash
    ///         `finalizeDeposit` looks up.
    function rePushAnchor(uint256 blockHash) public {
        require(_isLive(blockHash), ERR_NOT_PROVEN);
        tvm.accept();
        // Mint first: the message is paid in the action phase, and a mint
        // queued behind it is too late to cover it. This is also the call that
        // restores the floor after a griefer has burned it, so it has to work
        // from a balance below `SINK_VALUE`.
        ensureBalanceForSinks(1);
        _notifySink(blockHash);
    }

    // `h` is the stored key. The bridge keys `_acceptedBlockHash` by the hash
    // in Ethereum byte order, which is what `_parseBlockHash` rebuilds from
    // the deposit public inputs, so both sink calls send `_piForm(h)`:
    // `_piForm` is its own inverse. Sending `h` itself admits a word no
    // deposit ever looks up.
    function _notifySink(uint256 h) private {
        // bounce: true so a rejected sink returns the 1 vmshell and
        // `onBounce` emits. The hash stays proven locally — `rePushAnchor`
        // is the retry (submitUpdate would hit ERR_STALE_UPDATE).
        eccBridge(USDC_BRIDGE_ADDRESS).acceptBlockHashFromLightClient{
            value: SINK_VALUE,
            bounce: true,
            flag: 1
        }(_l1ChainId, _piForm(h));
    }

    function _forgetSink(uint256 h) private {
        eccBridge(USDC_BRIDGE_ADDRESS).forgetBlockHashFromLightClient{
            value: SINK_VALUE,
            bounce: true,
            flag: 1
        }(_l1ChainId, _piForm(h));
    }

    onBounce(TvmSlice /*body*/) external {
        address addrExtern = address.makeAddrExtern(AnchorPushBouncedEmit, bitCntAddress);
        emit AnchorPushBounced{dest: addrExtern}();
    }

    // ========================================================
    // Admin
    // ========================================================

    function setPubkey(uint256 pubkey) public onlyOwnerPubkey accept {
        require(pubkey != 0, ERR_ZERO_PUBKEY);
        ensureBalance();
        _ownerPubkey = pubkey;
    }

    /// @notice Bootstraps / owner-advances the trusted sync-committee commitment.
    ///         This is the trust seam that `submitRotate` replaces: while
    ///         `_ownerRotationEnabled` the owner may set the committee directly
    ///         (weak-subjectivity checkpoint, or syncing before the rotate VkBlob
    ///         is emitted). `disableOwnerRotation()` disables this routine
    ///         owner path; `reAnchorCommittee` and `updateCode` remain owner-
    ///         controlled recovery and upgrade paths.
    /// @param committeeCommitment — the period's sync-committee Poseidon commitment.
    /// @param period             — the period it belongs to, recorded as-is:
    ///                             this is an owner path. `submitRotate`
    ///                             stores the period the rotate proof carries
    ///                             (`pi.period` = attested slot / 8192 + 1).
    function setCommitteeCommitment(uint256 committeeCommitment, uint64 period)
        public onlyOwnerPubkey accept
    {
        require(_ownerRotationEnabled, ERR_OWNER_ROTATION_DISABLED);
        require(committeeCommitment != 0, ERR_COMMITTEE_UNSET);
        require((_currentCommittee == 0 && _finalizedSlot == 0) || _trustActive(), ERR_CHECKPOINT_REQUIRED);
        require(_signerFresh(period), ERR_STALE_PERIOD);
        ensureBalance();
        // A correction, not a hand-off: the committees being replaced are
        // the ones the owner is rejecting, so they must not keep write access.
        _prevCommitteeHeadSlot = 0;
        _setOnlyCommittee(committeeCommitment, period);
        _reAnchorsApplied += 1;
    }

    /// @notice Disables the routine owner committee path
    ///         (`setCommitteeCommitment`). After this, `submitRotate` is the only
    ///         permissionless writer; the owner retains `reAnchorCommittee` as the
    ///         exceptional weak-subjectivity recovery hop (logged, does not write
    ///         exec hashes). This is the call that turns everyday committee
    ///         advance from "trusted by the owner key" into "the rotate proof".
    /// @dev This code has no direct re-enable function, and its migration
    ///      preserves the disabled flag. The owner still controls upgrades;
    ///      this call does not make the contract immutable or remove owner trust.
    ///      Requires the committee to be bootstrapped first. Do not call until
    ///      the opcode decider is on every node; the relayer SLA still matters
    ///      because re-anchor is a trust hop, not a substitute for liveness.
    function disableOwnerRotation() public onlyOwnerPubkey accept {
        require(_currentCommittee != 0, ERR_COMMITTEE_UNSET);
        ensureBalance();
        _ownerRotationEnabled = false;
    }

    /// @notice Sets the Gloas fork slot proofs must have been made for
    ///         (`GLOAS_FORK_EPOCH × SLOTS_PER_EPOCH`; `type(uint64).max` if the
    ///         network has not scheduled Gloas). Read back with
    ///         `getGloasForkSlot()` → `(slot, isSet)`. Owner-callable for the
    ///         contract's lifetime, including after `disableOwnerRotation`.
    /// @dev Freezing this field would not shrink the owner's power:
    ///      `updateCode` stays `onlyOwnerPubkey` with no other gate, so the
    ///      same key can already replace the whole contract. A `u64::MAX` pin
    ///      after the flip is therefore a setting, corrected by this call
    ///      when a network publishes Gloas. The daemon refuses a prove whose
    ///      beacon spec slot disagrees (`ProofFailed`) before any 255; 255 is
    ///      only a manual `prove-one` + `submit-one` against the wrong pin.
    function setGloasForkSlot(uint64 gloasForkSlot) public onlyOwnerPubkey accept {
        ensureBalance();
        _gloasForkSlot = gloasForkSlot;
        _gloasForkSlotSet = true;
    }

    /// @notice Replaces the fork schedule proofs are checked against:
    ///         `forkVersions[i]` applies from slot `forkSlots[i]`
    ///         (`*_FORK_EPOCH × SLOTS_PER_EPOCH` and `*_FORK_VERSION` of the
    ///         network's beacon spec; forks that are not scheduled are
    ///         left out). Read back with `getForkSchedule()`.
    ///         Owner-callable for the contract's lifetime.
    /// @dev Call it before every Ethereum fork, once its epoch is published,
    ///      and again if the epoch is moved.
    ///      From the fork on the committees sign under the new version, and
    ///      without its entry every update and rotation reverts
    ///      `ERR_WRONG_FORK_VERSION`. A scheduled entry changes nothing until
    ///      its slot. The version is picked by the attested slot, while the
    ///      signature uses the slot before `signature_slot`: an update attested
    ///      before a fork and signed after its first slot is refused, and the
    ///      next one passes. Not an extra owner power: `updateCode` stays
    ///      `onlyOwnerPubkey` with no other gate.
    /// @param forkSlots    — strictly ascending, 1..`MAX_FORKS` entries.
    /// @param forkVersions — as many versions, each the four bytes read as a
    ///                       big-endian number (`0x90000076`).
    function setForkSchedule(uint64[] forkSlots, uint32[] forkVersions)
        public onlyOwnerPubkey accept
    {
        uint count = forkSlots.length;
        require(count > 0 && count <= MAX_FORKS && count == forkVersions.length,
            ERR_BAD_FORK_SCHEDULE);
        ensureBalance();
        delete _forkSchedule;
        for (uint i = 0; i < count; i++) {
            require(i == 0 || forkSlots[i] > forkSlots[i - 1], ERR_BAD_FORK_SCHEDULE);
            _forkSchedule[forkSlots[i]] = forkVersions[i];
        }
    }

    /// @notice Weak-subjectivity recovery: owner sets a fresh committee after
    ///         `disableOwnerRotation()`, when `submitRotate` cannot trustlessly
    ///         bridge a gap of more than one period. Not the routine bootstrap
    ///         path (`setCommitteeCommitment`); an exceptional, logged hop that
    ///         reintroduces owner trust for one checkpoint. Does NOT write
    ///         execution-block hashes — those still require a step proof.
    ///         Source the new commitment from ≥ 2 independent checkpoint-sync
    ///         providers (M0 §7).
    /// @dev Armed only after disable (`ERR_REANCHOR_NOT_ARMED` otherwise).
    ///      `period` must not go backwards. Same committee+period reverts
    ///      `ERR_REANCHOR_NOOP`.
    /// @param committeeCommitment — Poseidon commitment of the new WS committee.
    /// @param period             — period it belongs to (must be ≥ current).
    function reAnchorCommittee(uint256 committeeCommitment, uint64 period)
        public onlyOwnerPubkey accept
    {
        require(!_ownerRotationEnabled, ERR_REANCHOR_NOT_ARMED);
        require(_currentCommittee != 0, ERR_COMMITTEE_UNSET);
        require(_trustActive(), ERR_CHECKPOINT_REQUIRED);
        require(committeeCommitment != 0, ERR_COMMITTEE_UNSET);
        require(period >= _committeePeriod && _signerFresh(period), ERR_STALE_PERIOD);
        require(
            committeeCommitment != _currentCommittee || period != _committeePeriod,
            ERR_REANCHOR_NOOP
        );
        ensureBalance();
        uint256 from = _currentCommittee;
        // Same reasoning as `setCommitteeCommitment`, and a re-anchor may jump
        // over several periods, so what it replaces is not the period before.
        _prevCommitteeHeadSlot = 0;
        _setOnlyCommittee(committeeCommitment, period);
        _reAnchorsApplied += 1;
        address addrExtern = address.makeAddrExtern(CommitteeReAnchoredEmit, bitCntAddress);
        emit CommitteeReAnchored{dest: addrExtern}(period, from, committeeCommitment);
    }

    function reAnchorCheckpoint(
        uint256 committeeCommitment,
        uint64 period,
        uint64 finalizedSlot,
        uint256 finalizedBeaconRoot,
        uint256 executionBlockHash
    ) public onlyOwnerPubkey {
        uint64 slotNow = _ethereumSlot();
        require(committeeCommitment != 0, ERR_COMMITTEE_UNSET);
        require(period == slotNow / SLOTS_PER_PERIOD, ERR_STALE_PERIOD);
        require(finalizedSlot > 0 && finalizedSlot <= slotNow, ERR_FUTURE_UPDATE);
        require(slotNow - finalizedSlot <= COMMITTEE_GRACE_SECONDS / SECONDS_PER_SLOT,
            ERR_COMMITTEE_TOO_OLD);
        require(finalizedBeaconRoot != 0 && executionBlockHash != 0, ERR_BAD_PUBLIC_INPUTS);
        uint256 beacon = _piForm(finalizedBeaconRoot);
        uint256 execution = _piForm(executionBlockHash);
        require(finalizedSlot > _finalizedSlot || (finalizedSlot == _finalizedSlot
            && beacon == _finalizedBeaconRoot && execution == _finalizedExecutionBlockHash),
            ERR_STALE_UPDATE);
        tvm.accept();
        ensureBalanceForSinks(MAX_FORGETS_PER_TX + 1);
        _setOnlyCommittee(committeeCommitment, period);
        _prevCommitteeHeadSlot = 0;
        _finalizedSlot = finalizedSlot;
        _finalizedBeaconRoot = beacon;
        _finalizedExecutionBlockHash = execution;
        _reAnchorsApplied += 1;
        optional(uint64) previousRecovery = _recoveryIndex.fetch(execution);
        if (previousRecovery.hasValue()) {
            delete _recoveryHashes[previousRecovery.get()];
        }
        _recoveryIndex[execution] = _reAnchorsApplied;
        _recoveryHashes[_reAnchorsApplied] = execution;
        _evictExpired();
        _ancestryAnchors[execution] = true;
        if (_isLive(execution)) {
            _notifySink(execution);
        } else {
            _pushExecHash(execution, finalizedSlot);
        }
        address addrExtern = address.makeAddrExtern(CheckpointReAnchoredEmit, bitCntAddress);
        emit CheckpointReAnchored{dest: addrExtern}(period, finalizedSlot, finalizedBeaconRoot,
            executionBlockHash, committeeCommitment);
    }

    /// @notice Replace code while keeping the anchored committee, head, and
    ///         proven-hash set. Needed because both VkBlobs live in code —
    ///         a step/rotate re-emit or an Ethereum gindex shift cannot be a
    ///         fresh deploy without spending the weak-subjectivity trust
    ///         step again. Mirrors `USDCBridge.updateCode`.
    /// @param userCell — `abi.encode(uint64 gloasForkSlot)` for the new code, or
    ///                   an empty cell to keep the current one (unset stays
    ///                   unset: fail-closed until `setGloasForkSlot`). The fork
    ///                   schedule is carried over; an upgrade from a version
    ///                   without one leaves it empty, and no proof is accepted
    ///                   until `setForkSchedule`.
    function updateCode(TvmCell newcode, TvmCell userCell) public onlyOwnerPubkey accept {
        ensureBalance();
        if (userCell.toSlice().empty() && _gloasForkSlotSet) {
            userCell = abi.encode(_gloasForkSlot);
        }
        userCell = _encodeMigrationExtension(userCell);
        TvmCell migrationCell = abi.encode(
            _ownerPubkey,
            _l1ChainId,
            _finalizedSlot,
            _finalizedBeaconRoot,
            _finalizedExecutionBlockHash,
            _updatesApplied,
            _currentCommittee,
            _committeePeriod,
            _ownerRotationEnabled,
            _reAnchorsApplied,
            _provenEthSlot,
            _provenQueue,
            _provenQueueHead,
            _provenQueueTail,
            userCell
        );
        tvm.commit();
        tvm.setcode(newcode);
        tvm.setCurrentCode(newcode);
        onCodeUpgrade(migrationCell);
    }

    function _encodeMigrationExtension(TvmCell userCell) private view returns (TvmCell) {
        return abi.encode(uint32(0x4c433033), userCell, _recoveryHashes, _recoveryIndex, _committees,
            _forkSchedule);
    }

    function onCodeUpgrade(TvmCell cell) private {
        tvm.accept();
        tvm.resetStorage();
        (uint256 pubkey,
         uint256 l1ChainId,
         uint64 finalizedSlot,
         uint256 finalizedBeaconRoot,
         uint256 finalizedExecutionBlockHash,
         uint64 updatesApplied,
         uint256 currentCommittee,
         uint64 committeePeriod,
         bool ownerRotationEnabled,
         uint64 reAnchorsApplied,
         mapping(uint256 => uint64) provenEthSlot,
         mapping(uint64 => uint256) provenQueue,
         uint64 provenQueueHead,
         uint64 provenQueueTail,
         TvmCell userCell)
            = abi.decode(cell, (
                uint256, uint256, uint64, uint256, uint256, uint64,
                uint256, uint64, bool, uint64,
                mapping(uint256 => uint64), mapping(uint64 => uint256), uint64, uint64,
                TvmCell
            ));
        require(pubkey != 0, ERR_ZERO_PUBKEY);
        _ownerPubkey = pubkey;
        _l1ChainId = l1ChainId;
        _finalizedSlot = finalizedSlot;
        _finalizedBeaconRoot = finalizedBeaconRoot;
        _finalizedExecutionBlockHash = finalizedExecutionBlockHash;
        _updatesApplied = updatesApplied;
        _prevCommitteeHeadSlot = 0;
        _setOnlyCommittee(currentCommittee, committeePeriod);
        _ownerRotationEnabled = ownerRotationEnabled;
        _reAnchorsApplied = reAnchorsApplied;
        _provenEthSlot = provenEthSlot;
        _provenQueue = provenQueue;
        _provenQueueHead = provenQueueHead;
        _provenQueueTail = provenQueueTail;
        TvmSlice extension = userCell.toSlice();
        if (extension.bits() != 64 && !extension.empty()) {
            uint32 format = uint32(extension.loadUint(32));
            if (format == 0x4c433031) {
                (, userCell, _recoveryHashes, _recoveryIndex) = abi.decode(userCell, (
                    uint32, TvmCell, mapping(uint64 => uint256), mapping(uint256 => uint64)
                ));
            } else if (format == 0x4c433032) {
                (, userCell, _recoveryHashes, _recoveryIndex, _committees) = abi.decode(userCell, (
                    uint32, TvmCell, mapping(uint64 => uint256), mapping(uint256 => uint64),
                    mapping(uint64 => uint256)
                ));
            } else {
                require(format == 0x4c433033, ERR_BAD_PUBLIC_INPUTS);
                (, userCell, _recoveryHashes, _recoveryIndex, _committees, _forkSchedule) =
                    abi.decode(userCell, (
                        uint32, TvmCell, mapping(uint64 => uint256), mapping(uint256 => uint64),
                        mapping(uint64 => uint256), mapping(uint64 => uint32)
                    ));
            }
        }
        TvmSlice user = userCell.toSlice();
        if (!user.empty()) {
            _gloasForkSlot = user.load(uint64);
            _gloasForkSlotSet = true;
        }
    }

    // ========================================================
    // Getters
    // ========================================================

    /// @notice The current light-client head.
    function getHead() external view returns (
        uint64  finalizedSlot,
        uint256 finalizedBeaconRoot,
        uint256 executionBlockHash,
        uint256 committeeCommitment,
        uint64  updatesApplied
    ) {
        return (
            _finalizedSlot,
            _finalizedBeaconRoot,
            _finalizedExecutionBlockHash,
            _currentCommittee,
            _updatesApplied
        );
    }

    function getTrustState() external view returns (
        uint64 ethereumSlot,
        uint64 ethereumPeriod,
        bool active,
        bool checkpointReady,
        uint64 finalizedSlot,
        uint256 executionBlockHash,
        uint64 committeePeriod,
        uint64 reAnchorsApplied
    ) {
        committeePeriod = _committeePeriod;
        reAnchorsApplied = _reAnchorsApplied;
        finalizedSlot = _finalizedSlot;
        executionBlockHash = _piForm(_finalizedExecutionBlockHash);
        ethereumSlot = _ethereumSlot();
        ethereumPeriod = ethereumSlot / SLOTS_PER_PERIOD;
        active = _trustActive();
        checkpointReady = active && _ancestryAnchors.exists(_finalizedExecutionBlockHash)
            && _isLive(_finalizedExecutionBlockHash);
    }

    function nextRecoveryHash(uint64 afterGeneration) external view returns (
        uint64 generation, uint256 executionBlockHash
    ) {
        optional(uint64, uint256) next = _recoveryHashes.next(afterGeneration);
        if (next.hasValue()) {
            uint256 h;
            (generation, h) = next.get();
            executionBlockHash = _piForm(h);
        }
    }

    function isAncestryAnchor(uint256 executionBlockHash) external view returns (bool) {
        uint256 h = _piForm(executionBlockHash);
        return _trustActive() && _isLive(h) && _ancestryAnchors.exists(h);
    }

    /// @notice Whether a finalized execution block hash has been proven canonical.
    ///         Takes the stored anchor key (`_piForm` packing), as `getHead`
    ///         returns it, not the Ethereum byte order.
    function isProvenExecutionBlockHash(uint256 blockHash) external view returns (bool) {
        return _isLive(blockHash);
    }

    /// @notice True only for the followed L1 and a live (in-window) proven hash.
    ///         Takes the stored anchor key, like `isProvenExecutionBlockHash`.
    ///         Not interchangeable with `USDCBridge.isAcceptedBlockHash`: for
    ///         the same block, the bridge's getter takes `_piForm` of the key
    ///         passed here, the hash in Ethereum byte order.
    function isAcceptedBlockHash(uint256 chainId, uint256 blockHash) external view returns (bool) {
        return chainId == _l1ChainId && _isLive(blockHash);
    }

    /// @notice Ethereum slots kept in the proven set (14 days of 12 s slots).
    function provenWindowSlots() external pure returns (uint64) {
        return PROVEN_WINDOW_SLOTS;
    }

    /// @notice Occupancy of the eviction FIFO (live + not-yet-compacted expired).
    function provenQueueLen() external view returns (uint64) {
        return _provenQueueHead - _provenQueueTail;
    }

    function getConfig() external view returns (uint256 l1ChainId, address usdcBridge, uint256 ownerPubkey) {
        return (_l1ChainId, USDC_BRIDGE_ADDRESS, _ownerPubkey);
    }

    /// @notice The committee-chain trust state. `ownerRotationEnabled` is the one
    ///         that matters: while true the effective trust root for the committee
    ///         is the owner key regardless of the rotate proof. `reAnchorsApplied`
    ///         counts owner resets, including bootstrap, committee-only updates and
    ///         checkpoint recovery. Proof-based rotations leave it unchanged.
    function getCommitteeState() external view returns (
        uint256 currentCommittee,
        uint256 prevCommittee,
        uint64  committeePeriod,
        bool    ownerRotationEnabled,
        uint64  reAnchorsApplied
    ) {
        currentCommittee = _currentCommittee;
        if (_committeePeriod > 0) {
            optional(uint256) prev = _committees.fetch(_committeePeriod - 1);
            if (prev.hasValue()) { prevCommittee = prev.get(); }
        }
        committeePeriod = _committeePeriod;
        ownerRotationEnabled = _ownerRotationEnabled;
        reAnchorsApplied = _reAnchorsApplied;
    }

    /// @notice The committees held, by the period each serves: the one in
    ///         force and up to `KEPT_COMMITTEES - 1` before it.
    function getCommittees() external view returns (mapping(uint64 => uint256) committees) {
        return _committees;
    }

    /// @notice The Gloas fork slot proofs are checked against, and whether it is
    ///         set (no update or rotate is accepted until it is).
    function getGloasForkSlot() external view returns (uint64 gloasForkSlot, bool isSet) {
        return (_gloasForkSlot, _gloasForkSlotSet);
    }

    /// @notice Fork versions by the first slot each applies to. Empty until
    ///         `setForkSchedule`: no update or rotate is accepted until then.
    function getForkSchedule() external view returns (mapping(uint64 => uint32) forkSchedule) {
        return _forkSchedule;
    }

    function getVersion() external pure returns (string, string) {
        return (version, "EthBeaconLightClient");
    }

    // ========================================================
    // Committees
    // ========================================================

    /// The step's signer is the committee held for the attested slot's period
    /// or the next one: the last header of a period is signed in the next.
    function _heldSignerPeriod(StepPI pi) private view returns (optional(uint64) period) {
        uint64 attested = pi.attestedSlot / SLOTS_PER_PERIOD;
        optional(uint256) same = _committees.fetch(attested);
        if (same.hasValue() && same.get() == pi.committeeCommitment) { return attested; }
        optional(uint256) next = _committees.fetch(attested + 1);
        if (next.hasValue() && next.get() == pi.committeeCommitment) { return attested + 1; }
    }

    function _ethereumSlot() private view returns (uint64) {
        uint64 genesis = _beaconGenesisTime(_l1ChainId);
        require(genesis != 0, ERR_UNKNOWN_L1);
        uint64 nowTime = uint64(block.timestamp);
        require(nowTime >= genesis, ERR_FUTURE_UPDATE);
        return (nowTime - genesis) / SECONDS_PER_SLOT;
    }

    function _signerFresh(uint64 period) private view returns (bool) {
        uint64 slot = _ethereumSlot();
        uint64 periodNow = slot / SLOTS_PER_PERIOD;
        return period == periodNow || (period < periodNow && periodNow - period == 1
            && slot % SLOTS_PER_PERIOD < COMMITTEE_GRACE_SECONDS / SECONDS_PER_SLOT);
    }

    function _trustActive() private view returns (bool) {
        uint64 period = _ethereumSlot() / SLOTS_PER_PERIOD;
        if (_committees.exists(period)) { return true; }
        return period > 0 && _committees.exists(period - 1) && _signerFresh(period - 1);
    }

    function _beaconGenesisTime(uint256 chainId) private pure returns (uint64) {
        if (chainId == 1) { return 1606824023; }
        if (chainId == 11155111) { return 1655733600; }
        if (chainId == 560048) { return 1742213400; }
        return 0;
    }

    /// A verified hand-off: `next` serves `period`, the attested slot's
    /// period plus one, proven by the circuit. The replaced committees stay
    /// for the periods they served, `KEPT_COMMITTEES` in all. Returns the
    /// committee it replaced.
    function _installRotated(uint256 next, uint64 period) private returns (uint256 from) {
        from = _currentCommittee;
        _prevCommitteeHeadSlot = _finalizedSlot;
        _currentCommittee = next;
        _committeePeriod = period;
        _committees[period] = next;
        _dropCommitteesBefore(period);
    }

    /// Keep the committees of `KEPT_COMMITTEES` periods ending at `period`.
    function _dropCommitteesBefore(uint64 period) private {
        if (period < KEPT_COMMITTEES) { return; }
        uint64 oldest = period - (KEPT_COMMITTEES - 1);
        while (true) {
            optional(uint64, uint256) first = _committees.min();
            if (!first.hasValue()) { break; }
            (uint64 p, ) = first.get();
            if (p >= oldest) { break; }
            delete _committees[p];
        }
    }

    /// The owner paths: one committee in force, none behind it. 0 leaves
    /// the contract unbootstrapped.
    function _setOnlyCommittee(uint256 committeeCommitment, uint64 period) private {
        delete _committees;
        delete _ancestryAnchors;
        _currentCommittee = committeeCommitment;
        _committeePeriod = period;
        if (committeeCommitment != 0) {
            _committees[period] = committeeCommitment;
        }
    }

    // ========================================================
    // Signing domain
    // ========================================================

    /// The signature a proof carries was made on the followed network, under
    /// the fork version in force at the attested slot.
    function _requireSigningDomain(
        uint256 genesisValidatorsRoot, uint32 forkVersion, uint64 attestedSlot
    ) private view {
        uint256 root = _genesisValidatorsRoot(_l1ChainId);
        require(root != 0, ERR_UNKNOWN_L1);
        require(genesisValidatorsRoot == root, ERR_WRONG_NETWORK);
        require(!_forkSchedule.empty(), ERR_FORK_SCHEDULE_UNSET);
        optional(uint64, uint32) fork = _forkSchedule.prevOrEq(attestedSlot);
        require(fork.hasValue(), ERR_WRONG_FORK_VERSION);
        (, uint32 version_) = fork.get();
        require(forkVersion == version_, ERR_WRONG_FORK_VERSION);
    }

    /// `genesis_validators_root` of the beacon chain behind each supported L1,
    /// in the packing the public inputs give (`_piForm` of the root).
    function _genesisValidatorsRoot(uint256 chainId) private pure returns (uint256) {
        // Mainnet: 0x4b363db94e286120d76eb905340fdd4e54bfe9f06bf33ff6cf5ad27f511bfe95
        if (chainId == 1) { return 0x4edd0f3405b96ed72061284eb93d364b95fe1b517fd25acff63ff36bf0e9bf54; }
        // Sepolia: 0xd8ea171f3c94aea21ebc42a1ed61052acf3f9209c00e4efbaaddac09ed9b8078
        if (chainId == 11155111) { return 0x2a0561eda142bc1ea2ae943c1f17ead878809bed09acddaafb4e0ec009923fcf; }
        // Hoodi: 0x212f13fc4df078b6cb7db228f1c8307566dcecf900867401a92023d7ba99cb5f
        if (chainId == 560048) { return 0x7530c8f128b27dcbb678f04dfc132f215fcb99bad72320a901748600f9ecdc66; }
        return 0;
    }

    // ========================================================
    // Halo2 public-inputs decode (consumer side of opcode 0xC7 0x4A)
    // ========================================================

    /// @dev Reads the 14 step public inputs out of the PROVEN blob (the proof was
    ///      verified over this exact byte string, so every value is proof-bound).
    ///      Layout = 14 × 32-byte LE Fr; 32-byte roots are split hi/lo (hi first)
    ///      and recombined `hi << 128 | lo`, as `USDCBridge._parseBlockHash`
    ///      does. The step circuit fills each half little-endian (`node_hi_lo`),
    ///      so `executionBlockHash` comes out as the stored key (`_piForm`), not
    ///      the Ethereum-order hash the bridge reads out of a deposit.
    function _parsePublicInputs(bytes publicInputs) private pure returns (StepPI pi) {
        TvmSlice s = publicInputs.toSlice();
        uint256[] fr;
        for (uint k = 0; k < 14; k++) {
            uint256 v = 0;
            for (uint i = 0; i < 32; i++) {
                if (s.bits() < 8) { s = s.loadRef().toSlice(); }
                v |= (uint256(uint8(s.loadUint(8))) << (8 * i));   // little-endian
            }
            fr.push(v);
        }
        // Slots / participation are single u64-range field elements.
        require(fr[0] <= uint256(type(uint64).max), ERR_BAD_PUBLIC_INPUTS);
        require(fr[1] <= uint256(type(uint64).max), ERR_BAD_PUBLIC_INPUTS);
        require(fr[4] <= SYNC_COMMITTEE_SIZE, ERR_BAD_PUBLIC_INPUTS);
        require(fr[10] <= uint256(type(uint64).max), ERR_BAD_PUBLIC_INPUTS);
        require(fr[13] <= uint256(type(uint32).max), ERR_BAD_PUBLIC_INPUTS);

        pi.attestedSlot         = uint64(fr[0]);
        pi.finalizedSlot        = uint64(fr[1]);
        pi.finalizedBeaconRoot  = (fr[2] << 128) | fr[3];
        pi.participation        = uint64(fr[4]);
        pi.committeeCommitment  = fr[5];
        pi.executionBlockHash   = (fr[6] << 128) | fr[7];
        pi.attestedStateRoot    = (fr[8] << 128) | fr[9];
        pi.gloasForkSlot        = uint64(fr[10]);
        pi.genesisValidatorsRoot = (fr[11] << 128) | fr[12];
        pi.forkVersion          = uint32(fr[13]);
    }

    /// @dev Reads the 20 rotate public inputs out of the PROVEN blob. Layout =
    ///      20 × 32-byte LE Fr: 12 KZG accumulator limbs, then
    ///      [current_committee_commitment, next_committee_commitment, period,
    ///      gloas_fork_slot, attested_slot, genesis_validators_root_hi,
    ///      genesis_validators_root_lo, fork_version].
    ///      Same little-endian Fr decoding as `_parsePublicInputs`; the two
    ///      commitments are full-width field elements (Poseidon outputs),
    ///      `period` and `attested_slot` are small u64s. The 12 accumulator
    ///      limbs are skipped here (they gate the recursion, not the committee
    ///      hand-off) — see the soundness note on `submitRotate`.
    function _parseRotatePublicInputs(bytes publicInputs) private pure returns (RotatePI pi) {
        TvmSlice s = publicInputs.toSlice();
        uint limbBits = ROTATE_ACCUMULATOR_LIMBS * 256;
        while (limbBits > 0) {
            if (s.bits() < 8) { s = s.loadRef().toSlice(); }
            uint10 part = uint10(math.min(limbBits, uint(s.bits())));
            s.skip(part);
            limbBits -= part;
        }
        uint256[] fr;
        for (uint k = 0; k < 8; k++) {
            uint256 v = 0;
            for (uint i = 0; i < 32; i++) {
                if (s.bits() < 8) { s = s.loadRef().toSlice(); }
                v |= (uint256(uint8(s.loadUint(8))) << (8 * i));   // little-endian
            }
            fr.push(v);
        }
        require(fr[2] <= uint256(type(uint64).max), ERR_BAD_PUBLIC_INPUTS);
        require(fr[3] <= uint256(type(uint64).max), ERR_BAD_PUBLIC_INPUTS);
        require(fr[4] <= uint256(type(uint64).max), ERR_BAD_PUBLIC_INPUTS);
        require(fr[7] <= uint256(type(uint32).max), ERR_BAD_PUBLIC_INPUTS);
        pi.currentCommitteeCommitment = fr[0];
        pi.nextCommitteeCommitment    = fr[1];
        pi.period                     = uint64(fr[2]);
        pi.gloasForkSlot              = uint64(fr[3]);
        pi.attestedSlot               = uint64(fr[4]);
        pi.genesisValidatorsRoot      = (fr[5] << 128) | fr[6];
        pi.forkVersion                = uint32(fr[7]);
    }

    // ZK verifying key (VkBlob) for the beacon light-client STEP circuit —
    // Base v1 (Blake2b transcript), 14 public inputs. Hermez SRS (k=19), Base
    // circuit shape num_advice_per_phase=[92]. Source:
    //   acki-nacki-bridge/eth-light-client-prover/fixtures/step_vkblob/step_vk_blob.bin
    //   sha256 8f5d9e20160ad392590765ff4659ab657a17c63ad7ba6b203f70d1bc9afe2d1c
    // Magic "VKBLOB\x00\x00" + version 1.
    //
    // To rotate: regenerate the fixture in acki-nacki-bridge
    //   (cd eth-light-client-prover && cargo run --release --example export_step_vk_blob),
    // then run acki-nacki-bridge/scripts/embed_step_vk_blob.py <this file> and
    // refresh the tvm-sdk opcode fixtures
    //   (acki-nacki-bridge/scripts/sync_step_opcode_fixtures_to_tvm_sdk.sh).
    // Do NOT hand-edit the hex.
    bytes constant VK_BLOB =
        hex"564b424c4f4200000100000000000000820000007b226b223a31392c226e756d5f6164766963655f7065725f7068617365223a5b39325d2c226e756d"
        hex"5f6669786564223a312c226e756d5f6c6f6f6b75705f6164766963655f7065725f7068617365223a5b342c302c305d2c226c6f6f6b75705f62697473"
        hex"223a31382c226e756d5f696e7374616e63655f636f6c756d6e73223a317d0a3000000213000000005e00000009c4136feb037d5e5bd0beeadc284161"
        hex"b2161d91f9d75162eb007d6068c2d12021f5b3c0e125f6b3c033dd30a9ababaddd126d3580e790612a7f34f9795c0523daa2bb5850a5300e983f8c55"
        hex"726cf08284ba896fafc48400255fc7d87ac33026fc29a1bb0ebbeaf33dbb30152b5cf27d61adf8307bb3dde8b08f33815149271d471b3846130e471b"
        hex"eeb69637d0609d0b73549d3bf6d9bc0d82233bcb846c6e18f9194150043821b3adf8b85f2ec4f5220554bdb2a0b1d75943ec31ce0540901556b964e8"
        hex"614c9607110f3e8d66389ca8fcc6fac5316fc5432afe687bd5aa5d0f63908575c7d4784715bea6bb7b53cda0149f98f4550a9d1a5a00736904450209"
        hex"c54bfd4e48b85f54467fdb54ef20dcaf97eadcd4e6f94d839b367246b61a300f113d6579f6e73ad26a5e8d45916c94088b99c90b83d0b71800dd2513"
        hex"16367501dc90dec2528ff691a2d039cb81b489720774737161591733c35b9db525b0d513baee3df64e690ffd2659948d6fba91a41a7c31d51631b3d4"
        hex"70fb5b9c00894f0c07d2e388e2035d2ad78241a4d22651ab9fba259c313e212b2b261e2c259acd02e18b4503e15455175cdb420cd205b46393d4295c"
        hex"eeddf9025f1c8181e153a71121dacc90719ff94b11f1c6ab8f097b49333426b1afca4bd372bcc647aa3bb12c695aeba9cc0d1ac23c473dbd7c7400d4"
        hex"5451e56b0093012c24407a4e71744430ac990c0f8ede73c066da2f42136a831391ce559c6dfde838d82261fcd71aa62fc0ce2d5a01ba5b9e7fc69670"
        hex"cd9857ab32c7189567b453859897be9e92f6e91b110766e4a47e8395e7ae97a676cc0e239354db3cca5ce7d1470da2d0ac42c81c3bc34dee778ff4de"
        hex"9cb45d3999e285ec3a79a5ae8e14b7f38da90cf9896eac097e12115e9ffbedb8db68db925b93fb5870e295de8f4abcc214948cdb70960b28366367d7"
        hex"043a0f3d587759b23cda0d4475048702c153d56310b3e2c4fa89241177bb9047edfecac610d9dd97f04f63797b4bced76b925e8908a48519aebbeb1c"
        hex"e9281eb80f988820a8b29a5a794345a156e88da6bccb70a28c8140fd37cc94197fee2af92a3ebf512be42f8eab9ea8da012562f7422ecdfdf2fa58a3"
        hex"d9498002820154f903804fb04bbdf6a4cecb470e572f9ae2a0964c791b5caa728d3beb2606211cb5faa591d02e72498bc32caaf3e73332565e796302"
        hex"dfcdab66bb84bd1d8574c447983f3fea8ce34f2afd4f875fcecd89d6230e10c46137a87eff8f3507fa7fc2c9a7a468d47ae600b6bffa9d01eb4126b7"
        hex"8b5474b8ac822675197e860849b6da51b0df2baf3cf30b660ee88944a633ec532b92635555d98bfbb05fd50256d1b57d7b2eba88c5976f03791d0cf2"
        hex"92b07513e07a095b9406945e6ab02c23729b123dc9eb6cd3fc17224907c903c1246153d068536d32020c6af054e4380c1439d9f2f4988e4c880f7063"
        hex"e048cfd1a089b2430909c70dabcb181670ddf5034f270365ba81c8b0f00c6f9553c0e53e2a5777da13dec8c075b4c918b3ca2b1b21d17abe065c5e92"
        hex"fc9ea00ecbe4cc4b26b8f5b24275d4ce9be57206e8b6420d3e7e8901ff10b09cce329d0a3cc595e1807e3852c5dd5e5a0dc991b0001e560d7f74d02d"
        hex"987d61ca001fc29cba8a23293df3e0fc513c7dbfde4559f8708b1613036aee7b38185fb4985b700b9e347a90f58158f47d1527579ab7b911f30ba612"
        hex"3bb0f1df141ce4f2022c610f06d7984d3e2a0e00126c47dba96ddc6e41157b0c84f38ca3d7768b0bd452b185c0064193757cf7fdc3fc1f32a32bd6b2"
        hex"e32b9e218bf162bacdadff96bcf6f70c2cee440b5c4432fd554ab79bc78b109ab1b1261d762661a03a94049907f64d8ec612e5c3825f85905477c796"
        hex"20f5325eb87c7a23ec15d48bbec66f6f8b64c446aa0aa8fa992b7f3af64d3133ed4a90d92ee4132d6b36562eb32a0d1ee259e14347e768ab679581e2"
        hex"82c23a2bab07e4d4129cbd29a7753670a5d6d784504b3d1ef1de6b983c5dd536f94dac2388ecb36097b5ce01526b5f011d38ee798829bae127062d37"
        hex"821ad35612e2b25d7e951d56bd09512f8cce3fb70a4655569c593010fa432370e8bdf070557c3a28178bb63ac58ab42a8a51ac0927dad3324d38710d"
        hex"d9bc2a58e9f6fa0d12833a80a67a1bfe187584216d68b073e2b05bd0c11f2778b8bacf252c9d37bef3950145d53a1273d156f60d8b7ccdb8480d72f1"
        hex"5dae58cdc989a6338a32b458f8de30ab5c903955669ab903b622f9f3aa8d4ef916d1a7b1eab03c73a17ad5b893ed359f027e460cee77150f2a3ed84a"
        hex"488eeada3b3926e3fd333a5043620e7a0c20b6ea6157275aca4f2a136d5fe2652ab065d325cb2dbcfd7046117b3ecb531f45b0d0810cb3e78f043e1c"
        hex"b1f8e47982323c2115e9a39ba0da7a7df648796789ada6ed97b4f3efe08e670ac5cb0b276db9d21f6920471dbd0eeb085fc16923b8b4663d57ae63b2"
        hex"4beb161c10a7fc892a2aedf1feadbd27bc2f1ba19b0e194de3d92e77309c3c5ac2a8051f1f41d06b59d040de87e16b8134c550f74d73594b7c7dd53a"
        hex"06d33266a615f20b4eba08fbdf83f4daa8b2f7e3a5624180afe48bbee41a2476f1c60e41e7eddc1ebec51b59afc1eb6a391bbd9101ced3957b72216a"
        hex"9e9c5ff683109bab46647612e37848aed9d7b051f9cbeb3c3b4276f5ec6092bdfea92010c4ec563cb0178e1188be2b88dc45ca632bc6629491c93c2d"
        hex"050c72e1f6432890698ec8fdeb45f409583e16df34d8bdad4dd9b14aaebbca6dee4105be43c2c5f68b3bbe6b31a9e00bd4501e3eb643176d14b7b182"
        hex"6951ea183919a979f6074153e0096b3f35d8401b2daea894034c1a87de0f7c02f60b442ee49ce660ae236a60a6f2217c07cc852a57cc3c97771c6083"
        hex"26ca7cb8e5b5b8155e0839af44cf860ba32879313f2b641efb033190573e21cca8d8091d2f2a6e7020e97382841e9713eb66d02fdac6730ae9de2b56"
        hex"7344c7cf8d2cfae836bd2b15c01bcf60d770e951b28ddec4463a0d068257eda68350bbd58210274171f29adae1b419fa18d6deffc85f4a91f18f9500"
        hex"5683e06217da0d6771363e32c967109136bca23b7571134b1e4147b467fa240cdbb0ec51ecbefdc7f2d1bb942b7d4bbf9f9ce07dad7f679ac1f3d642"
        hex"ffac4301f066f784ce50c19199d5d7bb6236cd421e4e14e57fbd36d73209cf04a0c53a0775d0802c854ff1c3b6bfffa2caec047579c73f41ad31510a"
        hex"ff1a38c61ba9cc089a625daa903d919027e64399cdfb3ec1aa8fc99b21d055e45ffa15e3b072b11250395b4a7657ed60976ac34a8396a3be49bab3a8"
        hex"a035a37c7c18e4680cee660924e4de641a265a0dd6e43e1894760f11bc8e1cc8e6ad1e7cdf4255ea9b89f11202fb7a50d302a63daee6128c779d65eb"
        hex"613cecb3af2518db5c09f136fb9a2620c10e29c10a0abc9302ad5657a94e40cbc57ddf88ddb678d3c340adff55a01b2a98230dec18d1f9c13b9040f7"
        hex"19d268ba125b11cf51a729e9234a60ab70e4aa0a64c40b5fb5963a740430334f93f75b9ec50d33ad65563e3759ab0597ab5dc2121a2eac6be9d09679"
        hex"e73c2ab0f98344444d2d127a35e7654035c2035356ad0610ed96ad1a0be75be772026e7e10083ca66960eee2037a2b2a287cf0beb84a240e8fe73cff"
        hex"2f0a32ead923c88c2b019aae967a02fde630286345780e587d9fa0250d59a6d197c090025010362bb624a744b0e32a3fc44434b2b49c65afd632fb09"
        hex"a2b0ea849baca25ed64f4a74dddd07c1f73d73dfd3c7ec5b537e560f1426400ad85e19861450a2e8f616469a5429c6b4ee1c0bab530493af8e29cb4f"
        hex"65114f01003cb099239dd0e7699eff853047f539297c2d50fe44e7524f7a696cc03e3c255235e8b57147b960af4f4f7f6f253e9c286ef616827cf9a5"
        hex"ef33f59e863dab1010f1100b717fce3f9aded08345e9d0cbe3db5c08ef14540738457bab8c6cbc1dc29c7f038fabc06775c21a4129e9dac582a7d3c2"
        hex"9731830c6e069d143af1180dccf37d1632ce4273fcb7d4013212067098f4c8acdf7e1d08bf8ac7f3fd09a40f284e0ebf5b4f94f40068604acee3da81"
        hex"945f5bf7c0a0c5d189cf230b37b377069349b1bba67c0b41bd570244427fb161ff7b0620599b8d25d3f47c670974951a32a74b8c51cf9c5dac7400a3"
        hex"a2b6d15508b437135a6e1a4060fad59a60c96908f360a2307db3adf59faa16785160aa4f9bf91667af1b16891313c45757d2d30edf543f688ab5a4ab"
        hex"4af1300d73e5c554bbd25e5f40c8ee20751e58f98219371c5488b07bf34d729473da3f510f89ec9cfcdc50aba73df3bbe44a2f37c819e91d60243cbc"
        hex"a08197c1f22d570438ca982c86c4791226370e7bcdd450530e23df2a14540ac7f4d37bb5b382e9a2656b58baf283132bf3d70fdf86e5bdb81d37cd18"
        hex"6a4c96cbd89f2e8bc327b75242e91c0120b151f7bf7ff9f22cbca88a863e3a04da4d90549d532b39a013245c3bfd11a5fc682a8879624e37941a224a"
        hex"e88db30a3039561c485c5775634025212a15aa3e4689bcc8a12dc74559d88511cee54b167704d9ad54e1f2455bb9df370f9bceb5d99b6f5fa9d08c3b"
        hex"9684579f31ab0227d52f2d63a598495da73551a57025b6511ae766f1d3de116632695d311bfce90af28da64edd9f3a8a8c57b66870377d45ba111914"
        hex"239ac94bab262e89b7ddb70ea890cfbd9943a0da9039b90460c5ddad6d426c6ba5d964773d5a24305f1b511b32b582b41312379633b61b039884b659"
        hex"cc4acfb0c6b477c7b55e137e711b3c22e4fee8afe81aa608f37367d851ce7cfb170c5bf2aaf321ab1940d9814af0db1d8680660beb5e4408df8180f9"
        hex"c2a68d03d4db613b97a2330c19749cb946ce0d23b2449676803792b081aab320f71f951619f66def8df8822829370c02adf9cf19f98c3487bfba9579"
        hex"1a050def33f89a2bdd78b429cc40f05fa91016002e7052150f28e0c8c3ad2207f1b91e486b3537fb6cba23b9230c1fe6ea05e8ff906c81103084e71e"
        hex"a355b3539c8c41be4be4a679da099d48417f5641bd60999fd359140685ebc976cfe45968bb4a82ca6c82e3d70c9f1e40b6569ee9f1c02e3b2f621f00"
        hex"40f644c2cd538343073468ebd633ced76d278dfbda3712c82a48097c5aa5850900ff072e66d6161ba80cc3fc819aa81c017edddafe621dee031fb5ba"
        hex"00592802929c38b4a6f6950402caf37b8cf2a9787f3deadcda6677e1e3aedaf5e878082962d90cac5a76d8fed0825bd32d43228b6d8dac7a4f4c7d8f"
        hex"808da2ebaa78800b6b6d68eb2204eccb4d56110266187e0caf9514bd544a2f84ca8322b3c76e580ebf8e8c638e444f56374ecda91e5c2d046c11ff0a"
        hex"70862325ca9774804e8bfa067865352263533f45ab1a64b400e2264d39bdfb6d94a534f167130e7489455c2256a6d337230006d039a6acb2e5fa3070"
        hex"42019991a90ae478024ddcc55995560d33091a3aaee0aa366d91cf766d8d388d7ebac319071515cfc949e7768926ca210867523279124edb4cd8f639"
        hex"371b7eaed558268c1652fb3304cc1739b2ddc80ae1a6773b2290733a4d898a0a5b5050a3629f92bcc2b8e8893313bbda8ce9992466dfb47c9b6b34fa"
        hex"4b2e940f0bf402dd1d4694ece4cc294a390163a595f82a1b90f0efc61ef87e1a51534fe463a4ed7bfb5a36f17801215c5702e0b5a2108e1a181e2f29"
        hex"12295cec8b055c0d9418e3fbf59df5f8f9e5f4f8ac80fa26352c6210ec9e205cf8def51d316fc0fdd2bbf18e128b2afec92dddc0a1cc576fbbfa8c0e"
        hex"5c3fe3e873f44af5a44a288c9fc08ab655744900f79a96cdc7f5a314cb579023e759cb41fe400968e5a81f0a6b24f2a2d2e2b93b639f59b393e0cd08"
        hex"07d2b31afa16338fd86cbeb68396c7036fff1dc80a16137932fbc612676c6e3f3d912115e19480eca39c2ad9b9652c1648bbbb852393abf00214f144"
        hex"7b1f345bfc4af62189b74005e82a307b578974bcc8f5bb24d0e9a329071af493529c5cf4bc8f421c340b3112a3c273912ba1954802f7575c2885052b"
        hex"75e60ffde0eedbf3539cc61fdc246daf8c685a052c7017b6c5431297b9cb3ee27e91fa4fac2bc97fe1bd480b26c086af0697ee361b2231e25eb3c7dd"
        hex"52298f846d28818062b38e1d837ec723b479cf109ec716858946dbc6ce45cb26bc611b87561f28e2787bffb3e0663d08f1713129a005b28b8a5d0112"
        hex"ed81961f99d6d109bedeefdfb109624fcb057d2308953ef54af8555b8ca9aef3b04f7d82f97d12038d0643382b01a2179c95241a24328abec3b18215"
        hex"33d5f26ff02074a262c0e2accd71a932d3e3bf58abf84b06aec76a46977403dc5e49bb610b9a78732b580dee86391c94c0d001b999a8f325c763d70f"
        hex"cab52ff3f3cd31829170a3ad0a1503f0ca7ee9716911d65612104d05e1b5b1876b2d6412fa87e702720b1abaf68b156ac9d2a4ba09e6017bef99c419"
        hex"5b96b1fd0023553a5b8b4d252ca4ce8077009b3b43aaa5cc49dc4ccf4449891bd67203799d083366999b135cf1f60b8ff67c1d07eafbf7b7ea09bb26"
        hex"7e68961040cb637d9b8defe54cf01d21a92282a7a38b34fd231d2f60d0534abd752c630fb3f1764b9fae546ece66dbfab4ceeb21ab5463d53ddcc1f2"
        hex"85eb84c581017920029b9dd23f661e0070dfa3e7f229209e77956243a330d96cc9fc40841c158f0ca21a41aaa4c700f60b9d1de06b80c8a16272f021"
        hex"297bb54f599164169755e72a50bd33ddb14abf1b8cc77acbde94c351e7257fe0aeca36928d1718d44a840e0aec45ced1dcdb056a8836fbaab513c12e"
        hex"7854a7a7792b9a0f033ecc93542fe72bf5b6c92f93b0e031ac815684de65c178a22859d94447bbecc120f1b0708f661779771c6c770d69368191f86c"
        hex"02bad29e957ff66ea61d82b05a110829c3753905d26527b0677ad86017e8d7c860dfeb4a9406de44e761671ab8a3f7f44c58132287227654a1a6f5e2"
        hex"498e6af3afb8cc4b65c5ffcb3ecf2b1021f26f5566cadb2b096542c27700da9872b9c5b970048f59b5be2dcc1cab499663aa976664c18a08e4171d75"
        hex"b9c686100a8a31738beaf4af6efebefdfc40e5a5ab8fe22a7297031ddfd55543824be504da5b24b9242c104d02320bc4f9565d28eacfb43ca1e9ce08"
        hex"6ee1033e5283f80b632595a8aeb00b29fd16d33c81e4cb31c823eb4ae63f070734a0c86026d78c1fd3827a8e1991ca0b624e3fe8a206ba57cfca9af4"
        hex"4bf3d31ca82e7e3ddb562d403d0e73363db46d675c1c85647edb57dcdba14285c257132879c0738575a7b6a74298fa386db7c3db41d9e0f63f0e956e"
        hex"ca4b07ed7bc233264035bbe83b37ead0ee242478295c010503115aa83a47a7a1a5c8598b0a16c7217bd4fbca22dbae3cf40d8d8c3d7d3d4ec7a7ae14"
        hex"39e911df1127f5bc3f5c8d210fa5156b084e583f41308950d5e96e52d901ae9b26492330b917e6fe3562a3178ee8a1dde51cec621b970971715d13a5"
        hex"1390a386b77929f10896a64ff1d6220e3ee3620532da7a63fa9966eb93d3b72a997c5ed634aa397f3487bd48409a08218004ac6a3c5a9473d6b960a1"
        hex"234f8a1b45081867dc5e67db7cac9539d8a571248b9e27387b1396ad9fb66d617feeecae5c36c9f5c76ee09ab6c06eccb192891d22826880d0475e75"
        hex"d64b3a94f854864c9d3991c48e03c3954814ebc11612f11d40647ecd858c434aa6814b0ec5295d52ae3e808039c65012f7a62d48782d7a1dea20a6d3"
        hex"1978ec0c60938ebef5691d95d2d8ec060d325a2ec6fb62654556a9097dbf6031e27d7a06a9906d5c91ceef2afdad0268d0859b45a6d80cd5d757a009"
        hex"cd37b9c63204c60974ab31cbf3e32126edd11ca10e9b59c66c807fcc9bb3c5268c5208be6961be3325eb227191bb0f7a1e3fe96dccbf669a18936e09"
        hex"7a3a77247dbd75aa8ac0dc47c69fbd06515655b0c8e7a1fa1f91c0c2cb6c6d9ff482a20d564d8143f1f593db77928b5c87cb984c9d3e69d7cd135485"
        hex"e3c616e2d695902f1a68533da10930bbe656303883059c786e328ba3dae8e887d490713263285506097878642ec7767ec7e776bfcae8445789c0df27"
        hex"fe9735b09f0dd00b9462a309934b3e6f6ccc2c0bca58aac65e4d96dbbab9638cd206a3a04c2481ba50be36091eca89ec38801b6ac4ac39a42ffd6379"
        hex"5143a536a2e6b62a19596792afb8951729f61e67a088df671920f0c1296e492f3d49fe347b2c63b2cbe0fc707614c00ae22a5eb6a0d42f0e5d02f0e2"
        hex"e5e81d31bbd1ef6d4d811c7f9d80d7a1ad5fc30530a288f2337d2c5469c88062fcd41cca3a7ba6161b39085835c837f83a1c2903d621c09c211c8070"
        hex"8196b70faec21db95b973effa38c7f99cd660ff1bbf5e00eeedbbc3f54b68fc46cbf486dcda91562f19215587741245302e745c2258cf5141e6cf274"
        hex"05ac388b061b432daf4f463178a05463e5589b3629c9fd222dd67c0b8da7182ce8576408f1f42389439ccf8143ce8b102ec69b2f910f43cdd36c6320"
        hex"c6434bdcc543850998ae16b9c34a0e589c17f84eae59462bf486b49ab560b61ea5c365a537374e6195ad43efe610ad00484ac81c3610622c6973795c"
        hex"5978db2ce1274511da5107d19b9f34efcbe768703acc23e5fb395f7d6096491bb41902248e946270872c0846b809e0eb083653eb0a7e283dfb061fd8"
        hex"49c0630a256f390a2a9124c73c526daec2d68db77e7b0f50c67684c86e441d452c09e5be971f942b75b87dbc5473190dfcd0c18817aafee6bd83068e"
        hex"8de1dae508e88822c5ce110e1b0de305b9d384a286a63be62d2e72be3904854e571a4098ff28efe1a5f3752642ad86bb25ce0e3a4b8bfb772fb6d0ac"
        hex"3234316fcf72dce162079d2af57cf425a6110918e737f3aa22e120a5a1927da1f93403197c2fa4364dda4d34c201db1bcb26d44e66591a1aa23681fb"
        hex"7f267224c9cc1ee997690e7e02a0771266a4962d3aff9fef75ceebc86b3f08935fd4292965dad84ad6c02aff68ff8f88100bc311640367e7af812934"
        hex"501ce5a36de55ce0faab9f450bbfb31add8580803e5e8d097ebebb4ebf58d95ec9a5f6d7f3e750daba36cf1dbff35b16ca62a23ce55282248598ec38"
        hex"6712ed6d06db2b0957f3b0f6cfe379f9c2e4b2bcd70387fb2e4b301b4df7dfed0af096f94c1e6924f4aa7c21012ec87bd64512986a2c9737a1f59210"
        hex"e20a282ec8c342e5d511af71e32f66d5473a1bd7e1070e08b48a1328faa83211aada0da0015aaf9c670f028f82e9fb3754a8ccab234fa53217cd0631"
        hex"461e221f285c573d5a3fdca8f5cef23b33991b418c47270861cfd8770a85e1f327955f093d21372746396460d08457ed604dc0fb237ad6bd953450e6"
        hex"2215c05f8f348d225b7c924d2e4fc93677c0ee9749ffbf05fafc65ef6a4ca41865325bdbbfa49e03edfcd197fbdfb2707b77d9e0ed6c89dd291ff858"
        hex"e57022a1b3bc39d1f88837304f85cbeacc92dffa3639a94193aca3ffc903b3bfb13d0d11b4b8172e79fcf6044e339750bc8bcd9e6efa686b7e70cee5"
        hex"0a2539ae4595f35310d2f822e8fd3e1c2a287428d3337c0ae0779981a7628a5e9f3040628d64b8ac3c930e543012a22bfd1eba190a7ab1a6036bf047"
        hex"2d8eb0579651b94f01fa7e21c835a867238f012850a6b24293b4f12423e767c6e99826d19141334c581c7ef40fb8b8725323f910cb2c831188b80bfe"
        hex"c35ea7b2809dba8250cf281e1c77173350b3c57b6a648403c5cbd05cbc334e7c73b04a12c80c4cfba6534e8782c89615f6c4efaf1151e11019b7b98a"
        hex"6bc77c6e67dfbc2b89178a1c86fbb9bc573dd17a298f0b72e5087c0ae905e3f38df96a73436f5da514758aa6603b0cf8e35e400acd5239a8f662c605"
        hex"8643185e5f8fcb4344802e69350be8077395cd8dda82aa4772b035a0cdb9340dbf30d5b4e232454ef08cda2676a9acb4403e733111bbdc6dba57ce08"
        hex"59bd3e28d9a9f39d8c81686f63c048404750f24b2e9169ec3347a45bcc32cfb85f928f24adf33c3d8b29227c49bdb943891fbb854c28ca561de4188b"
        hex"02ee964b17f18d255a941d0ac7544daec43507510b46611ab4de39e8f098f59ccb25d223eb7d41262e43c8d02f2ee4825648e5e5c362096322d1eeb2"
        hex"01e38b9cf1d796274fefab24381768fcf9f1d6986dc9b8aabb0e2c11b4044884185940fae15aad811a7fe8164ac2df6e705d596dcfb188653adde652"
        hex"8189239b7b563dc8c19dcc1279b6012ae7e064251330d77bdf243f8c9554be699b43220101cd32953dcfa65f417128190b4d71df27c4d61b801525ed"
        hex"077d76a7a5516a91e4be55ea363e299c7bf142091766852b07c614d3d2184030928e32b71fb5853e69df84fb66a61a324493ac0aa7bd24a33d06e722"
        hex"cd205660eacee5588ad6fb37f5102bd658657e06d5e3452a01f932f92de147353852b868a8ac58d157583903b772ef21da05aee4779ee02a72112743"
        hex"73af0d98f476190058b20a89d433a7ab45b7106d1704fd837c6f0116b5d20e97f46565489eb4ffdcb0f05924cbbface76c2bd51daa292bc407fd2825"
        hex"647e033fda3144bcbb2c58c30e8690c0dfef72b9cf38793ecde6776a50b864109f28418198f24acea49db027cbb545fee9bad5d4d4eb01fd80519c84"
        hex"8afd122035a65ee70a79be3ef3415d234b497df5f556191291c5e95682aa39412a638507ececbab5dea891a682d6a85cd0512933cf3c46de2a9c4c76"
        hex"6c224dc56347060dd9cd735b65d2230dd57b1493f6cd66e3749024933716c54222e2c46598528218f50301cf928446269b7d27604ddc70275b0d8d85"
        hex"952aaf35eb8250d5559cd1044a66a7b6d172a7a9962d20c68d8dfa7b217d3f14a6261af3a21c38f1f5fdb828645ccb38d7ef1da57d7e010da816556d"
        hex"d2fa2648a16be508edc3963f7642b523d7b891505ccfe56a5ceff890e83eaae59eb66d12d36da5da5460bbdc986a00284d33c05c3d6fffd8dd4df410"
        hex"e7d382934d5a2ac9a5aed3113c9646cbd125f214472dc93e63caf420de95e6319ce37d58d3acafd3e59e54e91de4f09648fdaf12480ad61ddb418b03"
        hex"d3fa4e3a010aa7667958a7fc563ba54b045ceda399d0f30dc02692fe68b49faffb3d538e5ac56067aa4023323266a56c18522fe873cbdc01821f0fc7"
        hex"6c4e8245ace2c24665c94bc28ef017654e6dcd53336c1189124e120cd83d99b6cc6f31d4d3054c6d8e79079b49550d6c60e019362c48fd40a1bf391c"
        hex"9498e54205d36cf6090f47c12e24dd1ee36b9b829099c382d26cf1320c763e1866d56f3f02e6e0765fe3c08d5055cfd47c34fc296d1ed8dfeb1ca0d3"
        hex"1262c412047730182cda80cae0122971255860e4fdeddade4e469d50abf65ffecede2812a2519e98f2a5736e34c6bcebebc89a52369bc8e369e601f8"
        hex"b3dda859dc8ab4286cc0d04f5ed0ce881306e1ebad23b71b7bbabfdec45c404b71d8fbb9699cc510deafc210651c47e4e7afb1c000c9ec46e4df43cc"
        hex"93859a02a7b64c896077651dfb65a436ce124592aeeef0fe9a6d0d370b3ad7004b5a8bbd7c55294cef78922d3b8f7479d29deaae5a06a6b260c4cd09"
        hex"1b0920ee8f42e07fabfb5cc0106eea245eb60143f1cc1119f1db2ba46276263952ee27f94798eb8ec33e7e2528c91a0c529304b3f43591f46d4d2d13"
        hex"e026ce8bb8a64b928ffa78d3200b272558f2152bb44ef793fea2ebf796ace04b4164792ae8fb8a4a0483e690e35c997ffa8e51134c1953a66f51b0fd"
        hex"84dd2ae8e02a44705dabc5e11531fed8ea365c912778511306861eb2edd17a595dab4ce18078968d3da82b2b326f12abd080d4dca35b742ef9c12cd9"
        hex"442c4b968e16fb93a21f1ec61b29ad7717181a194cdb3d57ebe3e500a97558746943dc0ad7c5d19f26679d19795d0bcd4c8badf82bc590adfa687001"
        hex"3d0b45d0c70f55db40a5a1d28bfe592b84c9a69d952fa13da8d62d790894240b851adfd7282baea622f1a54c071d1ef257904d3be308445c3323eeaa"
        hex"0bcf45005397fa03dbca4153d8bfe336461ec696d96771c19d51d460e64daa51171a1e2b33881f82a16987a25f7de1e086c637d7271c25ef4da48ce2"
        hex"bca07b38d1b8591e472f0c64eaf62b744c6db6fb2d39ff7662b7c64703debfe2eb267555f1ec420c4b31eef8a87086bd7abc025797d2f549fdc5fef6"
        hex"d647107c6ff4df1381564f0bdb5bd469f8d3d5287d9897c922492d4fcefb4b94865684a6f7843517c5fce926027dc02f8b139af579163d010a62bba9"
        hex"38fd7665b45f929ad242f09314a7f426aec1cee1c1b994757f706e6023692f4ed1d86cef0232cd8dc290e1f5f17b99226590ebf3ec179a1a3bbe51b4"
        hex"eae93c49504c418c34b6747c2a64db11a0769823b82d940a064e89a6577c7ab3e4f95cb8bc3712e753ed63ca13341a113b7ee90d810b1e45a84af5f3"
        hex"6475fe718fbcf96e8ec70ff0667411b23aca6e3063a7a62e71bfc6d1afdcbaf481f0738fae05d2bf6ffe4d4003033ebc554518f2c75d7b20e4e1e4d5"
        hex"f7c6950d888cb38c9543f275e693372d38127dcf2e6260fc45c0640ccc2fe398f3fd0adedb32821f4d0517a90e9eed2421f069ba8798f6bd4e4cfe1a"
        hex"b2f6f6d26f43631ea258ca68e96f94545b13771d5d7cb1013e68be30efb66b2ce01e53d7f6d31441192eaa9a0ef78135c31f88ddb6ee5ca2858119c1"
        hex"f60e411c0f7ba05f08dc498c814817c4c7e173d2b7a2afc79dbd4a3ff45b15a4e1ebcf15ebe1fa00a94ee9ec65534373061de8754abb73ae63e34b37"
        hex"726afe8f4b5b5c0ada6f64b9428f73136fb8b9af51a9e00bb5854c9098bc28972adf9274b190a30470420e3e19df40751f764b36b79a42ac4a839fce"
        hex"e57d8e9240c07b92076cf0104791e25ac9cd11c617be58f4db4014957dfd912b7910152eaffcb29ccfdc4429121fbe380a9fc8945ee9d39bed38c092"
        hex"b584b80c79a7adb18efb50f94fe3f81cf77104c05326f46a351798ffd55301f1fcc19111d8871b138aa99cf99f5c332543fd2935eaa17eaa355cc3f3"
        hex"21585b7a970081f8a0252ca41eb4e8cd9ca83b25a610eed1ebb13b80ff0137bc2c5b833a4938522500e6274b1f0b46768b2ec11841ab0bb3d57cb4f0"
        hex"baae1e6a7823ac879f746c1974b30e7e1d95bcb10cc4ea15b3a9a672725a2f95dc23978d401ce5d977172314210fb505179b6debf92e9e036b3edee8"
        hex"6ed76b875f8b741f4e93ef97df7e3a98ee0ad984c33e41417edec71e39e57819978f43e44616caae3a9fcf79c01f671ee45d78112cfcfc3a9d848227"
        hex"c208750a6893a2ebcaf023382f95bf560a3537b74ee835cb15b2ac4ca6c6c111ca99f00ce98fe3b6323fcab703931d1fe17d3699601c8741e3124d7d"
        hex"ddc2db2aa21220c8280de70228ea44a873b34702aa85e723b8db2232d5235d22de7fc61ed0fb3346b1ea90ba329fd9a7b1c8675e8e7652bc41a3cebd"
        hex"ca42c17dd91b4802e7015ae97a24e4e263aff5d1d8b0cb97c0f683d996e7393f3b1f8ed522b01f0314976bdb5dcdf9b5895ff7d5af31f68f64659a91"
        hex"ece3f47ed6f3e4771cc67718953fcc17a45a4a5220d4badedc92fd98d5129222e86bb7f70d5e917ed4b4b72b261d6ff4c5d01353640f35a97015108b"
        hex"10c4f331057701cdfe78752c092c5004f9aea860de3bcb7d7dbaffa1e0c799793645cb88d6d5eea2d3ad7cf655d3fc2281f61a12d00a210120a6bba1"
        hex"c836cb1ebc424f34b64be777faebfb171e7d161c466561c98f1fd7d66099b54a623bdb73884441a0404dd1e8e749d5420185990c723ffce72fb6b283"
        hex"87692be71c2ef34d845e7f5b00976d9c7bb76cc80e756009bf35eaf9ccc5313a28f74799c6ee1c52e032351c3f6b9b24c69c7efcf92c822baa3188ee"
        hex"b8eecde466b8d50ed8892ccac869b48a00c0b1038165e5ee111be91a5f36abc9f723970a3f8c20570de669d98093d9a0d8e557b0ffce4dbf105b992d"
        hex"892a2860e7c422fdbca6a540cde98f0c82f0fefd5558c4c62020fc79b4f9130d668199378bbf5142d80d64f6ee38dfac918ec9a51a4181b9a4579cb4"
        hex"d88f5b16f653aaeb3db7117294ed3767ae77cb77382cd55f79938ec8fcafcf0baa990724d7b5a08bd7a31c27076fc5ad9a42de0e7671b5945f61f651"
        hex"5865a17cc625120faa379ce4f0fea7a5ccbba069644a8a22892ac854bd04818b542048719c7b3407aab384c226467b6c76732d3473a8bba99259c9da"
        hex"b9a4de40c7c15d024ffbe0211677aa9075ccbcd5bcfc9f4e13955dd5d017aec7fb9331e3aaee314d875c1f0cc0c25b02023a1916050dcacdb94f98c5"
        hex"2233c99efb3e900fd85ece1297a37109119956caeb645c4c07a971d386f4c08e4491003012d027c598091796ee987509bacf476d72d694b36a2d488f"
        hex"d0cbc5557bc0435c7d44877defec4d1316b8fb2fc6fe736657ab745f492e18c0e80ac6fc2d86b3997d88330f10cf6f7809107d144fb0dc2a1fe489d5"
        hex"a4c03cbb2d1dbca859a24cbf2f35d21fd319aece39942800d529eb446edaa8e886545ad9e53e3cbfdd599657ef22f59c3d4406e38b4c880c3084042d"
        hex"edaea93375f5bfe42da5b0078025bb299237896f3187dde8f3b66e2c33ca68c81a1f1bc5702b480f236237d997af84535cc7fb09e5d72c37cc91b720"
        hex"4527e837767e5c9abfaf20d28c4a98ba5d4e50864c79ffabddf402c983c9ef2c20fad01614e5e66d5bb28707d52d2b70c5278efdd226241972e738ab"
        hex"ce35ca06cc095e0e78c7342be7fb6da8241fdf6cb2de0e15be6cb030293eef38540add1e3f38eeb2520a44892d3e74783b00c1fd1fb31c86287d5f58"
        hex"bae8154eaf73a229c3d9910a8b5456dfe0f3ec3529926a67fb5a21d296cb70b3544ba69cae8304068b4c8608381a234628ef8367e3484ad72f175c9d"
        hex"560cf6ccc4eaac0b68da1b01ef4c30e9b24547f7a3c7a9fe122116c675403fdc91d0d86846a901d68f471f02b89c0d170371a1c1fc498a86b71630cd"
        hex"84f504a51c94e79e531a397ef3e7d729a5c011141d5ca309e1a6bf61e61738c59a64517547ddf45d251164395db2f70d7c1c895c2451c5db7938f98e"
        hex"87904b76f2162994e2810f49a9ca8c208f787a0d63e2862caa0afe1bcbefc521cbb415964e9cd267e783ce1a81f3baa4a883021a198476373f3614e8"
        hex"59557116f536b40382597913ea165d034b95ba5967ce5212a4ef9185fe637a3a0a32d09701f829e546e8e6be794bb93e374a3a193d2d1d09b7bb222c"
        hex"8fbede767f474e76f197f20d19c51fa6d8b29919df6da11b82b69114f34ce7052bfe9af652ef80cb8f0726875dceca062877059bbc53ca0a49b9322e"
        hex"53275e46cac386974c41ff9ed4d2c1f0ea7e78d89e491a9e0e2e25338af25c23843ae4a9bd0f32c088235b7425c1677e3f1b0291385a936c8003bbb8"
        hex"c5e3f404fa7313ea56061a47b9a57021a2e51e5ad7b41a7a278045d789abb0f932841d1c05152cc0422e971030e341a76e8c44a79da761bef9eb9b85"
        hex"21380f4567714608f241608284a5a947ed17347248c6d29ad796512631ecb7d05c92703b151440209a76ffc30d77b588b333f863e2553633a508c699"
        hex"5880237bc2bf22c665947e020433a6d1ded78f5d584f3e932a3341a6cbcf7e8174857f19f36540664ece741107368b2c1ea802bcd5cde783c916d424"
        hex"992cdce08a0d006bcff44c989430fd2a128f9f8b80ce6630e74a2f9d6e71e5b7d8f3f411816b10a572ea93e48bc1d60f3f3e29223360b367dd07af0b"
        hex"f767f3d9c9dfd8d79a567a401476f10fb4841b18f0591c0cab41ff98074c1e52bbf4e1a75f3d96540c10684aabab6d76db94ac12adec1eb211fad27f"
        hex"73191290b62db2843bff89090452e4c193b1e28d5900e72e673745f53cd1a46c922b64a91f464f7992df0697e56c0e61a9042302123e0e0bf861fd2e"
        hex"104dbb154193a2fb475cf5e97d1535420e6b46186066d88a18df1d29fc162503bebeb13f2bc4cf25ed2b2f3afc555b348a78228de46df2526b7f531d"
        hex"33d53bac93802ad85db3980574180a2fa4ac02c4e1f921d7e6f6cb68950a3f1e8bec4fbd8d9c136b7ba45a1e7e30eef379b7b7e050c00625b5b35772"
        hex"7ba8180ead184e7ef2fe4a042dd542af0a44cb495dedac1d861a56389ba98ca8667e2a0d7e6e00f0487f428bc81bda9a7acf53a7acea2a24b1c87464"
        hex"616b8e6e57675c2f18ccf9bc764d5ce09869553acbececde12c89e3633e7b7e97b3929a39c7fc521ca7224675dd650958fa6609c48db051707846fd5"
        hex"05d3eb3a4cb4437e29d5d62bc7f0cffe1124921b9bc4753fb25ed7b1da2b99c13b5608d48fbcc8fd197c780eeb1f1cd506fc81fedc2eddf923ca5260"
        hex"c91274824523dc90f525de7b726817214026a6e87e4b790496b090aeaed83e80286149bdffa4754cd2b36d6be0817b2baf887d6112df6d957a380cd5"
        hex"1182663042bc6cff7661ca78f62f21ddfc3b091f125f51b614a0d026b54bb1bdf327cc5ebc0660c6e7f49c2e5a54f48f3709512cd411c8c7949a800b"
        hex"3560e127fc8b07f108bf553ec60c87a60ac8c23887722f0ebf8a572a84e0a6bf43ccdaefd34179ba59b4fa4d2bc2144894ff67de7542810acb61e45c"
        hex"ccaeb08cf8a6eac9bd912543ecc257981de0ebe1824901c1001ee51bcd5ae235f3467d5908b6639493f0a4f5e31eedde2f8af050564ba985db1bae12"
        hex"e37ed6c52d758e3519bf26988cb581e95764b7bad37d027fbb5fc26292cd240c50b2e66ef28ba53516633658645dc03f0a2ade52b7e2582b66de3481"
        hex"1fae472cfaf74ac939f6cb2c8e22b22294c99b168e9af2a1b8866f7c45548c260dabe826f086151c6b746145919ce23824ec18159c1defa2fc847fdb"
        hex"7b071b0e2aa37d124ece9bd0a8f3b3e4b000de2a7a0fda792a810c7494312dc3fc3c539a861d862d7f95c98510e70f0ce01c1da5dce71dc02bf35afd"
        hex"ad250760f93d4b95ddb15511e774e1653257f920f954bd795d28b2548742d09a3744ed18f3f18c64cd05640cd75315b5d3f182311b7c5e0bd74e4b3a"
        hex"0af0705c43f101c574c4cfea4caefe17642f73282477c516af158461f97e29c1ad5d6a0b85e2a0375e1c6fad743882164cffe5e067b25d47dcae5eee"
        hex"5427bbb9069fb56961bf51c0625fb7aa4887f62db85a0adb7461332347ff79d3e304638dfb4e1fc959b5c50a01d953f167a4112946885c5a45a2bb57"
        hex"844e584152349a32d5d77d865390619d7556424a522dd320a88919158b026ce92d62b37b13919c9efb6c2dc0e5fce2264889d9ed00a5cf16026e841c"
        hex"dabbd7668654b9dbe47f407ad29239910815530a0e5e35fddf43a41ea6a4d0f5b7161fc9c0b155fd606824bd074857e744483b96c979a4a674375a25"
        hex"5bb2ad0cccf9603bfe766cc2246c72da4fb24977ec6fd239ac3d48900bfb2626";

    // ZK verifying key (VkBlob) for the beacon light-client ROTATE circuit —
    // recursive 2-to-1 aggregation root over 8 committee shards + a step snark
    // (20 public inputs: 12 KZG accumulator limbs + current_commit, next_commit,
    // period, gloas_fork_slot, attested_slot, genesis_validators_root_hi,
    // genesis_validators_root_lo, fork_version). Base v1 (Blake2b transcript).
    // Hermez SRS (outer k=21, shard inners k=20). Source:
    //   acki-nacki-bridge/eth-light-client-prover/fixtures/rotate_vkblob/rotate_vk_blob.bin
    //
    // ⚠ SOUNDNESS: the opcode does a plain SHPLONK verify and does NOT pair the
    //   12 accumulator limbs against the SRS [s]·G2 unless the decider
    //   extension is present (tvm-sdk#284). That opcode co-deploys with this
    //   contract; `disableOwnerRotation()` is the intended flip once the
    //   committee is bootstrapped (see `scripts/ursus/flip_deposit_to_light_client.md`).
    //
    // To rotate: regenerate the fixture in acki-nacki-bridge on a big-RAM host
    //   (cd eth-light-client-prover &&
    //      EMIT_VKBLOB=1 cargo run --release --features aggregation --example rotate_tree_n8),
    // then run acki-nacki-bridge/scripts/embed_rotate_vk_blob.py <this file> and
    // refresh the tvm-sdk opcode fixtures
    //   (acki-nacki-bridge/scripts/sync_rotate_opcode_fixtures_to_tvm_sdk.sh).
    // Do NOT hand-edit the hex.
    //   sha256 77473a9431da007b47d5887bebb6ab906ab7d7b325acf4855112cdd27b3a2f6e
    bytes constant ROTATE_VK_BLOB =
        hex"564b424c4f4200000100000c000000007e0000007b226b223a32312c226e756d5f6164766963655f7065725f7068617365223a5b32315d2c226e756d"
        hex"5f6669786564223a312c226e756d5f6c6f6f6b75705f6164766963655f7065725f7068617365223a5b325d2c226c6f6f6b75705f62697473223a3230"
        hex"2c226e756d5f696e7374616e63655f636f6c756d6e73223a317d0a0c00000215000000001700000078d954a4152ede302e415658146c54f2100aa5cc"
        hex"7cf5347a457200b12e38de28d1331f3ae14f45dc9a79f4b9895f681a9c9daba02b61c0fa0bbf0166ae0c020edb47ad382a2b122e0753106a00b207ef"
        hex"2ccd301f7f29a6c4ba23649508df491d769cfaeb5883f2a2f9a0e9e6db736835e8e0bc8b3929959d297785fd1632f228f7729708653603842eb9fe4e"
        hex"c8326ce8cafea0e257c1be63568b918ae6ec361eb309b606de89e790a567641617daf13305f6a4bef3f779dd796169b08f8d402b8a1bebe283a8b1be"
        hex"67390514071840329780c648a5e4786a82276dd6d2a4571e6f11c6b2f316934ef3256879596acfb6353e475a6c02542bc1bd1a995a3ef50326b34cb7"
        hex"fb7847514c0159c52427b2c8b1f6b970b9f64c621cb6dd586c8316124c48151793217acf2524d92294234cef1033480573fa386bd66a9762c5cba824"
        hex"2953ec8d4118993075d1e6d018eb4248ce8846c907969b74467ca35b631ddc1bfaf77a601065506622233e8b39a91bb705a336290eb113991fcb25e5"
        hex"9fdad020b289b4858ec16e62b8fbfcbd02f4c0acd841121a8a748dc20745101aab84790fee310d124411f4382567c75671d0c4c65fb3a6493b789372"
        hex"8733269bf70291271897f4ed9dbff56cd445050ca1aefe35d0e97a52bc766ad543dc216cd6f600242c57bf13f6e8990d7d2feb6122025542272870a9"
        hex"44a98f31b278708c70b3df06c03fb7bd7649b0084e79841af815f5a6a9f01da9a5bae5bb0a9027aad3466b161358f76cebd12005acec9549d1b0a423"
        hex"dda279708255549ea0c7895eb6958022ea4b848fa295beb8dfd5b71a417009791e408a3a4e95ca1c15f8435a7c36e50fdffabbd185cbc64d6fdcebd4"
        hex"1a26533b4ddd228932967f0ea4bf23ad25ef972d2ca5ca87408ebe9dc9088ec0337d970ee9aaae652bfa1aa58753b67b4bb83a0a27bde83acb408f2f"
        hex"1c0dcbc50f7a24930013a10cc12dbf739ab1cba507ccb8193082bcd668533b1d5cccae1a09021625392aa964add4d119ce61615d73d2cf23f58a8c64"
        hex"a8aa482b198b5bf4a4a54dc97c667b1b3156cefde1f1bd71aaa2c120b840885a9e2d5ae17beb5cf2fb2caca0c585b4551f5cc386dc28afdf1bbc3013"
        hex"a24e528a47b01649e0f101d8b9d81ad10f3edf9a6d3fdafdaa3a20ab199715193896769d75197e77160adfb7fe9114ba2612ccd7206603b1716ae65a"
        hex"bb7a530c95930c7c861dbb9727f6677784637d1bf82ec64fb59adc428d40d0d1c343890aa74e4b33f7a21994257764a24c1043c11fb2631be148db4a"
        hex"688968d17f1cc3004e0f84f20ba6489cc29fc0992527525b3cead62c40b513a53db6afb7ef397e040858dbe604b7e793e45232d9ea343f6878da81f8"
        hex"b640db7d0f7e4efa839b8c28a3361e832446893194092a67581a96d84bdc0dcbeb06aa1faa52eb394848812fa773f42774dce5d6ff18a50ce23d41f6"
        hex"b8442303be96124186ed8bb6487e2001a36a88e37a94e97a701143218b14fb62dbf1542d942a01e6b095d2d996c66c1e07219791bda08126680de6d2"
        hex"a93502863b41597b544ecb05b9f2d20a68704a2704f3d0d5e6a44ef83181508dfcb89d13ae9c5044301cd02850bbb87fbdf0642c14f58647515f55fd"
        hex"76ff7b043512102c0129be3c81bb6a0298f143b945304307d678fb337539cbaeb50c57010cc743f1663481f60e141667a7c6b6c811630a1580024c8d"
        hex"f5dbdbcbb38e9d96e790fbfab575bf9f23fa40286e94189294d64e2524ef8ea6ff14c2f5eb877ba878d873754c183e0547d8ee5c5a0b1a4bcba80825"
        hex"008d6382738a1b9de8584260319530970dc0ba65bdf368f99f1bc5d79eca7828ea8ed984c69a4be37020bc5b086fb379e285c43e494bc20846e505f5"
        hex"ec4fcb1fe00540ff90adb4359879a32f17b1d3d99d9a6f3a376e9dbf0b8ac8f717f957090009e7402e5bf97427b7e73791d54eb7330230e029d2fa13"
        hex"c2b3296c38ba822c91b5b90be64637610ed2ce83f6943f2fd5ccb20cecd7f5ccae95828d1ea5d42bbe09998351190223f98d20ac42c9bdb6264812f4"
        hex"88341c635bc3815446ddc529039c568bfe392fc78b0bb67e6448b9ba419095a0807d8f66a38b67ce1c84d107e0844f090a5956324f53498ccddd4ca5"
        hex"75b4ff21f90210c93f4a79aeec953a082009df26dd247057392523b8eb82d59c8e6b47c2a562e03347eb4dddd4ce2e146e243e5f655b2df07c15a209"
        hex"bb48141b8c030e3dd1ae79691f80cd8a34e88028658ddfc8889ad660a2dad5edbe876371ebd667573bf3acf33044a9b597a2b11e28241d5b45b1f37e"
        hex"046e1442012e8b5e3fad1f13e89939cb18863373c71f171d2ed959f5d126135d7fbbdfc990dd1afee6321dbc67113997d4c6c066178473202feb6ed1"
        hex"a90a2e4f2a6235ceef54d716bc06bd96625a733a2aa41e61ae036f1228565328736a2a6ffd25c850f529719797045f51c895b7244d6e7026e0f02e0a"
        hex"b129b1b6676b775f03203fb456e50563f0cc4c1d0a2ba44c2f2877a3c998b516cf1457bd30e0f1265c8bd0fa80a458f2862db0b2261d95f3842c41ef"
        hex"35331e25f0dc429cc575e587dfd58f66b68dd1064763f502bfe5820b647132e9db6c0825b4f9599ce5829b06ba75e0adb8f4b3a0b659d20c5bfae1bf"
        hex"1f6c1fbc40fae62de0355c60bbae1a291774a7f0cad116cd135f9cc8456f738d014f2ed52d13da187795dcc0d8149810464b4d6d39da7092831dd70d"
        hex"dda9b60b18fab5e70c0fed0dc4b5464ff8920b69758e7480d6b2a71122a0f02a7bb520e7ce00472f5943c71e4526c8deb7e80c0acf28c47f2935adab"
        hex"99225e98a1818cef4b4bc599058ca008c517bff698c47b1105d66cdb08a40f7835a324e6142156f536eb8773268f32266dd630a2c0dec9433a3d27b5"
        hex"87929c51957b80036d179eee9083e4fae056121f69f586012999683e2f7164014b20ef8e9a6b0f169421bbc203687ac8ccd43501ab65b77ecfd68aac"
        hex"f0062562160711ec5d029abe9926932ee391643605301e1ce72c3bb0a0e2defd0303e082db88d581d4aeb37fe64d019977e5e619428939038f85a15e"
        hex"f32f9709e0bd484245cff912287d7c44c7f1dfe082209a1fe8ab8b0f35baa27d036062ff5cb3d98fa653772d79745450344a471d6a42d7a223efd00d"
        hex"0177a3d29cceb4c694cd9d36816cd0bfaad0037dfc344f203d13877b26cff40a53ae19cf3fc0779f6a57675cbc543a395c0c17798ad0aa6757b6ec3b"
        hex"2a7bcb01b8331077ab9adf8c58c5d358f257a8a8c476394902d116e136dc3a028e05e20d0c7939325c6d43f698ae6b44f3b1ab5bbcddb3993d66fd1e"
        hex"0d048b4316aa801fda12c22bf0e6dc14598b8d17e923e9f937c293a537965ef8f8abf46fe39ac218e8d719cadfdabb078a94de48958228d31b3d8516"
        hex"91233e25e2b277e3b67a512b6ebb70bea1fbac99532e30541a8ea3cda423562871a162566647af92f342b107ee7cdf22526b9fb68b2fa5f1b5454e15"
        hex"e686ccbd1ea704fe8db00e2fd65c2b1b57b68b632c744074965828a28d43a71ec1244cb14c2adda60ecdef2f01090a03c080e55049f3c202767f05ba"
        hex"98a844219f7b11c313cdaa6b97b812d69f2e870eaba0ad45e99d904f2ff76f3a9447e69a35e8aa0fc8c911cce2eb5b9e4a120105710e5ad0862e128a"
        hex"a3c86588e8d87249bae0686dd5e7a1297d2456fba016f32af3be194a8a6a1be78fda17e9dfdf98bd20b37e4ff6e0b0d1a66fd9ff54f9c91d706627f4"
        hex"952e0c42739989abd573d048323d5e3986394df4ca0a1503d40d02025ad5db2c45273d6468a596be69779994560cfb92b3e3190a80390aaa864fc221"
        hex"e17d40eb0f5fb4241dbf997ecd6054147fb87a4dadb491b80bff1856d02bbc0bec331297d0fdc302de3afd30c485bbd34237579fb6819904b4ef3c9c"
        hex"511c41022a5f090e727d3056682890a3a6c0305a7e7f6cb354a8822967b70444a231ee038fe821ca3e8b33e281628fe3ff0468c24939814c98398cde"
        hex"22f006a9fbdbb029c583d43367a6a9a7e705a3595c220807ddbf85d2bb29b88c29af407331b6da2b4d21660c5bd49227b084ec60d399f4a7be3eb70f"
        hex"eaea48635008b62fa3c05413bd31fa2f22e75e8bf08b1636ed5cbb46880aebdbf2e6db7c6e7aa876ae8bbd00403d04358aaa9d195fab9dd2998af763"
        hex"48dfe28e77eba337337ea30b0331832d19ef34fe0c4d7a642b48214a50f3ce80b317ad6b1a3e4216c5a5ec3c7599e02120858b2baa53c135f2725a2d"
        hex"b1aeea6000568cda82a1ccba01ec5e03a46ea2125c29fe5ad32fa6b3cc205e6e6757a44ee7d4c209433140508c2fbd704d0d0e2e";
}
