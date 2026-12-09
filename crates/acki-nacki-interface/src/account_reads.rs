//! Parsing of the blockchain-API answers behind an account's history, a
//! message and the node's index time, kept free of the `tvm-sdk` feature so it
//! is testable in the default build.
//!
//! Every function here refuses what it cannot read. An answer with a missing
//! field, a page that is not a page, a time that is not a plausible time: an
//! error, never an empty history and never "no such message". Only an answer
//! that is well formed and says there is nothing is read as nothing.

use std::future::Future;

use serde_json::Value;

use crate::{
    error::{AckiNackiError, Result},
    types::{AccountHistory, AccountInfo, AccountTransaction, ChildOutcome, MessageInfo, TxHash},
};

/// An index time this far ahead of the local clock, or more, is taken for a
/// value in the wrong unit.
const MAX_INDEX_TIME_AHEAD_SECS: u64 = 3600;

/// The most pages an account's history is read back for its latest deploy,
/// 10,000 transactions at 50 a page: a node that keeps handing out new
/// cursors does not hold the reader forever.
pub(crate) const MAX_DEPLOY_PAGES: usize = 200;

pub(crate) fn unreadable(what: &str, detail: &str) -> AckiNackiError {
    AckiNackiError::SerializationError(format!("{what}: {detail}"))
}

/// The node's `info.lastBlockTime` as unix seconds.
///
/// The resolver returns `blocks.gen_utime` as it is, in seconds, although the
/// schema comment says milliseconds; the value is not divided. A zero (the
/// field is not served) and a value an hour or more ahead of the local
/// clock (a node that started to return milliseconds) are errors: the first
/// would be a time in 1970, the second would make every "the index is past
/// this moment" comparison true.
pub(crate) fn validate_index_time(value: &Value, local_now_unix: u64) -> Result<u64> {
    let seconds = value
        .as_f64()
        .filter(|v| v.is_finite() && v.fract() == 0.0 && *v >= 0.0 && *v <= u64::MAX as f64)
        .ok_or_else(|| {
            unreadable(
                "info.lastBlockTime",
                &format!("not a whole number of seconds: {value}"),
            )
        })? as u64;
    if seconds == 0 {
        return Err(unreadable(
            "info.lastBlockTime",
            "is 0: the node does not serve the index time",
        ));
    }
    if seconds >= local_now_unix.saturating_add(MAX_INDEX_TIME_AHEAD_SECS) {
        return Err(unreadable(
            "info.lastBlockTime",
            &format!(
                "{seconds} is an hour or more ahead of the local clock ({local_now_unix}): the \
                 node may be returning another unit"
            ),
        ));
    }
    Ok(seconds)
}

/// An account's state and the index time of the node that answered, from
/// one document with `info { lastBlockTime }` and the account's `info`, read
/// strictly ([`AccountInfo::from_blockchain_api_strict`]). The index time is
/// the newest block of any thread; the state is not tied to it.
pub(crate) fn parse_account_state_at_index(
    data: &Value,
    local_now_unix: u64,
) -> Result<(Option<AccountInfo>, u64)> {
    let index_time = parse_index_time(data, local_now_unix)?;
    Ok((AccountInfo::from_blockchain_api_strict(data)?, index_time))
}

pub(crate) fn parse_index_time(data: &Value, local_now_unix: u64) -> Result<u64> {
    validate_index_time(
        data.pointer("/info/lastBlockTime").unwrap_or(&Value::Null),
        local_now_unix,
    )
}

fn strict_tx_hash(id: &str) -> Option<TxHash> {
    let bytes = hex::decode(id.trim_start_matches("0x")).ok()?;
    TxHash::try_from(bytes.as_slice()).ok()
}

fn parse_account_transaction(node: &Value) -> Result<AccountTransaction> {
    let what = "account transaction";
    let id = node
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| unreadable(what, "no id"))?;
    let tx_hash = strict_tx_hash(id)
        .ok_or_else(|| unreadable(what, &format!("id {id:?} is not a 32-byte hash")))?;
    let now = node
        .get("now")
        .and_then(Value::as_u64)
        .ok_or_else(|| unreadable(what, &format!("{id}: no time")))?;
    let aborted = node
        .get("aborted")
        .and_then(Value::as_bool)
        .ok_or_else(|| unreadable(what, &format!("{id}: no abort flag")))?;
    let in_message_id = match node.get("in_msg") {
        // The schema declares `in_msg` non-null; a transaction with no inbound
        // message (tick, tock) has it empty. Null is not an answer.
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return Err(unreadable(what, &format!("{id}: no in_msg"))),
    };
    let out_message_ids = node
        .get("out_msgs")
        .and_then(Value::as_array)
        .ok_or_else(|| unreadable(what, &format!("{id}: no out_msgs")))?
        .iter()
        .map(|m| {
            m.as_str()
                .map(str::to_owned)
                .ok_or_else(|| unreadable(what, &format!("{id}: out_msgs entry is not a string")))
        })
        .collect::<Result<Vec<_>>>()?;
    let status = |field: &str| {
        node.get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| unreadable(what, &format!("{id}: no {field}")))
    };
    let (orig, end) = (status("orig_status_name")?, status("end_status_name")?);
    let deploy = matches!(orig, "NonExist" | "Uninit") && end == "Active";
    Ok(AccountTransaction {
        tx_hash,
        now,
        aborted,
        in_message_id,
        out_message_ids,
        deploy,
    })
}

/// One page of an account's transactions, as the node returned it, before the
/// time window is applied.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HistoryPage {
    pub transactions: Vec<AccountTransaction>,
    /// The node's index time in the same answer.
    pub index_time_unix: u64,
    /// The cursor of the next page to read, the one of older transactions;
    /// `None` on the page of the oldest ones.
    pub next_cursor: Option<String>,
}

/// A page from the `data` of a `{ info { lastBlockTime } blockchain { account
/// { info { acc_type } transactions { edges { node } pageInfo } } } }` answer.
/// The pages are asked for newest first (`last`, `before`), so the page to
/// read next is the previous one: `hasPreviousPage` must be present, and a
/// page that has an older one must carry the cursor to it (`startCursor`).
pub(crate) fn parse_history_page(data: &Value, local_now_unix: u64) -> Result<HistoryPage> {
    let what = "account transactions page";
    let index_time_unix = parse_index_time(data, local_now_unix)?;
    let connection = data
        .pointer("/blockchain/account/transactions")
        .filter(|c| c.is_object())
        .ok_or_else(|| unreadable(what, "no transactions connection in the answer"))?;
    // The node answers `account(...)` for any address; `info` is null for an
    // account whose state it does not know. Its transactions would then be an
    // empty list that proves nothing, so such an account is not read. A known
    // account in any state (uninitialised, active, frozen, deleted) has
    // `acc_type` 0..=3 and a history worth reading.
    let acc_type = data
        .pointer("/blockchain/account/info/acc_type")
        .and_then(Value::as_u64)
        .filter(|t| *t <= 3);
    if acc_type.is_none() {
        return Err(unreadable(what, "the node does not know the account"));
    }
    let transactions = connection
        .get("edges")
        .and_then(Value::as_array)
        .ok_or_else(|| unreadable(what, "no edges"))?
        .iter()
        .map(|edge| parse_account_transaction(edge.get("node").unwrap_or(&Value::Null)))
        .collect::<Result<Vec<_>>>()?;
    let has_older = connection
        .pointer("/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
        .ok_or_else(|| unreadable(what, "no pageInfo.hasPreviousPage"))?;
    let next_cursor = if has_older {
        let cursor = connection
            .pointer("/pageInfo/startCursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| unreadable(what, "hasPreviousPage without a startCursor"))?;
        Some(cursor.to_owned())
    } else {
        None
    };
    Ok(HistoryPage {
        transactions,
        index_time_unix,
        next_cursor,
    })
}

/// The account's latest deploy that was not aborted, read page by page back
/// from its newest transaction, each page as [`parse_history_page`] reads it,
/// and no page past the one that holds it: any number of later transactions
/// can sit on top of it, up to [`MAX_DEPLOY_PAGES`] pages, and none before it
/// is read. A page that cannot be read, a cursor the node gives back unmoved
/// or after others, or a deploy not within those pages is an error; a history
/// that ends without such a deploy is `None`. `page` fetches the transactions
/// before a cursor, the newest without one.
pub(crate) async fn last_deploy_strict<F, Fut>(
    mut page: F,
    local_now_unix: u64,
) -> Result<Option<TxHash>>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let mut before: Option<String> = None;
    let mut seen_cursors: Vec<String> = Vec::new();
    loop {
        if seen_cursors.len() >= MAX_DEPLOY_PAGES {
            return Err(unreadable(
                "account history",
                &format!("no deploy within the newest {MAX_DEPLOY_PAGES} pages"),
            ));
        }
        let read = parse_history_page(&page(before.clone()).await?, local_now_unix)?;
        // A page is in the node's order, oldest first.
        if let Some(deploy) = read
            .transactions
            .iter()
            .rev()
            .find(|t| t.deploy && !t.aborted)
        {
            return Ok(Some(deploy.tx_hash));
        }
        match read.next_cursor {
            None => return Ok(None),
            Some(cursor) if before.as_ref() == Some(&cursor) => {
                return Err(unreadable(
                    "account history",
                    &format!("the node gave the cursor {cursor} back unmoved"),
                ))
            },
            Some(cursor) if seen_cursors.contains(&cursor) => {
                return Err(unreadable(
                    "account history",
                    &format!("the cursor {cursor:?} came back: the pages do not advance"),
                ))
            },
            Some(cursor) => {
                seen_cursors.push(cursor.clone());
                before = Some(cursor);
            },
        }
    }
}

/// Collects the pages of one history, read newest first. The node orders an
/// account's transactions by the time of their blocks, so a page that holds a
/// transaction older than the window ends the history: every page before it
/// holds only older ones. The history is complete once such a page, or the
/// page of the oldest transactions (no next cursor), has been pushed;
/// [`HistoryReader::finish`] refuses an unfinished one. An account with a
/// long past costs the pages of the window, not of its whole life.
#[derive(Debug)]
pub(crate) struct HistoryReader {
    from_unix: u64,
    to_unix: u64,
    /// The pages read so far, newest first; each in the node's order.
    pages: Vec<Vec<AccountTransaction>>,
    index_time_min: Option<u64>,
    seen_cursors: Vec<String>,
    next_cursor: Option<String>,
    finished: bool,
}

impl HistoryReader {
    /// `index_time_before` is the index time read, from the same node, before
    /// the first page was requested; it is part of the minimum, because a page
    /// answered later may have seen blocks the transactions were read without.
    pub(crate) fn new(from_unix: u64, to_unix: u64, index_time_before: u64) -> Result<Self> {
        if from_unix > to_unix {
            return Err(unreadable(
                "account history",
                &format!("the window is inverted: {from_unix} > {to_unix}"),
            ));
        }
        Ok(Self {
            from_unix,
            to_unix,
            pages: Vec::new(),
            index_time_min: Some(index_time_before),
            seen_cursors: Vec::new(),
            next_cursor: None,
            finished: false,
        })
    }

    /// The cursor the next request must pass as `before`, or `None` when the
    /// next request is the first one or the history is complete.
    pub(crate) fn next_cursor(&self) -> Option<&str> {
        self.next_cursor.as_deref()
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    pub(crate) fn push(&mut self, page: HistoryPage) -> Result<()> {
        if self.finished {
            return Err(unreadable("account history", "a page after the last one"));
        }
        if let Some(cursor) = &page.next_cursor {
            // A node that returns the cursor it was just given would be read
            // forever; a history that does not advance is not a history.
            if self.seen_cursors.iter().any(|c| c == cursor) {
                return Err(unreadable(
                    "account history",
                    &format!("the cursor {cursor:?} came back: the pages do not advance"),
                ));
            }
            self.seen_cursors.push(cursor.clone());
        }
        self.index_time_min = Some(
            self.index_time_min
                .map_or(page.index_time_unix, |m| m.min(page.index_time_unix)),
        );
        let below_the_window = page.transactions.iter().any(|t| t.now < self.from_unix);
        self.pages.push(
            page.transactions
                .into_iter()
                .filter(|t| self.from_unix <= t.now && t.now <= self.to_unix)
                .collect(),
        );
        self.finished = page.next_cursor.is_none() || below_the_window;
        self.next_cursor = page.next_cursor.filter(|_| !self.finished);
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<AccountHistory> {
        if !self.finished {
            return Err(unreadable("account history", "the last page was not read"));
        }
        let index_time_unix_min = self
            .index_time_min
            .ok_or_else(|| unreadable("account history", "no index time was read"))?;
        // The pages came newest first; within a page the node lists oldest
        // first, in its own order. The pages taken back to front keep that
        // order, also for transactions of the same second on two pages,
        // which a sort by time would not.
        Ok(AccountHistory {
            transactions: self.pages.into_iter().rev().flatten().collect(),
            index_time_unix_min,
        })
    }
}

/// A message id as the node matches it: lowercase hex, byte for byte.
pub(crate) fn normalize_message_id(message_id: &str) -> Result<String> {
    if message_id.is_empty() || !message_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AckiNackiError::InvalidTransaction(format!(
            "message id {message_id:?} is not a hex hash"
        )));
    }
    Ok(message_id.to_ascii_lowercase())
}

/// The transaction that took a message, strictly: a transaction that is
/// present but cannot be read is an error, because reading it as absent would
/// say the message was never executed.
pub(crate) fn parse_dst_transaction(tx: &Value) -> Result<ChildOutcome> {
    let what = "message dst_transaction";
    let id = tx
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| unreadable(what, "no id"))?;
    let tx_hash = strict_tx_hash(id)
        .ok_or_else(|| unreadable(what, &format!("id {id:?} is not a 32-byte hash")))?;
    let aborted = tx
        .get("aborted")
        .and_then(Value::as_bool)
        .ok_or_else(|| unreadable(what, &format!("{id}: no abort flag")))?;
    let exit_code = match tx.pointer("/compute/exit_code") {
        None | Some(Value::Null) => None,
        Some(code) => Some(
            code.as_i64()
                .and_then(|c| i32::try_from(c).ok())
                .ok_or_else(|| unreadable(what, &format!("{id}: exit code {code} unreadable")))?,
        ),
    };
    Ok(ChildOutcome {
        tx_hash,
        exit_code,
        aborted,
    })
}

/// A message from the `data` of a `{ blockchain { message(hash:) } }` answer.
/// `Ok(None)` only for an answer that has `blockchain` and a null `message`.
pub(crate) fn parse_message(data: &Value, requested_id: &str) -> Result<Option<MessageInfo>> {
    let what = "message";
    let blockchain = data
        .get("blockchain")
        .filter(|b| b.is_object())
        .ok_or_else(|| unreadable(what, "no blockchain object in the answer"))?;
    let message = match blockchain.get("message") {
        Some(Value::Null) => return Ok(None),
        Some(m) if m.is_object() => m,
        _ => return Err(unreadable(what, "no message field in the answer")),
    };
    let message_id = message
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| unreadable(what, "no id"))?;
    if !message_id.eq_ignore_ascii_case(requested_id) {
        return Err(unreadable(
            what,
            &format!("asked for {requested_id}, the node returned {message_id}"),
        ));
    }
    let text = |key: &str| match message.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(unreadable(
            what,
            &format!("{message_id}: {key} is not text"),
        )),
    };
    let body_base64 = match message.get("body") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(unreadable(what, &format!("{message_id}: body is not text"))),
    };
    let dst_transaction = match message.get("dst_transaction") {
        None => {
            return Err(unreadable(
                what,
                &format!("{message_id}: no dst_transaction field"),
            ))
        },
        Some(Value::Null) => None,
        Some(tx) => Some(parse_dst_transaction(tx)?),
    };
    Ok(Some(MessageInfo {
        message_id: message_id.to_owned(),
        src: text("src")?,
        dst: text("dst")?,
        body_base64,
        dst_transaction,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const LOCAL_NOW: u64 = 1_791_000_030;

    fn tx_node(n: u8, now: u64, aborted: bool, in_msg: Value) -> Value {
        json!({ "node": {
            "id": format!("{n:02x}").repeat(32),
            "now": now,
            "aborted": aborted,
            "in_msg": in_msg,
            "out_msgs": [format!("{:02x}", n + 1).repeat(32)],
            "orig_status_name": "Active",
            "end_status_name": "Active",
        } })
    }

    fn page(edges: Vec<Value>, last_block_time: Value, next: Option<&str>) -> Value {
        json!({
            "info": { "lastBlockTime": last_block_time },
            "blockchain": { "account": { "info": { "acc_type": 1 }, "transactions": {
                "edges": edges,
                "pageInfo": { "hasPreviousPage": next.is_some(), "startCursor": next },
            } } },
        })
    }

    const BEFORE: u64 = 1_791_000_500;

    fn read(pages: &[Value], from: u64, to: u64) -> Result<AccountHistory> {
        let mut reader = HistoryReader::new(from, to, BEFORE)?;
        for p in pages {
            reader.push(parse_history_page(p, LOCAL_NOW)?)?;
        }
        reader.finish()
    }

    fn status_node(n: u8, aborted: bool, orig: &str, end: &str) -> Value {
        json!({ "node": {
            "id": format!("{n:02x}").repeat(32),
            "now": 1_791_000_000u64 + u64::from(n),
            "aborted": aborted,
            "in_msg": format!("{n:02x}").repeat(32),
            "out_msgs": [],
            "orig_status_name": orig,
            "end_status_name": end,
        } })
    }

    /// The pages `last_deploy_strict` reads, each checked against the cursor
    /// it is asked for; the deploy found and the pages read.
    async fn walk_strict(pages: Vec<(Option<&str>, Value)>) -> (Result<Option<TxHash>>, usize) {
        let mut reads = 0;
        let found = last_deploy_strict(
            |before| {
                let (expected, answer) = pages[reads].clone();
                reads += 1;
                assert_eq!(before.as_deref(), expected);
                async move { Ok(answer) }
            },
            LOCAL_NOW,
        )
        .await;
        (found, reads)
    }

    /// The newest deploy that was not aborted is the one: on the first page,
    /// older pages are not read; behind a full page of later transactions, the
    /// next page is.
    #[tokio::test]
    async fn the_latest_deploy_is_read_strictly_and_no_page_past_it() {
        let time = json!(1_791_000_000u64);
        let (found, reads) = walk_strict(vec![(
            None,
            page(
                vec![
                    status_node(1, false, "NonExist", "Active"),
                    status_node(2, false, "Active", "NonExist"),
                    status_node(3, false, "NonExist", "Active"),
                    status_node(4, true, "NonExist", "Active"),
                    status_node(5, false, "Active", "Active"),
                ],
                time.clone(),
                Some("c1"),
            ),
        )])
        .await;
        assert_eq!(found.unwrap(), Some([3; 32]));
        assert_eq!(reads, 1);

        let later = (0..50)
            .map(|_| status_node(9, false, "Active", "Active"))
            .collect();
        let (found, reads) = walk_strict(vec![
            (None, page(later, time.clone(), Some("c1"))),
            (
                Some("c1"),
                page(
                    vec![status_node(1, false, "Uninit", "Active")],
                    time.clone(),
                    None,
                ),
            ),
        ])
        .await;
        assert_eq!(found.unwrap(), Some([1; 32]));
        assert_eq!(reads, 2);

        let (found, _) = walk_strict(vec![(
            None,
            page(vec![status_node(1, true, "NonExist", "Active")], time, None),
        )])
        .await;
        assert_eq!(found.unwrap(), None);
    }

    /// A page that cannot be read, or a cursor the node gives back unmoved,
    /// is an error, never "no deploy".
    #[tokio::test]
    async fn an_unreadable_page_or_an_unmoved_cursor_is_an_error() {
        let time = json!(1_791_000_000u64);
        let mut no_status = status_node(1, false, "NonExist", "Active");
        no_status["node"]
            .as_object_mut()
            .unwrap()
            .remove("orig_status_name");
        let (found, _) = walk_strict(vec![(None, page(vec![no_status], time.clone(), None))]).await;
        assert!(found.is_err());
        let (found, reads) = walk_strict(vec![
            (None, page(vec![], time.clone(), Some("c1"))),
            (Some("c1"), page(vec![], time, Some("c1"))),
        ])
        .await;
        assert!(found.unwrap_err().to_string().contains("unmoved"));
        assert_eq!(reads, 2);
    }

    /// Cursors that come round again, A, B, A, are an error once the first
    /// one repeats: the pages are not read forever.
    #[tokio::test]
    async fn a_cursor_that_comes_back_after_another_is_an_error() {
        let time = json!(1_791_000_000u64);
        let (found, reads) = walk_strict(vec![
            (None, page(vec![], time.clone(), Some("a"))),
            (Some("a"), page(vec![], time.clone(), Some("b"))),
            (Some("b"), page(vec![], time, Some("a"))),
        ])
        .await;
        assert!(found.unwrap_err().to_string().contains("came back"));
        assert_eq!(reads, 3);
    }

    /// A node that hands out a new cursor with every page, and no deploy, is
    /// read for [`MAX_DEPLOY_PAGES`] pages and no more: an error.
    #[tokio::test]
    async fn a_history_without_end_is_read_for_so_many_pages_and_is_an_error() {
        let time = json!(1_791_000_000u64);
        let mut reads = 0;
        let found = last_deploy_strict(
            |_| {
                reads += 1;
                // Without the bound the walk would go on for ever: fail
                // instead.
                assert!(reads <= MAX_DEPLOY_PAGES, "read past the bound");
                let cursor = format!("c{reads}");
                let answer = page(vec![], time.clone(), Some(cursor.as_str()));
                async move { Ok(answer) }
            },
            LOCAL_NOW,
        )
        .await;
        assert!(
            found.unwrap_err().to_string().contains("200 pages"),
            "{reads}"
        );
        assert_eq!(reads, MAX_DEPLOY_PAGES);
    }

    /// The pages come newest first; the history is in the order of time.
    #[test]
    fn two_pages_are_one_history_with_the_smaller_index_time() {
        let newest = page(
            vec![tx_node(3, 1_790_999_200, false, json!(""))],
            json!(1_791_000_150u64),
            Some("c1"),
        );
        let older = page(
            vec![
                tx_node(1, 1_790_999_000, false, json!("aa".repeat(32))),
                tx_node(2, 1_790_999_100, true, json!("")),
            ],
            json!(1_791_000_200u64),
            None,
        );
        let history = read(&[newest, older], 0, u64::MAX).unwrap();
        assert_eq!(history.index_time_unix_min, 1_791_000_150);
        let nows: Vec<_> = history.transactions.iter().map(|t| t.now).collect();
        assert_eq!(nows, [1_790_999_000, 1_790_999_100, 1_790_999_200]);
        assert_eq!(
            history.transactions[0].in_message_id.as_deref(),
            Some("aa".repeat(32).as_str())
        );
        assert!(history.transactions[1].aborted);
        assert_eq!(history.transactions[1].in_message_id, None);
        assert_eq!(history.transactions[2].in_message_id, None);
        assert_eq!(history.transactions[0].out_message_ids, ["02".repeat(32)]);
        assert_eq!(history.transactions[0].tx_hash, [1u8; 32]);
    }

    /// A deploy takes the account from `NonExist` or `Uninit` to `Active`. A
    /// voucher's `release` takes it from `Active` to `NonExist`, and any other
    /// call leaves it `Active`: neither is a deploy.
    #[test]
    fn a_transaction_is_a_deploy_only_from_nonexist_or_uninit_to_active() {
        let node = |n: u8, orig: &str, end: &str| {
            let mut v = tx_node(n, 100 + u64::from(n), false, json!(""));
            v["node"]["orig_status_name"] = json!(orig);
            v["node"]["end_status_name"] = json!(end);
            v
        };
        let p = page(
            vec![
                node(1, "NonExist", "Active"),
                node(2, "Uninit", "Active"),
                node(3, "Active", "Active"),
                node(4, "Active", "NonExist"),
                node(5, "NonExist", "NonExist"),
            ],
            json!(1_791_000_000u64),
            None,
        );
        let deploys: Vec<_> = read(&[p], 0, u64::MAX)
            .unwrap()
            .transactions
            .iter()
            .map(|t| t.deploy)
            .collect();
        assert_eq!(deploys, [true, true, false, false, false]);
    }

    /// Without the account's statuses a deploy cannot be told from any other
    /// transaction: such an answer is unreadable, not "no deploy".
    #[test]
    fn a_transaction_without_its_account_statuses_is_unreadable() {
        for field in ["orig_status_name", "end_status_name"] {
            let mut v = tx_node(1, 100, false, json!(""));
            v["node"].as_object_mut().unwrap().remove(field);
            let p = page(vec![v], json!(1_791_000_000u64), None);
            assert!(read(&[p], 0, u64::MAX).is_err(), "{field}");
        }
    }

    /// Two transactions of the same second on two pages: the older page's
    /// comes first, as the node ordered them, whatever their times say.
    #[test]
    fn transactions_of_one_second_keep_the_nodes_order_across_pages() {
        let newest = page(
            vec![tx_node(3, 500, false, json!(""))],
            json!(1_791_000_150u64),
            Some("c1"),
        );
        let older = page(
            vec![
                tx_node(1, 400, false, json!("")),
                tx_node(2, 500, false, json!("")),
            ],
            json!(1_791_000_200u64),
            None,
        );
        let hashes: Vec<_> = read(&[newest, older], 0, u64::MAX)
            .unwrap()
            .transactions
            .iter()
            .map(|t| t.tx_hash[0])
            .collect();
        assert_eq!(hashes, [1, 2, 3]);
    }

    /// An account's state and the index time of the node that answered, read
    /// in one document.
    #[test]
    fn an_account_state_comes_with_the_index_time_of_its_answer() {
        let answer = |info: Value, last_block_time: Value| {
            json!({
                "info": { "lastBlockTime": last_block_time },
                "blockchain": { "account": { "info": info } },
            })
        };
        let (info, index_time) = parse_account_state_at_index(
            &answer(
                json!({ "acc_type": 1, "code_hash": "ab".repeat(32), "data": "te6cc" }),
                json!(1_791_000_000u64),
            ),
            LOCAL_NOW,
        )
        .unwrap();
        let info = info.unwrap();
        assert!(info.active);
        assert_eq!(info.data.as_deref(), Some("te6cc"));
        assert_eq!(index_time, 1_791_000_000);
        // An account the node does not know.
        let (info, _) =
            parse_account_state_at_index(&answer(Value::Null, json!(1_791_000_000u64)), LOCAL_NOW)
                .unwrap();
        assert_eq!(info, None);
        // No index time, or a state that cannot be read: an error.
        assert!(parse_account_state_at_index(
            &answer(json!({ "acc_type": 1 }), Value::Null),
            LOCAL_NOW
        )
        .is_err());
        assert!(parse_account_state_at_index(
            &answer(json!({ "acc_type": 7 }), json!(1_791_000_000u64)),
            LOCAL_NOW
        )
        .is_err());
    }

    #[test]
    fn the_smaller_index_time_wins_in_either_order() {
        let first = page(vec![], json!(1_791_000_150u64), Some("c1"));
        let second = page(vec![], json!(1_791_000_200u64), None);
        assert_eq!(
            read(&[first, second], 0, u64::MAX)
                .unwrap()
                .index_time_unix_min,
            1_791_000_150
        );
    }

    #[test]
    fn transactions_outside_the_window_are_dropped_and_its_edges_are_inclusive() {
        let p = page(
            vec![
                tx_node(1, 99, false, json!("")),
                tx_node(2, 100, false, json!("")),
                tx_node(3, 150, false, json!("")),
                tx_node(4, 200, false, json!("")),
                tx_node(5, 201, false, json!("")),
            ],
            json!(1_791_000_000u64),
            None,
        );
        let history = read(&[p], 100, 200).unwrap();
        let nows: Vec<_> = history.transactions.iter().map(|t| t.now).collect();
        assert_eq!(nows, [100, 150, 200]);
    }

    /// A page that holds a transaction older than the window ends the
    /// history: the pages before it hold only older ones, and are not asked
    /// for. An account with a long past costs the pages of the window alone.
    #[test]
    fn a_page_that_reaches_below_the_window_ends_the_history() {
        let mut reader = HistoryReader::new(100, u64::MAX, BEFORE).unwrap();
        let newest = page(
            vec![
                tx_node(2, 150, false, json!("")),
                tx_node(3, 500, false, json!("")),
            ],
            json!(1_791_000_000u64),
            Some("c1"),
        );
        reader
            .push(parse_history_page(&newest, LOCAL_NOW).unwrap())
            .unwrap();
        assert!(
            !reader.is_finished(),
            "wholly inside the window: older pages may hold more"
        );
        assert_eq!(reader.next_cursor(), Some("c1"));
        let older = page(
            vec![
                tx_node(0, 90, false, json!("")),
                tx_node(1, 100, false, json!("")),
            ],
            json!(1_791_000_000u64),
            Some("c2"),
        );
        reader
            .push(parse_history_page(&older, LOCAL_NOW).unwrap())
            .unwrap();
        assert!(
            reader.is_finished(),
            "a transaction of second 90 is below the window"
        );
        assert_eq!(reader.next_cursor(), None);
        let nows: Vec<_> = reader
            .finish()
            .unwrap()
            .transactions
            .iter()
            .map(|t| t.now)
            .collect();
        assert_eq!(nows, [100, 150, 500]);
    }

    /// A window that starts at 0 has no page below it: every page is read.
    #[test]
    fn a_window_from_the_beginning_reads_every_page() {
        let mut reader = HistoryReader::new(0, u64::MAX, BEFORE).unwrap();
        let p = page(
            vec![tx_node(1, 0, false, json!(""))],
            json!(1_791_000_000u64),
            Some("c1"),
        );
        reader
            .push(parse_history_page(&p, LOCAL_NOW).unwrap())
            .unwrap();
        assert!(!reader.is_finished());
    }

    #[test]
    fn a_window_with_nothing_in_it_is_an_empty_history_not_an_error() {
        let p = page(vec![], json!(1_791_000_000u64), None);
        let history = read(&[p], 0, u64::MAX).unwrap();
        assert!(history.transactions.is_empty());
        assert_eq!(history.index_time_unix_min, 1_791_000_000);
    }

    #[test]
    fn a_history_whose_last_page_was_not_read_is_refused() {
        let mut reader = HistoryReader::new(0, u64::MAX, BEFORE).unwrap();
        let p = page(vec![], json!(1_791_000_000u64), Some("c1"));
        reader
            .push(parse_history_page(&p, LOCAL_NOW).unwrap())
            .unwrap();
        assert!(!reader.is_finished());
        assert_eq!(reader.next_cursor(), Some("c1"));
        assert!(reader.finish().is_err());
        assert!(HistoryReader::new(0, 1, BEFORE).unwrap().finish().is_err());
    }

    #[test]
    fn a_cursor_that_comes_back_is_refused() {
        let mut reader = HistoryReader::new(0, u64::MAX, BEFORE).unwrap();
        let p = || page(vec![], json!(1_791_000_000u64), Some("c1"));
        reader
            .push(parse_history_page(&p(), LOCAL_NOW).unwrap())
            .unwrap();
        assert!(reader
            .push(parse_history_page(&p(), LOCAL_NOW).unwrap())
            .is_err());
    }

    #[test]
    fn unreadable_pages_are_errors_not_empty_lists() {
        let good = || tx_node(1, 100, false, json!(""));
        let time = || json!(1_791_000_000u64);
        // Not a page at all.
        assert!(parse_history_page(&json!({}), LOCAL_NOW).is_err());
        assert!(parse_history_page(
            &json!({ "info": { "lastBlockTime": 1_791_000_000u64 },
            "blockchain": { "account": null } }),
            LOCAL_NOW
        )
        .is_err());
        // No edges, no pageInfo.
        let mut p = page(vec![good()], time(), None);
        p["blockchain"]["account"]["transactions"]
            .as_object_mut()
            .unwrap()
            .remove("edges");
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
        let mut p = page(vec![good()], time(), None);
        p["blockchain"]["account"]["transactions"]
            .as_object_mut()
            .unwrap()
            .remove("pageInfo");
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
        // More pages without a cursor.
        let p = page(vec![good()], time(), None);
        let mut p2 = p.clone();
        p2["blockchain"]["account"]["transactions"]["pageInfo"] =
            json!({ "hasPreviousPage": true, "startCursor": null });
        assert!(parse_history_page(&p2, LOCAL_NOW).is_err());
        // A transaction missing a field, or with a short hash.
        for field in ["id", "now", "aborted", "in_msg", "out_msgs"] {
            let mut node = good();
            node["node"].as_object_mut().unwrap().remove(field);
            assert!(
                parse_history_page(&page(vec![node], time(), None), LOCAL_NOW).is_err(),
                "missing {field}"
            );
        }
        let mut node = good();
        node["node"]["id"] = json!("abcd");
        assert!(parse_history_page(&page(vec![node], time(), None), LOCAL_NOW).is_err());
        // No index time in the page.
        let mut p = page(vec![good()], time(), None);
        p.as_object_mut().unwrap().remove("info");
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
        let mut p = page(vec![good()], time(), None);
        p["info"]["lastBlockTime"] = json!(null);
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
    }

    #[test]
    fn a_page_with_an_index_time_in_another_unit_is_refused() {
        let p = page(vec![], json!(1_791_000_000_000u64), None);
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
    }

    #[test]
    fn the_index_time_is_seconds_returned_as_they_are() {
        let data = json!({ "info": { "lastBlockTime": 1_791_000_000u64 } });
        assert_eq!(parse_index_time(&data, LOCAL_NOW).unwrap(), 1_791_000_000);
        // The resolver's type is a float; a float with no fraction is the same
        // time.
        let data = json!({ "info": { "lastBlockTime": 1_791_000_000.0 } });
        assert_eq!(parse_index_time(&data, LOCAL_NOW).unwrap(), 1_791_000_000);
    }

    #[test]
    fn the_index_time_in_milliseconds_zero_or_unreadable_is_an_error() {
        for bad in [
            json!(1_791_000_000_000u64),
            json!(0),
            json!(-5),
            json!(1_791_000_000.5),
            json!("1791000000"),
            json!(null),
        ] {
            let data = json!({ "info": { "lastBlockTime": bad } });
            assert!(parse_index_time(&data, LOCAL_NOW).is_err(), "{bad}");
        }
        assert!(parse_index_time(&json!({}), LOCAL_NOW).is_err());
    }

    #[test]
    fn an_index_time_an_hour_or_more_ahead_of_the_local_clock_is_an_error() {
        let ok = json!(LOCAL_NOW + 3599);
        let edge = json!(LOCAL_NOW + 3600);
        let late = json!(LOCAL_NOW + 3601);
        assert!(validate_index_time(&ok, LOCAL_NOW).is_ok());
        assert!(validate_index_time(&edge, LOCAL_NOW).is_err());
        assert!(validate_index_time(&late, LOCAL_NOW).is_err());
    }

    #[test]
    fn a_single_page_history_is_bounded_by_the_index_time_read_before_it() {
        // The page's own reading is newer than the one taken before the
        // request: the earlier one bounds what the page could have missed.
        let p = page(vec![], json!(1_791_000_900u64), None);
        let mut reader = HistoryReader::new(0, u64::MAX, 1_791_000_400).unwrap();
        reader
            .push(parse_history_page(&p, LOCAL_NOW).unwrap())
            .unwrap();
        assert_eq!(reader.finish().unwrap().index_time_unix_min, 1_791_000_400);
        // And the other way round: the page's reading is older.
        let p = page(vec![], json!(1_791_000_300u64), None);
        let mut reader = HistoryReader::new(0, u64::MAX, 1_791_000_400).unwrap();
        reader
            .push(parse_history_page(&p, LOCAL_NOW).unwrap())
            .unwrap();
        assert_eq!(reader.finish().unwrap().index_time_unix_min, 1_791_000_300);
    }

    #[test]
    fn an_inverted_window_is_refused() {
        assert!(HistoryReader::new(200, 100, BEFORE).is_err());
        assert!(HistoryReader::new(100, 100, BEFORE).is_ok());
    }

    #[test]
    fn an_account_the_node_does_not_know_is_an_error_not_an_empty_history() {
        let mut p = page(vec![], json!(1_791_000_000u64), None);
        p["blockchain"]["account"]["info"] = json!(null);
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
        p["blockchain"]["account"]
            .as_object_mut()
            .unwrap()
            .remove("info");
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
        p["blockchain"]["account"]["info"] = json!({});
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
    }

    #[test]
    fn a_known_account_in_any_state_with_no_transactions_is_an_empty_history() {
        for acc_type in 0..=3 {
            let mut p = page(vec![], json!(1_791_000_000u64), None);
            p["blockchain"]["account"]["info"]["acc_type"] = json!(acc_type);
            let history = read(&[p], 0, u64::MAX).unwrap();
            assert!(history.transactions.is_empty());
        }
        let mut p = page(vec![], json!(1_791_000_000u64), None);
        p["blockchain"]["account"]["info"]["acc_type"] = json!(9);
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
    }

    #[test]
    fn a_null_inbound_message_is_an_error_and_an_empty_one_is_none() {
        let p = page(
            vec![tx_node(1, 100, false, json!(null))],
            json!(1_791_000_000u64),
            None,
        );
        assert!(parse_history_page(&p, LOCAL_NOW).is_err());
        let p = page(
            vec![tx_node(1, 100, false, json!(""))],
            json!(1_791_000_000u64),
            None,
        );
        let parsed = parse_history_page(&p, LOCAL_NOW).unwrap();
        assert_eq!(parsed.transactions[0].in_message_id, None);
    }

    #[test]
    fn a_message_id_is_lowercased_before_it_is_asked_for_and_compared() {
        let upper = "AB".repeat(32);
        let id = normalize_message_id(&upper).unwrap();
        assert_eq!(id, "ab".repeat(32));
        assert!(normalize_message_id("").is_err());
        assert!(normalize_message_id("xyz").is_err());
        let info = parse_message(&message(json!(null)), &id).unwrap().unwrap();
        assert_eq!(info.message_id, id);
    }

    fn message(dst_transaction: Value) -> Value {
        json!({ "blockchain": { "message": {
            "id": "ab".repeat(32),
            "src": "",
            "dst": "0:cd",
            "body": "te6cc",
            "dst_transaction": dst_transaction,
        } } })
    }

    #[test]
    fn a_message_without_a_dst_transaction_has_none() {
        let info = parse_message(&message(json!(null)), &"ab".repeat(32))
            .unwrap()
            .unwrap();
        assert_eq!(info.message_id, "ab".repeat(32));
        assert_eq!(info.src, "");
        assert_eq!(info.dst, "0:cd");
        assert_eq!(info.body_base64.as_deref(), Some("te6cc"));
        assert_eq!(info.dst_transaction, None);
    }

    #[test]
    fn a_message_exposes_the_hash_abort_and_exit_code_of_its_transaction() {
        let tx = json!({ "id": "bb".repeat(32), "aborted": true, "compute": { "exit_code": 51 } });
        let info = parse_message(&message(tx), &"ab".repeat(32))
            .unwrap()
            .unwrap();
        assert_eq!(
            info.dst_transaction,
            Some(ChildOutcome {
                tx_hash: [0xbb; 32],
                exit_code: Some(51),
                aborted: true
            })
        );
        let tx = json!({ "id": "bb".repeat(32), "aborted": false, "compute": null });
        let info = parse_message(&message(tx), &"ab".repeat(32))
            .unwrap()
            .unwrap();
        assert_eq!(info.dst_transaction.unwrap().exit_code, None);
    }

    #[test]
    fn an_absent_message_is_none_and_an_unreadable_answer_is_an_error() {
        let id = "ab".repeat(32);
        assert_eq!(
            parse_message(&json!({ "blockchain": { "message": null } }), &id).unwrap(),
            None
        );
        assert!(parse_message(&json!({}), &id).is_err());
        assert!(parse_message(&json!({ "blockchain": null }), &id).is_err());
        assert!(parse_message(&json!({ "blockchain": {} }), &id).is_err());
        // Another message than the one asked for.
        assert!(parse_message(&message(json!(null)), &"cd".repeat(32)).is_err());
        // A transaction that is there but cannot be read is not "not executed".
        for tx in [
            json!({ "id": "bb".repeat(32) }),
            json!({ "aborted": false }),
            json!({ "id": "bb", "aborted": false }),
            json!({ "id": "bb".repeat(32), "aborted": false, "compute": { "exit_code": "x" } }),
        ] {
            assert!(parse_message(&message(tx.clone()), &id).is_err(), "{tx}");
        }
        // The field itself missing.
        let mut m = message(json!(null));
        m["blockchain"]["message"]
            .as_object_mut()
            .unwrap()
            .remove("dst_transaction");
        assert!(parse_message(&m, &id).is_err());
    }
}
