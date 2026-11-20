//! How the Acki Nacki bridge refuses `finalizeDeposit`, and what the CLI
//! does about each refusal.
//!
//! Codes raised before `tvm.accept()` reject the external message: there
//! is no transaction, and the code arrives in the send error. Codes
//! raised after it are a transaction with that exit code.

/// The deposit amount is zero.
pub const ERR_ZERO_AMOUNT: i32 = 204;
/// The amount does not fit the bridge's accounting.
pub const ERR_OVERFLOW: i32 = 214;
/// The source chain or EVM bridge is not trusted by the bridge.
pub const ERR_UNSUPPORTED_SRC_CHAIN: i32 = 222;
/// The bridge does not know the anchored block yet.
pub const ERR_UNKNOWN_BLOCK: i32 = 224;
/// The recipient is the zero address.
pub const ERR_ZERO_RECIPIENT: i32 = 230;
/// Deposits are paused.
pub const ERR_PAUSED: i32 = 231;
/// The proven amount exceeds the per-transfer ceiling.
pub const ERR_TRANSFER_TOO_LARGE: i32 = 234;
/// The source chain has no remaining deposit capacity.
pub const ERR_TVL_CAP: i32 = 235;
/// The proven log is not the bridge's `Deposit` in the shape it reads.
pub const ERR_NOT_DEPOSIT_LOG: i32 = 244;
/// The receipt proof does not prove a receipt of the block: a node too
/// short (300), not RLP (301), not hashing to its parent's reference
/// (302), off the transaction's path (303), inlined (304), or the path
/// ends without the receipt (305).
pub const ERR_RECEIPT_PROOF: std::ops::RangeInclusive<i32> = 300..=305;
/// The receipt has no log at the `logIndex` sent.
pub const ERR_NO_LOG: i32 = 307;
/// The proven receipt is of a transaction that failed.
pub const ERR_TX_FAILED: i32 = 308;
/// The message expiry is too far ahead of the chain's clock.
pub const ERR_MESSAGE_WITH_HUGE_EXPIREAT: i32 = 401;

/// The outcome of sending `finalizeDeposit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizeSend {
    /// The node refused the external message; no transaction exists.
    Rejected {
        /// The exit code from the structured error data, if any.
        exit_code: Option<i32>,
        /// The error text.
        message: String,
    },
    /// The message ran as a transaction.
    Executed {
        /// The transaction id.
        tx_id: String,
        /// The compute or action phase aborted.
        aborted: bool,
        /// The exit code of the transaction, if known.
        exit_code: Option<i32>,
    },
    /// The send may or may not have reached the network.
    Unknown {
        /// The error text.
        message: String,
    },
    /// A local failure before anything left the process (for example an
    /// encoding error): the send is not in doubt.
    NotSent {
        /// The error text.
        message: String,
    },
    /// The encoded external message is longer than one request can carry:
    /// nothing left the process, and the same deposit encodes to the same
    /// length every time.
    TooLarge {
        /// The reason, as [`crate::deposit::limits::Unfinalizable`] states it.
        message: String,
    },
}

/// What the driver does after a send outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reaction {
    /// Deposits are paused: wait and send again.
    WaitPaused,
    /// Capacity becomes available after withdrawals on this chain.
    WaitCapacity,
    /// The anchored block is not known yet: wait for the next anchor.
    BackToAnchor,
    /// Final refusal.
    Refused {
        /// The bridge exit code.
        code: i32,
        /// What the operator should do about it.
        hint: &'static str,
    },
    /// The message was accepted: confirm the credit.
    ToCredit,
    /// Nothing final is known: send again.
    Retry,
    /// Nothing left the process; terminal, never retried and never
    /// treated as a send in doubt.
    NotSent {
        /// The error text.
        message: String,
    },
    /// The message cannot be sent at its size, now or later; terminal.
    TooLarge {
        /// The reason, as [`crate::deposit::limits::Unfinalizable`] states it.
        message: String,
    },
}

/// The reaction to a bridge exit code.
fn by_code(code: i32) -> Reaction {
    match code {
        ERR_PAUSED => Reaction::WaitPaused,
        ERR_TVL_CAP => Reaction::WaitCapacity,
        ERR_MESSAGE_WITH_HUGE_EXPIREAT => Reaction::Refused {
            code,
            hint: "message expiry is outside the bridge's five-minute window; check clock \
                   synchronization, then resume with the same work directory",
        },
        ERR_TRANSFER_TOO_LARGE => Reaction::Refused {
            code,
            hint: "the proven deposit exceeds the per-transfer ceiling; keep the work directory \
                   and contact the bridge operator",
        },
        ERR_UNKNOWN_BLOCK => Reaction::BackToAnchor,
        ERR_UNSUPPORTED_SRC_CHAIN => Reaction::Refused {
            code,
            hint: "the bridge no longer trusts this chain and EVM bridge (the allowlist was \
                   changed or wiped by a code upgrade); resume with --resume once its owner \
                   restores it",
        },
        ERR_NOT_DEPOSIT_LOG | ERR_NO_LOG | ERR_TX_FAILED => Reaction::Refused {
            code,
            hint: "the bridge does not read the proven log as a successful deposit of the EVM \
                   bridge, so it cannot be finalized from its receipt; sending it again gives the \
                   same answer. Keep the work directory and report it to the bridge operator",
        },
        c if ERR_RECEIPT_PROOF.contains(&c) => Reaction::Refused {
            code,
            hint: "the bridge rejected the receipt proof against the block's receiptsRoot; \
                   sending it again gives the same answer. Keep the work directory (its \
                   receipt_proof.json) and report it to the bridge operator",
        },
        ERR_OVERFLOW | ERR_ZERO_AMOUNT | ERR_ZERO_RECIPIENT => Reaction::Refused {
            code,
            hint: "unreachable after the CLI's own checks: report it as a bug with the work \
                   directory",
        },
        _ => Reaction::Refused {
            code,
            hint: "unexpected bridge exit code; report it with the work directory",
        },
    }
}

/// The reaction to a send outcome.
pub fn react(s: &FinalizeSend) -> Reaction {
    match s {
        FinalizeSend::Rejected {
            exit_code: Some(c),
            ..
        } => by_code(*c),
        FinalizeSend::Rejected {
            exit_code: None, ..
        }
        | FinalizeSend::Unknown {
            ..
        } => Reaction::Retry,
        FinalizeSend::NotSent {
            message,
        } => Reaction::NotSent {
            message: message.clone(),
        },
        FinalizeSend::TooLarge {
            message,
        } => Reaction::TooLarge {
            message: message.clone(),
        },
        FinalizeSend::Executed {
            aborted: false,
            exit_code: Some(0) | None,
            ..
        } => Reaction::ToCredit,
        FinalizeSend::Executed {
            exit_code: Some(c),
            ..
        } if *c != 0 => by_code(*c),
        FinalizeSend::Executed {
            ..
        } => Reaction::Retry,
    }
}

/// The exit code a `tvm_client` error carries in its data. Only the
/// structured fields: a code quoted inside a message is not trusted.
pub fn exit_code_from_sdk(data: &serde_json::Value) -> Option<i32> {
    data.get("exit_code")
        .or_else(|| data.pointer("/local_error/data/exit_code"))
        .and_then(|v| v.as_i64())
        .and_then(|v| i32::try_from(v).ok())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rejected(code: i32) -> FinalizeSend {
        FinalizeSend::Rejected {
            exit_code: Some(code),
            message: String::new(),
        }
    }

    fn executed(code: i32) -> FinalizeSend {
        FinalizeSend::Executed {
            tx_id: "ab".into(),
            aborted: true,
            exit_code: Some(code),
        }
    }

    #[test]
    fn the_table_of_refusals() {
        assert_eq!(react(&rejected(231)), Reaction::WaitPaused);
        assert_eq!(react(&rejected(235)), Reaction::WaitCapacity);
        assert!(matches!(react(&rejected(234)), Reaction::Refused {
            code: 234,
            ..
        }));
        for c in [214, 204, 230] {
            assert!(matches!(react(&rejected(c)), Reaction::Refused { code, .. } if code == c));
        }
        assert!(matches!(react(&rejected(222)), Reaction::Refused {
            code: 222,
            ..
        }));
        for c in [244, 300, 301, 302, 303, 304, 305, 307, 308] {
            assert!(
                matches!(react(&executed(c)), Reaction::Refused { code, .. } if code == c),
                "{c}"
            );
        }
        assert_eq!(react(&executed(224)), Reaction::BackToAnchor);
        assert_eq!(
            react(&FinalizeSend::Executed {
                tx_id: "ab".into(),
                aborted: false,
                exit_code: Some(0)
            }),
            Reaction::ToCredit
        );
    }

    #[test]
    fn nothing_without_a_code_is_final() {
        assert_eq!(
            react(&FinalizeSend::Rejected {
                exit_code: None,
                message: "timeout".into()
            }),
            Reaction::Retry
        );
        assert_eq!(
            react(&FinalizeSend::Unknown {
                message: "reset".into()
            }),
            Reaction::Retry
        );
    }

    #[test]
    fn a_local_failure_before_sending_is_terminal_not_retried() {
        let r = react(&FinalizeSend::NotSent {
            message: "encode failed".into(),
        });
        assert_eq!(r, Reaction::NotSent {
            message: "encode failed".into()
        });
        assert_ne!(r, Reaction::Retry);
    }

    #[test]
    fn the_code_is_read_from_the_error_data_not_its_text() {
        assert_eq!(exit_code_from_sdk(&json!({ "exit_code": 231 })), Some(231));
        assert_eq!(
            exit_code_from_sdk(&json!({ "local_error": { "data": { "exit_code": 222 } } })),
            Some(222)
        );
        assert_eq!(
            exit_code_from_sdk(&json!({ "message": "exit_code=244" })),
            None
        );
    }

    #[test]
    fn hints_never_name_setters_the_bridge_does_not_have() {
        for c in [214, 204, 222, 230, 244, 302, 308] {
            if let Reaction::Refused {
                hint, ..
            } = react(&rejected(c))
            {
                for ghost in ["setExpectedBridge", "attestBlockHash", "setMintCap"] {
                    assert!(!hint.contains(ghost), "{c}: {hint}");
                }
            }
        }
    }
}
