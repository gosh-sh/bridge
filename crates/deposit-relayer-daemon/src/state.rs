//! On-disk relayer state for crash-recovery.
//!
//! The authoritative "was this deposit finalized?" record lives on the AN
//! side as the deposit's `DepositVoucher`; the local state is a *cache* plus a
//! *retry log* so the relayer can resume near where it left off without
//! resubmitting everything from `depositId = 0`:
//!
//! - `last_processed_deposit_id` is the high-water mark of deposits that are
//!   done (finalized, parked, or unprovable) or set aside until a wallet can
//!   send them (`wallet_deposit_ids`).
//! - `outstanding_deposits` is the sparse set of ids waiting for an anchor, a
//!   pending submission, or a retry after failure. Each entry has its own
//!   attempt count and `retry_after_unix`. A stuck deposit stays there and
//!   retries on its own schedule; it does not block a later id. It also holds
//!   the entries of deposits with wallet sends, which carry the per-deposit
//!   send count; an entry whose id is in `wallet_deposit_ids` is not retried.
//! - `last_attempt_deposit_id` records the most recent attempt regardless of
//!   outcome.
//! - `attempts_since_progress` mirrors the attempt count of the last failed
//!   target (Prometheus / `--skip-after-attempts`). Waiting for a deposit that
//!   is not made yet is not an attempt, and neither is a submit still pending
//!   on AN.
//!
//! Concurrency note: like the AN→ETH relayer, this is a single-process
//! daemon. The file is overwritten atomically (write-temp-then-rename + fsync).
//! A deployment binding (`chain_id`, `bridge_address`) prevents reusing
//! state across bridge redeploys. An advisory lock blocks two daemons
//! from sharing one state file.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use alloy::primitives::Address;
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::error::RelayerError;

/// Seconds since the Unix epoch. Used for per-id retry deadlines.
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Deployment identity stamped into `state.json` so a cursor cannot be reused
/// after a bridge redeploy.
///
/// Files written while the relayer took `--dapp-id` also carry a `dapp_id`.
/// The AN bridge always pinned it to 0, so it never told two deployments
/// apart; it is ignored on load and dropped on the next save.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeploymentIdentity {
    pub chain_id: u64,
    pub bridge_address: String,
}

impl DeploymentIdentity {
    pub fn new(chain_id: u64, bridge_address: Address) -> Self {
        Self {
            chain_id,
            bridge_address: format!("{bridge_address:#x}"),
        }
    }
}

/// A deposit waiting for an anchor, a pending submission, or a retry after
/// failure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutstandingDeposit {
    pub deposit_id: u64,
    pub attempts: u32,
    pub retry_after_unix: u64,
    /// First observed wait for this deposit's block anchor. Kept across retries
    /// and restarts so monitoring can distinguish a long wait from a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_wait_started_unix: Option<u64>,
    /// Last anchor-wait warning, persisted to limit repeated logs across
    /// restarts. Cleared together with the wait when the anchor arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_wait_last_warned_unix: Option<u64>,
    /// Ethereum block that holds this deposit's log, when known. A retry
    /// can scan that one block if the tx hash is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_number: Option<u64>,
    /// Deposit transaction hash (`0x…`). A retry uses the receipt instead of
    /// walking `eth_getLogs` from the shared scan cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
    /// Receipt-local log index, with `tx_hash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_index: Option<u64>,
    /// Sends from the operator's wallet made for this deposit and not given
    /// back. Kept while the deposit waits in `wallet_deposit_ids`, so a
    /// requeue does not reset it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub wallet_sends: u32,
    /// Why the last wallet send for this deposit was closed without a mint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallet_last_refusal: Option<String>,
    /// Wallet sends for this deposit given back in a row: each was confirmed
    /// never to have run. The wait before the next send grows with it. A send
    /// that ends any other way starts it over.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub wallet_releases: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A send from the operator's wallet that has been recorded and may be in
/// flight. It is written to disk before the message leaves the process, so
/// that after a crash the relayer finds it and settles it before it sends
/// anything else for the deposit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WalletAttempt {
    pub deposit_id: u64,
    pub message_id: String,
    pub expire_unix: u64,
    /// `dapp_id::account_id` of the wallet that sends the message.
    pub wallet: String,
    /// When the send was counted. [`RelayerState::reserve_wallet_attempt`]
    /// sets it to its `now`, whatever the caller put here.
    pub reserved_unix: u64,
    /// `false` until the message is handed to the network. Read back from disk
    /// after a restart, `false` proves nothing: the process may have stopped
    /// between handing the message over and recording it here.
    pub sent: bool,
    /// The `time` of the message's header, unix milliseconds
    /// ([`crate::wallet::SignedSend::time_ms`]); 0 for an attempt saved before
    /// it was recorded.
    #[serde(default)]
    pub time_ms: u64,
}

/// Seconds in the window the daily send count looks back over.
const WALLET_DAY_SECS: u64 = 24 * 60 * 60;

/// The file-system steps of a durable save, behind a seam so a test can see
/// their order and fail any of them.
pub trait StateFs {
    /// Create `tmp`, write `bytes` into it and `fsync` it.
    fn write_and_sync(&self, tmp: &Path, bytes: &[u8]) -> std::io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()>;
    /// `fsync` the directory so the new name is on disk.
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()>;
}

/// The real file system.
pub struct RealStateFs;

impl StateFs for RealStateFs {
    fn write_and_sync(&self, tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let mut file = File::create(tmp)?;
        file.write_all(bytes)?;
        file.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        fs::rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        File::open(dir)?.sync_all()
    }
}

/// Where an outstanding deposit's `Deposit` log sits on Ethereum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DepositLogRef {
    pub block_number: u64,
    pub tx_hash: alloy::primitives::B256,
    pub log_index: u64,
}

/// Locally-persisted relayer progress.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RelayerState {
    /// Set on first daemon start; must match the live config on subsequent
    /// runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<DeploymentIdentity>,
    /// Highest `depositId` known finalized, parked, or unprovable on AN, or
    /// set aside in `wallet_deposit_ids` until a wallet can send it.
    /// `None` before the first such outcome of this relayer's lifetime.
    pub last_processed_deposit_id: Option<u64>,
    /// Highest `depositId` this relayer has finalized (or found finalized)
    /// on AN. Parked and unprovable ids do not move it. Used to seed the
    /// `last_finalized` gauge across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finalized_deposit_id: Option<u64>,
    /// Most recent `depositId` attempted (may be ahead of
    /// `last_processed_deposit_id` if the latest attempt failed).
    pub last_attempt_deposit_id: Option<u64>,
    /// Consecutive failed attempts at the last failed target. Reset to 0 on
    /// every finalized deposit. Mirrors the matching
    /// [`OutstandingDeposit::attempts`].
    pub attempts_since_progress: u32,
    /// No Ethereum block up to and including this one holds a deposit the
    /// relayer still has to *discover*, so the next `eth_getLogs` scan starts
    /// after it. Outstanding ids with a stored tx or block are retried from
    /// that, not from this cursor. An outstanding id that has none (a
    /// `state.json` from an earlier relayer) is scanned from this cursor
    /// plus one — that daemon left it at the deposit's block minus one —
    /// not from `--from-block` and not to the live head.
    /// Set to the confirmed head while the next deposit is not made yet, and
    /// to a found deposit's block minus one (a later `depositId` can share
    /// that block). `None` = scan from `--from-block`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_done_through_block: Option<u64>,
    /// Deposit ids the daemon stopped retrying, for the operator: after
    /// `--skip-after-attempts`, or after two sends from the wallet that ended
    /// without a credit, which `finalize-one` can finalize by hand; or because
    /// the deposit's voucher exists and its callback failed, which only the
    /// bridge owner can pay out (`finalize-one` cannot help). Parked ids stay
    /// parked across restarts; they are not loaded back as outstanding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parked_deposit_ids: Vec<u64>,
    /// Deposit ids that cannot be finalized from their receipt, advanced past
    /// at once. The name dates from the off-chain prover.
    /// `finalize-one` cannot help these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unprovable_deposit_ids: Vec<u64>,
    /// Deposits waiting for an anchor, a pending submission, or a retry after
    /// failure. Bounded by unfinished ids, not by every deposit ever made.
    /// Also holds the entry of a deposit with wallet sends (created by
    /// `reserve_wallet_attempt`); an entry whose id is in `wallet_deposit_ids`
    /// is kept for its send count and not retried.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outstanding_deposits: Vec<OutstandingDeposit>,
    /// Deposits that need a wallet send while none is configured or sending is
    /// off. They are not retried until
    /// [`RelayerState::requeue_wallet_deposits`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wallet_deposit_ids: Vec<u64>,
    /// Wallet sends that may be in flight, at most one per deposit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wallet_attempts: Vec<WalletAttempt>,
    /// Times of the wallet sends of the last day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wallet_send_times_unix: Vec<u64>,
}

impl RelayerState {
    /// Read the state file. Returns `Ok(None)` if the file does not exist
    /// (fresh start), `Err` on corruption.
    pub fn load(path: &Path) -> Result<Option<Self>, RelayerError> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(Self::from_json(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn from_json(bytes: &[u8]) -> Result<Self, RelayerError> {
        let raw: serde_json::Value = serde_json::from_slice(bytes)?;
        // Every file an older daemon saved carries `scanned_through_block`.
        // That daemon also counted each poll that found no deposit as a failed
        // attempt, so its count says nothing about the current target: start
        // it over rather than let one real failure reach the skip threshold.
        let written_by_older_daemon = raw.get("scanned_through_block").is_some();
        let mut state: Self = serde_json::from_value(raw)?;
        if written_by_older_daemon {
            state.attempts_since_progress = 0;
        }
        // A state.json from an earlier relayer has attempts on the last
        // failed id but no outstanding set. Carry that count into the new
        // per-id slot so --skip-after-attempts does not start over.
        if state.outstanding_deposits.is_empty() && state.attempts_since_progress > 0 {
            if let Some(id) = state.last_attempt_deposit_id {
                if !state.is_skipped(id) {
                    let attempts = state.attempts_since_progress;
                    state.upsert_outstanding(id, attempts, 0, None);
                }
            }
        }
        Ok(state)
    }

    /// Validate or stamp deployment binding. Legacy state files without
    /// `deployment` are upgraded on first save.
    ///
    /// With `force`, a mismatched file is started over for the new deployment
    /// and the discarded state is returned: its cursor counts deposits of
    /// another bridge, and keeping it would skip the new bridge's first ids.
    pub fn ensure_deployment(
        &mut self,
        expected: &DeploymentIdentity,
        force: bool,
    ) -> Result<Option<RelayerState>, RelayerError> {
        match &self.deployment {
            None => {
                self.deployment = Some(expected.clone());
                Ok(None)
            },
            Some(stored) if stored == expected => Ok(None),
            Some(_) if force => {
                // The daily cap protects the Acki Nacki wallet, which does not
                // change with the EVM deployment: its sends stay counted.
                let fresh = RelayerState {
                    deployment: Some(expected.clone()),
                    wallet_send_times_unix: self.wallet_send_times_unix.clone(),
                    ..RelayerState::default()
                };
                Ok(Some(std::mem::replace(self, fresh)))
            },
            Some(stored) => Err(RelayerError::other(format!(
                "state.json deployment mismatch (stored chain={} bridge={}; expected chain={} \
                 bridge={}). Use --force-state to override.",
                stored.chain_id, stored.bridge_address, expected.chain_id, expected.bridge_address,
            ))),
        }
    }

    /// Persist so that the file survives a power loss once this returns:
    /// `fsync` the temporary file, `rename` it over `path`, then `fsync` the
    /// directory. An error at any step is returned; the caller must not act on
    /// the state (send a paid message) then.
    pub fn save_durable(&self, path: &Path) -> Result<(), RelayerError> {
        self.save_durable_with(path, &RealStateFs)
    }

    pub fn save_durable_with(
        &self,
        path: &Path,
        state_fs: &dyn StateFs,
    ) -> Result<(), RelayerError> {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        fs::create_dir_all(parent)?;
        let tmp = sibling_tmp_path(path);
        let bytes = serde_json::to_vec_pretty(self)?;
        state_fs.write_and_sync(&tmp, &bytes)?;
        state_fs.rename(&tmp, path)?;
        state_fs.sync_dir(parent)?;
        Ok(())
    }

    /// The open wallet attempt for `deposit_id`, if any.
    pub fn open_wallet_attempt(&self, deposit_id: u64) -> Option<&WalletAttempt> {
        self.wallet_attempts
            .iter()
            .find(|a| a.deposit_id == deposit_id)
    }

    /// Wallet sends made in the 24 hours before `now`. A send stamped later
    /// than `now` (the clock went backwards) still counts.
    pub fn wallet_sends_last_day(&self, now: u64) -> u32 {
        let n = self
            .wallet_send_times_unix
            .iter()
            .filter(|t| t.saturating_add(WALLET_DAY_SECS) > now)
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Wallet sends counted against `deposit_id`. Zero for a deposit that is
    /// not outstanding.
    pub fn wallet_sends_for(&self, deposit_id: u64) -> u32 {
        self.outstanding(deposit_id)
            .map(|o| o.wallet_sends)
            .unwrap_or(0)
    }

    /// Take an attempt in both counters and remember its message. The caller
    /// saves with [`save_durable`] before the message leaves the process.
    /// `attempt.reserved_unix` is overwritten with `now`, the time the send is
    /// counted at.
    ///
    /// Fails, changing nothing, if the deposit already has an open attempt:
    /// overwriting it would lose the id of a message that may be in flight.
    /// Neither cap is checked here; the caller checks both first.
    pub fn reserve_wallet_attempt(
        &mut self,
        mut attempt: WalletAttempt,
        now: u64,
    ) -> Result<(), RelayerError> {
        let deposit_id = attempt.deposit_id;
        if self.open_wallet_attempt(deposit_id).is_some() {
            return Err(RelayerError::other(format!(
                "deposit {deposit_id} already has an open wallet attempt"
            )));
        }
        attempt.reserved_unix = now;
        self.wallet_send_times_unix
            .retain(|t| t.saturating_add(WALLET_DAY_SECS) > now);
        self.wallet_send_times_unix.push(now);
        self.wallet_deposit_ids.retain(|id| *id != deposit_id);
        let entry = self.outstanding_entry(deposit_id);
        entry.wallet_sends = entry.wallet_sends.saturating_add(1);
        self.wallet_attempts.push(attempt);
        self.wallet_attempts.sort_by_key(|a| a.deposit_id);
        Ok(())
    }

    /// Re-sign before the first send: new id and expiry, counters unchanged.
    /// The send is counted from `now`, the time of the new signing: the
    /// attempt's `reserved_unix` and its entry in the day's sends move to it,
    /// so the day is not counted from a message that never left. Valid only in
    /// the run that made the reservation and has not yet handed the message to
    /// the network; after a restart `sent == false` proves nothing (see
    /// [`WalletAttempt::sent`]).
    pub fn replace_unsent_wallet_message(
        &mut self,
        deposit_id: u64,
        message_id: String,
        expire_unix: u64,
        time_ms: u64,
        now: u64,
    ) -> Result<(), RelayerError> {
        let attempt = self
            .wallet_attempts
            .iter_mut()
            .find(|a| a.deposit_id == deposit_id)
            .ok_or_else(|| {
                RelayerError::other(format!("deposit {deposit_id} has no open wallet attempt"))
            })?;
        if attempt.sent {
            return Err(RelayerError::other(format!(
                "the wallet message of deposit {deposit_id} was already sent; it cannot be \
                 replaced"
            )));
        }
        attempt.message_id = message_id;
        attempt.expire_unix = expire_unix;
        attempt.time_ms = time_ms;
        let reserved = std::mem::replace(&mut attempt.reserved_unix, now);
        if let Some(t) = self
            .wallet_send_times_unix
            .iter_mut()
            .rfind(|t| **t == reserved)
        {
            *t = now;
        }
        Ok(())
    }

    /// The message of the open attempt is about to be handed to the network.
    /// Fails if the deposit has no open attempt.
    pub fn mark_wallet_attempt_sent(&mut self, deposit_id: u64) -> Result<(), RelayerError> {
        let attempt = self
            .wallet_attempts
            .iter_mut()
            .find(|a| a.deposit_id == deposit_id)
            .ok_or_else(|| {
                RelayerError::other(format!("deposit {deposit_id} has no open wallet attempt"))
            })?;
        attempt.sent = true;
        Ok(())
    }

    /// Close the open attempt. `release` gives back the deposit's attempt; the
    /// daily one always stays counted. `reason` is kept on the deposit. A
    /// release adds one to the deposit's run of releases
    /// ([`OutstandingDeposit::wallet_releases`]); any other close ends the run.
    ///
    /// Fails, changing nothing, if the deposit has no open attempt, so that a
    /// repeated or misplaced close cannot lower the per-deposit count.
    pub fn close_wallet_attempt(
        &mut self,
        deposit_id: u64,
        reason: Option<String>,
        release: bool,
    ) -> Result<(), RelayerError> {
        if self.open_wallet_attempt(deposit_id).is_none() {
            return Err(RelayerError::other(format!(
                "deposit {deposit_id} has no open wallet attempt"
            )));
        }
        self.wallet_attempts.retain(|a| a.deposit_id != deposit_id);
        if let Some(o) = self
            .outstanding_deposits
            .iter_mut()
            .find(|o| o.deposit_id == deposit_id)
        {
            if release {
                o.wallet_sends = o.wallet_sends.saturating_sub(1);
                o.wallet_releases = o.wallet_releases.saturating_add(1);
            } else {
                o.wallet_releases = 0;
            }
            if reason.is_some() {
                o.wallet_last_refusal = reason;
            }
        }
        Ok(())
    }

    /// Wallet sends for `deposit_id` given back in a row. Zero for a deposit
    /// that is not outstanding.
    pub fn wallet_releases_for(&self, deposit_id: u64) -> u32 {
        self.outstanding(deposit_id)
            .map(|o| o.wallet_releases)
            .unwrap_or(0)
    }

    /// Keep an outstanding deposit from being retried before `until_unix`.
    /// A later deadline it already has stays; a deposit that is not
    /// outstanding is left alone.
    pub fn hold_outstanding_until(&mut self, deposit_id: u64, until_unix: u64) {
        if let Some(o) = self
            .outstanding_deposits
            .iter_mut()
            .find(|o| o.deposit_id == deposit_id)
        {
            o.retry_after_unix = o.retry_after_unix.max(until_unix);
        }
    }

    /// Drop the reservation of a message that never left the process and give
    /// both counters back. Refused once the message was marked sent. Valid
    /// only in the run that made the reservation and has not yet handed the
    /// message to the network; after a restart `sent == false` proves nothing
    /// (see [`WalletAttempt::sent`]).
    pub fn cancel_unsent_wallet_attempt(&mut self, deposit_id: u64) -> Result<(), RelayerError> {
        let attempt = self.open_wallet_attempt(deposit_id).ok_or_else(|| {
            RelayerError::other(format!("deposit {deposit_id} has no open wallet attempt"))
        })?;
        if attempt.sent {
            return Err(RelayerError::other(format!(
                "the wallet message of deposit {deposit_id} was already sent; it cannot be \
                 cancelled"
            )));
        }
        let reserved = attempt.reserved_unix;
        self.wallet_attempts.retain(|a| a.deposit_id != deposit_id);
        if let Some(i) = self
            .wallet_send_times_unix
            .iter()
            .rposition(|t| *t == reserved)
        {
            self.wallet_send_times_unix.remove(i);
        }
        if let Some(o) = self
            .outstanding_deposits
            .iter_mut()
            .find(|o| o.deposit_id == deposit_id)
        {
            o.wallet_sends = o.wallet_sends.saturating_sub(1);
        }
        Ok(())
    }

    /// The deposit needs a wallet send and none can be made now. The cursor
    /// moves past it; the deposit waits in `wallet_deposit_ids`. An existing
    /// outstanding entry stays, with its send count, but is not retried.
    pub fn record_wallet_needed(&mut self, deposit_id: u64) {
        if !self.wallet_deposit_ids.contains(&deposit_id) {
            self.wallet_deposit_ids.push(deposit_id);
            self.wallet_deposit_ids.sort_unstable();
        }
        self.advance_past(deposit_id);
    }

    /// Put the deposits waiting for a wallet back into the retry queue, due
    /// at once, and empty the list. Returns their ids.
    pub fn requeue_wallet_deposits(&mut self) -> Vec<u64> {
        let ids = std::mem::take(&mut self.wallet_deposit_ids);
        for id in &ids {
            let entry = self.outstanding_entry(*id);
            entry.retry_after_unix = 0;
        }
        ids
    }

    fn outstanding_entry(&mut self, deposit_id: u64) -> &mut OutstandingDeposit {
        if !self.outstanding_contains(deposit_id) {
            self.upsert_outstanding(deposit_id, 0, 0, None);
        }
        self.outstanding_deposits
            .iter_mut()
            .find(|o| o.deposit_id == deposit_id)
            .expect("the entry was just inserted")
    }

    /// Atomically persist to disk: write to `<path>.tmp`, fsync, then rename.
    pub fn save(&self, path: &Path) -> Result<(), RelayerError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = sibling_tmp_path(path);
        let bytes = serde_json::to_vec_pretty(self)?;
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        if let Some(parent) = path.parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// The next `depositId` the relayer should target, using wall-clock now.
    pub fn next_target(&self, start: u64) -> u64 {
        self.next_target_at(start, unix_now_secs())
    }

    /// The next new `depositId` the relayer should try at `now`.
    ///
    /// Walks `last_processed + 1` (or `start`), skipping parked, unprovable,
    /// and outstanding ids. The relayer alternates this walk with ready
    /// outstanding retries so neither queue needs the other to become idle.
    /// `_now` is unused: backoff is applied by
    /// [`ready_outstanding_after`], not by this walk.
    pub fn next_target_at(&self, start: u64, _now: u64) -> u64 {
        let mut id = match self.last_processed_deposit_id {
            Some(last) => last.saturating_add(1),
            None => start,
        };
        while self.is_skipped(id) || self.outstanding_contains(id) {
            let next = id.saturating_add(1);
            if next == id {
                break;
            }
            id = next;
        }
        id
    }

    /// Mark a deposit as finalized. Resets the failure counter and drops it
    /// from the outstanding set. The high-water mark only moves forward.
    pub fn record_progress(&mut self, deposit_id: u64) {
        self.raise_last_processed(deposit_id);
        self.last_finalized_deposit_id = Some(match self.last_finalized_deposit_id {
            Some(last) => last.max(deposit_id),
            None => deposit_id,
        });
        self.last_attempt_deposit_id = Some(deposit_id);
        self.attempts_since_progress = 0;
        self.remove_outstanding(deposit_id);
    }

    /// Mark an attempt that failed the deposit (receipt proof failure, AN
    /// rejection).
    /// The id stays outstanding with a per-id backoff; the high-water mark
    /// does not move, so a later id can be tried while this one waits.
    pub fn record_attempt(&mut self, deposit_id: u64, now: u64, backoff_secs: u64) {
        self.record_attempt_at(deposit_id, now, backoff_secs, None);
    }

    /// Like [`record_attempt`], and remembers the deposit's Ethereum log so a
    /// later retry can load it without walking the shared scan cursor.
    pub fn record_attempt_at(
        &mut self,
        deposit_id: u64,
        now: u64,
        backoff_secs: u64,
        log: Option<DepositLogRef>,
    ) {
        self.last_attempt_deposit_id = Some(deposit_id);
        let attempts = self
            .outstanding_deposits
            .iter()
            .find(|o| o.deposit_id == deposit_id)
            .map(|o| o.attempts.saturating_add(1))
            .unwrap_or(1);
        self.attempts_since_progress = attempts;
        self.upsert_outstanding(
            deposit_id,
            attempts,
            now.saturating_add(retry_delay(attempts, backoff_secs)),
            log,
        );
    }

    /// Mark a submit whose outcome is not known yet (confirmation timed out,
    /// or the lane is paused). The id stays outstanding with backoff so later
    /// deposits are not held behind it, and the attempt count is left alone
    /// so it does not count toward `--skip-after-attempts`.
    pub fn record_pending(
        &mut self,
        deposit_id: u64,
        now: u64,
        backoff_secs: u64,
        log: Option<DepositLogRef>,
    ) {
        self.last_attempt_deposit_id = Some(deposit_id);
        let attempts = self
            .outstanding(deposit_id)
            .map(|o| o.attempts)
            .unwrap_or(0);
        self.upsert_outstanding(
            deposit_id,
            attempts,
            now.saturating_add(retry_delay(attempts, backoff_secs)),
            log,
        );
    }

    /// Wait for an anchor without counting a failed attempt or blocking later
    /// ids. With nonzero backoff, the per-id delay also grows with wait age
    /// (age / 4 seconds, capped at 60), without shortening failure backoff.
    pub fn record_anchor_wait(
        &mut self,
        deposit_id: u64,
        now: u64,
        backoff_secs: u64,
        log: DepositLogRef,
    ) {
        self.record_pending(deposit_id, now, backoff_secs, Some(log));
        if let Some(entry) = self
            .outstanding_deposits
            .iter_mut()
            .find(|o| o.deposit_id == deposit_id)
        {
            let started = *entry.anchor_wait_started_unix.get_or_insert(now);
            if backoff_secs > 0 {
                let age_delay = (now.saturating_sub(started) / 4).min(60);
                entry.retry_after_unix = entry.retry_after_unix.max(now.saturating_add(age_delay));
            }
        }
    }

    /// Record an anchor-wait warning when due, returning the wait age.
    /// Both the age and repeat interval survive retries and restarts.
    pub fn record_anchor_wait_warning(
        &mut self,
        deposit_id: u64,
        now: u64,
        warn_after_secs: u64,
        repeat_secs: u64,
    ) -> Option<u64> {
        let entry = self
            .outstanding_deposits
            .iter_mut()
            .find(|o| o.deposit_id == deposit_id)?;
        let age = now.saturating_sub(entry.anchor_wait_started_unix?);
        if age < warn_after_secs
            || entry
                .anchor_wait_last_warned_unix
                .is_some_and(|last| now.saturating_sub(last) < repeat_secs)
        {
            return None;
        }
        entry.anchor_wait_last_warned_unix = Some(now);
        Some(age)
    }

    /// The anchor is present; subsequent failures are no longer anchor waits.
    pub fn clear_anchor_wait(&mut self, deposit_id: u64) -> bool {
        self.outstanding_deposits
            .iter_mut()
            .find(|o| o.deposit_id == deposit_id)
            .is_some_and(|o| {
                let waiting = o.anchor_wait_started_unix.take().is_some();
                o.anchor_wait_last_warned_unix = None;
                waiting
            })
    }

    /// Park a stuck deposit. The high-water mark only moves if this id is
    /// above it. The id is recorded in `parked_deposit_ids` for operator
    /// follow-up and dropped from outstanding so it is not retried
    /// automatically.
    pub fn record_skip(&mut self, deposit_id: u64) {
        if !self.parked_deposit_ids.contains(&deposit_id) {
            self.parked_deposit_ids.push(deposit_id);
        }
        self.remove_outstanding(deposit_id);
        self.advance_past(deposit_id);
    }

    /// Record a deposit that cannot be finalized from its receipt and advance
    /// the cursor past it. The id goes to `unprovable_deposit_ids`, not
    /// `parked_deposit_ids`.
    pub fn record_unprovable(&mut self, deposit_id: u64) {
        if !self.unprovable_deposit_ids.contains(&deposit_id) {
            self.unprovable_deposit_ids.push(deposit_id);
        }
        self.remove_outstanding(deposit_id);
        self.advance_past(deposit_id);
    }

    /// Attempt count stored for `deposit_id`, or `attempts_since_progress`
    /// when it is not outstanding.
    pub fn outstanding_attempts(&self, deposit_id: u64) -> u32 {
        self.outstanding_deposits
            .iter()
            .find(|o| o.deposit_id == deposit_id)
            .map(|o| o.attempts)
            .unwrap_or(self.attempts_since_progress)
    }

    fn advance_past(&mut self, deposit_id: u64) {
        self.raise_last_processed(deposit_id);
        self.last_attempt_deposit_id = Some(deposit_id);
        self.attempts_since_progress = 0;
    }

    fn raise_last_processed(&mut self, deposit_id: u64) {
        self.last_processed_deposit_id = Some(match self.last_processed_deposit_id {
            Some(last) => last.max(deposit_id),
            None => deposit_id,
        });
    }

    fn upsert_outstanding(
        &mut self,
        deposit_id: u64,
        attempts: u32,
        retry_after_unix: u64,
        log: Option<DepositLogRef>,
    ) {
        if let Some(existing) = self
            .outstanding_deposits
            .iter_mut()
            .find(|o| o.deposit_id == deposit_id)
        {
            existing.attempts = attempts;
            existing.retry_after_unix = retry_after_unix;
            if let Some(log) = log {
                existing.block_number = Some(log.block_number);
                existing.tx_hash = Some(format!("{:#x}", log.tx_hash));
                existing.log_index = Some(log.log_index);
            }
            return;
        }
        self.outstanding_deposits.push(OutstandingDeposit {
            deposit_id,
            attempts,
            retry_after_unix,
            anchor_wait_started_unix: None,
            anchor_wait_last_warned_unix: None,
            block_number: log.map(|l| l.block_number),
            tx_hash: log.map(|l| format!("{:#x}", l.tx_hash)),
            log_index: log.map(|l| l.log_index),
            wallet_sends: 0,
            wallet_last_refusal: None,
            wallet_releases: 0,
        });
        self.outstanding_deposits.sort_by_key(|o| o.deposit_id);
    }

    fn remove_outstanding(&mut self, deposit_id: u64) {
        self.outstanding_deposits
            .retain(|o| o.deposit_id != deposit_id);
    }

    fn outstanding_contains(&self, deposit_id: u64) -> bool {
        self.outstanding_deposits
            .iter()
            .any(|o| o.deposit_id == deposit_id)
    }

    fn is_skipped(&self, deposit_id: u64) -> bool {
        self.parked_deposit_ids.contains(&deposit_id)
            || self.unprovable_deposit_ids.contains(&deposit_id)
    }

    pub fn ready_outstanding(&self, now: u64) -> Option<u64> {
        self.ready_outstanding_after(now, None)
    }

    /// Next outstanding id that is due, walking past `after` so a stuck low
    /// id does not take every idle tick.
    pub fn ready_outstanding_after(&self, now: u64, after: Option<u64>) -> Option<u64> {
        let mut ready: Vec<u64> = self
            .outstanding_deposits
            .iter()
            .filter(|o| {
                o.retry_after_unix <= now
                    && !self.is_skipped(o.deposit_id)
                    && !self.wallet_deposit_ids.contains(&o.deposit_id)
            })
            .map(|o| o.deposit_id)
            .collect();
        ready.sort_unstable();
        if ready.is_empty() {
            return None;
        }
        match after {
            Some(last) => ready
                .iter()
                .copied()
                .find(|id| *id > last)
                .or_else(|| ready.first().copied()),
            None => ready.first().copied(),
        }
    }

    /// The stored log of an outstanding id, if this relayer has seen it.
    pub fn outstanding(&self, deposit_id: u64) -> Option<&OutstandingDeposit> {
        self.outstanding_deposits
            .iter()
            .find(|o| o.deposit_id == deposit_id)
    }
}

fn retry_delay(attempts: u32, backoff_secs: u64) -> u64 {
    let shift = attempts.saturating_sub(1).min(6);
    backoff_secs.saturating_mul(1u64 << shift)
}

/// Advisory exclusive lock for a single-writer daemon. Held for the process
/// lifetime; released on drop.
pub struct StateLock {
    _file: File,
}

impl StateLock {
    /// Acquire an exclusive lock on `<state_path>.lock`.
    pub fn acquire(state_path: &Path) -> Result<Self, RelayerError> {
        let lock_path = state_lock_path(state_path);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // The lock file is a sentinel — only the flock matters, so keep whatever
        // bytes are already there rather than rewriting it on every acquire.
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(RelayerError::from)?;
        file.try_lock_exclusive()
            .map_err(|e| RelayerError::other(format!("state lock {:?}: {e}", lock_path)))?;
        Ok(Self {
            _file: file,
        })
    }
}

fn sibling_tmp_path(path: &Path) -> PathBuf {
    let mut tmp = path.to_path_buf();
    let mut name = path
        .file_name()
        .map(|s| s.to_owned())
        .unwrap_or_else(|| std::ffi::OsString::from("state.json"));
    name.push(".tmp");
    tmp.set_file_name(name);
    tmp
}

fn state_lock_path(state_path: &Path) -> PathBuf {
    let mut lock = state_path.to_path_buf();
    let mut name = state_path
        .file_name()
        .map(|s| s.to_owned())
        .unwrap_or_else(|| std::ffi::OsString::from("state.json"));
    name.push(".lock");
    lock.set_file_name(name);
    lock
}

#[cfg(test)]
mod tests {
    use alloy::primitives::Address;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn anchor_wait_preserves_its_first_timestamp_and_old_state_remains_readable() {
        let mut s = RelayerState::default();
        let log = DepositLogRef {
            block_number: 42,
            tx_hash: alloy::primitives::B256::repeat_byte(1),
            log_index: 0,
        };
        s.record_anchor_wait(0, 10, 2, log);
        s.record_anchor_wait(0, 20, 2, log);
        assert_eq!(s.outstanding(0).unwrap().anchor_wait_started_unix, Some(10));
        assert_eq!(s.outstanding(0).unwrap().attempts, 0);
        let mut encoded = serde_json::to_value(&s).unwrap();
        encoded["outstanding_deposits"][0]
            .as_object_mut()
            .unwrap()
            .remove("anchor_wait_started_unix");
        let old: RelayerState = serde_json::from_value(encoded).unwrap();
        assert_eq!(old.outstanding(0).unwrap().anchor_wait_started_unix, None);
        assert!(s.clear_anchor_wait(0));
        assert!(!s.clear_anchor_wait(0));
        s.record_anchor_wait(0, 30, 2, log);
        assert_eq!(s.outstanding(0).unwrap().anchor_wait_started_unix, Some(30));
    }

    #[test]
    fn anchor_wait_polling_slows_with_age_without_failures_and_survives_restart() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let log = DepositLogRef {
            block_number: 42,
            tx_hash: alloy::primitives::B256::repeat_byte(1),
            log_index: 0,
        };
        let mut s = RelayerState::default();
        for (now, expected_delay) in [(100, 2), (108, 2), (140, 10), (340, 60), (10_000, 60)] {
            s.record_anchor_wait(0, now, 2, log);
            assert_eq!(
                s.outstanding(0).unwrap().retry_after_unix,
                now + expected_delay
            );
            assert_eq!(s.outstanding(0).unwrap().attempts, 0);
            assert_eq!(s.ready_outstanding(now + expected_delay - 1), None);
            assert_eq!(s.ready_outstanding(now + expected_delay), Some(0));
        }
        s.save(&path).unwrap();
        let mut s = RelayerState::load(&path).unwrap().unwrap();
        s.record_anchor_wait(0, 10_100, 2, log);
        assert_eq!(s.outstanding(0).unwrap().retry_after_unix, 10_160);
        // A fresh id gets its own short delay, regardless of the older wait.
        s.record_anchor_wait(1, 10_100, 2, log);
        assert_eq!(s.ready_outstanding(10_102), Some(1));
        assert!(s.clear_anchor_wait(0));
        s.record_anchor_wait(0, 10_200, 2, log);
        assert_eq!(s.outstanding(0).unwrap().retry_after_unix, 10_202);
        // Failure backoff is not shortened by the capped age delay.
        for _ in 0..8 {
            s.record_attempt(0, 20_000, 2);
        }
        s.record_anchor_wait(0, 20_000, 2, log);
        assert_eq!(s.outstanding(0).unwrap().retry_after_unix, 20_128);
        assert_eq!(s.outstanding(0).unwrap().attempts, 8);
    }

    #[test]
    fn prolonged_anchor_warnings_are_rate_limited_across_restarts_and_reset_on_readiness() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let log = DepositLogRef {
            block_number: 42,
            tx_hash: alloy::primitives::B256::repeat_byte(1),
            log_index: 0,
        };
        let mut s = RelayerState::default();
        s.record_anchor_wait(0, 100, 2, log);
        assert_eq!(s.record_anchor_wait_warning(0, 3699, 3600, 900), None);
        assert_eq!(s.record_anchor_wait_warning(0, 3700, 3600, 900), Some(3600));
        s.save(&path).unwrap();
        let mut s = RelayerState::load(&path).unwrap().unwrap();
        s.record_anchor_wait(0, 3800, 2, log);
        assert_eq!(s.record_anchor_wait_warning(0, 4599, 3600, 900), None);
        assert_eq!(s.record_anchor_wait_warning(0, 4600, 3600, 900), Some(4500));
        // A clock moving backwards must not produce repeated warnings.
        assert_eq!(s.record_anchor_wait_warning(0, 4500, 3600, 900), None);
        assert_eq!(s.outstanding(0).unwrap().attempts, 0);
        assert!(s.clear_anchor_wait(0));
        assert_eq!(s.outstanding(0).unwrap().anchor_wait_last_warned_unix, None);
        s.record_anchor_wait(0, 5000, 2, log);
        assert_eq!(s.record_anchor_wait_warning(0, 8599, 3600, 900), None);
        assert_eq!(s.record_anchor_wait_warning(0, 8600, 3600, 900), Some(3600));

        // State from before warning timestamps existed remains readable and
        // produces a warning on the next poll of an already prolonged wait.
        let mut encoded = serde_json::to_value(&s).unwrap();
        encoded["outstanding_deposits"][0]
            .as_object_mut()
            .unwrap()
            .remove("anchor_wait_last_warned_unix");
        let mut old: RelayerState = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            old.record_anchor_wait_warning(0, 8601, 3600, 900),
            Some(3601)
        );
    }

    fn deployment(chain: u64) -> DeploymentIdentity {
        DeploymentIdentity::new(chain, Address::repeat_byte(0x99))
    }

    #[test]
    fn roundtrip_persists_state() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");

        assert_eq!(RelayerState::load(&path).unwrap(), None);

        let mut s = RelayerState::default();
        s.ensure_deployment(&deployment(11155111), false).unwrap();
        s.record_attempt(7, 0, 0);
        s.record_progress(7);
        s.save(&path).unwrap();

        let loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded.last_processed_deposit_id, Some(7));
        assert_eq!(loaded.deployment, Some(deployment(11155111)));
        assert!(loaded.outstanding_deposits.is_empty());
    }

    #[test]
    fn a_state_file_with_the_old_dapp_id_still_belongs_to_its_deployment() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let bridge = Address::repeat_byte(0x99);
        for dapp_id in ["0", "0x0"] {
            std::fs::write(
                &path,
                format!(
                    r#"{{"deployment":{{"chain_id":11155111,"bridge_address":"{bridge:#x}",
                        "dapp_id":"{dapp_id}"}},"last_processed_deposit_id":4,
                        "last_attempt_deposit_id":4,"attempts_since_progress":0,
                        "scan_done_through_block":900}}"#
                ),
            )
            .unwrap();
            let mut loaded = RelayerState::load(&path).unwrap().unwrap();
            assert_eq!(
                loaded
                    .ensure_deployment(&DeploymentIdentity::new(11155111, bridge), false)
                    .unwrap(),
                None
            );
            assert_eq!(loaded.next_target_at(0, 0), 5);
            assert_eq!(loaded.scan_done_through_block, Some(900));
            loaded.save(&path).unwrap();
            let raw = std::fs::read_to_string(&path).unwrap();
            assert!(!raw.contains("dapp_id"), "{raw}");
        }
    }

    #[test]
    fn deployment_mismatch_rejected() {
        let mut s = RelayerState {
            deployment: Some(deployment(1)),
            ..RelayerState::default()
        };
        let err = s.ensure_deployment(&deployment(2), false).unwrap_err();
        assert!(err.to_string().contains("deployment mismatch"));
    }

    #[test]
    fn forced_deployment_change_starts_the_state_over() {
        let mut s = RelayerState {
            deployment: Some(deployment(1)),
            scan_done_through_block: Some(500),
            parked_deposit_ids: vec![4],
            ..RelayerState::default()
        };
        s.record_progress(100);

        let dropped = s.ensure_deployment(&deployment(2), true).unwrap().unwrap();
        assert_eq!(dropped.last_processed_deposit_id, Some(100));
        assert_eq!(dropped.parked_deposit_ids, vec![4]);
        assert_eq!(s, RelayerState {
            deployment: Some(deployment(2)),
            ..RelayerState::default()
        });
        assert_eq!(s.next_target(0), 0);

        assert_eq!(s.ensure_deployment(&deployment(2), true).unwrap(), None);
    }

    #[test]
    fn next_target_uses_start_then_increments() {
        let mut s = RelayerState::default();
        assert_eq!(s.next_target_at(0, 0), 0);
        assert_eq!(s.next_target_at(5, 0), 5);
        s.record_progress(5);
        assert_eq!(s.next_target_at(0, 0), 6);
    }

    #[test]
    fn record_skip_advances_and_parks() {
        let mut s = RelayerState::default();
        s.record_attempt(3, 0, 0);
        s.record_attempt(3, 0, 0);
        s.record_skip(3);
        assert_eq!(s.last_processed_deposit_id, Some(3));
        assert_eq!(s.next_target_at(0, 0), 4);
        assert_eq!(s.parked_deposit_ids, vec![3]);
        assert!(s.unprovable_deposit_ids.is_empty());
        assert!(s.outstanding_deposits.is_empty());
        assert_eq!(s.attempts_since_progress, 0);
    }

    #[test]
    fn record_unprovable_advances_without_parking() {
        let mut s = RelayerState::default();
        s.record_attempt(3, 0, 0);
        s.record_unprovable(3);
        assert_eq!(s.next_target_at(0, 0), 4);
        assert_eq!(s.unprovable_deposit_ids, vec![3]);
        assert!(s.parked_deposit_ids.is_empty());
        assert!(s.outstanding_deposits.is_empty());
        assert_eq!(s.attempts_since_progress, 0);
    }

    #[test]
    fn a_failed_id_does_not_block_the_next_one() {
        let mut s = RelayerState::default();
        s.record_progress(2);
        s.record_attempt(3, 10, 5);
        assert_eq!(s.last_processed_deposit_id, Some(2));
        assert_eq!(s.outstanding_deposits.len(), 1);
        assert_eq!(s.outstanding_deposits[0].deposit_id, 3);
        assert_eq!(s.outstanding_deposits[0].retry_after_unix, 15);
        // Walk past 3 whether or not its backoff has elapsed.
        assert_eq!(s.next_target_at(0, 10), 4);
        assert_eq!(s.next_target_at(0, 15), 4);
        assert_eq!(s.ready_outstanding(10), None);
        assert_eq!(s.ready_outstanding(15), Some(3));
        s.record_progress(4);
        assert_eq!(s.last_processed_deposit_id, Some(4));
        assert_eq!(s.next_target_at(0, 10), 5);
        assert_eq!(s.ready_outstanding(15), Some(3));
        s.record_progress(3);
        assert!(s.outstanding_deposits.is_empty());
        assert_eq!(s.last_processed_deposit_id, Some(4));
        assert_eq!(s.last_finalized_deposit_id, Some(4));
        assert_eq!(s.next_target_at(0, 15), 5);
    }

    #[test]
    fn idle_retries_walk_outstanding_round_robin() {
        let mut s = RelayerState::default();
        s.record_attempt(3, 0, 0);
        s.record_attempt(5, 0, 0);
        s.record_attempt(7, 0, 0);
        assert_eq!(s.ready_outstanding_after(0, None), Some(3));
        assert_eq!(s.ready_outstanding_after(0, Some(3)), Some(5));
        assert_eq!(s.ready_outstanding_after(0, Some(5)), Some(7));
        assert_eq!(s.ready_outstanding_after(0, Some(7)), Some(3));
    }

    #[test]
    fn parking_does_not_move_last_finalized() {
        let mut s = RelayerState::default();
        s.record_progress(2);
        s.record_skip(4);
        assert_eq!(s.last_processed_deposit_id, Some(4));
        assert_eq!(s.last_finalized_deposit_id, Some(2));
    }

    #[test]
    fn a_state_file_from_an_earlier_relayer_carries_skip_count() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(
            &path,
            r#"{"last_processed_deposit_id":4,"last_attempt_deposit_id":5,
                "attempts_since_progress":7}"#,
        )
        .unwrap();

        let loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded.outstanding_attempts(5), 7);
        assert_eq!(loaded.attempts_since_progress, 7);
        assert_eq!(
            loaded
                .outstanding_deposits
                .iter()
                .map(|o| o.deposit_id)
                .collect::<Vec<_>>(),
            vec![5]
        );
    }

    #[test]
    fn record_pending_keeps_the_attempt_count() {
        let mut s = RelayerState::default();
        s.record_progress(2);
        s.record_attempt(3, 10, 5);
        assert_eq!(s.outstanding_attempts(3), 1);
        s.record_pending(3, 10, 5, None);
        assert_eq!(s.outstanding_attempts(3), 1);
        assert_eq!(s.attempts_since_progress, 1);
        assert_eq!(s.next_target_at(0, 10), 4);
        assert_eq!(s.ready_outstanding(15), Some(3));
    }

    #[test]
    fn parked_ids_stay_parked_on_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(
            &path,
            r#"{"last_processed_deposit_id":6,"last_attempt_deposit_id":6,
                "attempts_since_progress":0,"parked_deposit_ids":[4,6]}"#,
        )
        .unwrap();

        let mut loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded.parked_deposit_ids, vec![4, 6]);
        assert!(loaded.outstanding_deposits.is_empty());
        assert_eq!(loaded.next_target_at(0, 0), 7);

        loaded.record_unprovable(7);
        loaded.save(&path).unwrap();
        let reloaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(reloaded.parked_deposit_ids, vec![4, 6]);
        assert_eq!(reloaded.unprovable_deposit_ids, vec![7]);
        assert!(reloaded.outstanding_deposits.is_empty());
    }

    #[test]
    fn a_current_file_keeps_parked_ids() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut s = RelayerState::default();
        s.record_skip(4);
        s.record_attempt(6, 0, 0);
        s.save(&path).unwrap();

        let loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded.parked_deposit_ids, vec![4]);
        assert_eq!(
            loaded
                .outstanding_deposits
                .iter()
                .map(|o| o.deposit_id)
                .collect::<Vec<_>>(),
            vec![6]
        );
    }

    #[test]
    fn the_old_scan_field_is_dropped() {
        // An older daemon stored the confirmed head it last scanned to, which
        // could be past a deposit it never delivered. Its value must not
        // become the new cursor, and the first save removes it.
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(
            &path,
            r#"{"last_processed_deposit_id":6,"last_attempt_deposit_id":7,
                "attempts_since_progress":3,"scanned_through_block":11800417}"#,
        )
        .unwrap();

        let loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded.scan_done_through_block, None);
        assert_eq!(loaded.next_target_at(0, 0), 7);
        // Its attempt count included polls that found no deposit.
        assert_eq!(loaded.attempts_since_progress, 0);

        loaded.save(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("scanned_through_block"), "{raw}");
    }

    #[test]
    fn a_current_file_keeps_its_attempt_count() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut s = RelayerState {
            scan_done_through_block: Some(11800417),
            ..RelayerState::default()
        };
        for _ in 0..3 {
            s.record_attempt(7, 0, 0);
        }
        s.save(&path).unwrap();

        let loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded.attempts_since_progress, 3);
        assert_eq!(loaded.outstanding_attempts(7), 3);
        assert_eq!(loaded.scan_done_through_block, Some(11800417));
    }

    fn attempt(deposit_id: u64) -> WalletAttempt {
        WalletAttempt {
            deposit_id,
            message_id: format!("{deposit_id:064x}"),
            expire_unix: 2_000_000,
            wallet: "0:aa::bb".to_owned(),
            reserved_unix: 1_000_000,
            sent: false,
            time_ms: 0,
        }
    }

    #[test]
    fn reserving_an_attempt_counts_it_for_the_day_and_for_the_deposit() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        assert_eq!(s.wallet_sends_last_day(1_000_000), 1);
        assert_eq!(s.wallet_sends_for(7), 1);
        assert_eq!(s.wallet_sends_for(8), 0);
        assert_eq!(
            s.open_wallet_attempt(7).unwrap().message_id,
            attempt(7).message_id
        );
        assert!(s.open_wallet_attempt(8).is_none());
    }

    #[test]
    fn a_second_reservation_for_the_same_deposit_is_refused_and_changes_nothing() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.record_wallet_needed(7);
        let before = s.clone();
        let mut other = attempt(7);
        other.message_id = "other".to_owned();
        let err = s.reserve_wallet_attempt(other, 1_000_001).unwrap_err();
        assert!(err.to_string().contains("deposit 7"), "{err}");
        assert_eq!(s, before);
        assert_eq!(s.wallet_send_times_unix, vec![1_000_000]);
        assert_eq!(s.wallet_sends_for(7), 1);
        assert_eq!(
            s.open_wallet_attempt(7).unwrap().message_id,
            attempt(7).message_id
        );
    }

    #[test]
    fn closing_a_deposit_with_no_open_attempt_changes_nothing() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.mark_wallet_attempt_sent(7).unwrap();
        s.close_wallet_attempt(7, Some("refused".to_owned()), false)
            .unwrap();
        let before = s.clone();
        for release in [true, false] {
            let err = s
                .close_wallet_attempt(7, Some("again".to_owned()), release)
                .unwrap_err();
            assert!(err.to_string().contains("deposit 7"), "{err}");
            assert_eq!(s, before);
            assert_eq!(s.wallet_sends_for(7), 1);
        }
        assert!(s.close_wallet_attempt(99, None, true).is_err());
        assert_eq!(s, before);
    }

    #[test]
    fn marking_a_deposit_with_no_open_attempt_as_sent_is_an_error() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        let before = s.clone();
        let err = s.mark_wallet_attempt_sent(8).unwrap_err();
        assert!(err.to_string().contains("deposit 8"), "{err}");
        assert_eq!(s, before);
    }

    #[test]
    fn replacing_an_unsent_message_keeps_both_counters() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.replace_unsent_wallet_message(7, "new".to_owned(), 3_000_000, 2, 1_000_050)
            .unwrap();
        let open = s.open_wallet_attempt(7).unwrap();
        assert_eq!(open.message_id, "new");
        assert_eq!(open.expire_unix, 3_000_000);
        assert!(!open.sent);
        assert_eq!(s.wallet_sends_last_day(1_000_050), 1);
        assert_eq!(s.wallet_sends_for(7), 1);
        // The send is counted from the new signing, and a cancel still finds
        // its entry in the day's sends.
        assert_eq!(open.reserved_unix, 1_000_050);
        assert_eq!(s.wallet_send_times_unix, [1_000_050]);
        s.cancel_unsent_wallet_attempt(7).unwrap();
        assert!(s.wallet_send_times_unix.is_empty());
    }

    #[test]
    fn a_sent_message_cannot_be_replaced() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.mark_wallet_attempt_sent(7).unwrap();
        assert!(s
            .replace_unsent_wallet_message(7, "new".to_owned(), 3_000_000, 2, 1_000_050)
            .is_err());
        assert_eq!(
            s.open_wallet_attempt(7).unwrap().message_id,
            attempt(7).message_id
        );
        assert!(s
            .replace_unsent_wallet_message(9, "x".to_owned(), 1, 1, 1)
            .is_err());
    }

    #[test]
    fn closing_with_release_frees_the_deposit_attempt_and_keeps_the_day() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.mark_wallet_attempt_sent(7).unwrap();
        s.close_wallet_attempt(7, Some("absent".to_owned()), true)
            .unwrap();
        assert!(s.open_wallet_attempt(7).is_none());
        assert_eq!(s.wallet_sends_for(7), 0);
        assert_eq!(s.wallet_sends_last_day(1_000_000), 1);
        assert_eq!(
            s.outstanding(7).unwrap().wallet_last_refusal.as_deref(),
            Some("absent")
        );
    }

    #[test]
    fn closing_without_release_keeps_both_counters() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.mark_wallet_attempt_sent(7).unwrap();
        s.close_wallet_attempt(7, None, false).unwrap();
        assert!(s.open_wallet_attempt(7).is_none());
        assert_eq!(s.wallet_sends_for(7), 1);
        assert_eq!(s.wallet_sends_last_day(1_000_000), 1);
    }

    #[test]
    fn cancelling_an_unsent_attempt_restores_both_counters() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.cancel_unsent_wallet_attempt(7).unwrap();
        assert!(s.open_wallet_attempt(7).is_none());
        assert_eq!(s.wallet_sends_for(7), 0);
        assert_eq!(s.wallet_sends_last_day(1_000_000), 0);
    }

    #[test]
    fn cancelling_removes_only_its_own_send_from_the_day() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(1), 1_000_000).unwrap();
        s.reserve_wallet_attempt(attempt(2), 1_000_005).unwrap();
        s.cancel_unsent_wallet_attempt(2).unwrap();
        assert_eq!(s.wallet_send_times_unix, vec![1_000_000]);
        assert_eq!(s.wallet_sends_for(1), 1);
    }

    #[test]
    fn a_sent_attempt_cannot_be_cancelled() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.mark_wallet_attempt_sent(7).unwrap();
        assert!(s.cancel_unsent_wallet_attempt(7).is_err());
        assert!(s.open_wallet_attempt(7).is_some());
        assert_eq!(s.wallet_sends_for(7), 1);
        assert_eq!(s.wallet_sends_last_day(1_000_000), 1);
        assert!(s.cancel_unsent_wallet_attempt(8).is_err());
    }

    #[test]
    fn the_day_window_drops_sends_older_than_24_hours() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(1), 1_000_000).unwrap();
        s.reserve_wallet_attempt(attempt(2), 1_050_000).unwrap();
        assert_eq!(s.wallet_sends_last_day(1_000_000 + 86_399), 2);
        assert_eq!(s.wallet_sends_last_day(1_000_000 + 86_400), 1);
        assert_eq!(s.wallet_sends_last_day(1_050_000 + 86_400), 0);
        // A reservation prunes what has left the window.
        s.reserve_wallet_attempt(attempt(3), 1_050_000 + 86_400)
            .unwrap();
        assert_eq!(s.wallet_send_times_unix, vec![1_050_000 + 86_400]);
    }

    #[test]
    fn a_clock_that_runs_backwards_neither_panics_nor_empties_the_day() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(1), 1_000_000).unwrap();
        assert_eq!(s.wallet_sends_last_day(999_000), 1);
        s.reserve_wallet_attempt(attempt(2), 999_000).unwrap();
        assert_eq!(s.wallet_sends_last_day(999_000), 2);
        assert_eq!(s.wallet_sends_last_day(0), 2);
    }

    /// Written by the relayer that had no wallet path: one outstanding
    /// deposit, one parked id, one unprovable id and a scan cursor.
    const STATE_BEFORE_WALLET_FIELDS: &str = r#"{
  "last_processed_deposit_id": 6,
  "last_attempt_deposit_id": 6,
  "attempts_since_progress": 0,
  "scan_done_through_block": 11800417,
  "parked_deposit_ids": [
    5
  ],
  "unprovable_deposit_ids": [
    6
  ],
  "outstanding_deposits": [
    {
      "deposit_id": 7,
      "attempts": 1,
      "retry_after_unix": 1010,
      "block_number": 42,
      "tx_hash": "0x0101010101010101010101010101010101010101010101010101010101010101",
      "log_index": 3
    }
  ]
}"#;

    #[test]
    fn a_state_file_without_the_new_fields_loads_with_them_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(&path, STATE_BEFORE_WALLET_FIELDS).unwrap();
        let s = RelayerState::load(&path).unwrap().unwrap();
        assert!(s.wallet_deposit_ids.is_empty());
        assert!(s.wallet_attempts.is_empty());
        assert!(s.wallet_send_times_unix.is_empty());
        assert_eq!(s.parked_deposit_ids, vec![5]);
        assert_eq!(s.unprovable_deposit_ids, vec![6]);
        assert_eq!(s.scan_done_through_block, Some(11800417));
        assert_eq!(s.last_processed_deposit_id, Some(6));
        let o = s.outstanding(7).unwrap();
        assert_eq!(
            (o.attempts, o.retry_after_unix, o.block_number),
            (1, 1010, Some(42))
        );
        assert_eq!(o.log_index, Some(3));
        assert_eq!(o.wallet_sends, 0);
        assert_eq!(o.wallet_last_refusal, None);
        assert_eq!(o.wallet_releases, 0);
    }

    #[test]
    fn a_release_is_counted_in_a_row_and_any_other_close_starts_the_count_over() {
        let mut s = RelayerState::default();
        for n in 1..=2 {
            s.reserve_wallet_attempt(attempt(4), 1_000_000).unwrap();
            s.mark_wallet_attempt_sent(4).unwrap();
            s.close_wallet_attempt(4, None, true).unwrap();
            assert_eq!(s.wallet_releases_for(4), n);
        }
        // A cancelled reservation never left the process: the run goes on.
        s.reserve_wallet_attempt(attempt(4), 1_000_000).unwrap();
        s.cancel_unsent_wallet_attempt(4).unwrap();
        assert_eq!(s.wallet_releases_for(4), 2);
        s.reserve_wallet_attempt(attempt(4), 1_000_000).unwrap();
        s.close_wallet_attempt(4, Some("refused".to_owned()), false)
            .unwrap();
        assert_eq!(s.wallet_releases_for(4), 0);
        assert_eq!(s.wallet_releases_for(9), 0);
    }

    #[test]
    fn a_run_of_releases_survives_save_and_load_and_is_not_written_when_zero() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let entry = |path: &Path| -> serde_json::Value {
            let raw: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            raw["outstanding_deposits"][0].clone()
        };
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(4), 1_000_000).unwrap();
        s.close_wallet_attempt(4, None, true).unwrap();
        s.save_durable(&path).unwrap();
        assert_eq!(entry(&path)["wallet_releases"], 1);
        assert_eq!(
            RelayerState::load(&path)
                .unwrap()
                .unwrap()
                .wallet_releases_for(4),
            1
        );
        s.reserve_wallet_attempt(attempt(4), 1_000_000).unwrap();
        s.close_wallet_attempt(4, None, false).unwrap();
        s.save_durable(&path).unwrap();
        assert!(entry(&path).get("wallet_releases").is_none());
    }

    #[test]
    fn a_hold_only_ever_moves_a_retry_later() {
        let mut s = RelayerState::default();
        s.record_pending(3, 1_000, 0, None);
        s.hold_outstanding_until(3, 1_060);
        assert_eq!(s.outstanding(3).unwrap().retry_after_unix, 1_060);
        s.hold_outstanding_until(3, 1_010);
        assert_eq!(s.outstanding(3).unwrap().retry_after_unix, 1_060);
        assert_eq!(s.ready_outstanding(1_059), None);
        assert_eq!(s.ready_outstanding(1_060), Some(3));
        s.hold_outstanding_until(8, 5_000);
        assert!(s.outstanding(8).is_none());
    }

    #[test]
    fn a_state_without_wallet_activity_writes_a_file_the_old_relayer_reads() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(&path, STATE_BEFORE_WALLET_FIELDS).unwrap();
        let s = RelayerState::load(&path).unwrap().unwrap();
        let out = dir.path().join("out.json");
        s.save_durable(&out).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&out).unwrap()).unwrap();
        let original: serde_json::Value = serde_json::from_str(STATE_BEFORE_WALLET_FIELDS).unwrap();
        assert_eq!(written, original);
    }

    #[test]
    fn an_open_attempt_survives_save_and_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.mark_wallet_attempt_sent(7).unwrap();
        s.record_wallet_needed(9);
        s.save_durable(&path).unwrap();
        let loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded, s);
        assert!(loaded.open_wallet_attempt(7).unwrap().sent);
        assert_eq!(loaded.wallet_sends_for(7), 1);
        assert_eq!(loaded.wallet_sends_last_day(1_000_000), 1);
        assert_eq!(loaded.wallet_deposit_ids, vec![9]);
    }

    #[test]
    fn an_open_attempt_serializes_to_the_documented_json() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        let got = serde_json::to_value(&s).unwrap();
        let want = serde_json::json!({
            "last_processed_deposit_id": null,
            "last_attempt_deposit_id": null,
            "attempts_since_progress": 0,
            "outstanding_deposits": [
                {"deposit_id": 7, "attempts": 0, "retry_after_unix": 0, "wallet_sends": 1}
            ],
            "wallet_attempts": [{
                "deposit_id": 7,
                "message_id": format!("{:064x}", 7),
                "expire_unix": 2_000_000,
                "wallet": "0:aa::bb",
                "reserved_unix": 1_000_000,
                "sent": false,
                "time_ms": 0
            }],
            "wallet_send_times_unix": [1_000_000]
        });
        assert_eq!(got, want);
    }

    /// An attempt saved by a relayer that did not record the message's time
    /// loads with none: `absence` cannot judge it by the wallet's state.
    #[test]
    fn an_attempt_saved_without_its_messages_time_loads_with_none() {
        let saved = serde_json::json!({
            "deposit_id": 7,
            "message_id": format!("{:064x}", 7),
            "expire_unix": 2_000_000,
            "wallet": "0:aa::bb",
            "reserved_unix": 1_000_000,
            "sent": true
        });
        let attempt: WalletAttempt = serde_json::from_value(saved).unwrap();
        assert_eq!(attempt.time_ms, 0);
        assert!(attempt.sent);
    }

    #[test]
    fn wallet_deposits_requeue_into_outstanding_once() {
        let mut s = RelayerState::default();
        s.record_wallet_needed(4);
        s.record_wallet_needed(4);
        s.record_wallet_needed(3);
        assert_eq!(s.wallet_deposit_ids, vec![3, 4]);
        assert_eq!(s.last_processed_deposit_id, Some(4));
        assert_eq!(s.next_target_at(0, 0), 5);
        assert_eq!(s.ready_outstanding(u64::MAX), None);
        assert_eq!(s.requeue_wallet_deposits(), vec![3, 4]);
        assert!(s.wallet_deposit_ids.is_empty());
        assert_eq!(s.ready_outstanding(0), Some(3));
        assert!(s.requeue_wallet_deposits().is_empty());
        assert_eq!(s.outstanding_deposits.len(), 2);
    }

    #[test]
    fn a_forced_deployment_reset_keeps_the_sends_of_the_last_day() {
        let mut s = RelayerState::default();
        let old = DeploymentIdentity::new(1, Address::repeat_byte(1));
        let new = DeploymentIdentity::new(2, Address::repeat_byte(2));
        s.ensure_deployment(&old, false).unwrap();
        s.reserve_wallet_attempt(attempt(7), 1_000_000).unwrap();
        s.record_wallet_needed(9);
        let discarded = s.ensure_deployment(&new, true).unwrap();
        assert!(discarded.is_some());
        assert_eq!(s.deployment, Some(new));
        assert_eq!(s.wallet_sends_last_day(1_000_000), 1);
        assert_eq!(s.wallet_send_times_unix, vec![1_000_000]);
        assert!(s.wallet_attempts.is_empty());
        assert!(s.wallet_deposit_ids.is_empty());
        assert!(s.outstanding_deposits.is_empty());
    }

    #[test]
    fn cancelling_with_two_sends_at_the_same_second_leaves_the_right_counts() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(1), 1_000_000).unwrap();
        s.reserve_wallet_attempt(attempt(2), 1_000_000).unwrap();
        s.cancel_unsent_wallet_attempt(1).unwrap();
        assert_eq!(s.wallet_send_times_unix, vec![1_000_000]);
        assert_eq!(s.wallet_sends_last_day(1_000_000), 1);
        assert_eq!(s.wallet_sends_for(1), 0);
        assert_eq!(s.wallet_sends_for(2), 1);
        assert!(s.open_wallet_attempt(2).is_some());
    }

    #[test]
    fn reserving_takes_the_deposit_off_the_wallet_waiting_list() {
        let mut s = RelayerState::default();
        s.record_wallet_needed(4);
        s.record_wallet_needed(5);
        s.reserve_wallet_attempt(attempt(4), 1_000_000).unwrap();
        assert_eq!(s.wallet_deposit_ids, vec![5]);
    }

    #[test]
    fn save_durable_accepts_a_path_with_no_directory_part() {
        let dir = tempdir().unwrap();
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        let result = RelayerState::default().save_durable(Path::new("state.json"));
        std::env::set_current_dir(prev).unwrap();
        result.unwrap();
        assert!(dir.path().join("state.json").exists());
        assert!(!dir.path().join("state.json.tmp").exists());
    }

    #[test]
    fn a_requeued_deposit_keeps_the_sends_it_had() {
        let mut s = RelayerState::default();
        s.reserve_wallet_attempt(attempt(4), 1_000_000).unwrap();
        s.mark_wallet_attempt_sent(4).unwrap();
        s.close_wallet_attempt(4, None, false).unwrap();
        s.record_wallet_needed(4);
        assert_eq!(s.wallet_sends_for(4), 1);
        assert_eq!(s.ready_outstanding(u64::MAX), None);
        assert_eq!(s.requeue_wallet_deposits(), vec![4]);
        assert_eq!(s.wallet_sends_for(4), 1);
        assert_eq!(s.ready_outstanding(0), Some(4));
    }

    #[derive(Default)]
    struct RecordingFs {
        calls: std::cell::RefCell<Vec<String>>,
        fail: Option<&'static str>,
    }

    impl RecordingFs {
        fn step(&self, name: &str, detail: String) -> std::io::Result<()> {
            self.calls.borrow_mut().push(format!("{name} {detail}"));
            if self.fail == Some(name) {
                return Err(std::io::Error::other(format!("{name} failed")));
            }
            Ok(())
        }
    }

    impl StateFs for RecordingFs {
        fn write_and_sync(&self, tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
            self.step(
                "write_and_sync",
                format!("{} {}", tmp.display(), !bytes.is_empty()),
            )
        }

        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.step("rename", format!("{} {}", from.display(), to.display()))
        }

        fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.step("sync_dir", dir.display().to_string())
        }
    }

    #[test]
    fn save_durable_syncs_the_file_then_renames_then_syncs_the_directory() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let recorder = RecordingFs::default();
        RelayerState::default()
            .save_durable_with(&path, &recorder)
            .unwrap();
        let tmp = dir.path().join("state.json.tmp");
        assert_eq!(*recorder.calls.borrow(), vec![
            format!("write_and_sync {} true", tmp.display()),
            format!("rename {} {}", tmp.display(), path.display()),
            format!("sync_dir {}", dir.path().display()),
        ]);
    }

    #[test]
    fn save_durable_fails_when_the_directory_sync_fails() {
        let dir = tempdir().unwrap();
        let recorder = RecordingFs {
            fail: Some("sync_dir"),
            ..Default::default()
        };
        let r =
            RelayerState::default().save_durable_with(&dir.path().join("state.json"), &recorder);
        assert!(r.is_err());
        let names: Vec<String> = recorder
            .calls
            .borrow()
            .iter()
            .map(|c| c.split(' ').next().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["write_and_sync", "rename", "sync_dir"]);
    }

    #[test]
    fn save_durable_fails_when_the_file_sync_fails() {
        let dir = tempdir().unwrap();
        let recorder = RecordingFs {
            fail: Some("write_and_sync"),
            ..Default::default()
        };
        let r =
            RelayerState::default().save_durable_with(&dir.path().join("state.json"), &recorder);
        assert!(r.is_err());
        assert_eq!(recorder.calls.borrow().len(), 1);
    }

    #[test]
    fn save_durable_fails_when_the_rename_fails_and_skips_the_directory_sync() {
        let dir = tempdir().unwrap();
        let recorder = RecordingFs {
            fail: Some("rename"),
            ..Default::default()
        };
        let r =
            RelayerState::default().save_durable_with(&dir.path().join("state.json"), &recorder);
        assert!(r.is_err());
        assert_eq!(recorder.calls.borrow().len(), 2);
    }

    #[test]
    fn save_durable_writes_the_file_for_real_and_leaves_no_temporary_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sub").join("state.json");
        let mut s = RelayerState::default();
        s.record_wallet_needed(2);
        s.save_durable(&path).unwrap();
        assert_eq!(RelayerState::load(&path).unwrap().unwrap(), s);
        assert!(!sibling_tmp_path(&path).exists());
    }

    #[test]
    fn state_lock_blocks_second_writer() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let _first = StateLock::acquire(&path).unwrap();
        assert!(StateLock::acquire(&path).is_err());
    }
}
