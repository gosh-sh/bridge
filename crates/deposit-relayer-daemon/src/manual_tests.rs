//! `prove-one` and `finalize-one` against the scripted wallet of
//! `wallet::fake` and a scripted external sender: what each command reads,
//! what it sends and what it reports, on witnesses built from synthetic
//! blocks that verify.

use std::{collections::VecDeque, sync::Mutex};

use acki_nacki_interface::types::TxHash;
use alloy::primitives::{keccak256, Address, Bloom, Bytes, B256, U256, U64};
use deposit_receipt::{receipt_proof, RpcLog, RpcReceipt, DEPOSIT_TOPIC0, MAX_MESSAGE_BASE64};
use tempfile::tempdir;

use super::*;
use crate::{
    wallet::{
        fake::{identity_arg, witness_arg, FakeWalletIo, FakeWalletRead, FAKE_EXPIRE_UNIX},
        BridgeTx, Callback, CallbackOutcome, LocalRun, RecoveryDetails, SendAnswer, Settled,
        USDC_ECC_ID,
    },
    witness::MockWitnessBuilder,
};

const CHAIN_ID: u64 = 421_614;
const EVM_BRIDGE: Address = Address::repeat_byte(0x42);
const EVM_TOKEN: Address = Address::repeat_byte(0x55);
/// What the deposits of the synthetic blocks carry.
const AMOUNT: u64 = 1_000_000;
const RECIPIENT: u64 = 0x77;
const WALLET: &str = "0:aa::bb";
const WALLET_TX: TxHash = [0x11; 32];
const BRIDGE_TX: TxHash = [0x22; 32];
/// With the mock's 600-byte header and one 100-byte proof node, a log index
/// of 250 puts the estimate at 533,100 gas: over what an external message may
/// spend, well within a transaction; 6,000 is over a transaction's gas.
const WALLET_LOG: u64 = 250;
const TOO_MUCH_LOG: u64 = 6_000;

fn word(v: u64) -> B256 {
    B256::left_padding_from(&v.to_be_bytes())
}

/// The EVM bridge's `Deposit` of `deposit_id`: amount, recipient, timestamp
/// and token.
fn deposit_log(deposit_id: u64, amount: u64, recipient: u64) -> RpcLog {
    RpcLog {
        address: EVM_BRIDGE,
        topics: vec![DEPOSIT_TOPIC0, word(deposit_id), word(0xab)],
        data: [
            word(amount),
            word(recipient),
            word(1_760_000_000),
            B256::left_padding_from(EVM_TOKEN.as_slice()),
        ]
        .map(|w| w.0)
        .concat()
        .into(),
    }
}

fn transfer_log() -> RpcLog {
    RpcLog {
        address: Address::repeat_byte(0x7a),
        topics: vec![
            keccak256("Transfer(address,address,uint256)"),
            word(1),
            word(2),
        ],
        data: word(AMOUNT).to_vec().into(),
    }
}

/// Another event of the EVM bridge itself.
fn other_bridge_event() -> RpcLog {
    RpcLog {
        address: EVM_BRIDGE,
        topics: vec![keccak256("Other(uint256)"), word(7)],
        data: word(1).to_vec().into(),
    }
}

fn receipt(logs: Vec<RpcLog>) -> Vec<u8> {
    RpcReceipt {
        ty: Some(U64::from(2)),
        status: Some(U64::from(1)),
        cumulative_gas_used: U64::from(50_000),
        logs_bloom: Bloom::ZERO,
        logs,
        transaction_hash: B256::ZERO,
        transaction_index: U64::ZERO,
        block_hash: B256::ZERO,
        deposit_nonce: None,
        deposit_receipt_version: None,
    }
    .trie_value()
}

fn header(number: u64, receipts_root: B256) -> Vec<u8> {
    alloy::rlp::encode(&alloy::consensus::Header {
        number,
        receipts_root,
        ..Default::default()
    })
}

/// The witness of log `log_index` of transaction 17 in block `number` of 40
/// transactions, whose receipt holds `logs`: the proof is three nodes.
fn block_witness(logs: Vec<RpcLog>, log_index: u16, number: u64) -> DepositWitness {
    let values: Vec<Vec<u8>> = (0..40)
        .map(|i| {
            if i == 17 {
                receipt(logs.clone())
            } else {
                receipt(vec![transfer_log()])
            }
        })
        .collect();
    let (root, receipt_proof) = receipt_proof(&values, 17);
    let header = header(number, root);
    DepositWitness {
        chain_id: CHAIN_ID,
        block_number: number,
        block_hash: keccak256(&header),
        header: header.into(),
        tx_index: 17,
        receipt_proof,
        log_index,
    }
}

/// Deposit `deposit_id`, after one transfer in its receipt: an external
/// message carries it.
fn external_witness(deposit_id: u64) -> DepositWitness {
    let w = block_witness(
        vec![transfer_log(), deposit_log(deposit_id, AMOUNT, RECIPIENT)],
        1,
        9_000_000,
    );
    assert_eq!(w.gas_path(), GasPath::External);
    w
}

/// Deposit `deposit_id`, after 250 transfers in its receipt: only a wallet
/// can send it.
fn wallet_witness(deposit_id: u64) -> DepositWitness {
    let mut logs = vec![transfer_log(); 250];
    logs.push(deposit_log(deposit_id, AMOUNT, RECIPIENT));
    let w = block_witness(logs, 250, 9_000_000);
    assert_eq!(w.gas_path(), GasPath::Wallet, "{}", w.estimated_gas());
    w
}

/// Deposit `deposit_id`, after 6,000 empty logs in its receipt: its check
/// takes more gas than a transaction may spend.
fn too_much_witness(deposit_id: u64) -> DepositWitness {
    let empty = RpcLog {
        address: Address::repeat_byte(0x7a),
        topics: vec![],
        data: Default::default(),
    };
    let mut logs = vec![empty; 6_000];
    logs.push(deposit_log(deposit_id, AMOUNT, RECIPIENT));
    let w = block_witness(logs, 6_000, 9_000_000);
    assert_eq!(w.gas_path(), GasPath::TooMuch, "{}", w.estimated_gas());
    w
}

/// How the fakes record deposit `deposit_id` of [`EVM_BRIDGE`].
fn deposit_arg(deposit_id: u64) -> String {
    identity_arg(&DepositIdentity {
        deposit_id: U256::from(deposit_id),
        contract_addr: U256::from_be_slice(EVM_BRIDGE.as_slice()),
        chain_id: U256::from(CHAIN_ID),
    })
}

/// The voucher's callback for `deposit_id`, carrying what the bridge proved:
/// [`AMOUNT`] to [`RECIPIENT`].
fn callback(deposit_id: u64, success: bool) -> Callback {
    Callback {
        outcome: if success {
            CallbackOutcome::Paid
        } else {
            CallbackOutcome::Failed
        },
        details: RecoveryDetails {
            chain_id: CHAIN_ID,
            evm_bridge: EVM_BRIDGE,
            deposit_id,
            recipient: format!("0:{:064x}", RECIPIENT),
            amount: u128::from(AMOUNT),
            evm_token: EVM_TOKEN,
            token_id: Some(USDC_ECC_ID),
            callback_tx: Some("cc".repeat(32)),
            callback_exit_code: Some(235),
        },
    }
}

/// The deposit's voucher exists and its callback was found, successful or
/// not.
fn voucher_found(read: &FakeWalletRead, deposit_id: u64, success: bool) {
    read.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(deposit_id, success))));
}

/// The node takes the wallet's message, the wallet's and the bridge's
/// transactions show, and the voucher's callback credits.
fn wallet_send_credits(io: &FakeWalletIo) {
    io.answer_send(SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    })
    .answer_await_sent(Ok(Some(WALLET_TX)))
    .answer_bridge_tx(Ok(Some(BridgeTx {
        hash: BRIDGE_TX,
        aborted: false,
        exit_code: Some(0),
    })))
    .answer_settle(Ok(Some(Settled::Credited)));
}

/// A scripted external sender. Each call is recorded; `submit` answers what
/// was scripted, in order, then repeats the last answer, and before any is
/// scripted answers a send that is not settled. The message is 1,000
/// characters long and the block not accepted until a test says otherwise.
struct FakeExternal {
    calls: Mutex<Vec<String>>,
    len: Mutex<Result<usize, &'static str>>,
    submits: Mutex<VecDeque<Result<SubmitOutcome, &'static str>>>,
    accepted: Mutex<Result<bool, &'static str>>,
}

impl FakeExternal {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            len: Mutex::new(Ok(1_000)),
            submits: Mutex::new(VecDeque::new()),
            accepted: Mutex::new(Ok(false)),
        }
    }

    fn message_len(self, len: Result<usize, &'static str>) -> Self {
        *self.len.lock().unwrap() = len;
        self
    }

    fn answer_submit(self, a: Result<SubmitOutcome, &'static str>) -> Self {
        self.submits.lock().unwrap().push_back(a);
        self
    }

    fn block_accepted(self, a: Result<bool, &'static str>) -> Self {
        *self.accepted.lock().unwrap() = a;
        self
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// Names of the methods called, in order.
    fn names(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|c| c.split(' ').next().unwrap_or_default().to_owned())
            .collect()
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

#[async_trait]
impl BridgeChecks for FakeExternal {
    async fn encoded_len(&self, witness: &DepositWitness) -> Result<usize, RelayerError> {
        self.record(format!("encoded_len {}", witness_arg(witness)));
        (*self.len.lock().unwrap()).map_err(|e| RelayerError::AckiNacki(e.to_owned()))
    }

    async fn is_block_accepted(
        &self,
        chain_id: u64,
        block_hash: B256,
    ) -> Result<bool, RelayerError> {
        self.record(format!("is_block_accepted {chain_id} {block_hash}"));
        (*self.accepted.lock().unwrap()).map_err(|e| RelayerError::AckiNacki(e.to_owned()))
    }
}

#[async_trait]
impl ExternalFinalize for FakeExternal {
    async fn submit(&self, witness: &DepositWitness) -> Result<SubmitOutcome, RelayerError> {
        self.record(format!("submit {}", witness_arg(witness)));
        let mut queue = self.submits.lock().unwrap();
        let answer = match queue.len() {
            0 => Ok(SubmitOutcome::Pending {
                reason: "the fake has no scripted answer to submit".to_owned(),
            }),
            1 => queue[0].clone(),
            _ => queue.pop_front().expect("queue is not empty"),
        };
        answer.map_err(|e| RelayerError::AckiNacki(e.to_owned()))
    }
}

/// What the clock of `finalize-one` reads in these tests: two minutes before
/// the fake wallet's messages expire.
const NOW: u64 = FAKE_EXPIRE_UNIX - 120;

fn now() -> u64 {
    NOW
}

/// How long `finalize-one` looks for the outcome of a send in these tests:
/// what the command is given by default, as the external path is.
const CONFIRM_TIMEOUT_SECS: u64 = 60;

/// `finalize-one` with a signer of its own, `external`.
async fn run(
    witness: &DepositWitness,
    read: &dyn WalletRead,
    wallet: Option<&dyn WalletIo>,
    external: &FakeExternal,
) -> Result<FinalizeOneOutcome, RelayerError> {
    finalize_one(
        witness,
        read,
        wallet,
        External::Sender(external),
        now,
        CONFIRM_TIMEOUT_SECS,
    )
    .await
}

/// `finalize-one` without a signer: `checks` only reads and measures.
async fn run_unsigned(
    witness: &DepositWitness,
    read: &dyn WalletRead,
    wallet: Option<&dyn WalletIo>,
    checks: &FakeExternal,
) -> Result<FinalizeOneOutcome, RelayerError> {
    finalize_one(
        witness,
        read,
        wallet,
        External::ChecksOnly(checks),
        now,
        CONFIRM_TIMEOUT_SECS,
    )
    .await
}

fn credited() -> SubmitOutcome {
    SubmitOutcome::Finalized {
        tx_hash: Some(BRIDGE_TX),
    }
}

/// No voucher when it is checked; after this run's external send, the
/// deposit's voucher with its callback found and successful.
fn voucher_credited_after_the_send(read: &FakeWalletRead, deposit_id: u64) {
    read.answer_voucher_active(Ok(false))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(deposit_id, true))));
}

fn text(e: &RelayerError) -> String {
    e.to_string()
}

/// The error of a failed callback: [`flow::recovery_message`] as it is, built
/// from the callback's details.
fn needs_owner(e: &RelayerError, deposit_id: u64) -> bool {
    matches!(e, RelayerError::NeedsOwner(t)
        if *t == flow::recovery_message(&callback(deposit_id, false).details))
}

/// No call that sends: no external submit, nothing signed or handed to the
/// node from the wallet.
fn sent_nothing(external: &FakeExternal, io: Option<&FakeWalletIo>) {
    assert!(
        !external.names().contains(&"submit".to_owned()),
        "{:?}",
        external.calls()
    );
    if let Some(io) = io {
        assert!(
            !io.calls().iter().any(|c| *c == "sign" || *c == "send"),
            "{:?}",
            io.calls()
        );
    }
}

fn mock_event(deposit_id: u64, log_index: u64) -> DepositEvent {
    DepositEvent {
        deposit_id,
        token: Address::repeat_byte(0x7c),
        sender: Address::repeat_byte(0x11),
        amount: U256::from(1_000_001u64),
        an_account: B256::repeat_byte(0x33),
        timestamp: U256::from(1_700_000_000u64),
        tx_hash: B256::repeat_byte(0xaa),
        log_index,
        block_number: 100 + deposit_id,
        block_hash: B256::repeat_byte(0xcd),
        source_contract: Address::repeat_byte(0x22),
        source_chain_id: 1,
    }
}

// ─────────────────────────────────────────────────────────────────────
// prove-one
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn prove_one_writes_a_wallet_path_witness_and_names_the_value() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("out");
    let event = mock_event(3, WALLET_LOG);
    let expected = MockWitnessBuilder::new().witness_for(&event);
    assert_eq!(expected.gas_path(), GasPath::Wallet);

    let proved = prove_one(&MockWitnessBuilder::new(), &event, &out)
        .await
        .unwrap();
    assert_eq!(proved.path, out.join(WITNESS_FILE_NAME));
    assert_eq!(proved.witness, expected);
    let written: DepositWitness =
        serde_json::from_slice(&std::fs::read(out.join(WITNESS_FILE_NAME)).unwrap()).unwrap();
    assert_eq!(written, expected);
    assert_eq!(read_witness(&out).unwrap(), expected);

    let hint = proved.wallet_hint().expect("a wallet-path witness says so");
    let value = expected.wallet_value();
    assert!(hint.contains(&format!("{value} nano-shell")), "{hint}");
    assert!(
        hint.contains(&format!("finalize-one --bundle-dir {}", out.display()))
            && hint.contains("--an-wallet <dapp_id::account_id> --an-wallet-keys <keys.json>")
            && hint.contains("needs no --an-keys-path or --an-sender"),
        "{hint}"
    );
    assert!(hint.contains("whoever sends it"), "{hint}");
}

#[tokio::test]
async fn prove_one_refuses_only_what_one_transaction_cannot_check() {
    let dir = tempdir().unwrap();
    // An external message carries it.
    let external = mock_event(1, 2);
    // Its external message would be over what a node takes: prove-one does
    // not build that message, and does not judge its length.
    let long = mock_event(2, 2);
    let long_builder = MockWitnessBuilder::with_header_len(60_000);
    assert_eq!(
        long_builder.witness_for(&long).gas_path(),
        GasPath::External
    );
    assert!(long_builder.witness_for(&long).payload_len() * 4 / 3 > MAX_MESSAGE_BASE64);
    // Only a wallet can send it.
    let wallet = mock_event(3, WALLET_LOG);
    for (name, builder, event, hint) in [
        ("external", MockWitnessBuilder::new(), &external, false),
        ("long", long_builder, &long, false),
        ("wallet", MockWitnessBuilder::new(), &wallet, true),
    ] {
        let out = dir.path().join(name);
        let proved = prove_one(&builder, event, &out).await.unwrap();
        assert_eq!(
            read_witness(&out).unwrap(),
            builder.witness_for(event),
            "{name}"
        );
        assert_eq!(proved.wallet_hint().is_some(), hint, "{name}");
    }

    // Over a transaction's gas: refused, and nothing is written.
    let too_much = mock_event(4, TOO_MUCH_LOG);
    assert_eq!(
        MockWitnessBuilder::new().witness_for(&too_much).gas_path(),
        GasPath::TooMuch
    );
    let out = dir.path().join("too-much");
    let err = prove_one(&MockWitnessBuilder::new(), &too_much, &out)
        .await
        .unwrap_err();
    assert!(matches!(err, RelayerError::Unprovable(_)), "{err:?}");
    assert!(text(&err).contains("a transaction may spend"), "{err}");
    assert!(!out.join(WITNESS_FILE_NAME).exists());
}

// ─────────────────────────────────────────────────────────────────────
// finalize-one: the wallet
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn finalize_one_refuses_a_wallet_path_witness_without_the_wallet_flags() {
    let w = wallet_witness(8);
    let read = FakeWalletRead::new();
    let external = FakeExternal::new();
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(matches!(err, RelayerError::NeedsWallet(_)), "{err:?}");
    let t = text(&err);
    assert!(
        t.contains("--an-wallet <dapp_id::account_id>") && t.contains("--an-wallet-keys"),
        "{t}"
    );
    assert!(
        t.contains(&format!("{} nano-shell", w.wallet_value())),
        "{t}"
    );
    assert_eq!(read.args("voucher_active"), [deposit_arg(8)]);
    assert_eq!(external.names(), ["encoded_len"]);
    sent_nothing(&external, None);
}

#[tokio::test]
async fn finalize_one_sends_from_the_wallet_after_the_same_checks() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    wallet_send_credits(&io);
    let external = FakeExternal::new();
    let outcome = run(&w, &io, Some(&io), &external).await.unwrap();
    assert_eq!(outcome, FinalizeOneOutcome::Credited {
        tx: Some(BRIDGE_TX)
    });
    // The voucher, then the checks of the daemon's send in their order, the
    // send and what it led to.
    assert_eq!(io.calls(), [
        "voucher_active",
        "voucher_active",
        "dry_run_bridge",
        "sign",
        "dry_run_wallet",
        "send",
        "await_sent",
        "bridge_tx",
        "settle",
    ]);
    assert_eq!(io.args("voucher_active"), [deposit_arg(8), deposit_arg(8)]);
    assert_eq!(io.args("dry_run_bridge"), [format!(
        "{} {}",
        w.wallet_value(),
        witness_arg(&w)
    )]);
    assert_eq!(io.sent_message_ids().len(), 1);
    // The external message is measured before anything is run or signed,
    // and never sent.
    assert_eq!(external.names(), ["encoded_len"]);

    // A bridge that refuses the call in its local run gets nothing from the
    // wallet.
    let io = FakeWalletIo::new(WALLET);
    io.answer_dry_run_bridge(Ok(LocalRun {
        ok: false,
        exit_code: Some(224),
        refusal: None,
    }));
    let external = FakeExternal::new();
    let err = run(&w, &io, Some(&io), &external).await.unwrap_err();
    assert!(matches!(err, RelayerError::AnRejected(_)), "{err:?}");
    assert!(text(&err).contains("ERR_UNKNOWN_BLOCK"), "{err}");
    sent_nothing(&external, Some(&io));
}

#[tokio::test]
async fn on_the_wallet_path_an_unreadable_voucher_stops_the_command() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    io.answer_voucher_active(Err("the node does not answer"));
    let external = FakeExternal::new();
    let err = run(&w, &io, Some(&io), &external).await.unwrap_err();
    let t = text(&err);
    assert!(
        t.contains("could not be read") && t.contains("the node does not answer"),
        "{t}"
    );
    assert_eq!(io.calls(), ["voucher_active"]);
    assert!(external.calls().is_empty(), "{:?}", external.calls());
}

#[tokio::test]
async fn a_wallet_send_refused_not_taken_or_in_doubt_says_when_finalize_one_may_run_again() {
    let w = wallet_witness(8);
    for (name, answer, await_sent) in [
        (
            "refused",
            SendAnswer::WalletRefused {
                reason: "exit code 40".to_owned(),
            },
            None,
        ),
        (
            "not taken",
            SendAnswer::NotTaken {
                reason: "QUEUE_OVERFLOW".to_owned(),
            },
            None,
        ),
        (
            "in doubt",
            SendAnswer::InDoubt {
                reason: "MESSAGE_EXPIRED".to_owned(),
            },
            None,
        ),
        (
            "not shown",
            SendAnswer::Accepted {
                tx_hash: "ee".repeat(32),
            },
            Some(Ok(None)),
        ),
    ] {
        let io = FakeWalletIo::new(WALLET);
        io.answer_send(answer);
        if let Some(a) = await_sent {
            io.answer_await_sent(a);
        }
        let external = FakeExternal::new();
        let err = run(&w, &io, Some(&io), &external).await.unwrap_err();
        let t = text(&err);
        let id = &io.sent_message_ids()[0];
        assert_eq!(io.sent_message_ids().len(), 1, "{name}");
        assert!(t.contains(id.as_str()), "{name}: {t}");
        assert!(
            t.contains(&FAKE_EXPIRE_UNIX.to_string())
                && t.contains(&(FAKE_EXPIRE_UNIX + 60).to_string()),
            "{name}: {t}"
        );
        // The clock reads two minutes before the message expires.
        assert!(
            t.contains(&format!(
                "unix time {FAKE_EXPIRE_UNIX}, in about 120 seconds"
            )) && t.contains(&format!(
                "unix time {}, in about 180 seconds",
                FAKE_EXPIRE_UNIX + 60
            )),
            "{name}: {t}"
        );
        assert!(
            t.contains("do not run finalize-one for this deposit again before"),
            "{name}: {t}"
        );
        assert!(
            t.contains("reads the deposit's voucher before it sends anything"),
            "{name}: {t}"
        );
        assert!(!t.contains("credited"), "{name}: {t}");
    }
}

/// The node took the message and the wallet's transaction showed: what it led
/// to is looked at again every [`SETTLE_POLL`] while it is in doubt, as the
/// external path follows its own send, and the first answer not in doubt is
/// the command's.
#[tokio::test(start_paused = true)]
async fn a_wallet_send_whose_outcome_shows_late_is_waited_for() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    io.answer_send(SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    })
    .answer_await_sent(Ok(Some(WALLET_TX)))
    .answer_bridge_tx(Ok(None))
    .answer_bridge_tx(Ok(None))
    .answer_bridge_tx(Ok(Some(bridge_exited(0))))
    .answer_settle(Ok(Some(Settled::Credited)));
    let started = tokio::time::Instant::now();
    let outcome = run(&w, &io, Some(&io), &FakeExternal::new()).await;
    assert_eq!(outcome.unwrap(), FinalizeOneOutcome::Credited {
        tx: Some(BRIDGE_TX)
    });
    assert_eq!(io.args("bridge_tx").len(), 3);
    assert_eq!(started.elapsed(), 2 * SETTLE_POLL);
    assert_eq!(io.sent_message_ids().len(), 1);
}

/// Reads that answer slowly do not stretch the settle time: neither a read
/// under way nor the pause before the next one runs past it, and the command
/// ends when it is over, the outcome not confirmed.
#[tokio::test(start_paused = true)]
async fn slow_reads_end_the_wait_for_a_wallet_send_at_the_settle_time() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    io.answer_send(SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    })
    .answer_await_sent(Ok(Some(WALLET_TX)));
    // 7 seconds a read and 2 between them: the eighth look starts at 63 s,
    // and the seventh, which ends at 61 s, would run past the 60 s too.
    io.answer_after(std::time::Duration::from_secs(7));
    let started = tokio::time::Instant::now();
    let err = run(&w, &io, Some(&io), &FakeExternal::new())
        .await
        .unwrap_err();
    assert_eq!(
        started.elapsed(),
        std::time::Duration::from_secs(CONFIRM_TIMEOUT_SECS)
    );
    assert_eq!(io.args("bridge_tx").len(), 7);
    let t = text(&err);
    assert!(
        t.contains("is not settled") && t.contains("The credit is not confirmed"),
        "{t}"
    );
    assert_eq!(io.sent_message_ids().len(), 1);
}

/// What the wallet's message led to stays out of sight for the whole settle
/// time: the command ends non-zero, says the wallet sent the message and to run
/// it again later, and sends nothing more.
#[tokio::test(start_paused = true)]
async fn a_wallet_send_whose_outcome_stays_out_of_sight_ends_after_the_settle_time() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    io.answer_send(SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    })
    .answer_await_sent(Ok(Some(WALLET_TX)));
    let started = tokio::time::Instant::now();
    let err = run(&w, &io, Some(&io), &FakeExternal::new())
        .await
        .unwrap_err();
    assert_eq!(
        started.elapsed(),
        std::time::Duration::from_secs(CONFIRM_TIMEOUT_SECS)
    );
    let looks = CONFIRM_TIMEOUT_SECS / SETTLE_POLL.as_secs() + 1;
    assert_eq!(io.args("bridge_tx").len() as u64, looks);
    let t = text(&err);
    let id = &io.sent_message_ids()[0];
    assert!(
        t.contains(&format!("the wallet sent message {id}"))
            && t.contains(&hex::encode(WALLET_TX))
            && t.contains("is not settled"),
        "{t}"
    );
    assert!(
        t.contains("The credit is not confirmed")
            && t.contains("Run finalize-one again later")
            && t.contains("reads the deposit's voucher before it sends anything"),
        "{t}"
    );
    assert!(!t.contains("do not run finalize-one"), "{t}");
    assert!(!t.contains("is credited"), "{t}");
    assert_eq!(io.sent_message_ids().len(), 1);
}

/// Once the wallet's transaction showed, the message has run: a read that
/// fails while following it is not a message that may still run, and the
/// error does not ask to wait for its expiry.
#[tokio::test(start_paused = true)]
async fn a_read_that_fails_after_the_wallets_transaction_showed_does_not_wait_for_expiry() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    io.answer_send(SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    })
    .answer_await_sent(Ok(Some(WALLET_TX)))
    .answer_bridge_tx(Err("the index is down"));
    let t = text(
        &run(&w, &io, Some(&io), &FakeExternal::new())
            .await
            .unwrap_err(),
    );
    let id = &io.sent_message_ids()[0];
    assert!(
        t.contains(&format!("the wallet sent message {id}"))
            && t.contains(&hex::encode(WALLET_TX))
            && t.contains("the index is down")
            && t.contains("Run finalize-one again later"),
        "{t}"
    );
    assert!(!t.contains("do not run finalize-one"), "{t}");
    assert!(!t.contains("may still run"), "{t}");
}

/// Two reads that disagree leave the outcome in doubt; the error names the
/// disagreement and does not call it something not visible yet.
#[tokio::test(start_paused = true)]
async fn a_wallet_send_whose_reads_disagree_says_so_after_the_settle_time() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    io.answer_send(SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    })
    .answer_await_sent(Ok(Some(WALLET_TX)))
    .answer_bridge_tx(Ok(Some(BridgeTx {
        hash: BRIDGE_TX,
        aborted: false,
        exit_code: Some(0),
    })))
    .answer_settle(Ok(Some(Settled::CallbackFailed)))
    // No voucher at the start and in the checks before the send; then one
    // whose callback reads as successful.
    .answer_voucher_active(Ok(false))
    .answer_voucher_active(Ok(false))
    .answer_voucher_active(Ok(true))
    .answer_voucher_callback(Ok(Some(callback(8, true))));
    let t = text(
        &run(&w, &io, Some(&io), &FakeExternal::new())
            .await
            .unwrap_err(),
    );
    assert!(
        t.contains("shows a voucher whose callback failed")
            && t.contains("the voucher's callback reads as successful"),
        "{t}"
    );
    assert!(!t.contains("not visible yet"), "{t}");
}

/// A wallet's transaction that did not show is not waited for: the message may
/// still run until it expires, and the command says when it may run again.
#[tokio::test(start_paused = true)]
async fn a_wallet_send_whose_own_transaction_did_not_show_is_not_waited_for() {
    let w = wallet_witness(8);
    for (name, answer, await_sent) in [
        (
            "not shown",
            SendAnswer::Accepted {
                tx_hash: "ee".repeat(32),
            },
            Some(Ok(None)),
        ),
        (
            "in doubt",
            SendAnswer::InDoubt {
                reason: "MESSAGE_EXPIRED".to_owned(),
            },
            None,
        ),
    ] {
        let io = FakeWalletIo::new(WALLET);
        io.answer_send(answer);
        if let Some(a) = await_sent {
            io.answer_await_sent(a);
        }
        let started = tokio::time::Instant::now();
        let err = run(&w, &io, Some(&io), &FakeExternal::new())
            .await
            .unwrap_err();
        assert_eq!(started.elapsed(), std::time::Duration::ZERO, "{name}");
        assert!(io.args("bridge_tx").is_empty(), "{name}: {:?}", io.calls());
        assert!(
            text(&err).contains("do not run finalize-one for this deposit again before"),
            "{name}: {err}"
        );
        assert_eq!(io.sent_message_ids().len(), 1, "{name}");
    }
}

// ─────────────────────────────────────────────────────────────────────
// finalize-one: an existing voucher
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_second_finalize_one_after_the_credit_succeeds_without_sending() {
    // The external path.
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    voucher_found(&read, 7, true);
    let external = FakeExternal::new().block_accepted(Ok(true));
    assert_eq!(
        run(&w, &read, None, &external).await.unwrap(),
        FinalizeOneOutcome::AlreadyCredited
    );
    assert_eq!(external.calls(), [format!(
        "is_block_accepted {CHAIN_ID} {}",
        w.block_hash
    )]);
    assert_eq!(read.calls(), ["voucher_active", "voucher_callback"]);

    // The wallet path, with the wallet and without it.
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    voucher_found(&io, 8, true);
    let external = FakeExternal::new().block_accepted(Ok(true));
    assert_eq!(
        run(&w, &io, Some(&io), &external).await.unwrap(),
        FinalizeOneOutcome::AlreadyCredited
    );
    assert_eq!(io.calls(), ["voucher_active", "voucher_callback"]);
    sent_nothing(&external, Some(&io));

    let read = FakeWalletRead::new();
    voucher_found(&read, 8, true);
    let external = FakeExternal::new().block_accepted(Ok(true));
    assert_eq!(
        run(&w, &read, None, &external).await.unwrap(),
        FinalizeOneOutcome::AlreadyCredited
    );
    sent_nothing(&external, None);
}

#[tokio::test]
async fn finalize_one_after_a_failed_callback_neither_sends_nor_succeeds() {
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    voucher_found(&read, 7, false);
    let external = FakeExternal::new().block_accepted(Ok(true));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(needs_owner(&err, 7), "{err:?}");
    sent_nothing(&external, None);

    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    voucher_found(&io, 8, false);
    let external = FakeExternal::new().block_accepted(Ok(true));
    let err = run(&w, &io, Some(&io), &external).await.unwrap_err();
    assert!(needs_owner(&err, 8), "{err:?}");
    assert_eq!(io.calls(), ["voucher_active", "voucher_callback"]);
    sent_nothing(&external, Some(&io));
}

/// The bridge released the deposit's voucher: nothing was credited, the
/// owner has nothing to pay by hand, and the deposit is sent again once the
/// voucher is gone and the bridge can pay it.
#[tokio::test]
async fn finalize_one_on_a_released_voucher_neither_sends_nor_succeeds() {
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    read.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(Callback {
            outcome: CallbackOutcome::Released,
            details: callback(7, true).details,
        })));
    let external = FakeExternal::new().block_accepted(Ok(true));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(!matches!(err, RelayerError::NeedsOwner(_)), "{err:?}");
    let t = text(&err);
    assert!(
        t.contains("released its voucher") && t.contains("Nothing was credited"),
        "{t}"
    );
    sent_nothing(&external, None);
}

#[tokio::test]
async fn finalize_one_repeats_the_same_message_for_a_failed_callback() {
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    voucher_found(&read, 7, false);
    let external = FakeExternal::new();
    let first = run(&w, &read, None, &external).await.unwrap_err();
    let second = run(&w, &read, None, &external).await.unwrap_err();
    assert_eq!(text(&first), text(&second));
    assert!(needs_owner(&second, 7), "{second:?}");
    // A recovery mint does not record the deposit: the text cannot tell a
    // deposit paid out by hand from one that is not, and says to look first.
    assert!(
        text(&second).contains(
            "Before minting, check the record of recovery mints for an earlier manual payout of \
             this deposit"
        ),
        "{second}"
    );
    sent_nothing(&external, None);
}

#[tokio::test]
async fn a_credited_voucher_with_an_unaccepted_block_is_an_error() {
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    voucher_found(&read, 7, true);
    let external = FakeExternal::new().block_accepted(Ok(false));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    let t = text(&err);
    assert!(
        t.contains("does not accept the witness's block") && t.contains(&w.block_hash.to_string()),
        "{t}"
    );
    assert!(!t.contains("is credited"), "{t}");
    // A witness made again does not help a deposit whose block the bridge no
    // longer accepts: the text says so, and where the credit shows instead.
    assert!(
        t.contains("may no longer accept the block of an old deposit")
            && t.contains("cannot confirm the credit from a file")
            && t.contains("the voucher's callback, which succeeded, is what shows it"),
        "{t}"
    );
    sent_nothing(&external, None);

    // A block whose acceptance cannot be read confirms nothing either.
    let external = FakeExternal::new().block_accepted(Err("the getter failed"));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(text(&err).contains("the getter failed"), "{err}");
    sent_nothing(&external, None);
}

// ─────────────────────────────────────────────────────────────────────
// finalize-one: a file that is not what it says
// ─────────────────────────────────────────────────────────────────────

/// Nothing is read from Acki Nacki for a witness that does not verify.
fn refused_unread(w: &DepositWitness, what: &str) -> impl std::future::Future<Output = ()> {
    let w = w.clone();
    let what = what.to_owned();
    async move {
        let read = FakeWalletRead::new();
        voucher_found(&read, 7, true);
        let io = FakeWalletIo::new(WALLET);
        voucher_found(&io, 7, true);
        let external = FakeExternal::new().block_accepted(Ok(true));
        for wallet in [None, Some(&io as &dyn WalletIo)] {
            let err = run(&w, &read, wallet, &external).await.unwrap_err();
            assert!(
                text(&err).contains("does not prove a deposit"),
                "{what}: {err}"
            );
        }
        assert!(read.calls().is_empty(), "{what}: {:?}", read.calls());
        assert!(io.calls().is_empty(), "{what}: {:?}", io.calls());
        assert!(
            external.calls().is_empty(),
            "{what}: {:?}",
            external.calls()
        );
    }
}

#[tokio::test]
async fn a_changed_tx_index_in_a_credited_file_is_an_error_and_sends_nothing() {
    let w = external_witness(7);
    // The file as it is: credited already.
    let read = FakeWalletRead::new();
    voucher_found(&read, 7, true);
    let external = FakeExternal::new().block_accepted(Ok(true));
    assert_eq!(
        run(&w, &read, None, &external).await.unwrap(),
        FinalizeOneOutcome::AlreadyCredited
    );

    for tx_index in [16, 18, 0, 255] {
        let changed = DepositWitness {
            tx_index,
            ..w.clone()
        };
        refused_unread(&changed, &format!("tx_index {tx_index}")).await;
    }
    // A header that hashes to its block hash, of another receipts root.
    let other = header(9_000_000, keccak256("another root"));
    let changed = DepositWitness {
        block_hash: keccak256(&other),
        header: other.into(),
        ..w.clone()
    };
    refused_unread(&changed, "header").await;
    // A proof node one bit off.
    let mut changed = w.clone();
    let leaf = changed.receipt_proof.last_mut().unwrap();
    let mut bytes = leaf.to_vec();
    let at = bytes.len() - 1;
    bytes[at] ^= 1;
    *leaf = Bytes::from(bytes);
    refused_unread(&changed, "node").await;
}

#[tokio::test]
async fn a_changed_log_index_to_another_event_is_an_error() {
    let w = block_witness(
        vec![
            transfer_log(),
            deposit_log(7, AMOUNT, RECIPIENT),
            other_bridge_event(),
        ],
        1,
        9_000_000,
    );
    assert!(w.verify().is_ok());
    // A transfer, another event of the bridge, and past the end.
    for log_index in [0, 2, 3, u16::MAX] {
        let changed = DepositWitness {
            log_index,
            ..w.clone()
        };
        refused_unread(&changed, &format!("log {log_index}")).await;
    }
}

#[tokio::test]
async fn a_changed_log_index_to_the_receipts_second_deposit_works_on_that_deposit() {
    let logs = vec![
        deposit_log(7, AMOUNT, RECIPIENT),
        transfer_log(),
        deposit_log(9, AMOUNT, RECIPIENT),
    ];
    let first = block_witness(logs, 0, 9_000_000);
    let second = DepositWitness {
        log_index: 2,
        ..first.clone()
    };
    let read = FakeWalletRead::new();
    voucher_credited_after_the_send(&read, 9);
    let external = FakeExternal::new().answer_submit(Ok(credited()));
    assert_eq!(
        run(&second, &read, None, &external).await.unwrap(),
        FinalizeOneOutcome::Credited {
            tx: Some(BRIDGE_TX)
        }
    );
    // Its voucher is the second deposit's, and the message sent carries the
    // second deposit's log.
    assert_eq!(read.args("voucher_active"), [
        deposit_arg(9),
        deposit_arg(9)
    ]);
    assert_eq!(external.calls(), [
        format!("encoded_len {}", witness_arg(&second)),
        format!("submit {}", witness_arg(&second)),
    ]);
}

#[tokio::test]
async fn a_forged_file_with_a_real_deposit_id_gets_the_callbacks_details_not_its_own() {
    // A block of its own, which the bridge does not accept, with the real
    // deposit id and another amount and recipient: it verifies against
    // itself and names the real voucher.
    let forged_amount = 999_000_000;
    let forged_recipient = 0x99;
    let forged = block_witness(
        vec![
            transfer_log(),
            deposit_log(7, forged_amount, forged_recipient),
        ],
        1,
        9_100_000,
    );
    assert!(forged.verify().is_ok());
    let read = FakeWalletRead::new();
    voucher_found(&read, 7, false);
    let external = FakeExternal::new().block_accepted(Ok(false));
    let err = run(&forged, &read, None, &external).await.unwrap_err();
    assert!(needs_owner(&err, 7), "{err:?}");
    let t = text(&err);
    assert!(
        t.contains(&format!("amount {AMOUNT} ")) && t.contains(&format!("0:{:064x}", RECIPIENT)),
        "{t}"
    );
    assert!(
        !t.contains(&forged_amount.to_string())
            && !t.contains(&format!("{:064x}", forged_recipient)),
        "{t}"
    );
    assert_eq!(read.args("voucher_active"), [deposit_arg(7)]);
    sent_nothing(&external, None);
}

// ─────────────────────────────────────────────────────────────────────
// finalize-one: the external path
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_external_path_of_finalize_one_needs_no_wallet_settings() {
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    voucher_credited_after_the_send(&read, 7);
    let external = FakeExternal::new().answer_submit(Ok(credited()));
    assert_eq!(
        run(&w, &read, None, &external).await.unwrap(),
        FinalizeOneOutcome::Credited {
            tx: Some(BRIDGE_TX)
        }
    );
    assert_eq!(read.calls(), [
        "voucher_active",
        "voucher_active",
        "voucher_callback"
    ]);
    assert_eq!(external.names(), ["encoded_len", "submit"]);

    // A wallet given for a deposit an external message carries is not used:
    // only its reader is.
    let io = FakeWalletIo::new(WALLET);
    voucher_credited_after_the_send(&io, 7);
    let external = FakeExternal::new().answer_submit(Ok(credited()));
    run(&w, &io, Some(&io), &external).await.unwrap();
    assert_eq!(io.calls(), [
        "voucher_active",
        "voucher_active",
        "voucher_callback"
    ]);
    assert_eq!(external.names(), ["encoded_len", "submit"]);
}

/// The external path's settling reads a missing abort flag as "not aborted"
/// and a missing exit code as success: a credit by this run's own send is
/// confirmed by the voucher's strict reads, and anything else is a credit not
/// confirmed.
#[tokio::test]
async fn an_external_send_settled_as_finalized_is_a_credit_only_when_its_voucher_confirms_it() {
    let w = external_witness(7);
    type After = fn(&FakeWalletRead);
    let cases: [(&str, After); 4] = [
        ("callback not found", |r| {
            r.answer_voucher_active(Ok(true))
                .answer_voucher_callback(Ok(None));
        }),
        ("no voucher", |r| {
            r.answer_voucher_active(Ok(false));
        }),
        ("callback failed", |r| {
            r.answer_voucher_active(Ok(true))
                .answer_voucher_callback(Ok(Some(callback(7, false))));
        }),
        ("unreadable", |r| {
            r.answer_voucher_active(Err("the node does not answer"));
        }),
    ];
    for (name, after) in cases {
        let read = FakeWalletRead::new();
        // No voucher when it is checked; after the send, as the case says.
        read.answer_voucher_active(Ok(false));
        after(&read);
        let external = FakeExternal::new().answer_submit(Ok(credited()));
        let err = run(&w, &read, None, &external).await.unwrap_err();
        let t = text(&err);
        assert!(
            t.contains("The credit is not confirmed")
                && t.contains("Run finalize-one again later")
                && t.contains("reads the deposit's voucher before it sends anything"),
            "{name}: {t}"
        );
        assert!(!t.contains("is credited"), "{name}: {t}");
        assert_eq!(external.names(), ["encoded_len", "submit"], "{name}");
    }
}

#[tokio::test]
async fn an_external_send_that_meets_exit_51_after_a_failed_callback_is_an_error_with_the_callbacks_details(
) {
    // The voucher's reads in order: none when it is checked, then another
    // sender's voucher, whose callback failed, by the time the bridge ran
    // this run's message.
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    read.answer_voucher_active(Ok(false))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(7, false))));
    let external = FakeExternal::new()
        .answer_submit(Ok(SubmitOutcome::AlreadyFinalized))
        .block_accepted(Ok(true));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(needs_owner(&err, 7), "{err:?}");
    assert_eq!(read.calls(), [
        "voucher_active",
        "voucher_active",
        "voucher_callback"
    ]);
    assert_eq!(external.names(), ["encoded_len", "submit"]);
}

#[tokio::test]
async fn an_external_send_after_an_unreadable_voucher_does_not_report_success_on_exit_51() {
    let w = external_witness(7);
    // The voucher cannot be read before the send; after it, as each case
    // says.
    type After = fn(&FakeWalletRead);
    let cases: [(&str, After); 3] = [
        ("still unreadable", |_| {}),
        ("callback not found", |r| {
            r.answer_voucher_active(Ok(true))
                .answer_voucher_callback(Ok(None));
        }),
        ("no voucher", |r| {
            r.answer_voucher_active(Ok(false));
        }),
    ];
    for (name, after) in cases {
        let read = FakeWalletRead::new();
        read.answer_voucher_active(Err("the node does not answer"));
        after(&read);
        let external = FakeExternal::new()
            .answer_submit(Ok(SubmitOutcome::AlreadyFinalized))
            .block_accepted(Ok(true));
        let err = run(&w, &read, None, &external).await.unwrap_err();
        let t = text(&err);
        assert!(t.contains("not confirmed"), "{name}: {t}");
        assert!(!t.contains("is credited"), "{name}: {t}");
        assert_eq!(external.names(), ["encoded_len", "submit"], "{name}");
    }
}

#[tokio::test]
async fn an_external_refusal_is_an_error_and_one_whose_own_callback_failed_gives_the_callbacks_details(
) {
    let w = external_witness(7);
    // The bridge refused the message: no voucher.
    let read = FakeWalletRead::new();
    let external = FakeExternal::new().answer_submit(Ok(SubmitOutcome::Rejected {
        exit_code: Some(224),
        reason: "ERR_UNKNOWN_BLOCK — the deposit's block is not in the canonical-chain anchor set"
            .to_owned(),
    }));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(matches!(err, RelayerError::AnRejected(_)), "{err:?}");
    assert!(text(&err).contains("ERR_UNKNOWN_BLOCK"), "{err}");

    // This run's message deployed the voucher, and its callback failed.
    let read = FakeWalletRead::new();
    read.answer_voucher_active(Ok(false))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(7, false))));
    let external = FakeExternal::new().answer_submit(Ok(SubmitOutcome::Rejected {
        reason: "confirmDeposit failed (exit_code=Some(235), aborted=true)".to_owned(),
        exit_code: None,
    }));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(needs_owner(&err, 7), "{err:?}");

    // The voucher cannot be read after the refusal: the refusal, and that a
    // next run gives what the owner needs.
    let read = FakeWalletRead::new();
    read.answer_voucher_active(Ok(false))
        .answer_voucher_active(Err("the node does not answer"));
    let external = FakeExternal::new().answer_submit(Ok(SubmitOutcome::Rejected {
        reason: "confirmDeposit failed (exit_code=Some(235), aborted=true)".to_owned(),
        exit_code: None,
    }));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(matches!(err, RelayerError::AnRejected(_)), "{err:?}");
    let t = text(&err);
    assert!(
        t.contains("confirmDeposit failed")
            && t.contains("the node does not answer")
            && t.contains("prints what the bridge owner needs"),
        "{t}"
    );
}

#[tokio::test]
async fn finalize_one_refuses_an_external_message_too_long_for_one_request() {
    let too_long = MAX_MESSAGE_BASE64 + 1;
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    let external = FakeExternal::new()
        .message_len(Ok(too_long))
        .answer_submit(Ok(credited()));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(matches!(err, RelayerError::Unprovable(_)), "{err:?}");
    let t = text(&err);
    assert!(t.contains(&format!("over the {MAX_MESSAGE_BASE64}")), "{t}");
    // No recovery mint is offered: nothing was sent, and the voucher was read
    // and found absent.
    assert!(t.contains(crate::relayer::NOT_SENT_NO_PAYOUT), "{t}");
    assert!(!t.contains("mintAndSend"), "{t}");
    sent_nothing(&external, None);

    // A voucher that could not be read is not said to be unspent.
    let read = FakeWalletRead::new();
    read.answer_voucher_active(Err("the node does not answer"));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    let t = text(&err);
    assert!(
        t.contains(&format!("over the {MAX_MESSAGE_BASE64}")) && !t.contains("is unspent"),
        "{t}"
    );
    assert!(t.contains("do not pay it out by hand"), "{t}");
    sent_nothing(&external, None);

    // A wallet's message is longer still: refused before anything is run or
    // signed.
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    let external = FakeExternal::new().message_len(Ok(too_long));
    let err = run(&w, &io, Some(&io), &external).await.unwrap_err();
    assert!(matches!(err, RelayerError::Unprovable(_)), "{err:?}");
    assert!(
        text(&err).contains(crate::relayer::NOT_SENT_NO_PAYOUT),
        "{err}"
    );
    assert_eq!(io.calls(), ["voucher_active"]);
    sent_nothing(&external, Some(&io));
}

/// A log of `len` bytes that is not the bridge's: it makes the receipt, and
/// the proof's last node, that much longer.
fn long_log(len: usize) -> RpcLog {
    RpcLog {
        address: Address::repeat_byte(0x7a),
        topics: vec![],
        data: vec![0xab; len].into(),
    }
}

/// A receipt too long for any message by its length alone is refused before
/// anything is encoded, on the external path and on the wallet's, whose
/// receipt of 300,000 bytes the encoder could not even encode.
#[tokio::test]
async fn finalize_one_refuses_a_receipt_too_long_for_any_message_before_encoding_anything() {
    let w = block_witness(
        vec![long_log(50_000), deposit_log(7, AMOUNT, RECIPIENT)],
        1,
        9_000_000,
    );
    assert_eq!(w.gas_path(), GasPath::External);
    let read = FakeWalletRead::new();
    let external = FakeExternal::new().answer_submit(Ok(credited()));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(matches!(err, RelayerError::Unprovable(_)), "{err:?}");
    let t = text(&err);
    assert!(
        t.contains("characters in base64") && t.contains(&format!("over the {MAX_MESSAGE_BASE64}")),
        "{t}"
    );
    assert!(t.contains(crate::relayer::NOT_SENT_NO_PAYOUT), "{t}");
    assert!(external.calls().is_empty(), "{:?}", external.calls());

    let w = block_witness(
        vec![long_log(300_000), deposit_log(8, AMOUNT, RECIPIENT)],
        1,
        9_000_000,
    );
    assert_eq!(w.gas_path(), GasPath::Wallet);
    let io = FakeWalletIo::new(WALLET);
    let external = FakeExternal::new();
    let err = run(&w, &io, Some(&io), &external).await.unwrap_err();
    assert!(matches!(err, RelayerError::Unprovable(_)), "{err:?}");
    assert!(
        text(&err).contains(crate::relayer::NOT_SENT_NO_PAYOUT),
        "{err}"
    );
    assert_eq!(io.calls(), ["voucher_active"]);
    assert!(external.calls().is_empty(), "{:?}", external.calls());
}

/// A message that could not be encoded to be measured ends the command with
/// an error that says so, and nothing is sent.
#[tokio::test]
async fn finalize_one_says_nothing_was_sent_when_the_message_cannot_be_encoded() {
    for (w, wallet) in [(external_witness(7), false), (wallet_witness(8), true)] {
        let io = FakeWalletIo::new(WALLET);
        let external = FakeExternal::new()
            .message_len(Err("the encoder failed"))
            .answer_submit(Ok(credited()));
        let err = run(&w, &io, wallet.then_some(&io as &dyn WalletIo), &external)
            .await
            .unwrap_err();
        assert!(!matches!(err, RelayerError::Unprovable(_)), "{err:?}");
        let t = text(&err);
        assert!(
            t.contains("could not be encoded")
                && t.contains("the encoder failed")
                && t.contains("Nothing was sent"),
            "{t}"
        );
        sent_nothing(&external, Some(&io));
    }
}

#[tokio::test]
async fn finalize_one_refuses_what_one_transaction_cannot_check() {
    let w = too_much_witness(8);
    let read = FakeWalletRead::new();
    let io = FakeWalletIo::new(WALLET);
    let external = FakeExternal::new();
    for (read, wallet) in [
        (&read as &dyn WalletRead, None),
        (&io as &dyn WalletRead, Some(&io as &dyn WalletIo)),
    ] {
        let err = run(&w, read, wallet, &external).await.unwrap_err();
        assert!(matches!(err, RelayerError::Unprovable(_)), "{err:?}");
        let t = text(&err);
        assert!(
            t.contains("a transaction may spend") && t.contains(crate::relayer::NOT_SENT_NO_PAYOUT),
            "{t}"
        );
    }
    // The voucher read, and nothing measured, run, signed or sent.
    assert_eq!(read.calls(), ["voucher_active"]);
    assert_eq!(io.calls(), ["voucher_active"]);
    assert!(external.calls().is_empty(), "{:?}", external.calls());
}

// ─────────────────────────────────────────────────────────────────────
// finalize-one: more ends of a send
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_external_send_that_is_pending_or_fails_is_not_a_credit() {
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    let external = FakeExternal::new().answer_submit(Ok(SubmitOutcome::Pending {
        reason: "ERR_PAUSED — the bridge lane is paused (setPaused); retrying until it resumes"
            .to_owned(),
    }));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    let t = text(&err);
    assert!(
        t.contains("the credit is not confirmed: ERR_PAUSED")
            && t.contains("finalize-one does not retry by itself"),
        "{t}"
    );

    let external = FakeExternal::new().answer_submit(Err("connection reset"));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    let t = text(&err);
    assert!(
        t.contains("sending finalizeDeposit failed, or what it led to is not known")
            && t.contains("connection reset")
            && t.contains("The credit is not confirmed"),
        "{t}"
    );
}

#[tokio::test]
async fn an_unreadable_voucher_then_a_failed_callback_on_the_external_path_gives_the_callbacks_details(
) {
    let w = external_witness(7);
    let read = FakeWalletRead::new();
    read.answer_voucher_active(Err("the node does not answer"))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(7, false))));
    let external = FakeExternal::new()
        .answer_submit(Ok(SubmitOutcome::AlreadyFinalized))
        .block_accepted(Ok(true));
    let err = run(&w, &read, None, &external).await.unwrap_err();
    assert!(needs_owner(&err, 7), "{err:?}");
    assert_eq!(external.names(), ["encoded_len", "submit"]);
}

/// The node takes the wallet's message, and the wallet's and the bridge's
/// transactions show; the bridge transaction is `bridge`.
fn wallet_send_reaches_the_bridge(io: &FakeWalletIo, bridge: BridgeTx) {
    io.answer_send(SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    })
    .answer_await_sent(Ok(Some(WALLET_TX)))
    .answer_bridge_tx(Ok(Some(bridge)));
}

fn bridge_exited(exit_code: i32) -> BridgeTx {
    BridgeTx {
        hash: BRIDGE_TX,
        aborted: exit_code != 0,
        exit_code: Some(exit_code),
    }
}

#[tokio::test]
async fn a_wallet_send_that_meets_exit_51_is_judged_by_the_voucher() {
    let w = wallet_witness(8);
    for (name, success, accepted) in [
        ("callback failed", false, true),
        ("credited, block not accepted", true, false),
        ("credited", true, true),
    ] {
        let io = FakeWalletIo::new(WALLET);
        wallet_send_reaches_the_bridge(&io, bridge_exited(0));
        // Absent when it is checked, twice, and there once the message ran:
        // the voucher's constructor had run before (exit 51).
        io.answer_settle(Ok(Some(Settled::VoucherExisted)))
            .answer_voucher_active(Ok(false))
            .answer_voucher_active(Ok(false))
            .answer_voucher_active(Ok(true))
            .answer_voucher_callback(Ok(Some(callback(8, success))));
        let external = FakeExternal::new().block_accepted(Ok(accepted));
        let result = run(&w, &io, Some(&io), &external).await;
        assert_eq!(io.sent_message_ids().len(), 1, "{name}");
        match name {
            "callback failed" => {
                assert!(needs_owner(result.as_ref().unwrap_err(), 8), "{result:?}")
            },
            "credited, block not accepted" => {
                let t = text(result.as_ref().unwrap_err());
                assert!(
                    t.contains("does not accept the witness's block")
                        && t.contains("This run sent its message"),
                    "{t}"
                );
            },
            _ => assert_eq!(result.unwrap(), FinalizeOneOutcome::AlreadyCredited),
        }
    }
}

#[tokio::test]
async fn a_wallet_send_the_bridge_refuses_or_whose_voucher_is_not_deployed_is_an_error() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    wallet_send_reaches_the_bridge(&io, bridge_exited(224));
    let err = run(&w, &io, Some(&io), &FakeExternal::new())
        .await
        .unwrap_err();
    assert!(matches!(err, RelayerError::AnRejected(_)), "{err:?}");
    assert!(
        text(&err).contains("ERR_UNKNOWN_BLOCK") && text(&err).contains("exit_code=224"),
        "{err}"
    );
    assert!(!io.calls().contains(&"settle"), "{:?}", io.calls());

    let io = FakeWalletIo::new(WALLET);
    wallet_send_reaches_the_bridge(&io, bridge_exited(0));
    io.answer_settle(Ok(Some(Settled::VoucherNotDeployed {
        reason: "DepositVoucher deploy failed; nothing was minted".to_owned(),
    })));
    let err = run(&w, &io, Some(&io), &FakeExternal::new())
        .await
        .unwrap_err();
    let t = text(&err);
    assert!(
        t.contains("its voucher was not deployed: DepositVoucher deploy failed")
            && t.contains("Nothing was credited"),
        "{t}"
    );
    assert_eq!(io.sent_message_ids().len(), 1);
}

// ─────────────────────────────────────────────────────────────────────
// finalize-one without a signer of its own
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_wallet_path_runs_to_a_send_without_a_signer() {
    let w = wallet_witness(8);
    let io = FakeWalletIo::new(WALLET);
    wallet_send_credits(&io);
    let checks = FakeExternal::new();
    assert_eq!(
        run_unsigned(&w, &io, Some(&io), &checks).await.unwrap(),
        FinalizeOneOutcome::Credited {
            tx: Some(BRIDGE_TX)
        }
    );
    assert_eq!(io.sent_message_ids().len(), 1);
    // The external message measured, as with a signer.
    assert_eq!(checks.names(), ["encoded_len"]);
}

#[tokio::test]
async fn an_external_path_witness_without_a_signer_is_refused_and_nothing_is_sent() {
    let w = external_witness(7);
    let io = FakeWalletIo::new(WALLET);
    let checks = FakeExternal::new().answer_submit(Ok(credited()));
    for (read, wallet) in [
        (&FakeWalletRead::new() as &dyn WalletRead, None),
        (&io as &dyn WalletRead, Some(&io as &dyn WalletIo)),
    ] {
        let err = run_unsigned(&w, read, wallet, &checks).await.unwrap_err();
        let t = text(&err);
        assert!(
            t.contains("an external message carries this deposit")
                && t.contains("--an-keys-path <keys.json> --an-sender <dapp_id::account_id>")
                && t.contains("Nothing was sent"),
            "{t}"
        );
    }
    assert_eq!(checks.names(), ["encoded_len", "encoded_len"]);
    sent_nothing(&checks, Some(&io));
    // An existing voucher is judged without a signer as with one.
    let read = FakeWalletRead::new();
    voucher_found(&read, 7, true);
    let checks = FakeExternal::new().block_accepted(Ok(true));
    assert_eq!(
        run_unsigned(&w, &read, None, &checks).await.unwrap(),
        FinalizeOneOutcome::AlreadyCredited
    );
}

// ─────────────────────────────────────────────────────────────────────
// What the command prints on success
// ─────────────────────────────────────────────────────────────────────

#[test]
fn the_report_of_a_credit_names_the_deposit_and_what_was_observed() {
    let w = external_witness(7);
    let found = witness_identity(&w).unwrap();
    let sent = FinalizeOneOutcome::Credited {
        tx: Some(BRIDGE_TX),
    }
    .report(&found);
    assert!(
        sent.contains("depositId 7")
            && sent.contains(&EVM_BRIDGE.to_string())
            && sent.contains(&format!("chain {CHAIN_ID}"))
            && sent.contains(&hex::encode(BRIDGE_TX)),
        "{sent}"
    );
    let before = FinalizeOneOutcome::AlreadyCredited.report(&found);
    assert!(
        before.contains("depositId 7") && before.contains("callback succeeded"),
        "{before}"
    );
    assert!(!before.contains(&hex::encode(BRIDGE_TX)), "{before}");
}
