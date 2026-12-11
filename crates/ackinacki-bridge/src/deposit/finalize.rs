//! Step 8: `finalizeDeposit`. Before every send — the first, a retry,
//! a resume — check whether someone already finalized it (the voucher is
//! deployed), whether the bridge's voucher code moved (then the stored
//! voucher address is stale and the credit is confirmed by events), and
//! whether the bridge is paused. A resend is safe on a bridge that
//! passed the version check: it cannot mint one deposit twice.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{anyhow, Context as _};
use deposit_receipt::DepositWitness;
use rand::Rng as _;
use serde_json::json;

use crate::{
    deposit::{
        an::{AccStatus, AccountInfo, AnRead, AnSend},
        credit::{by_voucher, finalized_event, Credit, Identity},
        identity::BRIDGE_ABI,
        refusals::{react, FinalizeSend, Reaction},
        retry::{base_delay, jittered, once, once_reported, until},
        store::{FinalizeInfo, OpRecord, OpStage, Store},
        ui::Ui,
    },
    errors::{CliError, CliResult, ExitCode, Stage},
};

/// What the checks before a send decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreSend {
    /// Send; with `via_events` the voucher code moved and the credit is
    /// confirmed by the bridge's events.
    Send {
        /// The stored voucher address is stale.
        via_events: bool,
    },
    /// The voucher at the stored address is deployed: someone finalized it.
    VoucherDeployed,
    /// The bridge emitted DepositFinalized for this deposit.
    FinalizedByEvents,
    /// The bridge is paused: wait.
    Paused,
}

/// The checks before every send, in their order: a finalized deposit —
/// by the voucher under the stored code, by the bridge's event once the
/// code moved — is never sent again, and never held by a pause.
pub fn pre_send(
    stored_code_hash: [u8; 32],
    bridge_code_hash: [u8; 32],
    voucher: Option<&AccountInfo>,
    event_seen: bool,
    paused: bool,
) -> PreSend {
    // Before the pause: a deposit finalized before the bridge was paused is
    // credited already, and waiting for the pause would only hide it.
    if event_seen {
        return PreSend::FinalizedByEvents;
    }
    let code_moved = stored_code_hash != bridge_code_hash;
    // An account that merely exists does not count: anyone can prefund the
    // deterministic voucher address, and that does not stop its deploy.
    if !code_moved && voucher.is_some_and(|v| v.status == AccStatus::Active) {
        return PreSend::VoucherDeployed;
    }
    if paused {
        return PreSend::Paused;
    }
    PreSend::Send {
        via_events: code_moved,
    }
}

/// Where the run goes after step 8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizeExit {
    /// Step 9; with `via_events` only the bridge's events can confirm it.
    ToCredit {
        /// The stored voucher address is stale.
        via_events: bool,
    },
    /// The bridge does not know the anchored block: back to step 6.
    BackToAnchor,
    /// Between two sends the voucher's history showed a refused confirmation
    /// that the operation has not recorded: the caller puts it on record,
    /// and the sends after it are counted.
    RefusedMeanwhile {
        /// The bridge transaction that refused.
        bridge_tx: String,
        /// The voucher's transactions the refusal was read with.
        voucher_txs: Vec<String>,
    },
    /// The external message is longer than one request can carry. Nothing
    /// was sent, and the record is as it was before the attempt.
    TooLarge {
        /// What is over which limit.
        reason: String,
    },
}

/// What step 8 needs to know about the deposit and the bridge.
#[derive(Debug, Clone)]
pub struct FinCtx {
    /// The Acki Nacki bridge account id.
    pub bridge: [u8; 32],
    /// The dapp the bridge lives in.
    pub bridge_dapp: [u8; 32],
    /// The voucher account id, computed with `stored_code_hash`.
    pub voucher: [u8; 32],
    /// `getDepositVoucherCodeHash()` as stored in the operation.
    pub stored_code_hash: [u8; 32],
    /// The deposit as the bridge's DepositFinalized names it.
    pub identity: Identity,
    /// The deposit block time, in seconds: no DepositFinalized for this
    /// deposit is older, so the event search stops there.
    pub not_before: u64,
    /// Step 8's deadline, set by the caller when it entered the step: the
    /// reads it makes before calling in count against it too.
    pub deadline: Option<tokio::time::Instant>,
    /// How often a paused bridge is looked at again.
    pub poll: Duration,
    /// The most sends the operation's record may count, set once the bridge
    /// refused this deposit's confirmation: every send after that counts,
    /// whatever the bridge answers. `None` before any refusal.
    pub send_limit: Option<u32>,
    /// The bridge transactions that refused this deposit's confirmation and
    /// are on record already: the look at the voucher's history between two
    /// sends passes over them.
    pub refused: Vec<String>,
    /// Whether a send of this operation got no answer and may still execute,
    /// kept by the caller across the steps of one run: set from the record
    /// when the run starts, and by this step when a send starts.
    pub doubt: Arc<AtomicBool>,
}

/// The run stops after a refused confirmation — the sends allowed after it
/// are spent, or the voucher was not seen gone in time — while one of this
/// operation's sends has no known outcome: it may have executed, so this is
/// exit 34 and never "nothing was paid".
pub(crate) fn refused_in_doubt(op: &str, stage: Stage) -> CliError {
    CliError::deposit(
        ExitCode::CreditUnconfirmed,
        stage,
        Some(op),
        format!(
            "the Acki Nacki bridge refused to pay this deposit when its voucher confirmed it, and \
             a finalizeDeposit of this operation has no known outcome: it may have executed. \
             Continue with --resume {op}"
        ),
    )
}

/// A send the bridge refused before accept ran nothing. With no earlier
/// send without an answer, every send so far is known to have ended without
/// a credit — but for the accepted ones whose outcome no run has seen, when
/// there are any (`unconfirmed`): those stay out of the count, and the
/// record's `accepted` goes on saying so.
fn settle(rec: &mut OpRecord, earlier_unanswered: bool, unconfirmed: bool) {
    if !earlier_unanswered {
        if let Some(f) = rec.finalize.as_mut() {
            let held = if unconfirmed {
                f.unconfirmed_sends()
            } else {
                0
            };
            f.settled_sends = f.sends.saturating_sub(held);
        }
    }
}

/// A refused confirmation in the voucher's history that the operation does
/// not have on record, for the caller to record: one bounded read, and a
/// read that fails finds nothing and is reported. A refusal on record
/// already is the index still showing it.
async fn refused_meanwhile(
    an: &dyn AnRead,
    cx: &FinCtx,
    deadline: Option<tokio::time::Instant>,
    ui: &dyn Ui,
    failures: &mut u32,
) -> Option<FinalizeExit> {
    let history = by_voucher(an, cx.voucher, cx.bridge, &cx.identity);
    let what = "reading the deposit voucher's history";
    match once_reported(ui, what, failures, deadline, history).await {
        Some(Credit::Refused {
            bridge_tx,
            voucher_txs,
            ..
        }) if !cx.refused.contains(&bridge_tx) => Some(FinalizeExit::RefusedMeanwhile {
            bridge_tx,
            voucher_txs,
        }),
        _ => None,
    }
}

/// Whether the sends allowed after a refused confirmation are spent.
fn spent(cx: &FinCtx, rec: &OpRecord) -> bool {
    cx.send_limit
        .is_some_and(|limit| rec.finalize.as_ref().is_some_and(|f| f.sends >= limit))
}

/// Puts on record what a verdict on a send settled, at once: the step may be
/// cut by its deadline at the next wait or read. A write that fails only
/// leaves the next run in doubt about sends that are in fact over.
fn note(store: &Store, rec: &mut OpRecord, ui: &dyn Ui) {
    if let Err(e) = store.write(rec) {
        ui.warn(&format!(
            "the operation record could not be updated ({e}); the next --resume will take the \
             last sends for sends that may have executed"
        ));
    }
}

/// The sends allowed after a refused confirmation are spent, and the deposit
/// is still unpaid: exit 38, resumable.
fn refused_again(op: &str) -> CliError {
    CliError::deposit(
        ExitCode::CreditRefused,
        Stage::Finalize,
        Some(op),
        format!(
            "the Acki Nacki bridge refused to pay this deposit when its voucher confirmed it and \
             released the voucher, and the finalizeDeposit sent again since did not get it paid: \
             the bridge refused those sends — it holds less NACKL locked for the chain than the \
             deposit (236), it is paused (231), or it no longer accepts the deposit's block (224) \
             — or refused the confirmation again. Nothing was paid and nothing is lost. Continue \
             with --resume {op} once the cause is gone: that sends finalizeDeposit again."
        ),
    )
}

/// The sends allowed after a refused confirmation are spent, and the
/// bridge's events could not be read: somebody else may have got the deposit
/// paid since, so this is exit 34 and never "nothing was paid".
fn spent_unread(op: &str) -> CliError {
    CliError::deposit(
        ExitCode::CreditUnconfirmed,
        Stage::Finalize,
        Some(op),
        format!(
            "the Acki Nacki bridge refused to pay this deposit when its voucher confirmed it, the \
             finalizeDeposit sent again since did not get it paid, and the bridge's events could \
             not be read after that: whether somebody has finalized the deposit since is not \
             known. Continue with --resume {op}"
        ),
    )
}

/// What the deadline leaves behind. With a send in flight, or one that
/// answered without a verdict, the finalize may have executed: exit 34.
/// Otherwise the bridge was paused or unreadable the whole time: exit 31.
fn out_of_time(op: &str, in_doubt: bool) -> CliError {
    if in_doubt {
        CliError::deposit(
            ExitCode::CreditUnconfirmed,
            Stage::Finalize,
            Some(op),
            format!(
                "finalizeDeposit was sent and the time ran out before its outcome was known; \
                 continue with --resume {op}"
            ),
        )
    } else {
        CliError::deposit(
            ExitCode::AnWaitTimeout,
            Stage::Finalize,
            Some(op),
            format!(
                "the Acki Nacki bridge stayed paused or could not be read in time; continue with \
                 --resume {op}"
            ),
        )
    }
}

/// Nothing left this process on this attempt. Exit 32 — unless the send
/// before it is still in doubt: that one may have executed, exit 34.
/// Either way the record says Finalizing, so --resume starts with the
/// checks before a send.
fn not_sent(op: &str, earlier_in_doubt: bool, what: String) -> CliError {
    if earlier_in_doubt {
        CliError::deposit(
            ExitCode::CreditUnconfirmed,
            Stage::Finalize,
            Some(op),
            format!(
                "{what}; an earlier finalizeDeposit of this operation has no known outcome and \
                 may have executed. Continue with --resume {op}"
            ),
        )
    } else {
        CliError::deposit(
            ExitCode::DepositProofFailed,
            Stage::Finalize,
            Some(op),
            format!(
                "{what}; nothing executed on Acki Nacki and the deposit is on the EVM bridge. \
                 Continue with --resume {op}"
            ),
        )
    }
}

/// `getDepositVoucherCodeHash()`. An answer that is not 32 bytes of hex
/// is a failed read, never a changed code.
async fn bridge_code_hash(an: &dyn AnRead, bridge: [u8; 32]) -> anyhow::Result<[u8; 32]> {
    let v = an
        .run_getter(bridge, BRIDGE_ABI, "getDepositVoucherCodeHash", json!({}))
        .await
        .context("could not read getDepositVoucherCodeHash")?;
    let mut h = [0u8; 32];
    v["value0"]
        .as_str()
        .and_then(|s| hex::decode_to_slice(s.trim_start_matches("0x"), &mut h).ok())
        .ok_or_else(|| anyhow!("getDepositVoucherCodeHash answered {v}"))?;
    Ok(h)
}

/// `isPaused()`. An answer that is not a boolean is a failed read.
async fn is_paused(an: &dyn AnRead, bridge: [u8; 32]) -> anyhow::Result<bool> {
    let v = an
        .run_getter(bridge, BRIDGE_ABI, "isPaused", json!({}))
        .await
        .context("could not read isPaused")?;
    v["value0"]
        .as_bool()
        .ok_or_else(|| anyhow!("isPaused answered {v}"))
}

/// Step 8. It ends with step 9 (`ToCredit`, the send accepted or the
/// deposit finalized already), with the anchor wait (`BackToAnchor`, 224),
/// or with a refused confirmation found in the voucher's history between two
/// sends, for the caller to record (`RefusedMeanwhile`), or with a message
/// longer than one request carries, nothing sent (`TooLarge`); or with an
/// error: exit 33 for a refusal, exit 32 for a message that never left, exit 38
/// once the sends allowed after a refused confirmation are spent and the
/// deposit is unpaid. A refusal of a send (33) is that send's verdict
/// alone. Exits 32 and 38 say that nothing ran or nothing was paid, so 34
/// takes their place while a send may have executed — one without an
/// answer (`cx.doubt`) or an accepted one of an earlier run whose outcome no
/// run has seen — and 38 also when the events that would show the deposit
/// paid cannot be read. The whole step — reads, pauses, sends — is under
/// `cx.deadline`: out of time is exit 34 in the same case, otherwise exit 31.
/// The record says Finalizing before every send, so --resume starts with the
/// voucher check either way.
#[allow(clippy::too_many_arguments)]
pub async fn finalize(
    an: &dyn AnRead,
    send: &dyn AnSend,
    store: &Store,
    rec: &mut OpRecord,
    cx: &FinCtx,
    witness: &DepositWitness,
    ui: &dyn Ui,
) -> CliResult<FinalizeExit> {
    let op = rec.op_id.clone();
    // The whole step is under the deadline: the reads, the pauses, the
    // backoff and the sends themselves. A send cut by it may still execute.
    let in_doubt: &AtomicBool = &cx.doubt;
    // The caller's flag is about sends without an answer. A send that was
    // accepted, and that no run saw credited or refused since, is not one of
    // them — and may be credited yet: nothing this step ends with may say
    // that nothing ran or nothing was paid.
    let unconfirmed = rec.finalize.as_ref().is_some_and(|f| f.accepted);
    let steps = attempts(an, send, store, rec, cx, witness, ui, in_doubt, unconfirmed);
    match cx.deadline {
        None => steps.await,
        Some(d) => match tokio::time::timeout_at(d, steps).await {
            Ok(r) => r,
            Err(_) => Err(out_of_time(
                &op,
                unconfirmed || in_doubt.load(Ordering::SeqCst),
            )),
        },
    }
}

/// The checks and sends of step 8, until one decides. `in_doubt` says
/// whether a send without an answer may have executed: the caller's flag,
/// set when a send starts and kept after an answer without a verdict. An
/// answer settles only its own send; an older one without an answer stays
/// in doubt. `unconfirmed` says that an accepted send of an earlier run has
/// no outcome on record: it counts as in doubt for every exit that would
/// say nothing ran or nothing was paid.
#[allow(clippy::too_many_arguments)]
async fn attempts(
    an: &dyn AnRead,
    send: &dyn AnSend,
    store: &Store,
    rec: &mut OpRecord,
    cx: &FinCtx,
    witness: &DepositWitness,
    ui: &dyn Ui,
    in_doubt: &AtomicBool,
    unconfirmed: bool,
) -> CliResult<FinalizeExit> {
    let op = rec.op_id.clone();
    let deadline = cx.deadline;
    let doubtful = || unconfirmed || in_doubt.load(Ordering::SeqCst);
    let timed_out = || out_of_time(&op, doubtful());
    let mut retries = 0u32;
    let mut warned = false;
    let mut history_failures = 0u32;
    loop {
        let bridge_code = until(
            ui,
            "reading the bridge's voucher code hash",
            deadline,
            || bridge_code_hash(an, cx.bridge),
        )
        .await
        .ok_or_else(timed_out)?;
        let moved = cx.stored_code_hash != bridge_code;
        // After a code change the stored voucher address is stale, and only
        // the bridge's DepositFinalized shows whether the deposit is finalized.
        // Read before every send, and first: a send whose outcome was unknown
        // may have executed, and the bridge refuses a second one with a code
        // this step would take for a refusal.
        let event_seen = if moved {
            until(
                ui,
                "reading the bridge's DepositFinalized events",
                deadline,
                || finalized_event(an, cx.bridge, &cx.identity, cx.not_before),
            )
            .await
            .ok_or_else(timed_out)?
            .is_some()
        } else {
            false
        };
        // The stored voucher address means something only under the stored code.
        let voucher = if moved {
            None
        } else {
            until(ui, "looking for the deposit voucher", deadline, || {
                an.account(cx.voucher)
            })
            .await
            .ok_or_else(timed_out)?
        };
        // A deposit finalized already is not held by the pause flag: it is not
        // read then, so a pause, or a getter that hangs, cannot keep the run
        // from step 9.
        let finalized = event_seen
            || voucher
                .as_ref()
                .is_some_and(|v| v.status == AccStatus::Active);
        // After the look for a deposit finalized already, and before the
        // pause flag is read or waited out: with the sends spent, neither
        // could bring anything but this same exit.
        if !finalized && spent(cx, rec) {
            // "Nothing was paid" needs the bridge's events too: the node can
            // go on showing no voucher after somebody else got the deposit
            // paid. With the code moved they were read above; otherwise one
            // bounded read, and a read that fails leaves it unknown.
            let event = if moved {
                Some(None)
            } else {
                once(
                    deadline,
                    finalized_event(an, cx.bridge, &cx.identity, cx.not_before),
                )
                .await
            };
            return match event {
                Some(Some(_)) => Ok(FinalizeExit::ToCredit {
                    via_events: true,
                }),
                Some(None) if doubtful() => Err(refused_in_doubt(&op, Stage::Finalize)),
                Some(None) => Err(refused_again(&op)),
                None => Err(spent_unread(&op)),
            };
        }
        let paused = !finalized
            && until(ui, "reading the bridge pause flag", deadline, || {
                is_paused(an, cx.bridge)
            })
            .await
            .ok_or_else(timed_out)?;
        let via_events = match pre_send(
            cx.stored_code_hash,
            bridge_code,
            voucher.as_ref(),
            event_seen,
            paused,
        ) {
            PreSend::VoucherDeployed => {
                return Ok(FinalizeExit::ToCredit {
                    via_events: false,
                })
            },
            PreSend::FinalizedByEvents => {
                return Ok(FinalizeExit::ToCredit {
                    via_events: true,
                })
            },
            PreSend::Paused => None,
            PreSend::Send {
                via_events,
            } => Some(via_events),
        };
        let Some(via_events) = via_events else {
            // The deadline around the whole step ends this wait.
            ui.status("the bridge is paused by its owner; deposits finalize once it is lifted");
            tokio::time::sleep(cx.poll).await;
            continue;
        };
        if via_events && !warned {
            warned = true;
            ui.warn(
                "the bridge's voucher code changed since this deposit was checked; the credit \
                 will be confirmed by the bridge's DepositFinalized event",
            );
        }
        // What the record says before this attempt, for a message that turns
        // out too long to send.
        let before = (rec.stage, rec.finalize.clone());
        if rec.stage != OpStage::Finalizing {
            rec.stage = OpStage::Finalizing;
            let voucher_account = hex::encode(cx.voucher);
            // What the record holds of this voucher stays: a refusal of
            // somebody else's finalization recorded before this operation
            // sent anything — the next run takes its send limit from it — and
            // the sends of a run that went back to the deposit's confirmation
            // after a 224, with their answers and the accepted ones whose
            // outcome no run has seen.
            let kept = rec
                .finalize
                .take()
                .filter(|f| f.voucher_account == voucher_account);
            rec.finalize = Some(kept.unwrap_or_else(|| FinalizeInfo {
                voucher_code_hash: hex::encode(cx.stored_code_hash),
                voucher_account,
                sends: 0,
                accepted: false,
                refused_txs: vec![],
                settled_sends: 0,
                accepted_txs: vec![],
                accepted_untraced: false,
            }));
        }
        if let Some(f) = rec.finalize.as_mut() {
            f.sends = f.sends.saturating_add(1);
        }
        // Nothing of this attempt has left yet: a record that cannot be
        // written is a local failure like a message that cannot be encoded.
        store.write(rec).map_err(|e| {
            not_sent(
                &op,
                doubtful(),
                format!("cannot record the finalize attempt: {e}"),
            )
        })?;
        let earlier = in_doubt.swap(true, Ordering::SeqCst);
        // What a refusal of this send before accept leaves in doubt.
        let unsettled = unconfirmed || earlier;
        let outcome = send.send_finalize(cx.bridge, cx.bridge_dapp, witness).await;
        match react(&outcome) {
            Reaction::ToCredit => {
                // Accepted: this send's outcome is known, and whether it is
                // credited is step 9's question. An earlier one stays in doubt.
                in_doubt.store(earlier, Ordering::SeqCst);
                if let (
                    Some(f),
                    FinalizeSend::Executed {
                        tx_id, ..
                    },
                ) = (rec.finalize.as_mut(), &outcome)
                {
                    f.accept(tx_id);
                }
                if let Err(e) = store.write(rec) {
                    let tx = match &outcome {
                        FinalizeSend::Executed {
                            tx_id, ..
                        } => tx_id.as_str(),
                        _ => "unknown",
                    };
                    ui.warn(&format!(
                        "finalizeDeposit was accepted in transaction {tx}, but the record could \
                         not be updated ({e}); a resume counts that send as one without an answer"
                    ));
                }
                return Ok(FinalizeExit::ToCredit {
                    via_events,
                });
            },
            // The bridge answered: this send ran nothing. That settles only
            // this send; an earlier one may still be unindexed.
            Reaction::BackToAnchor => {
                in_doubt.store(earlier, Ordering::SeqCst);
                settle(rec, earlier, unconfirmed);
                note(store, rec, ui);
                // With the sends spent no anchor brings another send: the
                // look for a deposit finalized already, then the exit.
                if spent(cx, rec) {
                    continue;
                }
                return Ok(FinalizeExit::BackToAnchor);
            },
            wait @ (Reaction::WaitCapacity | Reaction::WaitLock | Reaction::WaitPaused) => {
                in_doubt.store(earlier, Ordering::SeqCst);
                settle(rec, earlier, unconfirmed);
                note(store, rec, ui);
                // A confirmation refused meanwhile is the caller's to record:
                // the relayer's gives this wait the end it does not have
                // before any refusal is on record, and the one an accepted
                // send of this operation led to settles that send.
                if let Some(exit) =
                    refused_meanwhile(an, cx, deadline, ui, &mut history_failures).await
                {
                    return Ok(exit);
                }
                // With the sends spent there is nothing to wait for: the
                // look for a deposit finalized already, then the exit.
                if !spent(cx, rec) {
                    ui.status(match wait {
                        Reaction::WaitCapacity => {
                            "the source chain's TVL cap is reached; waiting for withdrawals before \
                             retrying"
                        },
                        Reaction::WaitLock => {
                            "the bridge holds less NACKL locked for this chain than the deposit; \
                             waiting for NACKL withdrawals to lock more before retrying"
                        },
                        _ => {
                            "the bridge is paused by its owner; deposits finalize once it is lifted"
                        },
                    });
                    tokio::time::sleep(cx.poll).await;
                }
            },
            Reaction::Refused {
                code,
                hint,
            } => {
                in_doubt.store(earlier, Ordering::SeqCst);
                settle(rec, earlier, unconfirmed);
                note(store, rec, ui);
                return Err(CliError::deposit(
                    ExitCode::FinalizeRefused,
                    Stage::Finalize,
                    Some(&op),
                    format!("finalizeDeposit refused with exit code {code}: {hint}"),
                ));
            },
            // Never retried: sending the same message again fails the same way.
            Reaction::NotSent {
                message,
            } => {
                in_doubt.store(earlier, Ordering::SeqCst);
                settle(rec, earlier, unconfirmed);
                note(store, rec, ui);
                return Err(not_sent(
                    &op,
                    unsettled,
                    format!("finalizeDeposit could not be sent: {message}"),
                ));
            },
            // Nothing left the process and the same deposit never gets
            // shorter: take back the record of this attempt, so that it does
            // not claim a send, and let the caller close the operation.
            Reaction::TooLarge {
                reason,
            } => {
                in_doubt.store(earlier, Ordering::SeqCst);
                rec.stage = before.0;
                rec.finalize = before.1;
                store.write(rec).map_err(|e| {
                    not_sent(
                        &op,
                        earlier,
                        format!("cannot take back the record of the finalize attempt: {e}"),
                    )
                })?;
                return Ok(FinalizeExit::TooLarge {
                    reason,
                });
            },
            // No verdict: it may have executed, so it stays in doubt.
            Reaction::Retry => {
                // It may have executed and been refused when its voucher
                // confirmed it, or somebody else's finalization was: the
                // caller records the refusal, and the sends after it are
                // counted. Without that a step with no deadline could send
                // for good.
                if let Some(exit) =
                    refused_meanwhile(an, cx, deadline, ui, &mut history_failures).await
                {
                    return Ok(exit);
                }
                ui.retry(
                    "sending finalizeDeposit",
                    retries + 1,
                    &format!("{outcome:?}"),
                );
                let unit: f64 = rand::thread_rng().gen_range(-1.0..=1.0);
                tokio::time::sleep(jittered(base_delay(retries), unit)).await;
                retries = retries.saturating_add(1);
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deposit::an::{AccStatus, AccountInfo};

    const H: [u8; 32] = [0xbd; 32];

    /// The arguments every send of these tests carries.
    fn witness() -> DepositWitness {
        crate::deposit::testkit::fake_witness(
            11_155_111,
            &crate::deposit::testkit::header(100, 1),
            0,
        )
    }

    #[test]
    fn a_deployed_voucher_means_do_not_send() {
        let v = AccountInfo {
            status: AccStatus::Active,
            dapp_id: Some([0; 32]),
            ecc3: 0,
            ecc: vec![(3, 0)],
        };
        assert_eq!(
            pre_send(H, H, Some(&v), false, false),
            PreSend::VoucherDeployed
        );
    }

    #[test]
    fn a_prefunded_uninit_voucher_address_does_not_stop_the_send() {
        let v = AccountInfo {
            status: AccStatus::Uninit,
            dapp_id: None,
            ecc3: 0,
            ecc: vec![(3, 0)],
        };
        assert_eq!(pre_send(H, H, Some(&v), false, false), PreSend::Send {
            via_events: false
        });
    }

    #[test]
    fn a_changed_voucher_code_sends_and_confirms_by_events() {
        let v = AccountInfo {
            status: AccStatus::Active,
            dapp_id: Some([0; 32]),
            ecc3: 0,
            ecc: vec![(3, 0)],
        };
        assert_eq!(
            pre_send(H, [1; 32], Some(&v), false, false),
            PreSend::Send {
                via_events: true
            }
        );
    }

    #[test]
    fn a_changed_code_with_the_deposit_in_the_events_neither_sends_nor_waits() {
        // Finalized through the new voucher code; a pause after that must not
        // hold a deposit that is already credited.
        assert_eq!(
            pre_send(H, [1; 32], None, true, true),
            PreSend::FinalizedByEvents
        );
        assert_eq!(
            pre_send(H, [1; 32], None, true, false),
            PreSend::FinalizedByEvents
        );
    }

    #[test]
    fn a_paused_bridge_waits() {
        assert_eq!(pre_send(H, H, None, false, true), PreSend::Paused);
    }

    #[tokio::test(start_paused = true)]
    async fn the_record_says_finalizing_before_the_first_send() {
        use crate::deposit::{refusals::FinalizeSend, store::*, testkit::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = OpRecord::new(
            Store::new_op_id(),
            OpParams {
                chain_id: 1,
                bridge: Default::default(),
                to: "x".into(),
                amount_units: 1,
                token: alloy_primitives::Address::repeat_byte(0x7c),
                an_bridge: "1a".repeat(32),
                an_network: "https://shellnet.ackinacki.org:443".into(),
            },
            hex::encode(H),
        );
        rec.stage = OpStage::Proved;
        rec.tx = Some(TxClaim {
            tx_hash: Default::default(),
            tx_nonce: 0,
        });
        rec.deposit = Some(DepositInfo {
            deposit_id: Default::default(),
            block_number: 1,
            block_hash: Default::default(),
            block_log_index: 0,
            receipt_log_index: 0,
            voucher_account: hex::encode([0xee; 32]),
        });
        store.write(&mut rec).unwrap();
        let an = FakeAn::default();
        an.getter([0x1a; 32], "getDepositVoucherCodeHash", vec![
            serde_json::json!({"value0": format!("0x{}", hex::encode(H))}),
        ]);
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": false}),
        ]);
        an.sends.lock().unwrap().extend([
            FinalizeSend::Rejected {
                exit_code: Some(231),
                message: "paused".into(),
            },
            FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: false,
                exit_code: Some(0),
            },
        ]);
        let cx = FinCtx {
            bridge: [0x1a; 32],
            bridge_dapp: [0; 32],
            voucher: [0xee; 32],
            stored_code_hash: H,
            identity: ident(),
            not_before: 0,
            deadline: None,
            poll: std::time::Duration::from_secs(30),
            send_limit: None,
            refused: vec![],
            doubt: Arc::new(AtomicBool::new(false)),
        };
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::ToCredit {
            via_events: false
        });
        assert_eq!(store.load(&rec.op_id).unwrap().stage, OpStage::Finalizing);
        assert_eq!(*an.sent.lock().unwrap(), 2);
    }

    fn ident() -> crate::deposit::credit::Identity {
        crate::deposit::credit::Identity {
            deposit_id: alloy_primitives::U256::from(5),
            contract: alloy_primitives::U256::from(0xcdfdu64),
            chain_id: 1,
            amount: 1,
            token_id: 3,
            account: [0xa3; 32],
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_resend_after_an_unknown_outcome_looks_at_the_events_first_when_the_code_moved() {
        // The first send answers without a verdict but executed; with the
        // voucher code changed, only the bridge's event shows it. A second
        // send would be refused by the bridge as a duplicate. The pause
        // getter hangs after its first answer: the event must not wait for it.
        use crate::deposit::{credit::DEPOSIT_FINALIZED_DST, refusals::FinalizeSend, testkit::*};
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let an = FakeAn::default();
        an.getter([0x1a; 32], "getDepositVoucherCodeHash", vec![
            serde_json::json!({"value0": format!("0x{}", "11".repeat(32))}),
        ]);
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": false}),
        ]);
        an.sends.lock().unwrap().push_back(FinalizeSend::Unknown {
            message: "timeout".into(),
        });
        let i = ident();
        an.bodies.lock().unwrap().insert("B-ev".into(), ("DepositFinalized".into(), serde_json::json!({
            "depositId": i.deposit_id.to_string(), "contractAddr": i.contract.to_string(), "dappId": "0",
            "chainId": i.chain_id.to_string(), "amount": i.amount.to_string(), "anAccount": format!("0x{}", hex::encode(i.account)),
        })));
        an.on_send_ext_out.lock().unwrap().push((
            [0x1a; 32],
            msg(
                "ev",
                "ExtOut",
                &format!("0:{}", hex::encode([0x1a; 32])),
                DEPOSIT_FINALIZED_DST,
                Some("B-ev"),
            ),
        ));
        an.hang_getter_after
            .lock()
            .unwrap()
            .insert("isPaused".into(), 1);
        let cx = FinCtx {
            bridge: [0x1a; 32],
            bridge_dapp: [0; 32],
            voucher: [0xee; 32],
            stored_code_hash: H,
            identity: i,
            not_before: 0,
            deadline: Some(tokio::time::Instant::now() + std::time::Duration::from_secs(600)),
            poll: std::time::Duration::from_secs(30),
            send_limit: None,
            refused: vec![],
            doubt: Arc::new(AtomicBool::new(false)),
        };
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let t0 = tokio::time::Instant::now();
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::ToCredit {
            via_events: true
        });
        assert_eq!(*an.sent.lock().unwrap(), 1, "no second send");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(60),
            "{:?}",
            t0.elapsed()
        );
    }

    fn proved(store: &crate::deposit::store::Store) -> crate::deposit::store::OpRecord {
        use crate::deposit::store::*;
        let mut rec = OpRecord::new(
            Store::new_op_id(),
            OpParams {
                chain_id: 1,
                bridge: Default::default(),
                to: "x".into(),
                amount_units: 1,
                token: alloy_primitives::Address::repeat_byte(0x7c),
                an_bridge: "1a".repeat(32),
                an_network: "https://shellnet.ackinacki.org:443".into(),
            },
            hex::encode(H),
        );
        rec.stage = OpStage::Proved;
        rec.tx = Some(TxClaim {
            tx_hash: Default::default(),
            tx_nonce: 0,
        });
        rec.deposit = Some(DepositInfo {
            deposit_id: Default::default(),
            block_number: 1,
            block_hash: Default::default(),
            block_log_index: 0,
            receipt_log_index: 0,
            voucher_account: hex::encode([0xee; 32]),
        });
        store.write(&mut rec).unwrap();
        rec
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_does_not_outlive_the_anchor_timeout() {
        use crate::deposit::{store::*, testkit::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let an = FakeAn::default();
        an.getter([0x1a; 32], "getDepositVoucherCodeHash", vec![
            serde_json::json!({"value0": format!("0x{}", hex::encode(H))}),
        ]);
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": true}),
        ]);
        let cx = FinCtx {
            bridge: [0x1a; 32],
            bridge_dapp: [0; 32],
            voucher: [0xee; 32],
            stored_code_hash: H,
            identity: ident(),
            not_before: 0,
            deadline: Some(tokio::time::Instant::now() + std::time::Duration::from_secs(1)),
            poll: std::time::Duration::from_secs(30),
            send_limit: None,
            refused: vec![],
            doubt: Arc::new(AtomicBool::new(false)),
        };
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let t0 = tokio::time::Instant::now();
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), crate::errors::ExitCode::AnWaitTimeout);
        assert_eq!(
            t0.elapsed(),
            std::time::Duration::from_secs(1),
            "not after a whole poll"
        );
        assert_eq!(*an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_is_on_disk_before_the_credit_step() {
        use crate::deposit::{refusals::FinalizeSend, store::*, testkit::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let an = FakeAn::default();
        an.getter([0x1a; 32], "getDepositVoucherCodeHash", vec![
            serde_json::json!({"value0": format!("0x{}", hex::encode(H))}),
        ]);
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": false}),
        ]);
        an.sends.lock().unwrap().push_back(FinalizeSend::Executed {
            tx_id: "t".into(),
            aborted: false,
            exit_code: Some(0),
        });
        let cx = FinCtx {
            bridge: [0x1a; 32],
            bridge_dapp: [0; 32],
            voucher: [0xee; 32],
            stored_code_hash: H,
            identity: ident(),
            not_before: 0,
            deadline: Some(tokio::time::Instant::now() + std::time::Duration::from_secs(60)),
            poll: std::time::Duration::from_secs(1),
            send_limit: None,
            refused: vec![],
            doubt: Arc::new(AtomicBool::new(false)),
        };
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let exit = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert!(matches!(exit, FinalizeExit::ToCredit { .. }));
        let back = store.load(&rec.op_id).unwrap();
        assert_eq!(back.stage, OpStage::Finalizing);
        let f = back.finalize.unwrap();
        assert!(f.accepted, "a resume must still say sent");
        assert_eq!(f.accepted_txs, ["t"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_cut_by_the_deadline_is_exit_34_and_resumable() {
        use crate::deposit::{refusals::FinalizeSend, store::*, testkit::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let an = FakeAn::default();
        an.getter([0x1a; 32], "getDepositVoucherCodeHash", vec![
            serde_json::json!({"value0": format!("0x{}", hex::encode(H))}),
        ]);
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": false}),
        ]);
        an.sends.lock().unwrap().push_back(FinalizeSend::Executed {
            tx_id: "t".into(),
            aborted: false,
            exit_code: Some(0),
        });
        *an.send_delay.lock().unwrap() = std::time::Duration::from_secs(10);
        let cx = FinCtx {
            bridge: [0x1a; 32],
            bridge_dapp: [0; 32],
            voucher: [0xee; 32],
            stored_code_hash: H,
            identity: ident(),
            not_before: 0,
            deadline: Some(tokio::time::Instant::now() + std::time::Duration::from_secs(1)),
            poll: std::time::Duration::from_secs(30),
            send_limit: None,
            refused: vec![],
            doubt: Arc::new(AtomicBool::new(false)),
        };
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let t0 = tokio::time::Instant::now();
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::CreditUnconfirmed,
            "the send may have executed: {e}"
        );
        assert!(e.to_string().contains("--resume"), "{e}");
        assert_eq!(t0.elapsed(), std::time::Duration::from_secs(1));
        let back = store.load(&rec.op_id).unwrap();
        assert_eq!(
            back.stage,
            OpStage::Finalizing,
            "a resume starts with the voucher check"
        );
        assert_eq!(back.finalize.unwrap().sends, 1);
    }

    /// A fake bridge with the stored voucher code, not paused, answering
    /// `sends` in order, and a step context with `deadline_s` left: a
    /// regression that retries forever fails instead of spinning.
    fn plain(
        sends: impl IntoIterator<Item = crate::deposit::refusals::FinalizeSend>,
        deadline_s: u64,
    ) -> (crate::deposit::testkit::FakeAn, FinCtx) {
        let an = crate::deposit::testkit::FakeAn::default();
        an.getter([0x1a; 32], "getDepositVoucherCodeHash", vec![
            serde_json::json!({"value0": format!("0x{}", hex::encode(H))}),
        ]);
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": false}),
        ]);
        an.sends.lock().unwrap().extend(sends);
        let cx = FinCtx {
            bridge: [0x1a; 32],
            bridge_dapp: [0; 32],
            voucher: [0xee; 32],
            stored_code_hash: H,
            identity: ident(),
            not_before: 0,
            deadline: Some(
                tokio::time::Instant::now() + std::time::Duration::from_secs(deadline_s),
            ),
            poll: std::time::Duration::from_secs(30),
            send_limit: None,
            refused: vec![],
            doubt: Arc::new(AtomicBool::new(false)),
        };
        (an, cx)
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_that_never_left_ends_the_step_with_exit_32() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [FinalizeSend::NotSent {
                message: "encode finalizeDeposit: bad header bytes".into(),
            }],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let t0 = tokio::time::Instant::now();
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::DepositProofFailed,
            "{e}"
        );
        assert!(
            e.to_string()
                .contains("encode finalizeDeposit: bad header bytes"),
            "{e}"
        );
        assert!(e.to_string().contains("--resume"), "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 1, "never retried");
        assert_eq!(
            t0.elapsed(),
            std::time::Duration::ZERO,
            "no backoff before giving up"
        );
        assert_eq!(
            store.load(&rec.op_id).unwrap().stage,
            OpStage::Finalizing,
            "a resume starts with the checks"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_that_never_left_after_a_send_in_doubt_is_exit_34() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [
                FinalizeSend::Unknown {
                    message: "timeout".into(),
                },
                FinalizeSend::NotSent {
                    message: "encode finalizeDeposit: bad header bytes".into(),
                },
            ],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::CreditUnconfirmed,
            "the first send may have executed: {e}"
        );
        assert!(
            e.to_string()
                .contains("encode finalizeDeposit: bad header bytes"),
            "{e}"
        );
        assert!(e.to_string().contains("--resume"), "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_later_refusal_does_not_settle_an_earlier_unknown_send() {
        // An absent indexed voucher does not establish that the first send failed.
        // A later pause refusal settles only that later send.
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [
                FinalizeSend::Unknown {
                    message: "timeout".into(),
                },
                FinalizeSend::Rejected {
                    exit_code: Some(231),
                    message: "paused".into(),
                },
                FinalizeSend::NotSent {
                    message: "encode finalizeDeposit: bad header bytes".into(),
                },
            ],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::CreditUnconfirmed,
            "{e}"
        );
        assert!(
            e.to_string()
                .contains("encode finalizeDeposit: bad header bytes"),
            "{e}"
        );
        assert!(
            !e.to_string().contains("nothing executed on Acki Nacki"),
            "{e}"
        );
        assert!(!e.to_string().contains("nothing reached"), "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_after_a_send_in_doubt_and_a_refusal_is_exit_34() {
        // The later pause refusal does not resolve the earlier unindexed send.
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [
                FinalizeSend::Unknown {
                    message: "timeout".into(),
                },
                FinalizeSend::Rejected {
                    exit_code: Some(231),
                    message: "paused".into(),
                },
            ],
            20,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let t0 = tokio::time::Instant::now();
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::CreditUnconfirmed,
            "{e}"
        );
        assert_eq!(t0.elapsed(), std::time::Duration::from_secs(20));
        assert_eq!(*an.sent.lock().unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_after_a_refusal_before_accept_is_exit_31() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [FinalizeSend::Rejected {
                exit_code: Some(231),
                message: "paused".into(),
            }],
            10,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let t0 = tokio::time::Instant::now();
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::AnWaitTimeout,
            "nothing executed: {e}"
        );
        assert!(e.to_string().contains("--resume"), "{e}");
        assert_eq!(t0.elapsed(), std::time::Duration::from_secs(10));
        assert_eq!(*an.sent.lock().unwrap(), 1);
        assert!(
            ui.statuses().iter().any(|s| s.contains("paused")),
            "{:?}",
            ui.statuses()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_block_goes_back_to_the_anchor() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: true,
                exit_code: Some(224),
            }],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::BackToAnchor);
        assert_eq!(*an.sent.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejected_receipt_proof_is_exit_33_and_not_sent_again() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: true,
                exit_code: Some(302),
            }],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::FinalizeRefused,
            "{e}"
        );
        assert!(e.to_string().contains("302"), "{e}");
        assert!(e.to_string().contains("receiptsRoot"), "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 1, "a refusal is not retried");
    }

    #[tokio::test(start_paused = true)]
    async fn a_deployed_voucher_skips_the_send_and_the_pause() {
        // Someone finalized it already: nothing is sent, and a pause flag that
        // cannot be read does not hold the run.
        use crate::deposit::{an::*, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain([], 600);
        an.accounts.lock().unwrap().insert([0xee; 32], AccountInfo {
            status: AccStatus::Active,
            dapp_id: Some([0; 32]),
            ecc3: 0,
            ecc: vec![(3, 0)],
        });
        an.failing_getters.lock().unwrap().insert("isPaused".into());
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::ToCredit {
            via_events: false
        });
        assert_eq!(*an.sent.lock().unwrap(), 0);
        assert_eq!(
            store.load(&rec.op_id).unwrap().stage,
            OpStage::Proved,
            "nothing was sent"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_prefunded_uninit_voucher_address_is_still_sent_to() {
        use crate::deposit::{an::*, refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: false,
                exit_code: Some(0),
            }],
            600,
        );
        an.accounts.lock().unwrap().insert([0xee; 32], AccountInfo {
            status: AccStatus::Uninit,
            dapp_id: None,
            ecc3: 0,
            ecc: vec![(3, 0)],
        });
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::ToCredit {
            via_events: false
        });
        assert_eq!(*an.sent.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_list_that_cannot_be_read_is_not_no_event() {
        // With the voucher code moved, only the events show a finalized
        // deposit; a failed read of them must not let a send through.
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: false,
                exit_code: Some(0),
            }],
            120,
        );
        an.getter([0x1a; 32], "getDepositVoucherCodeHash", vec![
            serde_json::json!({"value0": format!("0x{}", "11".repeat(32))}),
        ]);
        an.fail_ext_messages
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), crate::errors::ExitCode::AnWaitTimeout, "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 0);
        assert!(
            ui.events()
                .iter()
                .any(|ev| matches!(ev, crate::deposit::ui::UiEvent::Retry(..))),
            "every failed read is reported"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_voucher_code_hash_is_not_a_moved_code() {
        // A malformed answer is a failed read: retried, never taken for a
        // changed code (which would switch the confirmation path).
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: false,
                exit_code: Some(0),
            }],
            600,
        );
        an.getter([0x1a; 32], "getDepositVoucherCodeHash", vec![
            serde_json::json!({"value0": "0xbd"}),
            serde_json::json!({"value0": format!("0x{}", hex::encode(H))}),
        ]);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::ToCredit {
            via_events: false
        });
        assert_eq!(*an.sent.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_that_cannot_be_written_stops_before_the_send() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        std::fs::remove_dir_all(d.path()).unwrap();
        let (an, cx) = plain(
            [FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: false,
                exit_code: Some(0),
            }],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::DepositProofFailed,
            "nothing was sent: {e}"
        );
        assert!(e.to_string().contains("--resume"), "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_that_cannot_be_written_after_an_unconfirmed_send_is_exit_34() {
        use crate::deposit::store::*;
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = finalizing(&store);
        std::fs::remove_dir_all(d.path()).unwrap();
        let (an, cx) = plain([], 600);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        // Nothing of this attempt left, but the accepted send may yet be paid.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reads_that_fail_until_the_deadline_after_an_unconfirmed_send_are_exit_34() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let mut rec = finalizing(&store);
        let (an, cx) = plain([], 10);
        an.failing_getters
            .lock()
            .unwrap()
            .insert("getDepositVoucherCodeHash".into());
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_sends_of_another_voucher_are_not_carried_over() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        rec.finalize = Some(FinalizeInfo {
            voucher_code_hash: hex::encode(H),
            voucher_account: hex::encode([0x77; 32]),
            sends: 2,
            accepted: false,
            refused_txs: vec!["elsewhere".into()],
            settled_sends: 2,
            accepted_txs: vec![],
            accepted_untraced: false,
        });
        store.write(&mut rec).unwrap();
        let (an, cx) = plain(
            [FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: false,
                exit_code: Some(0),
            }],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        let f = store.load(&rec.op_id).unwrap().finalize.unwrap();
        assert_eq!(f.voucher_account, hex::encode([0xee; 32]));
        assert_eq!((f.sends, f.settled_sends), (1, 0));
        assert!(f.refused_txs.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_sends_of_a_record_sent_back_before_step_8_are_kept() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        // A 224 and a way back to the deposit's confirmation left the record
        // at Proved, with the sends of the earlier step 8 on it.
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        rec.finalize = Some(FinalizeInfo {
            voucher_code_hash: hex::encode(H),
            voucher_account: hex::encode([0xee; 32]),
            sends: 2,
            accepted: true,
            refused_txs: vec!["btx".into()],
            settled_sends: 1,
            accepted_txs: vec!["tx1".into()],
            accepted_untraced: false,
        });
        store.write(&mut rec).unwrap();
        let (an, mut cx) = plain(
            [FinalizeSend::Rejected {
                exit_code: Some(236),
                message: "the lock is short".into(),
            }],
            10,
        );
        cx.send_limit = Some(3);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        // The accepted send is still unaccounted for: never "nothing was paid".
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        let f = store.load(&rec.op_id).unwrap().finalize.unwrap();
        assert_eq!((f.sends, f.settled_sends), (3, 2));
        assert_eq!(f.accepted_txs, ["tx1"]);
        assert_eq!(f.refused_txs, ["btx"]);
    }

    /// A record a previous run left in `Finalizing`: a send of that run may
    /// have gone out and executed.
    fn finalizing(store: &crate::deposit::store::Store) -> crate::deposit::store::OpRecord {
        use crate::deposit::store::*;
        let mut rec = proved(store);
        rec.stage = OpStage::Finalizing;
        rec.finalize = Some(FinalizeInfo {
            voucher_code_hash: hex::encode(H),
            voucher_account: hex::encode([0xee; 32]),
            sends: 1,
            accepted: true,
            refused_txs: vec![],
            settled_sends: 0,
            accepted_txs: vec![],
            accepted_untraced: false,
        });
        store.write(&mut rec).unwrap();
        rec
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_step_held_by_a_pause_is_exit_34() {
        // The previous run's send may have executed and not be visible yet;
        // this run sends nothing before its deadline.
        use crate::deposit::store::*;
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = finalizing(&store);
        let (an, cx) = plain([], 10);
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": true}),
        ]);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::CreditUnconfirmed,
            "{e}"
        );
        assert!(e.to_string().contains("--resume"), "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_step_whose_message_never_left_is_exit_34() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = finalizing(&store);
        let (an, cx) = plain(
            [FinalizeSend::NotSent {
                message: "encode finalizeDeposit: bad header bytes".into(),
            }],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::CreditUnconfirmed,
            "{e}"
        );
        assert!(
            e.to_string()
                .contains("encode finalizeDeposit: bad header bytes"),
            "{e}"
        );
        assert_eq!(*an.sent.lock().unwrap(), 1);
        assert_eq!(store.load(&rec.op_id).unwrap().finalize.unwrap().sends, 2);
    }

    /// A record whose sends after a refused confirmation are spent, every
    /// one of them settled, and the step's context for it: no deadline, as
    /// with `--anchor-timeout-s 0`.
    fn at_the_limit(
        store: &crate::deposit::store::Store,
    ) -> (
        crate::deposit::store::OpRecord,
        crate::deposit::testkit::FakeAn,
        FinCtx,
    ) {
        let mut rec = finalizing(store);
        if let Some(f) = rec.finalize.as_mut() {
            f.sends = 3;
            f.accepted = false;
            f.refused_txs = vec!["r".into()];
            f.settled_sends = 3;
        }
        store.write(&mut rec).unwrap();
        let (an, mut cx) = plain([], 600);
        cx.deadline = None;
        cx.send_limit = Some(3);
        cx.doubt = Arc::new(AtomicBool::new(false));
        (rec, an, cx)
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_is_not_waited_out_once_the_sends_after_a_refusal_are_spent() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let (mut rec, an, cx) = at_the_limit(&store);
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": true}),
        ]);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let proof = witness();
        let step = finalize(&an, &an, &store, &mut rec, &cx, &proof, &ui);
        let e = tokio::time::timeout(Duration::from_secs(86_400), step)
            .await
            .expect("the step ends without a deadline")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_finalized_already_is_seen_before_the_spent_sends() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let (mut rec, an, cx) = at_the_limit(&store);
        an.accounts.lock().unwrap().insert([0xee; 32], AccountInfo {
            status: AccStatus::Active,
            dapp_id: Some([0; 32]),
            ecc3: 0,
            ecc: vec![(3, 0)],
        });
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::ToCredit {
            via_events: false
        });
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_no_run_saw_the_outcome_of_keeps_the_spent_sends_in_doubt() {
        // The caller's flag says no send went without an answer; the record
        // says the last one was accepted and nobody saw it credited or
        // refused. It may be paid yet.
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let mut rec = finalizing(&store);
        let (an, mut cx) = plain([], 600);
        cx.send_limit = Some(1);
        cx.doubt = Arc::new(AtomicBool::new(false));
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_recorded_before_the_first_send_stays_on_record() {
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        // Somebody else's finalization was refused before this operation
        // sent anything.
        rec.finalize = Some(FinalizeInfo {
            voucher_code_hash: hex::encode(H),
            voucher_account: hex::encode([0xee; 32]),
            sends: 0,
            accepted: false,
            refused_txs: vec!["r".into()],
            settled_sends: 0,
            accepted_txs: vec![],
            accepted_untraced: false,
        });
        store.write(&mut rec).unwrap();
        let (an, cx) = plain(
            [FinalizeSend::Executed {
                tx_id: "t".into(),
                aborted: false,
                exit_code: Some(0),
            }],
            600,
        );
        let ui = crate::deposit::ui::RecordingUi::new(true);
        finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        let f = store.load(&rec.op_id).unwrap().finalize.unwrap();
        assert_eq!((f.sends, f.refused_txs), (1, vec!["r".to_owned()]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_in_doubt_stays_in_doubt_while_the_bridge_is_paused() {
        // The pause is seen by the checks before the next send, not by a
        // refusal of it: the first send still has no verdict.
        use crate::deposit::{refusals::FinalizeSend, store::*};
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, cx) = plain(
            [FinalizeSend::Unknown {
                message: "timeout".into(),
            }],
            60,
        );
        an.getter([0x1a; 32], "isPaused", vec![
            serde_json::json!({"value0": false}),
            serde_json::json!({"value0": true}),
        ]);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            crate::errors::ExitCode::CreditUnconfirmed,
            "{e}"
        );
        assert_eq!(*an.sent.lock().unwrap(), 1);
        assert!(
            ui.statuses().iter().any(|s| s.contains("paused")),
            "{:?}",
            ui.statuses()
        );
    }
    /// The record on disk after a step that sent once and got `answer`, with
    /// no send in doubt before it, and what the caller's flag says then.
    async fn after_one_send(
        answer: crate::deposit::refusals::FinalizeSend,
        doubt_before: bool,
    ) -> (crate::deposit::store::FinalizeInfo, bool) {
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, mut cx) = plain([answer], 10);
        let doubt = Arc::new(AtomicBool::new(doubt_before));
        cx.doubt = doubt.clone();
        let ui = crate::deposit::ui::RecordingUi::new(true);
        // Paid, refused or timed out: the record is what is looked at.
        drop(finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui).await);
        assert_eq!(*an.sent.lock().unwrap(), 1);
        let on_disk = store.load(&rec.op_id).unwrap().finalize.unwrap();
        (on_disk, doubt.load(Ordering::SeqCst))
    }

    fn aborted_with(code: i32) -> crate::deposit::refusals::FinalizeSend {
        crate::deposit::refusals::FinalizeSend::Executed {
            tx_id: "t".into(),
            aborted: true,
            exit_code: Some(code),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_the_bridge_answered_is_settled_on_disk_whatever_the_answer() {
        use crate::deposit::refusals::FinalizeSend;
        // 224 goes back to the anchor wait, 302 and a message that never left
        // end the run, 236 waits: each time the bridge, or nothing, answered,
        // and the send ran nothing. The 236 one is cut by the deadline in its
        // wait, with the record written before it.
        for answer in [
            aborted_with(224),
            aborted_with(302),
            FinalizeSend::NotSent {
                message: "encode".into(),
            },
            FinalizeSend::Rejected {
                exit_code: Some(236),
                message: "the lock is short".into(),
            },
        ] {
            let (f, doubt) = after_one_send(answer.clone(), false).await;
            assert_eq!((f.sends, f.settled_sends), (1, 1), "{answer:?}");
            assert!(!doubt, "{answer:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answered_send_does_not_settle_an_earlier_one_without_an_answer() {
        use crate::deposit::refusals::FinalizeSend;
        for answer in [
            aborted_with(224),
            aborted_with(302),
            FinalizeSend::NotSent {
                message: "encode".into(),
            },
            FinalizeSend::Rejected {
                exit_code: Some(236),
                message: "the lock is short".into(),
            },
        ] {
            let (f, doubt) = after_one_send(answer.clone(), true).await;
            assert_eq!((f.sends, f.settled_sends), (1, 0), "{answer:?}");
            assert!(doubt, "{answer:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_send_allowed_refused_before_accept_ends_the_step_without_a_wait() {
        use crate::deposit::refusals::FinalizeSend;
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        // The step has 10 s left and waits 30 s between sends: a wait after
        // the last send allowed would end it with exit 31.
        let (an, mut cx) = plain(
            [FinalizeSend::Rejected {
                exit_code: Some(236),
                message: "the lock is short".into(),
            }],
            10,
        );
        cx.send_limit = Some(1);
        cx.doubt = Arc::new(AtomicBool::new(false));
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        assert!(
            !ui.statuses().iter().any(|s| s.contains("waiting")),
            "{:?}",
            ui.statuses()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_paid_meanwhile_is_seen_after_the_last_send_allowed_was_refused() {
        use crate::deposit::refusals::FinalizeSend;
        // 236 before accept does not say the deposit is unpaid: the bridge
        // answers it to a deposit somebody else got paid, too.
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, mut cx) = plain(
            [FinalizeSend::Rejected {
                exit_code: Some(236),
                message: "the lock is short".into(),
            }],
            10,
        );
        cx.send_limit = Some(1);
        cx.doubt = Arc::new(AtomicBool::new(false));
        an.on_send_accounts
            .lock()
            .unwrap()
            .push(([0xee; 32], AccountInfo {
                status: AccStatus::Active,
                dapp_id: Some([0; 32]),
                ecc3: 0,
                ecc: vec![(3, 0)],
            }));
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::ToCredit {
            via_events: false
        });
    }
    #[tokio::test(start_paused = true)]
    async fn a_224_to_the_last_send_allowed_ends_the_step_without_the_anchor_wait() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let mut rec = proved(&store);
        let (an, mut cx) = plain([aborted_with(224)], 10);
        cx.send_limit = Some(1);
        cx.doubt = Arc::new(AtomicBool::new(false));
        let ui = crate::deposit::ui::RecordingUi::new(true);
        // No anchor brings another send: going back to wait for one would
        // wait for nothing, without an end under `--anchor-timeout-s 0`.
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        assert_eq!(*an.sent.lock().unwrap(), 1);
    }
    #[tokio::test(start_paused = true)]
    async fn a_send_refused_before_accept_is_settled_while_an_accepted_one_is_unconfirmed() {
        use crate::deposit::refusals::FinalizeSend;
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        // An earlier run's send was accepted, and nobody saw what it came to.
        let mut rec = finalizing(&store);
        let (an, mut cx) = plain(
            [FinalizeSend::Rejected {
                exit_code: Some(236),
                message: "the lock is short".into(),
            }],
            10,
        );
        cx.doubt = Arc::new(AtomicBool::new(false));
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        // The refused send is over; the accepted one is the only one left out.
        let f = store.load(&rec.op_id).unwrap().finalize.unwrap();
        assert_eq!((f.sends, f.settled_sends, f.accepted), (2, 1, true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_refused_before_accept_leaves_every_unconfirmed_accepted_send_out() {
        use crate::deposit::refusals::FinalizeSend;
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        // Two earlier sends were accepted, and nobody saw what either came to.
        let mut rec = finalizing(&store);
        let f = rec.finalize.as_mut().unwrap();
        f.sends = 2;
        f.accepted = false;
        f.accept("first");
        f.accept("second");
        store.write(&mut rec).unwrap();
        let (an, mut cx) = plain(
            [FinalizeSend::Rejected {
                exit_code: Some(236),
                message: "the lock is short".into(),
            }],
            10,
        );
        cx.doubt = Arc::new(AtomicBool::new(false));
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        let f = store.load(&rec.op_id).unwrap().finalize.unwrap();
        assert_eq!((f.sends, f.settled_sends, f.unconfirmed_sends()), (3, 1, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn the_spent_sends_end_the_step_before_the_pause_flag_is_read() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let (mut rec, an, cx) = at_the_limit(&store);
        // The node stops answering the pause flag, and the step has no deadline.
        an.failing_getters.lock().unwrap().insert("isPaused".into());
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let proof = witness();
        let step = finalize(&an, &an, &store, &mut rec, &cx, &proof, &ui);
        let e = tokio::time::timeout(Duration::from_secs(86_400), step)
            .await
            .expect("the step ends without the pause flag")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
    }
    #[tokio::test(start_paused = true)]
    async fn a_deposit_paid_meanwhile_is_seen_in_the_events_before_the_spent_sends_say_unpaid() {
        use crate::deposit::{credit::DEPOSIT_FINALIZED_DST, testkit::msg};
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let (mut rec, an, cx) = at_the_limit(&store);
        // The node still shows no voucher, and the bridge's event is there.
        let i = ident();
        an.bodies.lock().unwrap().insert(
            "B-ev".into(),
            (
                "DepositFinalized".into(),
                serde_json::json!({
                    "depositId": i.deposit_id.to_string(),
                    "contractAddr": i.contract.to_string(),
                    "dappId": "0",
                    "chainId": i.chain_id.to_string(),
                    "amount": i.amount.to_string(),
                    "anAccount": format!("0x{}", hex::encode(i.account)),
                }),
            ),
        );
        an.ext_out
            .lock()
            .unwrap()
            .entry([0x1a; 32])
            .or_default()
            .push(msg(
                "ev",
                "ExtOut",
                &format!("0:{}", hex::encode([0x1a; 32])),
                DEPOSIT_FINALIZED_DST,
                Some("B-ev"),
            ));
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let out = finalize(&an, &an, &store, &mut rec, &cx, &witness(), &ui)
            .await
            .unwrap();
        assert_eq!(out, FinalizeExit::ToCredit {
            via_events: true
        });
        assert_eq!(*an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_spent_sends_with_events_that_cannot_be_read_are_exit_34() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::deposit::store::Store::open(d.path()).unwrap();
        let (mut rec, an, cx) = at_the_limit(&store);
        an.fail_ext_messages.store(true, Ordering::SeqCst);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let proof = witness();
        let step = finalize(&an, &an, &store, &mut rec, &cx, &proof, &ui);
        let e = tokio::time::timeout(Duration::from_secs(86_400), step)
            .await
            .expect("one bounded read of the events, not a wait for them")
            .unwrap_err();
        // Somebody else may have got it paid: "nothing was paid" is not known.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("events could not be read"), "{e}");
    }
}
