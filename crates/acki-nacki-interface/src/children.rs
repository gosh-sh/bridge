//! Parsing of blockchain-API responses into [`ChildTransaction`]s, kept free of
//! the `tvm-sdk` feature so it is testable in the default build.

use std::future::Future;

use serde_json::Value;

use crate::{
    account_reads::{parse_dst_transaction, unreadable, MAX_DEPLOY_PAGES},
    error::Result,
    types::{ChildOutcome, ChildTransaction, ExtOutMessage, ExtOutPage, TxHash},
};

fn tx_hash(id: &str) -> Option<TxHash> {
    let bytes = hex::decode(id.trim_start_matches("0x")).ok()?;
    if bytes.len() > 32 {
        return None;
    }
    let mut hash = [0u8; 32];
    hash[32 - bytes.len()..].copy_from_slice(&bytes);
    Some(hash)
}

fn child_outcome(tx: &Value) -> Option<ChildOutcome> {
    Some(ChildOutcome {
        tx_hash: tx_hash(tx.get("id")?.as_str()?)?,
        exit_code: tx
            .pointer("/compute/exit_code")
            .and_then(|v| v.as_i64())
            .map(|c| c as i32),
        aborted: tx.get("aborted").and_then(|v| v.as_bool()).unwrap_or(false),
    })
}

/// Internal out-messages of a `blockchain { transaction { out_messages } }`
/// response, with the destination outcome where the API linked it.
pub(crate) fn parse_internal_children(res: &Value) -> Vec<ChildTransaction> {
    let Some(msgs) = res
        .pointer("/blockchain/transaction/out_messages")
        .and_then(|v| v.as_array())
    else {
        return vec![];
    };
    msgs.iter()
        .filter(|m| m.get("msg_type_name").and_then(|v| v.as_str()) == Some("Internal"))
        .filter_map(|m| {
            Some(ChildTransaction {
                message_id: m.get("id")?.as_str()?.to_owned(),
                dst: m.get("dst")?.as_str()?.to_owned(),
                outcome: m
                    .get("dst_transaction")
                    .filter(|t| !t.is_null())
                    .and_then(child_outcome),
            })
        })
        .collect()
}

/// The newest deploy on one page of an account's transactions (from `NonExist`
/// or `Uninit` to `Active`, not aborted), and the cursor of the older page.
fn parse_deploy_page(res: &Value) -> (Option<TxHash>, Option<String>) {
    let Some(page) = res.pointer("/blockchain/account/transactions") else {
        return (None, None);
    };
    let edges = page
        .get("edges")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let deploy = edges
        .iter()
        .rev()
        .filter_map(|e| e.get("node"))
        .filter(|n| {
            matches!(
                n.get("orig_status_name").and_then(|v| v.as_str()),
                Some("NonExist" | "Uninit")
            ) && n.get("end_status_name").and_then(|v| v.as_str()) == Some("Active")
                && !n.get("aborted").and_then(|v| v.as_bool()).unwrap_or(true)
        })
        .find_map(|n| tx_hash(n.get("id")?.as_str()?));
    let older = page
        .pointer("/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
        .filter(|more| *more)
        .and_then(|_| page.pointer("/pageInfo/startCursor")?.as_str())
        .map(str::to_owned);
    (deploy, older)
}

/// The account's latest deploy, read page by page back from its newest
/// transaction: any number of later transactions can sit on top of it.
/// `page` fetches the transactions before a cursor, the newest without one.
/// A cursor the node gives back, unmoved or after others, ends the walk with
/// no deploy, and so does a deploy not within [`MAX_DEPLOY_PAGES`] pages.
pub(crate) async fn last_deploy<F, Fut>(mut page: F) -> Result<Option<TxHash>>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let mut before = None;
    let mut seen_cursors: Vec<String> = Vec::new();
    loop {
        if seen_cursors.len() >= MAX_DEPLOY_PAGES {
            return Ok(None);
        }
        let (deploy, older) = parse_deploy_page(&page(before.clone()).await?);
        if deploy.is_some() {
            return Ok(deploy);
        }
        match older {
            Some(cursor) if !seen_cursors.contains(&cursor) => {
                seen_cursors.push(cursor.clone());
                before = Some(cursor);
            },
            _ => return Ok(None),
        }
    }
}

pub(crate) fn parse_ext_out_page(res: &Value) -> ExtOutPage {
    let Some(page) = res.pointer("/blockchain/account/messages") else {
        return ExtOutPage::default();
    };
    let messages = page
        .get("edges")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .rev()
        .filter_map(|e| e.get("node"))
        .filter_map(|n| {
            Some(ExtOutMessage {
                dst: n.get("dst")?.as_str()?.to_owned(),
                body: n.get("body").and_then(Value::as_str).map(str::to_owned),
                created_at: n.get("created_at").and_then(Value::as_u64).unwrap_or(0),
            })
        })
        .collect();
    let older = page
        .pointer("/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
        .filter(|more| *more)
        .and_then(|_| page.pointer("/pageInfo/startCursor")?.as_str())
        .map(str::to_owned);
    ExtOutPage {
        messages,
        older,
    }
}

/// The destination transaction of a `blockchain { message { dst_transaction }
/// }` response.
pub(crate) fn parse_message_dst_transaction(res: &Value) -> Option<ChildOutcome> {
    res.pointer("/blockchain/message/dst_transaction")
        .filter(|t| !t.is_null())
        .and_then(child_outcome)
}

/// [`parse_internal_children`], refusing what it cannot read: an answer
/// without the transaction field, a transaction without its out-messages, a
/// message without its type, or an internal one without its id, its
/// destination or its `dst_transaction` field, and a destination transaction
/// without its id or its abort flag or with an exit code that is not a
/// number. A null transaction (not indexed yet) is no children, as there.
pub(crate) fn parse_internal_children_strict(res: &Value) -> Result<Vec<ChildTransaction>> {
    let what = "transaction out_messages";
    let tx = match res.pointer("/blockchain/transaction") {
        Some(Value::Null) => return Ok(vec![]),
        Some(tx) if tx.is_object() => tx,
        _ => return Err(unreadable(what, "no blockchain.transaction in the answer")),
    };
    let messages = tx
        .get("out_messages")
        .and_then(Value::as_array)
        .ok_or_else(|| unreadable(what, "no out_messages list"))?;
    let mut children = Vec::new();
    for m in messages {
        let kind = m
            .get("msg_type_name")
            .and_then(Value::as_str)
            .ok_or_else(|| unreadable(what, &format!("a message without its type: {m}")))?;
        if kind != "Internal" {
            continue;
        }
        let text = |key: &str| {
            m.get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| unreadable(what, &format!("an internal message without {key}: {m}")))
        };
        let outcome = match m.get("dst_transaction") {
            None => {
                return Err(unreadable(
                    what,
                    &format!("an internal message without dst_transaction: {m}"),
                ))
            },
            Some(Value::Null) => None,
            Some(tx) => Some(parse_dst_transaction(tx)?),
        };
        children.push(ChildTransaction {
            message_id: text("id")?,
            dst: text("dst")?,
            outcome,
        });
    }
    Ok(children)
}

/// Whether an out-message of the answer is an external outbound one, an
/// event: `ExtOut`, or `ExtOutV2` from a node that writes the second form.
fn is_event(kind: &str) -> bool {
    matches!(kind, "ExtOut" | "ExtOutV2")
}

/// The destinations of the external outbound messages of a `blockchain {
/// transaction { out_messages } }` response, in send order: where the
/// transaction's events went. A message without its type or destination is
/// passed over.
pub(crate) fn parse_events(res: &Value) -> Vec<String> {
    res.pointer("/blockchain/transaction/out_messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|m| {
            m.get("msg_type_name")
                .and_then(Value::as_str)
                .is_some_and(is_event)
        })
        .filter_map(|m| Some(m.get("dst")?.as_str()?.to_owned()))
        .collect()
}

/// [`parse_events`] for callers that decide on the answer: a message without
/// its type, or an event without its destination, is an error. No transaction
/// in the answer (not indexed yet) is no events.
pub(crate) fn parse_events_strict(res: &Value) -> Result<Vec<String>> {
    let what = "transaction out_messages";
    let tx = match res.pointer("/blockchain/transaction") {
        Some(Value::Null) => return Ok(vec![]),
        Some(tx) if tx.is_object() => tx,
        _ => return Err(unreadable(what, "no blockchain.transaction in the answer")),
    };
    let messages = tx
        .get("out_messages")
        .and_then(Value::as_array)
        .ok_or_else(|| unreadable(what, "no out_messages list"))?;
    let mut events = Vec::new();
    for m in messages {
        let kind = m
            .get("msg_type_name")
            .and_then(Value::as_str)
            .ok_or_else(|| unreadable(what, &format!("a message without its type: {m}")))?;
        if !is_event(kind) {
            continue;
        }
        let dst = m
            .get("dst")
            .and_then(Value::as_str)
            .ok_or_else(|| unreadable(what, &format!("an event without dst: {m}")))?;
        events.push(dst.to_owned());
    }
    Ok(events)
}

/// [`parse_message_dst_transaction`], refusing a destination transaction it
/// cannot read. `None` for a message the node does not know, or one with no
/// transaction yet.
pub(crate) fn parse_message_dst_transaction_strict(res: &Value) -> Result<Option<ChildOutcome>> {
    let what = "message dst_transaction";
    let message = match res.pointer("/blockchain/message") {
        Some(Value::Null) => return Ok(None),
        Some(m) if m.is_object() => m,
        _ => return Err(unreadable(what, "no blockchain.message in the answer")),
    };
    match message.get("dst_transaction") {
        None => Err(unreadable(what, "no dst_transaction field")),
        Some(Value::Null) => Ok(None),
        Some(tx) => parse_dst_transaction(tx).map(Some),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Shapes as shellnet returned them on 2026-10-12 for a `finalizeDeposit`
    /// (bridge tx `4b722bbe…`) and its voucher deploy: null nested under
    /// `out_messages`, linked when the message is queried by hash.
    #[test]
    fn unlinked_child_resolves_through_the_message_query() {
        let msg = "9aa9755e3e9f89560c482a5a2baca77e29aa456d13a5b49f1619ca3d83ca927a";
        let voucher_tx = "cc1acf80002f680f159fa993f27c6cb9c8759f69aaff76e6a72c1c97ef1a69e8";
        let parent = json!({ "blockchain": { "transaction": { "out_messages": [
            { "id": "ffff", "dst": ":0000000000000000000000000000000000000000000000000000000000000268",
              "msg_type_name": "ExtOut", "dst_transaction": null },
            { "id": msg, "dst": "0:ffd5c4e7770b73e67ad8a44c828c0d2ee2e642cbbff53096ffd0c68ed0f9a80e",
              "msg_type_name": "Internal", "dst_transaction": null },
        ] } } });
        let children = parse_internal_children(&parent);
        assert_eq!(children.len(), 1, "external out-messages are not children");
        assert_eq!(children[0].message_id, msg);
        assert!(children[0].outcome.is_none());

        let message = json!({ "blockchain": { "message": { "dst_transaction": {
            "id": voucher_tx, "aborted": false, "compute": { "exit_code": 0 } } } } });
        let outcome = parse_message_dst_transaction(&message).unwrap();
        assert_eq!(hex::encode(outcome.tx_hash), voucher_tx);
        assert!(outcome.is_success());

        let unexecuted = json!({ "blockchain": { "message": { "dst_transaction": null } } });
        assert_eq!(parse_message_dst_transaction(&unexecuted), None);
    }

    /// The events of a transaction are the destinations of its external
    /// outbound messages, of either form, in send order; internal messages
    /// are not events.
    #[test]
    fn the_events_of_a_transaction_are_its_external_messages() {
        let finalized = format!(":{:064x}", 619);
        let answer = json!({ "blockchain": { "transaction": { "out_messages": [
            { "dst": "0:01", "msg_type_name": "Internal" },
            { "dst": finalized, "msg_type_name": "ExtOut" },
            { "dst": ":02", "msg_type_name": "ExtOutV2" },
        ] } } });
        let want = vec![finalized.clone(), ":02".to_owned()];
        assert_eq!(parse_events(&answer), want);
        assert_eq!(parse_events_strict(&answer).unwrap(), want);
        let unindexed = json!({ "blockchain": { "transaction": null } });
        assert!(parse_events(&unindexed).is_empty());
        assert!(parse_events_strict(&unindexed).unwrap().is_empty());
    }

    /// What the strict reading cannot read is an error; the lenient one
    /// passes it over.
    #[test]
    fn the_strict_reading_refuses_events_it_cannot_read() {
        for unreadable in [
            json!({ "blockchain": {} }),
            json!({ "blockchain": { "transaction": {} } }),
            json!({ "blockchain": { "transaction": { "out_messages": [{ "dst": ":01" }] } } }),
            json!({ "blockchain": { "transaction": { "out_messages": [
                { "msg_type_name": "ExtOut", "dst": null },
            ] } } }),
        ] {
            assert!(parse_events_strict(&unreadable).is_err(), "{unreadable}");
            assert!(parse_events(&unreadable).is_empty(), "{unreadable}");
        }
    }

    #[test]
    fn the_strict_reading_refuses_a_transaction_it_cannot_read() {
        let voucher_tx = "cc".repeat(32);
        let answer = |dst_transaction: Value| {
            json!({ "blockchain": { "transaction": { "out_messages": [
                { "id": "ffff", "dst": "", "msg_type_name": "ExtOut", "dst_transaction": null },
                { "id": "m1", "dst": "0:01", "msg_type_name": "Internal",
                  "dst_transaction": dst_transaction },
            ] } } })
        };
        let read = parse_internal_children_strict(&answer(
            json!({ "id": voucher_tx, "aborted": true, "compute": { "exit_code": 51 } }),
        ))
        .unwrap();
        assert_eq!(read.len(), 1, "external out-messages are not children");
        assert_eq!(read[0].outcome.as_ref().unwrap().exit_code, Some(51));
        assert!(read[0].outcome.as_ref().unwrap().aborted);
        let read = parse_internal_children_strict(&answer(Value::Null)).unwrap();
        assert_eq!(read[0].outcome, None, "not executed yet");
        // The lenient reading takes a missing abort flag for `false`; the
        // strict one refuses it, and the rest it cannot read.
        let no_abort = json!({ "id": voucher_tx, "compute": { "exit_code": 0 } });
        assert!(
            !parse_internal_children(&answer(no_abort.clone()))[0]
                .outcome
                .as_ref()
                .unwrap()
                .aborted
        );
        for tx in [
            no_abort,
            json!({ "aborted": false }),
            json!({ "id": "cc", "aborted": false }),
            json!({ "id": voucher_tx, "aborted": false, "compute": { "exit_code": "0" } }),
        ] {
            assert!(
                parse_internal_children_strict(&answer(tx.clone())).is_err(),
                "{tx}"
            );
        }
        for broken in [
            json!({}),
            json!({ "blockchain": {} }),
            json!({ "blockchain": { "transaction": {} } }),
            json!({ "blockchain": { "transaction": { "out_messages": [
                { "id": "m1", "dst": "0:01", "dst_transaction": null } ] } } }),
            json!({ "blockchain": { "transaction": { "out_messages": [
                { "dst": "0:01", "msg_type_name": "Internal", "dst_transaction": null } ] } } }),
            json!({ "blockchain": { "transaction": { "out_messages": [
                { "id": "m1", "msg_type_name": "Internal", "dst_transaction": null } ] } } }),
            json!({ "blockchain": { "transaction": { "out_messages": [
                { "id": "m1", "dst": "0:01", "msg_type_name": "Internal" } ] } } }),
        ] {
            assert!(parse_internal_children_strict(&broken).is_err(), "{broken}");
        }
        // Not indexed yet: no children, as in the lenient reading.
        let unindexed = json!({ "blockchain": { "transaction": null } });
        assert!(parse_internal_children_strict(&unindexed)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn the_strict_reading_of_a_message_refuses_a_transaction_it_cannot_read() {
        let tx = |t: Value| json!({ "blockchain": { "message": { "dst_transaction": t } } });
        let read = parse_message_dst_transaction_strict(&tx(
            json!({ "id": "bb".repeat(32), "aborted": false, "compute": { "exit_code": 0 } }),
        ))
        .unwrap()
        .unwrap();
        assert!(read.is_success());
        assert_eq!(
            parse_message_dst_transaction_strict(&tx(Value::Null)).unwrap(),
            None
        );
        let unknown = json!({ "blockchain": { "message": null } });
        assert_eq!(
            parse_message_dst_transaction_strict(&unknown).unwrap(),
            None
        );
        assert!(
            parse_message_dst_transaction_strict(&tx(json!({ "id": "bb".repeat(32) }))).is_err()
        );
        assert!(
            parse_message_dst_transaction_strict(&json!({ "blockchain": { "message": {} } }))
                .is_err()
        );
        assert!(parse_message_dst_transaction_strict(&json!({})).is_err());
    }

    #[test]
    fn linked_dst_transaction_is_used_directly() {
        let parent = json!({ "blockchain": { "transaction": { "out_messages": [
            { "id": "m1", "dst": "0:01", "msg_type_name": "Internal",
              "dst_transaction": { "id": "bb".repeat(32), "aborted": true,
                                   "compute": { "exit_code": 51 } } },
        ] } } });
        let outcome = parse_internal_children(&parent)[0].outcome.clone().unwrap();
        assert_eq!(outcome.exit_code, Some(51));
        assert!(!outcome.is_success());
    }

    #[test]
    fn an_ext_out_page_reads_newest_first_and_names_the_older_page() {
        let res = json!({ "blockchain": { "account": { "messages": {
            "edges": [
                { "node": { "dst": ":01", "body": "b1", "created_at": 10 } },
                { "node": { "dst": ":02", "body": null, "created_at": 20 } },
            ],
            "pageInfo": { "hasPreviousPage": true, "startCursor": "c0" },
        } } } });
        let page = parse_ext_out_page(&res);
        assert_eq!(page.older.as_deref(), Some("c0"));
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.messages[0].dst, ":02");
        assert_eq!(page.messages[0].body, None);
        assert_eq!(page.messages[1].created_at, 10);
        let last = json!({ "blockchain": { "account": { "messages": {
            "edges": [], "pageInfo": { "hasPreviousPage": false, "startCursor": null },
        } } } });
        assert_eq!(parse_ext_out_page(&last), ExtOutPage::default());
        assert_eq!(parse_ext_out_page(&json!({})), ExtOutPage::default());
    }

    fn tx(id: u8, orig: &str, end: &str, aborted: bool) -> Value {
        json!({ "node": { "id": hex::encode([id; 32]), "aborted": aborted,
                          "orig_status_name": orig, "end_status_name": end } })
    }

    fn page(edges: Vec<Value>, older: Option<&str>) -> Value {
        json!({ "blockchain": { "account": { "transactions": {
            "edges": edges,
            "pageInfo": { "hasPreviousPage": older.is_some(), "startCursor": older.unwrap_or("c") },
        } } } })
    }

    async fn walk(pages: Vec<(Option<&str>, Value)>) -> (Option<TxHash>, usize) {
        let mut reads = 0;
        let found = last_deploy(|before| {
            let (expected, answer) = pages[reads].clone();
            reads += 1;
            assert_eq!(before.as_deref(), expected);
            async move { Ok(answer) }
        })
        .await
        .unwrap();
        (found, reads)
    }

    #[tokio::test]
    async fn a_deploy_behind_a_full_page_of_later_transactions_is_found() {
        let later = (0..50).map(|_| tx(9, "Active", "Active", true)).collect();
        let (found, reads) = walk(vec![
            (None, page(later, Some("c1"))),
            (
                Some("c1"),
                page(vec![tx(1, "Uninit", "Active", false)], None),
            ),
        ])
        .await;
        assert_eq!(found, Some([1; 32]));
        assert_eq!(reads, 2);
    }

    /// Cursors that come round again, A, B, A, end the walk with no deploy,
    /// as one given back unmoved does: the pages are not read forever.
    #[tokio::test]
    async fn a_cursor_that_comes_back_after_another_ends_the_walk() {
        let (found, reads) = walk(vec![
            (None, page(vec![], Some("a"))),
            (Some("a"), page(vec![], Some("b"))),
            (Some("b"), page(vec![], Some("a"))),
        ])
        .await;
        assert_eq!(found, None);
        assert_eq!(reads, 3);
    }

    /// A node that hands out a new cursor with every page, and no deploy, is
    /// read for [`MAX_DEPLOY_PAGES`] pages and no more: no deploy.
    #[tokio::test]
    async fn a_history_without_end_is_read_for_so_many_pages() {
        let mut reads = 0;
        let found = last_deploy(|_| {
            reads += 1;
            // Without the bound the walk would go on for ever: fail instead.
            assert!(reads <= MAX_DEPLOY_PAGES, "read past the bound");
            let cursor = format!("c{reads}");
            let answer = page(vec![], Some(cursor.as_str()));
            async move { Ok(answer) }
        })
        .await
        .unwrap();
        assert_eq!(found, None);
        assert_eq!(reads, MAX_DEPLOY_PAGES);
    }

    #[tokio::test]
    async fn the_newest_deploy_wins_and_older_pages_are_not_read() {
        let (found, reads) = walk(vec![(
            None,
            page(
                vec![
                    tx(1, "NonExist", "Active", false),
                    tx(2, "Active", "NonExist", false),
                    tx(3, "NonExist", "Active", false),
                    tx(4, "Active", "Active", false),
                ],
                Some("c1"),
            ),
        )])
        .await;
        assert_eq!(found, Some([3; 32]));
        assert_eq!(reads, 1);
    }

    #[tokio::test]
    async fn an_aborted_deploy_is_not_a_deploy_and_the_history_ends() {
        let (found, reads) = walk(vec![(
            None,
            page(vec![tx(1, "NonExist", "Active", true)], None),
        )])
        .await;
        assert_eq!(found, None);
        assert_eq!(reads, 1);
    }

    #[tokio::test]
    async fn a_cursor_that_does_not_move_ends_the_walk() {
        let (found, reads) = walk(vec![
            (None, page(vec![], Some("c1"))),
            (Some("c1"), page(vec![], Some("c1"))),
        ])
        .await;
        assert_eq!(found, None);
        assert_eq!(reads, 2);
    }

    #[tokio::test]
    async fn an_answer_without_the_account_finds_nothing() {
        let (found, reads) = walk(vec![(None, json!({ "blockchain": { "account": null } }))]).await;
        assert_eq!(found, None);
        assert_eq!(reads, 1);
    }
}
