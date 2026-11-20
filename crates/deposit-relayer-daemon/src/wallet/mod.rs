//! The paid path: `finalizeDeposit` sent as an internal message from the
//! operator's wallet, which pays for the bridge's check of the receipt.
//!
//! Money leaves the wallet on every send, so the path is exact about three
//! things. It never sends a message the bridge is known to refuse: the voucher
//! is checked and both the bridge and the wallet run the call locally first.
//! It never takes "the bridge accepted the message" for "the recipient was
//! credited": the mint happens in the voucher's callback, a transaction of its
//! own. And it never sends again while the fate of an earlier message is
//! unknown.
//!
//! The logic is written once, in [`flow`], over two seams:
//!
//! - [`WalletRead`]: reads that need neither the wallet nor its keys. The
//!   reconciliation of a saved attempt and the check of an existing voucher use
//!   only these, so they work after a restart with other wallet settings or
//!   none.
//! - [`WalletIo`]: signing and sending, which need both.

use acki_nacki_interface::types::TxHash;
use alloy::primitives::Address;
use async_trait::async_trait;

use crate::{
    error::RelayerError, state::WalletAttempt, voucher::DepositIdentity, witness::DepositWitness,
};

#[cfg(test)]
pub(crate) mod fake;
pub mod flow;

/// A signed wallet call, ready to be handed to the node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedSend {
    /// The external message to the wallet, a base64 BOC: what the node is
    /// given and what [`deposit_receipt::check_message_size`] measures.
    pub boc_base64: String,
    /// The message's id, what a saved attempt records.
    pub message_id: String,
    /// When the message expires, unix seconds.
    pub expire_unix: u64,
    /// Nano-shell the wallet attaches to the bridge call.
    pub value: u64,
}

/// A local run of a message on an account's current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalRun {
    /// The run ended without an exception.
    pub ok: bool,
    pub exit_code: Option<i32>,
}

/// The node's answer to `send_message`, one of four kinds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendAnswer {
    /// The wallet refused: the node returned the wallet's exit code, or the
    /// answer came with `aborted = true`. The node does not put such a
    /// transaction in a block, so no transaction will show for it.
    WalletRefused { reason: String },
    /// The message may still execute: `DUPLICATE_MESSAGE`, `MESSAGE_EXPIRED`,
    /// a timeout, a broken connection, or a code nobody has shown to mean
    /// otherwise.
    InDoubt { reason: String },
    /// The node refused the message before the wallet ran it, by a code for
    /// which the node's source shows the message will not execute
    /// (`QUEUE_OVERFLOW`).
    NotTaken { reason: String },
    /// The node took the message and the wallet did not abort; `tx_hash` is
    /// from the node's answer.
    Accepted { tx_hash: String },
}

/// What the bridge owner needs to pay a deposit out by hand, read from the
/// voucher's callback message (`confirmTokenDeposit`): the values the bridge
/// proved and passed to the voucher. Never from a witness: a self-consistent
/// file with a forged header and a real `depositId` leads to the real voucher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryDetails {
    pub chain_id: u64,
    pub evm_bridge: Address,
    pub deposit_id: u64,
    /// The Acki Nacki account credited, as the callback names it.
    pub recipient: String,
    /// In the token's smallest unit.
    pub amount: u128,
    pub evm_token: Address,
    /// The token is USDC. On this version of the bridge it always is: it
    /// registers no other deposit token.
    pub usdc: bool,
}

/// What an existing voucher says about its deposit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoucherOutcome {
    /// There is no voucher.
    Absent,
    /// The voucher's original callback was found and succeeded.
    Credited,
    /// The voucher's original callback was found and failed: nothing was
    /// minted, a new `finalizeDeposit` cannot mint either, and the deposit
    /// needs the bridge owner.
    CallbackFailed(RecoveryDetails),
    /// The voucher exists, but its original callback was not found.
    Unconfirmed,
}

/// How a send, or the reconciliation of a saved attempt, ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttemptFate {
    /// The wallet refused. The attempt counts; reconciliation is over.
    WalletRefused { reason: String },
    /// The bridge's transaction refused the wallet's message; the attempt is
    /// spent.
    BridgeRefused {
        exit_code: Option<i32>,
        reason: String,
    },
    /// The voucher was deployed and its callback minted.
    Credited { bridge_tx: TxHash },
    /// The bridge exited 0 but the voucher was not deployed; nothing was
    /// minted.
    VoucherNotDeployed { reason: String },
    /// The voucher existed already (exit 51) or its callback failed after our
    /// send: the voucher's own callback decides.
    Voucher(VoucherOutcome),
    /// The node did not take the message; the deposit's attempt is released.
    NotTaken { reason: String },
    /// Unknown: the attempt stays taken and nothing new is sent for the
    /// deposit.
    InDoubt { reason: String },
    /// The message was confirmed never to have executed; the deposit's attempt
    /// is released.
    AbsenceConfirmed,
}

/// The checks before a send, and where they stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prepared {
    /// Every check passed: this message may be recorded and sent.
    Ready(SignedSend),
    /// The deposit's voucher exists; never [`VoucherOutcome::Absent`].
    VoucherExists(VoucherOutcome),
    /// The bridge's local run refused the call, with this code.
    BridgeRefused { exit_code: Option<i32> },
    /// The signed message is longer than a node takes.
    TooLarge { reason: String },
    /// The wallet's local run of the signed message failed.
    WalletShort { reason: String },
}

/// The voucher's original callback into the bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Callback {
    /// The bridge transaction that took the callback succeeded.
    pub success: bool,
    /// Decoded from the callback message's body.
    pub details: RecoveryDetails,
}

/// The bridge transaction that took the wallet's internal message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeTx {
    pub hash: TxHash,
    pub aborted: bool,
    pub exit_code: Option<i32>,
}

/// What a bridge transaction that exited 0 led to: the verdicts
/// `settle_finalize` reaches for the external path, seen by the wallet path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// The voucher was deployed and its callback minted.
    Credited,
    /// The voucher deploy failed; nothing was minted.
    VoucherNotDeployed { reason: String },
    /// The voucher was deployed and its callback failed.
    CallbackFailed,
    /// The voucher's constructor had run before (exit 51).
    VoucherExisted,
}

/// Reads that need neither the wallet nor its keys. The reconciliation of an
/// open attempt, the check of an existing voucher and the external path of
/// `finalize-one` use only these.
#[async_trait]
pub trait WalletRead: Send + Sync {
    /// Whether the deposit's voucher account is active, read from the account
    /// state. `Ok(false)`: there is no voucher. `Err`: it could not be read,
    /// which is never "no voucher".
    async fn voucher_active(&self, id: &DepositIdentity) -> Result<bool, RelayerError>;

    /// The voucher's original callback: the outbound message of the
    /// successful constructor of this very voucher, and the bridge
    /// transaction that took it, followed from the voucher's own account. It
    /// is chosen by where it comes from, never by method name or selector; its
    /// details are decoded from that message's body. `Ok(None)`: not found.
    async fn voucher_callback(
        &self,
        id: &DepositIdentity,
    ) -> Result<Option<Callback>, RelayerError>;

    /// The transaction of `wallet` that took the external message
    /// `message_id`, found in the wallet's own transaction history by the
    /// inbound message's id. A lookup of the message by its id may come first,
    /// but its "not found" settles nothing: some nodes keep no inbound
    /// external messages. `Ok(None)`: this node's index shows no such
    /// transaction, which is not evidence that there is none.
    ///
    /// This is the path after a restart: only the address and the id saved
    /// with the attempt are at hand. `wallet` is that saved address, not the
    /// configured wallet.
    async fn wallet_tx(
        &self,
        wallet: &str,
        message_id: &str,
    ) -> Result<Option<TxHash>, RelayerError>;

    /// The bridge transaction that took the internal message `wallet_tx` sent.
    /// `Ok(None)`: not visible yet.
    async fn bridge_tx(&self, wallet_tx: &TxHash) -> Result<Option<BridgeTx>, RelayerError>;

    /// The verdict on a bridge transaction that exited 0. `Ok(None)` while the
    /// voucher deploy or its callback is not visible yet.
    async fn settle(&self, bridge_tx: &TxHash) -> Result<Option<Settled>, RelayerError>;

    /// `true` only when it is confirmed that `attempt`'s message never
    /// executed, by these steps in this order:
    ///
    /// 1. the index time, read first, is more than 60 seconds past
    ///    `attempt.expire_unix`;
    /// 2. then the whole transaction history of `attempt.wallet` (the wallet
    ///    saved with the attempt, whatever wallet is configured now) over the
    ///    message's lifetime, from `reserved_unix` to `expire_unix`, is read,
    ///    and the index time that history was read at is also more than 60
    ///    seconds past `expire_unix`;
    /// 3. it has no transaction for `attempt.message_id`.
    ///
    /// The other order is wrong: the index can catch up between the two
    /// reads, and an empty history read before that would release the
    /// attempt. Any read error, or a client that cannot read histories, is
    /// `Ok(false)`: not confirmed.
    async fn absence_confirmed(&self, attempt: &WalletAttempt) -> Result<bool, RelayerError>;
}

/// Signing and sending: needs the wallet and its key.
#[async_trait]
pub trait WalletIo: WalletRead {
    /// The sending wallet, `dapp_id::account_id`.
    fn wallet(&self) -> String;

    /// Runs `finalizeDeposit` locally on the bridge account's current state,
    /// as an internal message from the wallet that carries `value`.
    async fn dry_run_bridge(
        &self,
        witness: &DepositWitness,
        value: u64,
    ) -> Result<LocalRun, RelayerError>;

    /// Encodes and signs the wallet's call that sends `finalizeDeposit` to the
    /// bridge with `value` attached. Sends nothing.
    async fn sign(&self, witness: &DepositWitness, value: u64) -> Result<SignedSend, RelayerError>;

    /// Runs the signed message locally on the wallet account's current state.
    async fn dry_run_wallet(&self, msg: &SignedSend) -> Result<LocalRun, RelayerError>;

    /// Hands exactly this message to the node, once, and classifies the
    /// answer. It never signs a new message and never retries.
    async fn send(&self, msg: &SignedSend) -> SendAnswer;

    /// Waits for the wallet's transaction right after the node took the
    /// message, by the signed message and the `tx_hash` of the node's answer:
    /// `wait_for_transaction` needs both. `Ok(None)`: it did not show in time,
    /// and the outcome is unknown.
    async fn await_sent(
        &self,
        msg: &SignedSend,
        tx_hash: &str,
    ) -> Result<Option<TxHash>, RelayerError>;
}
