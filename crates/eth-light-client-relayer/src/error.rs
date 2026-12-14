//! Error taxonomy for the Ethereum beacon light-client relayer.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RelayerError {
    #[error("AN_KEYS_PATH is the {0} owner key; use an unprivileged sender key")]
    OwnerKey(&'static str),

    #[error("sender check failed: {0}")]
    SenderCheck(String),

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

    #[error("relayer error: {0}")]
    Other(String),
}

impl From<acki_nacki_interface::AckiNackiError> for RelayerError {
    fn from(e: acki_nacki_interface::AckiNackiError) -> Self {
        Self::AckiNacki(e.to_string())
    }
}

impl RelayerError {
    pub(crate) fn sender_check(self) -> Self {
        match self {
            Self::OwnerKey(_) => self,
            other => Self::SenderCheck(other.to_string()),
        }
    }

    /// The signer was never called, so there is no broadcast to account for.
    pub(crate) fn failed_sender_check(&self) -> bool {
        matches!(self, Self::OwnerKey(_) | Self::SenderCheck(_))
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
