//! The paid path's decisions, as plain flow over [`WalletRead`] and
//! [`WalletIo`]: the checks before a send, the reading of what a send led to,
//! and the reconciliation of a saved attempt.
//!
//! Every function here returns `Err` when a read it needs fails. An `Err`
//! never frees an attempt and never reports a credit: the caller keeps an open
//! attempt open, as for [`AttemptFate::InDoubt`], and sends nothing.

use acki_nacki_interface::types::TxHash;
use alloy::primitives::U256;
use deposit_receipt::check_message_size;

use super::{
    AttemptFate, Prepared, RecoveryDetails, SendAnswer, Settled, SignedSend, VoucherOutcome,
    WalletIo, WalletRead,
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
    Ok(if callback.success {
        VoucherOutcome::Credited
    } else {
        VoucherOutcome::CallbackFailed(callback.details)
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
        return Ok(Prepared::BridgeRefused {
            exit_code: bridge.exit_code,
        });
    }
    let msg = io.sign(witness, value).await?;
    if let Err(reason) = check_message_size(msg.boc_base64.len()) {
        return Ok(Prepared::TooLarge {
            reason,
        });
    }
    let wallet = io.dry_run_wallet(&msg).await?;
    if !wallet.ok {
        return Ok(Prepared::WalletShort {
            reason: format!(
                "the signed call fails when run on the wallet's current state (exit_code={:?}); \
                 it attaches {value} nano-shell and the wallet pays the fees on top: check the \
                 wallet's balance and its SHELL reserve",
                wallet.exit_code
            ),
        });
    }
    Ok(Prepared::Ready(msg))
}

/// What a send led to, from the node's answer to `msg`. A refusal, a message
/// the node did not take and an answer in doubt end here, with no wait for a
/// transaction. An accepted message is followed to the wallet's transaction,
/// awaited by `msg` and the answer's `tx_hash`, and on to
/// [`after_wallet_tx`].
pub async fn after_send(
    io: &dyn WalletIo,
    id: &DepositIdentity,
    msg: &SignedSend,
    answer: SendAnswer,
) -> Result<AttemptFate, RelayerError> {
    let tx_hash = match answer {
        SendAnswer::WalletRefused {
            reason,
        } => {
            return Ok(AttemptFate::WalletRefused {
                reason,
            })
        },
        SendAnswer::NotTaken {
            reason,
        } => {
            return Ok(AttemptFate::NotTaken {
                reason,
            })
        },
        SendAnswer::InDoubt {
            reason,
        } => {
            return Ok(AttemptFate::InDoubt {
                reason,
            })
        },
        SendAnswer::Accepted {
            tx_hash,
        } => tx_hash,
    };
    match io.await_sent(msg, &tx_hash).await? {
        Some(wallet_tx) => after_wallet_tx(io, id, &wallet_tx).await,
        None => Ok(AttemptFate::InDoubt {
            reason: format!(
                "the node took message {} (transaction {tx_hash}), but the wallet's transaction \
                 did not show in time",
                msg.message_id
            ),
        }),
    }
}

/// The part both paths share: from the wallet's transaction to a verdict.
/// The bridge transaction that took the wallet's message decides first: one
/// that refused it is [`AttemptFate::BridgeRefused`] and nothing is looked for
/// after it (its first child is the bounce to the wallet, not a voucher).
/// Only a bridge transaction that exited 0 is settled; an existing voucher or
/// a failed callback goes on to the voucher's own callback.
pub async fn after_wallet_tx(
    io: &dyn WalletRead,
    id: &DepositIdentity,
    wallet_tx: &TxHash,
) -> Result<AttemptFate, RelayerError> {
    let Some(bridge) = io.bridge_tx(wallet_tx).await? else {
        return Ok(AttemptFate::InDoubt {
            reason: format!(
                "the bridge transaction that takes the message of wallet transaction {} is not \
                 visible yet",
                hex::encode(wallet_tx)
            ),
        });
    };
    // The success rule of the bridge's child transactions on the external
    // path: neither aborted nor a non-zero exit code.
    if bridge.aborted || bridge.exit_code.unwrap_or(0) != 0 {
        return Ok(AttemptFate::BridgeRefused {
            exit_code: bridge.exit_code,
            reason: format!(
                "the bridge refused the wallet's message in transaction {} (exit_code={:?}, \
                 aborted={})",
                hex::encode(bridge.hash),
                bridge.exit_code,
                bridge.aborted
            ),
        });
    }
    let seen = match io.settle(&bridge.hash).await? {
        None => {
            return Ok(AttemptFate::InDoubt {
                reason: format!(
                    "the bridge transaction {} exited 0, but its voucher deploy and callback are \
                     not both visible yet",
                    hex::encode(bridge.hash)
                ),
            })
        },
        Some(Settled::Credited) => {
            return Ok(AttemptFate::Credited {
                bridge_tx: bridge.hash,
            })
        },
        Some(Settled::VoucherNotDeployed {
            reason,
        }) => {
            return Ok(AttemptFate::VoucherNotDeployed {
                reason,
            })
        },
        Some(Settled::CallbackFailed) => "a voucher whose callback failed",
        Some(Settled::VoucherExisted) => "a voucher deployed before",
    };
    match voucher_outcome(io, id).await? {
        // The transactions show a voucher the account state does not: no
        // verdict until the two agree.
        VoucherOutcome::Absent => Ok(AttemptFate::InDoubt {
            reason: format!(
                "the bridge transaction {} shows {seen}, but the voucher account is not active",
                hex::encode(bridge.hash)
            ),
        }),
        outcome => Ok(AttemptFate::Voucher(outcome)),
    }
}

/// Reconciles a saved attempt, after a restart or while its outcome is in
/// doubt, with a reader alone: no signed message and no keys. The wallet's
/// transaction is looked for in the history of the wallet saved with the
/// attempt. Found, it goes to [`after_wallet_tx`]; the node puts no aborted
/// transaction of an external message in a block, so a transaction found is
/// one the wallet completed. Not found, the attempt stays in doubt unless its
/// absence is confirmed: the message's expiry alone proves nothing, since the
/// wallet may have run it before then and the index may not show it yet.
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
    if let Some(wallet_tx) = io.wallet_tx(&attempt.wallet, &attempt.message_id).await? {
        return after_wallet_tx(io, id, &wallet_tx).await;
    }
    if io.absence_confirmed(attempt).await? {
        return Ok(AttemptFate::AbsenceConfirmed);
    }
    Ok(AttemptFate::InDoubt {
        reason: format!(
            "message {} of wallet {} is not in this node's index, and its absence is not confirmed",
            attempt.message_id, attempt.wallet
        ),
    })
}

/// The text for the bridge owner when the voucher's callback failed: the
/// deposit, the payout the callback carried and the recovery function by
/// token. It states what was observed; it cannot tell whether the deposit was
/// paid out by hand already, and says so.
pub fn recovery_message(d: &RecoveryDetails) -> String {
    let network = match supported_deposit_chain_name(d.chain_id) {
        Some(name) => format!("chain {} ({name})", d.chain_id),
        None => format!("chain {}", d.chain_id),
    };
    let function = mint_function(d);
    let (token, call) = if d.usdc {
        (
            format!("USDC (EVM token {})", d.evm_token),
            format!(
                "{function}(recipient, value, nonce, chainId) with that recipient, value {}, \
                 chainId {} and",
                d.amount, d.chain_id
            ),
        )
    } else {
        (
            format!("EVM token {}", d.evm_token),
            format!(
                "{function}(recipient, value, nonce, chainId, tokenId) with that recipient, value \
                 {}, chainId {}, the tokenId the bridge registered for that token on that chain \
                 and",
                d.amount, d.chain_id
            ),
        )
    };
    format!(
        "The voucher's callback failed. Before minting, check the record of recovery mints for an \
         earlier manual payout of this deposit. The callback minted nothing, and a new \
         finalizeDeposit cannot mint for this deposit: its voucher is spent. A recovery mint does \
         not record the depositId, so this message reads the same after a payout. Network, EVM \
         bridge and depositId find the deposit in that record and key a new entry: {network}, EVM \
         bridge {}, depositId {}. The callback carried recipient {}, amount {} in the token's \
         smallest unit, of {token}. Recovery function: {call} nonce one above the bridge's \
         current mint nonce.",
        d.evm_bridge, d.deposit_id, d.recipient, d.amount,
    )
}

/// The bridge owner's recovery mint for the token the callback carried.
pub fn mint_function(d: &RecoveryDetails) -> &'static str {
    if d.usdc {
        "mintAndSendBridged"
    } else {
        "mintAndSendTokenBridged"
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address, Bytes, B256};
    use deposit_receipt::MAX_MESSAGE_BASE64;

    use super::*;
    use crate::wallet::{
        fake::{FakeWalletIo, FakeWalletRead},
        BridgeTx, Callback, LocalRun,
    };

    const WALLET_A: &str = "0:aa::bb";
    const WALLET_B: &str = "0:cc::dd";
    const WALLET_TX: TxHash = [0x11; 32];
    const BRIDGE_TX: TxHash = [0x22; 32];
    const CHAIN_ID: u64 = 11_155_111;
    const DEPOSIT_ID: u64 = 7;

    fn evm_bridge() -> Address {
        Address::repeat_byte(0x32)
    }

    fn id() -> DepositIdentity {
        DepositIdentity {
            deposit_id: U256::from(DEPOSIT_ID),
            contract_addr: U256::from_be_slice(evm_bridge().as_slice()),
            chain_id: U256::from(CHAIN_ID),
        }
    }

    /// Over the gas credit, within a transaction: a wallet-path deposit.
    fn witness() -> DepositWitness {
        let w = DepositWitness {
            chain_id: CHAIN_ID,
            block_number: 1,
            block_hash: B256::repeat_byte(0xcd),
            header: Bytes::from(vec![0xf9; 600]),
            tx_index: 0,
            receipt_proof: vec![Bytes::from(vec![0xf8; 100])],
            log_index: 300,
        };
        assert!(w.needs_wallet());
        w
    }

    /// What the voucher's callback carried: none of it is in the witness.
    fn usdc_details() -> RecoveryDetails {
        RecoveryDetails {
            chain_id: CHAIN_ID,
            evm_bridge: evm_bridge(),
            deposit_id: DEPOSIT_ID,
            recipient: format!("0:{}", "77".repeat(32)),
            amount: 1_000_000,
            evm_token: Address::repeat_byte(0x1c),
            usdc: true,
        }
    }

    fn other_token_details() -> RecoveryDetails {
        RecoveryDetails {
            usdc: false,
            evm_token: Address::repeat_byte(0x5e),
            ..usdc_details()
        }
    }

    fn callback(success: bool) -> Callback {
        Callback {
            success,
            details: usdc_details(),
        }
    }

    fn signed() -> SignedSend {
        SignedSend {
            boc_base64: "A".repeat(1_000),
            message_id: "ab".repeat(32),
            expire_unix: 2_000_000,
            value: witness().wallet_value(),
        }
    }

    fn attempt(wallet: &str) -> WalletAttempt {
        WalletAttempt {
            deposit_id: DEPOSIT_ID,
            message_id: signed().message_id,
            expire_unix: 2_000_000,
            wallet: wallet.to_owned(),
            reserved_unix: 1_999_000,
            sent: true,
        }
    }

    fn bridge_tx(aborted: bool, exit_code: Option<i32>) -> BridgeTx {
        BridgeTx {
            hash: BRIDGE_TX,
            aborted,
            exit_code,
        }
    }

    fn refused(exit_code: i32) -> LocalRun {
        LocalRun {
            ok: false,
            exit_code: Some(exit_code),
        }
    }

    fn accepted() -> SendAnswer {
        SendAnswer::Accepted {
            tx_hash: "ee".repeat(32),
        }
    }

    /// Scripts a wallet whose message the node took, whose transaction showed
    /// and whose bridge transaction exited 0.
    fn sent_and_taken(io: &FakeWalletIo) {
        io.answer_await_sent(Ok(Some(WALLET_TX)))
            .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))));
    }

    async fn run_prepare(
        script: fn(&FakeWalletIo),
    ) -> (Result<Prepared, RelayerError>, Vec<&'static str>) {
        let io = FakeWalletIo::new(WALLET_A);
        script(&io);
        let result = prepare(&io, &id(), &witness()).await;
        (result, io.calls())
    }

    #[tokio::test]
    async fn prepare_runs_its_five_checks_in_order_and_stops_at_the_first_refusal() {
        let io = FakeWalletIo::new(WALLET_A);
        let w = witness();
        let Prepared::Ready(msg) = prepare(&io, &id(), &w).await.unwrap() else {
            panic!("every check passes");
        };
        assert_eq!(io.calls(), [
            "voucher_active",
            "dry_run_bridge",
            "sign",
            "dry_run_wallet"
        ]);
        let value = w.wallet_value().to_string();
        assert_eq!(io.args("dry_run_bridge"), [value.as_str()]);
        assert_eq!(io.args("sign"), [value.as_str()]);
        assert_eq!(io.args("dry_run_wallet"), [msg.message_id.as_str()]);
        assert!(io.sent_message_ids().is_empty());

        let (got, calls) = run_prepare(|io| {
            io.answer_voucher_active(Ok(true))
                .answer_voucher_callback(Ok(Some(callback(true))));
        })
        .await;
        assert_eq!(
            got.unwrap(),
            Prepared::VoucherExists(VoucherOutcome::Credited)
        );
        assert_eq!(calls, ["voucher_active", "voucher_callback"]);

        let (got, calls) = run_prepare(|io| {
            io.answer_dry_run_bridge(Ok(refused(231)));
        })
        .await;
        assert!(matches!(got.unwrap(), Prepared::BridgeRefused { .. }));
        assert_eq!(calls, ["voucher_active", "dry_run_bridge"]);

        let (got, calls) = run_prepare(|io| {
            io.answer_sign(Ok(SignedSend {
                boc_base64: "A".repeat(MAX_MESSAGE_BASE64 + 1),
                ..signed()
            }));
        })
        .await;
        assert!(matches!(got.unwrap(), Prepared::TooLarge { .. }));
        assert_eq!(calls, ["voucher_active", "dry_run_bridge", "sign"]);

        let (got, calls) = run_prepare(|io| {
            io.answer_dry_run_wallet(Ok(refused(100)));
        })
        .await;
        assert!(matches!(got.unwrap(), Prepared::WalletShort { .. }));
        assert_eq!(calls, [
            "voucher_active",
            "dry_run_bridge",
            "sign",
            "dry_run_wallet"
        ]);
    }

    #[tokio::test]
    async fn an_unreadable_voucher_stops_prepare_with_an_error() {
        let (got, calls) = run_prepare(|io| {
            io.answer_voucher_active(Err("the voucher account could not be read"));
        })
        .await;
        assert!(got.is_err());
        assert_eq!(calls, ["voucher_active"]);

        // A voucher that is there but whose callback cannot be read stops it
        // too: neither dry run follows.
        let (got, calls) = run_prepare(|io| {
            io.answer_voucher_active(Ok(true))
                .answer_voucher_callback(Err("the voucher's history could not be read"));
        })
        .await;
        assert!(got.is_err());
        assert_eq!(calls, ["voucher_active", "voucher_callback"]);
    }

    #[tokio::test]
    async fn a_bridge_dry_run_refusal_signs_nothing() {
        let (got, calls) = run_prepare(|io| {
            io.answer_dry_run_bridge(Ok(refused(231)));
        })
        .await;
        assert_eq!(got.unwrap(), Prepared::BridgeRefused {
            exit_code: Some(231)
        });
        assert_eq!(calls, ["voucher_active", "dry_run_bridge"]);

        let (got, calls) = run_prepare(|io| {
            io.answer_dry_run_bridge(Err("the bridge account could not be read"));
        })
        .await;
        assert!(got.is_err());
        assert_eq!(calls, ["voucher_active", "dry_run_bridge"]);
    }

    #[tokio::test]
    async fn a_message_over_64000_characters_is_too_large() {
        let (got, calls) = run_prepare(|io| {
            io.answer_sign(Ok(SignedSend {
                boc_base64: "A".repeat(64_001),
                ..signed()
            }));
        })
        .await;
        let Prepared::TooLarge {
            reason,
        } = got.unwrap()
        else {
            panic!("64,001 characters are over the limit");
        };
        assert!(reason.contains("64001"), "{reason}");
        assert_eq!(calls, ["voucher_active", "dry_run_bridge", "sign"]);

        let (got, calls) = run_prepare(|io| {
            io.answer_sign(Ok(SignedSend {
                boc_base64: "A".repeat(64_000),
                ..signed()
            }));
        })
        .await;
        assert!(matches!(got.unwrap(), Prepared::Ready(_)));
        assert_eq!(calls.last(), Some(&"dry_run_wallet"));

        let (got, calls) = run_prepare(|io| {
            io.answer_sign(Err("the key could not sign"));
        })
        .await;
        assert!(got.is_err());
        assert_eq!(calls, ["voucher_active", "dry_run_bridge", "sign"]);
    }

    #[tokio::test]
    async fn a_wallet_dry_run_refusal_is_wallet_short() {
        let (got, _) = run_prepare(|io| {
            io.answer_dry_run_wallet(Ok(refused(100)));
        })
        .await;
        let Prepared::WalletShort {
            reason,
        } = got.unwrap()
        else {
            panic!("the wallet's run failed");
        };
        assert!(reason.contains("100"), "{reason}");

        let (got, calls) = run_prepare(|io| {
            io.answer_dry_run_wallet(Err("the wallet account could not be read"));
        })
        .await;
        assert!(got.is_err());
        assert_eq!(calls.last(), Some(&"dry_run_wallet"));
    }

    #[tokio::test]
    async fn an_aborted_answer_ends_the_attempt_without_waiting_for_a_transaction() {
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        let answer = SendAnswer::WalletRefused {
            reason: "aborted = true".to_owned(),
        };
        let fate = after_send(&io, &id(), &signed(), answer).await.unwrap();
        assert_eq!(fate, AttemptFate::WalletRefused {
            reason: "aborted = true".to_owned()
        });
        assert!(io.calls().is_empty(), "{:?}", io.calls());
    }

    #[tokio::test]
    async fn a_duplicate_message_answer_leaves_the_attempt_in_doubt() {
        for code in ["DUPLICATE_MESSAGE", "MESSAGE_EXPIRED"] {
            let io = FakeWalletIo::new(WALLET_A);
            sent_and_taken(&io);
            let answer = SendAnswer::InDoubt {
                reason: code.to_owned(),
            };
            let fate = after_send(&io, &id(), &signed(), answer).await.unwrap();
            assert_eq!(fate, AttemptFate::InDoubt {
                reason: code.to_owned()
            });
            assert!(io.calls().is_empty(), "{:?}", io.calls());
        }
    }

    #[tokio::test]
    async fn a_queue_overflow_answer_is_not_taken() {
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        let answer = SendAnswer::NotTaken {
            reason: "QUEUE_OVERFLOW".to_owned(),
        };
        let fate = after_send(&io, &id(), &signed(), answer).await.unwrap();
        assert_eq!(fate, AttemptFate::NotTaken {
            reason: "QUEUE_OVERFLOW".to_owned()
        });
        assert!(io.calls().is_empty(), "{:?}", io.calls());
    }

    #[tokio::test]
    async fn a_refused_bridge_transaction_is_not_settled() {
        // Paused after the dry run: aborted with the bridge's code. A non-zero
        // exit code is a refusal even where the transaction is not marked
        // aborted.
        for tx in [bridge_tx(true, Some(231)), bridge_tx(false, Some(231))] {
            let io = FakeWalletIo::new(WALLET_A);
            io.answer_await_sent(Ok(Some(WALLET_TX)))
                .answer_bridge_tx(Ok(Some(tx)))
                .answer_settle(Ok(Some(Settled::Credited)));
            let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
            assert!(
                matches!(fate, AttemptFate::BridgeRefused {
                    exit_code: Some(231),
                    ..
                }),
                "{fate:?}"
            );
            assert_eq!(io.calls(), ["await_sent", "bridge_tx"]);
        }
    }

    #[tokio::test]
    async fn a_credited_send_is_credited() {
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        io.answer_settle(Ok(Some(Settled::Credited)));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert_eq!(fate, AttemptFate::Credited {
            bridge_tx: BRIDGE_TX
        });
        assert_eq!(io.args("bridge_tx"), [hex::encode(WALLET_TX)]);
        assert_eq!(io.args("settle"), [hex::encode(BRIDGE_TX)]);

        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        io.answer_settle(Ok(Some(Settled::VoucherNotDeployed {
            reason: "cell underflow".to_owned(),
        })));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert_eq!(fate, AttemptFate::VoucherNotDeployed {
            reason: "cell underflow".to_owned()
        });
    }

    #[tokio::test]
    async fn an_accepted_send_waits_for_the_wallet_transaction_before_the_bridges() {
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        io.answer_send(accepted())
            .answer_settle(Ok(Some(Settled::Credited)));
        let msg = signed();
        let answer = io.send(&msg).await;
        let fate = after_send(&io, &id(), &msg, answer).await.unwrap();
        assert!(matches!(fate, AttemptFate::Credited { .. }), "{fate:?}");
        assert_eq!(io.calls(), ["send", "await_sent", "bridge_tx", "settle"]);
        assert_eq!(io.args("await_sent"), [format!(
            "{} {}",
            msg.message_id,
            "ee".repeat(32)
        )]);
        assert_eq!(io.sent_message_ids(), [msg.message_id]);
    }

    #[tokio::test]
    async fn an_accepted_send_whose_transaction_never_shows_is_in_doubt() {
        let io = FakeWalletIo::new(WALLET_A);
        io.answer_await_sent(Ok(None));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
        assert_eq!(io.calls(), ["await_sent"]);

        // The wallet's transaction shows, the bridge's does not yet.
        let io = FakeWalletIo::new(WALLET_A);
        io.answer_await_sent(Ok(Some(WALLET_TX)))
            .answer_bridge_tx(Ok(None));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
        assert_eq!(io.calls(), ["await_sent", "bridge_tx"]);

        // The bridge exited 0, the voucher's verdict is not visible yet.
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        io.answer_settle(Ok(None));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
        assert_eq!(io.calls(), ["await_sent", "bridge_tx", "settle"]);

        // Each read after the send that fails is an error, never a verdict.
        for script in [
            (|io: &FakeWalletIo| {
                io.answer_await_sent(Err("waiting failed"));
            }) as fn(&FakeWalletIo),
            |io| {
                io.answer_await_sent(Ok(Some(WALLET_TX)))
                    .answer_bridge_tx(Err("no index"));
            },
            |io| {
                sent_and_taken(io);
                io.answer_settle(Err("no index"));
            },
        ] {
            let io = FakeWalletIo::new(WALLET_A);
            script(&io);
            assert!(after_send(&io, &id(), &signed(), accepted()).await.is_err());
        }
    }

    #[tokio::test]
    async fn resolve_needs_only_a_reader() {
        let read = FakeWalletRead::new();
        read.answer_wallet_tx(Ok(Some(WALLET_TX)))
            .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))))
            .answer_settle(Ok(Some(Settled::Credited)));
        let fate = resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap();
        assert_eq!(fate, AttemptFate::Credited {
            bridge_tx: BRIDGE_TX
        });
        assert_eq!(read.calls(), ["wallet_tx", "bridge_tx", "settle"]);
    }

    #[tokio::test]
    async fn a_failed_callback_after_our_send_carries_the_callbacks_details() {
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        io.answer_settle(Ok(Some(Settled::CallbackFailed)))
            .answer_voucher_active(Ok(true))
            .answer_voucher_callback(Ok(Some(callback(false))));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert_eq!(
            fate,
            AttemptFate::Voucher(VoucherOutcome::CallbackFailed(usdc_details()))
        );
        assert_eq!(io.calls(), [
            "await_sent",
            "bridge_tx",
            "settle",
            "voucher_active",
            "voucher_callback"
        ]);
    }

    #[tokio::test]
    async fn exit_51_is_judged_by_the_vouchers_own_callback() {
        for (found, want) in [
            (
                Some(callback(true)),
                AttemptFate::Voucher(VoucherOutcome::Credited),
            ),
            (
                Some(callback(false)),
                AttemptFate::Voucher(VoucherOutcome::CallbackFailed(usdc_details())),
            ),
            (None, AttemptFate::Voucher(VoucherOutcome::Unconfirmed)),
        ] {
            let io = FakeWalletIo::new(WALLET_A);
            sent_and_taken(&io);
            io.answer_settle(Ok(Some(Settled::VoucherExisted)))
                .answer_voucher_active(Ok(true))
                .answer_voucher_callback(Ok(found));
            let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
            assert_eq!(fate, want);
            assert_eq!(io.args("voucher_callback"), [DEPOSIT_ID.to_string()]);
        }

        // Exit 51 with no active voucher contradicts itself: no verdict.
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        io.answer_settle(Ok(Some(Settled::VoucherExisted)))
            .answer_voucher_active(Ok(false));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
    }

    #[tokio::test]
    async fn resolve_finds_a_transaction_that_was_indexed_after_expire() {
        let read = FakeWalletRead::new();
        read.answer_wallet_tx(Ok(None))
            .answer_wallet_tx(Ok(Some(WALLET_TX)))
            .answer_absence_confirmed(Ok(false))
            .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))))
            .answer_settle(Ok(Some(Settled::Credited)));
        let expired = attempt(WALLET_A);

        let first = resolve(&read, &id(), &expired).await.unwrap();
        assert!(matches!(first, AttemptFate::InDoubt { .. }), "{first:?}");
        let second = resolve(&read, &id(), &expired).await.unwrap();
        assert_eq!(second, AttemptFate::Credited {
            bridge_tx: BRIDGE_TX
        });
        assert_eq!(read.calls(), [
            "wallet_tx",
            "absence_confirmed",
            "wallet_tx",
            "bridge_tx",
            "settle"
        ]);
    }

    #[tokio::test]
    async fn resolve_without_a_transaction_is_in_doubt_until_absence_is_confirmed() {
        let read = FakeWalletRead::new();
        read.answer_absence_confirmed(Ok(false))
            .answer_absence_confirmed(Ok(true));
        let saved = attempt(WALLET_A);
        let fate = resolve(&read, &id(), &saved).await.unwrap();
        assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
        assert_eq!(
            resolve(&read, &id(), &saved).await.unwrap(),
            AttemptFate::AbsenceConfirmed
        );
        assert_eq!(read.calls(), [
            "wallet_tx",
            "absence_confirmed",
            "wallet_tx",
            "absence_confirmed"
        ]);

        let read = FakeWalletRead::new();
        read.answer_absence_confirmed(Err("the history could not be read"));
        assert!(resolve(&read, &id(), &saved).await.is_err());

        let read = FakeWalletRead::new();
        read.answer_wallet_tx(Err("the history could not be read"))
            .answer_absence_confirmed(Ok(true));
        assert!(resolve(&read, &id(), &saved).await.is_err());
        assert_eq!(read.calls(), ["wallet_tx"]);
    }

    #[tokio::test]
    async fn resolve_asks_the_history_of_the_wallet_saved_with_the_attempt() {
        let io = FakeWalletIo::new(WALLET_B);
        assert_eq!(io.wallet(), WALLET_B);
        let saved = attempt(WALLET_A);
        resolve(&io, &id(), &saved).await.unwrap();
        let asked = format!("{WALLET_A} {}", saved.message_id);
        assert_eq!(io.args("wallet_tx"), [asked.as_str()]);
        assert_eq!(io.args("absence_confirmed"), [asked.as_str()]);
    }

    #[tokio::test]
    async fn resolve_refuses_an_attempt_of_another_deposit() {
        let read = FakeWalletRead::new();
        read.answer_wallet_tx(Ok(Some(WALLET_TX)));
        let other = WalletAttempt {
            deposit_id: DEPOSIT_ID + 1,
            ..attempt(WALLET_A)
        };
        assert!(resolve(&read, &id(), &other).await.is_err());
        assert!(read.calls().is_empty());
    }

    #[tokio::test]
    async fn an_existing_voucher_is_credited_failed_or_unconfirmed() {
        let read = FakeWalletRead::new();
        assert_eq!(
            voucher_outcome(&read, &id()).await.unwrap(),
            VoucherOutcome::Absent
        );
        assert_eq!(read.calls(), ["voucher_active"]);

        for (found, want) in [
            (Some(callback(true)), VoucherOutcome::Credited),
            (
                Some(callback(false)),
                VoucherOutcome::CallbackFailed(usdc_details()),
            ),
            (None, VoucherOutcome::Unconfirmed),
        ] {
            let read = FakeWalletRead::new();
            read.answer_voucher_active(Ok(true))
                .answer_voucher_callback(Ok(found));
            assert_eq!(voucher_outcome(&read, &id()).await.unwrap(), want);
            assert_eq!(read.calls(), ["voucher_active", "voucher_callback"]);
        }

        let read = FakeWalletRead::new();
        read.answer_voucher_active(Err("unreadable"));
        assert!(voucher_outcome(&read, &id()).await.is_err());
        let read = FakeWalletRead::new();
        read.answer_voucher_active(Ok(true))
            .answer_voucher_callback(Err("unreadable"));
        assert!(voucher_outcome(&read, &id()).await.is_err());
    }

    #[tokio::test]
    async fn a_callback_that_names_another_deposit_is_an_error() {
        let others = [
            RecoveryDetails {
                deposit_id: DEPOSIT_ID + 1,
                ..usdc_details()
            },
            RecoveryDetails {
                chain_id: 1,
                ..usdc_details()
            },
            RecoveryDetails {
                evm_bridge: Address::repeat_byte(0x33),
                ..usdc_details()
            },
        ];
        for details in others {
            for success in [true, false] {
                let read = FakeWalletRead::new();
                read.answer_voucher_active(Ok(true))
                    .answer_voucher_callback(Ok(Some(Callback {
                        success,
                        details: details.clone(),
                    })));
                assert!(voucher_outcome(&read, &id()).await.is_err());
            }
        }
    }

    #[tokio::test]
    async fn the_flow_futures_are_send() {
        fn send<F: std::future::Future + Send>(f: F) -> F {
            f
        }
        let io = FakeWalletIo::new(WALLET_A);
        let w = witness();
        send(prepare(&io, &id(), &w)).await.unwrap();
        send(after_send(&io, &id(), &signed(), accepted()))
            .await
            .unwrap();
        send(resolve(&io, &id(), &attempt(WALLET_A))).await.unwrap();
        send(voucher_outcome(&io, &id())).await.unwrap();
    }

    #[test]
    fn the_recovery_message_names_the_function_by_token_and_asks_for_the_operators_record() {
        let m = recovery_message(&usdc_details());
        assert!(m.starts_with(
            "The voucher's callback failed. Before minting, check the record of recovery mints \
             for an earlier manual payout of this deposit."
        ));
        assert!(m.contains("mintAndSendBridged") && m.contains("record of recovery mints"));
        assert!(!m.contains("UsdcMinted") && !m.to_lowercase().contains("event"));
        assert!(m.contains("depositId") && m.contains("0x"));
        assert!(recovery_message(&other_token_details()).contains("mintAndSendTokenBridged"));

        let d = usdc_details();
        for printed in [
            CHAIN_ID.to_string(),
            d.evm_bridge.to_string(),
            d.recipient.clone(),
            d.amount.to_string(),
        ] {
            assert!(m.contains(&printed), "{printed} is missing from: {m}");
        }
        assert!(m.contains(&format!("depositId {DEPOSIT_ID}")), "{m}");
        assert!(!m.contains("mintAndSendTokenBridged"), "{m}");
        let other = recovery_message(&other_token_details());
        assert!(!other.to_lowercase().contains("event"), "{other}");
        assert_eq!(mint_function(&usdc_details()), "mintAndSendBridged");
        assert_eq!(
            mint_function(&other_token_details()),
            "mintAndSendTokenBridged"
        );
    }
}
