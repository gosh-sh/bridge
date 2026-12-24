//! Error taxonomy for the relayer.
//!
//! The relayer distinguishes recoverable conditions (a block isn't ready
//! yet, the bridge rejected the proof so the next attempt will refetch a
//! fresher one) from terminal conditions (calldata that violates the
//! contract's structural invariants — a logic bug — and unexpected
//! Ethereum RPC failures).

use thiserror::Error;

use crate::types::ShapeError;

#[derive(Debug, Error)]
pub enum RelayerError {
    #[error("sender {sender} is the {role}, use a dedicated relayer EOA")]
    OwnerKey {
        sender: alloy::primitives::Address,
        role: &'static str,
    },

    /// The configured BlockSource doesn't have data for this seqno yet.
    /// Recoverable: the relayer waits and retries.
    #[error("block source has no data yet for seqNo={0}")]
    BlockNotYetAvailable(u64),

    /// BlockSource returned a payload whose seqNo doesn't match the
    /// target. Treated as a terminal source-side bug — never retried by
    /// the relayer.
    #[error("block source returned wrong seqNo: requested {requested}, got {got}")]
    SeqNoMismatch { requested: u64, got: u64 },

    /// The fetched block payload violates the contract's shape rules.
    /// Terminal: the source is buggy.
    #[error("block source returned invalid shape: {0}")]
    InvalidShape(#[from] ShapeError),

    /// The bridge reverted while verifying our proofs. Recoverable in
    /// the sense that the relayer logs and moves on (a re-prove may
    /// succeed once the off-chain data is corrected); we never silently
    /// double-submit.
    #[error("bridge rejected verifyBlock: {0}")]
    BridgeRejected(String),

    /// Any I/O error while reading or writing `state.json`. Terminal —
    /// without persistence we can't safely resume after a crash.
    #[error("relayer state I/O error: {0}")]
    StateIo(#[from] std::io::Error),

    /// Failure to (de)serialise `state.json`.
    #[error("relayer state serde error: {0}")]
    StateSerde(#[from] serde_json::Error),

    /// A failure surfacing from `acki-nacki-interface` (address parse,
    /// contract-call encoding, tvm_client submission). Wrapped by string
    /// so the dependency type doesn't leak into `RelayerError`'s public API.
    #[error("acki-nacki interface error: {0}")]
    AckiNacki(String),

    /// The same target seqNo has been rejected `attempts` times in a row
    /// — treated as terminal so the daemon loop breaks out of the
    /// exponential-backoff retry cycle instead of spinning forever on a
    /// genuinely broken block. Operator has to intervene (fix the proof,
    /// bump `state.json`, or restart).
    #[error("relayer stuck on seqNo={seq_no} after {attempts} rejects: {reason}")]
    Stuck {
        seq_no: u64,
        attempts: u32,
        reason: String,
    },

    /// The Acki Nacki chain head stayed below the bridge's last verified
    /// block (see [`crate::an_chain_guard`]): the network was restarted, or
    /// GraphQL serves another one. Terminal like [`Self::Stuck`]: only a new
    /// bridge can follow that chain.
    #[error(
        "Acki Nacki chain head {chain_head} is below the bridge's last verified block \
         {last_verified}: the network was restarted or BRIDGE_GQL_ENDPOINT serves another \
         network. This bridge cannot follow it; deploy a new one (runbook §5.5)"
    )]
    AnChainBehindBridge { chain_head: u64, last_verified: u64 },

    /// A rotation the contract has applied at its `last_bk_set_update_seq_no`
    /// does not lead between the two sets the contract stores for it, or the
    /// prover's set is not the one that signs the next rotation block on Acki
    /// Nacki: the prover follows a different BK-set history than the bridge
    /// or the chain. Terminal like [`Self::Stuck`].
    #[error("BK set diverged from the bridge at rotation {seq_no}: {reason}")]
    BkSetDiverged { seq_no: u64, reason: String },

    /// The prover's BK set is larger than the attestation circuits take
    /// ([`bridge_prover_lib::live_driver::DriverError::BkSetTooLarge`]).
    /// Not terminal: a restart would only meet the same set, so the daemon
    /// keeps running at its longest pause, without proving. It gets past the
    /// set only if the bridge has a rotation to a smaller one before the next
    /// bundle boundary.
    #[error(
        "the prover's BK set of {size} keys does not fit the attestation circuits (at most \
         {max}); the block at seqNo={seq_no} cannot be proven"
    )]
    BkSetTooLarge {
        seq_no: u64,
        size: usize,
        max: usize,
    },

    /// An unexpected condition we don't have a finer-grained variant
    /// for. Use sparingly.
    #[error("relayer error: {0}")]
    Other(String),
}

impl From<acki_nacki_interface::AckiNackiError> for RelayerError {
    fn from(e: acki_nacki_interface::AckiNackiError) -> Self {
        Self::AckiNacki(e.to_string())
    }
}

impl RelayerError {
    /// Withdrawal scans add context to contract errors before the daemon sees
    /// them.
    pub fn is_owner_key(error: &anyhow::Error) -> bool {
        matches!(error.downcast_ref::<Self>(), Some(Self::OwnerKey { .. }))
    }

    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }

    /// The live prover refused `ack_bk_update` because its bundle cursor has
    /// not yet passed the rotation. The bundles in between may already be on
    /// the contract; the tick acks those and retries the rotation.
    pub fn is_rotation_ack_waiting(&self) -> bool {
        match self {
            RelayerError::AckiNacki(msg) => msg.starts_with("ack_bk_update deferred:"),
            _ => false,
        }
    }
}
