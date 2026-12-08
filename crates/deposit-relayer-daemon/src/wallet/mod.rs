//! The paid path: `finalizeDeposit` sent as an internal message from the
//! operator's wallet, which pays for the bridge's check of the receipt.
//!
//! Money leaves the wallet on every send, so the path is exact about three
//! things. It never sends a message the bridge is known to refuse: the voucher
//! is checked and both the bridge and the wallet run the call locally first.
//! It never takes "the bridge accepted the message" for "the recipient was
//! credited": the mint happens in the voucher's callback, a transaction of its
//! own. And it sends a deposit again only once its earlier message is settled
//! or past running, and only after the deposit's voucher, read first, shows no
//! credit: a message that ran after all costs a send the caps allow, never a
//! second credit.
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
pub mod sdk;

/// A message is taken to be past running this many seconds after its expiry.
/// The one margin of three rules that must not drift apart: a message's
/// absence is confirmed only from an index this far past its expiry
/// ([`WalletRead::absence`]), the daemon holds the deposit's next
/// send until then after a send that may still run, and `finalize-one` names
/// that time as the earliest for a next run.
pub const PAST_EXPIRY_SECS: u64 = 60;

/// How far before a send was recorded the wallet's history is read back to.
/// `reserved_unix` is the relayer's clock, which may run ahead of the
/// chain's; the message cannot have run before it was recorded.
pub const HISTORY_MARGIN_SECS: u64 = 3_600;

/// The time the wallet's history is read back to for `attempt`: its message
/// cannot have run earlier. Every read of that history stops there, so a
/// wallet with a long past costs the pages of this window alone.
pub fn history_since(attempt: &WalletAttempt) -> u64 {
    attempt.reserved_unix.saturating_sub(HISTORY_MARGIN_SECS)
}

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
    /// The `time` of the message's header, unix milliseconds: what the
    /// wallet's replay protection keeps in `_timestamp` once it runs the
    /// message, and accepts no message at or before.
    pub time_ms: u64,
}

/// Whether a saved attempt's message ran, as far as the wallet's own state
/// tells ([`WalletRead::absence`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Absence {
    /// Nothing is decided yet: the node that answered has not indexed past
    /// the message's expiry plus [`PAST_EXPIRY_SECS`], or could not be read.
    NotYet,
    /// The message never ran, as far as the index shows: past its expiry, the
    /// wallet's `_timestamp` is below the message's time.
    Confirmed,
    /// Past its expiry, the wallet's state cannot tell whether the message
    /// ran, for the reason given: its `_timestamp` is at or past the
    /// message's time (this message or a later one ran), the attempt has no
    /// time recorded, or the wallet's state is missing or not one that can be
    /// read.
    Unknown(&'static str),
}

/// A local run of a message on an account's current state. What the run
/// covers is the method's to say: [`WalletIo::dry_run_bridge`] and
/// [`WalletIo::dry_run_wallet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalRun {
    /// The run, as far as its method requires, ended without an exception
    /// and without an abort.
    pub ok: bool,
    /// The run's exit code. With `ok: false`, the code it failed with
    /// whenever there is one.
    pub exit_code: Option<i32>,
    /// With `ok: false`, what stopped the message other than the contract's
    /// own code, when the run shows it; `None` for a run that the contract
    /// failed.
    pub refusal: Option<Refusal>,
}

/// What stopped a message other than the contract's own code: read from the
/// executor's refusal, or from the phases of the transaction it returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The account cannot run anything in its state; the text names it: "has
    /// no code", "has no code or is frozen", "is frozen or deleted" or "is
    /// suspended".
    AccountState(&'static str),
    /// The message's cell tree is over the executor's limit: no run of it can
    /// succeed.
    TooLarge,
    /// The account cannot pay for the message: too little balance to import
    /// it or to pay for its gas, gas run out, or too little left to send the
    /// value it sends.
    NoFunds,
}

/// The node's answer to `send_message`, one of four kinds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendAnswer {
    /// The wallet refused: the node returned the wallet's exit code, or the
    /// answer came with `aborted = true`. The node does not put such a
    /// transaction in a block today; one that shows aborted all the same is
    /// read as this refusal ([`flow::resolve`]).
    WalletRefused { reason: String },
    /// The message may still execute: `DUPLICATE_MESSAGE`, `MESSAGE_EXPIRED`,
    /// a timeout, a broken connection, or a code nobody has shown to mean
    /// otherwise.
    InDoubt { reason: String },
    /// The node did not take this delivery of the message, by a code for
    /// which the node's source shows that delivery will not execute
    /// (`QUEUE_OVERFLOW`). An earlier delivery of the same message may have
    /// run: the SDK posts a message again after a transport error.
    NotTaken { reason: String },
    /// The node took the message and the wallet did not abort; `tx_hash` is
    /// from the node's answer.
    Accepted { tx_hash: String },
}

/// What the bridge owner needs to pay a deposit out by hand, read from the
/// voucher's callback message (`confirmTokenDeposit`): the values the bridge
/// proved and passed to the voucher. Never from a witness: a self-consistent
/// file with a forged header and a real `depositId` leads to the real voucher.
/// The last two fields come from the bridge transaction that took the
/// callback, so the owner can see why it failed: a recovery mint may be
/// refused by the same limit.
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
    /// The id the bridge registers for `evm_token` on `chain_id` when the
    /// callback was read: [`USDC_ECC_ID`] or [`NACKL_ECC_ID`]. `None`: the
    /// bridge lists no token for it now.
    pub token_id: Option<u32>,
    /// Hash of the bridge transaction that took the callback, when known.
    pub callback_tx: Option<String>,
    /// That transaction's exit code, when it has one.
    pub callback_exit_code: Option<i32>,
}

/// What an existing voucher says about its deposit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoucherOutcome {
    /// There is no voucher.
    Absent,
    /// The callback of the voucher's latest deploy was found, succeeded and
    /// paid the deposit.
    Credited,
    /// The voucher's original callback was found and failed: nothing was
    /// minted, a new `finalizeDeposit` cannot mint either, and the deposit
    /// needs the bridge owner.
    CallbackFailed(RecoveryDetails),
    /// The voucher exists, but its original callback was not found.
    Unconfirmed,
    /// The voucher's callback found that the bridge could not pay the deposit
    /// (an unregistered token, 241, or less NACKL locked for the chain than
    /// the deposit, 236) and released the voucher: nothing was minted, the
    /// voucher deletes itself, and the deposit can be finalized again once it
    /// is gone. Nothing is sent while it is there.
    Released,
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
    /// The voucher was deployed and its callback succeeded, but the bridge
    /// could not pay the deposit and released the voucher: nothing was
    /// minted, the attempt is spent, and the deposit may be sent again.
    Released { reason: String },
    /// The voucher existed already (exit 51) or its callback failed after our
    /// send: the voucher's own callback decides. Also how a saved attempt
    /// that would stay in doubt ends when the voucher's own callback credited
    /// the deposit ([`flow::resolve`]). Never [`VoucherOutcome::Absent`]: a
    /// voucher deployed before that the account state no longer shows was
    /// released, [`VoucherOutcome::Released`], since only a release deletes a
    /// voucher; a voucher whose callback failed after our send and that the
    /// account state does not show is [`AttemptFate::InDoubt`].
    Voucher(VoucherOutcome),
    /// The node did not take the last delivery of the message. An earlier
    /// one may have run, so the daemon keeps the attempt and settles it by its
    /// message id, as one in doubt ([`flow::resolve`]); however it is closed,
    /// it stays counted.
    NotTaken { reason: String },
    /// Unknown: the attempt stays taken and nothing new is sent for the
    /// deposit.
    InDoubt { reason: String },
    /// The message was confirmed never to have executed
    /// ([`Absence::Confirmed`]): the attempt is closed and the deposit may
    /// be sent again, the send still counted, since the confirmation can be
    /// wrong.
    AbsenceConfirmed,
    /// The message is past running, its transaction is not found, and the
    /// wallet's state cannot tell whether it ran ([`Absence::Unknown`]): the
    /// attempt is closed as spent.
    Unresolved { reason: String },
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
    /// The signed message is longer than a node takes, or the call's cell
    /// tree is over the executor's limit when run on the bridge or on the
    /// wallet.
    TooLarge { reason: String },
    /// The wallet cannot pay for the signed message on its current state: the
    /// value it attaches and the fees.
    WalletShort { reason: String },
    /// The wallet cannot send the call, and a top-up of its balance does not
    /// change that: it cannot run anything in its state (no code, frozen or
    /// deleted, suspended), or its own code refuses the call.
    WalletUnusable { reason: String },
    /// The bridge cannot run anything in its state: no code, frozen or
    /// deleted, or suspended. That takes the bridge owner, not this deposit.
    BridgeUnusable { reason: String },
}

/// The bridge's USDC currency.
pub const USDC_ECC_ID: u32 = 3;
/// The bridge's NACKL currency: locked on the bridge by a withdrawal and
/// unlocked by a deposit, never minted on Acki Nacki.
pub const NACKL_ECC_ID: u32 = 1;

/// What the bridge transaction that took a voucher's callback did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallbackOutcome {
    /// It succeeded and paid the deposit: the bridge emitted
    /// `DepositFinalized` in it.
    Paid,
    /// It succeeded, emitted `DepositRefused` and sent the voucher `release`:
    /// the bridge could not pay the deposit (an unregistered token, 241, or
    /// less NACKL locked for the chain than the deposit, 236). Nothing was
    /// minted; the voucher deletes itself, and the deposit can be finalized
    /// again once it is gone.
    Released,
    /// It was aborted or has a non-zero exit code: nothing was paid, and the
    /// voucher stays spent.
    Failed,
}

/// The callback into the bridge of the voucher's latest deploy: the message
/// the voucher's constructor sent, and the bridge transaction that took it.
/// It exists only once that transaction is found and, for one that
/// succeeded, once what it sent is visible: until then
/// [`WalletRead::voucher_callback`] answers `Ok(None)`, never a `Callback`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Callback {
    /// Read from the bridge transaction: [`CallbackOutcome::Failed`] only for
    /// one found aborted or with a non-zero exit code, the others only for
    /// one found not aborted with exit code zero, by what it sent. A failed
    /// callback leads the bridge owner to pay by hand, so it is never a guess.
    pub outcome: CallbackOutcome,
    /// Decoded from the callback message's body.
    pub details: RecoveryDetails,
}

/// The wallet's transaction that took a recorded message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalletTx {
    /// The wallet transaction's hash.
    pub hash: TxHash,
    /// The transaction was aborted: it sent nothing, and the wallet's state
    /// is as it was before it.
    pub aborted: bool,
}

/// The bridge transaction that took the wallet's internal message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeTx {
    /// The bridge transaction's hash.
    pub hash: TxHash,
    /// The transaction was aborted.
    pub aborted: bool,
    /// The compute phase's exit code. `None` when the node reported none; the
    /// flow then judges the transaction by `aborted` alone.
    pub exit_code: Option<i32>,
}

/// What a bridge transaction that exited 0 led to: the verdicts
/// `settle_finalize` reaches for the external path, seen by the wallet path.
/// See [`WalletRead::settle`] for what each requires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// The voucher was deployed, and its callback's transaction was found and
    /// succeeded: the callback minted.
    Credited,
    /// The voucher deploy failed; nothing was minted.
    VoucherNotDeployed { reason: String },
    /// The voucher was deployed, and its callback's transaction was found and
    /// failed.
    CallbackFailed,
    /// The voucher's constructor had run before (exit 51).
    VoucherExisted,
    /// The voucher was deployed and its callback succeeded, but the bridge
    /// could not pay the deposit and told the voucher to delete itself
    /// (`release`); nothing was minted.
    Released { reason: String },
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

    /// The callback of the voucher's latest deploy: the voucher's account is
    /// deployed again after the bridge released it, and only its latest
    /// deploy speaks for the voucher there now. The callback is the outbound
    /// message of that deploy's transaction to the bridge, followed from the
    /// voucher's own account, never chosen by method name or selector; its
    /// details are decoded from that message's body.
    ///
    /// `Ok(Some(_))` only once the bridge transaction that took the message is
    /// found, with [`Callback::outcome`] read from it. `Ok(None)`: no deploy,
    /// the message, or its bridge transaction is not found (yet); a bridge
    /// transaction not aborted that reports no exit code, or a successful one
    /// whose messages are not visible, is `Ok(None)` too, never a callback
    /// judged either way.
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
    /// configured wallet. The history is read back to `since_unix`
    /// ([`history_since`]), not from the wallet's first transaction. The
    /// transaction comes with whether it aborted, as the read reports it.
    async fn wallet_tx(
        &self,
        wallet: &str,
        message_id: &str,
        since_unix: u64,
    ) -> Result<Option<WalletTx>, RelayerError>;

    /// The bridge transaction that took the internal message `wallet_tx` sent
    /// to the bridge. `Ok(None)`: the bridge's transaction for that message is
    /// not visible (yet), and so is a wallet transaction that shows no
    /// internal message at all, which is also what an index that has the
    /// transaction but not yet its messages shows. A wallet transaction whose
    /// internal messages all went elsewhere is an `Err` that says so: it
    /// cannot be the transaction of this attempt.
    async fn bridge_tx(&self, wallet_tx: &TxHash) -> Result<Option<BridgeTx>, RelayerError>;

    /// The verdict on a bridge transaction that exited 0, from the
    /// transactions it set off:
    ///
    /// - [`Settled::Credited`] only when the voucher deploy succeeded and the
    ///   callback's transaction was found, succeeded (not aborted, exit code
    ///   zero) and paid rather than released the voucher;
    /// - [`Settled::Released`] when that transaction released the voucher;
    /// - [`Settled::CallbackFailed`] only when the voucher deploy succeeded and
    ///   the callback's transaction was found and failed (aborted, or a
    ///   non-zero exit code);
    /// - [`Settled::VoucherExisted`] when the voucher deploy failed with exit
    ///   51, [`Settled::VoucherNotDeployed`] when it failed otherwise.
    ///
    /// `Ok(None)` while the voucher deploy or the callback's transaction is
    /// not visible yet. A client that cannot read child transactions is an
    /// `Err`, never a verdict.
    async fn settle(&self, bridge_tx: &TxHash) -> Result<Option<Settled>, RelayerError>;

    /// Whether `attempt`'s message ran, from the state of `attempt.wallet` (the
    /// wallet saved with the attempt, whatever wallet is configured now) and
    /// the index time of the node that answered. The wallet's replay
    /// protection keeps in `_timestamp` the time of the last external message
    /// it accepted and accepts none at or before it, and an account's state
    /// does not depend on how much history the node keeps:
    ///
    /// - [`Absence::NotYet`] while that index time is not more than
    ///   [`PAST_EXPIRY_SECS`] past `attempt.expire_unix`, and for a read that
    ///   fails;
    /// - [`Absence::Confirmed`] when `_timestamp` is below `attempt.time_ms`;
    /// - [`Absence::Unknown`] otherwise.
    ///
    /// The index time is the newest block of any thread, and nothing ties the
    /// wallet's state to it: a block of the wallet's thread that ran the
    /// message may not be indexed yet. [`Absence::Confirmed`] can therefore be
    /// wrong, and the send it closes stays counted.
    async fn absence(&self, attempt: &WalletAttempt) -> Result<Absence, RelayerError>;
}

/// Signing and sending: needs the wallet and its key.
#[async_trait]
pub trait WalletIo: WalletRead {
    /// The sending wallet, `dapp_id::account_id`.
    fn wallet(&self) -> String;

    /// Runs `finalizeDeposit` locally on the bridge account's current state:
    /// the internal message from the wallet with `value` attached, with the
    /// gas that `value` buys, not unlimited gas, at least as far as the point
    /// where the bridge accepts the message (`tvm.accept()`). `ok: true` only
    /// if it got there without an exception; `ok: false` carries the exit
    /// code whenever there is one.
    async fn dry_run_bridge(
        &self,
        witness: &DepositWitness,
        value: u64,
    ) -> Result<LocalRun, RelayerError>;

    /// Encodes and signs the wallet's call that sends `finalizeDeposit` to the
    /// bridge with `value` attached. Sends nothing.
    async fn sign(&self, witness: &DepositWitness, value: u64) -> Result<SignedSend, RelayerError>;

    /// Runs the signed message locally on the wallet account's current state,
    /// as the whole transaction it would be: compute phase, action phase and
    /// fees, a 2.x wallet's top-up from its SHELL reserve included. A compute
    /// phase alone does not do. A wallet whose balance is exactly the value it
    /// has to send, with no top-up, fails this run: the forwarding fee and the
    /// wallet's own execution are paid on top. `ok: true` only if the
    /// transaction neither throws nor aborts; `ok: false` carries the exit code
    /// whenever there is one.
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
