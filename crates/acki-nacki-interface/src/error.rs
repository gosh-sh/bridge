//! Error types for Acki Nacki operations

use thiserror::Error;

/// Result type for Acki Nacki operations
pub type Result<T> = std::result::Result<T, AckiNackiError>;

/// Errors that can occur during Acki Nacki operations.
///
/// `Clone` is intentionally NOT derived: variants store the underlying error
/// type by string for portability, while still surfacing the original
/// `Display` rendering.
#[derive(Error, Debug)]
pub enum AckiNackiError {
    /// The SDK rejected the message locally, before any broadcast.
    #[error("message expired before broadcast")]
    ExpiredBeforeSend,

    /// The node or the contract refused the transaction, or it aborted.
    /// `exit_code` is the compute-phase exit code the node or the SDK
    /// reported with the failure, `None` when it reported none; the message
    /// is for people and is not read for one.
    #[error("Transaction failed: {message}")]
    TransactionFailed {
        message: String,
        exit_code: Option<i32>,
    },

    /// Transaction not found
    #[error("Transaction not found: {0}")]
    TransactionNotFound(String),

    /// Network error
    #[error("Network error: {0}")]
    NetworkError(String),

    /// The finalized state of the account's thread has no such account.
    /// `thread_id` and `height` name that state when the node reports them.
    #[error("{account} does not exist{}", in_thread(.thread_id.as_deref(), *.height))]
    AccountNotFound {
        /// The account as messages name it: `account <address>`, or what the
        /// caller read it as.
        account: String,
        address: String,
        thread_id: Option<String>,
        height: Option<u64>,
    },

    /// The node has no state to read the account from right now; a read
    /// later may succeed. Block-manager also answers so when every BK it
    /// asks has failed for good, so retries need a bound.
    #[error(
        "the state of {account} is unavailable{}: {message}",
        in_thread(.thread_id.as_deref(), None)
    )]
    StateUnavailable {
        /// As in [`AckiNackiError::AccountNotFound`].
        account: String,
        address: String,
        thread_id: Option<String>,
        message: String,
    },

    /// Invalid transaction
    #[error("Invalid transaction: {0}")]
    InvalidTransaction(String),

    /// Insufficient balance
    #[error("Insufficient balance")]
    InsufficientBalance,

    /// Contract error
    #[error("Contract error: {0}")]
    ContractError(String),

    /// Serialization error
    #[error("Serialization error: {0}")]
    SerializationError(String),

    /// Timeout
    #[error("Operation timed out")]
    Timeout,

    /// Not implemented
    #[error("Not implemented (placeholder for Acki Nacki team)")]
    NotImplemented,

    /// The client does one read a verdict needs and not another it needs
    /// with it: unlike [`AckiNackiError::NotImplemented`], the caller cannot
    /// do without the verdict.
    #[error("not supported by this AN client: {0}")]
    Unsupported(String),

    /// Address string is not in the SDK 3.0 `dapp_id::account_id` form.
    #[error("invalid address: {0}")]
    InvalidAddress(String),
}

/// ` in thread T at height H`, with the parts the node reported.
fn in_thread(thread_id: Option<&str>, height: Option<u64>) -> String {
    let mut text = String::new();
    if let Some(thread_id) = thread_id {
        text.push_str(&format!(" in thread {thread_id}"));
    }
    if let Some(height) = height {
        text.push_str(&format!(" at height {height}"));
    }
    text
}

impl AckiNackiError {
    /// A refusal or abort with no exit code to report.
    pub fn transaction_failed(message: impl Into<String>) -> Self {
        Self::TransactionFailed {
            message: message.into(),
            exit_code: None,
        }
    }

    /// The exit code of a failed transaction, when the node or the SDK
    /// reported one.
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::TransactionFailed {
                exit_code, ..
            } => *exit_code,
            _ => None,
        }
    }

    /// An account read that tells what happened to the account:
    /// [`AckiNackiError::AccountNotFound`] or
    /// [`AckiNackiError::StateUnavailable`].
    pub fn is_account_state(&self) -> bool {
        matches!(
            self,
            Self::AccountNotFound { .. } | Self::StateUnavailable { .. }
        )
    }

    /// The address an [`AckiNackiError::AccountNotFound`] or
    /// [`AckiNackiError::StateUnavailable`] is about.
    pub fn account_address(&self) -> Option<&str> {
        match self {
            Self::AccountNotFound {
                address, ..
            }
            | Self::StateUnavailable {
                address, ..
            } => Some(address),
            _ => None,
        }
    }

    /// Name the account of an [`AckiNackiError::AccountNotFound`] or
    /// [`AckiNackiError::StateUnavailable`] the way the caller knows it, such
    /// as `light client for chain 1 (<address>)`. Other errors are returned
    /// as they are.
    pub fn naming_account(mut self, name: impl FnOnce() -> String) -> Self {
        if let Self::AccountNotFound {
            account, ..
        }
        | Self::StateUnavailable {
            account, ..
        } = &mut self
        {
            *account = name();
        }
        self
    }
}

impl From<serde_json::Error> for AckiNackiError {
    fn from(e: serde_json::Error) -> Self {
        Self::SerializationError(e.to_string())
    }
}
