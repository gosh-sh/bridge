//! What the Acki Nacki bridge needs to finalize a deposit from its receipt.
//!
//! `finalizeDeposit(chainId, header, txIndex, receiptProof, logIndex)`
//! proves the receipt of transaction `txIndex` against the block's
//! `receiptsRoot` and reads log `logIndex` of that receipt (counted within
//! the receipt). Both indices are `uint16`. The receipt must be a success,
//! and the log the bridge's `Deposit` in its one shape: three topics and
//! four data words. The bridge checks all of that before it accepts the
//! external message, so the check has to fit the gas such a message may
//! spend first ([`deposit_receipt::AN_GAS_CREDIT`]).

/// Why the bridge cannot finalize a deposit from its receipt. Final: the
/// same receipt gives the same answer every time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unfinalizable {
    /// The transaction failed.
    Failed,
    /// The log is not the bridge's `Deposit` in the shape the bridge reads.
    NotDepositLog {
        /// What is wrong with it.
        reason: String,
    },
    /// The transaction's position in its block, or the log's position in
    /// its receipt, does not fit the bridge's `uint16`.
    IndexTooLarge {
        /// `txIndex` or `logIndex`.
        what: &'static str,
        /// The index found.
        value: u64,
    },
    /// Checking the receipt proof takes more gas than an external message
    /// may spend before the bridge accepts it, but fits one transaction:
    /// only an internal message from a wallet can carry it.
    NeedsWallet {
        /// The proof's size and the gas it may take.
        reason: String,
    },
    /// No message this CLI can send finalizes it: the check takes more gas
    /// than one transaction may spend, or the external message is longer
    /// than one request can carry.
    TooLarge {
        /// What is over which limit.
        reason: String,
    },
}

impl std::fmt::Display for Unfinalizable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed => write!(f, "the transaction failed"),
            Self::NotDepositLog {
                reason,
            } => write!(f, "the bridge does not read its log as a deposit: {reason}"),
            Self::IndexTooLarge {
                what,
                value,
            } => write!(
                f,
                "its {what} is {value}; the bridge takes at most {}",
                u16::MAX
            ),
            Self::NeedsWallet {
                reason,
            } => write!(
                f,
                "the bridge cannot accept it from an external message, the only kind this CLI \
                 sends: {reason}. The bridge operator's relayer finalizes such a deposit from its \
                 wallet, or anyone can with `deposit-relayer prove-one` and `deposit-relayer \
                 finalize-one --an-wallet`; whoever sends the wallet's message checks that it \
                 fits one request"
            ),
            Self::TooLarge {
                reason,
            } => write!(f, "no message can finalize it: {reason}"),
        }
    }
}

/// Refuses a transaction index or a receipt-local log index that does not
/// fit the bridge's `uint16`.
pub fn check_indices(tx_index: u64, receipt_log_index: u64) -> Result<(), Unfinalizable> {
    for (what, value) in [("txIndex", tx_index), ("logIndex", receipt_log_index)] {
        if value > u64::from(u16::MAX) {
            return Err(Unfinalizable::IndexTooLarge {
                what,
                value,
            });
        }
    }
    Ok(())
}

/// Refuses a receipt proof the bridge could not check within the gas an
/// external message may spend before the bridge accepts it: one that needs a
/// wallet to send it, or one that no message can carry. A proof within a
/// wallet's gas whose header and nodes alone are longer than a node takes is
/// the second kind: a wallet's message holds those bytes too.
pub fn check_gas(witness: &deposit_receipt::DepositWitness) -> Result<(), Unfinalizable> {
    match witness.gas_path() {
        deposit_receipt::GasPath::External => Ok(()),
        deposit_receipt::GasPath::Wallet => Err(match witness.check_payload_size() {
            Err(reason) => Unfinalizable::TooLarge {
                reason,
            },
            Ok(()) => Unfinalizable::NeedsWallet {
                reason: witness.check_gas().expect_err("over the credit"),
            },
        }),
        deposit_receipt::GasPath::TooMuch => Err(Unfinalizable::TooLarge {
            reason: witness.check_wallet().expect_err("over a transaction"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indices_up_to_u16_max_fit() {
        assert_eq!(check_indices(65_535, 65_535), Ok(()));
        assert_eq!(
            check_indices(65_536, 0),
            Err(Unfinalizable::IndexTooLarge {
                what: "txIndex",
                value: 65_536
            })
        );
        assert_eq!(
            check_indices(0, 65_536),
            Err(Unfinalizable::IndexTooLarge {
                what: "logIndex",
                value: 65_536
            })
        );
    }

    fn witness_at(log_index: u16) -> deposit_receipt::DepositWitness {
        deposit_receipt::DepositWitness {
            chain_id: 1,
            block_number: 1,
            block_hash: Default::default(),
            header: vec![0; 600].into(),
            tx_index: 0,
            receipt_proof: vec![vec![0; 500].into(); 3],
            log_index,
        }
    }

    #[test]
    fn a_proof_over_the_gas_credit_needs_a_wallet_and_one_over_a_transaction_cannot_be_finalized() {
        let fits = witness_at(60);
        assert_eq!(fits.gas_path(), deposit_receipt::GasPath::External);
        assert_eq!(check_gas(&fits), Ok(()));

        let wallet = witness_at(250);
        assert_eq!(wallet.gas_path(), deposit_receipt::GasPath::Wallet);
        let e = check_gas(&wallet).unwrap_err();
        assert!(matches!(e, Unfinalizable::NeedsWallet { .. }), "{e}");
        let text = e.to_string();
        assert!(text.contains("before the bridge accepts it"), "{text}");
        assert!(text.contains("deposit-relayer prove-one"), "{text}");
        assert!(text.contains("finalize-one --an-wallet"), "{text}");
        assert!(text.contains("fits one request"), "{text}");

        let too_much = witness_at(6_000);
        assert_eq!(too_much.gas_path(), deposit_receipt::GasPath::TooMuch);
        let e = check_gas(&too_much).unwrap_err();
        assert!(matches!(e, Unfinalizable::TooLarge { .. }), "{e}");
        assert!(e.to_string().contains("a transaction may spend"), "{e}");
    }

    /// A proof within a wallet's gas and longer than any message a node takes:
    /// a wallet could not send it either, so it is not sent to one.
    #[test]
    fn a_proof_too_long_for_any_message_is_not_sent_to_a_wallet() {
        let long = deposit_receipt::DepositWitness {
            receipt_proof: vec![vec![0; 102_400].into()],
            ..witness_at(0)
        };
        assert_eq!(long.gas_path(), deposit_receipt::GasPath::Wallet);
        let e = check_gas(&long).unwrap_err();
        assert!(matches!(e, Unfinalizable::TooLarge { .. }), "{e}");
        let text = e.to_string();
        assert!(text.starts_with("no message can finalize it"), "{text}");
        assert!(text.contains("characters in base64"), "{text}");
        assert!(!text.contains("finalize-one"), "{text}");
    }

    #[test]
    fn a_message_over_one_request_is_a_proof_no_message_can_carry() {
        let reason = deposit_receipt::check_message_size(deposit_receipt::MAX_MESSAGE_BASE64 + 1)
            .unwrap_err();
        let e = Unfinalizable::TooLarge {
            reason,
        };
        assert!(
            e.to_string().starts_with("no message can finalize it"),
            "{e}"
        );
        assert!(e.to_string().contains("base64"), "{e}");
    }
}
