//! Scripted [`WalletRead`] and [`WalletIo`] for the crate's tests.
//!
//! Each method returns the answers scripted for it in order and then repeats
//! the last one; before any is scripted it returns a default that neither
//! credits nor releases anything. Every call is recorded with its arguments.
//! Nothing here models the chain.

use std::{
    collections::VecDeque,
    ops::Deref,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use acki_nacki_interface::types::TxHash;
use async_trait::async_trait;

use super::{
    Absence, BridgeTx, Callback, LocalRun, SendAnswer, Settled, SignedSend, WalletIo, WalletRead,
    WalletTx,
};
use crate::{
    error::RelayerError, state::WalletAttempt, voucher::DepositIdentity, witness::DepositWitness,
};

/// A scripted answer; `Err` becomes [`RelayerError::AckiNacki`].
pub(crate) type Answer<T> = Result<T, &'static str>;

/// When the messages [`FakeWalletIo::sign`] makes by default expire: far
/// enough ahead for any test.
pub(crate) const FAKE_EXPIRE_UNIX: u64 = 4_000_000_000;

struct Script<T> {
    queue: VecDeque<T>,
    default: T,
}

impl<T: Clone> Script<T> {
    fn new(default: T) -> Self {
        Self {
            queue: VecDeque::new(),
            default,
        }
    }

    fn next(&mut self) -> T {
        match self.queue.len() {
            0 => self.default.clone(),
            1 => self.queue[0].clone(),
            _ => self.queue.pop_front().expect("queue is not empty"),
        }
    }
}

fn reply<T>(answer: Answer<T>) -> Result<T, RelayerError> {
    answer.map_err(|e| RelayerError::AckiNacki(e.to_owned()))
}

/// How the fake records a deposit identity: every part of it, so two
/// deposits of one EVM bridge, or of two bridges, never record alike.
pub(crate) fn identity_arg(id: &DepositIdentity) -> String {
    format!(
        "deposit {} chain {} bridge {:#x}",
        id.deposit_id, id.chain_id, id.contract_addr
    )
}

/// How the fake records a witness: what places its deposit log, so two
/// deposits of one receipt (another `log_index`) never record alike.
pub(crate) fn witness_arg(w: &DepositWitness) -> String {
    format!(
        "chain {} block {} tx {} log {}",
        w.chain_id, w.block_hash, w.tx_index, w.log_index
    )
}

struct ReadScripts {
    log: Vec<(&'static str, String)>,
    voucher_active: Script<Answer<bool>>,
    voucher_callback: Script<Answer<Option<Callback>>>,
    wallet_tx: Script<Answer<Option<WalletTx>>>,
    /// The `since_unix` of every `wallet_tx` call, in order.
    wallet_tx_since: Vec<u64>,
    bridge_tx: Script<Answer<Option<BridgeTx>>>,
    settle: Script<Answer<Option<Settled>>>,
    absence: Script<Answer<Absence>>,
    /// How long `bridge_tx` and `settle` take to answer.
    delay: std::time::Duration,
}

/// A reader with no wallet and no keys.
pub(crate) struct FakeWalletRead {
    inner: Mutex<ReadScripts>,
}

impl Default for FakeWalletRead {
    fn default() -> Self {
        Self {
            inner: Mutex::new(ReadScripts {
                log: Vec::new(),
                voucher_active: Script::new(Ok(false)),
                voucher_callback: Script::new(Ok(None)),
                wallet_tx: Script::new(Ok(None)),
                wallet_tx_since: Vec::new(),
                bridge_tx: Script::new(Ok(None)),
                settle: Script::new(Ok(None)),
                absence: Script::new(Ok(Absence::NotYet)),
                delay: std::time::Duration::ZERO,
            }),
        }
    }
}

impl FakeWalletRead {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn with<R>(&self, f: impl FnOnce(&mut ReadScripts) -> R) -> R {
        f(&mut self.inner.lock().expect("fake wallet lock"))
    }

    fn record(&self, name: &'static str, args: String) {
        self.with(|s| s.log.push((name, args)));
    }

    /// Names of the methods called, in order, of both traits.
    pub(crate) fn calls(&self) -> Vec<&'static str> {
        self.with(|s| s.log.iter().map(|(name, _)| *name).collect())
    }

    /// The time each `wallet_tx` call was told to read the history back to.
    pub(crate) fn wallet_tx_since(&self) -> Vec<u64> {
        self.with(|s| s.wallet_tx_since.clone())
    }

    /// The arguments of every call of `name`, in order, enough to tell two
    /// deposits apart:
    ///
    /// - `voucher_active`, `voucher_callback`: [`identity_arg`];
    /// - `dry_run_bridge`, `sign`: `"<value> "` and [`witness_arg`];
    /// - `wallet_tx`: `"<wallet> <message id>"`;
    /// - `absence`: `"<wallet> <message id> deposit <deposit id>"`;
    /// - `dry_run_wallet`, `send`: the message id;
    /// - `await_sent`: `"<message id> <tx hash>"`;
    /// - `bridge_tx`, `settle`: the hash in hex.
    pub(crate) fn args(&self, name: &str) -> Vec<String> {
        self.with(|s| {
            s.log
                .iter()
                .filter(|(n, _)| *n == name)
                .map(|(_, a)| a.clone())
                .collect()
        })
    }

    pub(crate) fn answer_voucher_active(&self, a: Answer<bool>) -> &Self {
        self.with(|s| s.voucher_active.queue.push_back(a));
        self
    }

    pub(crate) fn answer_voucher_callback(&self, a: Answer<Option<Callback>>) -> &Self {
        self.with(|s| s.voucher_callback.queue.push_back(a));
        self
    }

    /// The wallet's transaction found for the message, not aborted.
    pub(crate) fn answer_wallet_tx(&self, a: Answer<Option<TxHash>>) -> &Self {
        let a = a.map(|found| {
            found.map(|hash| WalletTx {
                hash,
                aborted: false,
            })
        });
        self.with(|s| s.wallet_tx.queue.push_back(a));
        self
    }

    /// The wallet's transaction found for the message, aborted.
    pub(crate) fn answer_aborted_wallet_tx(&self, hash: TxHash) -> &Self {
        self.with(|s| {
            s.wallet_tx.queue.push_back(Ok(Some(WalletTx {
                hash,
                aborted: true,
            })))
        });
        self
    }

    pub(crate) fn answer_bridge_tx(&self, a: Answer<Option<BridgeTx>>) -> &Self {
        self.with(|s| s.bridge_tx.queue.push_back(a));
        self
    }

    pub(crate) fn answer_settle(&self, a: Answer<Option<Settled>>) -> &Self {
        self.with(|s| s.settle.queue.push_back(a));
        self
    }

    pub(crate) fn answer_absence(&self, a: Answer<Absence>) -> &Self {
        self.with(|s| s.absence.queue.push_back(a));
        self
    }

    /// `bridge_tx` and `settle` answer `delay` after they are called, on the
    /// tokio clock.
    pub(crate) fn answer_after(&self, delay: std::time::Duration) -> &Self {
        self.with(|s| s.delay = delay);
        self
    }

    async fn wait(&self) {
        let delay = self.with(|s| s.delay);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
}

#[async_trait]
impl WalletRead for FakeWalletRead {
    async fn voucher_active(&self, id: &DepositIdentity) -> Result<bool, RelayerError> {
        self.record("voucher_active", identity_arg(id));
        reply(self.with(|s| s.voucher_active.next()))
    }

    async fn voucher_callback(
        &self,
        id: &DepositIdentity,
    ) -> Result<Option<Callback>, RelayerError> {
        self.record("voucher_callback", identity_arg(id));
        reply(self.with(|s| s.voucher_callback.next()))
    }

    async fn wallet_tx(
        &self,
        wallet: &str,
        message_id: &str,
        since_unix: u64,
    ) -> Result<Option<WalletTx>, RelayerError> {
        self.record("wallet_tx", format!("{wallet} {message_id}"));
        reply(self.with(|s| {
            s.wallet_tx_since.push(since_unix);
            s.wallet_tx.next()
        }))
    }

    async fn bridge_tx(&self, wallet_tx: &TxHash) -> Result<Option<BridgeTx>, RelayerError> {
        self.record("bridge_tx", hex::encode(wallet_tx));
        self.wait().await;
        reply(self.with(|s| s.bridge_tx.next()))
    }

    async fn settle(&self, bridge_tx: &TxHash) -> Result<Option<Settled>, RelayerError> {
        self.record("settle", hex::encode(bridge_tx));
        self.wait().await;
        reply(self.with(|s| s.settle.next()))
    }

    async fn absence(&self, attempt: &WalletAttempt) -> Result<Absence, RelayerError> {
        self.record(
            "absence",
            format!(
                "{} {} deposit {}",
                attempt.wallet, attempt.message_id, attempt.deposit_id
            ),
        );
        reply(self.with(|s| s.absence.next()))
    }
}

struct IoScripts {
    dry_run_bridge: Script<Answer<LocalRun>>,
    /// Scripted messages; with none, `sign` makes one per call.
    sign: Script<Option<Answer<SignedSend>>>,
    signed: u64,
    dry_run_wallet: Script<Answer<LocalRun>>,
    send: Script<SendAnswer>,
    await_sent: Script<Answer<Option<TxHash>>>,
    /// With a clock, a message `sign` makes expires this many seconds after
    /// the clock's time of signing; without one, at [`FAKE_EXPIRE_UNIX`].
    lifetime: Option<(Arc<AtomicU64>, u64)>,
    /// How long the next calls of one method take, on a test's clock.
    takes: Vec<(&'static str, Arc<AtomicU64>, VecDeque<u64>)>,
}

/// Runs inside [`FakeWalletIo::send`], before it answers: a test sees there
/// what the caller had done by the time the message left it.
type OnSend = Box<dyn Fn(&SignedSend) + Send + Sync>;

/// A wallet and its reader. Read answers are scripted through the reader it
/// dereferences to; both traits record into one call list.
///
/// By default both local runs pass, `sign` makes a new 1,000-character
/// message per call (ids `0…01`, `0…02`, … as 64 hex digits, carrying the
/// value it was given), `send` answers [`SendAnswer::InDoubt`] and
/// `await_sent` finds nothing.
pub(crate) struct FakeWalletIo {
    read: FakeWalletRead,
    wallet: String,
    io: Mutex<IoScripts>,
    on_send: Mutex<Option<OnSend>>,
}

const PASSED: LocalRun = LocalRun {
    ok: true,
    exit_code: Some(0),
    refusal: None,
};

impl FakeWalletIo {
    pub(crate) fn new(wallet: &str) -> Self {
        Self {
            read: FakeWalletRead::new(),
            wallet: wallet.to_owned(),
            io: Mutex::new(IoScripts {
                dry_run_bridge: Script::new(Ok(PASSED)),
                sign: Script::new(None),
                signed: 0,
                dry_run_wallet: Script::new(Ok(PASSED)),
                send: Script::new(SendAnswer::InDoubt {
                    reason: "the fake wallet has no scripted answer to send".to_owned(),
                }),
                await_sent: Script::new(Ok(None)),
                lifetime: None,
                takes: Vec::new(),
            }),
            on_send: Mutex::new(None),
        }
    }

    /// The messages `sign` makes from now on expire `secs` after `clock`'s
    /// time of signing.
    pub(crate) fn expire_after(&self, clock: Arc<AtomicU64>, secs: u64) -> &Self {
        self.with(|s| s.lifetime = Some((clock, secs)));
        self
    }

    /// The next calls of `method` (`dry_run_bridge`, `sign` or
    /// `dry_run_wallet`) take `secs` each, in order, on `clock`: the clock is
    /// moved on before the call answers. Later calls take no time.
    pub(crate) fn takes(
        &self,
        method: &'static str,
        clock: Arc<AtomicU64>,
        secs: impl IntoIterator<Item = u64>,
    ) -> &Self {
        self.with(|s| s.takes.push((method, clock, secs.into_iter().collect())));
        self
    }

    /// Spends the time scripted for the next call of `method`.
    fn spend(&self, method: &str) {
        self.with(|s| {
            for (m, clock, secs) in &mut s.takes {
                if *m == method {
                    if let Some(secs) = secs.pop_front() {
                        clock.fetch_add(secs, Ordering::SeqCst);
                    }
                }
            }
        });
    }

    /// Call `f` with each message handed to `send`, at the moment it is
    /// handed over.
    pub(crate) fn on_send(&self, f: impl Fn(&SignedSend) + Send + Sync + 'static) {
        *self.on_send.lock().expect("fake wallet lock") = Some(Box::new(f));
    }

    fn with<R>(&self, f: impl FnOnce(&mut IoScripts) -> R) -> R {
        f(&mut self.io.lock().expect("fake wallet lock"))
    }

    /// Ids of the messages handed to `send`, in order.
    pub(crate) fn sent_message_ids(&self) -> Vec<String> {
        self.read.args("send")
    }

    pub(crate) fn answer_dry_run_bridge(&self, a: Answer<LocalRun>) -> &Self {
        self.with(|s| s.dry_run_bridge.queue.push_back(a));
        self
    }

    pub(crate) fn answer_sign(&self, a: Answer<SignedSend>) -> &Self {
        self.with(|s| s.sign.queue.push_back(Some(a)));
        self
    }

    pub(crate) fn answer_dry_run_wallet(&self, a: Answer<LocalRun>) -> &Self {
        self.with(|s| s.dry_run_wallet.queue.push_back(a));
        self
    }

    pub(crate) fn answer_send(&self, a: SendAnswer) -> &Self {
        self.with(|s| s.send.queue.push_back(a));
        self
    }

    pub(crate) fn answer_await_sent(&self, a: Answer<Option<TxHash>>) -> &Self {
        self.with(|s| s.await_sent.queue.push_back(a));
        self
    }
}

impl Deref for FakeWalletIo {
    type Target = FakeWalletRead;

    fn deref(&self) -> &FakeWalletRead {
        &self.read
    }
}

#[async_trait]
impl WalletRead for FakeWalletIo {
    async fn voucher_active(&self, id: &DepositIdentity) -> Result<bool, RelayerError> {
        self.read.voucher_active(id).await
    }

    async fn voucher_callback(
        &self,
        id: &DepositIdentity,
    ) -> Result<Option<Callback>, RelayerError> {
        self.read.voucher_callback(id).await
    }

    async fn wallet_tx(
        &self,
        wallet: &str,
        message_id: &str,
        since_unix: u64,
    ) -> Result<Option<WalletTx>, RelayerError> {
        self.read.wallet_tx(wallet, message_id, since_unix).await
    }

    async fn bridge_tx(&self, wallet_tx: &TxHash) -> Result<Option<BridgeTx>, RelayerError> {
        self.read.bridge_tx(wallet_tx).await
    }

    async fn settle(&self, bridge_tx: &TxHash) -> Result<Option<Settled>, RelayerError> {
        self.read.settle(bridge_tx).await
    }

    async fn absence(&self, attempt: &WalletAttempt) -> Result<Absence, RelayerError> {
        self.read.absence(attempt).await
    }
}

#[async_trait]
impl WalletIo for FakeWalletIo {
    fn wallet(&self) -> String {
        self.wallet.clone()
    }

    async fn dry_run_bridge(
        &self,
        witness: &DepositWitness,
        value: u64,
    ) -> Result<LocalRun, RelayerError> {
        self.read.record(
            "dry_run_bridge",
            format!("{value} {}", witness_arg(witness)),
        );
        self.spend("dry_run_bridge");
        reply(self.with(|s| s.dry_run_bridge.next()))
    }

    async fn sign(&self, witness: &DepositWitness, value: u64) -> Result<SignedSend, RelayerError> {
        self.read
            .record("sign", format!("{value} {}", witness_arg(witness)));
        self.spend("sign");
        let (scripted, expire_unix) = self.with(|s| {
            s.signed += 1;
            let expire_unix = s
                .lifetime
                .as_ref()
                .map_or(FAKE_EXPIRE_UNIX, |(clock, secs)| {
                    clock.load(Ordering::SeqCst) + secs
                });
            (s.sign.next().ok_or(s.signed), expire_unix)
        });
        match scripted {
            Ok(answer) => reply(answer),
            Err(n) => Ok(SignedSend {
                boc_base64: "A".repeat(1_000),
                message_id: format!("{n:064x}"),
                expire_unix,
                value,
                time_ms: expire_unix * 1000,
            }),
        }
    }

    async fn dry_run_wallet(&self, msg: &SignedSend) -> Result<LocalRun, RelayerError> {
        self.read.record("dry_run_wallet", msg.message_id.clone());
        self.spend("dry_run_wallet");
        reply(self.with(|s| s.dry_run_wallet.next()))
    }

    async fn send(&self, msg: &SignedSend) -> SendAnswer {
        self.read.record("send", msg.message_id.clone());
        if let Some(f) = self.on_send.lock().expect("fake wallet lock").as_ref() {
            f(msg);
        }
        self.with(|s| s.send.next())
    }

    async fn await_sent(
        &self,
        msg: &SignedSend,
        tx_hash: &str,
    ) -> Result<Option<TxHash>, RelayerError> {
        self.read
            .record("await_sent", format!("{} {tx_hash}", msg.message_id));
        reply(self.with(|s| s.await_sent.next()))
    }
}
