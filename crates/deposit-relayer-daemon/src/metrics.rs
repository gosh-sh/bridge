//! Prometheus metrics of the deposit relayer (`metrics` facade).
//!
//! Every `metrics::*` macro in this crate records into whatever recorder the
//! binary installs; `deposit-relayer daemon --metrics-addr` installs the
//! Prometheus text exporter (`GET /metrics`). Without a recorder the macros
//! are no-ops, so the library and its tests carry no cost.
//!
//! Names are stable operator API (dashboards and alert rules key on them):
//!
//! | Metric | Type | Labels | Meaning |
//! |---|---|---|---|
//! | `deposit_relayer_ticks_total` | counter | `outcome` | One per `tick()`: `finalized`, `already_finalized`, `not_yet_available`, `waiting_for_anchor`, `proof_failed`, `an_rejected`, `an_pending`, `skipped`, `unprovable`, `wallet_waiting`, `wallet_needed`, `needs_owner`, `error` |
//! | `deposit_relayer_stage_duration_seconds` | histogram | `stage` | Wall time of `is_finalized`, `is_block_accepted`, `fetch_event`, `prove` (collecting the block header and receipt proof), `submit`, and the whole `tick` |
//! | `deposit_relayer_eth_get_logs_total` | counter | `outcome` | `eth_getLogs` calls: `ok`, `retry` (retryable error, retried), `error` (given up) |
//! | `deposit_relayer_eth_scanned_blocks_total` | counter | | Blocks covered by `eth_getLogs` windows (the idle-scan cost) |
//! | `deposit_relayer_eth_safe_head_block` | gauge | | `head - confirmations` at the last scan |
//! | `deposit_relayer_eth_scan_from_block` | gauge | | First block of the last `eth_getLogs` scan (cursor + 1, or `--from-block`); a tick that finds no new deposit by `depositCounter()` makes no scan and leaves it |
//! | `deposit_relayer_eth_deposit_counter` | gauge | | `AckiNackiBridge.depositCounter()` on Ethereum, polled by the daemon; `counter - (last_finalized + 1)` is the backlog of ids at or above the high-water mark (outstanding ids below it are extra). `last_finalized` is seeded from `state.json` `last_finalized_deposit_id` on start |
//! | `deposit_relayer_target_deposit_id` | gauge | | The `depositId` the loop is working on |
//! | `deposit_relayer_last_finalized_deposit_id` | gauge | | Highest `depositId` finalized (or found finalized) on AN; seeded from `state.json` `last_finalized_deposit_id` on start (parked/unprovable ids are not in that field) and never moves backwards when a lower outstanding id completes |
//! | `deposit_relayer_attempts_since_progress` | gauge | | Attempt count of the last failed outstanding id (`state.json`); reset when any id finalizes. Waiting for a deposit nobody made yet is not an attempt |
//! | `deposit_relayer_parked_deposits` | gauge | | Deposits the relayer stopped retrying (`state.json` → `parked_deposit_ids`): after `--skip-after-attempts` or two sends from the wallet without a credit, which need `finalize-one`; or because their voucher's callback failed, which needs the bridge owner (`finalize-one` cannot help) |
//! | `deposit_relayer_unprovable_deposits` | gauge | | Deposits that cannot be finalized from their receipt (failed transaction, a log the AN bridge does not read, over the message limit) (`state.json` → `unprovable_deposit_ids`) |
//! | `deposit_relayer_outstanding_deposits` | gauge | | Deposits still to retry, including anchor waits (`state.json` → `outstanding_deposits`, less the entries of deposits in `wallet_deposit_ids`) |
//! | `deposit_relayer_wallet_deposits` | gauge | | Deposits that need a send from a wallet while none is configured or sending is off (`state.json` → `wallet_deposit_ids`); a start with a wallet puts them back in the queue |
//! | `deposit_relayer_wallet_attempts_open` | gauge | | Sends from the operator's wallet whose outcome is not settled yet (`state.json` → `wallet_attempts`); nothing new is sent for such a deposit, so one that stays open needs the operator |
//! | `deposit_relayer_wallet_sends_total` | counter | | Messages handed to the node from the operator's wallet, whatever the node answered; each counts against the caps, and the wallet pays for those that ran |
//! | `deposit_relayer_waiting_for_anchor` | gauge | | Outstanding deposits waiting for an AN block anchor |
//! | `deposit_relayer_oldest_anchor_wait_timestamp_seconds` | gauge | | First observation of the oldest anchor wait (persisted); 0 when none |
//! | `deposit_relayer_backoff_seconds` | gauge | | Sleep the daemon applies after the last tick |
//! | `deposit_relayer_last_tick_timestamp_seconds` | gauge | | Unix time of the last completed tick |
//! | `deposit_relayer_last_finalized_timestamp_seconds` | gauge | | Unix time of the last `finalized` / `already_finalized` outcome |
//! | `deposit_relayer_scan_done_through_block` | gauge | | The log-scan cursor persisted in `state.json` (`scan_done_through_block`): no block up to it holds a deposit still to *discover*. Outstanding ids with a stored tx are retried from that, not from this cursor |
//! | `deposit_relayer_account_unreadable_since_timestamp_seconds` | gauge | | Unix time since which an account the daemon reads (the bridge, a light client the bridge registers) has not been readable: missing from its thread's finalized state, a state the node cannot read now, or no answer; 0 while every account read last answered. Nothing that needs the account is signed meanwhile; after 10 minutes it is also logged as an error, every 10 minutes |
//! | `deposit_relayer_build_info` | gauge | `version` | Always 1; the crate version |
//! | `deposit_relayer_start_timestamp_seconds` | gauge | | Unix time the daemon started |

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metrics::{
    counter, describe_counter, describe_gauge, describe_histogram, gauge, histogram, Unit,
};

pub const TICKS_TOTAL: &str = "deposit_relayer_ticks_total";
pub const STAGE_DURATION_SECONDS: &str = "deposit_relayer_stage_duration_seconds";
pub const ETH_GET_LOGS_TOTAL: &str = "deposit_relayer_eth_get_logs_total";
pub const ETH_SCANNED_BLOCKS_TOTAL: &str = "deposit_relayer_eth_scanned_blocks_total";
pub const ETH_SAFE_HEAD_BLOCK: &str = "deposit_relayer_eth_safe_head_block";
pub const ETH_SCAN_FROM_BLOCK: &str = "deposit_relayer_eth_scan_from_block";
pub const ETH_DEPOSIT_COUNTER: &str = "deposit_relayer_eth_deposit_counter";
pub const TARGET_DEPOSIT_ID: &str = "deposit_relayer_target_deposit_id";
pub const LAST_FINALIZED_DEPOSIT_ID: &str = "deposit_relayer_last_finalized_deposit_id";
pub const ATTEMPTS_SINCE_PROGRESS: &str = "deposit_relayer_attempts_since_progress";
pub const PARKED_DEPOSITS: &str = "deposit_relayer_parked_deposits";
pub const UNPROVABLE_DEPOSITS: &str = "deposit_relayer_unprovable_deposits";
pub const OUTSTANDING_DEPOSITS: &str = "deposit_relayer_outstanding_deposits";
pub const WALLET_DEPOSITS: &str = "deposit_relayer_wallet_deposits";
pub const WALLET_ATTEMPTS_OPEN: &str = "deposit_relayer_wallet_attempts_open";
pub const WALLET_SENDS_TOTAL: &str = "deposit_relayer_wallet_sends_total";
pub const WAITING_FOR_ANCHOR: &str = "deposit_relayer_waiting_for_anchor";
pub const OLDEST_ANCHOR_WAIT_TIMESTAMP_SECONDS: &str =
    "deposit_relayer_oldest_anchor_wait_timestamp_seconds";
pub const BACKOFF_SECONDS: &str = "deposit_relayer_backoff_seconds";
pub const LAST_TICK_TIMESTAMP_SECONDS: &str = "deposit_relayer_last_tick_timestamp_seconds";
pub const LAST_FINALIZED_TIMESTAMP_SECONDS: &str =
    "deposit_relayer_last_finalized_timestamp_seconds";
pub const SCAN_DONE_THROUGH_BLOCK: &str = "deposit_relayer_scan_done_through_block";
pub const ACCOUNT_UNREADABLE_SINCE: &str =
    "deposit_relayer_account_unreadable_since_timestamp_seconds";
pub const BUILD_INFO: &str = "deposit_relayer_build_info";
pub const START_TIMESTAMP_SECONDS: &str = "deposit_relayer_start_timestamp_seconds";

/// Register the help strings and units with the installed recorder. Call once
/// after the exporter is installed; harmless without one.
pub fn describe() {
    describe_gauge!(
        WAITING_FOR_ANCHOR,
        "Deposits waiting for their Ethereum block anchor on AN."
    );
    describe_gauge!(
        OLDEST_ANCHOR_WAIT_TIMESTAMP_SECONDS,
        Unit::Seconds,
        "Unix time of the oldest outstanding anchor wait; persisted across restarts, or 0 when \
         none."
    );
    describe_counter!(TICKS_TOTAL, "Relayer ticks by outcome (label `outcome`).");
    describe_histogram!(
        STAGE_DURATION_SECONDS,
        Unit::Seconds,
        "Wall time of one tick stage (label `stage`: is_finalized, is_block_accepted, \
         fetch_event, prove, submit, tick)."
    );
    describe_counter!(
        ETH_GET_LOGS_TOTAL,
        "eth_getLogs calls by outcome (label `outcome`: ok, retry, error)."
    );
    describe_counter!(
        ETH_SCANNED_BLOCKS_TOTAL,
        "Ethereum blocks covered by eth_getLogs windows."
    );
    describe_gauge!(
        ETH_SAFE_HEAD_BLOCK,
        "Ethereum head minus confirmations at the last scan."
    );
    describe_gauge!(
        ETH_SCAN_FROM_BLOCK,
        "First block of the last eth_getLogs scan."
    );
    describe_gauge!(
        ETH_DEPOSIT_COUNTER,
        "AckiNackiBridge.depositCounter() on Ethereum, as last polled."
    );
    describe_gauge!(TARGET_DEPOSIT_ID, "depositId the loop is working on.");
    describe_gauge!(
        LAST_FINALIZED_DEPOSIT_ID,
        "Highest depositId finalized on AN; seeded from last_finalized_deposit_id on start and \
         never moves backwards."
    );
    describe_gauge!(
        ATTEMPTS_SINCE_PROGRESS,
        "Attempt count of the last failed outstanding id; reset when any id finalizes."
    );
    describe_gauge!(
        PARKED_DEPOSITS,
        "Deposits the relayer stopped retrying: after --skip-after-attempts or two wallet sends \
         without a credit (finalize-one), or because their voucher's callback failed (the bridge \
         owner)."
    );
    describe_gauge!(
        UNPROVABLE_DEPOSITS,
        "Deposits that cannot be finalized from their receipt."
    );
    describe_gauge!(
        OUTSTANDING_DEPOSITS,
        "Deposits still to retry, including anchor waits (state.json outstanding_deposits, less \
         the deposits in wallet_deposit_ids)."
    );
    describe_gauge!(
        WALLET_DEPOSITS,
        "Deposits that need a send from a wallet while none is configured or sending is off \
         (state.json wallet_deposit_ids)."
    );
    describe_gauge!(
        WALLET_ATTEMPTS_OPEN,
        "Sends from the operator's wallet whose outcome is not settled yet (state.json \
         wallet_attempts)."
    );
    describe_counter!(
        WALLET_SENDS_TOTAL,
        "Messages handed to the node from the operator's wallet."
    );
    describe_gauge!(
        BACKOFF_SECONDS,
        Unit::Seconds,
        "Sleep applied after the last tick."
    );
    describe_gauge!(
        LAST_TICK_TIMESTAMP_SECONDS,
        Unit::Seconds,
        "Unix time of the last completed tick."
    );
    describe_gauge!(
        LAST_FINALIZED_TIMESTAMP_SECONDS,
        Unit::Seconds,
        "Unix time of the last finalized or already_finalized outcome."
    );
    describe_gauge!(
        SCAN_DONE_THROUGH_BLOCK,
        "Log-scan cursor persisted in state.json (scan_done_through_block)."
    );
    describe_gauge!(
        ACCOUNT_UNREADABLE_SINCE,
        Unit::Seconds,
        "Unix time since which an account the daemon reads has not been readable; 0 when none."
    );
    describe_gauge!(
        BUILD_INFO,
        "Always 1; label `version` is the crate version."
    );
    describe_gauge!(
        START_TIMESTAMP_SECONDS,
        Unit::Seconds,
        "Unix time the daemon started."
    );
}

/// Seconds since the Unix epoch, as the gauges want it.
pub fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Record one `deposit_relayer_stage_duration_seconds` sample.
pub fn record_stage(stage: &'static str, elapsed: Duration) {
    histogram!(STAGE_DURATION_SECONDS, "stage" => stage).record(elapsed.as_secs_f64());
}

/// Count one tick outcome.
pub fn record_tick_outcome(outcome: &'static str) {
    counter!(TICKS_TOTAL, "outcome" => outcome).increment(1);
}

/// Set the gauges that mirror `state.json` and the current target.
pub fn set_state_gauges(
    target: u64,
    attempts_since_progress: u32,
    parked: usize,
    unprovable: usize,
    outstanding: usize,
    scan_done_through_block: Option<u64>,
) {
    gauge!(TARGET_DEPOSIT_ID).set(target as f64);
    gauge!(ATTEMPTS_SINCE_PROGRESS).set(f64::from(attempts_since_progress));
    gauge!(PARKED_DEPOSITS).set(parked as f64);
    gauge!(UNPROVABLE_DEPOSITS).set(unprovable as f64);
    gauge!(OUTSTANDING_DEPOSITS).set(outstanding as f64);
    if let Some(block) = scan_done_through_block {
        gauge!(SCAN_DONE_THROUGH_BLOCK).set(block as f64);
    }
}

/// Set the gauges of the wallet path that mirror `state.json`.
pub fn set_wallet_gauges(wallet_deposits: usize, open_attempts: usize) {
    gauge!(WALLET_DEPOSITS).set(wallet_deposits as f64);
    gauge!(WALLET_ATTEMPTS_OPEN).set(open_attempts as f64);
}

/// When the oldest account the daemon reads became unreadable, if one is.
pub fn set_account_unreadable_since(since: Option<std::time::SystemTime>) {
    gauge!(ACCOUNT_UNREADABLE_SINCE).set(acki_nacki_interface::account_watch::unix_seconds(since));
}

/// Count one message handed to the node from the operator's wallet.
pub fn record_wallet_send() {
    counter!(WALLET_SENDS_TOTAL).increment(1);
}

/// Stopwatch for one stage; `finish` records the sample.
pub struct StageTimer {
    stage: &'static str,
    started: Instant,
}

impl StageTimer {
    pub fn start(stage: &'static str) -> Self {
        Self {
            stage,
            started: Instant::now(),
        }
    }

    pub fn finish(self) {
        record_stage(self.stage, self.started.elapsed());
    }
}

/// Stamp the static process gauges once at daemon start.
pub fn set_build_info() {
    gauge!(BUILD_INFO, "version" => env!("CARGO_PKG_VERSION")).set(1.0);
    gauge!(START_TIMESTAMP_SECONDS).set(unix_now());
}
