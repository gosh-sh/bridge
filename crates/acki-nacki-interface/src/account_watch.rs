//! What a relayer's sender check does when it cannot read an account.
//!
//! A BK answers from the finalized state of the thread the account lives in.
//! Right after `deployLightClient` the bridge already names the new light
//! client while the client's own thread may not have finalized its deploy,
//! and block-manager does not ask other BKs about an account one of them
//! reported missing. So one missing account is a reason to check again
//! later; only an account that stays missing while its thread moves on is a
//! reason to stop.
//!
//! Whatever the error, a check that fails signs nothing: the verdicts here
//! only choose between checking again and stopping, and say why.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::AckiNackiError;

/// Blocks the account's thread must move on from the first read that found
/// no account before the account is taken for gone: about five and a half
/// minutes at the node's default of 330 ms a block.
pub const ABSENT_FOR_BLOCKS: u64 = 1_000;

/// How long an account must stay missing to be taken for gone when the node
/// reports no heights to compare: no thread or height, or another thread
/// than at first.
pub const ABSENT_FOR: Duration = Duration::from_secs(600);

/// Failed checks in a row from which every [`LONG_SERIES`]-th one is logged
/// as an error.
pub const LONG_SERIES: u64 = 10;

/// What to do after a failed check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Sign nothing now and check again later.
    Retry,
    /// The account is gone for good: stop, with this message.
    Gone(String),
}

/// The accounts a check found missing, and the checks that failed in a row.
#[derive(Debug, Default)]
pub struct AccountWatch {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    missing: HashMap<String, Miss>,
    failures: u64,
}

/// The first read that found an account missing.
#[derive(Debug)]
struct Miss {
    thread_id: Option<String>,
    height: Option<u64>,
    at: Instant,
}

impl AccountWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// A check passed: every account it read exists.
    pub fn passed(&self) {
        let mut inner = self.lock();
        inner.missing.clear();
        inner.failures = 0;
    }

    /// A check failed with `error`, or with an error of the caller's own when
    /// `None`: whether to check again or to stop.
    pub fn failed(&self, error: Option<&AckiNackiError>) -> Verdict {
        self.failed_at(error, Instant::now())
    }

    /// Checks that failed since the last one that passed.
    pub fn failures_in_row(&self) -> u64 {
        self.lock().failures
    }

    fn failed_at(&self, error: Option<&AckiNackiError>, now: Instant) -> Verdict {
        let mut inner = self.lock();
        inner.failures += 1;
        let failures = inner.failures;
        if failures >= LONG_SERIES && failures.is_multiple_of(LONG_SERIES) {
            tracing::error!(
                failures,
                error = error.map(ToString::to_string),
                "the sender check has failed {failures} times in a row; nothing is signed until \
                 it passes"
            );
        }
        let Some(
            error @ AckiNackiError::AccountNotFound {
                address,
                thread_id,
                height,
                ..
            },
        ) = error
        else {
            return Verdict::Retry;
        };
        let first = inner.missing.entry(address.clone()).or_insert(Miss {
            thread_id: thread_id.clone(),
            height: *height,
            at: now,
        });
        let moved = match (first.height, *height) {
            // Heights count within one thread, and only a named one is known
            // to be the same.
            (Some(from), Some(to))
                if first.thread_id.is_some() && first.thread_id == *thread_id =>
            {
                (to.saturating_sub(from) >= ABSENT_FOR_BLOCKS).then(|| {
                    format!("has not appeared while its thread moved from height {from} to {to}")
                })
            },
            _ => (now.duration_since(first.at) >= ABSENT_FOR).then(|| {
                format!(
                    "has not appeared for {} minutes",
                    now.duration_since(first.at).as_secs() / 60
                )
            }),
        };
        match moved {
            Some(why) => Verdict::Gone(format!("{error}, and {why}")),
            None => Verdict::Retry,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(address: &str, thread: Option<&str>, height: Option<u64>) -> AckiNackiError {
        AckiNackiError::AccountNotFound {
            account: format!("light client for chain 1 ({address})"),
            address: address.to_owned(),
            thread_id: thread.map(str::to_owned),
            height,
        }
    }

    #[test]
    fn a_missing_account_is_gone_once_its_thread_moved_on() {
        let watch = AccountWatch::new();
        let start = Instant::now();
        let at = |h| missing("a", Some("t"), Some(h));
        assert_eq!(watch.failed_at(Some(&at(100)), start), Verdict::Retry);
        assert_eq!(
            watch.failed_at(
                Some(&at(100 + ABSENT_FOR_BLOCKS - 1)),
                start + ABSENT_FOR * 2
            ),
            Verdict::Retry,
            "heights decide while the thread reports them"
        );
        let Verdict::Gone(message) = watch.failed_at(Some(&at(100 + ABSENT_FOR_BLOCKS)), start)
        else {
            panic!("an account missing for {ABSENT_FOR_BLOCKS} blocks is gone");
        };
        assert_eq!(
            message,
            "light client for chain 1 (a) does not exist in thread t at height 1100, and has not \
             appeared while its thread moved from height 100 to 1100"
        );
    }

    #[test]
    fn a_found_account_starts_over() {
        let watch = AccountWatch::new();
        let start = Instant::now();
        let at = |h| missing("a", Some("t"), Some(h));
        watch.failed_at(Some(&at(100)), start);
        watch.passed();
        assert_eq!(watch.failures_in_row(), 0);
        assert_eq!(
            watch.failed_at(Some(&at(100 + ABSENT_FOR_BLOCKS)), start),
            Verdict::Retry
        );
    }

    #[test]
    fn without_comparable_heights_time_decides() {
        for (first, later) in [
            (
                missing("a", Some("t"), None),
                missing("a", Some("t"), Some(5_000)),
            ),
            (missing("a", None, Some(1)), missing("a", None, Some(5_000))),
            (
                missing("a", Some("t"), Some(1)),
                missing("a", Some("u"), Some(5_000)),
            ),
        ] {
            let watch = AccountWatch::new();
            let start = Instant::now();
            assert_eq!(watch.failed_at(Some(&first), start), Verdict::Retry);
            assert_eq!(
                watch.failed_at(Some(&later), start + ABSENT_FOR - Duration::from_secs(1)),
                Verdict::Retry
            );
            assert!(matches!(
                watch.failed_at(Some(&later), start + ABSENT_FOR),
                Verdict::Gone(message) if message.ends_with("has not appeared for 10 minutes")
            ));
        }
    }

    #[test]
    fn each_account_has_its_own_first_miss() {
        let watch = AccountWatch::new();
        let start = Instant::now();
        watch.failed_at(Some(&missing("a", Some("t"), Some(100))), start);
        assert_eq!(
            watch.failed_at(Some(&missing("b", Some("t"), Some(1_500))), start),
            Verdict::Retry
        );
        assert!(matches!(
            watch.failed_at(Some(&missing("a", Some("t"), Some(1_500))), start),
            Verdict::Gone(_)
        ));
    }

    #[test]
    fn other_failures_are_retried_and_counted() {
        let watch = AccountWatch::new();
        let unavailable = AckiNackiError::StateUnavailable {
            account: "account a".into(),
            address: "a".into(),
            thread_id: None,
            message: "HTTP 503".into(),
        };
        let later = Instant::now() + ABSENT_FOR * 10;
        for error in [
            Some(&unavailable),
            Some(&AckiNackiError::NetworkError("404".into())),
            None,
        ] {
            assert_eq!(watch.failed_at(error, later), Verdict::Retry);
        }
        assert_eq!(watch.failures_in_row(), 3);
        watch.passed();
        assert_eq!(watch.failures_in_row(), 0);
    }
}
