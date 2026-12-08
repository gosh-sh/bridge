//! The signal a send from the operator's wallet leaves while it is not
//! settled: the warning every tick logs for it, and the gauges and the counter
//! of the wallet path. In a test binary of its own, so that the log capture
//! and the global metrics recorder see every callsite.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

use acki_nacki_interface::types::TxHash;
use alloy::primitives::{Address, B256, U256};
use async_trait::async_trait;
use deposit_relayer_daemon::{
    state::WalletAttempt, Absence, BridgeTx, Callback, DepositEvent, DepositIdentity,
    DepositLogRef, DepositWitness, InMemoryDepositSource, LocalRun, MockAnSubmitter,
    MockWitnessBuilder, Relayer, RelayerConfig, RelayerError, RelayerState, SendAnswer, Settled,
    SignedSend, TickOutcome, WalletIo, WalletRead, WalletTx,
};
use metrics_exporter_prometheus::PrometheusBuilder;
use tempfile::tempdir;

const NOW: u64 = 1_800_000_000;
const WALLET: &str = "0:aa::bb";

/// A wallet whose every outcome is unknown: no transaction is found, the
/// node's answer is in doubt, and absence is never confirmed.
struct UnsettledWallet;

#[async_trait]
impl WalletRead for UnsettledWallet {
    async fn voucher_active(&self, _: &DepositIdentity) -> Result<bool, RelayerError> {
        Ok(false)
    }

    async fn voucher_callback(
        &self,
        _: &DepositIdentity,
    ) -> Result<Option<Callback>, RelayerError> {
        Ok(None)
    }

    async fn wallet_tx(&self, _: &str, _: &str, _: u64) -> Result<Option<WalletTx>, RelayerError> {
        Ok(None)
    }

    async fn bridge_tx(&self, _: &TxHash) -> Result<Option<BridgeTx>, RelayerError> {
        Ok(None)
    }

    async fn settle(&self, _: &TxHash) -> Result<Option<Settled>, RelayerError> {
        Ok(None)
    }

    async fn absence(&self, _: &WalletAttempt) -> Result<Absence, RelayerError> {
        Ok(Absence::NotYet)
    }
}

#[async_trait]
impl WalletIo for UnsettledWallet {
    fn wallet(&self) -> String {
        WALLET.to_owned()
    }

    async fn dry_run_bridge(&self, _: &DepositWitness, _: u64) -> Result<LocalRun, RelayerError> {
        Ok(LocalRun {
            ok: true,
            exit_code: Some(0),
            refusal: None,
        })
    }

    async fn sign(&self, _: &DepositWitness, value: u64) -> Result<SignedSend, RelayerError> {
        Ok(SignedSend {
            boc_base64: "A".repeat(1_000),
            message_id: "0e".repeat(32),
            expire_unix: NOW + 300,
            value,
            time_ms: 1_700_000_000_000,
        })
    }

    async fn dry_run_wallet(&self, _: &SignedSend) -> Result<LocalRun, RelayerError> {
        Ok(LocalRun {
            ok: true,
            exit_code: Some(0),
            refusal: None,
        })
    }

    async fn send(&self, _: &SignedSend) -> SendAnswer {
        SendAnswer::InDoubt {
            reason: "the node did not answer in time".to_owned(),
        }
    }

    async fn await_sent(&self, _: &SignedSend, _: &str) -> Result<Option<TxHash>, RelayerError> {
        Ok(None)
    }
}

/// Over the gas an external message may spend, within a transaction.
fn wallet_deposit(id: u64) -> DepositEvent {
    DepositEvent {
        deposit_id: id,
        token: Address::repeat_byte(0x7c),
        sender: Address::repeat_byte(0x11),
        amount: U256::from(1_000_001u64),
        an_account: B256::repeat_byte(0x33),
        timestamp: U256::from(1_700_000_000u64),
        tx_hash: B256::repeat_byte(0xaa),
        log_index: 250,
        block_number: 100 + id,
        block_hash: B256::repeat_byte(0xcd),
        source_contract: Address::repeat_byte(0x22),
        source_chain_id: 1,
    }
}

fn log_of(event: &DepositEvent) -> DepositLogRef {
    DepositLogRef {
        block_number: event.block_number,
        tx_hash: event.tx_hash,
        log_index: event.log_index,
    }
}

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The value of an unlabelled metric in the exporter's text, as a number
/// printed the shortest way (`1`, not `1.0`).
fn gauge(rendered: &str, name: &str) -> Option<String> {
    rendered
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name} ")))
        .and_then(|value| value.trim().parse::<f64>().ok())
        .map(|value| value.to_string())
}

#[tokio::test]
async fn an_unsettled_wallet_send_is_logged_every_tick_and_counted_in_the_gauges() {
    use tracing::instrument::WithSubscriber;

    let recorder = PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    metrics::set_global_recorder(recorder).unwrap();
    let logs = CapturedLogs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    async {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        // Deposit 0 has a send recorded two minutes ago; deposit 5 waits for a
        // wallet, its entry kept for its log.
        let (open, aside) = (wallet_deposit(0), wallet_deposit(5));
        let mut s = RelayerState::default();
        s.record_pending(0, NOW - 120, 0, Some(log_of(&open)));
        s.reserve_wallet_attempt(
            WalletAttempt {
                deposit_id: 0,
                message_id: "ab".repeat(32),
                expire_unix: NOW + 60,
                wallet: WALLET.to_owned(),
                reserved_unix: 0,
                sent: false,
                time_ms: 0,
            },
            NOW - 120,
        )
        .unwrap();
        s.record_pending(5, NOW - 120, 0, Some(log_of(&aside)));
        s.record_wallet_needed(5);
        s.save(&path).unwrap();

        let source = Arc::new(InMemoryDepositSource::new());
        source.insert(open);
        let cfg = RelayerConfig {
            outstanding_backoff_secs: 0,
            ..RelayerConfig::new(&path)
        };
        let wallet = Arc::new(UnsettledWallet);
        let clock = Arc::new(AtomicU64::new(NOW));
        let now = clock.clone();
        let mut r = Relayer::new(
            cfg.clone(),
            source.clone(),
            Arc::new(MockWitnessBuilder::new()),
            Arc::new(MockAnSubmitter::accepting()),
        )
        .unwrap()
        .with_clock(move || now.load(Ordering::SeqCst))
        .with_wallet_reader(wallet.clone());
        // A send in doubt is looked at again 30 seconds later at the earliest.
        for _ in 0..2 {
            assert!(matches!(
                r.tick().await.unwrap(),
                TickOutcome::WalletWaiting {
                    deposit_id: 0,
                    ..
                }
            ));
            clock.fetch_add(30, Ordering::SeqCst);
        }
        let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        let warnings: Vec<&str> = output
            .lines()
            .filter(|line| line.contains("is not settled"))
            .collect();
        assert_eq!(warnings.len(), 2, "one warning a tick:\n{output}");
        for (warning, age) in warnings.into_iter().zip([120, 150]) {
            assert!(warning.contains("WARN"), "{warning}");
            for field in [
                "deposit_id=0".to_owned(),
                format!("message_id={}", "ab".repeat(32)),
                format!("wallet={WALLET}"),
                format!("age_secs={age}"),
                "is not in this node's index".to_owned(),
            ] {
                assert!(warning.contains(&field), "missing {field}: {warning}");
            }
        }
        let rendered = metrics.render();
        assert_eq!(
            gauge(&rendered, "deposit_relayer_wallet_attempts_open").as_deref(),
            Some("1"),
            "{rendered}"
        );
        assert_eq!(
            gauge(&rendered, "deposit_relayer_wallet_deposits").as_deref(),
            Some("1"),
            "{rendered}"
        );
        // Deposit 5's entry only keeps its log: it is not being retried.
        assert_eq!(
            gauge(&rendered, "deposit_relayer_outstanding_deposits").as_deref(),
            Some("1"),
            "{rendered}"
        );
        drop(r);

        // With the wallet configured, a new deposit's send is counted.
        source.insert(wallet_deposit(6));
        let mut r = Relayer::new(
            cfg,
            source,
            Arc::new(MockWitnessBuilder::new()),
            Arc::new(MockAnSubmitter::accepting()),
        )
        .unwrap()
        .with_clock(|| NOW)
        .with_wallet(wallet, 20);
        for _ in 0..4 {
            r.tick().await.unwrap();
        }
        assert!(r.state().open_wallet_attempt(6).is_some());
        let rendered = metrics.render();
        assert_eq!(
            gauge(&rendered, "deposit_relayer_wallet_sends_total").as_deref(),
            Some("1"),
            "{rendered}"
        );
        assert_eq!(
            gauge(&rendered, "deposit_relayer_wallet_attempts_open").as_deref(),
            Some("2"),
            "{rendered}"
        );
        assert_eq!(
            gauge(&rendered, "deposit_relayer_wallet_deposits").as_deref(),
            Some("0"),
            "{rendered}"
        );
    }
    .with_subscriber(subscriber)
    .await;
}
