//! Error taxonomy for the deposit relayer.
//!
//! As in the AN→ETH relayer, recoverable conditions (a deposit isn't
//! confirmed deeply enough yet, the AN side rejected a submission so a
//! retry may help) are distinguished from terminal conditions (a source
//! returned the wrong deposit id — a logic bug — and unexpected I/O).

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RelayerError {
    #[error("{role} is the {owner}, use an unprivileged sender")]
    OwnerKey { role: &'static str, owner: String },

    /// An account the sender check reads has stayed missing while its
    /// thread moved on: the daemon stops, as it does for an owner key.
    #[error("sender check failed for good: {0}")]
    AccountGone(String),

    /// No `Deposit` event for this `deposit_id` is visible on Ethereum yet
    /// (not emitted, or not buried under enough confirmations). Recoverable:
    /// the relayer waits and retries.
    #[error("no confirmed deposit yet for depositId={0}")]
    DepositNotYetAvailable(u64),

    /// The source returned a deposit whose id doesn't match the target.
    /// Terminal — a source-side bug, never retried.
    #[error("deposit source returned wrong id: requested {requested}, got {got}")]
    DepositIdMismatch { requested: u64, got: u64 },

    /// Building the `finalizeDeposit` arguments failed: an RPC error, a
    /// receipt or block the node does not have, receipts that do not rebuild
    /// the header's `receiptsRoot`. Retried with backoff.
    #[error("building the receipt proof failed: {0}")]
    ProofGeneration(String),

    /// The deposit cannot be finalized from its receipt: its transaction
    /// failed, the log is not the bridge's `Deposit` in the one shape the AN
    /// bridge reads, the transaction or log index does not fit a `uint16`, or
    /// the bridge could not check the proof within the gas one transaction may
    /// spend. Final for that deposit: the relayer records it in
    /// `unprovable_deposit_ids` at once.
    #[error("the deposit cannot be finalized from its receipt: {0}")]
    Unprovable(String),

    /// An external message cannot carry the deposit: the bridge's check of
    /// its receipt takes more gas than such a message may spend before it is
    /// accepted. Not final: a wallet can send it, since its attached value
    /// pays for the check.
    #[error("the deposit needs a send from a wallet: {0}")]
    NeedsWallet(String),

    /// The deposit's voucher exists and its callback failed: nothing was
    /// minted, a new `finalizeDeposit` cannot mint, and only the bridge owner
    /// can pay the deposit out. The text is the one written for the owner,
    /// shown as it is.
    #[error("{0}")]
    NeedsOwner(String),

    /// The AN side rejected the finalize submission (the receipt proof was
    /// refused, or the deposit's voucher already exists). The
    /// relayer logs and moves on without double-submitting.
    #[error("acki nacki rejected finalizeDeposit: {0}")]
    AnRejected(String),

    /// Any I/O error while reading or writing `state.json`. Terminal —
    /// without persistence we can't safely resume after a crash.
    #[error("relayer state I/O error: {0}")]
    StateIo(#[from] std::io::Error),

    /// Failure to (de)serialise `state.json`.
    #[error("relayer state serde error: {0}")]
    StateSerde(#[from] serde_json::Error),

    /// An error surfacing from `acki-nacki-interface` (the AN client /
    /// transaction sender). Recoverable — the caller decides whether to
    /// retry.
    #[error("acki-nacki interface error: {0}")]
    AckiNacki(String),

    /// An Acki Nacki read that tells what happened to the account: it is
    /// missing, or the node cannot read its state now. Recoverable, like
    /// [`RelayerError::AckiNacki`]; the sender check counts on its kind.
    #[error("acki-nacki interface error: {0}")]
    An(acki_nacki_interface::AckiNackiError),

    /// An Ethereum RPC / log-decode failure. Recoverable.
    #[error("ethereum error: {0}")]
    Eth(String),

    /// An unexpected condition without a finer-grained variant. Use
    /// sparingly.
    #[error("relayer error: {0}")]
    Other(String),
}

impl From<acki_nacki_interface::AckiNackiError> for RelayerError {
    fn from(e: acki_nacki_interface::AckiNackiError) -> Self {
        if e.is_account_state() {
            return Self::An(e);
        }
        Self::AckiNacki(e.to_string())
    }
}

impl RelayerError {
    /// The errors the daemon stops on instead of trying again.
    pub fn stops_daemon(&self) -> bool {
        matches!(self, Self::OwnerKey { .. } | Self::AccountGone(_))
    }

    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }

    pub fn eth(msg: impl Into<String>) -> Self {
        Self::Eth(msg.into())
    }
}
