//! On-disk relayer state for crash-recovery.
//!
//! The single source of truth for "did this block reach the bridge?" is
//! the bridge contract itself (`storedLastSeenBlockSeqNo`); the local
//! state is a *cache* + a *retry log*. Specifically:
//!
//! - `last_processed_seqno` mirrors the bridge's `storedLastSeenBlockSeqNo`
//!   after every successful submission, so we can detect divergence at startup
//!   (e.g. another relayer instance advanced the bridge past us).
//! - `last_attempt_seqno` records the seqno of the most recent attempt,
//!   regardless of outcome. Used for metrics and to spot persistent failures.
//! - `attempts_since_progress` increments on every rejected or refused
//!   submission and resets after a successful one or on a new target; it caps
//!   the relayer's willingness to spin on one block. Polls that find no block
//!   yet count in `polls_since_progress` instead, and a submission whose
//!   outcome the RPC never confirmed counts in neither.
//!
//! Concurrency note: the relayer is intended to be a single-process
//! daemon; the state file is overwritten atomically (write-temp-then-
//! rename) on each update. Multi-instance HA is **not** supported in
//! Phase 5.1.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{bridge::BridgeOnChainState, error::RelayerError};

/// Locally-persisted relayer progress.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RelayerState {
    /// Last seqno *acknowledged on-chain* by the bridge. `None` before
    /// the first submission of this relayer's lifetime.
    pub last_processed_seqno: Option<u64>,
    /// Most recent seqno attempted (may be ahead of `last_processed_seqno`
    /// if the latest attempt failed).
    pub last_attempt_seqno: Option<u64>,
    /// Consecutive rejected or refused submissions for the current target.
    /// Reset to 0 on every accepted block and on a new target: another sender
    /// got the bridge past the old one.
    pub attempts_since_progress: u32,
    /// Consecutive polls that found no block to submit yet. Reset to 0 on
    /// every accepted block. Not counted toward the abort threshold: waiting
    /// for the next bundle is the normal state between bundles.
    #[serde(default)]
    pub polls_since_progress: u32,

    /// Last BK-update seqno applied on-chain.
    #[serde(default)]
    pub last_bk_update_processed_seqno: Option<u64>,
    #[serde(default)]
    pub last_bk_update_attempt_seqno: Option<u64>,
    #[serde(default)]
    pub bk_update_attempts_since_progress: u32,

    /// Last observed on-chain global history data (Check B baseline).
    #[serde(default)]
    pub last_observed_on_chain: Option<BridgeOnChainState>,
}

impl RelayerState {
    /// Read the state file. Returns `Ok(None)` if the file does not
    /// exist (fresh start), `Err` on corruption.
    pub fn load(path: &Path) -> Result<Option<Self>, RelayerError> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Atomically persist to disk: write to `<path>.tmp`, then rename.
    /// Best-effort durability — we don't fsync here; a real production
    /// relayer would.
    pub fn save(&self, path: &Path) -> Result<(), RelayerError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = sibling_tmp_path(path);
        let bytes = serde_json::to_vec_pretty(self)?;
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Mark a successful submission of `seqno`. Resets failure counter.
    pub fn record_progress(&mut self, seqno: u64) {
        self.last_processed_seqno = Some(seqno);
        self.last_attempt_seqno = Some(seqno);
        self.attempts_since_progress = 0;
        self.polls_since_progress = 0;
    }

    /// Mark a poll that found no block for `seqno` yet.
    pub fn record_poll(&mut self, seqno: u64) {
        self.start_target(seqno);
        self.polls_since_progress = self.polls_since_progress.saturating_add(1);
    }

    /// Mark an attempt that did not advance the on-chain anchor (could be
    /// "not yet available", a verifier-rejection, or an RPC error).
    pub fn record_attempt(&mut self, seqno: u64) {
        self.start_target(seqno);
        self.attempts_since_progress = self.attempts_since_progress.saturating_add(1);
    }

    fn start_target(&mut self, seqno: u64) {
        if self.last_attempt_seqno != Some(seqno) {
            self.last_attempt_seqno = Some(seqno);
            self.attempts_since_progress = 0;
            self.polls_since_progress = 0;
        }
    }

    pub fn record_bk_update_progress(&mut self, seqno: u64) {
        self.last_bk_update_processed_seqno = Some(seqno);
        self.last_bk_update_attempt_seqno = Some(seqno);
        self.bk_update_attempts_since_progress = 0;
    }

    pub fn record_bk_update_attempt(&mut self, seqno: u64) {
        if self.last_bk_update_attempt_seqno != Some(seqno) {
            self.last_bk_update_attempt_seqno = Some(seqno);
            self.bk_update_attempts_since_progress = 0;
        }
        self.bk_update_attempts_since_progress =
            self.bk_update_attempts_since_progress.saturating_add(1);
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

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn roundtrip_persists_state() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");

        assert_eq!(RelayerState::load(&path).unwrap(), None);

        let mut s = RelayerState::default();
        s.record_attempt(7);
        s.record_progress(7);
        s.save(&path).unwrap();

        let loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded.last_processed_seqno, Some(7));
        assert_eq!(loaded.last_attempt_seqno, Some(7));
        assert_eq!(loaded.attempts_since_progress, 0);
    }

    #[test]
    fn record_attempt_increments_counter_until_progress() {
        let mut s = RelayerState::default();
        s.record_attempt(3);
        s.record_attempt(3);
        s.record_attempt(3);
        assert_eq!(s.attempts_since_progress, 3);
        s.record_progress(3);
        assert_eq!(s.attempts_since_progress, 0);
    }

    #[test]
    fn old_json_loads_with_new_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(
            &path,
            r#"{"last_processed_seqno":1,"last_attempt_seqno":1,"attempts_since_progress":0}"#,
        )
        .unwrap();
        let loaded = RelayerState::load(&path).unwrap().unwrap();
        assert_eq!(loaded.last_processed_seqno, Some(1));
        assert!(loaded.last_observed_on_chain.is_none());
        assert_eq!(loaded.last_bk_update_processed_seqno, None);
        assert_eq!(loaded.polls_since_progress, 0);
    }

    /// Another sender got the bridge past block 3: its refusals do not count
    /// against the next one.
    #[test]
    fn a_new_target_starts_its_own_count() {
        let mut s = RelayerState::default();
        s.record_attempt(3);
        s.record_attempt(3);
        s.record_poll(3);
        s.record_attempt(4);
        assert_eq!(s.attempts_since_progress, 1);
        assert_eq!(s.polls_since_progress, 0);

        s.record_bk_update_attempt(3);
        s.record_bk_update_attempt(3);
        assert_eq!(s.bk_update_attempts_since_progress, 2);
        s.record_bk_update_attempt(4);
        assert_eq!(s.bk_update_attempts_since_progress, 1);
    }

    #[test]
    fn polls_do_not_touch_the_attempt_counter() {
        let mut s = RelayerState::default();
        s.record_poll(5);
        s.record_poll(5);
        assert_eq!(s.polls_since_progress, 2);
        assert_eq!(s.attempts_since_progress, 0);
        assert_eq!(s.last_attempt_seqno, Some(5));
        s.record_progress(5);
        assert_eq!(s.polls_since_progress, 0);
    }
}
