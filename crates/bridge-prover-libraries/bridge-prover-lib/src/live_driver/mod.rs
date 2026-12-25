//! Live driver — reusable AN-side orchestration for Circuits 1A / 1B / 2 +
//! BK-set rotations.
//!
//! This module extracts the "poll GQL → build private witness → run the halo2
//! prover" loop that used to live inlined in `bridge-prover-daemon`'s
//! `main.rs`. The extraction lets:
//!
//! * our own daemon shrink `main.rs` to a thin harness (CLI + IPC + disk
//!   persistence), and
//! * external consumers (`crates/bridge-relayer-daemon` — Sergey's ETH-side
//!   relayer) reuse the same orchestration by adding a single dep on
//!   `bridge-prover-lib` and calling [`LiveProverDriver::poll_next_bundle`] +
//!   [`LiveProverDriver::poll_next_bk_update`].
//!
//! ## Design notes
//!
//! * **No persistence.** The driver holds `BridgeState` + `ProverBkSet` in
//!   memory only. The caller calls [`snapshot_state`](LiveProverDriver::snapshot_state)
//!   + [`snapshot_prover_bk_set`](LiveProverDriver::snapshot_prover_bk_set)
//!   after every ack and saves them itself. Our daemon uses `./state/*.json`;
//!   Sergey's uses whatever fits his layout.
//! * **No sleeps.** Both poll methods are non-blocking and return a variant
//!   even when there is nothing new (e.g. [`LiveBundleEvent::Nothing`]). The
//!   caller owns the poll interval and backoff.
//! * **No `Fr` in the public payloads.** [`BundleProofArtifacts`] and
//!   [`BkUpdateProofArtifacts`] carry only `[u8; 32]` (canonical
//!   `fr.to_repr()` bytes) so consumers do not transitively pull the halo2
//!   field type. Our IPC verifier and Sergey's `AnBlockData` both convert
//!   with a trivial `From` impl on their side.
//! * **Idempotent acks.** [`LiveProverDriver::ack_bundle`],
//!   [`LiveProverDriver::ack_bk_update`] and [`LiveProverDriver::ack_bk_delta`]
//!   compare `block_seq_no` to the in-memory cursor and no-op if the state is
//!   already past. This means the caller can re-ack after a crash-restart
//!   without corrupting state.
//! * **Rotations already on chain are not proved.** Given the height of the
//!   last rotation the contract applied, the rotation polls hand back a
//!   rotation at or below it as a [`BkUpdateDelta`] checked against its block's
//!   leaves, without a proof.
//! * **Pending rotations no longer block bundles.** On-chain
//!   `applyBkSetUpdate(N)` may land before `verifyBlock` covers N.
//!   The relayer acks this driver only once the next bundle
//!   target is above N, so the outgoing set stays available for
//!   `seqNo <= N`. [`LiveProverDriver::poll_next_bundle`] still
//!   reports `blocked_by_pending_bk_update` when a rotation sits at or
//!   below the next target, but it keeps proving the bundle.
//!
//! This module's public API *is* the two-daemon integration contract
//! (`poll_next_bundle` / `ack_bundle` and their bk-update siblings)
//! (archived after the integration landed on 2026-07-30).
//!
//! ## Downstream-consumer contract (Sergey's `bridge-relayer-daemon`)
//!
//! External consumers wire the driver into their own poll loop by:
//!
//! 1. building a [`bridge_gql_fetcher::gql_client::GqlClient`] pointed at an AN node,
//! 2. constructing a [`KeyManager`] and calling `ensure_primary_keys` /
//!    `ensure_fallback_keys` / `ensure_layer_keys` once at startup,
//! 3. loading or bootstrapping a [`BridgeState`] + [`ProverBkSet`] from
//!    their own persistence layer,
//! 4. building the initial BK-set map from GraphQL with
//!    [`crate::bk_set_history::build_bk_set_with_retry`], at the height
//!    [`crate::bk_set_history::bk_target`] or
//!    [`crate::bk_set_history::seed_target`] picks, and
//! 5. constructing [`LiveProverDriver`] with a [`LiveProverConfig`] whose
//!    [`SeedPolicy`] matches the desired bootstrap mode.
//!
//! From there they call [`LiveProverDriver::poll_next_bundle`] +
//! [`LiveProverDriver::poll_next_bk_update`] on a tick, submit the
//! resulting artifacts to their downstream contract via `alloy` (or
//! whatever transport), then invoke [`LiveProverDriver::ack_bundle`] /
//! [`LiveProverDriver::ack_bk_update`] on success. On error they call
//! neither `ack_*` and re-poll on the next tick — the driver's cursors
//! are unchanged so the same artifact is re-emitted for retry.
//!
//! ### halo2 transitive dependency note
//!
//! Depending on `bridge-prover-lib` pulls in the halo2 proving stack
//! (halo2-base, halo2-ecc, gosh forks). Consumers do not need to know
//! anything about halo2 — the public payloads
//! ([`BundleProofArtifacts`], [`BkUpdateProofArtifacts`]) carry only
//! `[u8; 32]` and `Vec<u8>` fields. But their `Cargo.lock` will still
//! contain halo2 crates, which affects link-time (multi-gigabyte
//! debug builds) and release-build size. This is inherent — the driver
//! runs the proving pipeline in-process.

use std::collections::HashMap;

use anyhow::Context;
use halo2_base::halo2_proofs::halo2curves::bn256::Fr;
use halo2_base::halo2_proofs::halo2curves::group::ff::PrimeField;
use thiserror::Error;
use tracing::{error, info, warn};

use bridge_gql_fetcher::attestation_fetcher::AttestationEvidence;
use crate::bootstrap::BootstrapSeed;
use crate::bridge_state::{BridgeState, MAX_LAYERS};
use bridge_gql_fetcher::gql_client::GqlClient;
use crate::keys::KeyManager;
use crate::prover::{check_bk_set_size, WitnessError, MAX_BK_SET_SIZE};
use bridge_poseidon as poseidon;
use crate::prover_bk_set::ProverBkSet;
use crate::transcript::TranscriptKind;

mod bk_update;
mod bundle;
pub mod thinning;

pub use thinning::find_next_thinned_key_block;

pub use crate::bootstrap::SeedBk;

/// History window `W` — pulled from the vendored `poseidon_dense` constant so
/// the driver and its callers always agree without depending on any node
/// crate.
pub const HISTORY_WINDOW_SIZE: u64 =
    crate::poseidon_dense::HISTORY_PROOF_WINDOW_SIZE as u64;

/// Safety cap on how many rotations
/// [`LiveProverDriver::poll_next_bk_update`] will surface between two
/// consecutive [`LiveProverDriver::poll_next_bundle`] calls without a
/// [`LiveProverDriver::ack_bk_update`]. Prevents accidental infinite drains
/// if a caller polls without ever acking — the driver still emits at most
/// this many artifacts back-to-back, so a broken consumer can't spin the
/// prover indefinitely.
pub const DEFAULT_MAX_BK_UPDATES_PER_ITER: usize = 8;

/// Structured error surface for [`LiveProverDriver`] public methods.
///
/// The driver's internals still use `anyhow::Result` for ergonomics (many
/// `?`-chained fallible calls into GQL / halo2), but the public boundary
/// coerces those into this enum so consumers (Sergey's `bridge-relayer-daemon`
/// and our own `bridge-prover-daemon`) can pattern-match on failure kind
/// without depending on `anyhow` in their public signatures.
///
/// The `#[from] anyhow::Error` inner value preserves the original error chain
/// so `tracing::error!("{:?}", err)` still surfaces full context. Consumers
/// only need to peek at the variant to decide policy (retry vs. bail vs.
/// operator alert).
///
/// The blanket `impl<E: Error+Send+Sync+'static> From<E> for anyhow::Error`
/// in the `anyhow` crate means the daemon can keep using `?` at call sites
/// that return `anyhow::Result` — [`DriverError`] threads through unchanged.
#[derive(Error, Debug)]
pub enum DriverError {
    /// Transient GraphQL / HTTP failure. Safe to retry on the next poll.
    ///
    /// Examples: node briefly unreachable, GQL 5xx, timeout on
    /// `query_latest_blocks`.
    #[error("transient GQL failure: {0}")]
    GqlTransient(#[source] anyhow::Error),

    /// GraphQL schema mismatch or an unexpected field shape. Not
    /// retryable — signals a node/library version drift.
    #[error("GQL schema mismatch: {0}")]
    GqlSchema(#[source] anyhow::Error),

    /// halo2 proof generation failed for the target seqno. Typically fatal:
    /// re-running the same witness will fail the same way. Callers should
    /// alert and stop the pipeline pending operator intervention.
    #[error("proof generation failed at seq_no {seq_no}: {source}")]
    ProofGen {
        seq_no: u64,
        #[source]
        source: anyhow::Error,
    },

    /// The driver's BK set is larger than Circuits 1A/1B take, so nothing this
    /// set signs can be proven: neither a bundle nor the rotation at `seq_no`
    /// that would shrink it. Found before a proving key is loaded.
    /// Proving again cannot help; the driver leaves this state only by taking
    /// a rotation the contract already has, if no bundle boundary lies between
    /// the cursor and that rotation.
    #[error(
        "BK set of {size} keys does not fit Circuits 1A/1B (at most {max}): the block at seq_no \
         {seq_no} cannot be proven"
    )]
    BkSetTooLarge { seq_no: u64, size: usize, max: usize },

    /// Driver's in-memory state disagrees with what the chain reports (e.g.
    /// BK-set commitment mismatch, L2 sibling ≠ current commitment).
    /// Non-retryable — an operator must reconcile.
    #[error("driver state inconsistent with chain: {0}")]
    StateInconsistent(#[source] anyhow::Error),

    /// The driver's set does not hash to leaf `[2]` of the rotation block at
    /// `seq_no`, the set that signs it: the driver follows another BK-set
    /// history than the chain GraphQL serves. Non-retryable — the same set
    /// meets the same block again.
    #[error(
        "BK set out of sync with the chain at rotation {seq_no}: leaf [2] of its block is {}, the \
         prover's set hashes to {}",
        hex::encode(expected),
        hex::encode(actual)
    )]
    BkSetOutOfSync {
        seq_no: u64,
        /// Leaf `[2]` of the rotation block.
        expected: [u8; 32],
        /// Commitment of the driver's set.
        actual: [u8; 32],
    },

    /// `ack_bk_update` refused because the next key block at
    /// `cursor + stride` still lies at or below the rotation's
    /// `block_seq_no` — under the `_expectedBkSetFor` rule
    /// that key block is still OLD-signed. Rotating `prover_bk_set` +
    /// `bk_set_commitment_fr` to NEW now would discard the OLD pubkey
    /// table Circuit 1 witness gen needs for that bundle.
    ///
    /// **Retryable**: caller should keep polling bundles until
    /// `cursor + stride > rotation_seqno`, then re-ack the same
    /// artifacts (idempotent).
    #[error(
        "ack_bk_update too early: cursor {cursor} + stride ≤ rotation {rotation_seqno} \
         (bundle the next OLD-signed key block first, then re-ack)"
    )]
    AckTooEarly {
        cursor: u64,
        rotation_seqno: u64,
    },

    /// Bootstrap-phase signal: driver is still waiting for chain head to
    /// catch up to the seed height. Not an error in the usual sense; both
    /// poll methods return this via [`LiveBundleEvent::Bootstrapping`] /
    /// [`LiveBkUpdateEvent::Bootstrapping`] rather than as `Err`, so this
    /// variant is reserved for edge cases where the bootstrap machinery
    /// itself fails.
    #[error("bootstrap failure (seed={seed_seqno}, head={chain_head_seqno}): {source}")]
    Bootstrapping {
        seed_seqno: u64,
        chain_head_seqno: u64,
        #[source]
        source: anyhow::Error,
    },

    /// Anything not classifiable into the above buckets. Uses `{0:#}` so the
    /// full anyhow context chain (all `.with_context(..)` frames) is included
    /// in the Display output, not just the top-level message.
    #[error("driver error: {0:#}")]
    Other(#[source] anyhow::Error),
}

impl DriverError {
    /// Site-specific constructor for transient GQL / HTTP errors. Prefer
    /// this over `other` at sites where the underlying call is a network
    /// round-trip to the AN node (`GqlClient::query_*`) so that consumers
    /// can implement retry policy without inspecting the error message.
    pub(crate) fn gql_transient(err: impl Into<anyhow::Error>) -> Self {
        DriverError::GqlTransient(err.into())
    }

    /// Site-specific constructor for GQL schema mismatches / unexpected
    /// field shapes. Not retryable — indicates the AN node's GraphQL
    /// schema drifted from what `bridge-gql-fetcher` expects.
    pub(crate) fn gql_schema(err: impl Into<anyhow::Error>) -> Self {
        DriverError::GqlSchema(err.into())
    }

    /// Site-specific constructor for halo2 proof-generation failures at a
    /// known target `seq_no`. Callers should alert and halt the pipeline;
    /// re-running the same witness will fail the same way.
    pub(crate) fn proof_gen(seq_no: u64, err: impl Into<anyhow::Error>) -> Self {
        DriverError::ProofGen { seq_no, source: err.into() }
    }

    /// Classify a refused Circuit 1A/1B witness of the block at `seq_no`.
    pub(crate) fn witness(seq_no: u64, err: WitnessError) -> Self {
        match err {
            WitnessError::BkSetTooLarge { size, max } => {
                DriverError::BkSetTooLarge { seq_no, size, max }
            }
            WitnessError::SignersNotInBkSet { .. } => DriverError::proof_gen(seq_no, err),
        }
    }

    /// Site-specific constructor for state-inconsistency errors (BK-set
    /// commitment mismatches, L2 sibling ≠ current commitment, etc.).
    pub(crate) fn state_inconsistent(err: impl Into<anyhow::Error>) -> Self {
        DriverError::StateInconsistent(err.into())
    }
}

/// Blanket lift so internal `anyhow::Result` helpers can be `?`-chained into
/// `DriverResult`. Sites that know their semantic kind should classify
/// explicitly via [`DriverError::gql_transient`] / [`DriverError::proof_gen`]
/// / [`DriverError::state_inconsistent`]; sites that don't fall back to
/// [`DriverError::Other`] which is the safest default (surfaces the full
/// anyhow context chain to the operator without misclassifying).
impl From<anyhow::Error> for DriverError {
    fn from(err: anyhow::Error) -> Self {
        DriverError::Other(err)
    }
}

/// Convenience alias.
pub type DriverResult<T> = Result<T, DriverError>;

/// Configuration surface for [`LiveProverDriver`]. No filesystem paths, no
/// CLI knobs, no verifier timeouts — those all live with the caller.
#[derive(Debug, Clone)]
pub struct LiveProverConfig {
    /// Anchor-level mode. See [`crate::AnchorMode`]. The struct default is
    /// [`crate::AnchorMode::L1`] (local/CI); shellnet sets
    /// [`crate::AnchorMode::L2`] via `BRIDGE_ANCHOR_LEVEL=2`, the
    /// supercritical W²-stride schedule described in
    /// `docs/l2_anchoring_proposal.md`.
    ///
    /// Fully wired: every stride-dependent call site — `SeedPolicy::Explicit`
    /// alignment check, [`crate::live_driver::thinning::find_next_bundle_boundary`],
    /// `advance_bootstrap`, and `next_target_seqno_upper_bound` — routes
    /// through [`LiveProverConfig::bundle_stride`], which delegates to
    /// [`crate::AnchorMode::stride`]. Flipping the mode is a single-source
    /// change; W and P themselves are compile-time constants
    /// ([`crate::poseidon_dense::HISTORY_PROOF_WINDOW_SIZE`],
    /// [`crate::THINNING_FACTOR_P`]) and never live on the cfg.
    pub anchor_mode: crate::AnchorMode,
    /// Safety cap; see [`DEFAULT_MAX_BK_UPDATES_PER_ITER`].
    pub max_bk_updates_per_iter: usize,
    /// How the driver picks the bootstrap seed. See [`SeedPolicy`].
    pub seed_policy: SeedPolicy,
    /// Fiat–Shamir transcript flavour for every proof this driver produces
    /// ([`crate::prover::generate_primary_proof_with_transcript`] +
    /// [`crate::layer_prover::generate_layer_proof_with_transcript`]).
    ///
    /// * [`TranscriptKind::Blake2b`] (default) — AN-side verifier flavour;
    ///   accepted by the AN VM's `ZKHALO2VERIFYWITHVK` opcode and by our
    ///   `bridge-prover-daemon` verifier.
    /// * [`TranscriptKind::Poseidon`] — ETH-side aggregator flavour; the
    ///   raw proof bytes are consumable by `snark-verifier-sdk`'s
    ///   `AggregationCircuit` (see `crates/bridge-evm-aggregator`).
    ///
    /// One driver produces exactly one flavour per `poll_next_*` call —
    /// callers wanting both must instantiate two drivers or repoll with a
    /// mutated config. The output flavour is echoed on
    /// [`BundleProofArtifacts::transcript_kind`] /
    /// [`BkUpdateProofArtifacts::transcript_kind`] so downstream consumers
    /// know which verifier / aggregator path to route to.
    pub transcript: TranscriptKind,
    /// BK fields to seed the state with, taken from the contract. Used only
    /// when the driver seeds an uninitialized state:
    ///
    /// * `SeedPolicy::Explicit(0)` stamps this commitment and rotation cursor
    ///   at genesis;
    /// * any other seed takes only the layer windows and height from the seed
    ///   block, and these BK fields instead of the seed block's leaf and the
    ///   last rotation GraphQL reports at the seed.
    ///
    /// The commitment must be that of the [`ProverBkSet`] the driver is built
    /// with. `None` keeps the seed-block checks of
    /// [`crate::bootstrap::fetch_from_node_verified`].
    pub seed_bk: Option<SeedBk>,
}

impl Default for LiveProverConfig {
    fn default() -> Self {
        Self {
            anchor_mode: crate::AnchorMode::L1,
            max_bk_updates_per_iter: DEFAULT_MAX_BK_UPDATES_PER_ITER,
            seed_policy: SeedPolicy::Resume,
            transcript: TranscriptKind::Blake2b,
            seed_bk: None,
        }
    }
}

impl LiveProverConfig {
    /// Bundle stride in seq_nos for this cfg's anchor mode. Sole source of
    /// truth for every stride-dependent call site inside the driver.
    ///
    /// Delegates to [`crate::AnchorMode::stride`], which reads from the
    /// top-level constants ([`crate::BUNDLE_STRIDE_L1`],
    /// [`crate::BUNDLE_STRIDE_L2`]). W and P are compile-time constants and
    /// never live on the cfg — this method is a thin re-exposure for
    /// call-site ergonomics.
    pub fn bundle_stride(&self) -> u64 {
        self.anchor_mode.stride()
    }
}

/// Bootstrap strategy.
///
/// The driver applies the seed exactly once, when the wrapped
/// [`BridgeState`] is not yet `initialized`. On a warm start (state loaded
/// from disk) the policy is ignored and the driver transitions straight to
/// steady state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedPolicy {
    /// Pin a specific seqno. MUST be divisible by the configured
    /// [`crate::AnchorMode`]'s bundle stride (`W * P` under L1, `W²` under
    /// L2 — see [`crate::AnchorMode::stride`]). `0` is the network's genesis
    /// (a bridge deployed with `genesisLastSeenBlockSeqNo = 0` and a zero
    /// anchor): nothing is fetched and the first bundle is the first L2
    /// boundary, so it needs L2 anchoring.
    ///
    /// Used by manual / reproducible starts (our daemon's
    /// `BRIDGE_BOOTSTRAP_SEQNO=N`).
    Explicit(u64),
    /// Auto-select: on first poll, snap to the next stride-aligned seqno
    /// strictly past the current chain head. Stride = `W * P` under L1
    /// or `W²` under L2 — see [`crate::AnchorMode::stride`].
    ///
    /// Used for automatic starts on a long-running chain (our daemon's
    /// default when no explicit seed; Sergey's daemon on a fresh shellnet).
    Auto,
    /// No bootstrap phase. Assume [`BridgeState`] is already initialized;
    /// the driver jumps straight to steady state. Used on any restart with
    /// persisted state on disk.
    Resume,
}

/// Result of a [`LiveProverDriver::poll_next_bundle`] call.
#[derive(Debug, Clone)]
pub enum LiveBundleEvent {
    /// Driver is still waiting for the chain to reach the bootstrap seed
    /// height. The caller should sleep + retry.
    Bootstrapping { seed_seqno: u64, chain_head_seqno: u64 },
    /// No new thinned key block is available (yet). Not an error.
    Nothing {
        /// Next thinned-key-block seqno the driver is aiming for.
        next_target_seqno: u64,
        /// Best-effort snapshot of the chain head at the time of this poll.
        chain_head_seqno: u64,
        /// `true` when the driver detected an un-drained bk-set rotation
        /// whose block-height is `<= next_target_seqno`. Callers polling
        /// bundles + bk-updates through independent trait impls (e.g.
        /// Sergey's `BlockSource` + `BkUpdateSource`) can use this bit to
        /// know that the bundle lane is blocked and the rotation lane needs
        /// draining first.
        blocked_by_pending_bk_update: bool,
    },
    /// A fully proven Circuit 1A/1B + Circuit 2 bundle ready for on-chain
    /// submission. The caller MUST call
    /// [`LiveProverDriver::ack_bundle`] once the bundle has been
    /// successfully verified downstream.
    Bundle(BundleProofArtifacts),
}

/// Result of a [`LiveProverDriver::poll_next_bk_update`] call.
#[derive(Debug, Clone)]
pub enum LiveBkUpdateEvent {
    /// Driver is still bootstrapping (same semantics as
    /// [`LiveBundleEvent::Bootstrapping`]).
    Bootstrapping { seed_seqno: u64, chain_head_seqno: u64 },
    /// No new bk-set rotation past the applied cursor. Not an error.
    Nothing,
    /// A fully proven bk-set rotation ready for `applyBkSetUpdate`. The
    /// caller MUST call [`LiveProverDriver::ack_bk_update`] once the update
    /// has been successfully applied downstream.
    BkUpdate(BkUpdateProofArtifacts),
    /// The next rotation is at or below the height the caller reported as
    /// already applied on chain. It was checked against its block's leaves
    /// and carries no proof, so it cannot be submitted. The caller acks it
    /// with [`LiveProverDriver::ack_bk_delta`] once the gate allows.
    Applied(BkUpdateDelta),
}

/// A rotation checked against its block, without a proof: the block's
/// leaf `[2]` matched the driver's set, and the set after the block's changes
/// matched leaf `[3]`. Enough to rotate the driver, not to call
/// `applyBkSetUpdate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BkUpdateDelta {
    pub block_seq_no: u64,
    pub block_height: u64,
    /// Leaf `[2]` of the rotation block: the set that signs it.
    pub old_bk_set_commitment_be: [u8; 32],
    /// Leaf `[3]` of the rotation block: the set after it.
    pub new_bk_set_commitment_be: [u8; 32],
    /// Post-rotation pubkey table, 48-byte compressed BLS pubkeys.
    pub new_pubkeys: HashMap<u16, Vec<u8>>,
}

/// Payload for a proven Circuit 1A/1B + Circuit 2 bundle. Pure data —
/// serializable, no halo2 types, no `Fr`. Both our IPC verifier and
/// Sergey's `AnBlockData` (ETH-side Solidity call) can be built with a
/// trivial `From` impl on the caller's side.
#[derive(Debug, Clone)]
pub struct BundleProofArtifacts {
    // Identity
    pub block_seq_no: u64,
    pub block_height: u64,
    pub last_seen_block_seq_no: u64,
    /// Raw 32-byte BE chain block hash (= SHA-256 root of the 16-leaf
    /// depth-4 `block_merkle_tree_leaves` = GraphQL `Block.id` = Solidity
    /// `uint256(bytes32(blockId))`). Since the 2026-07-22 Circuit 1 byte-order
    /// fix, both Circuit 1 (from the attestation payload) and Circuit 2 (from
    /// the SHA-256 root) bind `block_id_fr = fold(reverse(this))`, so the two
    /// derivation paths are provably equal for a valid block; `bundle.rs`
    /// debug-asserts this at build time. Carrying the full 256-bit hash (not
    /// its `Fr::to_repr()` LE bytes) preserves the top 2 bits that would be
    /// lost when the chain hash `>= p` (~81% of blocks). Rust verifiers
    /// derive the Fr on demand via `ipc::hash_hex_to_fr`; on-chain the
    /// relayer applies the same `% BN254_R` before submission — the R15
    /// SHPLONK adapter does NOT auto-reduce, it byte-compares canonical `Fr`
    /// instances read out of the proof before the pairing runs.
    pub block_id_be: [u8; 32],
    pub fin_type: BundleFinalizationType,
    // Public inputs shared by Circuits 1A/1B + 2
    pub bk_set_commitment_be: [u8; 32],
    pub num_layers: u8,
    pub layer_hashes_be: [[u8; 32]; MAX_LAYERS],
    pub prev_max_level_layer_hash_be: [u8; 32],
    /// Fiat–Shamir transcript flavour of the two proof-byte fields below.
    /// Mirrors [`LiveProverConfig::transcript`] at the moment those proofs
    /// were generated so downstream consumers can route to the matching
    /// verifier / aggregator without inspecting proof-bytes headers. Both
    /// `attestation_proof` and `layer_hashes_proof` share the same tag —
    /// [`crate::live_driver::bundle::drive_next_bundle`] always drives them
    /// with the same transcript in a single bundle.
    pub transcript_kind: TranscriptKind,
    // Proof bytes (Fiat–Shamir flavour tagged by `transcript_kind`)
    pub attestation_proof: Vec<u8>,
    pub layer_hashes_proof: Vec<u8>,
    // Diagnostic timings (for logs / stats)
    pub attestation_proof_gen_ms: u64,
    pub layer_proof_gen_ms: u64,
    // Live GQL-derived per-layer bundle used by `ack_bundle` to advance the
    // driver's in-memory `BridgeState::append_bundle`. This mirrors the
    // sequence `state_layer_hashes` in the pre-refactor `main.rs`.
    pub state_layer_hashes: Vec<([u8; 32], u8)>,
}

/// Payload for a proven bk-set rotation (Circuit 1A/1B against OLD set + the
/// three SHA-256 Merkle siblings the on-chain verifier needs to reconstruct
/// the block-id from L2/L3 up to the 16-leaf depth-4 tree root).
#[derive(Debug, Clone)]
pub struct BkUpdateProofArtifacts {
    pub block_seq_no: u64,
    pub block_height: u64,
    /// Layer cursor baked into the Circuit 1A/1B `lastSeen` instance
    /// (`BridgeState::stored_last_seen_block_seq_no`). Not the BK-update
    /// monotonicity cursor. The field name is historical.
    pub last_seen_bk_update_seq_no: u64,
    /// Raw 32-byte BE chain block hash (= SHA-256 root of the 16-leaf
    /// depth-4 `block_merkle_tree_leaves` = Solidity
    /// `uint256(bytes32(blockId))`). Same semantics as
    /// [`BundleProofArtifacts::block_id_be`]: the relayer reduces this via
    /// `% BN254_R` before handing it to the contract (the R15 SHPLONK adapter
    /// byte-compares canonical `Fr` instances, does NOT auto-reduce), and the
    /// contract applies the same reduction to the depth-4 SHA-256 Merkle open
    /// root (h01 / h4_7 / h8_15 + l2/l3) before comparing so both consumers
    /// agree. The pre-v6 dual-field encoding (attestation-circuit `Fr::to_repr`
    /// + separate raw hash) is gone — callers derive Fr on demand.
    pub block_id_be: [u8; 32],
    pub fin_type: BundleFinalizationType,
    pub old_bk_set_commitment_be: [u8; 32],
    pub new_bk_set_commitment_be: [u8; 32],
    /// Depth-4 Merkle siblings needed to fold `sha(L2‖L3)` up to `block_id`:
    ///   h0_3 = sha(h01 ‖ sha(L2‖L3))
    ///   h0_7 = sha(h0_3 ‖ h4_7)
    ///   root = sha(h0_7 ‖ h8_15)
    pub merkle_sibling_h01_be: [u8; 32],
    pub merkle_sibling_h4_7_be: [u8; 32],
    pub merkle_sibling_h8_15_be: [u8; 32],
    /// Fiat–Shamir transcript flavour of `attestation_proof`. Same
    /// semantics as [`BundleProofArtifacts::transcript_kind`].
    pub transcript_kind: TranscriptKind,
    pub attestation_proof: Vec<u8>,
    /// Post-rotation pubkey table so the caller can rotate its
    /// `ProverBkSet` snapshot. Same 48-byte compressed BLS pubkeys as the
    /// pre-rotation table.
    pub new_pubkeys: HashMap<u16, Vec<u8>>,
    pub attestation_proof_gen_ms: u64,
}

impl BkUpdateProofArtifacts {
    /// The rotation these artifacts prove, without the proof.
    pub fn delta(&self) -> BkUpdateDelta {
        BkUpdateDelta {
            block_seq_no: self.block_seq_no,
            block_height: self.block_height,
            old_bk_set_commitment_be: self.old_bk_set_commitment_be,
            new_bk_set_commitment_be: self.new_bk_set_commitment_be,
            new_pubkeys: self.new_pubkeys.clone(),
        }
    }
}

/// Which attestation circuit was used. Mirrors
/// [`crate::ipc::AttestationCircuit`] but does not pull the `ipc` module
/// into consumers who talk to their own transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleFinalizationType {
    /// Circuit 1A (single PRIMARY attestation, ≥2N/3 threshold in-circuit).
    Primary,
    /// Circuit 1B (PRIMARY prefinalization + FALLBACK target, >N/2 each
    /// in-circuit).
    Fallback,
}

impl BundleFinalizationType {
    /// Human-readable tag matching [`AttestationEvidence::path`].
    pub fn as_str(&self) -> &'static str {
        match self {
            BundleFinalizationType::Primary => "primary",
            BundleFinalizationType::Fallback => "fallback",
        }
    }
}

impl From<&AttestationEvidence> for BundleFinalizationType {
    fn from(ev: &AttestationEvidence) -> Self {
        match ev {
            AttestationEvidence::Primary(_) => BundleFinalizationType::Primary,
            AttestationEvidence::Fallback { .. } => BundleFinalizationType::Fallback,
        }
    }
}

/// Internal driver stage. Only two states — `NeedsSeed` during bootstrap,
/// `Steady` afterwards. Auto vs. Explicit is encoded via
/// [`LiveProverConfig::seed_policy`] and resolved on the first poll.
#[derive(Debug, Clone, Copy)]
enum DriverStage {
    /// Bootstrap has not completed. `seed_seqno` is `None` in Auto mode
    /// until the first poll (which reads the chain head), `Some(N)` in
    /// Explicit mode from construction.
    NeedsSeed { seed_seqno: Option<u64> },
    /// Bootstrap complete — [`BridgeState::initialized`] is `true`.
    Steady,
}

/// The live driver.
///
/// Owns all the mutable pieces the pipeline needs: the GraphQL client, the
/// halo2 [`KeyManager`] with its multi-gigabyte proving keys, the
/// contract-mirror [`BridgeState`], the prover-private [`ProverBkSet`], and
/// the in-memory pubkey table + Poseidon commitment that Circuit 1A/1B
/// consumes.
///
/// See the module-level docs for the caller's contract (persistence,
/// polling, acks).
pub struct LiveProverDriver {
    gql: GqlClient,
    key_manager: KeyManager,
    state: BridgeState,
    prover_bk_set: ProverBkSet,
    /// Cached Poseidon commitment of `prover_bk_set` as `Fr`. Kept as a
    /// field (not derived per-poll) because the underlying hash requires
    /// BLS-G1 deserialization of every pubkey plus a full Poseidon fold —
    /// re-computing per bundle poll would waste real cycles. Refreshed in
    /// `ack_bk_update` alongside `prover_bk_set.rotate`.
    bk_set_commitment_fr: Fr,
    cfg: LiveProverConfig,
    stage: DriverStage,
    seed: Option<BootstrapSeed>,
}

impl LiveProverDriver {
    /// Construct a new driver.
    ///
    /// Preconditions:
    /// * `key_manager` has already had `ensure_primary_keys`,
    ///   `ensure_fallback_keys`, and `ensure_layer_keys` called on it. The
    ///   driver does NOT eagerly re-load keys — it drives on-demand load /
    ///   unload during proof generation to stay within the single-PK memory
    ///   envelope.
    /// * `prover_bk_set` is the sole authoritative BK-pubkey source. The
    ///   ctor re-derives its Poseidon commitment from `prover_bk_set.pubkeys()`
    ///   and cross-checks against `state.stored_bk_set_commitment` on a
    ///   warm start.
    ///
    /// The `seed_policy` inside `cfg` is resolved lazily on the first
    /// poll — nothing is fetched or applied at construction time.
    ///
    /// Note for external consumers: constructing this driver transitively
    /// pulls halo2 crates into your build; see the module docs
    /// ("halo2 transitive dependency note") for the implication on your
    /// `Cargo.lock` and link-time. The public payloads themselves stay
    /// halo2-free — you only feel the dep at build time, not at type
    /// boundaries.
    ///
    /// Which methods touch halo2 keys:
    ///
    /// * **Proof-generating (require `ensure_*_keys` up front, drive
    ///   on-demand PK load/unload internally):** [`poll_next_bundle`],
    ///   [`poll_next_bk_update`] (not for a rotation it reports as applied).
    /// * **GraphQL only, no key access:** [`poll_next_applied_bk_update`].
    /// * **State-only, no key access:** [`ack_bundle`], [`ack_bk_update`],
    ///   [`ack_bk_delta`] (cursor advance + in-memory commitment rotation
    ///   only), [`snapshot_state`], [`snapshot_prover_bk_set`] (borrow-only
    ///   reads for the caller to persist).
    ///
    /// A read-only consumer that only calls the `snapshot_*` / `ack_*`
    /// surface still transitively links halo2 (see above) but never
    /// materialises a proving key at runtime.
    ///
    /// [`poll_next_bundle`]: Self::poll_next_bundle
    /// [`poll_next_bk_update`]: Self::poll_next_bk_update
    /// [`poll_next_applied_bk_update`]: Self::poll_next_applied_bk_update
    /// [`ack_bundle`]: Self::ack_bundle
    /// [`ack_bk_update`]: Self::ack_bk_update
    /// [`ack_bk_delta`]: Self::ack_bk_delta
    /// [`snapshot_state`]: Self::snapshot_state
    /// [`snapshot_prover_bk_set`]: Self::snapshot_prover_bk_set
    pub fn new(
        gql: GqlClient,
        key_manager: KeyManager,
        state: BridgeState,
        prover_bk_set: ProverBkSet,
        cfg: LiveProverConfig,
    ) -> DriverResult<Self> {
        Self::new_inner(gql, key_manager, state, prover_bk_set, cfg)
            .map_err(DriverError::StateInconsistent)
    }

    /// Internal ctor that keeps the anyhow-based validation logic together
    /// and gets wrapped once at the public boundary. All ctor failures are
    /// structural (bad config, warm-state mismatch) so they classify as
    /// [`DriverError::StateInconsistent`].
    fn new_inner(
        gql: GqlClient,
        key_manager: KeyManager,
        mut state: BridgeState,
        prover_bk_set: ProverBkSet,
        cfg: LiveProverConfig,
    ) -> anyhow::Result<Self> {
        // Derive Fr + bytes commitment from prover_bk_set — the sole
        // pubkey source. Also serves as a self-consistency check: if the
        // persisted `commitment` field disagrees with the recomputed hash
        // of `pubkeys_hex`, the file was hand-edited or corrupted.
        let pubkeys = prover_bk_set
            .pubkeys()
            .context("prover_bk_set.pubkeys() decode failed")?;
        let (bk_set_commitment_fr, bk_set_commitment_bytes) =
            poseidon::compute_bk_set_poseidon(&pubkeys);
        anyhow::ensure!(
            bk_set_commitment_bytes == prover_bk_set.commitment,
            "prover_bk_set self-inconsistent: pubkeys hash to {} but stored \
             commitment is {}",
            hex::encode(bk_set_commitment_bytes),
            hex::encode(prover_bk_set.commitment),
        );

        // Sanity check: on a warm start the caller's `state` must agree with
        // its `bk_set`. Refuse to run silently in a mixed state.
        if state.initialized
            && state.stored_bk_set_commitment != bk_set_commitment_bytes
        {
            anyhow::bail!(
                "LiveProverDriver::new: bk_set commitment {} disagrees with \
                 BridgeState.stored_bk_set_commitment {}",
                hex::encode(bk_set_commitment_bytes),
                hex::encode(state.stored_bk_set_commitment),
            );
        }

        let stage = initial_stage(&cfg, &mut state, bk_set_commitment_bytes)?;
        describe_bk_set_metrics();
        report_bk_set_size(pubkeys.len());

        Ok(Self {
            gql,
            key_manager,
            state,
            prover_bk_set,
            bk_set_commitment_fr,
            cfg,
            stage,
            seed: None,
        })
    }

    /// Non-blocking poll for the next Circuit 1A/1B + Circuit 2 bundle.
    ///
    /// Emits [`LiveBundleEvent::Bootstrapping`] while the driver is still
    /// waiting for the seed height, [`LiveBundleEvent::Nothing`] when no
    /// new thinned key block is available (or a bk-update rotation is
    /// blocking bundle advance), and [`LiveBundleEvent::Bundle`] when a
    /// fully-proven bundle is ready for the caller to submit downstream.
    pub async fn poll_next_bundle(&mut self) -> DriverResult<LiveBundleEvent> {
        self.poll_next_bundle_inner().await
    }

    async fn poll_next_bundle_inner(&mut self) -> DriverResult<LiveBundleEvent> {
        // Bootstrap gate: while `NeedsSeed`, drive the seed and either
        // apply it (transition to Steady) or return Bootstrapping.
        if let DriverStage::NeedsSeed { .. } = self.stage {
            let (chain_head, still_waiting) = self.advance_bootstrap().await?;
            if let Some(seed_seqno) = still_waiting {
                return Ok(LiveBundleEvent::Bootstrapping {
                    seed_seqno,
                    chain_head_seqno: chain_head,
                });
            }
            // Fell through — bootstrap complete, transition already happened.
        }

        // Poll chain head + compute the next thinned target. GQL round-trip
        // — classify as transient so the caller retries on the next tick.
        let latest_blocks = self
            .gql
            .query_latest_blocks(5)
            .await
            .map_err(DriverError::gql_transient)?;
        let chain_head_seqno = latest_blocks.iter().map(|(_, s)| *s).max().unwrap_or(0);
        let next_target_seqno = match crate::live_driver::thinning::find_next_bundle_boundary(
            self.state.stored_last_seen_block_seq_no,
            chain_head_seqno,
            self.cfg.bundle_stride(),
        ) {
            Some(n) => n,
            None => {
                // No new key block — but there might still be an un-drained
                // bk-update. Callers polling bundle/bkupd through separate
                // trait impls need the flag either way.
                let blocked = self.pending_bk_update_below(u64::MAX).await?;
                return Ok(LiveBundleEvent::Nothing {
                    next_target_seqno: self.next_target_seqno_upper_bound(),
                    chain_head_seqno,
                    blocked_by_pending_bk_update: blocked,
                });
            }
        };

        // Rotation-hold guard.
        //
        // On-chain `applyBkSetUpdate(N)` may land before `verifyBlock`
        // covers N (the contract keeps every replaced set). But
        // this driver still holds ONE pubkey table at a time
        // (`prover_bk_set`). Circuit 1 witness gen for the next key
        // block requires whichever set signed that block:
        //
        //   * next_target_seqno <= N  → key block is signed by OLD set
        //                               (last acts of the outgoing
        //                               committee). We still have OLD
        //                               in `prover_bk_set` because ack
        //                               is gated on cursor > N — proceed.
        //   * next_target_seqno == N  → the rotation block itself IS a
        //                               key block, signed by OLD (last
        //                               act). Proceed and bundle it;
        //                               the caller will ack the rotation
        //                               immediately after.
        //   * next_target_seqno >  N  → key block after the rotation,
        //                               signed by NEW. `prover_bk_set`
        //                               is still OLD, so witness gen
        //                               would fail at the pairing check.
        //                               Refuse — return `Nothing{blocked=true}`
        //                               so caller drains the rotation first.
        //
        // This is the "no bundle produced while rotation pending at
        // height < next_target" invariant. Sergey removed the strict
        // guard in favour of a doc-comment contract with the caller;
        // this restores structural enforcement for the case where the
        // caller violation would actually break proof generation.
        let pending_rot = self.pending_bk_update_height().await?;
        let unsafe_pending =
            pending_rot.map(|h| h < next_target_seqno).unwrap_or(false);
        if unsafe_pending {
            return Ok(LiveBundleEvent::Nothing {
                next_target_seqno,
                chain_head_seqno,
                blocked_by_pending_bk_update: true,
            });
        }
        // Not unsafe — but still surface the informational flag when
        // ANY rotation is pending at or below next_target (K == N case
        // above) so external callers see the state.
        let blocked = pending_rot.map(|h| h <= next_target_seqno).unwrap_or(false);

        match bundle::drive_next_bundle(self, next_target_seqno).await? {
            Some(artifacts) => Ok(LiveBundleEvent::Bundle(artifacts)),
            None => Ok(LiveBundleEvent::Nothing {
                next_target_seqno,
                chain_head_seqno,
                blocked_by_pending_bk_update: blocked,
            }),
        }
    }

    /// Non-blocking poll for the next bk-set rotation.
    ///
    /// `applied_on_chain_up_to` is the height of the last rotation the
    /// contract has applied; `0` proves every rotation.
    ///
    /// Emits [`LiveBkUpdateEvent::Bootstrapping`] while the driver is still
    /// waiting for the seed height, [`LiveBkUpdateEvent::Nothing`] when the
    /// prover is caught up on rotations, [`LiveBkUpdateEvent::Applied`] when
    /// the next rotation is at or below `applied_on_chain_up_to` (checked
    /// against its block, no keys loaded, no proof built), and
    /// [`LiveBkUpdateEvent::BkUpdate`] when a fully-proven rotation is
    /// ready for the caller to submit downstream.
    pub async fn poll_next_bk_update(
        &mut self,
        applied_on_chain_up_to: u64,
    ) -> DriverResult<LiveBkUpdateEvent> {
        self.poll_next_bk_update_inner(applied_on_chain_up_to).await
    }

    async fn poll_next_bk_update_inner(
        &mut self,
        applied_on_chain_up_to: u64,
    ) -> DriverResult<LiveBkUpdateEvent> {
        if let DriverStage::NeedsSeed { .. } = self.stage {
            let (chain_head, still_waiting) = self.advance_bootstrap().await?;
            if let Some(seed_seqno) = still_waiting {
                return Ok(LiveBkUpdateEvent::Bootstrapping {
                    seed_seqno,
                    chain_head_seqno: chain_head,
                });
            }
        }

        bk_update::drive_next_bk_update(self, applied_on_chain_up_to).await
    }

    /// The next rotation past the driver's cursor, if it is at or below
    /// `applied_on_chain_up_to`, checked against its block. Never proves.
    ///
    /// `None` only when there is nothing to take:
    ///
    /// * the driver is caught up on rotations;
    /// * the next row has no height, or one not past the cursor;
    /// * the next rotation is above `applied_on_chain_up_to` (its block is not
    ///   read then);
    /// * the driver still waits for the seed height.
    ///
    /// A failed lookup of the next row or of its block is
    /// [`DriverError::GqlTransient`]: retry, it does not mean "nothing
    /// applied". Other errors are classified as in
    /// [`Self::poll_next_bk_update`]: a block without leaves, or whose tree
    /// does not match its id, is [`DriverError::GqlSchema`]; a block that does
    /// not lead from the driver's set to its leaf `[3]` is
    /// [`DriverError::BkSetOutOfSync`] (wrong leaf `[2]`) or
    /// [`DriverError::GqlSchema`].
    pub async fn poll_next_applied_bk_update(
        &mut self,
        applied_on_chain_up_to: u64,
    ) -> DriverResult<Option<BkUpdateDelta>> {
        if let DriverStage::NeedsSeed {
            ..
        } = self.stage
        {
            let (_, still_waiting) = self.advance_bootstrap().await?;
            if still_waiting.is_some() {
                return Ok(None);
            }
        }

        bk_update::drive_next_applied_bk_update(self, applied_on_chain_up_to).await
    }

    /// Acknowledge that `artifacts` was successfully verified and submitted
    /// downstream. Advances the in-memory [`BridgeState`] cursor via
    /// [`BridgeState::append_bundle`]. Idempotent by `block_seq_no`: no-op
    /// when the cursor is already past.
    pub fn ack_bundle(&mut self, artifacts: &BundleProofArtifacts) -> DriverResult<()> {
        self.ack_bundle_inner(artifacts).map_err(DriverError::StateInconsistent)
    }

    fn ack_bundle_inner(&mut self, artifacts: &BundleProofArtifacts) -> anyhow::Result<()> {
        // Outer idempotency check: stale replay is a no-op, not an error.
        // The driver may be re-driven with the same artifacts after a
        // downstream retry; the *inner* `append_bundle` monotonicity check
        // would error on that, so we intercept the equal/older case here.
        if artifacts.block_seq_no <= self.state.stored_last_seen_block_seq_no {
            info!(
                "ack_bundle: no-op — artifacts.block_seq_no={} <= stored_last_seen={}",
                artifacts.block_seq_no, self.state.stored_last_seen_block_seq_no,
            );
            return Ok(());
        }
        // `append_bundle` no longer writes `stored_bk_set_commitment`
        // (single-writer discipline mirroring Solidity `verifyBlock`).
        // The driver's `bk_set_commitment_fr` is rotated in-memory by
        // `ack_bk_update` after `apply_bk_set_update` succeeds; by the
        // time we reach here it already matches
        // `state.stored_bk_set_commitment`. `?` on the append is defense
        // in depth: the outer guard above already ensures monotonicity.
        self.state.append_bundle(
            &artifacts.state_layer_hashes,
            artifacts.block_height,
            artifacts.block_seq_no,
        )?;
        Ok(())
    }

    /// Take the layer windows and the bundle cursor of a contract that another
    /// sender advanced past this driver's cursor. The bundles it passed over
    /// are then neither proven nor acked here. The BK set stays; rotations come
    /// through [`Self::poll_next_applied_bk_update`] and
    /// [`Self::ack_bk_delta`].
    pub fn adopt_contract_windows(
        &mut self,
        contract: &crate::bridge_state::EthBridgeContractState,
    ) -> DriverResult<()> {
        self.state
            .adopt_contract_windows(contract)
            .map_err(DriverError::StateInconsistent)
    }

    /// Acknowledge that `artifacts` was successfully verified and applied
    /// downstream. Advances the in-memory [`BridgeState`] +
    /// [`ProverBkSet`] cursors and rotates the driver's in-memory pubkey
    /// table + Poseidon commitment. Idempotent by `block_seq_no`.
    /// Same as [`Self::ack_bk_delta`] on [`BkUpdateProofArtifacts::delta`].
    pub fn ack_bk_update(
        &mut self,
        artifacts: &BkUpdateProofArtifacts,
    ) -> DriverResult<()> {
        self.ack_bk_delta(&artifacts.delta())
    }

    /// Acknowledge a rotation the contract has applied, proven by this
    /// driver or taken as [`LiveBkUpdateEvent::Applied`]. Same effect, gate
    /// ([`DriverError::AckTooEarly`]) and idempotency as
    /// [`Self::ack_bk_update`].
    pub fn ack_bk_delta(&mut self, delta: &BkUpdateDelta) -> DriverResult<()> {
        ack_delta(
            &mut self.state,
            &mut self.prover_bk_set,
            &mut self.bk_set_commitment_fr,
            self.cfg.bundle_stride(),
            delta,
        )
    }

    /// Read-only snapshot of the contract-mirror state. Caller persists
    /// with [`BridgeState::save`] after every ack.
    pub fn snapshot_state(&self) -> &BridgeState {
        &self.state
    }

    /// Push a self-verify [`crate::bridge_state::BundleResult`] into the
    /// contract-mirror state's ring buffer. Used exclusively by the
    /// `bridge-prover-daemon`'s `self-verify` feature — the ring buffer is
    /// diagnostic metadata for the CI smoke test's post-run assertions.
    /// Callers not using `self-verify` should ignore this method.
    pub fn record_self_verify_result(
        &mut self,
        result: crate::bridge_state::BundleResult,
    ) {
        self.state.push_bundle_result(result);
    }

    /// Read-only snapshot of the prover-private pubkey table. Caller
    /// persists with [`ProverBkSet::save`] after every ack.
    pub fn snapshot_prover_bk_set(&self) -> &ProverBkSet {
        &self.prover_bk_set
    }

    /// Read-only handle on the halo2 [`KeyManager`], exposed so callers
    /// running the `bridge-prover-daemon`'s `self-verify` feature can inline
    /// [`crate::verifier`] on the returned artifacts without pulling in
    /// their own PK loader. Note that verifying keys are loaded lazily; the
    /// caller must invoke `key_manager.ensure_*_keys` (or rely on the
    /// driver having done so already via proof generation).
    pub fn key_manager_ref(&self) -> &KeyManager {
        &self.key_manager
    }

    /// Read-only snapshot of the [`BootstrapSeed`] applied during the last
    /// (or current) bootstrap. `None` before bootstrap has resolved. Our
    /// daemon persists this to `state/bootstrap_seed.json` so the paired
    /// verifier daemon can cold-start; Sergey's daemon ignores it.
    pub fn snapshot_bootstrap_seed(&self) -> Option<&BootstrapSeed> {
        self.seed.as_ref()
    }

    // -----------------------------------------------------------------
    // Internal helpers used by the sub-modules.
    // -----------------------------------------------------------------

    /// Best-effort next target seqno used in [`LiveBundleEvent::Nothing`]
    /// when the driver has no chain-head snapshot yet (e.g. GQL just
    /// returned an empty list). Bounds the value by one bundle stride
    /// (`W * P` under L1, `W²` under L2 — see
    /// [`crate::AnchorMode::stride`]) above the cursor so callers see a
    /// sane number.
    fn next_target_seqno_upper_bound(&self) -> u64 {
        let step = self.cfg.bundle_stride();
        ((self.state.stored_last_seen_block_seq_no / step) + 1) * step
    }

    /// Query GQL for the next pending bk-set rotation and check whether its
    /// block-height is `<= max_height`. Cheap enough to call once per
    /// bundle poll — sends one GQL request. Transient errors are
    /// swallowed with a warn (returning `false`) because a spurious GQL
    /// hiccup here should not prevent bundle advance; the caller will
    /// retry on the next tick and the correct answer will surface.
    async fn pending_bk_update_below(&self, max_height: u64) -> DriverResult<bool> {
        Ok(self
            .pending_bk_update_height()
            .await?
            .map(|h| h <= max_height)
            .unwrap_or(false))
    }

    /// Height of the earliest un-drained bk-set rotation past the driver's
    /// bk-update cursor, or `None` when caught up. Uses GQL — one round-trip
    /// per call. Transient errors are swallowed with a warn (returning
    /// `None`) so a spurious GQL hiccup here does not deadlock the caller;
    /// the correct answer surfaces on the next tick.
    async fn pending_bk_update_height(&self) -> DriverResult<Option<u64>> {
        let cursor = self.state.stored_last_bk_set_update_seq_no;
        match bridge_gql_fetcher::bk_set_fetcher::next_update_after(&self.gql, cursor).await {
            Ok(Some(upd)) => Ok(upd.height),
            Ok(None) => Ok(None),
            Err(e) => {
                warn!(
                    "pending_bk_update_height: next_update_after failed ({}), \
                     assuming no pending update",
                    e,
                );
                Ok(None)
            }
        }
    }

    /// Advance the bootstrap state machine. Returns
    /// `(chain_head_seqno, still_waiting_for_seed_seqno_opt)`.
    async fn advance_bootstrap(&mut self) -> DriverResult<(u64, Option<u64>)> {
        let step = self.cfg.bundle_stride();
        let latest_blocks = self
            .gql
            .query_latest_blocks(5)
            .await
            .map_err(DriverError::gql_transient)?;
        let chain_head = latest_blocks.iter().map(|(_, s)| *s).max().unwrap_or(0);

        // Resolve the seed seqno (Auto: snap once and cache; Explicit:
        // already set at construction).
        let seed_seqno = match self.stage {
            DriverStage::NeedsSeed { seed_seqno: Some(n) } => n,
            DriverStage::NeedsSeed { seed_seqno: None } => {
                let n = ((chain_head / step) + 1) * step;
                info!(
                    "live_driver: Auto seed pinned at seq_no={} (chain head at {})",
                    n, chain_head,
                );
                self.stage = DriverStage::NeedsSeed { seed_seqno: Some(n) };
                n
            }
            DriverStage::Steady => return Ok((chain_head, None)),
        };

        if chain_head < seed_seqno {
            return Ok((chain_head, Some(seed_seqno)));
        }

        // Chain has caught up. Fetch, apply, and transition to Steady.
        let seed = match self.cfg.seed_bk {
            Some(bk) => self.seed_with_bk(bk, seed_seqno, chain_head).await?,
            None => {
                self.seed_checked_against_the_seed_block(seed_seqno, chain_head)
                    .await?
            },
        };
        seed.apply(&mut self.state)
            .map_err(|e| DriverError::Bootstrapping {
                seed_seqno,
                chain_head_seqno: chain_head,
                source: e,
            })?;
        info!(
            "live_driver: bootstrap seed applied — seq_no={}, height={}, layers={}",
            seed.block_seq_no,
            seed.block_height,
            seed.layer_hashes.len(),
        );
        self.seed = Some(seed);
        self.stage = DriverStage::Steady;
        Ok((chain_head, None))
    }

    /// The seed with BK fields supplied by the caller
    /// ([`LiveProverConfig::seed_bk`]). Only the layer windows and the height
    /// come from the seed block: its leaf is not compared with the set,
    /// because a rotation applied before the first bundle makes it differ
    /// from the set in force.
    async fn seed_with_bk(
        &self,
        bk: SeedBk,
        seed_seqno: u64,
        chain_head: u64,
    ) -> DriverResult<BootstrapSeed> {
        ensure_seed_bk_matches(&bk, self.prover_bk_set.commitment)
            .map_err(DriverError::StateInconsistent)?;
        let level = self.cfg.anchor_mode.level();
        let windows = crate::bootstrap::fetch_seed_windows(&self.gql, seed_seqno, level)
            .await
            .map_err(|e| DriverError::Bootstrapping {
                seed_seqno,
                chain_head_seqno: chain_head,
                source: e,
            })?;
        info!(
            "live_driver: seed BK fields from the caller — bk_set_commitment={}, \
             last_bk_set_update_seq_no={} (seed_seqno={})",
            hex::encode(bk.commitment),
            bk.last_bk_set_update_seq_no,
            seed_seqno,
        );
        Ok(crate::bootstrap::seed_from_windows(
            windows, seed_seqno, level, bk,
        ))
    }

    /// The seed with the rotation cursor GraphQL reports at the seed and the
    /// driver's set checked against the seed block's leaf.
    async fn seed_checked_against_the_seed_block(
        &self,
        seed_seqno: u64,
        chain_head: u64,
    ) -> DriverResult<BootstrapSeed> {
        // Both failures below are bootstrap-phase — classify explicitly so
        // callers can distinguish "still waiting for chain head" from
        // "bootstrap machinery itself failed".
        let bk_hash_bytes: [u8; 32] = self.bk_set_commitment_fr.to_repr();
        // Highest `bkSetUpdates.height ≤ seed_seqno` — the cold-start
        // cursor past which the bk-update drain begins. The on-chain
        // constructor received the same value via
        // `genesisLastBkSetUpdateSeqNo`; both sides must agree or the
        // startup drift check fires on the next restart. Returns `0` on
        // chains with no historical rotations in the GQL retention window.
        let last_bk_set_update_seqno = bridge_gql_fetcher::bk_set_fetcher::highest_bk_set_update_le(
            &self.gql,
            seed_seqno,
        )
        .await
        .map_err(|e| DriverError::Bootstrapping {
            seed_seqno,
            chain_head_seqno: chain_head,
            source: e,
        })?;
        info!(
            "live_driver: cold-start bk-update cursor resolved — last_bk_set_update_seq_no={} (seed_seqno={})",
            last_bk_set_update_seqno, seed_seqno,
        );
        // Verified variant: a bootstrap BK set that is not the chain's set at
        // the seed fails here, naming both commitments, instead of at the
        // first drained rotation.
        crate::bootstrap::fetch_from_node_verified(
            &self.gql,
            seed_seqno,
            bk_hash_bytes,
            self.cfg.anchor_mode.level(),
            last_bk_set_update_seqno,
        )
        .await
        .map_err(|e| DriverError::Bootstrapping {
            seed_seqno,
            chain_head_seqno: chain_head,
            source: e,
        })
    }

    // Accessors used by the sub-modules (crate-visible only).
    pub(crate) fn gql(&self) -> &GqlClient {
        &self.gql
    }
    pub(crate) fn key_manager_mut(&mut self) -> &mut KeyManager {
        &mut self.key_manager
    }
    pub(crate) fn key_manager(&self) -> &KeyManager {
        &self.key_manager
    }
    pub(crate) fn state(&self) -> &BridgeState {
        &self.state
    }
    pub(crate) fn bk_set_commitment_fr(&self) -> Fr {
        self.bk_set_commitment_fr
    }
    pub(crate) fn prover_bk_set(&self) -> &ProverBkSet {
        &self.prover_bk_set
    }
    pub(crate) fn cfg(&self) -> &LiveProverConfig {
        &self.cfg
    }
}

/// The stage a new driver starts in. `bk_set_commitment` is that of the
/// driver's [`ProverBkSet`]. Validates an Explicit seed policy up-front so a
/// mis-configured daemon fails at construction rather than at the first
/// poll, and stamps the genesis seed into `state`.
fn initial_stage(
    cfg: &LiveProverConfig,
    state: &mut BridgeState,
    bk_set_commitment: [u8; 32],
) -> anyhow::Result<DriverStage> {
    Ok(match (cfg.seed_policy, state.initialized) {
        (_, true) => DriverStage::Steady,
        (SeedPolicy::Resume, false) => {
            anyhow::bail!(
                "LiveProverDriver::new: SeedPolicy::Resume requires an initialized BridgeState — \
                 got initialized=false"
            );
        },
        // Seed 0 is the network's genesis: a bridge deployed with
        // `genesisLastSeenBlockSeqNo = 0` and a zero anchor, whose BK set
        // is the zerostate's. No block is fetched: the state starts
        // initialized at seq_no 0 with empty windows, so the first bundle
        // carries last_seen 0 and the zero anchor the contract expects.
        // `seed_bk` supplies the commitment and the rotation cursor.
        (SeedPolicy::Explicit(0), false) => {
            let (commitment, last_bk_set_update_seq_no) = match cfg.seed_bk {
                Some(bk) => {
                    ensure_seed_bk_matches(&bk, bk_set_commitment)?;
                    (bk.commitment, bk.last_bk_set_update_seq_no)
                },
                None => (bk_set_commitment, state.stored_last_bk_set_update_seq_no),
            };
            state.initialize_bk_set_commitment(commitment)?;
            state.stored_last_bk_set_update_seq_no = last_bk_set_update_seq_no;
            state.initialized = true;
            state.anchor_level = cfg.anchor_mode.level();
            info!(
                "live_driver: genesis seed — seq_no=0, bk_set_commitment={}, \
                 last_bk_set_update_seq_no={}",
                hex::encode(commitment),
                last_bk_set_update_seq_no,
            );
            DriverStage::Steady
        },
        (SeedPolicy::Explicit(n), false) => {
            let step = cfg.bundle_stride();
            anyhow::ensure!(
                n % step == 0,
                "SeedPolicy::Explicit({}) invalid: must be 0 (genesis) or divisible by \
                 bundle_stride={} (anchor_mode={:?}, W={}, P={})",
                n,
                step,
                cfg.anchor_mode,
                HISTORY_WINDOW_SIZE,
                crate::THINNING_FACTOR_P,
            );
            DriverStage::NeedsSeed {
                seed_seqno: Some(n),
            }
        },
        (SeedPolicy::Auto, false) => DriverStage::NeedsSeed {
            seed_seqno: None,
        },
    })
}

/// `seed_bk` must describe the set the driver holds, or the state and the
/// pubkey table disagree from the first poll on.
fn ensure_seed_bk_matches(bk: &SeedBk, prover_bk_set_commitment: [u8; 32]) -> anyhow::Result<()> {
    anyhow::ensure!(
        bk.commitment == prover_bk_set_commitment,
        "seed_bk commitment {} is not the prover_bk_set commitment {}",
        hex::encode(bk.commitment),
        hex::encode(prover_bk_set_commitment),
    );
    Ok(())
}

/// [`LiveProverDriver::ack_bk_delta`] on the driver's BK fields.
fn ack_delta(
    state: &mut BridgeState,
    prover_bk_set: &mut ProverBkSet,
    bk_set_commitment_fr: &mut Fr,
    stride: u64,
    delta: &BkUpdateDelta,
) -> DriverResult<()> {
    // Structural guard on the prover's single BK set.
    //
    // The rotation on-chain (`applyBkSetUpdate(N)`) may land BEFORE
    // `verifyBlock` has caught up to N — the contract keeps every replaced
    // set for that. But the prover-side
    // rotation (this call) must NOT land while any OLD-signed key
    // block ≤ N still needs bundling: rotating `prover_bk_set` +
    // `bk_set_commitment_fr` to NEW discards the OLD pubkey table
    // Circuit 1 witness gen needs for those bundles.
    //
    // Threshold: `cursor + stride <= N`. In words: the next key
    // block at height `cursor + stride` is still ≤ N and therefore
    // OLD-signed under `_expectedBkSetFor` — must be bundled before
    // ack. Once `cursor + stride > N`, every OLD-signed key block ≤
    // N has been covered by an on-chain `verifyBlock`, and the
    // prover is free to rotate its in-memory set.
    //
    // Concretely (stride=16):
    //   * N=100, cursor=80: cursor+16=96 ≤ 100 → block. Bundle 96 (OLD-signed)
    //     still pending.
    //   * N=100, cursor=96: cursor+16=112 > 100 → safe. Bundles 80, 96 done; 112 is
    //     post-rotation NEW-signed.
    //   * N=112 (KB boundary), cursor=96: cursor+16=112 ≤ 112 → block. Bundle 112
    //     itself is OLD-signed (`_expectedBkSetFor(112)` returns OLD when
    //     storedLastBkSetUpdateSeqNo == 112).
    //   * N=112, cursor=112: cursor+16=128 > 112 → safe.
    //
    // Idempotent replays (block_seq_no already <= stored cursor) are
    // handled by the no-op branch inside `apply_delta` and must not trip
    // this guard.
    if delta.block_seq_no > state.stored_last_bk_set_update_seq_no
        && state.stored_last_seen_block_seq_no.saturating_add(stride) <= delta.block_seq_no
    {
        return Err(DriverError::AckTooEarly {
            cursor: state.stored_last_seen_block_seq_no,
            rotation_seqno: delta.block_seq_no,
        });
    }
    apply_delta(state, prover_bk_set, bk_set_commitment_fr, delta)
        .map_err(DriverError::StateInconsistent)
}

fn apply_delta(
    state: &mut BridgeState,
    prover_bk_set: &mut ProverBkSet,
    bk_set_commitment_fr: &mut Fr,
    delta: &BkUpdateDelta,
) -> anyhow::Result<()> {
    if delta.block_seq_no <= state.stored_last_bk_set_update_seq_no {
        info!(
            "ack_bk_update: no-op — artifacts.block_seq_no={} <= stored_last_bk_set_update={}",
            delta.block_seq_no, state.stored_last_bk_set_update_seq_no,
        );
        return Ok(());
    }
    state
        .apply_bk_set_update(
            delta.old_bk_set_commitment_be,
            delta.new_bk_set_commitment_be,
            delta.block_seq_no,
        )
        .context("ack_bk_update: apply_bk_set_update failed")?;
    prover_bk_set
        .rotate(
            delta.new_bk_set_commitment_be,
            delta.new_pubkeys.clone(),
            delta.block_seq_no,
        )
        .context("ack_bk_update: prover_bk_set.rotate failed")?;
    // Refresh the cached Fr commitment so subsequent bundle /
    // bk-update proofs use the rotated set. Callers reading the
    // rotated pubkey table go through `prover_bk_set.pubkeys()`
    // — no separate in-memory table to sync any more.
    let (new_fr, _) = poseidon::compute_bk_set_poseidon(&delta.new_pubkeys);
    *bk_set_commitment_fr = new_fr;
    report_bk_set_size(delta.new_pubkeys.len());
    Ok(())
}

/// Keys in the BK set the driver proves with.
const BK_SET_SIZE_METRIC: &str = "relayer_prover_bk_set_size";
/// [`MAX_BK_SET_SIZE`]. Proving stops once the size is above it.
const BK_SET_LIMIT_METRIC: &str = "relayer_prover_bk_set_limit";

fn describe_bk_set_metrics() {
    metrics::describe_gauge!(BK_SET_SIZE_METRIC, "Keys in the BK set the prover holds");
    metrics::describe_gauge!(
        BK_SET_LIMIT_METRIC,
        "Largest BK set the attestation circuits can prove"
    );
}

/// Publish the size of the set the driver has just taken, and say at once when
/// it is above the limit: the first poll that needs a proof may be hours away.
fn report_bk_set_size(size: usize) {
    metrics::gauge!(BK_SET_SIZE_METRIC).set(size as f64);
    metrics::gauge!(BK_SET_LIMIT_METRIC).set(MAX_BK_SET_SIZE as f64);
    if let Err(e) = check_bk_set_size(size) {
        error!("{e}: no bundle and no rotation this set signs can be proven");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::{seed_from_windows, SeedWindows};

    #[test]
    fn seed_policy_explicit_validates_alignment() {
        // Explicit seed must be > 0 and divisible by W*P = 1024 in the
        // default config (P=8 since 2026-08-17, Deploy #7 prep). 2048 is
        // fine; 1025 is not; 0 is not.
        let step = HISTORY_WINDOW_SIZE * crate::THINNING_FACTOR_P;
        assert_eq!(step, 1024);
        // We can't construct a real GqlClient / KeyManager in a unit test,
        // so we only sanity-check the alignment math the ctor uses.
        assert!(2048 % step == 0);
        assert!(1025 % step != 0);
    }

    #[test]
    fn default_config_matches_pre_refactor_constants() {
        let cfg = LiveProverConfig::default();
        // W and P no longer live on cfg (single source of truth in
        // top-level constants). Bundle stride is derived from anchor_mode
        // via AnchorMode::stride().
        assert_eq!(cfg.anchor_mode, crate::AnchorMode::L1);
        assert_eq!(cfg.bundle_stride(), HISTORY_WINDOW_SIZE * crate::THINNING_FACTOR_P);
        assert_eq!(cfg.seed_policy, SeedPolicy::Resume);
        // Blake2b default preserves the AN-opcode-compatible flavour for
        // every caller that doesn't override — both our own daemon and
        // Sergey's `bridge-relayer-daemon` construct via
        // `..Default::default()` today, so the pre-Poseidon behaviour is
        // unchanged.
        assert_eq!(cfg.transcript, TranscriptKind::Blake2b);
    }

    #[test]
    fn finalization_type_maps_from_attestation_evidence_tag() {
        // Structural: the two-way mapping between our public
        // BundleFinalizationType enum and the internal AttestationEvidence
        // path label must not drift.
        assert_eq!(BundleFinalizationType::Primary.as_str(), "primary");
        assert_eq!(BundleFinalizationType::Fallback.as_str(), "fallback");
    }

    #[test]
    fn driver_error_constructors_classify_correctly() {
        // The four site-specific constructors must land on their intended
        // variants so consumers pattern-matching on kind stay in sync with
        // what the poll/ack sites emit. Also confirm the `From<anyhow::Error>`
        // blanket lift routes to `Other` (fallback for `?`-chained internal
        // helpers that don't classify explicitly).
        let src = || anyhow::anyhow!("underlying failure");

        assert!(matches!(
            DriverError::gql_transient(src()),
            DriverError::GqlTransient(_),
        ));
        assert!(matches!(
            DriverError::gql_schema(src()),
            DriverError::GqlSchema(_),
        ));
        assert!(matches!(
            DriverError::proof_gen(42, src()),
            DriverError::ProofGen { seq_no: 42, .. },
        ));
        assert!(matches!(
            DriverError::state_inconsistent(src()),
            DriverError::StateInconsistent(_),
        ));
        // Blanket `From<anyhow::Error>` lift → Other. This is what any
        // `?`-chained internal `anyhow::Result` call collapses to when the
        // site does not classify explicitly.
        let via_from: DriverError = src().into();
        assert!(matches!(via_from, DriverError::Other(_)));
    }

    #[test]
    fn seed_bk_defaults_to_none() {
        assert!(LiveProverConfig::default().seed_bk.is_none());
    }

    #[test]
    fn delta_of_artifacts_keeps_commitments_and_keys() {
        let keys: HashMap<u16, Vec<u8>> = [(3u16, vec![0xab; 48])].into_iter().collect();
        let artifacts = BkUpdateProofArtifacts {
            block_seq_no: 18_000,
            block_height: 18_001,
            last_seen_bk_update_seq_no: 16_384,
            block_id_be: [1; 32],
            fin_type: BundleFinalizationType::Primary,
            old_bk_set_commitment_be: [2; 32],
            new_bk_set_commitment_be: [3; 32],
            merkle_sibling_h01_be: [4; 32],
            merkle_sibling_h4_7_be: [5; 32],
            merkle_sibling_h8_15_be: [6; 32],
            transcript_kind: TranscriptKind::Poseidon,
            attestation_proof: vec![7; 8],
            new_pubkeys: keys.clone(),
            attestation_proof_gen_ms: 9,
        };
        assert_eq!(artifacts.delta(), BkUpdateDelta {
            block_seq_no: 18_000,
            block_height: 18_001,
            old_bk_set_commitment_be: [2; 32],
            new_bk_set_commitment_be: [3; 32],
            new_pubkeys: keys,
        });
    }

    #[test]
    fn seed_with_bk_does_not_need_the_seed_leaf() {
        let (c0, c1) = ([0xc0; 32], [0xc1; 32]);
        // The seed block's leaves carry C0: the leaf check would refuse C1.
        let mut leaves = [[0u8; 32]; crate::block_id_tree::BLOCK_ID_TREE_LEAF_COUNT];
        leaves[2] = c0;
        leaves[3] = c0;
        assert_eq!(
            crate::bootstrap::expected_seed_bk_commitment(&leaves, 16_384, 20_000),
            c0
        );

        let windows = SeedWindows {
            layer_hashes: vec![([0x11; 32], 1), ([0x12; 32], 2)],
            block_height: 16_390,
        };
        let seed = seed_from_windows(windows, 16_384, 2, SeedBk {
            commitment: c1,
            last_bk_set_update_seq_no: 20_000,
        });
        assert_eq!(
            (seed.bk_set_commitment, seed.last_bk_set_update_seq_no),
            (c1, 20_000)
        );
        assert_eq!(
            (seed.block_seq_no, seed.block_height, seed.anchor_level),
            (16_384, 16_390, 2)
        );
        assert_eq!(seed.layer_hashes, vec![([0x11; 32], 1), ([0x12; 32], 2)]);
        assert_eq!(seed.schema_version, crate::bootstrap::SEED_SCHEMA_VERSION);

        let mut state = BridgeState::new(HISTORY_WINDOW_SIZE as usize);
        seed.apply(&mut state).unwrap();
        assert_eq!(state.stored_bk_set_commitment, c1);
        assert_eq!(state.stored_last_bk_set_update_seq_no, 20_000);
        assert_eq!(state.stored_last_seen_block_seq_no, 16_384);
    }

    fn signers(seeds: &[(u16, u64)]) -> HashMap<u16, Vec<u8>> {
        use halo2_base::halo2_proofs::halo2curves::{
            bls12_381::{Fr as BlsScalar, G1},
            group::Curve,
        };
        seeds
            .iter()
            .map(|(i, s)| {
                let point = (G1::generator() * BlsScalar::from(*s)).to_affine();
                (*i, point.to_compressed_be().to_vec())
            })
            .collect()
    }

    /// The BK fields of a warm L2 driver: bundles at 16384, rotations up to
    /// 15000, set `s0`.
    fn warm_bk_fields(s0: &HashMap<u16, Vec<u8>>) -> (BridgeState, ProverBkSet, Fr) {
        let (fr, c0) = poseidon::compute_bk_set_poseidon(s0);
        let mut state = BridgeState::new(HISTORY_WINDOW_SIZE as usize);
        state.initialize_bk_set_commitment(c0).unwrap();
        state
            .append_bundle(&[([0x11; 32], 1), ([0x12; 32], 2)], 16_384, 16_384)
            .unwrap();
        state.anchor_level = 2;
        state.stored_last_bk_set_update_seq_no = 15_000;
        (state, ProverBkSet::from_pubkeys(s0, 15_000), fr)
    }

    #[test]
    fn ack_bk_delta_keeps_the_too_early_gate() {
        let s0 = signers(&[(0, 1), (1, 2)]);
        let s1 = signers(&[(0, 1), (1, 2), (2, 3)]);
        let (c0, c1) = (
            crate::bk_set_replay::commitment(&s0),
            crate::bk_set_replay::commitment(&s1),
        );
        let (mut state, mut set, mut fr) = warm_bk_fields(&s0);
        let stride = crate::AnchorMode::L2.stride();
        let delta = |seq_no: u64| BkUpdateDelta {
            block_seq_no: seq_no,
            block_height: seq_no,
            old_bk_set_commitment_be: c0,
            new_bk_set_commitment_be: c1,
            new_pubkeys: s1.clone(),
        };

        // 16384 + 16384 <= 40000: the key block at 32768 is still signed by s0.
        let err = ack_delta(&mut state, &mut set, &mut fr, stride, &delta(40_000)).unwrap_err();
        assert!(
            matches!(err, DriverError::AckTooEarly {
                cursor: 16_384,
                rotation_seqno: 40_000
            }),
            "{err:?}"
        );
        assert_eq!(
            (
                state.stored_bk_set_commitment,
                state.stored_last_bk_set_update_seq_no
            ),
            (c0, 15_000)
        );
        assert_eq!(
            (set.commitment, set.last_applied_update_seq_no),
            (c0, 15_000)
        );

        ack_delta(&mut state, &mut set, &mut fr, stride, &delta(18_000)).unwrap();
        assert_eq!(
            (
                state.stored_bk_set_commitment,
                state.stored_last_bk_set_update_seq_no
            ),
            (c1, 18_000)
        );
        assert_eq!(
            (set.commitment, set.last_applied_update_seq_no),
            (c1, 18_000)
        );
        assert_eq!(set.pubkeys().unwrap(), s1);
        assert_eq!(fr.to_repr(), c1);

        // The same rotation acked again changes nothing.
        ack_delta(&mut state, &mut set, &mut fr, stride, &delta(18_000)).unwrap();
        assert_eq!(
            (
                state.stored_bk_set_commitment,
                state.stored_last_bk_set_update_seq_no
            ),
            (c1, 18_000)
        );
        assert_eq!(set.last_applied_update_seq_no, 18_000);
    }

    #[test]
    fn a_refused_witness_keeps_the_size_and_names_the_block() {
        let err = DriverError::witness(20_000, check_bk_set_size(301).unwrap_err());
        assert!(
            matches!(err, DriverError::BkSetTooLarge {
                seq_no: 20_000,
                size: 301,
                max: 300
            }),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("301") && msg.contains("300") && msg.contains("20000"), "{msg}");

        let set = signers(&[(0, 1), (1, 2)]);
        let stray = crate::prover::check_signers([0, 9, 7], &set).unwrap_err();
        let err = DriverError::witness(20_000, stray);
        assert!(matches!(err, DriverError::ProofGen { seq_no: 20_000, .. }), "{err:?}");
        assert!(err.to_string().contains("[7, 9]"), "{err}");
    }

    #[test]
    fn genesis_seed_takes_the_bk_fields_from_seed_bk() {
        let c1 = [0xc1; 32];
        let cfg = LiveProverConfig {
            anchor_mode: crate::AnchorMode::L2,
            seed_policy: SeedPolicy::Explicit(0),
            seed_bk: Some(SeedBk {
                commitment: c1,
                last_bk_set_update_seq_no: 20_000,
            }),
            ..Default::default()
        };
        let mut state = BridgeState::new(HISTORY_WINDOW_SIZE as usize);
        let stage = initial_stage(&cfg, &mut state, c1).unwrap();
        assert!(matches!(stage, DriverStage::Steady));
        assert!(state.initialized);
        assert_eq!(state.stored_bk_set_commitment, c1);
        assert_eq!(state.stored_last_bk_set_update_seq_no, 20_000);
        assert_eq!(state.stored_last_seen_block_seq_no, 0);
        assert_eq!(state.anchor_level, 2);

        // Without `seed_bk` the cursor stays where the state had it.
        let cfg = LiveProverConfig {
            seed_bk: None,
            ..cfg
        };
        let mut state = BridgeState::new(HISTORY_WINDOW_SIZE as usize);
        initial_stage(&cfg, &mut state, c1).unwrap();
        assert_eq!(state.stored_bk_set_commitment, c1);
        assert_eq!(state.stored_last_bk_set_update_seq_no, 0);
    }

    #[test]
    fn genesis_seed_refuses_a_seed_bk_of_another_set() {
        let cfg = LiveProverConfig {
            seed_policy: SeedPolicy::Explicit(0),
            seed_bk: Some(SeedBk {
                commitment: [0xc1; 32],
                last_bk_set_update_seq_no: 20_000,
            }),
            ..Default::default()
        };
        let mut state = BridgeState::new(HISTORY_WINDOW_SIZE as usize);
        let err = initial_stage(&cfg, &mut state, [0xc0; 32]).unwrap_err();
        assert!(err.to_string().contains("seed_bk"), "{err}");
        assert!(!state.initialized);
    }
}
