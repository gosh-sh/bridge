//! The paid path of the tick: `finalizeDeposit` sent from the operator's
//! wallet for a deposit whose receipt check takes more gas than an external
//! message may spend, and the settling of such sends.
//!
//! Money leaves the wallet on every send, so the order here is the
//! requirement, one function to a rule:
//!
//! - a send recorded for the deposit is settled before anything else of the
//!   deposit is looked at, and while its fate is unknown nothing new is sent
//!   for it; other deposits go on (`settle_open_attempt`);
//! - an existing voucher is a credit only when its callback paid; one whose
//!   callback failed needs the bridge owner, read before the deposit waits for
//!   a wallet or for the daily cap (`existing_voucher`, `voucher_verdict`);
//! - both caps are checked, then the checks before a send run (`wallet_path`);
//!   the send is recorded on disk, durably, before the message leaves, and the
//!   message handed to the node is exactly the one whose id is on disk
//!   (`send_recorded`);
//! - a message with too little time left is signed anew before it is sent,
//!   never after (`message_to_send`);
//! - what a send led to updates the record, both counters and the deposit's
//!   place in the lists (`apply_fate`); a message the node refused or did not
//!   take may still run until it expires, so the deposit's next send waits that
//!   out.

use std::{ops::ControlFlow, sync::Arc};

use alloy::primitives::U256;
use tracing::{debug, error, info, warn};

use super::{Relayer, TickOutcome, NOT_SENT_NO_PAYOUT, WALLET_SENDS_PER_DEPOSIT};
use crate::{
    error::RelayerError,
    metrics as prom,
    source::DepositSource,
    state::WalletAttempt,
    submitter::{classify_exit, AnSubmitter, SubmitOutcome},
    types::DepositEvent,
    voucher::DepositIdentity,
    wallet::{
        flow, AttemptFate, Prepared, SignedSend, VoucherOutcome, WalletIo, WalletRead,
        PAST_EXPIRY_SECS,
    },
    witness::{check_witness_matches, DepositWitness, WitnessBuilder},
};

/// A recorded message with less time than this before it expires is not
/// handed to the node: one signed anew takes its place.
const MIN_SECS_BEFORE_EXPIRY: u64 = 30;

/// A deposit held by the daily cap is looked at again no sooner than this:
/// the cap lasts hours, and each look builds a witness and reads Acki Nacki.
const DAILY_CAP_WAIT_SECS: u64 = 5 * 60;
/// A deposit whose wallet could not pay for its send is looked at again no
/// sooner than this.
const WALLET_SHORT_WAIT_SECS: u64 = 60;
/// A deposit whose wallet or bridge cannot run anything in its state (no
/// code, frozen or deleted, suspended), or whose wallet refuses its call, is
/// looked at again no sooner than this: that takes the operator or the bridge
/// owner, not a top-up.
const UNUSABLE_WAIT_SECS: u64 = 5 * 60;
/// A deposit whose recorded send is still in doubt, or whose reconciliation
/// failed, is looked at again no sooner than this: each look reads the
/// message or the wallet's history, the wallet's state and the voucher, and
/// warns.
const IN_DOUBT_WAIT_SECS: u64 = 30;
/// A deposit whose voucher exists with no callback found, whose voucher
/// could not be read, or whose checks before a send could not run, is looked
/// at again no sooner than this: each look builds a witness or reads Acki
/// Nacki.
const NO_VERDICT_WAIT_SECS: u64 = 60;

/// Why a relayer without a reader leaves a recorded send as it is.
const NO_READER: &str = "no access to Acki Nacki in this mode";

/// How a refusal of `finalizeDeposit` is handled: the way the external path
/// handles a refusal with the same exit code.
enum Refusal {
    /// Counted as a failed attempt.
    Failed(String),
    /// Waited out without counting: a paused lane, a full capacity.
    Waits(String),
}

/// What an exit code of the bridge means, by [`classify_exit`], the external
/// path's reading of it. A code that path reads as an existing voucher (51)
/// does not come from the bridge's own transaction; here it is a plain
/// failure, never a credit.
fn refusal_by_code(exit_code: Option<i32>, detail: &str) -> Refusal {
    match exit_code.map(|code| classify_exit(code, "finalizeDeposit refused", detail)) {
        Some(SubmitOutcome::Pending {
            reason,
        }) => Refusal::Waits(reason),
        Some(SubmitOutcome::Rejected {
            reason, ..
        }) => Refusal::Failed(reason),
        Some(
            SubmitOutcome::AlreadyFinalized
            | SubmitOutcome::Finalized {
                ..
            },
        )
        | None => Refusal::Failed(format!(
            "finalizeDeposit refused (exit_code={exit_code:?}): {detail}"
        )),
    }
}

/// Why a deposit whose sends from the wallet are used up is not sent again.
fn sends_used_up() -> String {
    format!("{WALLET_SENDS_PER_DEPOSIT} sends from the operator's wallet ended without a credit")
}

/// The deposit as the bridge hashes it into its voucher's address.
fn deposit_identity(event: &DepositEvent) -> DepositIdentity {
    DepositIdentity {
        deposit_id: U256::from(event.deposit_id),
        contract_addr: U256::from_be_slice(event.source_contract.as_slice()),
        chain_id: U256::from(event.source_chain_id),
    }
}

impl<S: DepositSource, W: WitnessBuilder, A: AnSubmitter> Relayer<S, W, A> {
    /// The reads of the paid path: the reader, or the wallet when no reader
    /// was given.
    fn wallet_reader(&self) -> Option<Arc<dyn WalletRead>> {
        self.reader.clone().or_else(|| {
            self.wallet
                .as_ref()
                .map(|w| w.io.clone() as Arc<dyn WalletRead>)
        })
    }

    /// The wallet and its daily cap, while sends are on.
    fn wallet_sender(&self) -> Option<(Arc<dyn WalletIo>, u32)> {
        self.wallet
            .as_ref()
            .filter(|w| w.max_sends_per_day > 0)
            .map(|w| (w.io.clone(), w.max_sends_per_day))
    }

    /// Settles the send recorded for this deposit, by the wallet and the
    /// message id recorded with it, and ends the tick. The reads need no
    /// wallet and no keys. Read back from disk, `sent == false` proves
    /// nothing (the process may have stopped right after the send), so a
    /// recorded send is always reconciled, never cancelled.
    pub(super) async fn settle_open_attempt(
        &mut self,
        event: &DepositEvent,
    ) -> Result<TickOutcome, RelayerError> {
        let result = self.reconcile_open_attempt(event).await;
        self.warn_if_attempt_open(event.deposit_id, &result);
        result
    }

    async fn reconcile_open_attempt(
        &mut self,
        event: &DepositEvent,
    ) -> Result<TickOutcome, RelayerError> {
        let Some(attempt) = self.state.open_wallet_attempt(event.deposit_id).cloned() else {
            return Err(RelayerError::other(format!(
                "deposit {} has no open wallet attempt to settle",
                event.deposit_id
            )));
        };
        let Some(reader) = self.wallet_reader() else {
            return self.wallet_wait(event, NO_READER.to_owned(), IN_DOUBT_WAIT_SECS);
        };
        match flow::resolve(reader.as_ref(), &deposit_identity(event), &attempt).await {
            Ok(fate) => self.apply_fate(event, fate),
            Err(e) => Err(self.back_off(event, e)),
        }
    }

    /// What a send led to, or what the reconciliation of a recorded send
    /// found, applied to the record, both counters and the deposit's place in
    /// the lists.
    fn apply_fate(
        &mut self,
        event: &DepositEvent,
        fate: AttemptFate,
    ) -> Result<TickOutcome, RelayerError> {
        let id = event.deposit_id;
        match fate {
            AttemptFate::Credited {
                bridge_tx,
            } => {
                self.state.close_wallet_attempt(id, None)?;
                self.mark_finalized_block(event.block_number);
                self.state.record_progress(id);
                self.persist_state()?;
                info!(
                    deposit_id = id,
                    bridge_tx = %hex::encode(bridge_tx),
                    amount = ?event.amount,
                    sender = %event.sender,
                    "finalized on AN by a send from the operator's wallet",
                );
                Ok(TickOutcome::Finalized {
                    deposit_id: id,
                    tx_hash: Some(bridge_tx),
                })
            },
            AttemptFate::WalletRefused {
                reason,
            } => {
                // A node that gives a block up hands its messages back to the
                // queue, refused ones too: the message may run until it
                // expires, and the next send waits that out. By then whatever
                // it did shows in the voucher, read before any send.
                let until = self.message_runs_until(id);
                self.spent_attempt_until(
                    event,
                    Refusal::Failed(format!("the wallet refused its call: {reason}")),
                    until,
                )
            },
            AttemptFate::BridgeRefused {
                exit_code,
                reason,
            } => self.spent_attempt(event, refusal_by_code(exit_code, &reason)),
            AttemptFate::VoucherNotDeployed {
                reason,
            } => self.spent_attempt(event, Refusal::Failed(reason)),
            AttemptFate::Released {
                reason,
            } => self.spent_attempt(event, Refusal::Waits(reason)),
            AttemptFate::Unresolved {
                reason,
            } => self.spent_attempt(event, Refusal::Waits(reason)),
            AttemptFate::Voucher(VoucherOutcome::Absent) => Err(RelayerError::other(format!(
                "deposit {id}: the outcome of a send from the wallet names a voucher that is not \
                 there; the send stays open"
            ))),
            AttemptFate::Voucher(outcome) => {
                // The send's fate is known: it met a voucher that exists. From
                // here on that voucher's callback decides, read every turn.
                self.state.close_wallet_attempt(id, None)?;
                self.voucher_verdict(event, outcome)
            },
            AttemptFate::NotTaken {
                reason,
            } => {
                // The node answers for the last delivery alone. The SDK posts
                // the same message again after a transport error, and an
                // earlier delivery may have run: the wallet may have paid and
                // sent the bridge its message. So the send stays open and is
                // settled by its message id, as one in doubt is
                // ([`flow::resolve`]); however it is closed, it stays counted.
                self.wallet_wait(
                    event,
                    format!(
                        "the node did not take the wallet's message ({reason}); an earlier \
                         delivery of it may have run, so the send stays open until the message is \
                         found or confirmed never to have run"
                    ),
                    IN_DOUBT_WAIT_SECS,
                )
            },
            AttemptFate::AbsenceConfirmed => {
                // Confirmed from an index past the message's expiry, which
                // tells the newest block of any thread, not of the wallet's:
                // the send stays counted, so that a message that did run after
                // all costs no send past the caps. At the deposit's last send
                // its voucher is read before it is parked.
                let reason =
                    "the recorded message was confirmed never to have run; the send stays counted";
                self.state
                    .close_wallet_attempt(id, Some(reason.to_owned()))?;
                let next = if self.state.wallet_sends_for(id) >= WALLET_SENDS_PER_DEPOSIT {
                    format!(
                        "the deposit is at its {WALLET_SENDS_PER_DEPOSIT} sends from the wallet, \
                         and its voucher decides in {NO_VERDICT_WAIT_SECS} seconds"
                    )
                } else {
                    format!(
                        "the next send goes out in {NO_VERDICT_WAIT_SECS} seconds at the earliest"
                    )
                };
                self.wallet_wait(event, format!("{reason}; {next}"), NO_VERDICT_WAIT_SECS)
            },
            AttemptFate::InDoubt {
                reason,
            } => self.wallet_wait(event, reason, IN_DOUBT_WAIT_SECS),
        }
    }

    /// When the deposit's recorded message can no longer run: a minute past
    /// its expiry. Read before the attempt is closed.
    fn message_runs_until(&self, id: u64) -> u64 {
        self.state
            .open_wallet_attempt(id)
            .map(|a| a.expire_unix.saturating_add(PAST_EXPIRY_SECS))
            .unwrap_or(0)
    }

    /// A send that reached the network and ended without a credit: it stays
    /// counted in both caps, with its reason. After the deposit's last
    /// allowed send the deposit is parked for the operator; before that the
    /// refusal is handled as the external path handles the same code.
    fn spent_attempt(
        &mut self,
        event: &DepositEvent,
        refusal: Refusal,
    ) -> Result<TickOutcome, RelayerError> {
        self.spent_attempt_until(event, refusal, 0)
    }

    /// [`Self::spent_attempt`], and a deposit not parked is not retried
    /// before `not_before_unix`.
    fn spent_attempt_until(
        &mut self,
        event: &DepositEvent,
        refusal: Refusal,
        not_before_unix: u64,
    ) -> Result<TickOutcome, RelayerError> {
        let id = event.deposit_id;
        let reason = match &refusal {
            Refusal::Failed(reason) | Refusal::Waits(reason) => reason.clone(),
        };
        self.state.close_wallet_attempt(id, Some(reason.clone()))?;
        if self.state.wallet_sends_for(id) >= WALLET_SENDS_PER_DEPOSIT {
            // A message that may still run (one the wallet refused, which a
            // node can run again until it expires) parks nothing yet: the
            // deposit waits until it is past running, and then
            // `at_send_cap` reads the voucher first.
            if not_before_unix > self.now() {
                return self.refused_until(
                    event,
                    Refusal::Waits(format!(
                        "{reason}; its message may still run, so the deposit, at its \
                         {WALLET_SENDS_PER_DEPOSIT} sends from the wallet, waits until it is past \
                         running before its voucher decides"
                    )),
                    not_before_unix,
                );
            }
            let cause = sends_used_up();
            return self.park_after_wallet_sends(event, &cause, &reason);
        }
        self.refused_until(event, refusal, not_before_unix)
    }

    fn refused(
        &mut self,
        event: &DepositEvent,
        refusal: Refusal,
    ) -> Result<TickOutcome, RelayerError> {
        self.refused_until(event, refusal, 0)
    }

    fn refused_until(
        &mut self,
        event: &DepositEvent,
        refusal: Refusal,
        not_before_unix: u64,
    ) -> Result<TickOutcome, RelayerError> {
        match refusal {
            Refusal::Failed(reason) => self.an_rejected_until(event, reason, not_before_unix),
            Refusal::Waits(reason) => self.an_pending_until(event, reason, not_before_unix),
        }
    }

    /// The deposit may not be sent again, for `cause`, and has no credit.
    fn park_after_wallet_sends(
        &mut self,
        event: &DepositEvent,
        cause: &str,
        last_reason: &str,
    ) -> Result<TickOutcome, RelayerError> {
        let id = event.deposit_id;
        self.state.record_skip(id);
        self.persist_state()?;
        let reason = format!("{cause}; the last: {last_reason}");
        error!(
            deposit_id = id,
            reason = %reason,
            parked = ?self.state.parked_deposit_ids,
            "deposit parked; check the wallet and the bridge, then run finalize-one manually",
        );
        Ok(TickOutcome::Skipped {
            deposit_id: id,
            reason,
        })
    }

    /// The deposit's existing voucher, read before the deposit is set aside
    /// for a wallet or waits for room in the daily cap: a voucher whose
    /// callback failed needs the bridge owner, and no wallet or send changes
    /// that. `None` without a reader and for no voucher; a read that fails is
    /// an `Err`. [`flow::prepare`] reads the voucher again before any send.
    async fn existing_voucher(
        &self,
        event: &DepositEvent,
    ) -> Result<Option<VoucherOutcome>, RelayerError> {
        let Some(reader) = self.wallet_reader() else {
            return Ok(None);
        };
        Ok(
            match flow::voucher_outcome(reader.as_ref(), &deposit_identity(event)).await? {
                VoucherOutcome::Absent => None,
                outcome => Some(outcome),
            },
        )
    }

    /// What an existing voucher means for the deposit; nothing is sent in any
    /// case. Only a callback found that paid is a credit. A failed callback
    /// parks the deposit for the bridge owner, with the details the callback
    /// carried. A callback not found yet, or one that released the voucher,
    /// leaves the deposit waiting.
    fn voucher_verdict(
        &mut self,
        event: &DepositEvent,
        outcome: VoucherOutcome,
    ) -> Result<TickOutcome, RelayerError> {
        let id = event.deposit_id;
        match outcome {
            VoucherOutcome::Absent => Err(RelayerError::other(format!(
                "deposit {id}: a voucher was reported to exist and none is named"
            ))),
            VoucherOutcome::Credited => {
                self.mark_finalized_block(event.block_number);
                self.state.record_progress(id);
                self.persist_state()?;
                info!(
                    deposit_id = id,
                    "the deposit's voucher exists and its callback credited it; advancing without \
                     sending"
                );
                Ok(TickOutcome::AlreadyFinalized {
                    deposit_id: id,
                })
            },
            VoucherOutcome::CallbackFailed(details) => {
                let reason = flow::recovery_message(&details);
                self.state.record_skip(id);
                self.persist_state()?;
                error!(
                    deposit_id = id,
                    parked = ?self.state.parked_deposit_ids,
                    message = %reason,
                    "deposit not credited: its voucher's callback failed; parked for the bridge \
                     owner",
                );
                Ok(TickOutcome::NeedsOwner {
                    deposit_id: id,
                    reason,
                })
            },
            VoucherOutcome::Unconfirmed => self.wallet_wait(
                event,
                "the deposit's voucher exists, but its callback is not found yet; nothing is sent \
                 and the voucher is read again later"
                    .to_owned(),
                NO_VERDICT_WAIT_SECS,
            ),
            VoucherOutcome::Released => self.wallet_wait(
                event,
                "the bridge could not pay the deposit (an unregistered token, 241, or less NACKL \
                 locked for its chain, 236) and released its voucher: nothing was credited. \
                 Nothing is sent while the voucher is there; once it is gone the deposit is sent \
                 again"
                    .to_owned(),
                NO_VERDICT_WAIT_SECS,
            ),
        }
    }

    /// A deposit the bridge can check only within a transaction's gas, sent
    /// from the operator's wallet. Without a wallet, or with sends off, it is
    /// set aside in `wallet_deposit_ids`. Both caps are checked first; the
    /// checks before a send ([`flow::prepare`]) change no state, so the caps
    /// still hold when the send is recorded.
    pub(super) async fn wallet_path(
        &mut self,
        event: &DepositEvent,
        witness: &DepositWitness,
    ) -> Result<TickOutcome, RelayerError> {
        let id = event.deposit_id;
        // The external path's submit makes the same check: nothing is decided
        // or signed on the witness of another deposit.
        check_witness_matches(event, witness)?;
        // The wallet's message carries the external one's arguments and more:
        // one whose external message does not fit a request cannot be sent at
        // all. Settled before anything is run or signed, as on the external
        // path, and a length that cannot be measured is a failed attempt there
        // too. It needs no wallet, so it comes before a deposit is set aside
        // for one: a wallet configured later could not send it either.
        if let ControlFlow::Break(outcome) = self.check_message_fits(event, witness).await? {
            return Ok(outcome);
        }
        let Some((io, max_sends_per_day)) = self.wallet_sender() else {
            // Set aside, the deposit waits for a start with a wallet: only a
            // voucher read and found absent sends it there.
            return match self.existing_voucher(event).await {
                Ok(Some(outcome)) => self.voucher_verdict(event, outcome),
                Ok(None) => self.wallet_needed(event),
                Err(e) => self.wallet_wait(
                    event,
                    format!(
                        "the deposit needs a send from a wallet, and its voucher could not be \
                         read: {e}; it is read again before the deposit is set aside"
                    ),
                    NO_VERDICT_WAIT_SECS,
                ),
            };
        };
        if self.state.wallet_sends_for(id) >= WALLET_SENDS_PER_DEPOSIT {
            let cause = sends_used_up();
            return self.at_send_cap(event, io.as_ref(), &cause).await;
        }
        if self.at_skip_limit(id) {
            // Reached with a send the wallet refused, whose message could still
            // run when it was counted: parked only now, once it is past running
            // and its voucher shows no credit.
            let cause = format!(
                "{} failed attempts reached --skip-after-attempts",
                self.own_attempts(id)
            );
            return self.at_send_cap(event, io.as_ref(), &cause).await;
        }
        let now = self.now();
        let sent_today = self.state.wallet_sends_last_day(now);
        if sent_today >= max_sends_per_day {
            // A read that fails holds the deposit at the cap all the same, and
            // the voucher is read again before any send.
            match self.existing_voucher(event).await {
                Ok(Some(outcome)) => return self.voucher_verdict(event, outcome),
                Ok(None) => {},
                Err(e) => debug!(
                    deposit_id = id,
                    error = %e,
                    "the deposit's voucher could not be read at the daily cap",
                ),
            }
            return self.wallet_wait(
                event,
                format!(
                    "the wallet made {sent_today} sends in the last 24 hours, as many as \
                     --wallet-max-sends-per-day allows ({max_sends_per_day}); the deposit is \
                     looked at again in {DAILY_CAP_WAIT_SECS} seconds"
                ),
                DAILY_CAP_WAIT_SECS,
            );
        }
        let msg = match flow::prepare(io.as_ref(), &deposit_identity(event), witness).await {
            Ok(Prepared::Ready(msg)) => msg,
            Ok(stopped) => return self.not_sent(event, stopped),
            Err(e) => {
                return self.wallet_wait(
                    event,
                    format!("the checks before a send from the wallet could not run: {e}"),
                    NO_VERDICT_WAIT_SECS,
                )
            },
        };
        let result = self.send_recorded(event, witness, io.as_ref(), msg).await;
        self.warn_if_attempt_open(id, &result);
        result
    }

    /// The deposit may not be sent again: its sends from the wallet are used
    /// up, or its failed attempts reached `--skip-after-attempts`, `cause`
    /// says which. A send that met an existing voucher is spent too, and that
    /// voucher may have credited the deposit, while the pre-check reads a
    /// failed read as no voucher: the voucher is read strictly first. Only a
    /// voucher read and found absent parks the deposit; one that exists
    /// decides by its callback, and a read that fails leaves the deposit
    /// waiting.
    async fn at_send_cap(
        &mut self,
        event: &DepositEvent,
        io: &dyn WalletIo,
        cause: &str,
    ) -> Result<TickOutcome, RelayerError> {
        match flow::voucher_outcome(io, &deposit_identity(event)).await {
            Ok(VoucherOutcome::Absent) => {
                let last = self
                    .state
                    .outstanding(event.deposit_id)
                    .and_then(|o| o.wallet_last_refusal.clone())
                    .unwrap_or_else(|| "not recorded".to_owned());
                self.park_after_wallet_sends(event, cause, &last)
            },
            Ok(outcome) => self.voucher_verdict(event, outcome),
            Err(e) => self.wallet_wait(
                event,
                format!("{cause}, and the deposit's voucher could not be read: {e}"),
                NO_VERDICT_WAIT_SECS,
            ),
        }
    }

    /// Where the checks before a send stopped. Nothing was sent, and nothing
    /// is reserved: no reservation was made, or it was cancelled.
    fn not_sent(
        &mut self,
        event: &DepositEvent,
        stopped: Prepared,
    ) -> Result<TickOutcome, RelayerError> {
        match stopped {
            Prepared::Ready(msg) => Err(RelayerError::other(format!(
                "deposit {}: message {} passed every check and was not sent",
                event.deposit_id, msg.message_id
            ))),
            Prepared::VoucherExists(outcome) => self.voucher_verdict(event, outcome),
            Prepared::BridgeRefused {
                exit_code,
            } => self.refused(
                event,
                refusal_by_code(
                    exit_code,
                    "the bridge refused the call in its local run; nothing was sent from the \
                     wallet",
                ),
            ),
            Prepared::TooLarge {
                reason,
            } => self.unprovable(event.deposit_id, format!("{reason}; {NOT_SENT_NO_PAYOUT}")),
            Prepared::WalletShort {
                reason,
            } => self.wallet_wait(event, reason, WALLET_SHORT_WAIT_SECS),
            Prepared::WalletUnusable {
                reason,
            } => {
                error!(deposit_id = event.deposit_id, reason = %reason, "the operator's wallet cannot send");
                self.wallet_wait(event, reason, UNUSABLE_WAIT_SECS)
            },
            Prepared::BridgeUnusable {
                reason,
            } => {
                error!(deposit_id = event.deposit_id, reason = %reason, "the bridge cannot run the deposit's call");
                self.wallet_wait(event, reason, UNUSABLE_WAIT_SECS)
            },
        }
    }

    /// Records the send in `state.json`, durably, and only then hands the
    /// node exactly the message whose id is recorded. Once it is handed over
    /// nothing is signed again: what follows only settles it. The send is
    /// counted in the day's sends from the time it is recorded here, after the
    /// checks before it, which can take a while; a message signed anew moves
    /// that time to its signing.
    async fn send_recorded(
        &mut self,
        event: &DepositEvent,
        witness: &DepositWitness,
        io: &dyn WalletIo,
        msg: SignedSend,
    ) -> Result<TickOutcome, RelayerError> {
        let id = event.deposit_id;
        let now = self.now();
        // The deposit's entry goes to disk with the attempt: it carries the
        // deposit's log, so a restart finds the event by its transaction.
        self.defer(event, 0);
        self.state.reserve_wallet_attempt(
            WalletAttempt {
                deposit_id: id,
                message_id: msg.message_id.clone(),
                expire_unix: msg.expire_unix,
                wallet: io.wallet(),
                reserved_unix: now,
                sent: false,
                time_ms: msg.time_ms,
            },
            now,
        )?;
        self.save_reservation(id)?;
        let msg = match self.message_to_send(event, witness, io, msg).await? {
            ControlFlow::Continue(msg) => msg,
            ControlFlow::Break(outcome) => return Ok(outcome),
        };
        let answer = io.send(&msg).await;
        self.state.mark_wallet_attempt_sent(id)?;
        prom::record_wallet_send();
        info!(
            deposit_id = id,
            message_id = %msg.message_id,
            wallet = %io.wallet(),
            value = msg.value,
            answer = ?answer,
            "handed finalizeDeposit from the operator's wallet to the node",
        );
        match flow::after_send(io, &deposit_identity(event), &msg, answer).await {
            Ok(fate) => self.apply_fate(event, fate),
            Err(e) => Err(self.back_off(event, e)),
        }
    }

    /// The message to hand to the node: the recorded one while at least
    /// [`MIN_SECS_BEFORE_EXPIRY`] seconds are left before it expires.
    /// Otherwise it never leaves, and one signed anew takes its place: that
    /// one passes the size check and the wallet's local run, and its id and
    /// expiry replace the recorded ones on disk before it is sent. The
    /// reservation stays, so neither count grows. If anything on the way
    /// fails, nothing has left in this tick: the reservation is cancelled on
    /// disk and the deposit goes where the same outcome of the checks before a
    /// send takes it. A message is signed anew at most once a tick.
    async fn message_to_send(
        &mut self,
        event: &DepositEvent,
        witness: &DepositWitness,
        io: &dyn WalletIo,
        recorded: SignedSend,
    ) -> Result<ControlFlow<TickOutcome, SignedSend>, RelayerError> {
        let id = event.deposit_id;
        let mut msg = recorded;
        let mut signed_anew = false;
        loop {
            let left = msg.expire_unix.saturating_sub(self.now());
            if left >= MIN_SECS_BEFORE_EXPIRY {
                return Ok(ControlFlow::Continue(msg));
            }
            if signed_anew {
                self.cancel_reservation(id)?;
                let reason = format!(
                    "the wallet's message expires in {left} seconds even when signed anew; check \
                     the relayer's clock"
                );
                return self
                    .wallet_wait(event, reason, NO_VERDICT_WAIT_SECS)
                    .map(ControlFlow::Break);
            }
            // The first local run and durable write can outlast an owner
            // change. Release the unsent reservation on any failed check.
            if let Some(check) = &self.sender_check {
                if let Err(error) = check.verify().await {
                    self.cancel_reservation(id)?;
                    return Err(error);
                }
            }
            let fresh = match flow::sign_checked(io, witness, msg.value).await {
                Ok(Prepared::Ready(fresh)) => fresh,
                Ok(stopped) => {
                    self.cancel_reservation(id)?;
                    return self.not_sent(event, stopped).map(ControlFlow::Break);
                },
                Err(e) => {
                    self.cancel_reservation(id)?;
                    let reason = format!("signing the wallet's message anew failed: {e}");
                    return self
                        .wallet_wait(event, reason, NO_VERDICT_WAIT_SECS)
                        .map(ControlFlow::Break);
                },
            };
            let signed_at = self.now();
            self.state.replace_unsent_wallet_message(
                id,
                fresh.message_id.clone(),
                fresh.expire_unix,
                fresh.time_ms,
                signed_at,
            )?;
            self.save_reservation(id)?;
            info!(
                deposit_id = id,
                replaced = %msg.message_id,
                message_id = %fresh.message_id,
                left_secs = left,
                "signed the wallet's message anew: too little time was left before it expired",
            );
            msg = fresh;
            signed_anew = true;
        }
    }

    /// Writes the reserved send to disk, durably. If that fails, nothing has
    /// been sent: the reservation is taken back in memory, so that no later
    /// save writes out a send that never left, and the write error ends the
    /// tick.
    fn save_reservation(&mut self, id: u64) -> Result<(), RelayerError> {
        if let Err(e) = self.persist_state_durably() {
            warn!(
                deposit_id = id,
                error = %e,
                "recording a send from the wallet failed; nothing was sent",
            );
            self.state.cancel_unsent_wallet_attempt(id)?;
            return Err(e);
        }
        Ok(())
    }

    /// Takes back, on disk, a reservation whose message was not handed over
    /// in this tick: no send is open, and both counters are as before it.
    fn cancel_reservation(&mut self, id: u64) -> Result<(), RelayerError> {
        self.state.cancel_unsent_wallet_attempt(id)?;
        self.persist_state_durably()
    }

    /// The deposit waits on the wallet path with nothing new sent: retried
    /// after its delay, and no sooner than `at_least_secs`, without counting a
    /// failure. A recorded send it has stays as it is. Its own deadline is
    /// what holds it; the daemon's loop goes on serving other deposits.
    fn wallet_wait(
        &mut self,
        event: &DepositEvent,
        reason: String,
        at_least_secs: u64,
    ) -> Result<TickOutcome, RelayerError> {
        let id = event.deposit_id;
        self.defer(event, at_least_secs);
        self.persist_state()?;
        if self.state.open_wallet_attempt(id).is_none() {
            warn!(deposit_id = id, reason = %reason, "wallet-path deposit waits; nothing was sent");
        }
        Ok(TickOutcome::WalletWaiting {
            deposit_id: id,
            reason,
        })
    }

    /// No wallet can send the deposit now: it is set aside in
    /// `wallet_deposit_ids` and the cursor moves on. Its log is kept, so that
    /// after a start with a wallet the retry loads it from the stored
    /// transaction.
    fn wallet_needed(&mut self, event: &DepositEvent) -> Result<TickOutcome, RelayerError> {
        let id = event.deposit_id;
        self.defer(event, 0);
        self.state.record_wallet_needed(id);
        self.persist_state()?;
        warn!(
            deposit_id = id,
            waiting = ?self.state.wallet_deposit_ids,
            "deposit needs a send from a wallet: its receipt check takes more gas than an \
             external message may spend. Recorded in wallet_deposit_ids. Set --an-wallet and \
             --an-wallet-keys with a non-zero --wallet-max-sends-per-day and restart, or finalize \
             it by hand with prove-one and finalize-one --an-wallet",
        );
        Ok(TickOutcome::WalletNeeded {
            deposit_id: id,
        })
    }

    /// A read of what a recorded send led to failed: the error ends the tick,
    /// and the deposit is put back by its delay, and no sooner than
    /// [`IN_DOUBT_WAIT_SECS`], so that a deposit whose reads keep failing does
    /// not take every retry turn. The wait is saved, so a restart keeps it; if
    /// saving fails, it holds in memory and the read's error still ends the
    /// tick. The recorded send stays open.
    fn back_off(&mut self, event: &DepositEvent, e: RelayerError) -> RelayerError {
        self.defer(event, IN_DOUBT_WAIT_SECS);
        if let Err(save) = self.persist_state() {
            warn!(
                deposit_id = event.deposit_id,
                error = %save,
                "saving the wait after a failed read of a wallet send failed",
            );
        }
        e
    }

    /// Every tick that leaves a send unsettled says so, with its message, its
    /// wallet and its age, so that one that never settles can be found.
    fn warn_if_attempt_open(&self, id: u64, result: &Result<TickOutcome, RelayerError>) {
        let Some(attempt) = self.state.open_wallet_attempt(id) else {
            return;
        };
        let reason = match result {
            Ok(TickOutcome::WalletWaiting {
                reason, ..
            }) => reason.clone(),
            Ok(other) => format!("{other:?}"),
            Err(e) => e.to_string(),
        };
        warn!(
            deposit_id = id,
            message_id = %attempt.message_id,
            wallet = %attempt.wallet,
            age_secs = self.now().saturating_sub(attempt.reserved_unix),
            reason = %reason,
            "a send from the operator's wallet is not settled; nothing new is sent for this \
             deposit until it is",
        );
    }
}
