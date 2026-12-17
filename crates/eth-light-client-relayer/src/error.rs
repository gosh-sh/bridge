//! Error taxonomy for the Ethereum beacon light-client relayer.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RelayerError {
    #[error("AN_KEYS_PATH is the {0}; use an unprivileged sender key")]
    OwnerKey(String),

    #[error("sender check failed: {0}")]
    SenderCheck(String),

    /// An account the sender check reads has stayed missing while its
    /// thread moved on: the daemon stops, as it does for an owner key.
    #[error("sender check failed for good: {0}")]
    AccountGone(String),

    #[error("message expired before broadcast")]
    ExpiredBeforeSend,

    #[error("beacon source error: {0}")]
    Beacon(String),

    /// An EVM JSON-RPC failure, or an answer that does not check out.
    #[error("ethereum error: {0}")]
    Eth(String),

    #[error("proof generation failed: {0}")]
    ProofGeneration(String),

    #[error("acki nacki rejected light-client submit: {0}")]
    AnRejected(String),

    #[error("relayer state I/O error: {0}")]
    StateIo(#[from] std::io::Error),

    #[error("relayer state serde error: {0}")]
    StateSerde(#[from] serde_json::Error),

    #[error("acki-nacki interface error: {0}")]
    AckiNacki(String),

    /// An Acki Nacki error that is acted on by its kind: a missing account, a
    /// state the node cannot read now, a failed transaction and its exit
    /// code.
    #[error("acki-nacki interface error: {0}")]
    An(acki_nacki_interface::AckiNackiError),

    #[error("relayer error: {0}")]
    Other(String),
}

impl From<acki_nacki_interface::AckiNackiError> for RelayerError {
    fn from(e: acki_nacki_interface::AckiNackiError) -> Self {
        use acki_nacki_interface::AckiNackiError;
        match e {
            AckiNackiError::ExpiredBeforeSend => Self::ExpiredBeforeSend,
            e @ (AckiNackiError::AccountNotFound {
                ..
            }
            | AckiNackiError::StateUnavailable {
                ..
            }
            | AckiNackiError::TransactionFailed {
                ..
            }) => Self::An(e),
            other => Self::AckiNacki(other.to_string()),
        }
    }
}

impl RelayerError {
    /// The errors a daemon stops on instead of trying again.
    pub fn stops_daemon(&self) -> bool {
        matches!(self, Self::OwnerKey(_) | Self::AccountGone(_))
    }

    /// The exit code of a transaction Acki Nacki reported failed.
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::An(e) => e.exit_code(),
            _ => None,
        }
    }

    pub(crate) fn sender_check(self) -> Self {
        if self.stops_daemon() {
            return self;
        }
        Self::SenderCheck(self.to_string())
    }

    /// Retrying starts with a fresh sender check and costs no paid attempt.
    pub(crate) fn not_broadcast(&self) -> bool {
        matches!(
            self,
            Self::OwnerKey(_)
                | Self::AccountGone(_)
                | Self::SenderCheck(_)
                | Self::ExpiredBeforeSend
        )
    }

    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }

    pub fn beacon(msg: impl Into<String>) -> Self {
        Self::Beacon(msg.into())
    }

    pub fn eth(msg: impl Into<String>) -> Self {
        Self::Eth(msg.into())
    }
}
