//! The tick on the wallet path, against the scripted wallet of
//! `wallet::fake`: the order of a paid send, and what each outcome does to the
//! recorded attempt, to both counters and to the deposit's place in the lists.

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use acki_nacki_interface::types::TxHash;
use alloy::primitives::{Address, B256, U256};
use deposit_receipt::MAX_MESSAGE_BASE64;
use tempfile::{tempdir, TempDir};

use super::*;
use crate::{
    source::InMemoryDepositSource,
    state::{RealStateFs, StateFs, WalletAttempt},
    submitter::MockAnSubmitter,
    wallet::{
        fake::{FakeWalletIo, FakeWalletRead},
        BridgeTx, Callback, LocalRun, RecoveryDetails, SendAnswer, Settled, SignedSend,
    },
    witness::MockWitnessBuilder,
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

type R = Relayer<InMemoryDepositSource, MockWitnessBuilder, MockAnSubmitter>;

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

fn failing_run() -> LocalRun {
    LocalRun {
        ok: false,
        exit_code: Some(37),
    }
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
        success,
        details: RecoveryDetails {
            chain_id: deposit.source_chain_id,
            evm_bridge: deposit.source_contract,
            deposit_id: deposit.deposit_id,
            recipient: format!("0:{}", "77".repeat(32)),
            amount: 1_000_000,
            evm_token: deposit.token,
            usdc: true,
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
    submitter: Arc<MockAnSubmitter>,
    clock: Arc<AtomicU64>,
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
            submitter: Arc::new(MockAnSubmitter::accepting()),
            clock: Arc::new(AtomicU64::new(NOW)),
        }
    }

    /// Neither a reader nor a wallet, as in `--dry-run`.
    fn bare(&self) -> R {
        let cfg = RelayerConfig {
            outstanding_backoff_secs: 0,
            poll_interval: Duration::ZERO,
            ..RelayerConfig::new(&self.path)
        };
        let clock = self.clock.clone();
        Relayer::new(
            cfg,
            self.source.clone(),
            Arc::new(MockWitnessBuilder::new()),
            self.submitter.clone(),
        )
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
}

/// The real file system with every step of a durable save written into
/// `log`, the log the fake wallet's `send` writes into as well. `fail` makes
/// that step fail before it runs.
struct RecordingFs {
    log: Arc<Mutex<Vec<String>>>,
    fail: Mutex<Option<&'static str>>,
}

impl RecordingFs {
    fn new(log: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            log,
            fail: Mutex::new(None),
        }
    }

    fn fail_at(&self, step: Option<&'static str>) {
        *self.fail.lock().unwrap() = step;
    }

    fn step(&self, name: &'static str) -> std::io::Result<()> {
        self.log.lock().unwrap().push(name.to_owned());
        if *self.fail.lock().unwrap() == Some(name) {
            return Err(std::io::Error::other(format!("{name} failed")));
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
    // Nothing went out as an external message.
    assert_eq!(stand.submitter.calls(), [
        "is_finalized",
        "is_block_accepted"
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
        assert!(reader.calls().is_empty());
        assert!(io.calls().is_empty());
        assert_eq!(stand.on_disk().wallet_deposit_ids, [0]);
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
    fs.fail_at(Some("sync_dir"));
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
    fs.fail_at(None);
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
    assert_eq!(reader.calls(), ["wallet_tx", "absence_confirmed"]);
    assert!(stand.submitter.calls().is_empty());
    assert!(r.state().open_wallet_attempt(0).is_some());

    // Once the recorded message is found, its own outcome decides.
    found_and_credited(&reader);
    match r.tick().await.unwrap() {
        TickOutcome::Finalized {
            deposit_id: 0,
            tx_hash,
        } => assert_eq!(tx_hash, Some(BRIDGE_TX)),
        other => panic!("expected Finalized(0), got {other:?}"),
    }
    assert!(stand.submitter.calls().is_empty());
    assert!(!reader.calls().contains(&"voucher_active"));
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
    assert_eq!(io.args("absence_confirmed"), [format!("{saved} deposit 0")]);
    assert!(io.sent_message_ids().is_empty());
    assert!(r.state().open_wallet_attempt(0).is_some());

    // Only the history of A can release the attempt; then B sends a message
    // of its own.
    io.answer_absence_confirmed(Ok(true));
    assert!(matches!(
        r.tick().await.unwrap(),
        TickOutcome::WalletWaiting {
            deposit_id: 0,
            ..
        }
    ));
    assert_eq!(
        io.args("absence_confirmed").last().unwrap(),
        &format!("{saved} deposit 0")
    );
    assert!(r.state().open_wallet_attempt(0).is_none());
    assert_eq!(r.state().wallet_sends_for(0), 0);
    assert_eq!(r.state().wallet_sends_last_day(NOW), 1);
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
    // Long past its expiry, the message is still only reconciled.
    stand.advance(3_600);
    for _ in 0..3 {
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::WalletWaiting {
                deposit_id: 0,
                ..
            }
        ));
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
        },
        NOW - 100,
    )
    .unwrap();
    s.mark_wallet_attempt_sent(0).unwrap();
    s.close_wallet_attempt(0, Some("the wallet refused".to_owned()), false)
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
    assert_eq!(io.calls(), ["wallet_tx", "absence_confirmed"]);
    let attempt = r.state().open_wallet_attempt(0).unwrap();
    assert_eq!(attempt.message_id, saved_message());
    assert_eq!(r.state().wallet_sends_last_day(NOW), 1);
    assert_eq!(r.state().wallet_sends_for(0), 1);

    // The flag proved nothing: the message had run.
    found_and_credited(&io);
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    assert!(io.args("sign").is_empty());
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

#[tokio::test]
async fn a_queue_overflow_twice_does_not_park_the_deposit() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let not_taken = || SendAnswer::NotTaken {
        reason: "QUEUE_OVERFLOW".to_owned(),
    };
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    io.answer_send(not_taken()).answer_send(not_taken());
    credits(&io);
    let mut r = stand.sending(&io, CAP);
    for day in 1..=2 {
        assert!(matches!(
            r.tick().await.unwrap(),
            TickOutcome::WalletWaiting {
                deposit_id: 0,
                ..
            }
        ));
        let s = r.state();
        assert!(s.open_wallet_attempt(0).is_none());
        assert_eq!(s.wallet_sends_for(0), 0);
        assert_eq!(s.wallet_sends_last_day(NOW), day);
        assert!(s.parked_deposit_ids.is_empty());
    }
    assert!(matches!(r.tick().await.unwrap(), TickOutcome::Finalized {
        deposit_id: 0,
        ..
    }));
    assert_eq!(io.sent_message_ids(), [
        message_id(1),
        message_id(2),
        message_id(3)
    ]);
    assert_eq!(stand.on_disk().wallet_sends_last_day(NOW), 3);
}

#[tokio::test]
async fn two_refused_sends_park_the_deposit() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    let io = Arc::new(FakeWalletIo::new(WALLET_A));
    // The wallet refuses the first; the bridge refuses the second.
    io.answer_send(SendAnswer::WalletRefused {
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
    // Another sender deployed the voucher, and its callback failed.
    stand.submitter.seed_finalized(0);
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
    // The anchor is not needed for a verdict by the voucher.
    assert_eq!(stand.submitter.calls(), ["is_finalized"]);
}

#[tokio::test]
async fn an_active_voucher_on_the_wallet_path_without_a_callback_keeps_waiting() {
    let stand = Stand::with_deposits([deposit(0, WALLET_LOG)]);
    stand.submitter.seed_finalized(0);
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
            assert!(reason.contains("64001 characters"), "{reason}");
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
            assert!(reason.contains("64001 characters"), "{reason}");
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
    assert_eq!(stand.submitter.calls(), [
        "is_finalized",
        "is_block_accepted"
    ]);
}
