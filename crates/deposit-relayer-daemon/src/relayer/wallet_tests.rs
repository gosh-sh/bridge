//! The tick on the wallet path, against the scripted wallet of
//! `wallet::fake`: the order of a paid send, and what each outcome does to the
//! recorded attempt, to both counters and to the deposit's place in the lists.

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use acki_nacki_interface::{types::TxHash, TvmAckiNacki, TvmClientConfig};
use alloy::primitives::{Address, Bytes, B256, U256};
use deposit_receipt::MAX_MESSAGE_BASE64;
use tempfile::{tempdir, TempDir};

use super::*;
use crate::{
    source::InMemoryDepositSource,
    state::{RealStateFs, StateFs, WalletAttempt},
    submitter::{AnInterfaceSubmitter, AnSubmitConfig, MockAnSubmitter},
    wallet::{
        fake::{FakeWalletIo, FakeWalletRead},
        Absence, BridgeTx, Callback, CallbackOutcome, LocalRun, RecoveryDetails, Refusal,
        SendAnswer, Settled, SignedSend, USDC_ECC_ID,
    },
    witness::{DepositWitness, MockWitnessBuilder},
};

const WALLET_A: &str = "0:aa::bb";
const WALLET_B: &str = "0:cc::dd";
const NOW: u64 = 1_800_000_000;
const CAP: u32 = 20;
const WALLET_TX: TxHash = [0x11; 32];
const BRIDGE_TX: TxHash = [0x22; 32];
/// With the mock's 600-byte header and one 100-byte proof node, a log index
/// of 250 puts the estimate at 533,100 gas: over what an external message may
/// spend, well within a transaction.
const WALLET_LOG: u64 = 250;

type R = Relayer<InMemoryDepositSource, StandBuilder, MockAnSubmitter>;

/// The mock's witness, with its builds counted. It can fail, or answer with
/// the witness of the next log of the same receipt: another deposit's.
#[derive(Default)]
struct StandBuilder {
    builds: AtomicUsize,
    fails: AtomicBool,
    foreign: AtomicBool,
}

impl StandBuilder {
    fn builds(&self) -> usize {
        self.builds.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl WitnessBuilder for StandBuilder {
    async fn build(&self, event: &DepositEvent) -> Result<DepositWitness, RelayerError> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        if self.fails.load(Ordering::SeqCst) {
            return Err(RelayerError::ProofGeneration(
                "the source RPC is down".to_owned(),
            ));
        }
        let mut witness = MockWitnessBuilder::new().witness_for(event);
        if self.foreign.load(Ordering::SeqCst) {
            witness.log_index += 1;
        }
        Ok(witness)
    }
}

/// The mock's witness, with deposit 0's header and its one proof node of the
/// lengths given.
struct Oversized {
    header_len: usize,
    node_len: usize,
}

#[async_trait::async_trait]
impl WitnessBuilder for Oversized {
    async fn build(&self, event: &DepositEvent) -> Result<DepositWitness, RelayerError> {
        let mut witness = MockWitnessBuilder::new().witness_for(event);
        if event.deposit_id == 0 {
            witness.header = Bytes::from(vec![0xf9; self.header_len]);
            witness.receipt_proof = vec![Bytes::from(vec![0xf8; self.node_len])];
        }
        Ok(witness)
    }
}

/// The mock's external path with its message measured otherwise: by the live
/// client, which encodes offline, or by a measurement that fails for the
/// deposits of one block. Every measurement is counted.
struct Measured {
    mock: MockAnSubmitter,
    live: Option<AnInterfaceSubmitter<TvmAckiNacki>>,
    fails_in_block: Option<u64>,
    measured: AtomicUsize,
}

impl Measured {
    fn live() -> Self {
        let keys = tvm_client::crypto::generate_random_sign_keys(
            crate::voucher::offline_context().unwrap(),
        )
        .unwrap();
        let client = TvmAckiNacki::connect(TvmClientConfig {
            graphql_endpoints: vec!["http://127.0.0.1:1/graphql".to_owned()],
            keys,
            bridge_abi: crate::an_config::bridge_abi(),
            watch: Default::default(),
        })
        .unwrap();
        let dapp = "1c".repeat(32);
        Self {
            live: Some(AnInterfaceSubmitter::new(
                Arc::new(client),
                AnSubmitConfig {
                    from: format!("{dapp}::{}", "ff".repeat(32)),
                    token_bridge: format!("{dapp}::{dapp}"),
                    confirm_timeout_secs: 1,
                },
            )),
            ..Self::failing_in_block(None)
        }
    }

    fn failing_in_block(block_number: Option<u64>) -> Self {
        Self {
            mock: MockAnSubmitter::accepting(),
            live: None,
            fails_in_block: block_number,
            measured: AtomicUsize::new(0),
        }
    }

    fn measured(&self) -> usize {
        self.measured.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl AnSubmitter for Measured {
    async fn is_block_accepted(&self, event: &DepositEvent) -> Result<bool, RelayerError> {
        self.mock.is_block_accepted(event).await
    }

    async fn is_finalized(&self, event: &DepositEvent) -> Result<bool, RelayerError> {
        self.mock.is_finalized(event).await
    }

    async fn finalize_message_len(&self, witness: &DepositWitness) -> Result<usize, RelayerError> {
        self.measured.fetch_add(1, Ordering::SeqCst);
        if self.fails_in_block == Some(witness.block_number) {
            return Err(RelayerError::AckiNacki("the encoder failed".to_owned()));
        }
        match &self.live {
            Some(live) => live.finalize_message_len(witness).await,
            None => self.mock.finalize_message_len(witness).await,
        }
    }

    async fn submit(
        &self,
        event: &DepositEvent,
        witness: &DepositWitness,
    ) -> Result<SubmitOutcome, RelayerError> {
        self.mock.submit(event, witness).await
    }
}

fn deposit(id: u64, log_index: u64) -> DepositEvent {
    DepositEvent {
        deposit_id: id,
        token: Address::repeat_byte(0x7c),
        sender: Address::repeat_byte(0x11),
        amount: U256::from(id * 1000 + 1),
        an_account: B256::repeat_byte(0x33),
        timestamp: U256::from(1_700_000_000u64),
        tx_hash: B256::repeat_byte(0xaa),
        log_index,
        block_number: 100 + id,
        block_hash: B256::repeat_byte(0xcd),
        source_contract: Address::repeat_byte(0x22),
        source_chain_id: 1,
    }
}

/// The id of the `n`-th message the fake wallet signs by default.
fn message_id(n: u64) -> String {
    format!("{n:064x}")
}

/// The id of the message an earlier run recorded.
fn saved_message() -> String {
    "ab".repeat(32)
}

fn signed(deposit: &DepositEvent, message_id: &str, expire_unix: u64) -> SignedSend {
    SignedSend {
        boc_base64: "A".repeat(1_000),
        message_id: message_id.to_owned(),
        expire_unix,
        value: MockWitnessBuilder::new()
            .witness_for(deposit)
            .wallet_value(),
        time_ms: 1_700_000_000_000,
    }
}

fn accepted() -> SendAnswer {
    SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    }
}

fn in_doubt() -> SendAnswer {
    SendAnswer::InDoubt {
        reason: "the node did not answer in time".to_owned(),
    }
}

fn bridge_tx(exit_code: i32) -> BridgeTx {
    BridgeTx {
        hash: BRIDGE_TX,
        aborted: exit_code != 0,
        exit_code: Some(exit_code),
    }
}

/// A wallet too short for the value it attaches and the fees.
fn failing_run() -> LocalRun {
    LocalRun {
        ok: false,
        exit_code: Some(37),
        refusal: Some(Refusal::NoFunds),
    }
}

fn passing_run() -> LocalRun {
    LocalRun {
        ok: true,
        exit_code: Some(0),
        refusal: None,
    }
}

fn not_taken() -> SendAnswer {
    SendAnswer::NotTaken {
        reason: "QUEUE_OVERFLOW".to_owned(),
    }
}

fn not_deployed() -> Settled {
    Settled::VoucherNotDeployed {
        reason: "DepositVoucher deploy failed; nothing was minted".to_owned(),
    }
}

/// The node takes the message, and the wallet's and the bridge's
/// transactions show; what the bridge transaction led to is the test's.
fn reaches_the_bridge(io: &FakeWalletIo) {
    io.answer_send(accepted())
        .answer_await_sent(Ok(Some(WALLET_TX)))
        .answer_bridge_tx(Ok(Some(bridge_tx(0))));
}

/// A bridge transaction that exited 0 and a voucher callback that credited.
fn bridge_credits(read: &FakeWalletRead) {
    read.answer_bridge_tx(Ok(Some(bridge_tx(0))))
        .answer_settle(Ok(Some(Settled::Credited)));
}

/// The node takes every message, the wallet's transaction shows and the
/// deposit is credited.
fn credits(io: &FakeWalletIo) {
    io.answer_send(accepted())
        .answer_await_sent(Ok(Some(WALLET_TX)));
    bridge_credits(io);
}

/// The recorded message is found in the wallet's history and credited.
fn found_and_credited(read: &FakeWalletRead) {
    read.answer_wallet_tx(Ok(Some(WALLET_TX)));
    bridge_credits(read);
}

fn callback(deposit: &DepositEvent, success: bool) -> Callback {
    Callback {
        outcome: if success {
            CallbackOutcome::Paid
        } else {
            CallbackOutcome::Failed
        },
        details: RecoveryDetails {
            chain_id: deposit.source_chain_id,
            evm_bridge: deposit.source_contract,
            deposit_id: deposit.deposit_id,
            recipient: format!("0:{}", "77".repeat(32)),
            amount: 1_000_000,
            evm_token: deposit.token,
            token_id: Some(USDC_ECC_ID),
            callback_tx: Some("cc".repeat(32)),
            callback_exit_code: Some(235),
        },
    }
}

/// A state directory, a deposit source, an external submitter and a clock
/// that moves only when a test moves it.
struct Stand {
    _dir: TempDir,
    path: PathBuf,
    source: Arc<InMemoryDepositSource>,
    builder: Arc<StandBuilder>,
    submitter: Arc<MockAnSubmitter>,
    clock: Arc<AtomicU64>,
    skip_after_attempts: Option<u32>,
}

impl Stand {
    fn with_deposits(deposits: impl IntoIterator<Item = DepositEvent>) -> Self {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let source = Arc::new(InMemoryDepositSource::new());
        for d in deposits {
            source.insert(d);
        }
        Self {
            _dir: dir,
            path,
            source,
            builder: Arc::new(StandBuilder::default()),
            submitter: Arc::new(MockAnSubmitter::accepting()),
            clock: Arc::new(AtomicU64::new(NOW)),
            skip_after_attempts: None,
        }
    }

    /// Relayers of this stand park a deposit after `attempts` failed ones.
    fn skipping_after(mut self, attempts: u32) -> Self {
        self.skip_after_attempts = Some(attempts);
        self
    }

    /// Neither a reader nor a wallet, as in `--dry-run`.
    fn bare(&self) -> R {
        self.with_parts(self.builder.clone(), self.submitter.clone())
    }

    /// [`Self::bare`] with a witness builder and an external path of the
    /// test's own.
    fn with_parts<W: WitnessBuilder, A: AnSubmitter>(
        &self,
        builder: Arc<W>,
        submitter: Arc<A>,
    ) -> Relayer<InMemoryDepositSource, W, A> {
        let cfg = RelayerConfig {
            outstanding_backoff_secs: 0,
            poll_interval: Duration::ZERO,
            skip_after_attempts: self.skip_after_attempts,
            ..RelayerConfig::new(&self.path)
        };
        let clock = self.clock.clone();
        Relayer::new(cfg, self.source.clone(), builder, submitter)
            .unwrap()
            .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn reading(&self, reader: Arc<dyn WalletRead>) -> R {
        self.bare().with_wallet_reader(reader)
    }

    fn sending(&self, io: &Arc<FakeWalletIo>, max_sends_per_day: u32) -> R {
        self.bare()
            .with_wallet_reader(io.clone())
            .with_wallet(io.clone(), max_sends_per_day)
    }

    fn on_disk(&self) -> RelayerState {
        RelayerState::load(&self.path).unwrap().unwrap()
    }

    fn advance(&self, secs: u64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
    }

    /// A state file in which an earlier run recorded a send for `deposit`
    /// from `wallet`, as it was on disk when the message left: `sent` is
    /// still `false`.
    fn save_open_attempt(&self, deposit: &DepositEvent, wallet: &str) {
        let mut s = RelayerState::default();
        s.record_pending(
            deposit.deposit_id,
            NOW - 60,
            0,
            Some(deposit_log_ref(deposit)),
        );
        s.reserve_wallet_attempt(
            WalletAttempt {
                deposit_id: deposit.deposit_id,
                message_id: saved_message(),
                expire_unix: NOW + 60,
                wallet: wallet.to_owned(),
                reserved_unix: 0,
                sent: false,
                time_ms: 0,
            },
            NOW - 60,
        )
        .unwrap();
        s.save_durable(&self.path).unwrap();
    }

    /// The state file at the moment `io` hands a message to the node.
    fn watch_sends(&self, io: &FakeWalletIo) -> Arc<Mutex<Option<RelayerState>>> {
        let seen = Arc::new(Mutex::new(None));
        let (slot, path) = (seen.clone(), self.path.clone());
        io.on_send(move |_| *slot.lock().unwrap() = RelayerState::load(&path).unwrap());
        seen
    }

    /// A state file in which the deposit has had two sends from the wallet,
    /// both spent and settled, the second by meeting a voucher whose callback
    /// was not found: no send is open.
    fn save_two_spent_sends(&self, deposit: &DepositEvent) {
        let mut s = RelayerState::default();
        s.record_pending(
            deposit.deposit_id,
            NOW - 300,
            0,
            Some(deposit_log_ref(deposit)),
        );
        for (n, at) in [(1u8, NOW - 300), (2, NOW - 200)] {
            s.reserve_wallet_attempt(
                WalletAttempt {
                    deposit_id: deposit.deposit_id,
                    message_id: format!("{n:02x}").repeat(32),
                    expire_unix: at + 60,
                    wallet: WALLET_A.to_owned(),
                    reserved_unix: 0,
                    sent: false,
                    time_ms: 0,
                },
                at,
            )
            .unwrap();
            s.mark_wallet_attempt_sent(deposit.deposit_id).unwrap();
            s.close_wallet_attempt(deposit.deposit_id, None).unwrap();
        }
        assert_eq!(s.wallet_sends_for(deposit.deposit_id), 2);
        s.save(&self.path).unwrap();
    }
}

/// Ticks until `io` has handed `sends` messages over, at most `ticks` times.
async fn tick_until_sent(r: &mut R, io: &FakeWalletIo, sends: usize, ticks: usize) {
    for _ in 0..ticks {
        if io.sent_message_ids().len() >= sends {
            return;
        }
        r.tick().await.unwrap();
    }
}

/// The real file system with every step of a durable save written into
/// `log`, the log the fake wallet's `send` writes into as well. A step set to
/// fail fails before it runs, from its `n`-th call on.
struct RecordingFs {
    log: Arc<Mutex<Vec<String>>>,
    fail: Mutex<Option<(&'static str, usize)>>,
}

impl RecordingFs {
    fn new(log: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            log,
            fail: Mutex::new(None),
        }
    }

    /// `step` fails from its `nth` call on (counting from 1, over the whole
    /// test); `None` lets every step through.
    fn fail_from(&self, step: Option<(&'static str, usize)>) {
        *self.fail.lock().unwrap() = step;
    }

    fn step(&self, name: &'static str) -> std::io::Result<()> {
        let mut log = self.log.lock().unwrap();
        log.push(name.to_owned());
        let calls = log.iter().filter(|s| *s == name).count();
        if let Some((step, nth)) = *self.fail.lock().unwrap() {
            if step == name && calls >= nth {
                return Err(std::io::Error::other(format!("{name} failed")));
            }
        }
        Ok(())
    }
}

impl StateFs for RecordingFs {
    fn write_and_sync(&self, tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
        self.step("write_and_sync")?;
        RealStateFs.write_and_sync(tmp, bytes)
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.step("rename")?;
        RealStateFs.rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.step("sync_dir")?;
        RealStateFs.sync_dir(dir)
    }
}

#[tokio::test]
async fn a_wallet_path_deposit_is_sent_from_the_wallet_and_credited() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::Finalized {
            deposit_id: 0,
            tx_hash,
        } => assert_eq!(tx_hash, Some(BRIDGE_TX)),
        other => panic!("expected Finalized(0), got {other:?}"),
    }
    assert_eq!(io.calls(), [
        "voucher_active",
        "dry_run_bridge",
        "sign",
        "dry_run_wallet",
        "send",
        "await_sent",
        "bridge_tx",
        "settle"
    ]);
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
    // Nothing went out as an external message; its length was measured.
    assert_eq!(stand.submitter.calls(), [
        "is_finalized",
        "is_block_accepted",
        "finalize_message_len"
    ]);
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert!(s.outstanding_deposits.is_empty());
    assert_eq!(s.last_finalized_deposit_id, Some(0));
    assert_eq!(s.wallet_sends_last_day(NOW), 1);
}

#[tokio::test]
async fn without_a_wallet_it_goes_to_wallet_deposit_ids_and_the_cursor_moves_on() {
    // No wallet at all, and a wallet with sending turned off.
    for max_sends_per_day in [None, Some(0)] {
        let stand = Stand::with_deposits([deposit(0, WALLET_LOG), deposit(1, 0)]);
        let reader = Arc::new(FakeWalletRead::new());
        let io = Arc::new(FakeWalletIo::new(WALLET_A));
        let mut r = stand.reading(reader.clone());
        if let Some(cap) = max_sends_per_day {
            r = r.with_wallet(io.clone(), cap);
        }
        assert!(
            matches!(r.tick().await.unwrap(), TickOutcome::WalletNeeded {
                deposit_id: 0
            }),
            "{max_sends_per_day:?}"
        );
        assert_eq!(r.state().wallet_deposit_ids, [0]);
        assert_eq!(
            r.state().ready_outstanding(u64::MAX),
            None,
            "a deposit set aside for a wallet is not retried"
        );
        assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
            deposit_id: 1,
            ..
        }));
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::NotYetAvailable {
                deposit_id: 2
            }
        ));
        // The voucher is read once, before the deposit is set aside: one whose
        // callback failed needs the owner, not a wallet.
        assert_eq!(reader.calls(), ["voucher_active"]);
        assert!(io.calls().is_empty());
        assert_eq!(stand.on_disk().wallet_deposit_ids, [0]);
    }
}

/// Without a sender, a voucher that could not be read decides nothing: the
/// deposit is not set aside in `wallet_deposit_ids`, where it would wait for a
/// start with a wallet, but read again a minute later. A voucher whose
/// callback failed needs the owner, and a credited one needs nothing.
#[tokio::test]
async fn without_a_wallet_a_voucher_that_could_not_be_read_is_read_again_not_set_aside() {
    for max_sends_per_day in [None, Some(0)] {
        let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
        let reader = Arc::new(FakeWalletRead::new());
        reader
            .answer_voucher_active(Err("the voucher could not be read"))
            .answer_voucher_active(Ok(false));
        let mut r = stand.reading(reader.clone());
        if let Some(cap) = max_sends_per_day {
            r = r.with_wallet(Arc::new(FakeWalletIo::new(WALLET_A)), cap);
        }
        match r.tick().await.unwrap() {
            TickOutcome::WalletWaiting {
                deposit_id: 0,
                reason,
            } => assert!(reason.contains("could not be read"), "{reason}"),
            other => panic!("expected WalletWaiting(0), got {other:?}"),
        }
        assert!(
            r.state().wallet_deposit_ids.is_empty(),
            "{max_sends_per_day:?}"
        );
        assert_eq!(r.state().ready_outstanding(NOW + 59), None);
        stand.advance(60);
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::WalletNeeded {
                deposit_id: 0
            }
        ));
        assert_eq!(reader.calls(), ["voucher_active", "voucher_active"]);
        assert_eq!(stand.on_disk().wallet_deposit_ids, [0]);
    }
}

/// A deposit no message can carry is unprovable whether or not a wallet is
/// configured: its length is known without one. Without a wallet, or with
/// sends off, it is not set aside in `wallet_deposit_ids`, where it would wait
/// for a wallet that could not send it either.
#[tokio::test]
async fn without_a_wallet_a_deposit_too_long_for_any_message_is_unprovable_not_set_aside() {
    for max_sends_per_day in [None, Some(0)] {
        let io = Arc::new(FakeWalletIo::new(WALLET_A));

        // The external message, encoded, is over the limit.
        let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
        stand.submitter.set_message_len(MAX_MESSAGE_BASE64 + 1);
        let mut r = stand.reading(Arc::new(FakeWalletRead::new()));
        if let Some(cap) = max_sends_per_day {
            r = r.with_wallet(io.clone(), cap);
        }
        match r.tick().await.unwrap() {
            TickOutcome::Unprovable {
                deposit_id: 0,
                reason,
            } => assert!(
                reason.contains(&format!("{} characters", MAX_MESSAGE_BASE64 + 1)),
                "{reason}"
            ),
            other => panic!("{max_sends_per_day:?}: expected Unprovable(0), got {other:?}"),
        }
        let s = stand.on_disk();
        assert_eq!(s.unprovable_deposit_ids, [0], "{max_sends_per_day:?}");
        assert!(s.wallet_deposit_ids.is_empty(), "{max_sends_per_day:?}");

        // The header and the proof alone are over it: nothing is encoded.
        let stand = Stand::with_deposits([deposit(0, 0)]);
        let builder = Arc::new(Oversized {
            header_len: 600,
            node_len: 300_000,
        });
        assert_eq!(
            builder.build(&deposit(0, 0)).await.unwrap().gas_path(),
            GasPath::Wallet
        );
        let submitter = Arc::new(Measured::live());
        let mut r = stand
            .with_parts(builder, submitter.clone())
            .with_wallet_reader(Arc::new(FakeWalletRead::new()));
        if let Some(cap) = max_sends_per_day {
            r = r.with_wallet(io.clone(), cap);
        }
        match r.tick().await.unwrap() {
            TickOutcome::Unprovable {
                deposit_id: 0,
                reason,
            } => assert!(reason.contains("300600 bytes"), "{reason}"),
            other => panic!("{max_sends_per_day:?}: expected Unprovable(0), got {other:?}"),
        }
        assert_eq!(submitter.measured(), 0, "nothing is encoded");
        let s = stand.on_disk();
        assert_eq!(s.unprovable_deposit_ids, [0], "{max_sends_per_day:?}");
        assert!(s.wallet_deposit_ids.is_empty(), "{max_sends_per_day:?}");
        assert!(io.calls().is_empty(), "{:?}", io.calls());
    }
}

#[tokio::test]
async fn starting_with_a_wallet_requeues_wallet_deposit_ids() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let mut r = stand.reading(Arc::new(FakeWalletRead::new()));
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletNeeded {
            deposit_id: 0
        }
    ));
    drop(r);

    // A start with sending off leaves the deposit aside.
    let r = stand.sending(&Arc::new(FakeWalletIo::new(WALLET_A)), 0);
    assert_eq!(r.state().wallet_deposit_ids, [0]);
    drop(r);

    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    assert!(r.state().wallet_deposit_ids.is_empty());
    assert_eq!(r.state().ready_outstanding(NOW), Some(0));
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
    assert!(stand.on_disk().wallet_deposit_ids.is_empty());
}

#[tokio::test]
async fn a_bridge_dry_run_refusal_sends_nothing_and_keeps_both_counters() {
    // Handled as an external refusal with the same code: a receipt proof the
    // bridge refuses counts as a failure, a paused lane only waits.
    for (code, name) in [(302, "ERR_NODE_HASH"), (231, "ERR_PAUSED")] {
        let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
        let io = Arc::new(FakeWalletIo::new(WALLET_A));
        io.answer_dry_run_bridge(Ok(LocalRun {
            ok: false,
            exit_code: Some(code),
            refusal: None,
        }));
        let mut r = stand.sending(&io, CAP);
        let reason = match r.tick().await.unwrap() {
            TickOutcome::AnRejected {
                deposit_id: 0,
                reason,
            } if code == 302 => reason,
            TickOutcome::AnPending {
                deposit_id: 0,
                reason,
            } if code == 231 => reason,
            other => panic!("{code}: {other:?}"),
        };
        assert!(reason.contains(name), "{reason}");
        assert_eq!(io.calls(), ["voucher_active", "dry_run_bridge"]);
        let s = stand.on_disk();
        assert_eq!(s.wallet_sends_last_day(NOW), 0);
        assert_eq!(s.wallet_sends_for(0), 0);
        assert!(s.wallet_attempts.is_empty());
        assert_eq!(s.outstanding_attempts(0), u32::from(code == 302));
        assert!(s.parked_deposit_ids.is_empty());
    }
}

/// A call over the executor's cell limit on the bridge can never go out: the
/// deposit is unprovable, and nothing is signed.
#[tokio::test]
async fn a_call_too_large_for_the_bridge_in_the_local_run_is_unprovable() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_dry_run_bridge(Ok(LocalRun {
        ok: false,
        exit_code: None,
        refusal: Some(Refusal::TooLarge),
    }));
    let mut r = stand.sending(&io, CAP);
    let outcome = r.tick().await.unwrap();
    assert!(
        matches!(outcome, TickOutcome::Unprovable {
            deposit_id: 0,
            ..
        }),
        "{outcome:?}"
    );
    assert_eq!(stand.on_disk().unprovable_deposit_ids, [0]);
    assert_eq!(io.calls(), ["voucher_active", "dry_run_bridge"]);
}

/// A wallet whose own code refuses the call is the operator's to fix, not a
/// failure of the deposit: it waits five minutes, uncounted, and says why.
#[tokio::test]
async fn a_wallet_that_refuses_the_call_leaves_the_deposit_waiting_uncounted() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]).skipping_after(1);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_dry_run_wallet(Ok(LocalRun {
        ok: false,
        exit_code: Some(100),
        refusal: None,
    }));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("refuses the signed call"), "{reason}"),
        other => panic!("expected WalletWaiting(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert_eq!(s.outstanding_attempts(0), 0);
    assert!(s.parked_deposit_ids.is_empty());
    assert!(s.outstanding(0).unwrap().retry_after_unix >= NOW + 300);
    assert!(io.sent_message_ids().is_empty());
}

/// A bridge that runs nothing is the owner's to fix, not a failure of the
/// deposit: it waits five minutes, uncounted, and says why.
#[tokio::test]
async fn a_frozen_bridge_in_the_local_run_leaves_the_deposit_waiting_uncounted() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]).skipping_after(1);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_dry_run_bridge(Ok(LocalRun {
        ok: false,
        exit_code: None,
        refusal: Some(Refusal::AccountState("is frozen or deleted")),
    }));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            reason,
        } => assert!(
            reason.contains("the bridge is frozen or deleted"),
            "{reason}"
        ),
        other => panic!("expected WalletWaiting(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert_eq!(s.outstanding_attempts(0), 0);
    assert!(s.parked_deposit_ids.is_empty());
    assert!(s.outstanding(0).unwrap().retry_after_unix >= NOW + 300);
    assert_eq!(io.calls(), ["voucher_active", "dry_run_bridge"]);
}

#[tokio::test]
async fn the_attempt_is_written_durably_before_the_send() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let log = Arc::new(Mutex::new(Vec::new()));
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(in_doubt());
    let at_send = Arc::new(Mutex::new(None));
    {
        let (log, at_send, path) = (log.clone(), at_send.clone(), stand.path.clone());
        io.on_send(move |msg| {
            log.lock().unwrap().push(format!("send {}", msg.message_id));
            *at_send.lock().unwrap() = RelayerState::load(&path).unwrap();
        });
    }
    let mut r = stand
        .sending(&io, CAP)
        .with_state_fs(Arc::new(RecordingFs::new(log.clone())));
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert_eq!(*log.lock().unwrap(), [
        "write_and_sync".to_owned(),
        "rename".to_owned(),
        "sync_dir".to_owned(),
        format!("send {}", message_id(1)),
    ]);
    let disk = at_send
        .lock()
        .unwrap()
        .clone()
        .expect("a state file at the send");
    let attempt = disk
        .open_wallet_attempt(0)
        .expect("the attempt was on disk when the message left");
    assert_eq!(attempt.message_id, message_id(1));
    assert_eq!(attempt.wallet, WALLET_A);
    assert_eq!(attempt.reserved_unix, NOW);
    assert!(!attempt.sent);
    assert_eq!(disk.wallet_sends_last_day(NOW), 1);
    assert_eq!(disk.wallet_sends_for(0), 1);
}

#[tokio::test]
async fn a_failed_durable_write_sends_nothing() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let fs = Arc::new(RecordingFs::new(Arc::new(Mutex::new(Vec::new()))));
    fs.fail_from(Some(("sync_dir", 1)));
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand.sending(&io, CAP).with_state_fs(fs.clone());
    let err = r.tick().await.unwrap_err();
    assert!(err.to_string().contains("sync_dir failed"), "{err}");
    assert!(io.sent_message_ids().is_empty());
    // Nothing is left in memory for a later save to write out.
    assert!(r.state().open_wallet_attempt(0).is_none());
    assert_eq!(r.state().wallet_sends_last_day(NOW), 0);
    assert_eq!(r.state().wallet_sends_for(0), 0);

    // Once the disk takes the record, a message of its own is sent; the one
    // whose record failed never leaves.
    fs.fail_from(None);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    assert_eq!(io.sent_message_ids(), [message_id(2)]);
    assert_eq!(stand.on_disk().wallet_sends_last_day(NOW), 1);
}

#[tokio::test]
async fn a_restart_after_the_send_resolves_the_saved_attempt_and_sends_nothing_new() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(accepted());
    let at_send = Arc::new(Mutex::new(Vec::new()));
    {
        let (at_send, path) = (at_send.clone(), stand.path.clone());
        io.on_send(move |_| *at_send.lock().unwrap() = std::fs::read(&path).unwrap());
    }
    let mut r = stand.sending(&io, CAP);
    r.tick().await.unwrap();
    drop(r);
    // The process stopped right after it handed the message over: the state
    // file is as it was at that moment.
    std::fs::write(&stand.path, &*at_send.lock().unwrap()).unwrap();

    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_wallet_tx(Ok(None))
        .answer_wallet_tx(Ok(Some(WALLET_TX)));
    bridge_credits(&io);
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert_eq!(r.state().wallet_sends_last_day(NOW), 1);
    assert_eq!(r.state().wallet_sends_for(0), 1);
    // A send in doubt is looked at again 30 seconds later.
    stand.advance(30);
    match r.tick().await.unwrap() {
        TickOutcome::Finalized {
            deposit_id: 0,
            tx_hash,
        } => assert_eq!(tx_hash, Some(BRIDGE_TX)),
        other => panic!("expected Finalized(0), got {other:?}"),
    }
    let saved = format!("{WALLET_A} {}", message_id(1));
    assert_eq!(io.args("wallet_tx"), [saved.clone(), saved]);
    assert!(io.args("sign").is_empty());
    assert!(io.sent_message_ids().is_empty());
    assert_eq!(stand.on_disk().wallet_sends_last_day(NOW), 1);
}

#[tokio::test]
async fn an_open_attempt_is_resolved_before_the_voucher_is_looked_at() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_open_attempt(&d, WALLET_A);
    // The voucher exists: a tick that looked at it first would never get to
    // the attempt.
    stand.submitter.seed_finalized(0);
    let reader = Arc::new(FakeWalletRead::new());
    reader.answer_voucher_active(Ok(true));
    let mut r = stand.reading(reader.clone());
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    // The attempt in doubt reads the voucher last, and its callback is not
    // found: the attempt stays open.
    assert_eq!(reader.calls(), [
        "wallet_tx",
        "absence",
        "voucher_active",
        "voucher_callback"
    ]);
    assert!(stand.submitter.calls().is_empty());
    assert!(r.state().open_wallet_attempt(0).is_some());

    // Once the recorded message is found, its own outcome decides.
    found_and_credited(&reader);
    stand.advance(30);
    match r.tick().await.unwrap() {
        TickOutcome::Finalized {
            deposit_id: 0,
            tx_hash,
        } => assert_eq!(tx_hash, Some(BRIDGE_TX)),
        other => panic!("expected Finalized(0), got {other:?}"),
    }
    assert!(stand.submitter.calls().is_empty());
    assert_eq!(&reader.calls()[4..], ["wallet_tx", "bridge_tx", "settle"]);
}

#[tokio::test]
async fn an_attempt_saved_with_wallet_a_is_resolved_by_wallet_a_after_the_wallet_changed() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_open_attempt(&d, WALLET_A);
    let io = Arc::new(FakeWalletIo::new(WALLET_B));
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    let saved = format!("{WALLET_A} {}", saved_message());
    assert_eq!(io.args("wallet_tx"), std::slice::from_ref(&saved));
    assert_eq!(io.args("absence"), [format!("{saved} deposit 0")]);
    assert!(io.sent_message_ids().is_empty());
    assert!(r.state().open_wallet_attempt(0).is_some());

    // Only the history of A can close the attempt; then B sends a message
    // of its own. A send in doubt is looked at again 30 seconds later.
    io.answer_absence(Ok(Absence::Confirmed));
    stand.advance(30);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert_eq!(
        io.args("absence").last().unwrap(),
        &format!("{saved} deposit 0")
    );
    assert!(r.state().open_wallet_attempt(0).is_none());
    assert_eq!(r.state().wallet_sends_for(0), 1, "still counted");
    assert_eq!(r.state().wallet_sends_last_day(NOW), 1);
    // The next send waits a minute.
    stand.advance(60);
    credits(&io);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
    assert_eq!(stand.on_disk().wallet_sends_last_day(NOW), 2);
}

#[tokio::test]
async fn a_restart_without_any_wallet_settings_resolves_the_open_attempt_by_its_saved_wallet() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_open_attempt(&d, WALLET_A);
    let reader = Arc::new(FakeWalletRead::new());
    found_and_credited(&reader);
    // A reader only: no wallet, no keys.
    let mut r = stand.reading(reader.clone());
    match r.tick().await.unwrap() {
        TickOutcome::Finalized {
            deposit_id: 0,
            tx_hash,
        } => assert_eq!(tx_hash, Some(BRIDGE_TX)),
        other => panic!("expected Finalized(0), got {other:?}"),
    }
    assert_eq!(reader.args("wallet_tx"), [format!(
        "{WALLET_A} {}",
        saved_message()
    )]);
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.last_finalized_deposit_id, Some(0));
}

#[tokio::test]
async fn a_message_too_close_to_its_expiry_is_resigned_before_it_is_sent() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    let (old, new) = ("0d".repeat(32), "0e".repeat(32));
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    // The first signed message expires in 10 seconds.
    io.answer_sign(Ok(signed(&d, &old, NOW + 10)))
        .answer_sign(Ok(signed(&d, &new, NOW + 300)))
        .answer_send(in_doubt());
    let at_send = stand.watch_sends(&io);
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    // The old message never went out.
    assert_eq!(io.sent_message_ids(), std::slice::from_ref(&new));
    let state_on_disk_before_send = at_send.lock().unwrap().clone().unwrap();
    let attempt = state_on_disk_before_send.open_wallet_attempt(0).unwrap();
    assert_eq!(attempt.message_id, new);
    assert_eq!(attempt.expire_unix, NOW + 300);
    let state = r.state();
    assert_eq!(state.wallet_sends_last_day(NOW), 1);
    assert_eq!(state.wallet_sends_for(0), 1);
    // The new message passed the wallet's local run; the bridge's ran once.
    assert_eq!(io.args("dry_run_wallet"), [old, new]);
    assert_eq!(io.args("dry_run_bridge").len(), 1);
}

#[tokio::test]
async fn a_new_wallet_owner_cannot_sign_a_replacement_and_releases_the_reservation() {
    use acki_nacki_interface::{ExtendedAddress, MockAckiNacki};
    use serde_json::json;

    let mut event = deposit(0, WALLET_LOG);
    event.source_chain_id = deposit_chain_ids::CHAIN_ID_SEPOLIA;
    let stand = Stand::with_deposits([event.clone()]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_sign(Ok(signed(&event, &message_id(1), NOW + 10)));
    let bridge = ExtendedAddress::from_legacy(&"11".repeat(32), None).unwrap();
    let client = Arc::new(MockAckiNacki::new());
    client.set_getter(
        &bridge.to_string(),
        "getOwnerPubkey",
        json!({}),
        json!({"value0":"1"}),
    );
    for id in acki_nacki_interface::bridge::BEACON_CHAIN_IDS {
        client.set_getter(
            &bridge.to_string(),
            "getLightClient",
            json!({"l1ChainId":id.to_string()}),
            json!({"value0":""}),
        );
    }
    let wallet = "ab".repeat(32);
    let check = crate::sender::SenderCheck::start(
        client.clone(),
        bridge.clone(),
        event.source_chain_id,
        None,
        Some(&wallet),
        crate::sender::StartCheck::MustPass,
    )
    .await
    .unwrap();
    let observed = io.clone();
    let mut r = stand
        .sending(&io, CAP)
        .with_sender_check(check)
        .with_clock(move || {
            // Ownership changes between the initial signature and the expiry check.
            if !observed.args("sign").is_empty() {
                client.set_getter(
                    &bridge.to_string(),
                    "getOwnerPubkey",
                    json!({}),
                    json!({"value0":format!("0x{wallet}")}),
                );
            }
            NOW
        });
    assert!(matches!(r.tick().await, Err(RelayerError::OwnerKey { .. })));
    assert_eq!(io.args("sign").len(), 1);
    assert!(io.sent_message_ids().is_empty());
    assert!(stand.on_disk().open_wallet_attempt(0).is_none());
    assert_eq!(stand.on_disk().wallet_sends_last_day(NOW), 0);
}

#[tokio::test]
async fn a_sent_message_is_never_resigned() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    let id = "0d".repeat(32);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    // Forty seconds left: sent as signed.
    io.answer_sign(Ok(signed(&d, &id, NOW + 40)))
        .answer_send(in_doubt());
    let mut r = stand.sending(&io, CAP);
    r.tick().await.unwrap();
    // Long past its expiry, the message is still only reconciled, at each
    // look 30 seconds after the last.
    stand.advance(3_600);
    for _ in 0..3 {
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::WalletWaiting {
                deposit_id: 0,
                ..
            }
        ));
        stand.advance(30);
    }
    assert_eq!(io.args("sign").len(), 1);
    assert_eq!(io.sent_message_ids(), std::slice::from_ref(&id));
    assert_eq!(
        stand.on_disk().open_wallet_attempt(0).unwrap().message_id,
        id
    );
}

#[tokio::test]
async fn a_failed_wallet_dry_run_after_resigning_releases_the_reservation() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    // An earlier send for this deposit was refused: one send stays counted
    // for the day and for the deposit.
    let mut s = RelayerState::default();
    s.record_pending(0, NOW - 100, 0, Some(deposit_log_ref(&d)));
    s.reserve_wallet_attempt(
        WalletAttempt {
            deposit_id: 0,
            message_id: "0c".repeat(32),
            expire_unix: NOW,
            wallet: WALLET_A.to_owned(),
            reserved_unix: 0,
            sent: false,
            time_ms: 0,
        },
        NOW - 100,
    )
    .unwrap();
    s.mark_wallet_attempt_sent(0).unwrap();
    s.close_wallet_attempt(0, Some("the wallet refused".to_owned()))
        .unwrap();
    s.save(&stand.path).unwrap();
    let before = stand.on_disk();
    assert_eq!(before.wallet_sends_last_day(NOW), 1);
    assert_eq!(before.wallet_sends_for(0), 1);

    // The message is close to its expiry; the one signed again fails its run
    // on the wallet.
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_sign(Ok(signed(&d, &"0d".repeat(32), NOW + 10)))
        .answer_sign(Ok(signed(&d, &"0e".repeat(32), NOW + 300)))
        .answer_dry_run_wallet(Ok(LocalRun {
            ok: true,
            exit_code: Some(0),
            refusal: None,
        }))
        .answer_dry_run_wallet(Ok(failing_run()));
    let mut r = stand.sending(&io, CAP);
    let outcome = r.tick().await.unwrap();
    assert!(
        matches!(outcome, TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }),
        "{outcome:?}"
    );
    // No network call was made.
    assert!(io.sent_message_ids().is_empty());
    let reloaded = RelayerState::load(&stand.path).unwrap().unwrap();
    assert!(reloaded.open_wallet_attempt(0).is_none());
    assert_eq!(
        reloaded.wallet_sends_last_day(NOW),
        before.wallet_sends_last_day(NOW)
    );
    assert_eq!(reloaded.wallet_sends_for(0), before.wallet_sends_for(0));
    assert!(reloaded.parked_deposit_ids.is_empty());
}

#[tokio::test]
async fn an_attempt_found_unsent_on_disk_after_a_restart_is_reconciled_not_cancelled() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_open_attempt(&d, WALLET_A);
    assert!(!stand.on_disk().open_wallet_attempt(0).unwrap().sent);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert_eq!(io.calls(), ["wallet_tx", "absence", "voucher_active"]);
    let attempt = r.state().open_wallet_attempt(0).unwrap();
    assert_eq!(attempt.message_id, saved_message());
    assert_eq!(r.state().wallet_sends_last_day(NOW), 1);
    assert_eq!(r.state().wallet_sends_for(0), 1);

    // The flag proved nothing: the message had run. A send in doubt is
    // looked at again 30 seconds later.
    found_and_credited(&io);
    stand.advance(30);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    assert!(io.args("sign").is_empty());
    assert!(io.sent_message_ids().is_empty());
}

/// A saved send whose wallet transaction the index shows aborted sent the
/// bridge nothing: it is spent as one the wallet refused, and the deposit's
/// next send waits until the message is past running.
#[tokio::test]
async fn a_saved_send_whose_wallet_transaction_aborted_is_spent_as_a_refusal() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_open_attempt(&d, WALLET_A);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_aborted_wallet_tx(WALLET_TX);
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::AnRejected {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("aborted, so it sent nothing"), "{reason}"),
        other => panic!("expected AnRejected(0), got {other:?}"),
    }
    assert_eq!(io.calls(), ["wallet_tx"]);
    let s = stand.on_disk();
    assert!(s.open_wallet_attempt(0).is_none());
    assert_eq!(s.wallet_sends_for(0), 1);
    // The saved message expires at NOW + 60: past running a minute later.
    assert!(
        s.outstanding(0).unwrap().retry_after_unix >= NOW + 120,
        "{:?}",
        s.outstanding(0)
    );
    assert!(io.sent_message_ids().is_empty());
}

#[tokio::test]
async fn an_in_doubt_answer_blocks_further_sends_for_that_deposit_only() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG), deposit(1, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(in_doubt())
        .answer_send(accepted())
        .answer_await_sent(Ok(Some(WALLET_TX)));
    bridge_credits(&io);
    let mut r = stand.sending(&io, CAP);
    let mut finalized = Vec::new();
    for _ in 0..6 {
        if let TickOutcome::Finalized {
            deposit_id, ..
        } = r.tick().await.unwrap()
        {
            finalized.push(deposit_id);
        }
        // A send in doubt is looked at again 30 seconds later.
        stand.advance(30);
    }
    assert_eq!(finalized, [1]);
    assert_eq!(io.sent_message_ids(), [message_id(1), message_id(2)]);
    assert_eq!(io.args("sign").len(), 2);
    assert_eq!(
        r.state().open_wallet_attempt(0).unwrap().message_id,
        message_id(1)
    );
    assert_eq!(r.state().wallet_sends_for(0), 1);
    assert!(r.state().parked_deposit_ids.is_empty());
    let saved = format!("{WALLET_A} {}", message_id(1));
    assert!(!io.args("wallet_tx").is_empty());
    assert!(io.args("wallet_tx").iter().all(|a| *a == saved));
}

#[tokio::test]
async fn a_reconciliation_that_errs_blocks_further_sends_for_that_deposit_only() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG), deposit(1, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(in_doubt())
        .answer_send(accepted())
        .answer_await_sent(Ok(Some(WALLET_TX)));
    io.answer_wallet_tx(Err("the index is down"));
    bridge_credits(&io);
    let mut r = stand.sending(&io, CAP);
    let (mut finalized, mut errors) = (Vec::new(), 0);
    for _ in 0..6 {
        match r.tick().await {
            Ok(TickOutcome::Finalized {
                deposit_id, ..
            }) => finalized.push(deposit_id),
            Ok(_) => {},
            Err(e) => {
                assert!(e.to_string().contains("the index is down"), "{e}");
                errors += 1;
            },
        }
        // A reconciliation that failed is tried again 30 seconds later.
        stand.advance(30);
    }
    assert_eq!(finalized, [1]);
    assert!(errors >= 2, "{errors}");
    assert_eq!(io.sent_message_ids(), [message_id(1), message_id(2)]);
    assert_eq!(
        r.state().open_wallet_attempt(0).unwrap().message_id,
        message_id(1)
    );
    assert_eq!(r.state().wallet_sends_for(0), 1);
    assert!(r.state().parked_deposit_ids.is_empty());
}

/// A read of what a send led to that fails puts the deposit off for 30
/// seconds on disk as well: a restart does not read it again sooner. Both
/// reads are covered, the one right after the send and the reconciliation of
/// the recorded send.
#[tokio::test]
async fn a_failed_read_of_a_send_keeps_its_wait_across_a_restart() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(accepted())
        .answer_await_sent(Err("the index is down"));
    io.answer_wallet_tx(Err("the index is down"));
    let held = || stand.on_disk().outstanding(0).unwrap().retry_after_unix;
    let mut r = stand.sending(&io, CAP);
    let e = r.tick().await.unwrap_err();
    assert!(e.to_string().contains("the index is down"), "{e}");
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
    assert!(held() >= NOW + 30, "{}", held());

    drop(r);
    let mut r = stand.sending(&io, CAP);
    let calls = io.calls().len();
    stand.advance(29);
    r.tick().await.unwrap();
    assert_eq!(io.calls().len(), calls, "{:?}", io.calls());

    stand.advance(1);
    let e = r.tick().await.unwrap_err();
    assert!(e.to_string().contains("the index is down"), "{e}");
    assert!(io.calls().len() > calls, "{:?}", io.calls());
    assert!(held() >= NOW + 60, "{}", held());

    drop(r);
    let mut r = stand.sending(&io, CAP);
    let calls = io.calls().len();
    stand.advance(29);
    r.tick().await.unwrap();
    assert_eq!(io.calls().len(), calls, "{:?}", io.calls());
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
    assert_eq!(r.state().wallet_sends_for(0), 1);
}

/// The reader confirms, from now on, that a message it is asked about never
/// ran: what closes a send the node did not take.
fn never_ran(io: &FakeWalletIo) {
    io.answer_absence(Ok(Absence::Confirmed));
}

/// One look at the send in doubt, 30 seconds after it was left open: with its
/// absence confirmed it is closed, still counted.
async fn close_never_ran(stand: &Stand, r: &mut R) {
    stand.advance(30);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert!(r.state().open_wallet_attempt(0).is_none());
}

/// A message confirmed never to have run is closed, still counted: the index
/// that confirms it tells the newest block of any thread, so the message may
/// have run after all, and a send past the deposit's two would then cost the
/// wallet what the caps do not allow. Two queue overflows use the deposit's
/// sends up; its voucher, read once the second is closed, parks it.
#[tokio::test]
async fn a_queue_overflow_twice_uses_the_deposits_sends_up_and_its_voucher_parks_it() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(not_taken()).answer_send(not_taken());
    never_ran(&io);
    let mut r = stand.sending(&io, CAP);
    r.tick().await.unwrap();
    assert_eq!(r.state().wallet_sends_for(0), 1, "open");
    close_never_ran(&stand, &mut r).await;
    assert_eq!(r.state().wallet_sends_for(0), 1, "closed, still counted");
    // The next send waits a minute.
    stand.advance(59);
    tick_until_sent(&mut r, &io, 2, 3).await;
    assert_eq!(io.sent_message_ids().len(), 1);
    stand.advance(1);
    tick_until_sent(&mut r, &io, 2, 2).await;
    assert_eq!(io.sent_message_ids().len(), 2);
    close_never_ran(&stand, &mut r).await;
    let s = r.state();
    assert_eq!(s.wallet_sends_for(0), 2);
    assert!(s.parked_deposit_ids.is_empty(), "the voucher is read first");
    // A minute later the voucher, read and absent, parks the deposit.
    let voucher_reads = io.args("voucher_active").len();
    stand.advance(60);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Skipped {
        deposit_id: 0,
        ..
    }));
    assert_eq!(io.args("voucher_active").len(), voucher_reads + 1);
    assert_eq!(io.sent_message_ids(), [message_id(1), message_id(2)]);
    let s = stand.on_disk();
    assert_eq!(s.parked_deposit_ids, [0]);
    assert_eq!(s.wallet_sends_last_day(NOW), 2);
}

/// The message confirmed never to have run did run, and credited the
/// deposit: at the deposit's last send its voucher, read before anything is
/// parked or sent, finalizes it.
#[tokio::test]
async fn a_last_send_confirmed_never_to_have_run_is_settled_by_a_voucher_that_paid() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_open_attempt(&d, WALLET_A);
    let mut s = stand.on_disk();
    s.outstanding_deposits[0].wallet_sends = 2;
    s.save(&stand.path).unwrap();
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    never_ran(&io);
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert!(r.state().open_wallet_attempt(0).is_none());
    assert_eq!(r.state().wallet_sends_for(0), 2);
    io.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(&d, true))));
    stand.advance(60);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::AlreadyFinalized {
            deposit_id: 0
        }
    ));
    assert!(io.sent_message_ids().is_empty());
    assert!(stand.on_disk().parked_deposit_ids.is_empty());
}

/// A saved send past running, whose transaction the index does not show and
/// that its wallet's state cannot rule out, is closed as spent: it stays
/// counted against the deposit's two sends.
#[tokio::test]
async fn a_send_the_wallet_cannot_rule_out_is_closed_as_spent() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_open_attempt(&d, WALLET_A);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_absence(Ok(Absence::Unknown("no time was recorded with the send")));
    let mut r = stand.sending(&io, CAP);
    let _ = r.tick().await.unwrap();
    let s = stand.on_disk();
    assert!(s.open_wallet_attempt(0).is_none());
    assert_eq!(s.wallet_sends_for(0), 1);
    assert!(s
        .outstanding(0)
        .unwrap()
        .wallet_last_refusal
        .as_deref()
        .unwrap()
        .contains("cannot tell"));
    assert!(io.sent_message_ids().is_empty());
}

#[tokio::test]
async fn a_deposit_held_by_the_daily_cap_is_not_read_or_built_for_five_minutes_while_others_are_served(
) {
    let stand = Stand::with_deposits([
        deposit(0, WALLET_LOG),
        deposit(1, WALLET_LOG),
        deposit(2, 0),
    ]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand.sending(&io, 1);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 1,
            ..
        }
    ));
    // The external deposit is served while deposit 1 waits.
    let mut finalized = Vec::new();
    for _ in 0..3 {
        if let TickOutcome::Finalized {
            deposit_id, ..
        } = r.tick().await.unwrap()
        {
            finalized.push(deposit_id);
        }
    }
    assert_eq!(finalized, [2]);
    let (builds, wallet_calls, an_calls) = (
        stand.builder.builds(),
        io.calls().len(),
        stand.submitter.calls().len(),
    );
    stand.advance(299);
    for _ in 0..3 {
        r.tick().await.unwrap();
    }
    assert_eq!(stand.builder.builds(), builds, "no witness is built");
    assert_eq!(io.calls().len(), wallet_calls, "nothing is read");
    assert_eq!(stand.submitter.calls().len(), an_calls, "nothing is read");
    stand.advance(1);
    for _ in 0..2 {
        r.tick().await.unwrap();
    }
    assert_eq!(stand.builder.builds(), builds + 1, "looked at again");
    assert!(r.state().parked_deposit_ids.is_empty());
    assert_eq!(io.sent_message_ids().len(), 1);
}

#[tokio::test]
async fn a_short_wallet_is_looked_at_again_only_after_a_minute() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_dry_run_wallet(Ok(failing_run()))
        .answer_dry_run_wallet(Ok(passing_run()));
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    stand.advance(59);
    for _ in 0..3 {
        r.tick().await.unwrap();
    }
    assert_eq!(io.args("dry_run_wallet").len(), 1);
    stand.advance(1);
    tick_until_sent(&mut r, &io, 1, 2).await;
    assert_eq!(io.args("dry_run_wallet").len(), 2);
    assert_eq!(stand.on_disk().last_finalized_deposit_id, Some(0));
}

/// The daily cap counts a send from when it is recorded, right before it
/// leaves, not from when its checks began: a minute of checks must not let
/// the next send out a minute short of 24 hours after this one.
#[tokio::test]
async fn a_send_is_counted_from_when_it_is_recorded_not_from_when_its_checks_began() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.takes("dry_run_bridge", stand.clock.clone(), [60]);
    let mut r = stand.sending(&io, 1);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
    let s = stand.on_disk();
    assert_eq!(s.wallet_send_times_unix, [NOW + 60]);
    assert_eq!(s.open_wallet_attempt(0).unwrap().reserved_unix, NOW + 60);
    // 24 hours after the checks began the send is still within its day.
    assert_eq!(s.wallet_sends_last_day(NOW + 86_400 + 30), 1);
    assert_eq!(s.wallet_sends_last_day(NOW + 86_400 + 60), 0);
}

/// A message signed anew leaves later than the one it replaces was recorded:
/// the send is counted from the new signing.
#[tokio::test]
async fn a_send_signed_anew_is_counted_from_its_new_signing() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    // Messages of 50 seconds. The first one's run on the wallet takes 40, so
    // it is recorded with 10 seconds left and signed anew; that signing takes
    // another 50.
    io.expire_after(stand.clock.clone(), 50)
        .takes("dry_run_wallet", stand.clock.clone(), [40])
        .takes("sign", stand.clock.clone(), [0, 50]);
    let mut r = stand.sending(&io, 1);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert_eq!(io.sent_message_ids(), [message_id(2)]);
    let s = stand.on_disk();
    assert_eq!(s.wallet_send_times_unix, [NOW + 90]);
    let attempt = s.open_wallet_attempt(0).unwrap();
    assert_eq!(attempt.message_id, message_id(2));
    assert_eq!(attempt.reserved_unix, NOW + 90);
    assert_eq!(attempt.expire_unix, NOW + 140);
    assert_eq!(s.wallet_sends_for(0), 1);
}

/// A message the wallet refused may still run until it expires. A second send
/// refused that way does not park the deposit at once: the deposit waits until
/// that message is past running, and then its voucher, read first, decides.
#[tokio::test]
async fn a_second_refused_send_parks_only_once_its_message_is_past_running() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    // Messages of 30 seconds: a refused one is past running 90 seconds on.
    io.expire_after(stand.clock.clone(), 30)
        .answer_send(SendAnswer::WalletRefused {
            reason: "aborted".to_owned(),
        })
        .answer_send(SendAnswer::WalletRefused {
            reason: "aborted again".to_owned(),
        });
    let mut r = stand.sending(&io, CAP);
    let _ = r.tick().await.unwrap();
    stand.advance(90);
    let second = r.tick().await.unwrap();
    assert!(!matches!(second, TickOutcome::Skipped { .. }), "{second:?}");
    assert_eq!(r.state().wallet_sends_for(0), 2);
    assert!(stand.on_disk().parked_deposit_ids.is_empty());

    // Not before its message is past running.
    stand.advance(89);
    let _ = r.tick().await;
    assert!(stand.on_disk().parked_deposit_ids.is_empty());
    assert_eq!(io.args("sign").len(), 2);

    // Then the voucher, read first, is absent: parked.
    stand.advance(1);
    let calls_before = io.calls().len();
    match r.tick().await.unwrap() {
        TickOutcome::Skipped {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("aborted again"), "{reason}"),
        other => panic!("expected Skipped(0), got {other:?}"),
    }
    assert_eq!(io.calls()[calls_before..], ["voucher_active"]);
    assert_eq!(stand.on_disk().parked_deposit_ids, [0]);
    assert_eq!(io.args("sign").len(), 2);
}

/// `--skip-after-attempts` counts a send the wallet refused, and that message
/// may still run until it expires. Reaching the threshold with it parks
/// nothing at once, so nobody is told to run `finalize-one` while it may run:
/// the deposit waits until the message is past running, and then its voucher,
/// read first, decides. Nothing more is sent in either case.
#[tokio::test]
async fn a_refused_send_at_the_skip_threshold_parks_only_once_its_message_is_past_running() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]).skipping_after(1);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    // A message of 30 seconds: refused, it is past running 90 seconds on.
    io.expire_after(stand.clock.clone(), 30)
        .answer_send(SendAnswer::WalletRefused {
            reason: "aborted".to_owned(),
        });
    let mut r = stand.sending(&io, CAP);
    let first = r.tick().await.unwrap();
    assert!(
        matches!(first, TickOutcome::AnRejected {
            deposit_id: 0,
            ..
        }),
        "{first:?}"
    );
    let s = stand.on_disk();
    assert_eq!(s.outstanding_attempts(0), 1);
    assert!(s.parked_deposit_ids.is_empty());

    stand.advance(89);
    let _ = r.tick().await;
    assert!(stand.on_disk().parked_deposit_ids.is_empty());

    stand.advance(1);
    let calls_before = io.calls().len();
    match r.tick().await.unwrap() {
        TickOutcome::Skipped {
            deposit_id: 0,
            reason,
        } => assert!(
            reason.contains("--skip-after-attempts") && reason.contains("aborted"),
            "{reason}"
        ),
        other => panic!("expected Skipped(0), got {other:?}"),
    }
    assert_eq!(io.calls()[calls_before..], ["voucher_active"]);
    assert_eq!(stand.on_disk().parked_deposit_ids, [0]);
    assert_eq!(io.args("sign").len(), 1);
}

/// The same threshold, and the refused message ran after all: its voucher
/// paid, and the deposit is finalized, not parked.
#[tokio::test]
async fn a_refused_send_at_the_skip_threshold_whose_message_ran_and_paid_is_finalized() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]).skipping_after(1);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.expire_after(stand.clock.clone(), 30)
        .answer_send(SendAnswer::WalletRefused {
            reason: "aborted".to_owned(),
        })
        .answer_voucher_active(Ok(false))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(&d, true))));
    let mut r = stand.sending(&io, CAP);
    let _ = r.tick().await.unwrap();
    stand.advance(90);
    let outcome = r.tick().await.unwrap();
    assert!(
        matches!(outcome, TickOutcome::AlreadyFinalized {
            deposit_id: 0
        }),
        "{outcome:?}"
    );
    let s = stand.on_disk();
    assert!(s.parked_deposit_ids.is_empty());
    assert_eq!(s.last_finalized_deposit_id, Some(0));
    assert_eq!(io.args("sign").len(), 1);
}

/// The threshold counts each deposit's own failures. A deposit held after a
/// refused send leaves its count behind as the last failure, and the next
/// deposit, which has failed nothing, is still sent, not parked.
#[tokio::test]
async fn the_skip_threshold_counts_only_the_deposits_own_failures() {
    let stand =
        Stand::with_deposits([deposit(0, WALLET_LOG), deposit(1, WALLET_LOG)]).skipping_after(1);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(SendAnswer::WalletRefused {
        reason: "aborted".to_owned(),
    });
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    let first = r.tick().await.unwrap();
    assert!(
        matches!(first, TickOutcome::AnRejected {
            deposit_id: 0,
            ..
        }),
        "{first:?}"
    );
    let mut finalized = Vec::new();
    for _ in 0..3 {
        if let TickOutcome::Finalized {
            deposit_id, ..
        } = r.tick().await.unwrap()
        {
            finalized.push(deposit_id);
        }
    }
    assert_eq!(finalized, [1]);
    assert_eq!(io.args("sign").len(), 2);
    let s = stand.on_disk();
    assert!(
        s.parked_deposit_ids.is_empty(),
        "{:?}",
        s.parked_deposit_ids
    );
    assert_eq!(s.outstanding_attempts(0), 1);
}

#[tokio::test]
async fn two_refused_sends_park_the_deposit() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    // The wallet refuses the first; the bridge refuses the second. Messages
    // of 30 seconds: the refused one is past running 90 seconds on.
    io.expire_after(stand.clock.clone(), 30)
        .answer_send(SendAnswer::WalletRefused {
            reason: "aborted".to_owned(),
        })
        .answer_send(accepted())
        .answer_await_sent(Ok(Some(WALLET_TX)))
        .answer_bridge_tx(Ok(Some(bridge_tx(244))));
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::AnRejected {
        deposit_id: 0,
        ..
    }));
    stand.advance(90);
    let s = r.state();
    assert!(s.open_wallet_attempt(0).is_none());
    assert_eq!(s.wallet_sends_for(0), 1);
    assert!(s
        .outstanding(0)
        .unwrap()
        .wallet_last_refusal
        .as_deref()
        .unwrap()
        .contains("aborted"));
    match r.tick().await.unwrap() {
        TickOutcome::Skipped {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("ERR_NOT_DEPOSIT_LOG"), "{reason}"),
        other => panic!("expected Skipped(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert_eq!(s.parked_deposit_ids, [0]);
    assert!(s.outstanding(0).is_none());
    assert_eq!(s.wallet_sends_last_day(NOW), 2);
    // Parked: nothing more is sent for it.
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::NotYetAvailable {
            deposit_id: 1
        }
    ));
    assert_eq!(io.sent_message_ids().len(), 2);
    assert!(!io.calls().contains(&"settle"));
}

#[tokio::test]
async fn the_daily_cap_leaves_the_deposit_waiting_and_unparked() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG), deposit(1, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand.sending(&io, 1);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    match r.tick().await.unwrap() {
        TickOutcome::WalletWaiting {
            deposit_id: 1,
            reason,
        } => assert!(reason.contains("24 hours"), "{reason}"),
        other => panic!("expected WalletWaiting(1), got {other:?}"),
    }
    assert_eq!(io.args("sign").len(), 1);
    let s = stand.on_disk();
    assert!(s.parked_deposit_ids.is_empty());
    assert!(s.outstanding(1).is_some());
    assert!(s.open_wallet_attempt(1).is_none());

    // A day after the first send, the second goes out.
    stand.advance(24 * 60 * 60);
    let mut finalized = None;
    for _ in 0..3 {
        if let TickOutcome::Finalized {
            deposit_id, ..
        } = r.tick().await.unwrap()
        {
            finalized = Some(deposit_id);
            break;
        }
    }
    assert_eq!(finalized, Some(1));
    assert_eq!(io.sent_message_ids().len(), 2);
}

#[tokio::test]
async fn a_short_wallet_leaves_the_deposit_waiting_with_both_counters_unchanged() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_dry_run_wallet(Ok(failing_run()));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("balance"), "{reason}"),
        other => panic!("expected WalletWaiting(0), got {other:?}"),
    }
    assert_eq!(io.calls(), [
        "voucher_active",
        "dry_run_bridge",
        "sign",
        "dry_run_wallet"
    ]);
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_last_day(NOW), 0);
    assert_eq!(s.wallet_sends_for(0), 0);
    assert_eq!(s.outstanding_attempts(0), 0);
    assert!(s.parked_deposit_ids.is_empty());
}

#[tokio::test]
async fn an_active_voucher_on_the_external_path_is_finalized_as_before() {
    let stand = Stand::with_deposits([deposit(0, 0)]);
    stand.submitter.seed_finalized(0);
    let reader = Arc::new(FakeWalletRead::new());
    let mut r = stand.reading(reader.clone());
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::AlreadyFinalized {
            deposit_id: 0
        }
    ));
    assert!(reader.calls().is_empty());
    assert_eq!(stand.submitter.calls(), ["is_finalized"]);
    assert_eq!(stand.submitter.finalized_count(), 0);
    assert_eq!(stand.on_disk().last_finalized_deposit_id, Some(0));
}

#[tokio::test]
async fn an_active_voucher_on_the_wallet_path_with_a_failed_callback_is_parked_not_finalized() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    // Another sender deployed the voucher, and its callback failed: no payout
    // shows, so the pre-check does not report the deposit.
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(&d, false))));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::NeedsOwner {
            deposit_id: 0,
            reason,
        } => {
            assert!(reason.contains("mintAndSendBridged"), "{reason}");
            assert!(reason.contains("record of recovery mints"), "{reason}");
        },
        other => panic!("expected NeedsOwner(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert_eq!(s.parked_deposit_ids, [0]);
    assert_eq!(s.last_finalized_deposit_id, None);
    assert_eq!(io.calls(), ["voucher_active", "voucher_callback"]);
    assert!(io.sent_message_ids().is_empty());
    assert!(!stand.submitter.calls().contains(&"submit"));
}

/// The bridge could not pay the deposit and released its voucher: nothing
/// was credited, and the voucher deletes itself. The deposit waits for that,
/// neither finalized nor parked, and nothing is sent while the voucher is
/// there.
#[tokio::test]
async fn an_active_voucher_on_the_wallet_path_whose_callback_released_it_waits() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(Callback {
            outcome: CallbackOutcome::Released,
            details: callback(&d, true).details,
        })));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("released"), "{reason}"),
        other => panic!("expected WalletWaiting(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert!(s.parked_deposit_ids.is_empty());
    assert_eq!(s.last_finalized_deposit_id, None);
    assert!(s.outstanding(0).is_some());
    assert!(io.sent_message_ids().is_empty());
}

#[tokio::test]
async fn an_active_voucher_on_the_wallet_path_without_a_callback_keeps_waiting() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_voucher_active(Ok(true));
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    let s = stand.on_disk();
    assert!(s.parked_deposit_ids.is_empty());
    assert_eq!(s.last_finalized_deposit_id, None);
    assert!(s.outstanding(0).is_some());
    assert!(io.sent_message_ids().is_empty());
}

#[tokio::test]
async fn a_message_too_large_for_one_request_is_unprovable_and_offers_no_mint() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_sign(Ok(SignedSend {
        boc_base64: "A".repeat(MAX_MESSAGE_BASE64 + 1),
        ..signed(&d, &"0f".repeat(32), NOW + 300)
    }));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::Unprovable {
            deposit_id: 0,
            reason,
        } => {
            assert!(
                reason.contains(&format!("{} characters", MAX_MESSAGE_BASE64 + 1)),
                "{reason}"
            );
            assert!(!reason.contains("mintAndSend"), "{reason}");
            assert!(!reason.to_lowercase().contains("recovery"), "{reason}");
        },
        other => panic!("expected Unprovable(0), got {other:?}"),
    }
    assert!(io.sent_message_ids().is_empty());
    let s = stand.on_disk();
    assert_eq!(s.unprovable_deposit_ids, [0]);
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_last_day(NOW), 0);
}

#[tokio::test]
async fn an_external_message_too_long_for_one_request_is_unprovable_and_never_sent() {
    let stand = Stand::with_deposits([deposit(0, 0), deposit(1, 0)]);
    stand.submitter.set_message_len(MAX_MESSAGE_BASE64 + 1);
    let mut r = stand.bare();
    match r.tick().await.unwrap() {
        TickOutcome::Unprovable {
            deposit_id: 0,
            reason,
        } => {
            assert!(
                reason.contains(&format!("{} characters", MAX_MESSAGE_BASE64 + 1)),
                "{reason}"
            );
            assert!(!reason.contains("mintAndSend"), "{reason}");
        },
        other => panic!("expected Unprovable(0), got {other:?}"),
    }
    assert_eq!(stand.submitter.calls(), [
        "is_finalized",
        "is_block_accepted",
        "finalize_message_len"
    ]);
    assert_eq!(stand.submitter.finalized_count(), 0);

    // A message of exactly the limit goes out.
    stand.submitter.set_message_len(MAX_MESSAGE_BASE64);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 1,
        ..
    }));
    assert_eq!(stand.submitter.finalized_log(), [1]);
}

#[tokio::test]
async fn two_wallet_deposits_of_one_receipt_get_separate_attempts_and_share_the_day() {
    let in_one_receipt = |id, log_index| DepositEvent {
        block_number: 105,
        ..deposit(id, log_index)
    };
    let stand = Stand::with_deposits([
        in_one_receipt(0, 250),
        in_one_receipt(1, 260),
        in_one_receipt(2, 270),
    ]);
    // Every answer is in doubt: both attempts stay open.
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    let mut r = stand.sending(&io, 2);
    for _ in 0..8 {
        r.tick().await.unwrap();
    }
    let s = r.state();
    let (a0, a1) = (
        s.open_wallet_attempt(0).unwrap(),
        s.open_wallet_attempt(1).unwrap(),
    );
    assert_ne!(a0.message_id, a1.message_id);
    assert_eq!(s.wallet_sends_last_day(NOW), 2);
    assert_eq!(
        (
            s.wallet_sends_for(0),
            s.wallet_sends_for(1),
            s.wallet_sends_for(2)
        ),
        (1, 1, 0)
    );
    // The third deposit of the receipt waits for the day.
    assert!(s.open_wallet_attempt(2).is_none());
    assert!(s.outstanding(2).is_some());
    let signs = io.args("sign");
    assert_eq!(signs.len(), 2);
    assert!(
        signs[0].ends_with("log 250") && signs[1].ends_with("log 260"),
        "{signs:?}"
    );
    assert_eq!(io.sent_message_ids().len(), 2);
}

#[tokio::test]
async fn without_a_reader_an_open_attempt_waits_and_nothing_is_read_or_sent() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_open_attempt(&d, WALLET_A);
    let mut r = stand.bare();
    match r.tick().await.unwrap() {
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            reason,
        } => assert!(
            reason.contains("no access to Acki Nacki in this mode"),
            "{reason}"
        ),
        other => panic!("expected WalletWaiting(0), got {other:?}"),
    }
    assert!(stand.submitter.calls().is_empty());
    let s = stand.on_disk();
    assert_eq!(
        s.open_wallet_attempt(0).unwrap().message_id,
        saved_message()
    );
    assert_eq!(s.wallet_sends_last_day(NOW), 1);
    assert_eq!(s.wallet_sends_for(0), 1);
}

#[tokio::test]
async fn without_a_reader_a_wallet_path_deposit_goes_to_wallet_deposit_ids() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let mut r = stand.bare();
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletNeeded {
            deposit_id: 0
        }
    ));
    assert_eq!(stand.on_disk().wallet_deposit_ids, [0]);
    // Its message is measured first: one too long is not set aside for a wallet.
    assert_eq!(stand.submitter.calls(), [
        "is_finalized",
        "is_block_accepted",
        "finalize_message_len"
    ]);
}

#[tokio::test]
async fn a_deposit_at_its_send_cap_whose_voucher_credited_it_is_finalized_not_parked() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_two_spent_sends(&d);
    // The pre-check misses the voucher, as it does on a read error.
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(&d, true))));
    let mut r = stand.sending(&io, CAP);
    let outcome = r.tick().await.unwrap();
    assert!(
        matches!(outcome, TickOutcome::AlreadyFinalized {
            deposit_id: 0
        }),
        "{outcome:?}"
    );
    let s = stand.on_disk();
    assert!(s.parked_deposit_ids.is_empty());
    assert_eq!(s.last_finalized_deposit_id, Some(0));
    assert_eq!(io.calls(), ["voucher_active", "voucher_callback"]);
}

#[tokio::test]
async fn a_deposit_at_its_send_cap_without_a_voucher_is_parked() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_two_spent_sends(&d);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::Skipped {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("2 sends"), "{reason}"),
        other => panic!("expected Skipped(0), got {other:?}"),
    }
    assert_eq!(stand.on_disk().parked_deposit_ids, [0]);
    // Parked only once the voucher is read and found absent.
    assert_eq!(io.calls(), ["voucher_active"]);
    assert!(io.sent_message_ids().is_empty());
}

#[tokio::test]
async fn a_deposit_at_its_send_cap_whose_voucher_cannot_be_read_waits() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    stand.save_two_spent_sends(&d);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_voucher_active(Err("the account read failed"));
    let mut r = stand.sending(&io, CAP);
    let outcome = r.tick().await.unwrap();
    assert!(
        matches!(outcome, TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }),
        "{outcome:?}"
    );
    let s = stand.on_disk();
    assert!(s.parked_deposit_ids.is_empty());
    assert_eq!(s.wallet_sends_for(0), 2);
    assert!(io.sent_message_ids().is_empty());
}

#[tokio::test]
async fn a_callback_that_failed_after_a_send_parks_the_deposit_for_the_owner_and_sends_no_more() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    reaches_the_bridge(&io);
    // The bridge and the voucher deploy succeeded; the voucher's callback
    // failed.
    io.answer_settle(Ok(Some(Settled::CallbackFailed)))
        .answer_voucher_active(Ok(false))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(&d, false))));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::NeedsOwner {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("mintAndSendBridged"), "{reason}"),
        other => panic!("expected NeedsOwner(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert_eq!(s.parked_deposit_ids, [0]);
    assert_eq!(s.last_finalized_deposit_id, None);
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_last_day(NOW), 1);
    for _ in 0..3 {
        r.tick().await.unwrap();
    }
    assert_eq!(io.sent_message_ids().len(), 1);
}

#[tokio::test]
async fn an_existing_voucher_met_by_a_send_is_judged_by_its_own_callback() {
    for callback_found in [Some(true), Some(false), None] {
        let d = deposit(0, WALLET_LOG);
        let stand = Stand::with_deposits([d.clone()]);
        let io = Arc::new(FakeWalletIo::new(WALLET_A));
        reaches_the_bridge(&io);
        // Another sender's voucher was there when the message arrived.
        io.answer_settle(Ok(Some(Settled::VoucherExisted)))
            .answer_voucher_active(Ok(false))
            .answer_voucher_active(Ok(true));
        if let Some(success) = callback_found {
            io.answer_voucher_callback(Ok(Some(callback(&d, success))));
        }
        let mut r = stand.sending(&io, CAP);
        let outcome = r.tick().await.unwrap();
        let s = stand.on_disk();
        assert!(s.wallet_attempts.is_empty(), "{callback_found:?}");
        match callback_found {
            Some(true) => {
                assert!(
                    matches!(outcome, TickOutcome::AlreadyFinalized {
                        deposit_id: 0
                    }),
                    "{outcome:?}"
                );
                assert_eq!(s.last_finalized_deposit_id, Some(0));
            },
            Some(false) => {
                assert!(
                    matches!(outcome, TickOutcome::NeedsOwner {
                        deposit_id: 0,
                        ..
                    }),
                    "{outcome:?}"
                );
                assert_eq!(s.parked_deposit_ids, [0]);
                assert_eq!(s.last_finalized_deposit_id, None);
            },
            None => {
                assert!(
                    matches!(outcome, TickOutcome::WalletWaiting {
                        deposit_id: 0,
                        ..
                    }),
                    "{outcome:?}"
                );
                assert!(s.parked_deposit_ids.is_empty());
                assert_eq!(s.last_finalized_deposit_id, None);
                assert_eq!(s.wallet_sends_for(0), 1);
            },
        }
        // Nothing more is sent for it, whatever its callback says.
        for _ in 0..3 {
            r.tick().await.unwrap();
        }
        assert_eq!(io.sent_message_ids().len(), 1, "{callback_found:?}");
    }
}

/// The voucher a send met (exit 51) released the deposit and deleted itself
/// before the send was settled: the send is closed, still counted, and once
/// the wait is over the deposit is sent again and credited. It never stays
/// open in doubt.
#[tokio::test]
async fn a_send_that_met_a_voucher_released_since_is_closed_and_the_deposit_is_sent_again() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    reaches_the_bridge(&io);
    io.answer_settle(Ok(Some(Settled::VoucherExisted)))
        .answer_settle(Ok(Some(Settled::Credited)))
        .answer_voucher_active(Ok(false));
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_for(0), 1);
    assert!(s.parked_deposit_ids.is_empty());

    stand.advance(60);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    assert_eq!(io.sent_message_ids().len(), 2);
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_last_day(NOW + 60), 2);
    assert_eq!(s.last_finalized_deposit_id, Some(0));
}

#[tokio::test]
async fn a_voucher_that_was_not_deployed_spends_the_send_and_parks_the_deposit_after_the_second() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    reaches_the_bridge(&io);
    io.answer_settle(Ok(Some(not_deployed())));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::AnRejected {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("nothing was minted"), "{reason}"),
        other => panic!("expected AnRejected(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_for(0), 1);
    assert_eq!(s.last_finalized_deposit_id, None);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Skipped {
        deposit_id: 0,
        ..
    }));
    assert_eq!(stand.on_disk().parked_deposit_ids, [0]);
    assert_eq!(io.sent_message_ids().len(), 2);
}

#[tokio::test]
async fn a_voucher_that_cannot_be_read_on_the_wallet_path_sends_nothing_and_waits() {
    // Before a send, in the strict check of the paid path.
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_voucher_active(Err("the account read failed"));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("the account read failed"), "{reason}"),
        other => panic!("expected WalletWaiting(0), got {other:?}"),
    }
    assert_eq!(io.calls(), ["voucher_active"]);
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_last_day(NOW), 0);
    assert_eq!(s.outstanding_attempts(0), 0);
    assert!(s.parked_deposit_ids.is_empty());
}

/// The pre-check reports a deposit only once its payout shows. Such a
/// deposit is finalized at once, on either path, with no witness built and
/// no voucher read: an RPC that no longer serves its receipts cannot hold it
/// back.
#[tokio::test]
async fn a_paid_deposit_is_finalized_without_building_its_witness() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    stand.submitter.seed_finalized(0);
    stand.builder.fails.store(true, Ordering::SeqCst);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::AlreadyFinalized {
            deposit_id: 0
        }
    ));
    assert!(io.calls().is_empty());
    assert_eq!(stand.on_disk().last_finalized_deposit_id, Some(0));
}

/// Another sender deployed the voucher and its callback failed: the payout
/// the pre-check looks for is not there, and no wallet can help. The voucher
/// is read before the deposit is set aside for a wallet or waits for room in
/// the daily cap, and it parks the deposit for the bridge owner.
#[tokio::test]
async fn a_failed_callback_needs_the_owner_without_a_wallet_or_room_in_the_daily_cap() {
    // A reader and no wallet, and a wallet with sends off.
    for sends_per_day in [None, Some(0)] {
        let d = deposit(0, WALLET_LOG);
        let stand = Stand::with_deposits([d.clone()]);
        let io = Arc::new(FakeWalletIo::new(WALLET_A));
        io.answer_voucher_active(Ok(true))
            .answer_voucher_callback(Ok(Some(callback(&d, false))));
        let mut r = match sends_per_day {
            None => stand.reading(io.clone()),
            Some(n) => stand.sending(&io, n),
        };
        match r.tick().await.unwrap() {
            TickOutcome::NeedsOwner {
                deposit_id: 0,
                reason,
            } => assert!(
                reason.contains("mintAndSendBridged"),
                "{sends_per_day:?}: {reason}"
            ),
            other => panic!("{sends_per_day:?}: expected NeedsOwner(0), got {other:?}"),
        }
        let s = stand.on_disk();
        assert!(s.wallet_deposit_ids.is_empty(), "{sends_per_day:?}");
        assert_eq!(s.parked_deposit_ids, [0], "{sends_per_day:?}");
        assert!(io.sent_message_ids().is_empty());
    }

    // The daily cap reached by another deposit's send.
    let d1 = deposit(1, WALLET_LOG);
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG), d1.clone()]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand.sending(&io, 1);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    io.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(&d1, false))));
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::NeedsOwner {
        deposit_id: 1,
        ..
    }));
    assert_eq!(io.args("sign").len(), 1);
}

#[tokio::test]
async fn a_resign_that_fails_cancels_the_reservation_and_sends_nothing() {
    let d = deposit(0, WALLET_LOG);
    let too_large = SignedSend {
        boc_base64: "A".repeat(MAX_MESSAGE_BASE64 + 1),
        ..signed(&d, &"0e".repeat(32), NOW + 300)
    };
    let cases = [
        ("too large", Ok(too_large)),
        ("sign error", Err("the signing key is unreadable")),
        ("near again", Ok(signed(&d, &"0e".repeat(32), NOW + 5))),
    ];
    for (case, second) in cases {
        let stand = Stand::with_deposits([d.clone()]);
        let io = Arc::new(FakeWalletIo::new(WALLET_A));
        io.answer_sign(Ok(signed(&d, &"0d".repeat(32), NOW + 10)))
            .answer_sign(second);
        let mut r = stand.sending(&io, CAP);
        let outcome = r.tick().await.unwrap();
        match (case, &outcome) {
            (
                "too large",
                TickOutcome::Unprovable {
                    deposit_id: 0,
                    reason,
                },
            ) => assert!(
                reason.contains(&format!("{} characters", MAX_MESSAGE_BASE64 + 1)),
                "{reason}"
            ),
            (
                "sign error",
                TickOutcome::WalletWaiting {
                    deposit_id: 0,
                    reason,
                },
            ) => assert!(reason.contains("the signing key is unreadable"), "{reason}"),
            (
                "near again",
                TickOutcome::WalletWaiting {
                    deposit_id: 0,
                    reason,
                },
            ) => assert!(reason.contains("expires in 5 seconds"), "{reason}"),
            _ => panic!("{case}: {outcome:?}"),
        }
        assert!(io.sent_message_ids().is_empty(), "{case}");
        for s in [r.state().clone(), stand.on_disk()] {
            assert!(s.wallet_attempts.is_empty(), "{case}");
            assert_eq!(s.wallet_sends_last_day(NOW), 0, "{case}");
            assert_eq!(s.wallet_sends_for(0), 0, "{case}");
        }
    }
}

#[tokio::test]
async fn a_failed_durable_write_of_a_resigned_or_a_cancelled_reservation_sends_nothing() {
    let d = deposit(0, WALLET_LOG);
    for cancelled in [false, true] {
        let stand = Stand::with_deposits([d.clone()]);
        // The reservation is written; the next durable write fails.
        let fs = Arc::new(RecordingFs::new(Arc::new(Mutex::new(Vec::new()))));
        fs.fail_from(Some(("sync_dir", 2)));
        let io = Arc::new(FakeWalletIo::new(WALLET_A));
        io.answer_sign(Ok(signed(&d, &"0d".repeat(32), NOW + 10)))
            .answer_sign(Ok(signed(&d, &"0e".repeat(32), NOW + 300)));
        if cancelled {
            // The message signed anew fails its run on the wallet.
            io.answer_dry_run_wallet(Ok(passing_run()))
                .answer_dry_run_wallet(Ok(failing_run()));
        }
        let mut r = stand.sending(&io, CAP).with_state_fs(fs);
        let err = r.tick().await.unwrap_err();
        assert!(err.to_string().contains("sync_dir failed"), "{err}");
        assert!(io.sent_message_ids().is_empty(), "{cancelled}");
        let s = r.state();
        assert!(s.wallet_attempts.is_empty(), "{cancelled}");
        assert_eq!(s.wallet_sends_last_day(NOW), 0, "{cancelled}");
        assert_eq!(s.wallet_sends_for(0), 0, "{cancelled}");
    }
}

#[tokio::test]
async fn a_paused_bridge_after_a_send_spends_the_attempt_and_the_deposit_waits() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(accepted())
        .answer_await_sent(Ok(Some(WALLET_TX)))
        .answer_bridge_tx(Ok(Some(bridge_tx(231))));
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::AnPending {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("ERR_PAUSED"), "{reason}"),
        other => panic!("expected AnPending(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_for(0), 1);
    assert_eq!(s.wallet_sends_last_day(NOW), 1);
    assert_eq!(s.outstanding_attempts(0), 0);
    assert!(s.parked_deposit_ids.is_empty());
    assert!(s
        .outstanding(0)
        .unwrap()
        .wallet_last_refusal
        .as_deref()
        .unwrap()
        .contains("ERR_PAUSED"));
}

#[tokio::test]
async fn the_attempt_recorded_on_disk_carries_the_deposits_log() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone()]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(in_doubt());
    let at_send = stand.watch_sends(&io);
    let mut r = stand.sending(&io, CAP);
    r.tick().await.unwrap();
    let disk = at_send.lock().unwrap().clone().unwrap();
    assert!(disk.open_wallet_attempt(0).is_some());
    let entry = disk.outstanding(0).expect("the deposit's entry");
    assert_eq!(
        entry.tx_hash.as_deref(),
        Some(format!("{:#x}", d.tx_hash).as_str())
    );
    assert_eq!(
        (entry.log_index, entry.block_number),
        (Some(WALLET_LOG), Some(d.block_number))
    );
}

#[tokio::test]
async fn a_witness_of_another_deposit_is_refused_before_anything_is_signed() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    stand.builder.foreign.store(true, Ordering::SeqCst);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    let err = r.tick().await.unwrap_err();
    assert!(err.to_string().contains("log index"), "{err}");
    assert!(io.calls().is_empty());
    assert!(r.state().wallet_attempts.is_empty());
    assert_eq!(r.state().wallet_sends_last_day(NOW), 0);
}

/// The node can run a refused message again until it expires (a block it
/// gives up hands its messages back to the queue): the deposit's next send
/// waits until the refused message is a minute past its expiry. Nothing is
/// read, prepared or sent for the deposit before that; other deposits are
/// served; the wait is the deposit's stored retry time and outlives a
/// restart.
#[tokio::test]
async fn after_a_wallet_refusal_the_next_send_waits_until_the_refused_message_expired() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone(), deposit(1, 0)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_sign(Ok(signed(&d, &message_id(1), NOW + 120)))
        .answer_sign(Ok(signed(&d, &message_id(2), NOW + 600)))
        .answer_send(SendAnswer::WalletRefused {
            reason: "aborted".to_owned(),
        });
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::AnRejected {
        deposit_id: 0,
        ..
    }));
    let s = stand.on_disk();
    assert!(s.open_wallet_attempt(0).is_none());
    assert_eq!(s.wallet_sends_for(0), 1, "the refusal counts");
    assert!(
        s.outstanding(0).unwrap().retry_after_unix >= NOW + 180,
        "{:?}",
        s.outstanding(0)
    );
    let calls = io.calls().len();
    stand.advance(179);
    let mut finalized = Vec::new();
    for _ in 0..4 {
        if let TickOutcome::Finalized {
            deposit_id, ..
        } = r.tick().await.unwrap()
        {
            finalized.push(deposit_id);
        }
    }
    assert_eq!(finalized, [1], "the other deposit is served");
    assert_eq!(io.calls().len(), calls, "{:?}", io.calls());
    // A restart keeps the wait.
    drop(r);
    let mut r = stand.sending(&io, CAP);
    for _ in 0..3 {
        r.tick().await.unwrap();
    }
    assert_eq!(io.calls().len(), calls, "{:?}", io.calls());
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
    stand.advance(1);
    tick_until_sent(&mut r, &io, 2, 3).await;
    assert_eq!(io.sent_message_ids(), [message_id(1), message_id(2)]);
}

/// The SDK posts the same message again after a transport error, and "the
/// queue is full" answers for the last delivery alone: an earlier one may have
/// run in the wallet. So a send the node did not take stays open and is
/// settled by its message id, as a send in doubt is. Here the earlier delivery
/// ran, the wallet paid for it and the bridge refused it: the send is spent.
#[tokio::test]
async fn a_send_the_node_did_not_take_stays_open_and_an_earlier_delivery_that_ran_is_counted() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(not_taken());
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("did not take"), "{reason}"),
        other => panic!("expected WalletWaiting(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert_eq!(s.open_wallet_attempt(0).unwrap().message_id, message_id(1));
    assert_eq!(s.wallet_sends_for(0), 1, "open");

    io.answer_wallet_tx(Ok(Some(WALLET_TX)))
        .answer_bridge_tx(Ok(Some(bridge_tx(231))));
    stand.advance(30);
    match r.tick().await.unwrap() {
        TickOutcome::AnPending {
            deposit_id: 0,
            reason,
        } => assert!(reason.contains("ERR_PAUSED"), "{reason}"),
        other => panic!("expected AnPending(0), got {other:?}"),
    }
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_for(0), 1, "the delivery that ran is a send");
    assert_eq!(s.wallet_sends_last_day(NOW), 1);
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
}

/// A send the node did not take is closed only once its message is confirmed
/// never to have run, and stays counted; until then nothing new is sent for
/// the deposit. The next send waits a minute.
#[tokio::test]
async fn a_send_the_node_did_not_take_is_closed_only_once_its_absence_is_confirmed() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(not_taken());
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    r.tick().await.unwrap();
    // The index has not passed the message's expiry: absence is not confirmed.
    for _ in 0..3 {
        stand.advance(30);
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::WalletWaiting {
                deposit_id: 0,
                ..
            }
        ));
        assert!(r.state().open_wallet_attempt(0).is_some());
        assert_eq!(r.state().wallet_sends_for(0), 1);
    }
    assert_eq!(io.sent_message_ids(), [message_id(1)]);

    io.answer_absence(Ok(Absence::Confirmed));
    stand.advance(30);
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.wallet_sends_for(0), 1, "still counted");
    assert_eq!(s.wallet_sends_last_day(NOW), 1);
    stand.advance(59);
    tick_until_sent(&mut r, &io, 2, 3).await;
    assert_eq!(io.sent_message_ids(), [message_id(1)]);
    stand.advance(1);
    tick_until_sent(&mut r, &io, 2, 3).await;
    assert_eq!(io.sent_message_ids(), [message_id(1), message_id(2)]);
    assert_eq!(stand.on_disk().last_finalized_deposit_id, Some(0));
}

/// A wallet's message is longer than the external one: a deposit whose
/// external message is already over the limit is unprovable, as on the
/// external path, and nothing is run or signed for it.
#[tokio::test]
async fn a_wallet_path_deposit_whose_external_message_is_too_long_is_unprovable_and_nothing_is_run()
{
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    stand.submitter.set_message_len(MAX_MESSAGE_BASE64 + 1);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    match r.tick().await.unwrap() {
        TickOutcome::Unprovable {
            deposit_id: 0,
            reason,
        } => {
            assert!(
                reason.contains(&format!("{} characters", MAX_MESSAGE_BASE64 + 1)),
                "{reason}"
            );
            assert!(!reason.contains("mintAndSend"), "{reason}");
        },
        other => panic!("expected Unprovable(0), got {other:?}"),
    }
    assert!(io.calls().is_empty(), "{:?}", io.calls());
    let s = stand.on_disk();
    assert_eq!(s.unprovable_deposit_ids, [0]);
    assert!(s.parked_deposit_ids.is_empty());
    assert_eq!(s.wallet_sends_last_day(NOW), 0);
}

/// A recorded send whose transactions the index never shows: the voucher,
/// read last, shows the deposit credited by its own callback, so the send is
/// closed as settled, nothing new is sent, and the queue moves on.
#[tokio::test]
async fn an_attempt_in_doubt_whose_voucher_credited_the_deposit_is_closed_and_the_queue_moves_on() {
    let d = deposit(0, WALLET_LOG);
    let stand = Stand::with_deposits([d.clone(), deposit(1, 0)]);
    stand.save_open_attempt(&d, WALLET_A);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(&d, true))));
    let mut r = stand.sending(&io, CAP);
    let outcome = r.tick().await;
    assert!(
        matches!(
            outcome,
            Ok(TickOutcome::AlreadyFinalized {
                deposit_id: 0
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(io.calls(), [
        "wallet_tx",
        "absence",
        "voucher_active",
        "voucher_callback"
    ]);
    let s = stand.on_disk();
    assert!(s.wallet_attempts.is_empty());
    assert_eq!(s.last_finalized_deposit_id, Some(0));
    assert!(s.outstanding(0).is_none());
    assert!(s.parked_deposit_ids.is_empty());
    // The send stays counted: it was made.
    assert_eq!(s.wallet_sends_last_day(NOW), 1);

    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 1,
        ..
    }));
    assert!(io.args("sign").is_empty());
    assert!(io.sent_message_ids().is_empty());
}

/// The waits of the wallet path that have no deadline of their own are
/// floors on the deposit's retry time: 30 seconds for a recorded send that is
/// still in doubt or whose reconciliation failed, 60 for a voucher with no
/// callback found or one whose callback released it, a voucher that could not
/// be read and checks before a send that could not run. Nothing is read or
/// built for the deposit before its floor has passed, the other deposit is
/// served meanwhile, and the deposit is looked at again once its floor has
/// passed.
#[tokio::test]
async fn a_wallet_path_deposit_with_no_verdict_is_not_looked_at_again_before_its_floor() {
    type Script = fn(&Stand, &FakeWalletIo);
    let cases: [(&str, Script, u64); 9] = [
        (
            "send in doubt",
            |stand, _| stand.save_open_attempt(&deposit(0, WALLET_LOG), WALLET_A),
            30,
        ),
        (
            "reconciliation failed",
            |stand, io| {
                stand.save_open_attempt(&deposit(0, WALLET_LOG), WALLET_A);
                io.answer_wallet_tx(Err("the index is down"));
            },
            30,
        ),
        (
            "callback not found",
            |_, io| {
                io.answer_voucher_active(Ok(true));
            },
            60,
        ),
        (
            "voucher unreadable",
            |_, io| {
                io.answer_voucher_active(Err("the account read failed"));
            },
            60,
        ),
        (
            "callback released the voucher",
            |_, io| {
                io.answer_voucher_active(Ok(true))
                    .answer_voucher_callback(Ok(Some(Callback {
                        outcome: CallbackOutcome::Released,
                        details: callback(&deposit(0, WALLET_LOG), true).details,
                    })));
            },
            60,
        ),
        (
            "voucher unreadable at the send cap",
            |stand, io| {
                stand.save_two_spent_sends(&deposit(0, WALLET_LOG));
                io.answer_voucher_active(Err("the account read failed"));
            },
            60,
        ),
        (
            "checks before a send could not run",
            |_, io| {
                io.answer_dry_run_bridge(Err("the bridge account read failed"));
            },
            60,
        ),
        (
            "signing anew failed",
            |_, io| {
                io.answer_sign(Ok(signed(
                    &deposit(0, WALLET_LOG),
                    &"0d".repeat(32),
                    NOW + 10,
                )))
                .answer_sign(Err("the signing key is unreadable"));
            },
            60,
        ),
        (
            "signed anew and still about to expire",
            |_, io| {
                io.answer_sign(Ok(signed(
                    &deposit(0, WALLET_LOG),
                    &"0d".repeat(32),
                    NOW + 10,
                )));
            },
            60,
        ),
    ];
    for (name, script, floor) in cases {
        let stand = Stand::with_deposits([deposit(0, WALLET_LOG), deposit(1, 0)]);
        let io = Arc::new(FakeWalletIo::new(WALLET_A));
        script(&stand, &io);
        let mut r = stand.sending(&io, CAP);
        // Deposit 0 is looked at and left waiting; deposit 1 is served.
        let mut finalized = Vec::new();
        for _ in 0..3 {
            if let Ok(TickOutcome::Finalized {
                deposit_id, ..
            }) = r.tick().await
            {
                finalized.push(deposit_id);
            }
        }
        assert_eq!(finalized, [1], "{name}");
        let (reads, builds) = (io.calls().len(), stand.builder.builds());
        assert!(reads > 0, "{name}");
        assert!(io.sent_message_ids().is_empty(), "{name}");
        stand.advance(floor - 1);
        for _ in 0..3 {
            let _ = r.tick().await;
        }
        assert_eq!(io.calls().len(), reads, "{name}: {:?}", io.calls());
        assert_eq!(stand.builder.builds(), builds, "{name}");
        stand.advance(1);
        for _ in 0..2 {
            let _ = r.tick().await;
        }
        assert!(io.calls().len() > reads, "{name}: looked at again");
        assert!(io.sent_message_ids().is_empty(), "{name}");
    }
}

/// A receipt of 300,000 bytes is within a wallet's gas and longer than any
/// message a node takes; the live encoder cannot even encode it. It is
/// unprovable by its length alone: nothing is encoded, run, signed or sent for
/// it, and the next deposit is served.
#[tokio::test]
async fn a_wallet_path_receipt_too_long_for_any_message_is_unprovable_before_anything_is_encoded() {
    let stand = Stand::with_deposits([deposit(0, 0), deposit(1, WALLET_LOG)]);
    let builder = Arc::new(Oversized {
        header_len: 600,
        node_len: 300_000,
    });
    let witness = builder.build(&deposit(0, 0)).await.unwrap();
    assert_eq!(witness.gas_path(), GasPath::Wallet);
    let submitter = Arc::new(Measured::live());
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    credits(&io);
    let mut r = stand
        .with_parts(builder, submitter.clone())
        .with_wallet_reader(io.clone())
        .with_wallet(io.clone(), CAP);
    match r.tick().await {
        Ok(TickOutcome::Unprovable {
            deposit_id: 0,
            reason,
        }) => {
            assert!(
                reason.contains("300600 bytes") && reason.contains("characters in base64"),
                "{reason}"
            );
            assert!(reason.contains(NOT_SENT_NO_PAYOUT), "{reason}");
        },
        other => panic!("expected Unprovable(0), got {other:?}"),
    }
    assert_eq!(submitter.measured(), 0, "nothing is encoded");
    assert!(io.calls().is_empty(), "{:?}", io.calls());
    let s = stand.on_disk();
    assert_eq!(s.unprovable_deposit_ids, [0]);
    assert!(s.outstanding(0).is_none());
    assert!(s.wallet_attempts.is_empty());

    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 1,
        ..
    }));
    assert_eq!(submitter.measured(), 1);
    assert_eq!(io.sent_message_ids().len(), 1);
}

/// The same on the external path: a header of 60,000 bytes is within the gas
/// of an external message and longer than one request carries.
#[tokio::test]
async fn an_external_payload_too_long_for_any_message_is_unprovable_before_anything_is_encoded() {
    let stand = Stand::with_deposits([deposit(0, 0), deposit(1, 0)]);
    let builder = Arc::new(Oversized {
        header_len: 60_000,
        node_len: 100,
    });
    let witness = builder.build(&deposit(0, 0)).await.unwrap();
    assert_eq!(witness.gas_path(), GasPath::External);
    let submitter = Arc::new(Measured::live());
    let mut r = stand.with_parts(builder, submitter.clone());
    match r.tick().await {
        Ok(TickOutcome::Unprovable {
            deposit_id: 0,
            reason,
        }) => {
            assert!(reason.contains("60100 bytes"), "{reason}");
            assert!(reason.contains(NOT_SENT_NO_PAYOUT), "{reason}");
        },
        other => panic!("expected Unprovable(0), got {other:?}"),
    }
    assert_eq!(submitter.measured(), 0, "nothing is encoded");
    assert_eq!(submitter.mock.calls(), [
        "is_finalized",
        "is_block_accepted"
    ]);
    assert_eq!(stand.on_disk().unprovable_deposit_ids, [0]);

    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 1,
        ..
    }));
    assert_eq!(submitter.mock.finalized_log(), [1]);
}

/// A message that cannot be measured is a failed attempt of its deposit, on
/// either path: the deposit is retried with its backoff, and the queue moves
/// on to the next one.
#[tokio::test]
async fn a_message_that_cannot_be_measured_is_a_failed_attempt_and_the_next_deposit_is_served() {
    for (path, log_index) in [("external", 0), ("wallet", WALLET_LOG)] {
        let stand = Stand::with_deposits([deposit(0, log_index), deposit(1, log_index)]);
        let submitter = Arc::new(Measured::failing_in_block(Some(deposit(0, 0).block_number)));
        let io = Arc::new(FakeWalletIo::new(WALLET_A));
        credits(&io);
        let mut r = stand
            .with_parts(stand.builder.clone(), submitter.clone())
            .with_wallet_reader(io.clone())
            .with_wallet(io.clone(), CAP);
        match r.tick().await {
            Ok(TickOutcome::ProofFailed {
                deposit_id: 0,
                reason,
            }) => assert!(
                reason.contains("could not be encoded") && reason.contains("the encoder failed"),
                "{path}: {reason}"
            ),
            other => panic!("{path}: expected ProofFailed(0), got {other:?}"),
        }
        let s = stand.on_disk();
        assert_eq!(s.outstanding_attempts(0), 1, "{path}");
        assert!(s.unprovable_deposit_ids.is_empty(), "{path}");
        assert!(io.calls().is_empty(), "{path}: {:?}", io.calls());

        let mut finalized = Vec::new();
        for _ in 0..3 {
            if let TickOutcome::Finalized {
                deposit_id, ..
            } = r.tick().await.unwrap()
            {
                finalized.push(deposit_id);
            }
        }
        assert_eq!(finalized, [1], "{path}");
        assert!(r.state().outstanding(0).is_some(), "{path}");
    }
}
