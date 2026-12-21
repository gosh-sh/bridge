//! What a failed `get_account` says about the account, kept free of the
//! `tvm-sdk` feature so it is testable in the default build.

use std::{future::Future, time::Duration};

use serde_json::Value;

use crate::AckiNackiError;

/// `tvm_client::net::ErrorCode::AccountNotFound`: the finalized state of the
/// account's thread has no such account.
pub(crate) const ACCOUNT_NOT_FOUND: u32 = 624;
/// `tvm_client::net::ErrorCode::StateUnavailable`: the server has no state to
/// read the account from right now.
pub(crate) const STATE_UNAVAILABLE: u32 = 625;
/// `tvm_client::net::ErrorCode::NotFound`: a 404 that does not say the
/// account is missing. A BK that predates the typed answers sends it for any
/// failure, so it tells nothing about the account.
pub(crate) const NOT_FOUND: u32 = 622;
/// `tvm_client::net::ErrorCode::InvalidServerResponse`: a status other than
/// 200, 401, 404 and 503 (a proxy's 502, say), or a 200 with an empty `boc`.
pub(crate) const INVALID_SERVER_RESPONSE: u32 = 605;
/// `tvm_client::client::ErrorCode::HttpRequestSendError`: the request did not
/// get an answer.
pub(crate) const HTTP_REQUEST_SEND_ERROR: u32 = 11;
/// `tvm_client::client::ErrorCode::HttpRequestParseError`: a 200 whose body
/// is not JSON.
pub(crate) const HTTP_REQUEST_PARSE_ERROR: u32 = 12;

/// Reads of one account before its error is returned.
pub(crate) const ACCOUNT_READ_ATTEMPTS: u32 = 3;
/// The pause before the second read; it doubles before each next one.
pub(crate) const ACCOUNT_READ_PAUSE: Duration = Duration::from_secs(1);

/// The error of a failed read of `address` whose SDK error `code` tells what
/// happened to the account, from the SDK's `message` and `data`. `None` for
/// any other code: such an error tells nothing about the account.
pub(crate) fn account_error(
    address: &str,
    code: u32,
    message: &str,
    data: &Value,
) -> Option<AckiNackiError> {
    let thread_id = data
        .get("thread_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let account = format!("account {address}");
    match code {
        ACCOUNT_NOT_FOUND => Some(AckiNackiError::AccountNotFound {
            account,
            address: address.to_owned(),
            thread_id,
            height: data.get("height").and_then(Value::as_u64),
        }),
        STATE_UNAVAILABLE => Some(AckiNackiError::StateUnavailable {
            account,
            address: address.to_owned(),
            thread_id,
            message: message.to_owned(),
        }),
        _ => None,
    }
}

/// A failed read that a later read of the same account may turn into an
/// answer: the server had no state, the answer did not say what happened, or
/// it never came. A missing account is not one: what is done about it is the
/// caller's business.
pub(crate) fn worth_another_read(code: u32) -> bool {
    matches!(
        code,
        STATE_UNAVAILABLE
            | NOT_FOUND
            | INVALID_SERVER_RESPONSE
            | HTTP_REQUEST_SEND_ERROR
            | HTTP_REQUEST_PARSE_ERROR
    )
}

/// Run `read` up to [`ACCOUNT_READ_ATTEMPTS`] times while it fails with an
/// error `again` accepts, pausing [`ACCOUNT_READ_PAUSE`], then twice that,
/// between the reads. The last error is returned.
pub(crate) async fn read_with_retries<T, E, F>(
    mut read: impl FnMut() -> F,
    again: impl Fn(&E) -> bool,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    let mut pause = ACCOUNT_READ_PAUSE;
    let mut attempt = 1;
    loop {
        match read().await {
            Err(error) if attempt < ACCOUNT_READ_ATTEMPTS && again(&error) => {
                tokio::time::sleep(pause).await;
                pause *= 2;
                attempt += 1;
            },
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use serde_json::json;

    use super::*;

    const ADDRESS: &str = "11::22";

    #[test]
    fn a_missing_account_names_its_thread_and_height() {
        let error = account_error(
            ADDRESS,
            ACCOUNT_NOT_FOUND,
            "Account not found",
            &json!({"thread_id":"00ab", "height":42, "account_id":"22"}),
        )
        .unwrap();
        assert!(matches!(
            &error,
            AckiNackiError::AccountNotFound { address, thread_id: Some(thread), height: Some(42), .. }
                if address == ADDRESS && thread == "00ab"
        ));
        assert_eq!(
            error.to_string(),
            "account 11::22 does not exist in thread 00ab at height 42"
        );
        let renamed = error.naming_account(|| "light client for chain 1 (11::22)".to_owned());
        assert_eq!(
            renamed.to_string(),
            "light client for chain 1 (11::22) does not exist in thread 00ab at height 42"
        );
    }

    #[test]
    fn a_missing_account_without_a_reported_state_says_only_that() {
        for data in [json!({}), json!({"thread_id":"", "height":"42"})] {
            let error = account_error(ADDRESS, ACCOUNT_NOT_FOUND, "", &data).unwrap();
            assert_eq!(error.to_string(), "account 11::22 does not exist");
        }
    }

    #[test]
    fn unavailable_state_keeps_the_server_text_and_thread() {
        let error = account_error(
            ADDRESS,
            STATE_UNAVAILABLE,
            "Account state is unavailable, retry later: HTTP 503",
            &json!({"thread_id":"00ab"}),
        )
        .unwrap();
        assert!(error.is_account_state());
        assert_eq!(
            error.to_string(),
            "the state of account 11::22 is unavailable in thread 00ab: Account state is \
             unavailable, retry later: HTTP 503"
        );
    }

    #[test]
    fn other_codes_say_nothing_about_the_account() {
        for code in [
            NOT_FOUND,
            INVALID_SERVER_RESPONSE,
            615,
            HTTP_REQUEST_SEND_ERROR,
        ] {
            assert!(account_error(ADDRESS, code, "", &json!({"height":1})).is_none());
        }
    }

    #[test]
    fn only_a_missing_account_and_a_refused_request_are_final() {
        assert!(!worth_another_read(ACCOUNT_NOT_FOUND));
        assert!(!worth_another_read(615));
        assert!(!worth_another_read(4));
        for code in [
            STATE_UNAVAILABLE,
            NOT_FOUND,
            INVALID_SERVER_RESPONSE,
            HTTP_REQUEST_SEND_ERROR,
            HTTP_REQUEST_PARSE_ERROR,
        ] {
            assert!(worth_another_read(code), "{code}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reads_are_retried_a_bounded_number_of_times() {
        let reads = AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let result: Result<(), u32> = read_with_retries(
            || async {
                reads.fetch_add(1, Ordering::Relaxed);
                Err(STATE_UNAVAILABLE)
            },
            |code| worth_another_read(*code),
        )
        .await;
        assert_eq!(result, Err(STATE_UNAVAILABLE));
        assert_eq!(reads.load(Ordering::Relaxed), ACCOUNT_READ_ATTEMPTS);
        assert_eq!(started.elapsed(), ACCOUNT_READ_PAUSE * 3);

        reads.store(0, Ordering::Relaxed);
        let result: Result<u32, u32> = read_with_retries(
            || async {
                match reads.fetch_add(1, Ordering::Relaxed) {
                    0 => Err(NOT_FOUND),
                    n => Ok(n),
                }
            },
            |code| worth_another_read(*code),
        )
        .await;
        assert_eq!(result, Ok(1));

        reads.store(0, Ordering::Relaxed);
        let result: Result<(), u32> = read_with_retries(
            || async {
                reads.fetch_add(1, Ordering::Relaxed);
                Err(ACCOUNT_NOT_FOUND)
            },
            |code| worth_another_read(*code),
        )
        .await;
        assert_eq!(result, Err(ACCOUNT_NOT_FOUND));
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }
}
