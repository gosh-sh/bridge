//! What a relayer makes of the accounts it reads with getters: the bridge,
//! the light clients, a verifier. It cannot work without any of them.
//!
//! A BK answers from the finalized state of the thread the account lives in.
//! Right after `deployLightClient` the bridge already names the new light
//! client while the client's own thread may not have finalized its deploy,
//! and block-manager does not ask other BKs about an account one of them
//! reported missing. So one missing account is a reason to read it again
//! later; only an account that stays missing while its thread moves on is a
//! reason to stop.
//!
//! The client records every read of an account here: one that answered
//! clears what was recorded for the account, a failed one starts or extends
//! its series. After a round that leaves a failed read on record, a relayer
//! runs its sender check, which reads every account it needs, and clears the
//! record if the check passes: an account a round reads only now and then
//! must not stay on record. Then it asks [`AccountWatch::gone`] and stops on
//! the answer. Whatever the error, a sender check that fails signs
//! nothing: what is recorded here only chooses between reading again and
//! stopping, and says why.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, SystemTime},
};

use tokio::time::Instant;

use crate::AckiNackiError;

/// Blocks the account's thread must move on from the first read that found
/// no account before the account is taken for gone: about five and a half
/// minutes at the node's default of 330 ms a block.
pub const ABSENT_FOR_BLOCKS: u64 = 1_000;

/// The least time between the first and the last read that found no account
/// for the account to be taken for gone on heights. A lagging BK can report
/// a height far behind the next one's.
pub const ABSENT_AT_LEAST: Duration = Duration::from_secs(300);

/// How long an account must stay missing to be taken for gone when the node
/// reports no heights to compare: no thread or height, or another thread
/// than at first.
pub const ABSENT_FOR: Duration = Duration::from_secs(600);

/// How long an account must stay unreadable before it is logged as an
/// error, and how often after that.
pub const LONG_SERIES: Duration = Duration::from_secs(600);

/// The accounts whose last read failed.
#[derive(Debug, Default)]
pub struct AccountWatch {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    accounts: HashMap<String, Unreadable>,
    last_alarm: Option<Instant>,
}

/// An account whose reads have failed since `since`.
#[derive(Debug)]
struct Unreadable {
    since: Instant,
    since_wall: SystemTime,
    /// Set once a read found no account, and kept while the reads fail.
    missing: Option<Missing>,
}

#[derive(Debug)]
struct Missing {
    first: Seen,
    last: Seen,
    /// The last `AccountNotFound`, as it reads.
    error: String,
}

#[derive(Debug, Clone)]
struct Seen {
    thread_id: Option<String>,
    height: Option<u64>,
    at: Instant,
}

impl AccountWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// A read of `address` answered: whatever was recorded for it is
    /// forgotten.
    pub fn found(&self, address: &str) {
        self.lock().accounts.remove(address);
    }

    /// Every account the relayer needs was read: forget every failed read.
    pub fn clear(&self) {
        self.lock().accounts.clear();
    }

    /// A read of `address` failed with `error`. A missing account is
    /// recorded with the thread and the height the node reported.
    pub fn failed(&self, address: &str, error: &AckiNackiError) {
        let now = Instant::now();
        let mut inner = self.lock();
        let account = inner
            .accounts
            .entry(address.to_owned())
            .or_insert_with(|| Unreadable {
                since: now,
                since_wall: SystemTime::now(),
                missing: None,
            });
        if let AckiNackiError::AccountNotFound {
            thread_id,
            height,
            ..
        } = error
        {
            let seen = Seen {
                thread_id: thread_id.clone(),
                height: *height,
                at: now,
            };
            match &mut account.missing {
                Some(missing) => {
                    missing.last = seen;
                    missing.error = error.to_string();
                },
                None => {
                    account.missing = Some(Missing {
                        first: seen.clone(),
                        last: seen,
                        error: error.to_string(),
                    })
                },
            }
        }
        let since = account.since;
        if now.duration_since(since) >= LONG_SERIES
            && inner
                .last_alarm
                .is_none_or(|at| now.duration_since(at) >= LONG_SERIES)
        {
            inner.last_alarm = Some(now);
            let minutes = now.duration_since(since).as_secs() / 60;
            tracing::error!(
                address,
                %error,
                minutes,
                "an account the relayer needs has not been readable for {minutes} minutes"
            );
        }
    }

    /// An account that stayed missing while its thread moved on, with what
    /// the node last said about it: the reason to stop.
    pub fn gone(&self) -> Option<String> {
        let inner = self.lock();
        let mut gone = inner
            .accounts
            .values()
            .filter_map(|account| account.missing.as_ref()?.gone())
            .collect::<Vec<_>>();
        gone.sort();
        gone.into_iter().next()
    }

    /// When the oldest series of failed reads began, `None` while every
    /// account's last read answered.
    pub fn unreadable_since(&self) -> Option<SystemTime> {
        self.lock()
            .accounts
            .values()
            .map(|account| account.since_wall)
            .min()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Missing {
    fn gone(&self) -> Option<String> {
        let (first, last) = (&self.first, &self.last);
        let elapsed = last.at.duration_since(first.at);
        let minutes = elapsed.as_secs() / 60;
        // Heights count within one thread, and only a named one is known to
        // be the same.
        let why = match (first.height, last.height) {
            (Some(from), Some(to))
                if first.thread_id.is_some() && first.thread_id == last.thread_id =>
            {
                (to.saturating_sub(from) >= ABSENT_FOR_BLOCKS && elapsed >= ABSENT_AT_LEAST).then(
                    || {
                        format!(
                            "has not appeared while its thread moved from height {from} to {to} \
                             over {minutes} minutes"
                        )
                    },
                )?
            },
            _ => (elapsed >= ABSENT_FOR)
                .then(|| format!("has not appeared for {minutes} minutes"))?,
        };
        Some(format!("{}, and {why}", self.error))
    }
}

/// The first account any of `watches` takes for gone.
pub fn first_gone<'a>(watches: impl IntoIterator<Item = &'a AccountWatch>) -> Option<String> {
    watches.into_iter().find_map(AccountWatch::gone)
}

/// When the oldest series of failed reads in any of `watches` began.
pub fn unreadable_since<'a>(
    watches: impl IntoIterator<Item = &'a AccountWatch>,
) -> Option<SystemTime> {
    watches
        .into_iter()
        .filter_map(AccountWatch::unreadable_since)
        .min()
}

/// When a series began, as a gauge takes it: Unix seconds, 0 for `None`.
pub fn unix_seconds(at: Option<SystemTime>) -> f64 {
    at.and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(address: &str, thread: Option<&str>, height: Option<u64>) -> AckiNackiError {
        AckiNackiError::AccountNotFound {
            account: format!("account {address}"),
            address: address.to_owned(),
            thread_id: thread.map(str::to_owned),
            height,
        }
    }

    fn unavailable(address: &str) -> AckiNackiError {
        AckiNackiError::StateUnavailable {
            account: format!("account {address}"),
            address: address.to_owned(),
            thread_id: None,
            message: "HTTP 503".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_account_is_gone_once_its_thread_moved_on_for_a_while() {
        let watch = AccountWatch::new();
        let at = |h| missing("a", Some("t"), Some(h));
        watch.failed("a", &at(100));
        tokio::time::advance(ABSENT_FOR * 2).await;
        watch.failed("a", &at(100 + ABSENT_FOR_BLOCKS - 1));
        assert_eq!(
            watch.gone(),
            None,
            "heights decide while the thread reports them"
        );
        watch.failed("a", &at(100 + ABSENT_FOR_BLOCKS));
        assert_eq!(
            watch.gone().unwrap(),
            "account a does not exist in thread t at height 1100, and has not appeared while its \
             thread moved from height 100 to 1100 over 20 minutes"
        );
    }

    /// A BK lagging by a thousand blocks and a current one, asked one after
    /// the other, do not stop the relayer.
    #[tokio::test(start_paused = true)]
    async fn heights_alone_take_no_account_for_gone() {
        let watch = AccountWatch::new();
        let at = |h| missing("a", Some("t"), Some(h));
        watch.failed("a", &at(100));
        watch.failed("a", &at(5_000));
        assert_eq!(watch.gone(), None);
        tokio::time::advance(ABSENT_AT_LEAST - Duration::from_secs(1)).await;
        watch.failed("a", &at(5_001));
        assert_eq!(watch.gone(), None);
        tokio::time::advance(Duration::from_secs(1)).await;
        watch.failed("a", &at(5_002));
        assert!(watch.gone().is_some());
    }

    /// An account read once in between starts over: its first miss is
    /// forgotten whatever else fails.
    #[tokio::test(start_paused = true)]
    async fn a_found_account_starts_over() {
        let watch = AccountWatch::new();
        let at = |h| missing("a", Some("t"), Some(h));
        watch.failed("a", &at(100));
        watch.failed("b", &unavailable("b"));
        tokio::time::advance(ABSENT_FOR * 2).await;
        watch.found("a");
        watch.failed("a", &at(100 + ABSENT_FOR_BLOCKS));
        assert_eq!(watch.gone(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn without_comparable_heights_time_decides() {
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
            watch.failed("a", &first);
            tokio::time::advance(ABSENT_FOR - Duration::from_secs(1)).await;
            watch.failed("a", &later);
            assert_eq!(watch.gone(), None);
            tokio::time::advance(Duration::from_secs(1)).await;
            watch.failed("a", &later);
            assert!(watch
                .gone()
                .is_some_and(|why| why.ends_with("has not appeared for 10 minutes")));
        }
    }

    /// A state the node cannot read, or a failure that tells nothing about
    /// the account, never makes it gone, however long it lasts; it shows in
    /// when the series began.
    #[tokio::test(start_paused = true)]
    async fn other_failures_are_never_gone_and_show_since_when() {
        let watch = AccountWatch::new();
        assert_eq!(watch.unreadable_since(), None);
        watch.failed("a", &unavailable("a"));
        let since = watch.unreadable_since().unwrap();
        for _ in 0..10 {
            tokio::time::advance(ABSENT_FOR).await;
            watch.failed("a", &unavailable("a"));
            watch.failed("b", &AckiNackiError::NetworkError("404".into()));
        }
        assert_eq!(watch.gone(), None);
        assert_eq!(watch.unreadable_since(), Some(since));
        watch.found("a");
        watch.found("b");
        assert_eq!(watch.unreadable_since(), None);
        assert_eq!(unix_seconds(None), 0.0);
    }

    #[tokio::test(start_paused = true)]
    async fn clearing_forgets_every_failed_read() {
        let watch = AccountWatch::new();
        watch.failed("a", &missing("a", Some("t"), Some(100)));
        watch.failed("b", &unavailable("b"));
        watch.clear();
        assert_eq!(watch.unreadable_since(), None);
        tokio::time::advance(ABSENT_FOR * 2).await;
        watch.failed("a", &missing("a", Some("t"), Some(100 + ABSENT_FOR_BLOCKS)));
        assert_eq!(watch.gone(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn each_account_has_its_own_first_miss() {
        let (a, b) = (AccountWatch::new(), AccountWatch::new());
        a.failed("a", &missing("a", Some("t"), Some(100)));
        tokio::time::advance(ABSENT_FOR).await;
        b.failed("b", &missing("b", Some("t"), Some(1_500)));
        a.failed("a", &missing("a", Some("t"), Some(1_500)));
        assert_eq!(b.gone(), None);
        assert!(first_gone([&b, &a]).is_some_and(|why| why.starts_with("account a ")));
    }
}
