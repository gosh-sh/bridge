//! Relayer main loop.
//!
//! [`Relayer::tick`] is the testable single-step entry point. It:
//!
//! 1. reads the on-chain anchors (+ Check B vs last observed) and, if the
//!    contract is ahead of the live prover (another sender's `verifyBlock`, or
//!    ours whose receipt never came), gives the prover the contract's layer
//!    windows and cursor: it must anchor at the roots the contract has, and the
//!    contract may have none for a boundary that was passed over;
//! 2. **Phase 1** — applies a pending BK-set update (`applyBkSetUpdate`). The
//!    contract keeps every replaced set, so a rotation may land any number of
//!    bundles ahead of the layer cursor. The live prover is acked only once the
//!    next bundle target is above N, so it keeps the outgoing set for blocks
//!    `<= N`.
//! 3. **Phase 2** — hands the prover the rotations the contract already has (N
//!    and below: another relayer applied them, or this one stopped before the
//!    ack) one by one, without proofs, as far as the bundle gate allows; then
//!    fetches the next block and submits `verifyBlock` with the set
//!    `expectedBkSetCommitment(seqNo)` names;
//! 4. on success — acks the live driver (if any) for the bundle and for the
//!    rotations it lets through, runs Check A, persists state.
//!
//! [`Relayer::run_loop`] just calls `tick` in a `loop` with a configurable
//! delay between iterations and a "max ticks" budget for tests.

use std::{path::PathBuf, sync::Arc, time::Duration};

use alloy::primitives::U256;
use bridge_prover_lib::{in_hold_window, next_bundle_boundary, BUNDLE_STRIDE_L1};
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};

use crate::{
    bridge::{
        is_unconfirmed_submit_failure, BkSetUpdateSubmitOutcome, BridgeClient, BridgeOnChainState,
        SubmitOutcome,
    },
    error::RelayerError,
    history_consistency::{check_chain_monotonicity, check_history_consistency},
    source::{AckOutcome, AppliedRotation, BkUpdateSource, BlockSource},
    state::RelayerState,
};

/// How far `last_seen` may move between the remembered snapshot and a fresh
/// read before Check B halts, in bundles of the configured stride
/// ([`Relayer::max_forward_gap`]). Bundles, not seq_nos: the literal 2048 was
/// written when `P` was 4 and the stride 512, so it meant "four bundles"; at
/// `P` = 8 the same literal had quietly become two, and a sibling relayer that
/// advanced three bundles between our ticks halted this one with
/// `HistoryDrift` for no reason.
const MAX_FORWARD_GAP_BUNDLES: u64 = 4;

// The invariant behind the number, checked at build time rather than in a
// test: tolerate at least the three-bundle advance from that finding.
const _: () = assert!(MAX_FORWARD_GAP_BUNDLES >= 3);

/// How long a `_rewound` Check B signal may last before it is reported as
/// drift. Read-after-write lag on a load-balanced RPC lasts seconds; a chain
/// still below our last confirmed write after ten minutes is a reorg that
/// dropped the transaction, or a different chain behind the URL.
const MAX_REWIND_WAIT: Duration = Duration::from_secs(600);

/// Static configuration for one relayer instance.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayerConfig {
    /// On-disk path for `state.json`. Recovery on startup reads this.
    pub state_path: PathBuf,
    /// Interval between attempts in [`Relayer::run_loop`].
    #[serde(default = "default_poll_interval")]
    pub poll_interval: Duration,
    /// Polls with no new bundle, per L1-sized stride, before the wait is
    /// logged as a stall ([`Relayer::polls_before_stall_warn`]). Before
    /// that, every `max_attempts_warn`-th poll logs the wait at INFO.
    /// Doesn't stop the relayer; operator-visible only.
    #[serde(default = "default_max_attempts_warn")]
    pub max_attempts_warn: u32,
    /// After this many consecutive rejections on the same target seqNo,
    /// return [`RelayerError::Stuck`] from `tick()`. The daemon loop
    /// treats `Stuck` as terminal and exits (unlike a normal `Reverted`
    /// which is soft-retried forever under exponential backoff). Applies
    /// to both the verifyBlock lane (`attempts_since_progress`) and the
    /// applyBkSetUpdate lane (`bk_update_attempts_since_progress`).
    #[serde(default = "default_max_attempts_abort")]
    pub max_attempts_abort: u32,
    /// The bridge's bundle stride: 1024 at L1, 16384 at L2. Check B's
    /// forward bound, the set the prover must hold, the deferred ack and the
    /// stall warning all scale with it, so it has no default; each command
    /// takes it from the bridge or the anchor level (see
    /// [`crate::bundle_stride`]).
    pub bundle_stride: u64,
}

fn default_poll_interval() -> Duration {
    Duration::from_secs(2)
}
fn default_max_attempts_warn() -> u32 {
    16
}
fn default_max_attempts_abort() -> u32 {
    3
}

impl RelayerConfig {
    /// Defaults for the rest: 2-second polling, warn after 16 polls without
    /// a bundle per L1-sized stride, hard-abort after 3 rejected
    /// submissions.
    pub fn new(state_path: impl Into<PathBuf>, bundle_stride: u64) -> Self {
        Self {
            state_path: state_path.into(),
            poll_interval: default_poll_interval(),
            max_attempts_warn: default_max_attempts_warn(),
            max_attempts_abort: default_max_attempts_abort(),
            bundle_stride,
        }
    }
}

/// What happened during a single [`Relayer::tick`] call.
#[derive(Clone, Debug)]
pub enum TickOutcome {
    /// A block was successfully submitted and the on-chain anchor moved.
    Verified {
        seq_no: u64,
        new_state: BridgeOnChainState,
        tx_hash: Option<alloy::primitives::B256>,
    },
    /// A BK-set update was applied on-chain.
    BkUpdateApplied {
        seq_no: u64,
        new_state: BridgeOnChainState,
        tx_hash: Option<alloy::primitives::B256>,
    },
    /// `BlockSource` says the next block isn't available yet (and no
    /// BK-update was pending).
    NotYetAvailable { target_seq_no: u64 },
    /// The bridge reverted `verifyBlock`.
    BridgeReverted { target_seq_no: u64, reason: String },
    /// The bridge reverted `applyBkSetUpdate`.
    BkUpdateReverted { seq_no: u64, reason: String },
}

/// Single relayer instance. Holds a block source, a BK-update source, and
/// a [`BridgeClient`]. For the live path both sources are the same
/// [`crate::live_source::LiveBlockSource`]; file-driven tests pair
/// [`crate::source::InMemoryBlockSource`] with
/// [`crate::source::EmptyBkUpdateSource`].
pub struct Relayer<S: BlockSource, U: BkUpdateSource, B: BridgeClient> {
    config: RelayerConfig,
    source: Arc<S>,
    bk_update_source: Arc<U>,
    bridge: Arc<B>,
    state: RelayerState,
    /// When the current run of `_rewound` Check B signals began; `None`
    /// while Check B passes.
    rewound_since: Option<std::time::Instant>,
    /// See [`MAX_REWIND_WAIT`]; [`Relayer::with_max_rewind_wait`] overrides.
    max_rewind_wait: Duration,
}

impl<S: BlockSource, U: BkUpdateSource, B: BridgeClient> Relayer<S, U, B> {
    /// Build a relayer, loading any existing state from disk. If
    /// `state.json` doesn't exist, a fresh [`RelayerState`] is created.
    pub fn new(
        config: RelayerConfig,
        source: Arc<S>,
        bk_update_source: Arc<U>,
        bridge: Arc<B>,
    ) -> Result<Self, RelayerError> {
        let state = RelayerState::load(&config.state_path)?.unwrap_or_default();
        Ok(Self {
            config,
            source,
            bk_update_source,
            bridge,
            state,
            rewound_since: None,
            max_rewind_wait: MAX_REWIND_WAIT,
        })
    }

    /// How long a `_rewound` Check B signal is retried as read-after-write
    /// lag before it is reported as drift. Defaults to [`MAX_REWIND_WAIT`].
    pub fn with_max_rewind_wait(mut self, wait: Duration) -> Self {
        self.max_rewind_wait = wait;
        self
    }

    /// Check B's bound on how far `last_seen` may move between two snapshots:
    /// [`MAX_FORWARD_GAP_BUNDLES`] bundles of the configured stride (4096
    /// seq_nos at L1, 65536 at L2). A sibling relayer, or our own
    /// `verifyBlock` whose receipt we never read, moves it one bundle at a
    /// time. The rotation cursor has no such bound (see
    /// [`check_chain_monotonicity`]).
    pub fn max_forward_gap(&self) -> u64 {
        MAX_FORWARD_GAP_BUNDLES * self.config.bundle_stride.max(1)
    }

    /// Polls with no new bundle before the wait is reported as a stall:
    /// `max_attempts_warn` per L1-sized stride, so 16 at L1 and 256 at L2.
    /// At L2 the next bundle is ~90 minutes of chain time away, and an
    /// ordinary wait between bundles must not read as a stall.
    pub fn polls_before_stall_warn(&self) -> u64 {
        let strides = (self.config.bundle_stride / BUNDLE_STRIDE_L1).max(1);
        u64::from(self.config.max_attempts_warn).saturating_mul(strides)
    }

    /// Read-only access to the persisted state (useful for tests + the
    /// CLI binary's status output).
    pub fn state(&self) -> &RelayerState {
        &self.state
    }

    /// Mutable access for startup drift audit (daemon-live).
    pub fn state_mut(&mut self) -> &mut RelayerState {
        &mut self.state
    }

    /// Access the underlying bridge (lets tests call `read_state` without
    /// going through a full `tick`).
    pub fn bridge(&self) -> &B {
        &self.bridge
    }

    pub fn persist_state(&self) -> Result<(), RelayerError> {
        self.state.save(&self.config.state_path)
    }

    /// One step of the loop. Idempotent in the sense that calling
    /// `tick()` twice in a row when the second call's data isn't
    /// available returns `NotYetAvailable` rather than re-submitting.
    pub async fn tick(&mut self) -> Result<TickOutcome, RelayerError> {
        let on_chain = self.bridge.read_state_pinned().await?;

        // Check B — chain monotonicity vs last observed snapshot, with a
        // forward-gap bound sized to the bundle stride. A `_rewound` drift against our
        // remembered snapshot (populated by a receipt-pinned
        // `read_state_at(receipt.block_number)` after our own last successful
        // submit) is almost always read-after-write staleness on the
        // load-balanced public RPC, so it is retried as `NotYetAvailable`. The
        // reads are at `latest`, not at a finalized block, so a rewind can also
        // be a reorg that dropped our transaction: one that lasts
        // `max_rewind_wait` is reported as drift. Jumps and orphan commitments
        // are reported at once — a stale backend serves an older snapshot, not a
        // different timeline.
        if let Some(remembered) = &self.state.last_observed_on_chain {
            if let Err(drift) =
                check_chain_monotonicity(remembered, &on_chain, self.max_forward_gap())
            {
                if drift.is_transient_rpc_lag() {
                    let since = *self
                        .rewound_since
                        .get_or_insert_with(std::time::Instant::now);
                    if since.elapsed() < self.max_rewind_wait {
                        warn!(
                            ?drift,
                            "transient RPC read-after-write lag — will retry next tick"
                        );
                        return Ok(TickOutcome::NotYetAvailable {
                            target_seq_no: remembered.last_seen_block_seq_no.saturating_add(1),
                        });
                    }
                    error!(
                        ?drift,
                        for_secs = since.elapsed().as_secs(),
                        "chain still below our last confirmed write — not RPC lag (a reorg that \
                         dropped our transaction?)"
                    );
                    return Err(RelayerError::other(format!(
                        "chain drift: {drift} (for {} s)",
                        since.elapsed().as_secs()
                    )));
                }
                error!(?drift, "chain monotonicity drift — halting");
                return Err(RelayerError::other(format!("chain drift: {drift}")));
            }
        }
        self.rewound_since = None;

        if let Some(local_last) = self.state.last_processed_seqno {
            if local_last > on_chain.last_seen_block_seq_no {
                warn!(
                    local = local_last,
                    on_chain = on_chain.last_seen_block_seq_no,
                    "local state is ahead of bridge — assuming chain rolled back / wrong endpoint",
                );
            }
        }

        if !self.catch_up_bundles(&on_chain).await? {
            return Ok(TickOutcome::NotYetAvailable {
                target_seq_no: on_chain.last_seen_block_seq_no.saturating_add(1),
            });
        }

        // ── Phase 1: apply the next rotation as soon as the prover has its
        // proof. The contract keeps every replaced set, so a rotation may
        // land any number of bundles ahead of the layer cursor. The prover
        // holds one set and proves the next rotation only after it has taken
        // this one, so rotations still reach the contract one at a time.
        let bk_target = on_chain.last_bk_set_update_seq_no.saturating_add(1);
        if let Some(upd) = self.bk_update_source.fetch_bk_update(bk_target).await? {
            if upd.old_commitment_l2 != on_chain.bk_set_commitment {
                self.state.record_bk_update_attempt(upd.block_seq_no);
                self.persist_state()?;
                return Ok(TickOutcome::BkUpdateReverted {
                    seq_no: upd.block_seq_no,
                    reason: format!(
                        "off-chain old_commitment {:#x} != on-chain {:#x}",
                        upd.old_commitment_l2, on_chain.bk_set_commitment
                    ),
                });
            }
            match self.bridge.submit_bk_set_update(&upd).await? {
                BkSetUpdateSubmitOutcome::Applied {
                    new_state,
                    tx_hash,
                } => {
                    // Keep the prover on the outgoing set until the
                    // next bundle target is above N. Ack the just-
                    // applied seq, not an unpinned `last_bk` read.
                    // A cursor still behind N is not a failed tick: the
                    // next one brings it up to the contract's.
                    if self.try_ack_rotation(&new_state, upd.block_seq_no).await? {
                        self.after_ack_consistency(upd.block_seq_no, &new_state)
                            .await?;
                    }
                    self.state.record_bk_update_progress(upd.block_seq_no);
                    self.state.last_observed_on_chain = Some(new_state.clone());
                    self.persist_state()?;
                    info!(
                        seq_no = upd.block_seq_no,
                        tx = ?tx_hash,
                        "bk-set update applied",
                    );
                    return Ok(TickOutcome::BkUpdateApplied {
                        seq_no: upd.block_seq_no,
                        new_state,
                        tx_hash,
                    });
                },
                BkSetUpdateSubmitOutcome::Reverted {
                    reason,
                } if is_unconfirmed_submit_failure(&reason) => {
                    // The RPC refused or lost the request, or the receipt
                    // never came: the rotation may have landed. The next
                    // tick re-reads the chain (Check B accepts a landed
                    // rotation, and Phase 2 acks the prover for it).
                    warn!(
                        seq_no = upd.block_seq_no,
                        reason = %reason,
                        "bk-set update not confirmed — RPC failure, not counted toward the \
                         abort threshold",
                    );
                    return Ok(TickOutcome::BkUpdateReverted {
                        seq_no: upd.block_seq_no,
                        reason,
                    });
                },
                BkSetUpdateSubmitOutcome::Reverted {
                    reason,
                } => {
                    // Keep pending so next tick retries the same update,
                    // with its proof aggregated again: the contract saw
                    // this one and refused it.
                    self.state.record_bk_update_attempt(upd.block_seq_no);
                    self.persist_state()?;
                    self.bk_update_source
                        .discard_rejected_bk_update_proof(upd.block_seq_no)
                        .await;
                    warn!(
                        seq_no = upd.block_seq_no,
                        reason = %reason,
                        "bk-set update reverted",
                    );
                    if self.state.bk_update_attempts_since_progress
                        >= self.config.max_attempts_abort
                    {
                        return Err(RelayerError::Stuck {
                            seq_no: upd.block_seq_no,
                            attempts: self.state.bk_update_attempts_since_progress,
                            reason: format!("applyBkSetUpdate: {reason}"),
                        });
                    }
                    return Ok(TickOutcome::BkUpdateReverted {
                        seq_no: upd.block_seq_no,
                        reason,
                    });
                },
            }
        }

        // ── Phase 2: verifyBlock lane ────────────────────────────────
        // First the rotations the contract already has, as far as the gate
        // allows, so that by the bundle's ack N is the one left pending.
        self.catch_up_applied_rotations(&on_chain).await?;
        let target = on_chain.last_seen_block_seq_no.saturating_add(1);

        debug!(target_seq_no = target, "fetching block");
        let block = match self.source.fetch(target).await? {
            Some(b) => b,
            None => {
                // Waiting for the next bundle is the normal state between
                // bundles: a poll, not an attempt. Say so at INFO every
                // `max_attempts_warn` polls; warn only once the wait runs
                // well past a bundle interval.
                self.state.record_poll(target);
                self.persist_state()?;
                let polls = self.state.polls_since_progress;
                if u64::from(polls) >= self.polls_before_stall_warn() {
                    warn!(
                        seqno = target,
                        polls,
                        "no new bundle for much longer than a bundle interval; check the prover \
                         and the chain",
                    );
                } else if polls.is_multiple_of(self.config.max_attempts_warn) {
                    info!(seqno = target, polls, "waiting for the next bundle");
                }
                return Ok(TickOutcome::NotYetAvailable {
                    target_seq_no: target,
                });
            },
        };

        // The source may fall forward to the next available key-block proof
        // (`>= target`), since AN emits proofs only for 512-spaced key
        // blocks. A block *behind* the cursor is still a real error.
        if block.block_seq_no < target {
            return Err(RelayerError::SeqNoMismatch {
                requested: target,
                got: block.block_seq_no,
            });
        }
        let seq_no = block.block_seq_no;
        block.validate_shape()?;

        // Storage v2.0 (2026-08-04): compare against the per-layer anchor
        // pick, not the immutable genesis seed. The prover derives
        // `block.prev_max_level_layer_hash` from
        // `min(num_layers, highest_active_layer)`; the contract's
        // `expectedPrevAnchor(num_layers)` mirrors that exactly.
        let chain_anchor = self.bridge.expected_prev_anchor(block.num_layers).await?;
        if block.prev_max_level_layer_hash != chain_anchor {
            self.state.record_attempt(target);
            self.persist_state()?;
            return Ok(TickOutcome::BridgeReverted {
                target_seq_no: target,
                reason: format!(
                    "off-chain prev_max_level_layer_hash {:#x} != on-chain \
                     expectedPrevAnchor({})={:#x}",
                    block.prev_max_level_layer_hash, block.num_layers, chain_anchor
                ),
            });
        }
        let expected_bk = self.bridge.expected_bk_set(block.block_seq_no).await?;
        if block.bk_set_commitment != expected_bk {
            self.state.record_attempt(target);
            self.persist_state()?;
            return Ok(TickOutcome::BridgeReverted {
                target_seq_no: target,
                reason: format!(
                    "off-chain bk_set_commitment {:#x} != expected {:#x}",
                    block.bk_set_commitment, expected_bk
                ),
            });
        }

        match self.bridge.submit_block(&block).await? {
            SubmitOutcome::Verified {
                new_state,
                tx_hash,
            } => {
                self.source.ack_last_bundle(seq_no).await?;
                self.catch_up_applied_rotations(&new_state).await?;
                self.after_ack_consistency(seq_no, &new_state).await?;
                self.state.record_progress(seq_no);
                self.state.last_observed_on_chain = Some(new_state.clone());
                self.persist_state()?;
                info!(
                    seq_no,
                    target,
                    fin_type = ?block.fin_type,
                    num_layers = block.num_layers,
                    tx = ?tx_hash,
                    "verified",
                );
                Ok(TickOutcome::Verified {
                    seq_no,
                    new_state,
                    tx_hash,
                })
            },
            SubmitOutcome::Reverted {
                reason,
            } if is_unconfirmed_submit_failure(&reason) => {
                // The RPC refused or lost the request, or the receipt never
                // came: the transaction may have landed. The next tick
                // re-reads the chain.
                warn!(
                    seq_no = target,
                    reason = %reason,
                    "verifyBlock not confirmed — RPC failure, not counted toward the abort \
                     threshold",
                );
                Ok(TickOutcome::BridgeReverted {
                    target_seq_no: target,
                    reason,
                })
            },
            SubmitOutcome::Reverted {
                reason,
            } => {
                self.state.record_attempt(target);
                self.persist_state()?;
                // The contract saw this proof and refused it: the retry
                // aggregates it again.
                self.source.discard_rejected_proof(seq_no).await;
                warn!(
                    seq_no = target,
                    attempts = self.state.attempts_since_progress,
                    reason = %reason,
                    "bridge reverted",
                );
                if self.state.attempts_since_progress >= self.config.max_attempts_abort {
                    return Err(RelayerError::Stuck {
                        seq_no: target,
                        attempts: self.state.attempts_since_progress,
                        reason: format!("verifyBlock: {reason}"),
                    });
                }
                Ok(TickOutcome::BridgeReverted {
                    target_seq_no: target,
                    reason,
                })
            },
        }
    }

    /// The live prover may rotate once the next bundle it would prove
    /// is signed by the new set (`seq > N`).
    fn prover_rotation_may_ack(on_chain: &BridgeOnChainState, stride: u64) -> bool {
        let n = on_chain.last_bk_set_update_seq_no;
        n != 0 && !in_hold_window(on_chain.last_seen_block_seq_no, n, stride)
    }

    /// BK set the prover must hold: the one that signs the next bundle. Its
    /// rotation cursor is known from the contract only outside the hold
    /// window; inside it the set comes from `expectedBkSetCommitment`, and
    /// with several rotations ahead it is not the one N replaced.
    fn expected_prover_bk(
        on_chain: &BridgeOnChainState,
        stride: u64,
    ) -> Result<(U256, Option<u64>), RelayerError> {
        let n = on_chain.last_bk_set_update_seq_no;
        if !in_hold_window(on_chain.last_seen_block_seq_no, n, stride) {
            return Ok((on_chain.bk_set_commitment, Some(n)));
        }
        let held = on_chain.next_bundle_bk_set_commitment.ok_or_else(|| {
            RelayerError::other("bridge state was read without the BK set of the next bundle")
        })?;
        Ok((held, None))
    }

    /// Whether the prover may take rotation `r`, already applied on the
    /// contract, now. Below N it waits until its own next bundle is past `r`,
    /// as the driver does: the bundles signed by the set before `r` come
    /// first. At N the contract's cursor decides, as for a rotation this
    /// relayer applied.
    fn applied_rotation_may_ack(
        local_last_seen: u64,
        on_chain: &BridgeOnChainState,
        r: u64,
        stride: u64,
    ) -> bool {
        match r.cmp(&on_chain.last_bk_set_update_seq_no) {
            std::cmp::Ordering::Less => next_bundle_boundary(local_last_seen, stride) > r,
            std::cmp::Ordering::Equal => Self::prover_rotation_may_ack(on_chain, stride),
            std::cmp::Ordering::Greater => false,
        }
    }

    /// The contract, applying N, stored the set after it and retired the set
    /// before it (`storedPrevBkSetCommitment`). A rotation at N that leads
    /// between other sets means the prover follows another BK-set history.
    fn check_rotation_at_n(
        rotation: &AppliedRotation,
        on_chain: &BridgeOnChainState,
    ) -> Result<(), RelayerError> {
        if rotation.new_commitment == on_chain.bk_set_commitment
            && rotation.old_commitment == on_chain.prev_bk_set_commitment
        {
            return Ok(());
        }
        Err(RelayerError::BkSetDiverged {
            seq_no: rotation.seq_no,
            reason: format!(
                "the prover's rotation leads {:#x} -> {:#x}, the bridge stores \
                 storedPrevBkSetCommitment {:#x} -> storedBkSetCommitment {:#x}",
                rotation.old_commitment,
                rotation.new_commitment,
                on_chain.prev_bk_set_commitment,
                on_chain.bk_set_commitment
            ),
        })
    }

    /// Give a prover whose bundle cursor is behind the contract the contract's
    /// layer windows and cursor. The BK set it holds is left to the rotation
    /// steps of the tick: `verifyBlock` checks a bundle against the set that
    /// signed it, so a rotation below the new cursor that replaces the set is
    /// on the contract already ([`Self::catch_up_applied_rotations`]), and
    /// one that keeps the set can still be proven and applied.
    ///
    /// `false`: the two reads saw the contract at different bundles (it moved,
    /// or a load-balanced RPC answered from a lagging backend), and the next
    /// tick tries again.
    async fn catch_up_bundles(
        &mut self,
        on_chain: &BridgeOnChainState,
    ) -> Result<bool, RelayerError> {
        let Some(local) = self.source.driver_snapshot().await else {
            return Ok(true);
        };
        // A prover still waiting for its seed block has no windows to replace.
        if !local.initialized
            || local.stored_last_seen_block_seq_no >= on_chain.last_seen_block_seq_no
        {
            return Ok(true);
        }
        let contract = self.bridge.read_full_state().await?;
        if contract.last_seen_block_seq_no != on_chain.last_seen_block_seq_no {
            info!(
                on_chain = on_chain.last_seen_block_seq_no,
                full_state = contract.last_seen_block_seq_no,
                "the bridge moved between two reads; reading it again next tick"
            );
            return Ok(false);
        }
        self.source.adopt_contract_windows(&contract).await?;
        // The bridge moved on: the refusals so far were about bundles it is
        // past, and Check B measures the next jump from here.
        self.state.record_progress(contract.last_seen_block_seq_no);
        self.state.last_observed_on_chain = Some(on_chain.clone());
        self.persist_state()?;
        info!(
            from = local.stored_last_seen_block_seq_no,
            to = contract.last_seen_block_seq_no,
            "the bridge is ahead of the prover: took its layer windows and cursor"
        );
        Ok(true)
    }

    /// Hand the prover, one by one, the rotations the contract has already
    /// applied (N and below), without proofs, until none is left or the
    /// gate holds one back. The held one stays pending: usually N in the
    /// hold window, acked after the bundle that opens it. A prover whose
    /// bundle cursor is still behind the rotation refuses it
    /// ([`RelayerError::is_rotation_ack_waiting`]); that ends the loop, not
    /// the tick.
    async fn catch_up_applied_rotations(
        &self,
        on_chain: &BridgeOnChainState,
    ) -> Result<(), RelayerError> {
        let n = on_chain.last_bk_set_update_seq_no;
        let mut taken: Option<u64> = None;
        while let Some(rotation) = self.bk_update_source.next_applied_rotation(n).await? {
            // Each pass takes a later rotation; a source offering one it has
            // already handed over would spin here forever.
            if taken.is_some_and(|t| rotation.seq_no <= t) {
                warn!(
                    rotation = rotation.seq_no,
                    "rotation source offered a rotation the prover has already taken"
                );
                return Ok(());
            }
            if rotation.seq_no == n {
                Self::check_rotation_at_n(&rotation, on_chain)?;
            }
            let local_last_seen = match self.source.driver_snapshot().await {
                Some(state) => state.stored_last_seen_block_seq_no,
                None => on_chain.last_seen_block_seq_no,
            };
            let stride = self.config.bundle_stride;
            if !Self::applied_rotation_may_ack(local_last_seen, on_chain, rotation.seq_no, stride) {
                debug!(
                    rotation = rotation.seq_no,
                    last_bk = n,
                    local_last_seen,
                    "applied rotation waits for its bundle gate"
                );
                return Ok(());
            }
            match self
                .bk_update_source
                .ack_last_bk_update(rotation.seq_no)
                .await
            {
                Ok(AckOutcome::Acked | AckOutcome::AlreadyApplied) => {
                    info!(
                        rotation = rotation.seq_no,
                        last_bk = n,
                        "prover took a rotation already on the contract"
                    );
                    taken = Some(rotation.seq_no);
                },
                Ok(AckOutcome::NothingPending) => {
                    warn!(
                        rotation = rotation.seq_no,
                        "rotation source offered a rotation it then had no pending copy of"
                    );
                    return Ok(());
                },
                Err(e) if e.is_rotation_ack_waiting() => {
                    info!(
                        rotation = rotation.seq_no,
                        local_last_seen,
                        "rotation is on the contract; the local bundle cursor is behind it, so \
                         the ack waits for the next tick to bring the cursor up"
                    );
                    return Ok(());
                },
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Phase 1: ack the rotation this relayer just applied when the chain
    /// says the next bundle is past N. A prover whose bundle cursor is
    /// still behind N returns [`RelayerError::is_rotation_ack_waiting`];
    /// that is not a failed tick. The next one brings the cursor up to the
    /// contract's ([`Self::catch_up_bundles`]) and rotates. Returns
    /// whether the prover holds the rotation now (`Acked` or
    /// `AlreadyApplied`).
    async fn try_ack_rotation(
        &self,
        on_chain: &BridgeOnChainState,
        seq_no: u64,
    ) -> Result<bool, RelayerError> {
        if !Self::prover_rotation_may_ack(on_chain, self.config.bundle_stride) {
            return Ok(false);
        }
        match self.bk_update_source.ack_last_bk_update(seq_no).await {
            Ok(AckOutcome::Acked | AckOutcome::AlreadyApplied) => Ok(true),
            Ok(AckOutcome::NothingPending) => Ok(false),
            Err(e) if e.is_rotation_ack_waiting() => {
                info!(
                    rotation = seq_no,
                    chain_last_seen = on_chain.last_seen_block_seq_no,
                    "rotation is on the contract; the local bundle cursor is behind it, so the \
                     ack waits for the next tick to bring the cursor up"
                );
                Ok(false)
            },
            Err(e) => Err(e),
        }
    }

    async fn after_ack_consistency(
        &self,
        seq_no: u64,
        actual: &BridgeOnChainState,
    ) -> Result<(), RelayerError> {
        let Some(expected) = self.source.driver_snapshot().await else {
            return Ok(());
        };
        let (want_bk, want_last_bk) = Self::expected_prover_bk(actual, self.config.bundle_stride)?;
        if let Err(drift) =
            check_history_consistency(&expected, actual, Some((want_bk, want_last_bk)))
        {
            error!(
                seq_no,
                ?drift,
                "contract/driver global-history-data drift — halting"
            );
            return Err(RelayerError::other(format!("drift: {drift}")));
        }
        Ok(())
    }

    /// Convenience: tick repeatedly with `poll_interval` between
    /// iterations, until `max_ticks` is reached or `should_stop` returns
    /// `true`. Used by the CLI binary; tests prefer to call `tick()`
    /// directly.
    pub async fn run_loop(
        &mut self,
        max_ticks: usize,
        mut should_stop: impl FnMut(&TickOutcome) -> bool,
    ) -> Result<Vec<TickOutcome>, RelayerError> {
        let mut history = Vec::with_capacity(max_ticks);
        for _ in 0..max_ticks {
            let outcome = self.tick().await?;
            let stop = should_stop(&outcome);
            history.push(outcome);
            if stop {
                break;
            }
            tokio::time::sleep(self.config.poll_interval).await;
        }
        Ok(history)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests — drive the loop end-to-end against MockBridgeClient
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy::primitives::{Bytes, U256};
    use bridge_prover_lib::bridge_state::EthBridgeContractState;
    use tempfile::tempdir;

    use super::*;
    use crate::{
        bridge::{BridgeClient, MockBridgeClient},
        daemon::{BackoffConfig, RelayerMetrics},
        source::{
            AckOutcome, AppliedRotation, BkUpdateSource, BlockSource, EmptyBkUpdateSource,
            InMemoryBlockSource,
        },
        types::{AnBlockData, BkSetUpdateData, FinalizationType, MAX_LAYER_HASHES},
    };

    const BK: u64 = 0xBE5E7;

    fn block(seq: u64, prev_anchor: U256) -> AnBlockData {
        let mut layer_hashes = [U256::ZERO; MAX_LAYER_HASHES];
        layer_hashes[0] = U256::from(seq * 100 + 1);
        AnBlockData {
            fin_type: if seq.is_multiple_of(3) {
                FinalizationType::Fallback
            } else {
                FinalizationType::Primary
            },
            block_id: U256::from(seq),
            bk_set_commitment: U256::from(BK),
            block_seq_no: seq,
            num_layers: 1,
            layer_hashes,
            prev_max_level_layer_hash: prev_anchor,
            attestation_proof: Bytes::from(vec![0u8; 32]),
            layer_hashes_proof: Bytes::from(vec![0u8; 32]),
        }
    }

    fn make_relayer(
        source: Arc<InMemoryBlockSource>,
        bridge: Arc<MockBridgeClient>,
        state_path: PathBuf,
    ) -> Relayer<InMemoryBlockSource, EmptyBkUpdateSource, MockBridgeClient> {
        let cfg = RelayerConfig {
            state_path,
            poll_interval: Duration::from_millis(0),
            max_attempts_warn: 16,
            // Tests want soft-retry: assertions inspect state after long
            // revert streaks and would trip the abort gate.
            max_attempts_abort: u32::MAX,
            bundle_stride: BUNDLE_STRIDE_L1,
        };
        Relayer::new(cfg, source, Arc::new(EmptyBkUpdateSource), bridge).unwrap()
    }

    #[tokio::test]
    async fn tick_advances_through_five_blocks() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let source = Arc::new(InMemoryBlockSource::new());

        let mut anchor = U256::ZERO;
        for seq in 1..=5 {
            let b = block(seq, anchor);
            anchor = b.next_anchor();
            source.insert(b);
        }

        let mut relayer = make_relayer(
            source.clone(),
            bridge.clone(),
            dir.path().join("state.json"),
        );
        for seq in 1..=5 {
            match relayer.tick().await.unwrap() {
                TickOutcome::Verified {
                    seq_no,
                    new_state,
                    ..
                } => {
                    assert_eq!(seq_no, seq);
                    assert_eq!(new_state.last_seen_block_seq_no, seq);
                },
                other => panic!("expected Verified at seq {seq}, got {other:?}"),
            }
        }
        assert_eq!(bridge.accepted_count(), 5);
        assert_eq!(relayer.state().last_processed_seqno, Some(5));
        assert_eq!(relayer.state().attempts_since_progress, 0);
    }

    /// A source whose driver has no snapshot until a bundle is acked, then
    /// reports a BK-set commitment the contract does not hold.
    struct DriftsAfterAck {
        inner: InMemoryBlockSource,
        acked: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl BlockSource for DriftsAfterAck {
        async fn fetch(&self, target: u64) -> Result<Option<AnBlockData>, RelayerError> {
            self.inner.fetch(target).await
        }

        async fn ack_last_bundle(&self, seq_no: u64) -> Result<(), RelayerError> {
            self.acked
                .store(seq_no, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn driver_snapshot(&self) -> Option<bridge_prover_lib::bridge_state::BridgeState> {
            let acked = self.acked.load(std::sync::atomic::Ordering::SeqCst);
            if acked == 0 {
                return None;
            }
            let mut s = bridge_prover_lib::bridge_state::BridgeState::new(4);
            s.stored_last_seen_block_seq_no = acked;
            s.stored_bk_set_commitment = U256::from(BK + 1).to_le_bytes();
            Some(s)
        }
    }

    #[tokio::test]
    async fn tick_fails_when_the_driver_disagrees_with_the_contract_after_a_verified_bundle() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let source = Arc::new(DriftsAfterAck {
            inner: InMemoryBlockSource::new(),
            acked: std::sync::atomic::AtomicU64::new(0),
        });
        source.inner.insert(block(1, U256::ZERO));
        let cfg = RelayerConfig {
            state_path: dir.path().join("state.json"),
            poll_interval: Duration::from_millis(0),
            max_attempts_warn: 16,
            max_attempts_abort: u32::MAX,
            bundle_stride: BUNDLE_STRIDE_L1,
        };
        let mut r =
            Relayer::new(cfg, source, Arc::new(EmptyBkUpdateSource), bridge.clone()).unwrap();
        let err = r
            .tick()
            .await
            .expect_err("the consistency check must run after a verified bundle");
        assert!(err.to_string().contains("drift"), "got {err}");
        assert_eq!(bridge.accepted_count(), 1, "the bundle itself was accepted");
    }

    #[tokio::test]
    async fn tick_returns_not_yet_available_when_source_empty() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let source = Arc::new(InMemoryBlockSource::new());
        let mut relayer = make_relayer(
            source.clone(),
            bridge.clone(),
            dir.path().join("state.json"),
        );

        match relayer.tick().await.unwrap() {
            TickOutcome::NotYetAvailable {
                target_seq_no,
            } => assert_eq!(target_seq_no, 1),
            other => panic!("expected NotYetAvailable, got {other:?}"),
        }
        assert_eq!(bridge.accepted_count(), 0);
        assert_eq!(relayer.state().last_processed_seqno, None);
        assert_eq!(relayer.state().last_attempt_seqno, Some(1));
        assert_eq!(relayer.state().polls_since_progress, 1);
        assert_eq!(relayer.state().attempts_since_progress, 0);

        source.insert(block(1, U256::ZERO));
        match relayer.tick().await.unwrap() {
            TickOutcome::Verified {
                seq_no, ..
            } => assert_eq!(seq_no, 1),
            other => panic!("expected Verified, got {other:?}"),
        }
        assert_eq!(relayer.state().attempts_since_progress, 0);
    }

    #[tokio::test]
    async fn tick_handles_verifier_rejection_then_recovers() {
        let dir = tempdir().unwrap();
        let verifier = Arc::new(|b: &AnBlockData| b.block_seq_no != 2);
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            verifier,
        ));
        let source = Arc::new(InMemoryBlockSource::new());

        let mut anchor = U256::ZERO;
        for seq in 1..=3 {
            let b = block(seq, anchor);
            anchor = b.next_anchor();
            source.insert(b);
        }

        let mut relayer = make_relayer(
            source.clone(),
            bridge.clone(),
            dir.path().join("state.json"),
        );

        assert!(matches!(
            relayer.tick().await.unwrap(),
            TickOutcome::Verified {
                seq_no: 1,
                ..
            }
        ));
        match relayer.tick().await.unwrap() {
            TickOutcome::BridgeReverted {
                target_seq_no,
                reason,
            } => {
                assert_eq!(target_seq_no, 2);
                assert!(
                    reason.contains("AttestationProofRejected")
                        || reason.contains("LayerHashesProofRejected")
                );
            },
            other => panic!("expected revert, got {other:?}"),
        }
        assert_eq!(relayer.state().last_processed_seqno, Some(1));
        assert_eq!(relayer.state().last_attempt_seqno, Some(2));
        assert!(relayer.state().attempts_since_progress >= 1);
    }

    #[tokio::test]
    async fn restart_resumes_from_persisted_state_and_on_chain_anchor() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("state.json");

        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let source = Arc::new(InMemoryBlockSource::new());

        let mut anchor = U256::ZERO;
        for seq in 1..=4 {
            let b = block(seq, anchor);
            anchor = b.next_anchor();
            source.insert(b);
        }

        {
            let mut r = make_relayer(source.clone(), bridge.clone(), state_path.clone());
            assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
                seq_no: 1,
                ..
            }));
            assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
                seq_no: 2,
                ..
            }));
        }

        let mut r2 = make_relayer(source, bridge.clone(), state_path);
        assert_eq!(r2.state().last_processed_seqno, Some(2));

        assert!(matches!(r2.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 3,
            ..
        }));
        assert!(matches!(r2.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 4,
            ..
        }));

        assert_eq!(bridge.accepted_count(), 4);
        assert_eq!(r2.state().last_processed_seqno, Some(4));
    }

    #[tokio::test]
    async fn run_loop_stops_when_should_stop_returns_true() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let source = Arc::new(InMemoryBlockSource::new());
        let mut anchor = U256::ZERO;
        for seq in 1..=5 {
            let b = block(seq, anchor);
            anchor = b.next_anchor();
            source.insert(b);
        }
        let mut r = make_relayer(source, bridge.clone(), dir.path().join("state.json"));

        let history = r
            .run_loop(10, |outcome| {
                matches!(outcome, TickOutcome::Verified {
                    seq_no: 3,
                    ..
                })
            })
            .await
            .unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(bridge.accepted_count(), 3);
    }

    struct OneShotBkUpdate {
        upd: std::sync::Mutex<Option<BkSetUpdateData>>,
        acks: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl BkUpdateSource for OneShotBkUpdate {
        /// Like the live source, a rotation below `target` is on the
        /// contract already and is not served again.
        async fn fetch_bk_update(
            &self,
            target: u64,
        ) -> Result<Option<BkSetUpdateData>, RelayerError> {
            Ok(self
                .upd
                .lock()
                .unwrap()
                .clone()
                .filter(|u| u.block_seq_no >= target))
        }

        async fn ack_last_bk_update(&self, seq_no: u64) -> Result<AckOutcome, RelayerError> {
            let mut g = self.upd.lock().unwrap();
            if g.as_ref().is_some_and(|u| u.block_seq_no == seq_no) {
                *g = None;
                self.acks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(AckOutcome::Acked);
            }
            Ok(AckOutcome::NothingPending)
        }
    }

    fn dummy_update(seq: u64, last_seen: u64) -> BkSetUpdateData {
        BkSetUpdateData {
            fin_type: FinalizationType::Primary,
            block_id: U256::from(seq),
            block_seq_no: seq,
            attestation_last_seen: last_seen,
            old_commitment_l2: U256::from(BK),
            new_commitment_l3: U256::from(0xC0FFEEu64),
            sibling_h01: [0u8; 32],
            sibling_h4_7: [0u8; 32],
            sibling_h8_15: [0u8; 32],
            attestation_proof: Bytes::from(vec![0u8; 32]),
        }
    }

    #[tokio::test]
    async fn tick_applies_rotation_ahead_of_cursor_then_verifies() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let source = Arc::new(InMemoryBlockSource::new());
        let mut anchor = U256::ZERO;
        for seq in 1..=3 {
            let b = block(seq, anchor);
            anchor = b.next_anchor();
            source.insert(b);
        }
        let bk = Arc::new(OneShotBkUpdate {
            upd: std::sync::Mutex::new(Some(dummy_update(3, 0))),
            acks: std::sync::atomic::AtomicU64::new(0),
        });
        let cfg = RelayerConfig {
            state_path: dir.path().join("state.json"),
            poll_interval: Duration::from_millis(0),
            max_attempts_warn: 16,
            max_attempts_abort: u32::MAX,
            bundle_stride: BUNDLE_STRIDE_L1,
        };
        let mut r = Relayer::new(cfg, source, bk.clone(), bridge.clone()).unwrap();

        // First rotation may apply before any verifyBlock. Blocks 1..=3
        // are then accepted under the previous commitment.
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 3,
                ..
            }
        ));
        assert_eq!(
            bridge.read_state().await.unwrap().last_bk_set_update_seq_no,
            3
        );
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 1,
            ..
        }));
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 2,
            ..
        }));
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 3,
            ..
        }));
        assert_eq!(r.state().bk_update_attempts_since_progress, 0);
        // N=3, next L1 bundle is 1024 > 3, so the prover may rotate now.
        assert_eq!(bk.acks.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tick_defers_prover_ack_while_next_bundle_at_or_below_n() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let source = Arc::new(InMemoryBlockSource::new());
        let mut anchor = U256::ZERO;
        for seq in 1..=3 {
            let b = block(seq, anchor);
            anchor = b.next_anchor();
            source.insert(b);
        }
        // Rotation past the next L1 bundle (1024). The prover must keep
        // the outgoing set until that bundle is proven.
        let bk = Arc::new(OneShotBkUpdate {
            upd: std::sync::Mutex::new(Some(dummy_update(2000, 0))),
            acks: std::sync::atomic::AtomicU64::new(0),
        });
        let cfg = RelayerConfig {
            state_path: dir.path().join("state.json"),
            poll_interval: Duration::from_millis(0),
            max_attempts_warn: 16,
            max_attempts_abort: u32::MAX,
            bundle_stride: BUNDLE_STRIDE_L1,
        };
        let mut r = Relayer::new(cfg, source, bk.clone(), bridge.clone()).unwrap();

        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 2000,
                ..
            }
        ));
        assert_eq!(bk.acks.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 1,
            ..
        }));
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 2,
            ..
        }));
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 3,
            ..
        }));
        assert_eq!(
            bk.acks.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "next bundle 1024 is still <= 2000"
        );
    }

    /// The rotation [`FakeProver`] holds between its poll and its ack.
    #[derive(Clone)]
    enum FakePending {
        Proven(BkSetUpdateData),
        Applied(AppliedRotation),
    }

    impl FakePending {
        fn rotation(&self) -> AppliedRotation {
            match self {
                FakePending::Proven(u) => AppliedRotation {
                    seq_no: u.block_seq_no,
                    old_commitment: u.old_commitment_l2,
                    new_commitment: u.new_commitment_l3,
                },
                FakePending::Applied(r) => *r,
            }
        }
    }

    /// Shared fake prover: one signer set, a stride, queued rotations.
    /// Serves a boundary only when the block was signed by the set it holds.
    ///
    /// Like the live source it holds one pending rotation. `queued` rotations
    /// are proven when served (`proofs` counts them); `applied` ones are on
    /// the contract already and come back as deltas without a proof. Like the
    /// live driver it refuses a rotation ack while a bundle signed by the
    /// outgoing set is still owed (`AckTooEarly`), and its snapshot carries the
    /// cursors Check A compares. `events` records, in order, every bundle and
    /// rotation the prover took and every cursor it adopted from the contract.
    struct FakeProver {
        stride: u64,
        current_bk: std::sync::Mutex<U256>,
        last_bk: std::sync::atomic::AtomicU64,
        local_last_seen: std::sync::atomic::AtomicU64,
        pending: std::sync::Mutex<Option<FakePending>>,
        queued: std::sync::Mutex<Vec<BkSetUpdateData>>,
        applied: std::sync::Mutex<Vec<(u64, U256, U256)>>,
        blocks: std::sync::Mutex<std::collections::BTreeMap<u64, AnBlockData>>,
        acks: std::sync::atomic::AtomicU64,
        proofs: std::sync::atomic::AtomicU64,
        events: std::sync::Mutex<Vec<(&'static str, u64)>>,
    }

    impl FakeProver {
        fn new(stride: u64, genesis: U256) -> Self {
            Self {
                stride,
                current_bk: std::sync::Mutex::new(genesis),
                last_bk: std::sync::atomic::AtomicU64::new(0),
                local_last_seen: std::sync::atomic::AtomicU64::new(0),
                pending: std::sync::Mutex::new(None),
                queued: std::sync::Mutex::new(Vec::new()),
                applied: std::sync::Mutex::new(Vec::new()),
                blocks: std::sync::Mutex::new(std::collections::BTreeMap::new()),
                acks: std::sync::atomic::AtomicU64::new(0),
                proofs: std::sync::atomic::AtomicU64::new(0),
                events: std::sync::Mutex::new(Vec::new()),
            }
        }

        /// A prover that has bundled up to `last_seen` and holds `bk`, the
        /// set after its rotation at `last_bk`.
        fn at(stride: u64, bk: U256, last_bk: u64, last_seen: u64) -> Self {
            let p = Self::new(stride, bk);
            p.last_bk
                .store(last_bk, std::sync::atomic::Ordering::SeqCst);
            p.local_last_seen
                .store(last_seen, std::sync::atomic::Ordering::SeqCst);
            p
        }

        fn insert_block(&self, b: AnBlockData) {
            self.blocks.lock().unwrap().insert(b.block_seq_no, b);
        }

        fn queue_update(&self, upd: BkSetUpdateData) {
            self.queued.lock().unwrap().push(upd);
        }

        /// A rotation another relayer applied on the contract.
        fn queue_applied(&self, seq: u64, old: u64, new: u64) {
            self.applied
                .lock()
                .unwrap()
                .push((seq, U256::from(old), U256::from(new)));
        }

        fn pending_seq(&self) -> Option<u64> {
            self.pending
                .lock()
                .unwrap()
                .as_ref()
                .map(|p| p.rotation().seq_no)
        }

        fn proofs(&self) -> u64 {
            self.proofs.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn events(&self) -> Vec<(&'static str, u64)> {
            self.events.lock().unwrap().clone()
        }

        /// The next applied rotation, if it is at or below `n`.
        fn take_applied_up_to(&self, n: u64) -> Option<AppliedRotation> {
            let mut applied = self.applied.lock().unwrap();
            let &(seq_no, old_commitment, new_commitment) = applied.first()?;
            if seq_no > n {
                return None;
            }
            applied.remove(0);
            Some(AppliedRotation {
                seq_no,
                old_commitment,
                new_commitment,
            })
        }

        fn take_bundle(&self, seq_no: u64) {
            self.local_last_seen
                .store(seq_no, std::sync::atomic::Ordering::SeqCst);
            self.events.lock().unwrap().push(("bundle", seq_no));
        }

        fn take_rotation(&self, r: AppliedRotation) {
            *self.current_bk.lock().unwrap() = r.new_commitment;
            self.last_bk
                .store(r.seq_no, std::sync::atomic::Ordering::SeqCst);
            self.acks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.events.lock().unwrap().push(("rotation", r.seq_no));
        }

        /// Takes the pending rotation `seq_no` past the bundle gate, as a
        /// source that released it early would.
        fn release_by_hand(&self, seq_no: u64) {
            let p = self.pending.lock().unwrap().take().expect("pending");
            assert_eq!(p.rotation().seq_no, seq_no);
            self.take_rotation(p.rotation());
        }
    }

    #[async_trait::async_trait]
    impl BlockSource for FakeProver {
        async fn fetch(&self, target: u64) -> Result<Option<AnBlockData>, RelayerError> {
            let hold = *self.current_bk.lock().unwrap();
            let blocks = self.blocks.lock().unwrap();
            Ok(blocks
                .values()
                .find(|b| {
                    b.block_seq_no >= target
                        && b.block_seq_no.is_multiple_of(self.stride)
                        && b.bk_set_commitment == hold
                })
                .cloned())
        }

        async fn ack_last_bundle(&self, seq_no: u64) -> Result<(), RelayerError> {
            self.take_bundle(seq_no);
            Ok(())
        }

        async fn driver_snapshot(&self) -> Option<bridge_prover_lib::bridge_state::BridgeState> {
            let mut s = bridge_prover_lib::bridge_state::BridgeState::new(4);
            s.initialized = true;
            s.stored_last_seen_block_seq_no = self
                .local_last_seen
                .load(std::sync::atomic::Ordering::SeqCst);
            s.stored_bk_set_commitment = self.current_bk.lock().unwrap().to_le_bytes();
            s.stored_last_bk_set_update_seq_no =
                self.last_bk.load(std::sync::atomic::Ordering::SeqCst);
            Some(s)
        }

        async fn adopt_contract_windows(
            &self,
            contract: &EthBridgeContractState,
        ) -> Result<(), RelayerError> {
            let seq_no = contract.last_seen_block_seq_no;
            self.local_last_seen
                .store(seq_no, std::sync::atomic::Ordering::SeqCst);
            self.events.lock().unwrap().push(("adopted", seq_no));
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl BkUpdateSource for FakeProver {
        async fn fetch_bk_update(
            &self,
            target: u64,
        ) -> Result<Option<BkSetUpdateData>, RelayerError> {
            {
                let pending = self.pending.lock().unwrap();
                match pending.as_ref() {
                    Some(FakePending::Proven(p)) if p.block_seq_no >= target => {
                        return Ok(Some(p.clone()));
                    },
                    Some(_) => return Ok(None),
                    None => {},
                }
            }
            if let Some(r) = self.take_applied_up_to(target.saturating_sub(1)) {
                *self.pending.lock().unwrap() = Some(FakePending::Applied(r));
                return Ok(None);
            }
            let mut queued = self.queued.lock().unwrap();
            if let Some(i) = queued.iter().position(|u| u.block_seq_no >= target) {
                let u = queued.remove(i);
                self.proofs
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                *self.pending.lock().unwrap() = Some(FakePending::Proven(u.clone()));
                return Ok(Some(u));
            }
            Ok(None)
        }

        async fn next_applied_rotation(
            &self,
            applied_up_to: u64,
        ) -> Result<Option<AppliedRotation>, RelayerError> {
            if let Some(p) = self.pending.lock().unwrap().as_ref() {
                let r = p.rotation();
                return Ok((r.seq_no <= applied_up_to).then_some(r));
            }
            let Some(r) = self.take_applied_up_to(applied_up_to) else {
                return Ok(None);
            };
            *self.pending.lock().unwrap() = Some(FakePending::Applied(r));
            Ok(Some(r))
        }

        async fn ack_last_bk_update(&self, seq_no: u64) -> Result<AckOutcome, RelayerError> {
            let last_bk = self.last_bk.load(std::sync::atomic::Ordering::SeqCst);
            let mut pending = self.pending.lock().unwrap();
            if last_bk >= seq_no {
                if pending
                    .as_ref()
                    .is_some_and(|p| p.rotation().seq_no <= last_bk)
                {
                    *pending = None;
                }
                return Ok(AckOutcome::AlreadyApplied);
            }
            let Some(r) = pending
                .as_ref()
                .map(FakePending::rotation)
                .filter(|r| r.seq_no == seq_no)
            else {
                return Ok(AckOutcome::NothingPending);
            };
            let local = self
                .local_last_seen
                .load(std::sync::atomic::Ordering::SeqCst);
            if local + self.stride <= seq_no {
                return Err(RelayerError::AckiNacki(format!(
                    "ack_bk_update deferred: cursor {local} + stride ≤ rotation {seq_no}; retry \
                     after the next bundle ack"
                )));
            }
            *pending = None;
            drop(pending);
            self.take_rotation(r);
            Ok(AckOutcome::Acked)
        }
    }

    #[tokio::test]
    async fn tick_acks_immediately_when_l2_next_target_is_past_n() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let prover = Arc::new(FakeProver::new(16_384, U256::from(BK)));
        prover.queue_update(dummy_update(2000, 0));
        let cfg = RelayerConfig {
            state_path: dir.path().join("state.json"),
            poll_interval: Duration::from_millis(0),
            max_attempts_warn: 16,
            max_attempts_abort: u32::MAX,
            bundle_stride: 16_384,
        };
        let mut r = Relayer::new(cfg, prover.clone(), prover.clone(), bridge).unwrap();
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 2000,
                ..
            }
        ));
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Prover cursor still short of a rotation the contract already accepted.
    struct CursorBehindRotation {
        rotation: AppliedRotation,
        taken: std::sync::atomic::AtomicBool,
        /// `false`: keeps offering the rotation after taking it, against the
        /// source contract.
        remembers_ack: bool,
        fetched: std::sync::atomic::AtomicBool,
        defer: std::sync::atomic::AtomicBool,
        acks: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl BlockSource for CursorBehindRotation {
        async fn fetch(&self, _target: u64) -> Result<Option<AnBlockData>, RelayerError> {
            self.fetched
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.defer.store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl BkUpdateSource for CursorBehindRotation {
        async fn fetch_bk_update(
            &self,
            _target: u64,
        ) -> Result<Option<BkSetUpdateData>, RelayerError> {
            Ok(None)
        }

        async fn next_applied_rotation(
            &self,
            applied_up_to: u64,
        ) -> Result<Option<AppliedRotation>, RelayerError> {
            if !self.remembers_ack && self.acks.load(std::sync::atomic::Ordering::SeqCst) >= 2 {
                // Ends a relayer that keeps taking it, rather than spinning.
                return Err(RelayerError::other("the same rotation was taken twice"));
            }
            let taken = self.remembers_ack && self.taken.load(std::sync::atomic::Ordering::SeqCst);
            Ok((!taken && self.rotation.seq_no <= applied_up_to).then_some(self.rotation))
        }

        async fn ack_last_bk_update(&self, seq_no: u64) -> Result<AckOutcome, RelayerError> {
            self.acks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.defer.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(RelayerError::AckiNacki(format!(
                    "ack_bk_update deferred: cursor 1867776 + stride ≤ rotation {seq_no}; retry \
                     after the next bundle ack"
                )));
            }
            self.taken.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(AckOutcome::Acked)
        }
    }

    #[tokio::test]
    async fn tick_catches_up_when_rotation_ack_is_early() {
        // The contract has verified seq_no 1884160 and rotated at 1890758.
        // The prover cursor is still one stride behind, so ack_bk_update
        // refuses. That refusal must not fail the tick before the
        // verifyBlock lane runs.
        let dir = tempdir().unwrap();
        let stride = 16_384u64;
        let bridge = Arc::new(MockBridgeClient::with_genesis_stride(
            U256::from(BK),
            U256::ZERO,
            stride,
            Arc::new(|_| true),
        ));
        bridge.land_rotation_for_test(1_884_160, 1_890_758, U256::from(0xBEEFu64));
        let source = Arc::new(CursorBehindRotation {
            rotation: AppliedRotation {
                seq_no: 1_890_758,
                old_commitment: U256::from(BK),
                new_commitment: U256::from(0xBEEFu64),
            },
            taken: std::sync::atomic::AtomicBool::new(false),
            remembers_ack: true,
            fetched: std::sync::atomic::AtomicBool::new(false),
            defer: std::sync::atomic::AtomicBool::new(true),
            acks: std::sync::atomic::AtomicU64::new(0),
        });
        let cfg = RelayerConfig {
            state_path: dir.path().join("state.json"),
            poll_interval: Duration::from_millis(0),
            max_attempts_warn: 16,
            max_attempts_abort: u32::MAX,
            bundle_stride: stride,
        };
        let mut r = Relayer::new(cfg, source.clone(), source.clone(), bridge).unwrap();
        let out = r
            .tick()
            .await
            .expect("a deferred rotation ack must not fail the tick");
        assert!(
            matches!(out, TickOutcome::NotYetAvailable {
                target_seq_no: 1_884_161
            }),
            "got {out:?}"
        );
        assert!(source.fetched.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(source.acks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::NotYetAvailable { .. }
        ));
        assert_eq!(source.acks.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_source_offering_a_taken_rotation_again_does_not_hang_the_tick() {
        let dir = tempdir().unwrap();
        let stride = 16_384u64;
        let bridge = Arc::new(MockBridgeClient::with_genesis_stride(
            U256::from(BK),
            U256::ZERO,
            stride,
            Arc::new(|_| true),
        ));
        bridge.land_rotation_for_test(16_384, 20_000, U256::from(0xBEEFu64));
        let source = Arc::new(CursorBehindRotation {
            rotation: AppliedRotation {
                seq_no: 20_000,
                old_commitment: U256::from(BK),
                new_commitment: U256::from(0xBEEFu64),
            },
            taken: std::sync::atomic::AtomicBool::new(false),
            remembers_ack: false,
            fetched: std::sync::atomic::AtomicBool::new(false),
            defer: std::sync::atomic::AtomicBool::new(false),
            acks: std::sync::atomic::AtomicU64::new(0),
        });
        let cfg = cfg_with(dir.path().join("state.json"), stride, 3);
        let mut r = Relayer::new(cfg, source.clone(), source.clone(), bridge).unwrap();

        let out = r.tick().await.expect("the catch-up loop must end");
        assert!(
            matches!(out, TickOutcome::NotYetAvailable { .. }),
            "{out:?}"
        );
        assert_eq!(source.acks.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tick_keeps_pending_n2_when_acking_already_applied_n1() {
        // N1 lives in the second bundle window and the layer cursor has
        // not covered the first boundary yet, so the relayer refuses to ack
        // the prover for it. The test then acks by hand — standing in for a
        // source that has already released N1, which the live source never
        // does before that boundary is proven — so that N2 is proven. The
        // contract keeps every replaced set, so N2 lands ahead of the
        // cursor too, and stays in the prover's pending slot until its own
        // bundle gate opens.
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis_stride(
            U256::from(BK),
            U256::ZERO,
            1024,
            Arc::new(|_| true),
        ));
        let prover = Arc::new(FakeProver::new(1024, U256::from(BK)));
        prover.queue_update(dummy_update(1500, 0));
        let mut n2 = dummy_update(3000, 0);
        n2.old_commitment_l2 = U256::from(0xC0FFEEu64);
        n2.new_commitment_l3 = U256::from(0xD00Du64);
        prover.queue_update(n2);
        let cfg = RelayerConfig {
            state_path: dir.path().join("state.json"),
            poll_interval: Duration::from_millis(0),
            max_attempts_warn: 16,
            max_attempts_abort: u32::MAX,
            bundle_stride: 1024,
        };
        let mut r = Relayer::new(cfg, prover.clone(), prover.clone(), bridge).unwrap();
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 1500,
                ..
            }
        ));
        // N1 sits in the second bundle window and `last_seen` is still
        // 0, so the submit-site may_ack guard refuses the ack — the live
        // prover must keep signing against the outgoing set until
        // `verifyBlock` crosses the next boundary. Simulate an ack that
        // lands early so that `pending` is clear for N2 on the next tick.
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 0);
        prover.release_by_hand(1500);
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 1);
        // N2 is proven and applied with the cursor still at 0.
        let out = r.tick().await.unwrap();
        assert!(
            matches!(out, TickOutcome::BkUpdateApplied {
                seq_no: 3000,
                ..
            }),
            "got {out:?}"
        );
        assert_eq!(prover.pending_seq(), Some(3000), "N2 must stay pending");
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tick_applies_the_second_rotation_after_the_bundle_the_first_holds() {
        // N1 = 2000 lands past the first bundle boundary 1024, which the set
        // before it still signs. The prover holds one pending rotation, so N2
        // is proven only after the bundle 1024 lets it take N1. The contract
        // would accept N2 earlier: it keeps every replaced set.
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis_stride(
            U256::from(BK),
            U256::ZERO,
            1024,
            Arc::new(|_| true),
        ));
        let prover = Arc::new(FakeProver::new(1024, U256::from(BK)));
        prover.queue_update(dummy_update(2000, 0));
        let mut n2 = dummy_update(2500, 0);
        n2.old_commitment_l2 = U256::from(0xC0FFEEu64);
        n2.new_commitment_l3 = U256::from(0xD00Du64);
        prover.queue_update(n2);
        let mut anchor = U256::ZERO;
        for (seq, bk) in [(1024, BK), (2048, 0xC0FFEE), (3072, 0xD00D)] {
            let mut b = block(seq, anchor);
            b.bk_set_commitment = U256::from(bk);
            anchor = b.next_anchor();
            prover.insert_block(b);
        }
        let cfg = cfg_with(dir.path().join("state.json"), 1024, 3);
        let mut r = Relayer::new(cfg, prover.clone(), prover.clone(), bridge.clone()).unwrap();

        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 2000,
                ..
            }
        ));
        assert_verified(r.tick().await.unwrap(), 1024);
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 2500,
                ..
            }
        ));
        assert_verified(r.tick().await.unwrap(), 2048);
        assert_verified(r.tick().await.unwrap(), 3072);
        assert_eq!(prover.events(), [
            ("bundle", 1024),
            ("rotation", 2000),
            ("bundle", 2048),
            ("rotation", 2500),
            ("bundle", 3072),
        ]);
        let signed = signed_by(&bridge);
        assert_eq!(signed, [
            (1024, U256::from(BK)),
            (2048, U256::from(0xC0FFEEu64)),
            (3072, U256::from(0xD00Du64)),
        ]);
    }

    /// Hands out the next queued rotation at or above the target and keeps
    /// no pending slot — unlike the live source, which withholds a newer
    /// rotation while one is still unacked. With it a second rotation reaches
    /// the contract before the bundle the first one holds. An ack therefore
    /// finds nothing pending (the trait's default).
    struct QueueBkUpdates {
        queued: std::sync::Mutex<Vec<BkSetUpdateData>>,
    }

    #[async_trait::async_trait]
    impl BkUpdateSource for QueueBkUpdates {
        async fn fetch_bk_update(
            &self,
            target: u64,
        ) -> Result<Option<BkSetUpdateData>, RelayerError> {
            Ok(self
                .queued
                .lock()
                .unwrap()
                .iter()
                .find(|u| u.block_seq_no >= target)
                .cloned())
        }
    }

    /// [`MockBridgeClient`] with scripted failures. Each `verify_script` /
    /// `bk_script` entry answers one submit, in order: `None` passes it
    /// through, `Some((reason, landed))` returns `Reverted { reason }` —
    /// after applying it on the mock first when `landed`, as when a
    /// transaction lands but its receipt read fails. `rewound`, when set, is
    /// what every read returns.
    struct FlakyBridge {
        inner: MockBridgeClient,
        sender_is_owner: bool,
        verify_script: std::sync::Mutex<std::collections::VecDeque<Option<String>>>,
        bk_script: std::sync::Mutex<std::collections::VecDeque<Option<(String, bool)>>>,
        rewound: std::sync::Mutex<Option<BridgeOnChainState>>,
    }

    impl FlakyBridge {
        fn new(inner: MockBridgeClient) -> Self {
            Self {
                inner,
                sender_is_owner: false,
                verify_script: std::sync::Mutex::new(Default::default()),
                bk_script: std::sync::Mutex::new(Default::default()),
                rewound: std::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait::async_trait]
    impl BridgeClient for FlakyBridge {
        async fn read_state(&self) -> Result<BridgeOnChainState, RelayerError> {
            let rewound = self.rewound.lock().unwrap().clone();
            match rewound {
                Some(s) => Ok(s),
                None => self.inner.read_state().await,
            }
        }

        async fn read_full_state(&self) -> Result<EthBridgeContractState, RelayerError> {
            self.inner.read_full_state().await
        }

        async fn submit_block(&self, block: &AnBlockData) -> Result<SubmitOutcome, RelayerError> {
            if self.sender_is_owner {
                return Err(RelayerError::OwnerKey {
                    sender: alloy::primitives::Address::repeat_byte(1),
                    role: "bridge owner",
                });
            }
            let next = self.verify_script.lock().unwrap().pop_front().flatten();
            match next {
                Some(reason) => Ok(SubmitOutcome::Reverted {
                    reason,
                }),
                None => self.inner.submit_block(block).await,
            }
        }

        async fn submit_bk_set_update(
            &self,
            update: &BkSetUpdateData,
        ) -> Result<BkSetUpdateSubmitOutcome, RelayerError> {
            let next = self.bk_script.lock().unwrap().pop_front().flatten();
            match next {
                Some((reason, landed)) => {
                    if landed {
                        self.inner.submit_bk_set_update(update).await?;
                    }
                    Ok(BkSetUpdateSubmitOutcome::Reverted {
                        reason,
                    })
                },
                None => self.inner.submit_bk_set_update(update).await,
            }
        }

        async fn expected_prev_anchor(&self, num_layers: u8) -> Result<U256, RelayerError> {
            self.inner.expected_prev_anchor(num_layers).await
        }

        async fn expected_bk_set(&self, block_seq_no: u64) -> Result<U256, RelayerError> {
            self.inner.expected_bk_set(block_seq_no).await
        }
    }

    fn rotation(seq: u64, old: u64, new: u64) -> BkSetUpdateData {
        let mut u = dummy_update(seq, 0);
        u.old_commitment_l2 = U256::from(old);
        u.new_commitment_l3 = U256::from(new);
        u
    }

    fn cfg_with(state_path: PathBuf, stride: u64, abort: u32) -> RelayerConfig {
        RelayerConfig {
            state_path,
            poll_interval: Duration::from_millis(0),
            max_attempts_warn: 16,
            max_attempts_abort: abort,
            bundle_stride: stride,
        }
    }

    #[tokio::test]
    async fn tick_applies_a_burst_back_to_back_then_proves_the_boundary() {
        // Shellnet shape at stride 1024: two rotations ahead of the cursor,
        // the second past the next boundary. Both apply with no verifyBlock
        // between them; boundary 1024 is then proven with the set active at
        // it (the first rotation's), and only then does the prover take the
        // second rotation.
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis_stride(
            U256::from(BK),
            U256::ZERO,
            1024,
            Arc::new(|_| true),
        ));
        let prover = Arc::new(FakeProver::new(1024, U256::from(BK)));
        prover.queue_update(rotation(500, BK, 0xC0FFEE));
        prover.queue_update(rotation(1500, 0xC0FFEE, 0xD00D));
        let mut boundary = block(1024, U256::ZERO);
        boundary.bk_set_commitment = U256::from(0xC0FFEEu64);
        prover.insert_block(boundary);
        let cfg = cfg_with(dir.path().join("state.json"), 1024, 3);
        let mut r = Relayer::new(cfg, prover.clone(), prover.clone(), bridge.clone()).unwrap();

        // N1 = 500: the next boundary 1024 is above it, so the prover rotates
        // at once.
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 500,
                ..
            }
        ));
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 1);
        // N2 = 1500 applies back-to-back with the cursor still at 0; it is
        // past the boundary, so the prover keeps N1's set for block 1024.
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 1500,
                ..
            }
        ));
        assert_eq!(bridge.read_state().await.unwrap().last_seen_block_seq_no, 0);
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 1);
        // verifyBlock(1024) under the outgoing set; the next boundary, 2048,
        // is above N2, so the prover now takes the second rotation.
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 1024,
            ..
        }));
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn tick_submits_a_second_rotation_ahead_of_the_bundle_the_first_holds() {
        // N1 = 2000 is past the boundary 1024. A bridge that kept one
        // outgoing set refused N2 until verifyBlock(1024); this one keeps
        // both and still takes block 1 with the set before N1.
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis_stride(
            U256::from(BK),
            U256::ZERO,
            1024,
            Arc::new(|_| true),
        ));
        let bk = Arc::new(QueueBkUpdates {
            queued: std::sync::Mutex::new(vec![
                rotation(2000, BK, 0xC0FFEE),
                rotation(2500, 0xC0FFEE, 0xD00D),
            ]),
        });
        let source = Arc::new(InMemoryBlockSource::new());
        source.insert(block(1, U256::ZERO));
        let cfg = cfg_with(dir.path().join("state.json"), 1024, 3);
        let mut r = Relayer::new(cfg, source, bk, bridge.clone()).unwrap();

        for seq in [2000, 2500] {
            let out = r.tick().await.unwrap();
            assert!(
                matches!(out, TickOutcome::BkUpdateApplied { seq_no, .. } if seq_no == seq),
                "{out:?}"
            );
        }
        assert_verified(r.tick().await.unwrap(), 1);
        let state = bridge.read_state().await.unwrap();
        assert_eq!(state.last_bk_set_update_seq_no, 2500);
        assert_eq!(state.next_bundle_bk_set_commitment, Some(U256::from(BK)));
        assert_eq!(bridge.accepted_log()[0].bk_set_commitment, U256::from(BK));
        assert_eq!(r.state().bk_update_attempts_since_progress, 0);
    }

    #[test]
    fn stall_warning_scales_with_the_bundle_stride() {
        // At L2 an ordinary wait between bundles is ~90 polls; the L1
        // threshold of 16 warned through most of every one of them.
        let dir = tempdir().unwrap();
        let bridge = Arc::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        let source = Arc::new(InMemoryBlockSource::new());
        let threshold = |stride| {
            let cfg = cfg_with(dir.path().join("state.json"), stride, 3);
            Relayer::new(
                cfg,
                source.clone(),
                Arc::new(EmptyBkUpdateSource),
                bridge.clone(),
            )
            .unwrap()
            .polls_before_stall_warn()
        };
        assert_eq!(threshold(BUNDLE_STRIDE_L1), 16);
        assert_eq!(threshold(bridge_prover_lib::BUNDLE_STRIDE_L2), 256);
    }

    #[tokio::test(start_paused = true)]
    async fn the_daemon_stops_on_the_first_owner_key_refusal() {
        let dir = tempdir().unwrap();
        let mut bridge = FlakyBridge::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        ));
        bridge.sender_is_owner = true;
        let source = Arc::new(InMemoryBlockSource::new());
        source.insert(block(1, U256::ZERO));
        let cfg = cfg_with(dir.path().join("state.json"), BUNDLE_STRIDE_L1, 3);
        let mut r =
            Relayer::new(cfg, source, Arc::new(EmptyBkUpdateSource), Arc::new(bridge)).unwrap();
        let metrics = crate::daemon::RelayerMetrics::new();
        let result = r
            .run_until_shutdown(
                crate::daemon::BackoffConfig::default(),
                Some(metrics.clone()),
                tokio::time::sleep(Duration::from_secs(60)),
            )
            .await;
        assert!(matches!(result, Err(RelayerError::OwnerKey { .. })));
        assert_eq!(metrics.snapshot().ticks, 1);
    }

    #[tokio::test]
    async fn polls_and_unconfirmed_submits_do_not_count_toward_abort() {
        // Waiting for a bundle used to count as attempts, so with the default
        // abort threshold of 3 the first RPC hiccup after a wait stopped the
        // daemon.
        let dir = tempdir().unwrap();
        let bridge = Arc::new(FlakyBridge::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        )));
        bridge.verify_script.lock().unwrap().extend([
            Some(
                "verifyBlock send failed: server returned an error response: error code -32005: \
                 rate limit exceeded"
                    .to_string(),
            ),
            Some("tx confirmation error: Timeout".to_string()),
        ]);
        let source = Arc::new(InMemoryBlockSource::new());
        let cfg = cfg_with(dir.path().join("state.json"), BUNDLE_STRIDE_L1, 3);
        let mut r =
            Relayer::new(cfg, source.clone(), Arc::new(EmptyBkUpdateSource), bridge).unwrap();

        for _ in 0..5 {
            assert!(matches!(
                r.tick().await.unwrap(),
                TickOutcome::NotYetAvailable { .. }
            ));
        }
        assert_eq!(r.state().polls_since_progress, 5);
        assert_eq!(r.state().attempts_since_progress, 0);

        source.insert(block(1, U256::ZERO));
        for _ in 0..2 {
            assert!(matches!(
                r.tick().await.unwrap(),
                TickOutcome::BridgeReverted { .. }
            ));
        }
        assert_eq!(r.state().attempts_since_progress, 0);
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 1,
            ..
        }));
    }

    #[tokio::test]
    async fn contract_rejections_still_abort() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(FlakyBridge::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        )));
        let revert = "verifyBlock send failed: server returned an error response: error code 3: \
                      execution reverted, data: \"0x87bf1c06\"";
        bridge
            .verify_script
            .lock()
            .unwrap()
            .extend(std::iter::repeat_n(Some(revert.to_string()), 3));
        let source = Arc::new(InMemoryBlockSource::new());
        source.insert(block(1, U256::ZERO));
        let cfg = cfg_with(dir.path().join("state.json"), BUNDLE_STRIDE_L1, 3);
        let mut r = Relayer::new(cfg, source, Arc::new(EmptyBkUpdateSource), bridge).unwrap();

        for _ in 0..2 {
            assert!(matches!(
                r.tick().await.unwrap(),
                TickOutcome::BridgeReverted { .. }
            ));
        }
        assert!(matches!(
            r.tick().await.unwrap_err(),
            RelayerError::Stuck { .. }
        ));
    }

    /// Block source that records which proofs the relayer told it to drop.
    struct DiscardingBlocks {
        inner: InMemoryBlockSource,
        discarded: std::sync::Mutex<Vec<u64>>,
    }

    #[async_trait::async_trait]
    impl BlockSource for DiscardingBlocks {
        async fn fetch(&self, target: u64) -> Result<Option<AnBlockData>, RelayerError> {
            self.inner.fetch(target).await
        }

        async fn discard_rejected_proof(&self, seq_no: u64) {
            self.discarded.lock().unwrap().push(seq_no);
        }
    }

    /// Rotation source that records which proofs the relayer told it to drop.
    struct DiscardingBkUpdates {
        inner: QueueBkUpdates,
        discarded: std::sync::Mutex<Vec<u64>>,
    }

    #[async_trait::async_trait]
    impl BkUpdateSource for DiscardingBkUpdates {
        async fn fetch_bk_update(
            &self,
            target: u64,
        ) -> Result<Option<BkSetUpdateData>, RelayerError> {
            self.inner.fetch_bk_update(target).await
        }

        async fn discard_rejected_bk_update_proof(&self, seq_no: u64) {
            self.discarded.lock().unwrap().push(seq_no);
        }
    }

    #[tokio::test]
    async fn only_a_contract_rejection_discards_the_kept_bundle_proof() {
        // The RPC refusing a send says nothing about the proof, so the source
        // may hand the same aggregated proof back; a revert means the contract
        // saw it and refused it.
        let dir = tempdir().unwrap();
        let bridge = Arc::new(FlakyBridge::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        )));
        bridge.verify_script.lock().unwrap().extend([
            Some(
                "verifyBlock send failed: server returned an error response: error code -32005: \
                 rate limit exceeded"
                    .to_string(),
            ),
            Some(
                "verifyBlock send failed: server returned an error response: error code 3: \
                 execution reverted, data: \"0x87bf1c06\""
                    .to_string(),
            ),
        ]);
        let inner = InMemoryBlockSource::new();
        inner.insert(block(1, U256::ZERO));
        let source = Arc::new(DiscardingBlocks {
            inner,
            discarded: Default::default(),
        });
        let cfg = cfg_with(dir.path().join("state.json"), BUNDLE_STRIDE_L1, 3);
        let mut r =
            Relayer::new(cfg, source.clone(), Arc::new(EmptyBkUpdateSource), bridge).unwrap();

        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BridgeReverted { .. }
        ));
        assert!(source.discarded.lock().unwrap().is_empty());
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BridgeReverted { .. }
        ));
        assert_eq!(*source.discarded.lock().unwrap(), vec![1]);
    }

    #[tokio::test]
    async fn only_a_contract_rejection_discards_the_kept_rotation_proof() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(FlakyBridge::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        )));
        bridge.bk_script.lock().unwrap().extend([
            Some((
                "applyBkSetUpdate send failed: server returned an error response: error code \
                 -32003: nonce too low: next nonce 355, tx nonce 354"
                    .to_string(),
                false,
            )),
            Some((
                "applyBkSetUpdate send failed: server returned an error response: error code 3: \
                 execution reverted"
                    .to_string(),
                false,
            )),
        ]);
        let bk = Arc::new(DiscardingBkUpdates {
            inner: QueueBkUpdates {
                queued: std::sync::Mutex::new(vec![rotation(500, BK, 0xC0FFEE)]),
            },
            discarded: Default::default(),
        });
        let cfg = cfg_with(dir.path().join("state.json"), BUNDLE_STRIDE_L1, 3);
        let mut r = Relayer::new(
            cfg,
            Arc::new(InMemoryBlockSource::new()),
            bk.clone(),
            bridge,
        )
        .unwrap();

        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateReverted {
                seq_no: 500,
                ..
            }
        ));
        assert!(bk.discarded.lock().unwrap().is_empty());
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateReverted {
                seq_no: 500,
                ..
            }
        ));
        assert_eq!(*bk.discarded.lock().unwrap(), vec![500]);
    }

    #[tokio::test]
    async fn tick_survives_a_rotation_that_landed_without_a_receipt() {
        // A burst at stride 1024: N1 = 500 applies normally; N2 = 900 lands
        // but its receipt read fails, so the snapshot still says 500 while
        // the chain says 900 with the cursor at 0. The relayer must carry on
        // and rotate the prover.
        let dir = tempdir().unwrap();
        let bridge = Arc::new(FlakyBridge::new(MockBridgeClient::with_genesis_stride(
            U256::from(BK),
            U256::ZERO,
            1024,
            Arc::new(|_| true),
        )));
        bridge.bk_script.lock().unwrap().extend([
            None,
            Some(("tx confirmation error: Timeout".to_string(), true)),
        ]);
        let prover = Arc::new(FakeProver::new(1024, U256::from(BK)));
        prover.queue_update(rotation(500, BK, 0xC0FFEE));
        prover.queue_update(rotation(900, 0xC0FFEE, 0xD00D));
        let cfg = cfg_with(dir.path().join("state.json"), 1024, 3);
        let mut r = Relayer::new(cfg, prover.clone(), prover.clone(), bridge.clone()).unwrap();

        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 500,
                ..
            }
        ));
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateReverted {
                seq_no: 900,
                ..
            }
        ));
        assert_eq!(
            bridge.read_state().await.unwrap().last_bk_set_update_seq_no,
            900
        );
        assert_eq!(r.state().bk_update_attempts_since_progress, 0);
        let out = r.tick().await.expect("a landed rotation is not drift");
        assert!(
            matches!(out, TickOutcome::NotYetAvailable { .. }),
            "got {out:?}"
        );
        assert_eq!(
            prover.acks.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the prover takes the landed rotation"
        );
    }

    #[tokio::test]
    async fn a_rewind_that_outlasts_the_lag_window_is_reported_as_drift() {
        let dir = tempdir().unwrap();
        let bridge = Arc::new(FlakyBridge::new(MockBridgeClient::with_genesis(
            U256::from(BK),
            U256::ZERO,
            Arc::new(|_| true),
        )));
        let source = Arc::new(InMemoryBlockSource::new());
        source.insert(block(1, U256::ZERO));
        let cfg = cfg_with(dir.path().join("state.json"), BUNDLE_STRIDE_L1, 3);
        let mut r = Relayer::new(
            cfg.clone(),
            source.clone(),
            Arc::new(EmptyBkUpdateSource),
            bridge.clone(),
        )
        .unwrap();
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Verified {
            seq_no: 1,
            ..
        }));

        let mut rewound = bridge.inner.read_state().await.unwrap();
        rewound.last_seen_block_seq_no = 0;
        *bridge.rewound.lock().unwrap() = Some(rewound);
        // Inside the lag window: retried.
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::NotYetAvailable { .. }
        ));
        // Past it (no allowance at all here): reported as drift.
        let mut strict = Relayer::new(cfg, source, Arc::new(EmptyBkUpdateSource), bridge)
            .unwrap()
            .with_max_rewind_wait(Duration::ZERO);
        let err = strict.tick().await.unwrap_err();
        assert!(
            err.to_string().contains("last_seen_block_seq_no_rewound"),
            "{err}"
        );
    }

    // ── Rotations another relayer already applied ────────────────────

    const STRIDE_L2: u64 = 16_384;
    const C1: u64 = 0xC1C1;
    const C2: u64 = 0xC2C2;
    const FOREIGN: u64 = 0xF0F0;

    fn l2_bridge() -> Arc<MockBridgeClient> {
        Arc::new(MockBridgeClient::with_genesis_stride(
            U256::from(BK),
            U256::ZERO,
            STRIDE_L2,
            Arc::new(|_| true),
        ))
    }

    fn l2_relayer(
        dir: &tempfile::TempDir,
        prover: &Arc<FakeProver>,
        bridge: &Arc<MockBridgeClient>,
    ) -> Relayer<FakeProver, FakeProver, MockBridgeClient> {
        let cfg = cfg_with(dir.path().join("state.json"), STRIDE_L2, 3);
        Relayer::new(cfg, prover.clone(), prover.clone(), bridge.clone()).unwrap()
    }

    /// Boundaries signed by the given sets, each anchored on the one before.
    /// Two layers each: at stride 16384 the bridge refuses fewer.
    fn boundaries(signed: &[(u64, u64)]) -> Vec<AnBlockData> {
        let mut anchor = U256::ZERO;
        signed
            .iter()
            .map(|&(seq, bk)| {
                let mut b = block(seq, anchor);
                b.num_layers = 2;
                b.layer_hashes[1] = U256::from(seq * 100 + 2);
                b.bk_set_commitment = U256::from(bk);
                anchor = b.next_anchor();
                b
            })
            .collect()
    }

    /// Another relayer's `verifyBlock` on the shared bridge.
    async fn sibling_verifies(bridge: &MockBridgeClient, b: &AnBlockData) {
        let out = bridge.submit_block(b).await.unwrap();
        assert!(matches!(out, SubmitOutcome::Verified { .. }), "{out:?}");
    }

    /// Another relayer's `applyBkSetUpdate` on the shared bridge.
    async fn sibling_rotates(bridge: &MockBridgeClient, seq: u64, old: u64, new: u64) {
        let out = bridge
            .submit_bk_set_update(&rotation(seq, old, new))
            .await
            .unwrap();
        assert!(
            matches!(out, BkSetUpdateSubmitOutcome::Applied { .. }),
            "{out:?}"
        );
    }

    /// The blocks the bridge accepted, each with the set it was signed by.
    fn signed_by(bridge: &MockBridgeClient) -> Vec<(u64, U256)> {
        bridge
            .accepted_log()
            .iter()
            .map(|b| (b.block_seq_no, b.bk_set_commitment))
            .collect()
    }

    fn assert_verified(out: TickOutcome, seq: u64) {
        assert!(
            matches!(out, TickOutcome::Verified { seq_no, .. } if seq_no == seq),
            "expected Verified at {seq}, got {out:?}"
        );
    }

    /// Bundle cursor 16384 and rotation cursor 15000 with set `C0` (`BK`) on
    /// both sides, this relayer having verified 16384 itself, so the next
    /// ticks run Check B against what the other relayer did meanwhile.
    async fn verified_16384(
        dir: &tempfile::TempDir,
        blocks: &[AnBlockData],
    ) -> (
        Arc<MockBridgeClient>,
        Arc<FakeProver>,
        Relayer<FakeProver, FakeProver, MockBridgeClient>,
    ) {
        let bridge = l2_bridge();
        sibling_rotates(&bridge, 15_000, BK, BK).await;
        let prover = Arc::new(FakeProver::at(STRIDE_L2, U256::from(BK), 15_000, 0));
        for b in blocks {
            prover.insert_block(b.clone());
        }
        let mut r = l2_relayer(dir, &prover, &bridge);
        assert_verified(r.tick().await.unwrap(), 16_384);
        (bridge, prover, r)
    }

    #[tokio::test]
    async fn sibling_rotations_between_ticks_are_caught_up_without_proofs() {
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, C1)]);
        let (bridge, prover, mut r) = verified_16384(&dir, &blocks).await;

        // Between two ticks the other relayer applies two rotations: 18000
        // keeps the set (only the future keys change), 20000 replaces it.
        sibling_rotates(&bridge, 18_000, BK, BK).await;
        sibling_rotates(&bridge, 20_000, BK, C1).await;
        prover.queue_applied(18_000, BK, BK);
        prover.queue_applied(20_000, BK, C1);

        assert_verified(r.tick().await.unwrap(), 32_768);
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::NotYetAvailable { .. }
        ));
        assert_eq!(prover.proofs(), 0, "applied rotations are never proven");
        assert_eq!(prover.events(), [
            ("bundle", 16_384),
            ("rotation", 18_000),
            ("rotation", 20_000),
            ("bundle", 32_768),
        ]);
        let last = bridge.accepted_log().pop().unwrap();
        assert_eq!(last.block_seq_no, 32_768);
        assert_eq!(last.bk_set_commitment, U256::from(C1));
    }

    #[tokio::test]
    async fn one_missed_rotation_is_still_caught_up() {
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, C1)]);
        let (bridge, prover, mut r) = verified_16384(&dir, &blocks).await;

        sibling_rotates(&bridge, 20_000, BK, C1).await;
        prover.queue_applied(20_000, BK, C1);

        assert_verified(r.tick().await.unwrap(), 32_768);
        assert_eq!(prover.proofs(), 0);
        assert_eq!(prover.events(), [
            ("bundle", 16_384),
            ("rotation", 20_000),
            ("bundle", 32_768),
        ]);
    }

    /// Another relayer applies three rotations ahead of the cursor between
    /// two ticks, two of them at or past the next boundary. Each bundle goes
    /// out with the set that signed it, and the prover takes each rotation
    /// after the last bundle its outgoing set signs.
    #[tokio::test]
    async fn tick_survives_several_rotations_applied_ahead_by_a_sibling() {
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, BK), (49_152, C1), (65_536, C2)]);
        let (bridge, prover, mut r) = verified_16384(&dir, &blocks).await;

        for (seq, old, new) in [(20_000, BK, BK), (40_000, BK, C1), (50_000, C1, C2)] {
            sibling_rotates(&bridge, seq, old, new).await;
            prover.queue_applied(seq, old, new);
        }

        assert_verified(r.tick().await.unwrap(), 32_768);
        assert_verified(r.tick().await.unwrap(), 49_152);
        assert_verified(r.tick().await.unwrap(), 65_536);
        assert_eq!(prover.proofs(), 0, "applied rotations are never proven");
        assert_eq!(prover.events(), [
            ("bundle", 16_384),
            ("rotation", 20_000),
            ("bundle", 32_768),
            ("rotation", 40_000),
            ("bundle", 49_152),
            ("rotation", 50_000),
            ("bundle", 65_536),
        ]);
        let signed = signed_by(&bridge);
        assert_eq!(signed, [
            (16_384, U256::from(BK)),
            (32_768, U256::from(BK)),
            (49_152, U256::from(C1)),
            (65_536, U256::from(C2)),
        ]);
    }

    /// Two rotations past the next boundary are on the contract before the
    /// first bundle. After that bundle Check A expects the set of the next
    /// one, which the first of them replaced, not the set the latest one
    /// replaced (`storedPrevBkSetCommitment`).
    #[tokio::test]
    async fn check_a_expects_the_set_of_the_next_bundle() {
        let dir = tempdir().unwrap();
        let bridge = l2_bridge();
        sibling_rotates(&bridge, 40_000, BK, C1).await;
        sibling_rotates(&bridge, 50_000, C1, C2).await;
        let prover = Arc::new(FakeProver::new(STRIDE_L2, U256::from(BK)));
        prover.queue_applied(40_000, BK, C1);
        prover.queue_applied(50_000, C1, C2);
        for b in boundaries(&[(16_384, BK), (32_768, BK), (49_152, C1), (65_536, C2)]) {
            prover.insert_block(b);
        }
        let mut r = l2_relayer(&dir, &prover, &bridge);

        for seq in [16_384, 32_768, 49_152, 65_536] {
            assert_verified(r.tick().await.unwrap(), seq);
        }
        assert_eq!(prover.events(), [
            ("bundle", 16_384),
            ("bundle", 32_768),
            ("rotation", 40_000),
            ("bundle", 49_152),
            ("rotation", 50_000),
            ("bundle", 65_536),
        ]);
    }

    #[tokio::test(start_paused = true)]
    async fn hold_window_with_an_intermediate_rotation_does_not_stall() {
        // 18000 is below the contract's N and its gate is the local cursor;
        // 40000 is N, still in the hold window: bundle 32768 is signed by the
        // set before it. The prover takes 18000 at once, proves 32768 with
        // that set, and takes 40000 right after the bundle, before Check A.
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, BK), (49_152, C1)]);
        let (bridge, prover, mut r) = verified_16384(&dir, &blocks).await;

        sibling_rotates(&bridge, 18_000, BK, BK).await;
        sibling_rotates(&bridge, 40_000, BK, C1).await;
        prover.queue_applied(18_000, BK, BK);
        prover.queue_applied(40_000, BK, C1);

        let metrics = RelayerMetrics::new();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let ticks = metrics.clone();
        tokio::spawn(async move {
            while ticks.ticks_total.load(std::sync::atomic::Ordering::Relaxed) < 4 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let _ = stop.send(());
        });
        let backoff = BackoffConfig {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(20),
            multiplier: 2,
        };
        let summary = r
            .run_until_shutdown(backoff, Some(metrics.clone()), async {
                let _ = stopped.await;
            })
            .await
            .unwrap();

        assert!(summary.ticks >= 4, "{summary:?}");
        assert_eq!(summary.tick_errors, 0, "{summary:?}");
        assert_eq!(metrics.snapshot().history_drift_detected, 0);
        assert_eq!(prover.proofs(), 0);
        assert_eq!(prover.events(), [
            ("bundle", 16_384),
            ("rotation", 18_000),
            ("bundle", 32_768),
            ("rotation", 40_000),
            ("bundle", 49_152),
        ]);
        let signed = signed_by(&bridge);
        assert_eq!(signed, [
            (16_384, U256::from(BK)),
            (32_768, U256::from(BK)),
            (49_152, U256::from(C1)),
        ]);
    }

    #[tokio::test]
    async fn ack_with_nothing_pending_does_not_count_as_acked() {
        // A rotation source that keeps no pending slot: the phase-1 ack
        // after `applyBkSetUpdate` finds nothing. The prover did not rotate,
        // so Check A would report it as drift; it must not run.
        let dir = tempdir().unwrap();
        let bridge = l2_bridge();
        let prover = Arc::new(FakeProver::new(STRIDE_L2, U256::from(BK)));
        let bk = Arc::new(QueueBkUpdates {
            queued: std::sync::Mutex::new(vec![rotation(2_000, BK, C1)]),
        });
        let cfg = cfg_with(dir.path().join("state.json"), STRIDE_L2, 3);
        let mut r = Relayer::new(cfg, prover.clone(), bk, bridge.clone()).unwrap();

        let out = r.tick().await.expect("no ack, no Check A");
        assert!(
            matches!(out, TickOutcome::BkUpdateApplied {
                seq_no: 2_000,
                ..
            }),
            "{out:?}"
        );
        let on_chain = bridge.read_state().await.unwrap();
        assert!(
            Relayer::<FakeProver, QueueBkUpdates, MockBridgeClient>::prover_rotation_may_ack(
                &on_chain, STRIDE_L2
            )
        );
        assert!(!r.try_ack_rotation(&on_chain, 2_000).await.unwrap());
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn crash_between_bundle_and_rotation_ack_at_the_same_height() {
        // This relayer applied 32768 and verified bundle 32768, which is also
        // a boundary, then stopped before the prover took the rotation: the
        // contract has N = L = 32768, the prover has bundled 32768 with the
        // old set. A proof of 32768 is impossible now (it needs a lastSeen
        // below 32768); the rotation is taken as a delta.
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, BK), (49_152, C1)]);
        let bridge = l2_bridge();
        sibling_rotates(&bridge, 15_000, BK, BK).await;
        sibling_verifies(&bridge, &blocks[0]).await;
        sibling_rotates(&bridge, 32_768, BK, C1).await;
        sibling_verifies(&bridge, &blocks[1]).await;
        let prover = Arc::new(FakeProver::at(STRIDE_L2, U256::from(BK), 15_000, 32_768));
        prover.insert_block(blocks[2].clone());
        prover.queue_applied(32_768, BK, C1);
        let mut r = l2_relayer(&dir, &prover, &bridge);

        assert_verified(r.tick().await.unwrap(), 49_152);
        assert_eq!(prover.proofs(), 0);
        assert_eq!(prover.events(), [("rotation", 32_768), ("bundle", 49_152)]);
        let last = bridge.accepted_log().pop().unwrap();
        assert_eq!(last.bk_set_commitment, U256::from(C1));
    }

    #[tokio::test]
    async fn a_prover_behind_on_bundles_adopts_the_cursor_then_takes_the_rotations() {
        // The prover is at bundle 16384; the contract is at 49152 with
        // rotations 20000 and 40000 applied. The prover takes the contract's
        // cursor without the bundles in between, then both rotations in
        // order, and proves 65536 with the set they lead to, in one tick.
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, C1), (49_152, C2), (65_536, C2)]);
        let bridge = l2_bridge();
        sibling_verifies(&bridge, &blocks[0]).await;
        sibling_rotates(&bridge, 20_000, BK, C1).await;
        sibling_verifies(&bridge, &blocks[1]).await;
        sibling_rotates(&bridge, 40_000, C1, C2).await;
        sibling_verifies(&bridge, &blocks[2]).await;
        let prover = Arc::new(FakeProver::at(STRIDE_L2, U256::from(BK), 0, 16_384));
        for b in &blocks[1..] {
            prover.insert_block(b.clone());
        }
        prover.queue_applied(20_000, BK, C1);
        prover.queue_applied(40_000, C1, C2);
        let mut r = l2_relayer(&dir, &prover, &bridge);

        assert_verified(r.tick().await.unwrap(), 65_536);
        assert_eq!(prover.proofs(), 0);
        assert_eq!(prover.events(), [
            ("adopted", 49_152),
            ("rotation", 20_000),
            ("rotation", 40_000),
            ("bundle", 65_536),
        ]);
        let last = bridge.accepted_log().pop().unwrap();
        assert_eq!(last.bk_set_commitment, U256::from(C2));
    }

    /// A rotation on the very boundary another sender verified, not on the
    /// contract yet: the prover adopts that boundary, then proves the rotation
    /// and the next bundle with the set after it.
    #[tokio::test]
    async fn a_rotation_on_the_adopted_boundary_is_still_proven() {
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, BK), (49_152, C1)]);
        let (bridge, prover, mut r) = verified_16384(&dir, &blocks).await;
        sibling_verifies(&bridge, &blocks[1]).await;
        prover.queue_update(rotation(32_768, BK, C1));

        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 32_768,
                ..
            }
        ));
        assert_verified(r.tick().await.unwrap(), 49_152);
        assert_eq!(prover.proofs(), 1);
        assert_eq!(prover.events(), [
            ("bundle", 16_384),
            ("adopted", 32_768),
            ("rotation", 32_768),
            ("bundle", 49_152),
        ]);
    }

    /// Rotations at and past the bundle after the adopted boundary: the prover
    /// keeps the set that signs that bundle until it has proven it.
    #[tokio::test]
    async fn rotations_past_the_next_bundle_wait_for_it_after_adopting() {
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, BK), (49_152, BK), (65_536, C1)]);
        let (bridge, prover, mut r) = verified_16384(&dir, &blocks).await;
        sibling_verifies(&bridge, &blocks[1]).await;
        for (seq, old, new) in [(49_152, BK, C1), (70_000, C1, C2)] {
            sibling_rotates(&bridge, seq, old, new).await;
            prover.queue_applied(seq, old, new);
        }

        assert_verified(r.tick().await.unwrap(), 49_152);
        assert_verified(r.tick().await.unwrap(), 65_536);
        assert_eq!(prover.proofs(), 0);
        assert_eq!(prover.events(), [
            ("bundle", 16_384),
            ("adopted", 32_768),
            ("bundle", 49_152),
            ("rotation", 49_152),
            ("bundle", 65_536),
            ("rotation", 70_000),
        ]);
    }

    /// Another sender lands every bundle first and ours is refused each time.
    /// The bridge moves on, so neither the refusals nor the distance from the
    /// last bundle of ours stops the relayer.
    #[tokio::test]
    async fn losing_every_bundle_to_another_sender_does_not_stop_the_relayer() {
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[1, 2, 3, 4, 5, 6, 7, 8].map(|i| (i * STRIDE_L2, BK)));
        let bridge = Arc::new(FlakyBridge::new(
            Arc::into_inner(l2_bridge()).expect("one owner"),
        ));
        let prover = Arc::new(FakeProver::new(STRIDE_L2, U256::from(BK)));
        for b in &blocks {
            prover.insert_block(b.clone());
        }
        let cfg = cfg_with(dir.path().join("state.json"), STRIDE_L2, 3);
        let mut r = Relayer::new(cfg, prover.clone(), prover.clone(), bridge.clone()).unwrap();
        assert_verified(r.tick().await.unwrap(), STRIDE_L2);

        for b in &blocks[1..7] {
            let refusal = Some("BlockSeqNoNotMonotonic".to_string());
            bridge.verify_script.lock().unwrap().push_back(refusal);
            let out = r.tick().await.unwrap();
            assert!(matches!(out, TickOutcome::BridgeReverted { .. }), "{out:?}");
            assert_eq!(r.state().attempts_since_progress, 1);
            sibling_verifies(&bridge.inner, b).await;
        }
        assert_verified(r.tick().await.unwrap(), 8 * STRIDE_L2);
    }

    /// The bridge moves between the two reads of one tick: the prover is left
    /// alone and catches up on the next tick.
    #[tokio::test]
    async fn a_bridge_that_moves_between_the_reads_is_read_again() {
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, BK), (49_152, BK)]);
        let bridge = Arc::new(FlakyBridge::new(
            Arc::into_inner(l2_bridge()).expect("one owner"),
        ));
        sibling_verifies(&bridge.inner, &blocks[0]).await;
        let lagging = bridge.inner.read_state().await.unwrap();
        sibling_verifies(&bridge.inner, &blocks[1]).await;
        *bridge.rewound.lock().unwrap() = Some(lagging);
        let prover = Arc::new(FakeProver::new(STRIDE_L2, U256::from(BK)));
        prover.insert_block(blocks[2].clone());
        let cfg = cfg_with(dir.path().join("state.json"), STRIDE_L2, 3);
        let mut r = Relayer::new(cfg, prover.clone(), prover.clone(), bridge.clone()).unwrap();

        let out = r.tick().await.unwrap();
        assert!(
            matches!(out, TickOutcome::NotYetAvailable {
                target_seq_no: 16_385
            }),
            "{out:?}"
        );
        assert!(prover.events().is_empty());

        *bridge.rewound.lock().unwrap() = None;
        assert_verified(r.tick().await.unwrap(), 49_152);
        assert_eq!(prover.events(), [("adopted", 32_768), ("bundle", 49_152)]);
    }

    #[tokio::test]
    async fn applied_delta_with_a_foreign_commitment_stops() {
        // The contract applied 20000 from BK to C1. A delta at N leading
        // anywhere else, or from anywhere else, means the prover follows
        // another history: stop at once, before proving anything with it.
        async fn diverging(
            dir: &tempfile::TempDir,
            old: u64,
            new: u64,
        ) -> (
            Arc<FakeProver>,
            Relayer<FakeProver, FakeProver, MockBridgeClient>,
        ) {
            let blocks = boundaries(&[(16_384, BK)]);
            let bridge = l2_bridge();
            sibling_rotates(&bridge, 15_000, BK, BK).await;
            sibling_verifies(&bridge, &blocks[0]).await;
            sibling_rotates(&bridge, 20_000, BK, C1).await;
            let prover = Arc::new(FakeProver::at(STRIDE_L2, U256::from(BK), 15_000, 16_384));
            prover.queue_applied(20_000, old, new);
            let r = l2_relayer(dir, &prover, &bridge);
            (prover, r)
        }

        let dir = tempdir().unwrap();
        let (prover, mut r) = diverging(&dir, BK, FOREIGN).await;
        let err = r.tick().await.unwrap_err();
        assert!(
            matches!(err, RelayerError::BkSetDiverged {
                seq_no: 20_000,
                ..
            }),
            "{err:?}"
        );
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 0);

        // The daemon loop stops on it, as on `Stuck`.
        let dir = tempdir().unwrap();
        let (prover, mut r) = diverging(&dir, FOREIGN, C1).await;
        let backoff = BackoffConfig {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(10),
            multiplier: 2,
        };
        let run = r.run_until_shutdown(backoff, None, std::future::pending());
        let err = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("the daemon must stop on a diverged BK set")
            .unwrap_err();
        assert!(
            matches!(err, RelayerError::BkSetDiverged {
                seq_no: 20_000,
                ..
            }),
            "{err:?}"
        );
        assert_eq!(prover.acks.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rotations_above_the_contract_are_still_proven_and_submitted() {
        let dir = tempdir().unwrap();
        let blocks = boundaries(&[(16_384, BK), (32_768, C1)]);
        let (bridge, prover, mut r) = verified_16384(&dir, &blocks).await;
        prover.queue_update(rotation(20_000, BK, C1));

        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::BkUpdateApplied {
                seq_no: 20_000,
                ..
            }
        ));
        assert_eq!(prover.proofs(), 1);
        assert_verified(r.tick().await.unwrap(), 32_768);
        assert_eq!(
            bridge.read_state().await.unwrap().last_bk_set_update_seq_no,
            20_000
        );
        assert_eq!(prover.events(), [
            ("bundle", 16_384),
            ("rotation", 20_000),
            ("bundle", 32_768),
        ]);
    }
}
