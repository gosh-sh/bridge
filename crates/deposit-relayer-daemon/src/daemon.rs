//! Long-running daemon entry point for the deposit relayer.
//!
//! [`Relayer::run_until_shutdown`] drives `tick()` forever (until a passed-in
//! shutdown future resolves), applying exponential backoff between
//! idle polls or failures and resetting the delay on progress or a new
//! anchor wait. Repeat waits preserve an active failure backoff and reset
//! only idle backoff. It exposes structured [`RelayerMetrics`] for an external
//! scrape and is shutdown-aware via `tokio::select!`, so a SIGINT during a long
//! backoff sleep is honoured at the next tick boundary (never mid-`tick`, so a
//! `Finalized` outcome is always followed by a flushed `state.json`).

use std::{
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use metrics::gauge;
use tracing::{debug, info, warn};

use crate::{
    error::RelayerError,
    metrics as prom,
    relayer::{Relayer, TickOutcome},
    source::DepositSource,
    submitter::AnSubmitter,
    witness::WitnessBuilder,
};

// ──────────────────────────────────────────────────────────────────────
// Backoff configuration
// ──────────────────────────────────────────────────────────────────────

/// Backoff policy for the daemon loop.
///
/// Idle polls and failures multiply the current delay up to `max`.
/// Progress and a newly observed [`TickOutcome::WaitingForAnchor`] reset it
/// to `initial`. Repeat waits hold active failure backoff; without failures,
/// they reset idle backoff so normal anchor polling remains responsive.
#[derive(Clone, Copy, Debug)]
pub struct BackoffConfig {
    pub initial: Duration,
    pub max: Duration,
    pub multiplier: u32,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(2),
            max: Duration::from_secs(60),
            multiplier: 2,
        }
    }
}

impl BackoffConfig {
    /// Reject configs that would busy-loop the daemon.
    pub fn validate(&self) -> Result<(), RelayerError> {
        if self.initial.is_zero() {
            return Err(RelayerError::other(
                "backoff initial delay must be > 0 (got 0s)",
            ));
        }
        if self.multiplier == 0 {
            return Err(RelayerError::other(
                "backoff multiplier must be >= 1 (0 causes a hot loop)",
            ));
        }
        Ok(())
    }

    fn bump(&self, current: Duration) -> Duration {
        let next = current.saturating_mul(self.multiplier);
        if next > self.max {
            self.max
        } else {
            next
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Metrics
// ──────────────────────────────────────────────────────────────────────

/// Atomic counters for one running daemon. All counters are monotonic except
/// `current_backoff_secs`, which tracks the latest backoff, and
/// `last_finalized_deposit_id`, which keeps the highest id finalized.
#[derive(Debug, Default)]
pub struct RelayerMetrics {
    pub ticks_total: AtomicU64,
    pub finalized_total: AtomicU64,
    pub already_finalized_total: AtomicU64,
    pub unprovable_total: AtomicU64,
    pub not_yet_available_total: AtomicU64,
    pub proof_failed_total: AtomicU64,
    pub an_rejected_total: AtomicU64,
    pub tick_errors_total: AtomicU64,
    pub current_backoff_secs: AtomicU64,
    pub last_finalized_deposit_id: AtomicU64,
}

impl RelayerMetrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn snapshot(&self) -> RelayerMetricsSnapshot {
        RelayerMetricsSnapshot {
            ticks: self.ticks_total.load(Ordering::Relaxed),
            finalized: self.finalized_total.load(Ordering::Relaxed),
            already_finalized: self.already_finalized_total.load(Ordering::Relaxed),
            unprovable: self.unprovable_total.load(Ordering::Relaxed),
            not_yet_available: self.not_yet_available_total.load(Ordering::Relaxed),
            proof_failed: self.proof_failed_total.load(Ordering::Relaxed),
            an_rejected: self.an_rejected_total.load(Ordering::Relaxed),
            tick_errors: self.tick_errors_total.load(Ordering::Relaxed),
            current_backoff_secs: self.current_backoff_secs.load(Ordering::Relaxed),
            last_finalized_deposit_id: self.last_finalized_deposit_id.load(Ordering::Relaxed),
        }
    }
}

/// Plain-old-data snapshot of [`RelayerMetrics`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelayerMetricsSnapshot {
    pub ticks: u64,
    pub finalized: u64,
    pub already_finalized: u64,
    pub unprovable: u64,
    pub not_yet_available: u64,
    pub proof_failed: u64,
    pub an_rejected: u64,
    pub tick_errors: u64,
    pub current_backoff_secs: u64,
    pub last_finalized_deposit_id: u64,
}

/// Returned by `run_until_shutdown` after the shutdown future resolves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DaemonRunSummary {
    pub ticks: u64,
    pub finalized: u64,
    pub already_finalized: u64,
    pub unprovable: u64,
    pub not_yet_available: u64,
    pub proof_failed: u64,
    pub an_rejected: u64,
    pub tick_errors: u64,
    /// Ticks that left a wallet-path deposit waiting, with nothing new sent.
    pub wallet_waiting: u64,
    /// Deposits set aside in `wallet_deposit_ids`.
    pub wallet_needed: u64,
    /// Deposits parked because their voucher's callback failed.
    pub needs_owner: u64,
    pub last_outcome: Option<LastOutcome>,
}

/// Tag for [`DaemonRunSummary::last_outcome`]. Avoids embedding the full
/// `TickOutcome` (which carries free-form reasons) in a log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastOutcome {
    Finalized { deposit_id: u64 },
    AlreadyFinalized { deposit_id: u64 },
    NotYetAvailable { deposit_id: u64 },
    WaitingForAnchor { deposit_id: u64 },
    ProofFailed { deposit_id: u64 },
    AnRejected { deposit_id: u64 },
    AnPending { deposit_id: u64 },
    Skipped { deposit_id: u64 },
    Unprovable { deposit_id: u64 },
    WalletWaiting { deposit_id: u64 },
    WalletNeeded { deposit_id: u64 },
    NeedsOwner { deposit_id: u64 },
    TickError,
}

// ──────────────────────────────────────────────────────────────────────
// Relayer::run_until_shutdown
// ──────────────────────────────────────────────────────────────────────

impl<S: DepositSource, W: WitnessBuilder, A: AnSubmitter> Relayer<S, W, A> {
    /// Drive `tick()` forever (or until `shutdown` resolves), applying
    /// exponential backoff on idle polls and failures. A new anchor wait
    /// resets the delay; repeated waits preserve failure backoff but reset
    /// idle backoff when there have been no failures.
    pub async fn run_until_shutdown<F>(
        &mut self,
        backoff: BackoffConfig,
        metrics: Option<Arc<RelayerMetrics>>,
        shutdown: F,
    ) -> Result<DaemonRunSummary, RelayerError>
    where
        F: Future<Output = ()>,
    {
        let mut summary = DaemonRunSummary::default();
        let mut current_delay = backoff.initial;
        // Keep errors latched across repeat waits. Only progress or a newly
        // observed wait can reset their delay; normal idle polls are separate.
        let mut failure_backoff_active = false;
        if let Some(id) = self.state().last_finalized_deposit_id {
            if let Some(m) = &metrics {
                m.last_finalized_deposit_id.fetch_max(id, Ordering::Relaxed);
            }
            seed_finalized_id(id);
        }
        if let Some(m) = &metrics {
            m.current_backoff_secs
                .store(current_delay.as_secs(), Ordering::Relaxed);
        }
        gauge!(prom::BACKOFF_SECONDS).set(current_delay.as_secs_f64());
        tokio::pin!(shutdown);

        loop {
            let tick_started = std::time::Instant::now();
            let outcome_or_err = self.tick().await;
            prom::record_stage("tick", tick_started.elapsed());
            gauge!(prom::LAST_TICK_TIMESTAMP_SECONDS).set(prom::unix_now());
            summary.ticks += 1;
            if let Some(m) = &metrics {
                m.ticks_total.fetch_add(1, Ordering::Relaxed);
            }
            prom::record_tick_outcome(outcome_label(&outcome_or_err));

            failure_backoff_active |= matches!(
                &outcome_or_err,
                Err(_) | Ok(TickOutcome::ProofFailed { .. } | TickOutcome::AnRejected { .. })
            );
            let mut hold_backoff = false;

            let (reset_backoff, last_tag) = match outcome_or_err {
                Ok(TickOutcome::Finalized {
                    deposit_id, ..
                }) => {
                    if let Some(m) = &metrics {
                        m.finalized_total.fetch_add(1, Ordering::Relaxed);
                        m.last_finalized_deposit_id
                            .fetch_max(deposit_id, Ordering::Relaxed);
                    }
                    mark_finalized_high_water(deposit_id);
                    summary.finalized += 1;
                    info!(deposit_id, "daemon: finalized");
                    (true, LastOutcome::Finalized {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::AlreadyFinalized {
                    deposit_id,
                }) => {
                    if let Some(m) = &metrics {
                        m.already_finalized_total.fetch_add(1, Ordering::Relaxed);
                        m.last_finalized_deposit_id
                            .fetch_max(deposit_id, Ordering::Relaxed);
                    }
                    mark_finalized_high_water(deposit_id);
                    summary.already_finalized += 1;
                    // A nullifier skip is "progress" — reset backoff.
                    (true, LastOutcome::AlreadyFinalized {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::NotYetAvailable {
                    deposit_id,
                }) => {
                    if let Some(m) = &metrics {
                        m.not_yet_available_total.fetch_add(1, Ordering::Relaxed);
                    }
                    summary.not_yet_available += 1;
                    (false, LastOutcome::NotYetAvailable {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::WaitingForAnchor {
                    deposit_id,
                    first_wait,
                }) => {
                    if let Some(m) = &metrics {
                        m.not_yet_available_total.fetch_add(1, Ordering::Relaxed);
                    }
                    summary.not_yet_available += 1;
                    // Fresh work resets prior idle/error delay. Rechecking
                    // an existing wait preserves an active error backoff;
                    // with no errors, keep normal anchor polling responsive.
                    let reset = first_wait || !failure_backoff_active;
                    hold_backoff = !reset;
                    (reset, LastOutcome::WaitingForAnchor {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::ProofFailed {
                    deposit_id,
                    reason,
                }) => {
                    if let Some(m) = &metrics {
                        m.proof_failed_total.fetch_add(1, Ordering::Relaxed);
                    }
                    summary.proof_failed += 1;
                    warn!(deposit_id, reason = %reason, "daemon: building the receipt proof failed");
                    (false, LastOutcome::ProofFailed {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::AnRejected {
                    deposit_id,
                    reason,
                }) => {
                    if let Some(m) = &metrics {
                        m.an_rejected_total.fetch_add(1, Ordering::Relaxed);
                    }
                    summary.an_rejected += 1;
                    warn!(deposit_id, reason = %reason, "daemon: AN rejected finalizeDeposit");
                    (false, LastOutcome::AnRejected {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::AnPending {
                    deposit_id,
                    reason,
                }) => {
                    if let Some(m) = &metrics {
                        m.not_yet_available_total.fetch_add(1, Ordering::Relaxed);
                    }
                    summary.not_yet_available += 1;
                    debug!(deposit_id, reason = %reason, "daemon: finalizeDeposit still pending");
                    (false, LastOutcome::AnPending {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::Skipped {
                    deposit_id,
                    reason,
                }) => {
                    summary.already_finalized += 1;
                    warn!(
                        deposit_id,
                        reason = %reason,
                        "daemon: deposit parked; run finalize-one manually",
                    );
                    (true, LastOutcome::Skipped {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::Unprovable {
                    deposit_id,
                    reason,
                }) => {
                    if let Some(m) = &metrics {
                        m.unprovable_total.fetch_add(1, Ordering::Relaxed);
                    }
                    summary.unprovable += 1;
                    warn!(
                        deposit_id,
                        reason = %reason,
                        "daemon: deposit cannot be finalized from its receipt; recorded in \
                         unprovable_deposit_ids. finalize-one cannot help",
                    );
                    (true, LastOutcome::Unprovable {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::WalletWaiting {
                    deposit_id,
                    reason,
                }) => {
                    summary.wallet_waiting += 1;
                    debug!(deposit_id, reason = %reason, "daemon: wallet-path deposit waits");
                    // Like a repeated anchor wait: not a failure, and an
                    // active failure backoff is held, not reset. The deposit's
                    // own retry deadline holds it (a minute after a send
                    // confirmed never to have run, five minutes at the daily
                    // cap), so the next tick serves the other deposits.
                    let reset = !failure_backoff_active;
                    hold_backoff = !reset;
                    (reset, LastOutcome::WalletWaiting {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::WalletNeeded {
                    deposit_id,
                }) => {
                    summary.wallet_needed += 1;
                    warn!(
                        deposit_id,
                        "daemon: deposit needs a send from a wallet; recorded in \
                         wallet_deposit_ids. Configure the operator's wallet, or finalize it by \
                         hand with prove-one and finalize-one",
                    );
                    (true, LastOutcome::WalletNeeded {
                        deposit_id,
                    })
                },
                Ok(TickOutcome::NeedsOwner {
                    deposit_id,
                    reason,
                }) => {
                    summary.needs_owner += 1;
                    warn!(
                        deposit_id,
                        reason = %reason,
                        "daemon: deposit parked for the bridge owner: its voucher's callback failed",
                    );
                    (true, LastOutcome::NeedsOwner {
                        deposit_id,
                    })
                },
                Err(e) if e.stops_daemon() => return Err(e),
                Err(e) => {
                    if let Some(m) = &metrics {
                        m.tick_errors_total.fetch_add(1, Ordering::Relaxed);
                    }
                    summary.tick_errors += 1;
                    warn!(error = ?e, "daemon: tick failed, will back off");
                    (false, LastOutcome::TickError)
                },
            };
            summary.last_outcome = Some(last_tag);

            if reset_backoff {
                current_delay = backoff.initial;
                failure_backoff_active = false;
            } else if !hold_backoff {
                current_delay = backoff.bump(current_delay);
            }
            if let Some(m) = &metrics {
                m.current_backoff_secs
                    .store(current_delay.as_secs(), Ordering::Relaxed);
            }
            gauge!(prom::BACKOFF_SECONDS).set(current_delay.as_secs_f64());

            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    info!(?summary, "daemon: shutdown signalled, exiting");
                    return Ok(summary);
                }
                _ = tokio::time::sleep(current_delay) => {}
            }
        }
    }
}

/// The `outcome` label of `deposit_relayer_ticks_total` for one tick result.
fn outcome_label(outcome: &Result<TickOutcome, RelayerError>) -> &'static str {
    match outcome {
        Ok(TickOutcome::Finalized {
            ..
        }) => "finalized",
        Ok(TickOutcome::AlreadyFinalized {
            ..
        }) => "already_finalized",
        Ok(TickOutcome::NotYetAvailable {
            ..
        }) => "not_yet_available",
        Ok(TickOutcome::WaitingForAnchor {
            ..
        }) => "waiting_for_anchor",
        Ok(TickOutcome::ProofFailed {
            ..
        }) => "proof_failed",
        Ok(TickOutcome::AnRejected {
            ..
        }) => "an_rejected",
        Ok(TickOutcome::AnPending {
            ..
        }) => "an_pending",
        Ok(TickOutcome::Skipped {
            ..
        }) => "skipped",
        Ok(TickOutcome::Unprovable {
            ..
        }) => "unprovable",
        Ok(TickOutcome::WalletWaiting {
            ..
        }) => "wallet_waiting",
        Ok(TickOutcome::WalletNeeded {
            ..
        }) => "wallet_needed",
        Ok(TickOutcome::NeedsOwner {
            ..
        }) => "needs_owner",
        Err(_) => "error",
    }
}

/// Gauges that move when a deposit is (found) finalized on AN.
/// The id gauge is a high-water mark: a later retry of a lower id must not
/// move it backwards. The timestamp is only set on a real outcome, never
/// at startup, so a restart does not hide a stalled relayer.
fn mark_finalized_high_water(deposit_id: u64) {
    seed_finalized_id(deposit_id);
    gauge!(prom::LAST_FINALIZED_TIMESTAMP_SECONDS).set(prom::unix_now());
}

fn seed_finalized_id(deposit_id: u64) {
    static HIGH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let high = HIGH
        .fetch_max(deposit_id, std::sync::atomic::Ordering::Relaxed)
        .max(deposit_id);
    gauge!(prom::LAST_FINALIZED_DEPOSIT_ID).set(high as f64);
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc, time::Duration};

    use alloy::primitives::{Address, B256, U256};
    use tempfile::tempdir;
    use tokio::sync::oneshot;

    use super::*;
    use crate::{
        relayer::{Relayer, RelayerConfig},
        source::InMemoryDepositSource,
        submitter::MockAnSubmitter,
        types::DepositEvent,
        witness::MockWitnessBuilder,
    };

    type R = Relayer<InMemoryDepositSource, MockWitnessBuilder, MockAnSubmitter>;

    fn deposit(id: u64) -> DepositEvent {
        DepositEvent {
            deposit_id: id,
            token: Address::repeat_byte(0x7c),
            sender: Address::repeat_byte(0x11),
            amount: U256::from(id * 100 + 1),
            an_account: B256::repeat_byte(0x33),
            timestamp: U256::ZERO,
            tx_hash: B256::repeat_byte(0xaa),
            log_index: 0,
            block_number: 100 + id,
            block_hash: B256::repeat_byte(0xcd),
            source_contract: Address::repeat_byte(0x22),
            source_chain_id: 1,
        }
    }

    fn make_relayer(
        source: Arc<InMemoryDepositSource>,
        submitter: Arc<MockAnSubmitter>,
        state_path: PathBuf,
    ) -> R {
        let cfg = RelayerConfig {
            state_path,
            start_deposit_id: 0,
            poll_interval: Duration::from_millis(0),
            deployment: None,
            force_state: false,
            skip_after_attempts: None,
            outstanding_backoff_secs: 0,
            anchor_wait_warn_after_secs: 0,
            scan_cursor: None,
        };
        Relayer::new(cfg, source, Arc::new(MockWitnessBuilder::new()), submitter).unwrap()
    }

    fn fast_backoff() -> BackoffConfig {
        BackoffConfig {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(80),
            multiplier: 2,
        }
    }

    #[test]
    fn backoff_rejects_zero_multiplier() {
        let b = BackoffConfig {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(10),
            multiplier: 0,
        };
        assert!(b.validate().is_err());
    }

    #[test]
    fn backoff_rejects_zero_initial() {
        let b = BackoffConfig {
            initial: Duration::ZERO,
            max: Duration::from_secs(10),
            multiplier: 2,
        };
        assert!(b.validate().is_err());
    }

    #[test]
    fn backoff_bump_caps_at_max() {
        let b = BackoffConfig {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(50),
            multiplier: 3,
        };
        let mut d = b.initial;
        d = b.bump(d);
        assert_eq!(d, Duration::from_millis(30));
        d = b.bump(d);
        assert_eq!(d, b.max);
        d = b.bump(d);
        assert_eq!(d, b.max);
    }

    /// A light client the bridge registers is missing from its thread's
    /// finalized state: each tick signs nothing and tries again, and once the
    /// thread has moved on by `ABSENT_FOR_BLOCKS` blocks without it the daemon
    /// stops with what it read.
    #[tokio::test(start_paused = true)]
    async fn daemon_stops_once_a_missing_account_is_gone() {
        use acki_nacki_interface::{
            account_watch::{ABSENT_AT_LEAST, ABSENT_FOR_BLOCKS},
            ExtendedAddress, MockAccountError, MockAckiNacki,
        };
        use serde_json::json;

        use crate::sender::{SenderCheck, StartCheck};

        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new());
        source.insert(DepositEvent {
            source_chain_id: 11_155_111,
            ..deposit(0)
        });
        let submitter = Arc::new(MockAnSubmitter::accepting());
        let client = Arc::new(MockAckiNacki::new());
        let bridge = ExtendedAddress::from_legacy(&"11".repeat(32), None).unwrap();
        let lc = format!("{}::{}", bridge.dapp_id(), "22".repeat(32));
        client.set_getter(
            &bridge.to_string(),
            "getOwnerPubkey",
            json!({}),
            json!({"value0":"1"}),
        );
        for (id, value) in [
            ("1", String::new()),
            ("11155111", format!("0:{}", "22".repeat(32))),
            ("560048", String::new()),
        ] {
            client.set_getter(
                &bridge.to_string(),
                "getLightClient",
                json!({"l1ChainId":id}),
                json!({"value0":value}),
            );
        }
        let missing = |height| {
            Some(MockAccountError::NotFound {
                thread_id: "00ab".into(),
                height,
            })
        };
        client.set_account_error(&lc, missing(100));
        let check = SenderCheck::start(
            client.clone(),
            bridge,
            11_155_111,
            Some([9; 32]),
            None,
            StartCheck::RetryBeforeSends,
        )
        .await
        .unwrap();
        let mut relayer = make_relayer(source, submitter.clone(), dir.path().join("state.json"))
            .with_sender_check(check);
        let error = relayer.tick().await.unwrap_err();
        assert!(!error.stops_daemon(), "{error}");
        assert!(
            error.to_string().contains(&format!(
                "light client for chain 11155111 ({lc}) does not exist in thread 00ab at height \
                 100"
            )),
            "{error}"
        );
        tokio::time::advance(ABSENT_AT_LEAST).await;
        client.set_account_error(&lc, missing(100 + ABSENT_FOR_BLOCKS));
        let stopped = relayer
            .run_until_shutdown(fast_backoff(), None, std::future::pending())
            .await;
        assert!(
            matches!(&stopped, Err(RelayerError::AccountGone(why)) if why.contains(&lc)),
            "{stopped:?}"
        );
        assert_eq!(submitter.finalized_count(), 0);
    }

    /// The bridge missing from its thread's finalized state fails every tick
    /// on the first read of it, the canonical-chain gate, before the sender
    /// check: the daemon still stops once the thread has moved on without
    /// it for a while.
    #[tokio::test(start_paused = true)]
    async fn daemon_stops_once_its_bridge_stays_missing() {
        use acki_nacki_interface::{
            account_watch::{ABSENT_AT_LEAST, ABSENT_FOR_BLOCKS},
            ExtendedAddress, MockAccountError, MockAckiNacki,
        };

        use crate::{
            sender::{SenderCheck, StartCheck},
            submitter::{AnInterfaceSubmitter, AnSubmitConfig},
        };

        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new());
        source.insert(DepositEvent {
            source_chain_id: 11_155_111,
            ..deposit(0)
        });
        let client = Arc::new(MockAckiNacki::new());
        let bridge = ExtendedAddress::from_legacy(&"11".repeat(32), None).unwrap();
        let missing = |height| {
            Some(MockAccountError::NotFound {
                thread_id: "00ab".into(),
                height,
            })
        };
        client.set_account_error(&bridge.to_string(), missing(100));
        let check = SenderCheck::start(
            client.clone(),
            bridge.clone(),
            11_155_111,
            Some([9; 32]),
            None,
            StartCheck::RetryBeforeSends,
        )
        .await
        .unwrap();
        let submitter = Arc::new(AnInterfaceSubmitter::new(client.clone(), AnSubmitConfig {
            from: format!("{0}::{0}", "33".repeat(32)),
            token_bridge: bridge.to_string(),
            confirm_timeout_secs: 1,
        }));
        let cfg = RelayerConfig {
            state_path: dir.path().join("state.json"),
            start_deposit_id: 0,
            poll_interval: Duration::from_millis(0),
            deployment: None,
            force_state: false,
            skip_after_attempts: None,
            outstanding_backoff_secs: 0,
            anchor_wait_warn_after_secs: 0,
            scan_cursor: None,
        };
        let mut relayer = Relayer::new(cfg, source, Arc::new(MockWitnessBuilder::new()), submitter)
            .unwrap()
            .with_sender_check(check);
        let mut height = 100;
        let stopped = loop {
            client.set_account_error(&bridge.to_string(), missing(height));
            match relayer.tick().await {
                Err(e) if e.stops_daemon() => break e,
                Err(_) => {},
                Ok(outcome) => panic!("a tick without the bridge went on: {outcome:?}"),
            }
            assert!(height < 100 + 4 * ABSENT_FOR_BLOCKS, "never taken for gone");
            height += ABSENT_FOR_BLOCKS / 2;
            tokio::time::advance(ABSENT_AT_LEAST / 2).await;
        };
        assert!(
            matches!(&stopped, RelayerError::AccountGone(why) if why.contains(&bridge.to_string())),
            "{stopped}"
        );
        assert_eq!(client.transaction_count(), 0);
    }

    /// A daemon with no deposit to work on over a Sepolia bridge at `11::11`
    /// whose light client at `11::22` is missing from its thread's finalized
    /// state at start, at height 100.
    async fn idle_daemon_without_its_light_client() -> (
        Arc<acki_nacki_interface::MockAckiNacki>,
        Arc<InMemoryDepositSource>,
        R,
        String,
        tempfile::TempDir,
    ) {
        use acki_nacki_interface::{ExtendedAddress, MockAccountError, MockAckiNacki};
        use serde_json::json;

        use crate::sender::{SenderCheck, StartCheck};

        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new());
        let client = Arc::new(MockAckiNacki::new());
        let bridge = ExtendedAddress::from_legacy(&"11".repeat(32), None).unwrap();
        let lc = format!("{}::{}", bridge.dapp_id(), "22".repeat(32));
        client.set_getter(
            &bridge.to_string(),
            "getOwnerPubkey",
            json!({}),
            json!({"value0":"1"}),
        );
        for (id, value) in [
            ("1", String::new()),
            ("11155111", format!("0:{}", "22".repeat(32))),
            ("560048", String::new()),
        ] {
            client.set_getter(
                &bridge.to_string(),
                "getLightClient",
                json!({"l1ChainId":id}),
                json!({"value0":value}),
            );
        }
        client.set_getter(&lc, "getConfig", json!({}), json!({"ownerPubkey":"2"}));
        client.set_account_error(
            &lc,
            Some(MockAccountError::NotFound {
                thread_id: "00ab".into(),
                height: 100,
            }),
        );
        let check = SenderCheck::start(
            client.clone(),
            bridge,
            11_155_111,
            Some([9; 32]),
            None,
            StartCheck::RetryBeforeSends,
        )
        .await
        .unwrap();
        let relayer = make_relayer(
            source.clone(),
            Arc::new(MockAnSubmitter::accepting()),
            dir.path().join("state.json"),
        )
        .with_sender_check(check);
        (client, source, relayer, lc, dir)
    }

    /// A light client missing only at start, as one just deployed can be, is
    /// forgotten by the first idle tick: no alarm, and no stop when the first
    /// deposit an hour later meets a single miss.
    #[tokio::test(start_paused = true)]
    async fn an_idle_daemon_forgets_a_light_client_missing_only_at_start() {
        use acki_nacki_interface::{IAckiNacki, MockAccountError};

        let (client, source, mut relayer, lc, _dir) = idle_daemon_without_its_light_client().await;
        assert!(client.account_watch().unwrap().unreadable_since().is_some());
        client.set_account_error(&lc, None);
        relayer.tick().await.unwrap();
        assert_eq!(client.account_watch().unwrap().unreadable_since(), None);
        tokio::time::advance(Duration::from_secs(3600)).await;
        source.insert(DepositEvent {
            source_chain_id: 11_155_111,
            ..deposit(0)
        });
        client.set_account_error(
            &lc,
            Some(MockAccountError::NotFound {
                thread_id: "00ab".into(),
                height: 11_000,
            }),
        );
        let missed = relayer.tick().await.unwrap_err();
        assert!(!missed.stops_daemon(), "{missed}");
    }

    /// A light client missing all along stops an idle daemon once its thread
    /// has moved on without it for a while: each tick checks it again.
    #[tokio::test(start_paused = true)]
    async fn an_idle_daemon_stops_on_a_light_client_missing_all_along() {
        use acki_nacki_interface::{
            account_watch::{ABSENT_AT_LEAST, ABSENT_FOR_BLOCKS},
            MockAccountError,
        };

        let (client, _source, mut relayer, lc, _dir) = idle_daemon_without_its_light_client().await;
        let mut height = 100;
        let stopped = loop {
            height += ABSENT_FOR_BLOCKS / 2;
            tokio::time::advance(ABSENT_AT_LEAST / 2).await;
            client.set_account_error(
                &lc,
                Some(MockAccountError::NotFound {
                    thread_id: "00ab".into(),
                    height,
                }),
            );
            match relayer.tick().await {
                Err(e) if e.stops_daemon() => break e,
                _ => assert!(height < 100 + 4 * ABSENT_FOR_BLOCKS, "never taken for gone"),
            }
        };
        assert!(
            matches!(&stopped, RelayerError::AccountGone(why) if why.contains(&lc)),
            "{stopped}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_exits_on_pre_resolved_shutdown_after_one_tick() {
        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new()); // empty
        let submitter = Arc::new(MockAnSubmitter::accepting());
        let mut relayer = make_relayer(source, submitter, dir.path().join("state.json"));
        let metrics = RelayerMetrics::new();

        let (tx, rx) = oneshot::channel::<()>();
        tx.send(()).unwrap();
        let shutdown = async move {
            let _ = rx.await;
        };

        let summary = relayer
            .run_until_shutdown(fast_backoff(), Some(metrics.clone()), shutdown)
            .await
            .unwrap();

        assert_eq!(summary.ticks, 1);
        assert_eq!(summary.not_yet_available, 1);
        assert_eq!(metrics.snapshot().not_yet_available, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_finalizes_5_then_shuts_down() {
        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new());
        for id in 0..5 {
            source.insert(deposit(id));
        }
        let submitter = Arc::new(MockAnSubmitter::accepting());
        let mut relayer = make_relayer(source, submitter, dir.path().join("state.json"));
        let metrics = RelayerMetrics::new();
        let metrics_for_check = metrics.clone();

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if metrics_for_check.finalized_total.load(Ordering::Relaxed) >= 5 {
                    let _ = shutdown_tx.send(());
                    break;
                }
            }
        });

        let summary = relayer
            .run_until_shutdown(fast_backoff(), Some(metrics.clone()), async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();

        assert!(summary.finalized >= 5, "{summary:?}");
        assert_eq!(summary.an_rejected, 0);
        assert_eq!(summary.tick_errors, 0);
        assert!(metrics.snapshot().last_finalized_deposit_id >= 4);
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_backoff_grows_on_consecutive_not_available() {
        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new()); // empty
        let submitter = Arc::new(MockAnSubmitter::accepting());
        let mut relayer = make_relayer(source, submitter, dir.path().join("state.json"));
        let metrics = RelayerMetrics::new();
        let metrics_for_check = metrics.clone();

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if metrics_for_check.ticks_total.load(Ordering::Relaxed) >= 4 {
                    let _ = shutdown_tx.send(());
                    break;
                }
            }
        });

        let _ = relayer
            .run_until_shutdown(fast_backoff(), Some(metrics.clone()), async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();

        let snap = metrics.snapshot();
        assert!(snap.not_yet_available >= 4);
        assert_eq!(snap.finalized, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_counts_an_unprovable_deposit_apart_from_finalized() {
        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new());
        source.insert(deposit(0));
        let cfg = RelayerConfig {
            poll_interval: Duration::from_millis(0),
            ..RelayerConfig::new(dir.path().join("state.json"))
        };
        let mut relayer = Relayer::new(
            cfg,
            source,
            Arc::new(MockWitnessBuilder::unprovable_on(0)),
            Arc::new(MockAnSubmitter::accepting()),
        )
        .unwrap();
        let metrics = RelayerMetrics::new();
        let (tx, rx) = oneshot::channel::<()>();
        tx.send(()).unwrap();
        let summary = relayer
            .run_until_shutdown(fast_backoff(), Some(metrics.clone()), async {
                let _ = rx.await;
            })
            .await
            .unwrap();
        assert_eq!(summary.unprovable, 1, "{summary:?}");
        assert_eq!(summary.already_finalized, 0, "{summary:?}");
        assert_eq!(summary.finalized, 0, "{summary:?}");
        assert_eq!(metrics.snapshot().unprovable, 1);
        assert_eq!(metrics.snapshot().already_finalized, 0);
        assert!(matches!(
            summary.last_outcome,
            Some(LastOutcome::Unprovable {
                deposit_id: 0
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_counts_a_deposit_that_needs_a_wallet_apart_from_finalized_and_failed() {
        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new());
        // Over the gas an external message may spend, within a transaction.
        source.insert(DepositEvent {
            log_index: 250,
            ..deposit(0)
        });
        let mut relayer = make_relayer(
            source,
            Arc::new(MockAnSubmitter::accepting()),
            dir.path().join("state.json"),
        );
        let metrics = RelayerMetrics::new();
        let (tx, rx) = oneshot::channel::<()>();
        tx.send(()).unwrap();
        let summary = relayer
            .run_until_shutdown(fast_backoff(), Some(metrics.clone()), async {
                let _ = rx.await;
            })
            .await
            .unwrap();
        assert_eq!(summary.wallet_needed, 1, "{summary:?}");
        assert_eq!(summary.finalized + summary.already_finalized, 0);
        assert_eq!(summary.tick_errors + summary.an_rejected, 0);
        assert_eq!(
            summary.last_outcome,
            Some(LastOutcome::WalletNeeded {
                deposit_id: 0
            })
        );
        assert_eq!(metrics.snapshot().tick_errors, 0);
        assert_eq!(relayer.state().wallet_deposit_ids, vec![0]);
    }

    /// The daemon's own short delay after a wallet wait does not bring the
    /// next send of a deposit whose send was confirmed never to have run back
    /// early: the deposit's own deadline holds it, and other deposits are
    /// served meanwhile.
    #[tokio::test(start_paused = true)]
    async fn daemon_holds_the_send_after_one_that_never_ran_for_its_delay_and_serves_others_meanwhile(
    ) {
        use crate::wallet::{fake::FakeWalletIo, Absence, SendAnswer, SignedSend};

        const START: u64 = 1_800_000_000;
        let dir = tempdir().unwrap();
        let source = Arc::new(InMemoryDepositSource::new());
        let wallet_deposit = DepositEvent {
            log_index: 250,
            ..deposit(0)
        };
        source.insert(wallet_deposit.clone());
        let io = Arc::new(FakeWalletIo::new("0:aa::bb"));
        let message = |n: u64, expire_unix: u64| SignedSend {
            boc_base64: "A".repeat(1_000),
            message_id: format!("{n:064x}"),
            expire_unix,
            value: MockWitnessBuilder::new()
                .witness_for(&wallet_deposit)
                .wallet_value(),
            time_ms: 1_700_000_000_000,
        };
        // The node takes nothing, and no message ever ran: the first send is
        // closed 30 seconds in, when it is looked at again, and the next send
        // waits a minute after that.
        io.answer_sign(Ok(message(1, START + 600)))
            .answer_sign(Ok(message(2, START + 600)))
            .answer_send(SendAnswer::NotTaken {
                reason: "QUEUE_OVERFLOW".to_owned(),
            })
            .answer_absence(Ok(Absence::Confirmed));
        let started = tokio::time::Instant::now();
        let mut relayer = make_relayer(
            source.clone(),
            Arc::new(MockAnSubmitter::accepting()),
            dir.path().join("state.json"),
        )
        .with_clock(move || START + started.elapsed().as_secs())
        .with_wallet(io.clone(), 20);
        let summary = relayer
            .run_until_shutdown(fast_backoff(), None, async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                source.insert(deposit(1));
                tokio::time::sleep(Duration::from_secs(79)).await;
                assert_eq!(
                    io.sent_message_ids().len(),
                    1,
                    "sent again before the closed send's delay was over"
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
            })
            .await
            .unwrap();
        assert_eq!(io.sent_message_ids().len(), 2);
        assert_eq!(summary.finalized, 1, "{summary:?}");
    }
}
