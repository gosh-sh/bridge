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

    /// Transaction failed
    #[error("Transaction failed: {0}")]
    TransactionFailed(String),

    /// Transaction not found
    #[error("Transaction not found: {0}")]
    TransactionNotFound(String),

    /// Network error
    #[error("Network error: {0}")]
    NetworkError(String),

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

impl From<serde_json::Error> for AckiNackiError {
    fn from(e: serde_json::Error) -> Self {
        Self::SerializationError(e.to_string())
    }
}
