//! The paid path's decisions, as plain flow over [`WalletRead`] and
//! [`WalletIo`]: the checks before a send, the reading of what a send led to,
//! and the reconciliation of a saved attempt.
//!
//! Every function here returns `Err` when a read it needs fails. An `Err`
//! never frees an attempt and never reports a credit: the caller keeps an open
//! attempt open, as for [`AttemptFate::InDoubt`], and sends nothing.

use std::ops::ControlFlow;

use acki_nacki_interface::types::TxHash;
use alloy::primitives::U256;
use deposit_receipt::check_message_size;
use tracing::debug;

use super::{
    history_since, Absence, AttemptFate, CallbackOutcome, Prepared, RecoveryDetails, Refusal,
    SendAnswer, Settled, SignedSend, VoucherOutcome, WalletIo, WalletRead, NACKL_ECC_ID,
    USDC_ECC_ID,
};
use crate::{
    error::RelayerError, state::WalletAttempt, supported_chains::supported_deposit_chain_name,
    voucher::DepositIdentity, witness::DepositWitness,
};

/// What the deposit's voucher says. No voucher: [`VoucherOutcome::Absent`].
/// An active voucher only says that a new send cannot mint; whether the
/// deposit was credited is the voucher's original callback's to say.
pub async fn voucher_outcome(
    io: &dyn WalletRead,
    id: &DepositIdentity,
) -> Result<VoucherOutcome, RelayerError> {
    if !io.voucher_active(id).await? {
        return Ok(VoucherOutcome::Absent);
    }
    active_voucher_outcome(io, id).await
}

/// The outcome of a voucher known to be active, by its original callback.
async fn active_voucher_outcome(
    io: &dyn WalletRead,
    id: &DepositIdentity,
) -> Result<VoucherOutcome, RelayerError> {
    let Some(callback) = io.voucher_callback(id).await? else {
        return Ok(VoucherOutcome::Unconfirmed);
    };
    let d = &callback.details;
    if U256::from(d.deposit_id) != id.deposit_id
        || U256::from(d.chain_id) != id.chain_id
        || U256::from_be_slice(d.evm_bridge.as_slice()) != id.contract_addr
    {
        return Err(RelayerError::other(format!(
            "the voucher's callback names depositId {} of EVM bridge {} on chain {}, not \
             depositId {} of contract {:#x} on chain {}",
            d.deposit_id, d.evm_bridge, d.chain_id, id.deposit_id, id.contract_addr, id.chain_id,
        )));
    }
    Ok(match callback.outcome {
        CallbackOutcome::Paid => VoucherOutcome::Credited,
        CallbackOutcome::Released => VoucherOutcome::Released,
        CallbackOutcome::Failed => VoucherOutcome::CallbackFailed(callback.details),
    })
}

/// The checks before a send from the wallet, strictly in this order, each run
/// only once the one before it passed:
///
/// 1. the voucher: one that exists stops here, with what it says;
/// 2. `finalizeDeposit` run locally on the bridge with
///    [`DepositWitness::wallet_value`] attached;
/// 3. the wallet's call, encoded and signed;
/// 4. the signed message's length, against what a node takes;
/// 5. the signed message run locally on the wallet.
///
/// A read that fails is an `Err` and stops the walk: nothing is sent on a
/// voucher that could not be read.
pub async fn prepare(
    io: &dyn WalletIo,
    id: &DepositIdentity,
    witness: &DepositWitness,
) -> Result<Prepared, RelayerError> {
    if io.voucher_active(id).await? {
        return Ok(Prepared::VoucherExists(
            active_voucher_outcome(io, id).await?,
        ));
    }
    let value = witness.wallet_value();
    let bridge = io.dry_run_bridge(witness, value).await?;
    if !bridge.ok {
        return Ok(match bridge.refusal {
            Some(Refusal::TooLarge) => Prepared::TooLarge {
                reason: "the bridge's finalizeDeposit call is over the executor's cell limit when \
                         run on the bridge, so no message can carry it"
                    .to_owned(),
            },
            Some(Refusal::AccountState(state)) => Prepared::BridgeUnusable {
                reason: format!(
                    "the bridge {state}, so it runs no call; that takes the bridge owner, and \
                     nothing is sent from the wallet until the bridge runs again"
                ),
            },
            Some(Refusal::NoFunds) | None => Prepared::BridgeRefused {
                exit_code: bridge.exit_code,
            },
        });
    }
    sign_checked(io, witness, value).await
}

/// Steps 3 to 5 of [`prepare`]: the wallet's call signed with `value`
/// attached, then its length and its local run on the wallet checked. The
/// answer is [`Prepared::Ready`], [`Prepared::TooLarge`],
/// [`Prepared::WalletShort`] or [`Prepared::WalletUnusable`]. On its own it
/// signs anew a message that was recorded but not sent yet and has too little
/// time left before it expires; the voucher and the bridge's local run were
/// checked for the message it replaces.
pub async fn sign_checked(
    io: &dyn WalletIo,
    witness: &DepositWitness,
    value: u64,
) -> Result<Prepared, RelayerError> {
    let msg = io.sign(witness, value).await?;
    if let Err(reason) = check_message_size(msg.boc_base64.len()) {
        return Ok(Prepared::TooLarge {
            reason,
        });
    }
    let wallet = io.dry_run_wallet(&msg).await?;
    if !wallet.ok {
        return Ok(match wallet.refusal {
            Some(Refusal::TooLarge) => Prepared::TooLarge {
                reason: "the wallet's call carrying it is over the executor's cell limit when run \
                         on the wallet, so no message from a wallet can carry it"
                    .to_owned(),
            },
            Some(Refusal::AccountState(state)) => Prepared::WalletUnusable {
                reason: format!(
                    "the wallet {} {state}, so it cannot send anything, and topping it up does \
                     not change that: repair or replace the wallet",
                    io.wallet()
                ),
            },
            Some(Refusal::NoFunds) => Prepared::WalletShort {
                reason: format!(
                    "the wallet {} cannot pay for the signed call on its current state \
                     (exit_code={:?}); it attaches {value} nano-shell and pays the fees on top: \
                     top up its balance, and a 2.x wallet's SHELL reserve",
                    io.wallet(),
                    wallet.exit_code
                ),
            },
            None => Prepared::WalletUnusable {
                reason: format!(
                    "the wallet {} refuses the signed call on its current state (exit_code={:?}), \
                     and topping it up does not change that: check that --an-wallet-keys holds \
                     the key of its custodian and that the wallet is an \
                     UpdateCustodianMultisigWallet of one custodian",
                    io.wallet(),
                    wallet.exit_code
                ),
            },
        });
    }
    Ok(Prepared::Ready(msg))
}

/// What a send led to, from the node's answer to `msg`: [`wallet_tx_of_send`],
/// then, once the wallet's transaction showed, [`after_wallet_tx`].
pub async fn after_send(
    io: &dyn WalletIo,
    id: &DepositIdentity,
    msg: &SignedSend,
    answer: SendAnswer,
) -> Result<AttemptFate, RelayerError> {
    match wallet_tx_of_send(io, msg, answer).await? {
        ControlFlow::Continue(wallet_tx) => after_wallet_tx(io, id, &wallet_tx).await,
        ControlFlow::Break(fate) => Ok(fate),
    }
}

/// The first half of [`after_send`]: the node's answer to `msg`, followed as
/// far as the wallet's transaction. A refusal, a message the node did not take
/// and an answer in doubt end here, with no wait for a transaction, and so
/// does an accepted message whose transaction did not show: `Break` with the
/// send's fate. An accepted message is followed to the wallet's transaction,
/// awaited by `msg` and the answer's `tx_hash`: `Continue` with it, the
/// message having run in the wallet.
pub async fn wallet_tx_of_send(
    io: &dyn WalletIo,
    msg: &SignedSend,
    answer: SendAnswer,
) -> Result<ControlFlow<AttemptFate, TxHash>, RelayerError> {
    let tx_hash = match answer {
        SendAnswer::WalletRefused {
            reason,
        } => {
            return Ok(ControlFlow::Break(AttemptFate::WalletRefused {
                reason,
            }))
        },
        SendAnswer::NotTaken {
            reason,
        } => {
            return Ok(ControlFlow::Break(AttemptFate::NotTaken {
                reason,
            }))
        },
        SendAnswer::InDoubt {
            reason,
        } => {
            return Ok(ControlFlow::Break(AttemptFate::InDoubt {
                reason,
            }))
        },
        SendAnswer::Accepted {
            tx_hash,
        } => tx_hash,
    };
    Ok(match io.await_sent(msg, &tx_hash).await? {
        Some(wallet_tx) => ControlFlow::Continue(wallet_tx),
        None => ControlFlow::Break(AttemptFate::InDoubt {
            reason: format!(
                "the node took message {} (transaction {tx_hash}), but the wallet's transaction \
                 did not show in time",
                msg.message_id
            ),
        }),
    })
}

/// The part both paths share: from the wallet's transaction to a verdict.
/// The bridge transaction that took the wallet's message decides first: one
/// that refused it is [`AttemptFate::BridgeRefused`] and nothing is looked for
/// after it (its first child is the bounce to the wallet, not a voucher).
/// Only a bridge transaction that exited 0 is settled; an existing voucher or
/// a failed callback goes on to the voucher's own callback. An existing voucher
/// that is gone by then was released: only a release deletes a voucher. Where
/// the voucher's reads contradict `settle` (no active voucher after a failed
/// callback, or a failed callback that the voucher reads as successful), the
/// fate is [`AttemptFate::InDoubt`].
pub async fn after_wallet_tx(
    io: &dyn WalletRead,
    id: &DepositIdentity,
    wallet_tx: &TxHash,
) -> Result<AttemptFate, RelayerError> {
    Ok(match read_after_wallet_tx(io, id, wallet_tx).await? {
        Followed::Fate(fate) => fate,
        Followed::NotVisible(reason) => AttemptFate::InDoubt {
            reason,
        },
    })
}

/// What [`read_after_wallet_tx`] found.
enum Followed {
    /// What the wallet's transaction led to, an [`AttemptFate::InDoubt`] for
    /// reads that disagree among them.
    Fate(AttemptFate),
    /// A transaction that decides is not visible: in doubt, for this reason.
    NotVisible(String),
}

/// [`after_wallet_tx`], telling a transaction that is not visible from the
/// other ends.
async fn read_after_wallet_tx(
    io: &dyn WalletRead,
    id: &DepositIdentity,
    wallet_tx: &TxHash,
) -> Result<Followed, RelayerError> {
    let Some(bridge) = io.bridge_tx(wallet_tx).await? else {
        return Ok(Followed::NotVisible(format!(
            "the bridge transaction that takes the message of wallet transaction {} is not \
             visible yet",
            hex::encode(wallet_tx)
        )));
    };
    // The success rule of the bridge's child transactions on the external
    // path: neither aborted nor a non-zero exit code.
    if bridge.aborted || bridge.exit_code.unwrap_or(0) != 0 {
        return Ok(Followed::Fate(AttemptFate::BridgeRefused {
            exit_code: bridge.exit_code,
            reason: format!(
                "the bridge refused the wallet's message in transaction {} (exit_code={:?}, \
                 aborted={})",
                hex::encode(bridge.hash),
                bridge.exit_code,
                bridge.aborted
            ),
        }));
    }
    let seen = match io.settle(&bridge.hash).await? {
        None => {
            return Ok(Followed::NotVisible(format!(
                "the bridge transaction {} exited 0, but its voucher deploy and callback are not \
                 both visible yet",
                hex::encode(bridge.hash)
            )))
        },
        Some(Settled::Credited) => {
            return Ok(Followed::Fate(AttemptFate::Credited {
                bridge_tx: bridge.hash,
            }))
        },
        Some(Settled::VoucherNotDeployed {
            reason,
        }) => {
            return Ok(Followed::Fate(AttemptFate::VoucherNotDeployed {
                reason,
            }))
        },
        Some(Settled::Released {
            reason,
        }) => {
            return Ok(Followed::Fate(AttemptFate::Released {
                reason,
            }))
        },
        Some(Settled::CallbackFailed) => Seen::CallbackFailed,
        Some(Settled::VoucherExisted) => Seen::VoucherExisted,
    };
    // Two reads that disagree decide nothing, and report no credit.
    let contradiction = match (seen, voucher_outcome(io, id).await?) {
        // Only a release deletes a voucher: the one this send met (exit 51,
        // so the send minted nothing) released the deposit and is gone, and
        // the deposit may be sent again.
        (Seen::VoucherExisted, VoucherOutcome::Absent) => {
            return Ok(Followed::Fate(AttemptFate::Voucher(
                VoucherOutcome::Released,
            )))
        },
        (_, VoucherOutcome::Absent) => "the voucher account is not active",
        (Seen::CallbackFailed, VoucherOutcome::Credited) => {
            "the voucher's callback reads as successful"
        },
        (Seen::CallbackFailed, VoucherOutcome::Released) => {
            "the voucher's callback reads as having released it"
        },
        (_, outcome) => return Ok(Followed::Fate(AttemptFate::Voucher(outcome))),
    };
    let shows = match seen {
        Seen::CallbackFailed => "a voucher whose callback failed",
        Seen::VoucherExisted => "a voucher deployed before",
    };
    Ok(Followed::Fate(AttemptFate::InDoubt {
        reason: format!(
            "the bridge transaction {} shows {shows}, but {contradiction}",
            hex::encode(bridge.hash)
        ),
    }))
}

/// What `settle` saw that sends [`after_wallet_tx`] on to the voucher.
#[derive(Clone, Copy)]
enum Seen {
    CallbackFailed,
    VoucherExisted,
}

/// Reconciles a saved attempt, after a restart or while its outcome is in
/// doubt, with a reader alone: no signed message and no keys. The wallet's
/// transaction is looked for in the history of the wallet saved with the
/// attempt. Found, it goes to [`after_wallet_tx`]. The node puts no aborted
/// transaction of an external message in a block today; one found aborted all
/// the same sent nothing, and the send ends as one the wallet refused
/// ([`AttemptFate::WalletRefused`]). Not found, the attempt stays in doubt
/// unless its absence is confirmed: the message's expiry alone proves nothing,
/// since the wallet may have run it before then and the index may not show it
/// yet.
///
/// The index can lack a transaction for good. Where the attempt would stay
/// in doubt because the wallet's transaction, the bridge's, or the voucher's
/// deploy and callback are not visible, the voucher is read last: its own
/// callback, found, closes the attempt as [`AttemptFate::Voucher`], whoever's
/// message deployed the voucher: with [`VoucherOutcome::Credited`] when it
/// paid the deposit, and with [`VoucherOutcome::CallbackFailed`] and its
/// details when it failed, because the voucher is spent then and no later send
/// can mint for the deposit; the bridge owner needs those details. A callback
/// not found, one that released the voucher, no voucher, and a read of it that
/// fails leave the attempt in doubt. A message past running that the wallet's
/// state cannot rule out ([`Absence::Unknown`]) is closed as spent
/// ([`AttemptFate::Unresolved`]) only once the voucher was read; a read that
/// fails then is an `Err`. Reads that disagree stay in doubt without this look.
pub async fn resolve(
    io: &dyn WalletRead,
    id: &DepositIdentity,
    attempt: &WalletAttempt,
) -> Result<AttemptFate, RelayerError> {
    if U256::from(attempt.deposit_id) != id.deposit_id {
        return Err(RelayerError::other(format!(
            "the open wallet attempt is for depositId {}, not {}",
            attempt.deposit_id, id.deposit_id
        )));
    }
    let (not_visible, past_running) = match io
        .wallet_tx(&attempt.wallet, &attempt.message_id, history_since(attempt))
        .await?
    {
        // An aborted transaction sent the bridge nothing: the wallet refused
        // the call, as a refusal in the node's answer says.
        Some(wallet_tx) if wallet_tx.aborted => {
            return Ok(AttemptFate::WalletRefused {
                reason: format!(
                    "the wallet's transaction {} of message {} aborted, so it sent nothing",
                    hex::encode(wallet_tx.hash),
                    attempt.message_id
                ),
            })
        },
        Some(wallet_tx) => match read_after_wallet_tx(io, id, &wallet_tx.hash).await? {
            Followed::Fate(fate) => return Ok(fate),
            Followed::NotVisible(reason) => (reason, false),
        },
        None => match io.absence(attempt).await? {
            Absence::Confirmed => return Ok(AttemptFate::AbsenceConfirmed),
            Absence::NotYet => (
                format!(
                    "message {} of wallet {} is not in this node's index, and its absence is not \
                     confirmed",
                    attempt.message_id, attempt.wallet
                ),
                false,
            ),
            Absence::Unknown(why) => (
                format!(
                    "message {} of wallet {} is not in this node's index and is past running, and \
                     the wallet's state cannot tell whether it ran ({why}); the send is counted \
                     as spent",
                    attempt.message_id, attempt.wallet
                ),
                true,
            ),
        },
    };
    match voucher_outcome(io, id).await {
        Ok(outcome @ (VoucherOutcome::Credited | VoucherOutcome::CallbackFailed(_))) => {
            return Ok(AttemptFate::Voucher(outcome))
        },
        // A released voucher deletes itself and a later send may mint:
        // whether this attempt's message ran is still open.
        Ok(VoucherOutcome::Absent | VoucherOutcome::Unconfirmed | VoucherOutcome::Released) => {},
        // Past running, the attempt is closed as spent on what the voucher
        // says: a read that fails decides nothing, and the attempt stays open.
        Err(e) if past_running => return Err(e),
        Err(e) => debug!(
            deposit_id = attempt.deposit_id,
            error = %e,
            "the voucher of a send in doubt could not be read; the send stays in doubt",
        ),
    }
    if past_running {
        return Ok(AttemptFate::Unresolved {
            reason: not_visible,
        });
    }
    Ok(AttemptFate::InDoubt {
        reason: not_visible,
    })
}

/// The text for the bridge owner when the voucher's callback failed: the
/// deposit, the payout the callback carried, and the recovery function by
/// token. USDC has one, `mintAndSendBridged`. NACKL has none: it is unlocked on
/// Acki Nacki from what the bridge holds locked for the chain, never minted,
/// and `mintAndSendTokenBridged` refuses it. A token the bridge does not
/// register now gets none named. The text states what was observed; it
/// cannot tell whether the deposit was paid out by hand already, and says so.
pub fn recovery_message(d: &RecoveryDetails) -> String {
    let network = match supported_deposit_chain_name(d.chain_id) {
        Some(name) => format!("chain {} ({name})", d.chain_id),
        None => format!("chain {}", d.chain_id),
    };
    // A failed callback's transaction was aborted or exited with a code other
    // than zero; the code is named only when it is not zero.
    let failed = match d.callback_exit_code {
        Some(code) if code != 0 => format!("failed with exit code {code}"),
        _ => "failed".to_owned(),
    };
    let why = match &d.callback_tx {
        Some(tx) => format!(" The callback's transaction {tx} {failed}."),
        None => format!(" The callback's transaction {failed}."),
    };
    let carried = format!(
        "{network}, EVM bridge {}, depositId {}. The callback carried recipient {}, amount {} in \
         the token's smallest unit, of",
        d.evm_bridge, d.deposit_id, d.recipient, d.amount,
    );
    match d.token_id {
        Some(USDC_ECC_ID) => format!(
            "The voucher's callback failed. Before minting, check the record of recovery mints \
             for an earlier manual payout of this deposit. The callback minted nothing, and a new \
             finalizeDeposit cannot mint for this deposit: its voucher is spent. A recovery mint \
             does not record the depositId, so this message reads the same after a payout. Look \
             the deposit up in that record by network, EVM bridge address and depositId, write \
             the nonce into it under the same three before the call is sent, and the transaction \
             after it. The deposit: {carried} USDC (EVM token {}).{why} A bridge in working order \
             pays a callback or refuses it, so the bridge or the network is misconfigured: fix \
             the cause first, and settle the deposit by the steps of contracts/an/README.md, \"An \
             aborted confirmation\", which this record is part of. Recovery function: \
             mintAndSendBridged(recipient, value, nonce, chainId) with that recipient, value {}, \
             chainId {} and nonce one above the bridge's current mint nonce.",
            d.evm_token, d.amount, d.chain_id,
        ),
        Some(NACKL_ECC_ID) => format!(
            "The voucher's callback failed. Nothing was paid, and a new finalizeDeposit cannot \
             pay this deposit: its voucher is spent. The deposit is {carried} NACKL (EVM token \
             {}).{why} No recovery mint: NACKL is unlocked on Acki Nacki from what the bridge \
             holds locked for the chain, never minted, mintAndSendTokenBridged refuses NACKL, and \
             this version of the bridge has no call that pays the deposit out by hand. Its NACKL \
             stays burned on the EVM chain and locked on the Acki Nacki bridge.",
            d.evm_token,
        ),
        _ => format!(
            "The voucher's callback failed. Nothing was paid, and a new finalizeDeposit cannot \
             pay this deposit: its voucher is spent. The deposit is {carried} EVM token {}, which \
             the bridge does not register for chain {} now, so no recovery function is named: \
             check the token's registration before paying anything.{why}",
            d.evm_token, d.chain_id,
        ),
    }
}

/// The bridge owner's recovery mint for the token the callback carried:
/// only USDC has one.
pub fn mint_function(d: &RecoveryDetails) -> Option<&'static str> {
    (d.token_id == Some(USDC_ECC_ID)).then_some("mintAndSendBridged")
}

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;
