use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use acki_nacki_interface::{
    AccountHistory, AccountInfo, AckiNackiError, AckiNackiTransaction, ChildTransaction,
    ContractCallRequest, MessageInfo, TransactionReceipt, TransactionStatus,
};
use alloy::primitives::B256;
use deposit_receipt::check_message_size;
use tvm_block::Deserializable;
use tvm_client::{
    abi::{decode_message, DeploySet, ParamsOfDecodeMessage},
    boc::{get_boc_hash, ParamsOfGetBocHash},
    crypto::generate_random_sign_keys,
    ClientConfig,
};

use super::*;
use crate::{
    an_config::bridge_abi,
    submitter::{DEPOSIT_FINALIZED_DST, DEPOSIT_REFUSED_DST},
    types::DepositEvent,
    witness::MockWitnessBuilder,
};

// ─────────────────────────────────────────────────────────────────────
// A client and a node that answer from a script and record the calls
// ─────────────────────────────────────────────────────────────────────

type Answer<T> = Result<T, String>;

#[derive(Default)]
struct Script {
    calls: Vec<String>,
    /// `None`: the client cannot read the index time.
    index_time: Option<Answer<u64>>,
    /// By account id; an account missing here is a read error.
    histories: HashMap<String, Answer<AccountHistory>>,
    /// By message id; a message missing here is "no such message".
    messages: HashMap<String, Answer<Option<MessageInfo>>>,
    /// By transaction; `None`: the client cannot read child transactions.
    children: Option<HashMap<TxHash, Vec<ChildTransaction>>>,
    /// The destinations of each transaction's events; a transaction missing
    /// here emitted none.
    events: HashMap<TxHash, Vec<String>>,
    /// By account id; an account missing here does not exist.
    accounts: HashMap<String, Answer<AccountInfo>>,
    getter: Option<Value>,
    /// When absent, the deployed bridge matches this build. `Null` models
    /// a getter whose output cannot establish a compatible layout.
    bridge_version: Option<Value>,
    /// Accounts whose answer has a state that cannot be read: the lenient
    /// reading takes it for "not active", the strict one refuses it.
    unreadable_accounts: HashSet<String>,
    /// Transactions whose answer lacks the abort flag of a child's
    /// transaction: the lenient reading takes it for `false`, the strict one
    /// refuses it.
    unreadable_children: HashSet<TxHash>,
}

#[derive(Default)]
struct FakeClient(Mutex<Script>);

impl FakeClient {
    fn script(&self) -> std::sync::MutexGuard<'_, Script> {
        self.0.lock().unwrap()
    }

    fn calls(&self) -> Vec<String> {
        self.script().calls.clone()
    }

    fn record(&self, call: String) {
        self.script().calls.push(call);
    }
}

fn net(e: &str) -> AckiNackiError {
    AckiNackiError::NetworkError(e.to_owned())
}

#[async_trait]
impl IAckiNacki for FakeClient {
    async fn send_transaction(
        &self,
        _: AckiNackiTransaction,
    ) -> acki_nacki_interface::Result<TxHash> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn call_contract(&self, _: ContractCallRequest) -> acki_nacki_interface::Result<TxHash> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn get_transaction_status(
        &self,
        _: &TxHash,
    ) -> acki_nacki_interface::Result<TransactionStatus> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn get_transaction_receipt(
        &self,
        _: &TxHash,
    ) -> acki_nacki_interface::Result<TransactionReceipt> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn wait_for_confirmation(
        &self,
        _: &TxHash,
        _: u64,
    ) -> acki_nacki_interface::Result<TransactionReceipt> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn get_block_number(&self) -> acki_nacki_interface::Result<u64> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn get_balance(&self, _: &str) -> acki_nacki_interface::Result<u64> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn run_getter(
        &self,
        to: &str,
        function: &str,
        params: Value,
    ) -> acki_nacki_interface::Result<Value> {
        self.record(format!("run_getter {to} {function} {params}"));
        if function == "getVersion" {
            return Ok(self.script().bridge_version.clone().unwrap_or_else(
                || json!({"value0": voucher::BRIDGE_STORAGE_VERSION, "value1": "eccBridge"}),
            ));
        }
        self.script().getter.clone().ok_or_else(|| net("no getter"))
    }

    async fn get_internal_children(
        &self,
        tx_hash: &TxHash,
    ) -> acki_nacki_interface::Result<Vec<ChildTransaction>> {
        self.record(format!("get_internal_children {}", hex::encode(tx_hash)));
        let script = self.script();
        let children = script
            .children
            .as_ref()
            .ok_or(AckiNackiError::NotImplemented)?;
        let mut children = children.get(tx_hash).cloned().unwrap_or_default();
        if script.unreadable_children.contains(tx_hash) {
            for outcome in children.iter_mut().filter_map(|c| c.outcome.as_mut()) {
                outcome.aborted = false;
            }
        }
        Ok(children)
    }

    async fn get_internal_children_strict(
        &self,
        tx_hash: &TxHash,
    ) -> acki_nacki_interface::Result<Vec<ChildTransaction>> {
        if self.script().unreadable_children.contains(tx_hash) {
            self.record(format!("get_internal_children {}", hex::encode(tx_hash)));
            return Err(AckiNackiError::SerializationError(
                "message dst_transaction: no abort flag".to_owned(),
            ));
        }
        self.get_internal_children(tx_hash).await
    }

    async fn get_account_info(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<Option<AccountInfo>> {
        self.record(format!("get_account_info {}", address.account_id()));
        if self
            .script()
            .unreadable_accounts
            .contains(address.account_id())
        {
            return Ok(Some(AccountInfo {
                active: false,
                code_hash: None,
                data: None,
            }));
        }
        match self.script().accounts.get(address.account_id()) {
            None => Ok(None),
            Some(answer) => answer.clone().map(Some).map_err(|e| net(&e)),
        }
    }

    async fn get_account_info_strict(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<Option<AccountInfo>> {
        if self
            .script()
            .unreadable_accounts
            .contains(address.account_id())
        {
            self.record(format!("get_account_info {}", address.account_id()));
            return Err(AckiNackiError::SerializationError(
                "account info: the state is not one of the four".to_owned(),
            ));
        }
        self.get_account_info(address).await
    }

    async fn account_transactions(
        &self,
        address: &ExtendedAddress,
        from_unix: u64,
        to_unix: u64,
    ) -> acki_nacki_interface::Result<AccountHistory> {
        self.record(format!(
            "account_transactions {} {from_unix} {to_unix}",
            address.account_id()
        ));
        match self.script().histories.get(address.account_id()) {
            None => Err(net("unknown account")),
            Some(answer) => answer.clone().map_err(|e| net(&e)),
        }
    }

    /// The newest deploy that was not aborted in the account's scripted
    /// history.
    async fn get_last_deploy_strict(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<Option<TxHash>> {
        self.record(format!("get_last_deploy_strict {}", address.account_id()));
        match self.script().histories.get(address.account_id()) {
            None => Err(net("unknown account")),
            Some(Err(e)) => Err(net(e)),
            Some(Ok(history)) => Ok(history
                .transactions
                .iter()
                .rev()
                .find(|t| t.deploy && !t.aborted)
                .map(|t| t.tx_hash)),
        }
    }

    async fn get_events_strict(
        &self,
        tx_hash: &TxHash,
    ) -> acki_nacki_interface::Result<Vec<String>> {
        self.record(format!("get_events {}", hex::encode(tx_hash)));
        Ok(self
            .script()
            .events
            .get(tx_hash)
            .cloned()
            .unwrap_or_default())
    }

    async fn get_message(
        &self,
        message_id: &str,
    ) -> acki_nacki_interface::Result<Option<MessageInfo>> {
        self.record(format!("get_message {message_id}"));
        match self.script().messages.get(message_id) {
            None => Ok(None),
            Some(answer) => answer.clone().map_err(|e| net(&e)),
        }
    }

    async fn index_time_unix(&self) -> acki_nacki_interface::Result<u64> {
        self.record("index_time_unix".to_owned());
        match &self.script().index_time {
            None => Err(AckiNackiError::NotImplemented),
            Some(answer) => answer.clone().map_err(|e| net(&e)),
        }
    }

    async fn account_state_at_index(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<(Option<AccountInfo>, u64)> {
        self.record(format!("account_state_at_index {}", address.account_id()));
        let s = self.script();
        let index_time = match &s.index_time {
            None => return Err(AckiNackiError::NotImplemented),
            Some(answer) => answer.clone().map_err(|e| net(&e))?,
        };
        let info = match s.accounts.get(address.account_id()) {
            None => None,
            Some(answer) => Some(answer.clone().map_err(|e| net(&e))?),
        };
        Ok((info, index_time))
    }
}

#[derive(Default)]
struct FakeNode {
    bocs: Mutex<HashMap<String, String>>,
    reads: Mutex<Vec<String>>,
    sent: Mutex<Vec<(String, String)>>,
    waited: Mutex<Vec<(String, Option<String>)>>,
    send_answer: Mutex<Option<Result<ResultOfSendMessage, ClientError>>>,
    wait_answer: Mutex<Option<Result<ResultOfProcessMessage, ClientError>>>,
}

#[async_trait]
impl SdkNode for FakeNode {
    async fn account_boc(&self, address: &ExtendedAddress) -> Result<String, RelayerError> {
        self.reads
            .lock()
            .unwrap()
            .push(address.account_id().to_owned());
        self.bocs
            .lock()
            .unwrap()
            .get(address.account_id())
            .cloned()
            .ok_or_else(|| RelayerError::AckiNacki("no state".into()))
    }

    async fn send_message(
        &self,
        params: ParamsOfSendMessage,
    ) -> Result<ResultOfSendMessage, ClientError> {
        self.sent
            .lock()
            .unwrap()
            .push((params.message, params.dapp_id));
        self.send_answer
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Err(ClientError::with_code_message(1, "no answer".into())))
    }

    async fn wait_for_transaction(
        &self,
        params: ParamsOfWaitForTransaction,
    ) -> Result<ResultOfProcessMessage, ClientError> {
        self.waited
            .lock()
            .unwrap()
            .push((params.message, params.tx_hash));
        self.wait_answer
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Err(ClientError::with_code_message(1, "no answer".into())))
    }
}

fn ctx() -> Arc<ClientContext> {
    Arc::new(ClientContext::new(ClientConfig::default()).unwrap())
}

const BRIDGE: &str = "1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a";
const BRIDGE_DAPP: &str = "2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b";
const WALLET_DAPP: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn bridge() -> ExtendedAddress {
    ExtendedAddress::parse(&format!("{BRIDGE_DAPP}::{BRIDGE}")).unwrap()
}

fn wallet_address(account: &str) -> ExtendedAddress {
    ExtendedAddress::parse(&format!("{WALLET_DAPP}::{account}")).unwrap()
}

fn reader(client: &Arc<FakeClient>) -> SdkWalletRead<FakeClient> {
    SdkWalletRead::new(client.clone(), ctx(), bridge(), bridge_abi()).unwrap()
}

/// Current voucher code and the address independently returned by the compiled
/// bridge for the historical shellnet deposit identity (a fresh deployment).
const VOUCHER_CODE: &str = include_str!("../../tests/fixtures/deposit_voucher_1_7_code.b64");
const VOUCHER: &str = "6d180c8d86e385dd34d6ea4ef65dc8b597c245731c16a134b3397bd2f583fff0";

fn shellnet_identity() -> DepositIdentity {
    DepositIdentity {
        deposit_id: U256::from(1u64),
        contract_addr: U256::from_str_radix("32b9e87acaa1ad7d61a81f93dd9d525f64ff4f38", 16)
            .unwrap(),
        chain_id: U256::from(11_155_111u64),
    }
}

#[tokio::test]
async fn voucher_storage_version_is_checked_before_data_and_not_cached_on_refusal() {
    let client = Arc::new(FakeClient::default());
    let read = reader(&client);
    for value in [
        json!({"value0":"1.20.0", "value1":"eccBridge"}),
        json!({"value0":"1.21.0", "value1":"eccBridge"}),
        json!({"value0":"1.22.0", "value1":"eccBridge"}),
        json!({"value0":"1.23.0", "value1":"eccBridge"}),
        json!({"value0":"1.24.0", "value1":"eccBridge"}),
        json!({"value0":"1.26.0", "value1":"eccBridge"}),
        json!({}),
    ] {
        client.script().bridge_version = Some(value);
        let error = read.voucher_code().await.unwrap_err();
        assert!(error
            .to_string()
            .contains("requires eccBridge 1.25.0 storage"));
        assert!(read.voucher_code.get().is_none());
    }
    assert!(client
        .calls()
        .iter()
        .all(|call| call.starts_with("run_getter ")));
    client.script().bridge_version = Some(json!({"value0":"1.25.0", "value1":"eccBridge"}));
    let error = read.voucher_code().await.unwrap_err();
    assert!(error.to_string().contains("has no data"));
    assert!(client
        .calls()
        .iter()
        .any(|call| call.starts_with("get_account_info ")));
}

fn with_voucher_code(read: SdkWalletRead<FakeClient>) -> SdkWalletRead<FakeClient> {
    read.voucher_code
        .set(VOUCHER_CODE.trim().to_owned())
        .unwrap();
    read
}

fn event(log_index: u64, header_len: usize) -> (DepositEvent, DepositWitness) {
    let event = DepositEvent {
        deposit_id: 3,
        token: Address::repeat_byte(0x7c),
        sender: Address::repeat_byte(0x11),
        amount: U256::from(42u64),
        an_account: B256::repeat_byte(0x77),
        timestamp: U256::ZERO,
        tx_hash: B256::repeat_byte(0xaa),
        log_index,
        block_number: 1,
        block_hash: B256::repeat_byte(0xcd),
        source_contract: Address::repeat_byte(0x22),
        source_chain_id: 421_614,
    };
    let witness = MockWitnessBuilder::with_header_len(header_len).witness_for(&event);
    (event, witness)
}

fn tx(n: u8) -> TxHash {
    [n; 32]
}

// ─────────────────────────────────────────────────────────────────────
// classify_send
// ─────────────────────────────────────────────────────────────────────

fn node_error(code: &str, exit_code: Option<i32>) -> ClientError {
    let mut e = ClientError::with_code_message(505, "the node refused the message".into());
    e.data_mut()["node_error"]["extensions"]["code"] = json!(code);
    e.data_mut()["node_error"]["extensions"]["details"] =
        json!({ "exit_code": exit_code, "message_hash": "ab".repeat(32) });
    e
}

/// What the executor's refusal says, kept for the operator: the account's
/// state and a cell tree over the limit apart from a run that failed.
#[test]
fn a_refusal_of_the_local_run_names_its_cause() {
    use tvm_client::tvm::ErrorCode;
    let error = |code: u32, message: &str| {
        let mut e = ClientError::with_code_message(code, message.to_owned());
        e.data_mut()["exit_code"] = json!(100);
        e
    };
    for (code, refusal) in [
        (ErrorCode::ContractExecutionError, None),
        (ErrorCode::LowBalance, Some(Refusal::NoFunds)),
        (
            ErrorCode::AccountCodeMissing,
            Some(Refusal::AccountState("has no code")),
        ),
        (
            ErrorCode::AccountFrozenOrDeleted,
            Some(Refusal::AccountState("is frozen or deleted")),
        ),
        (
            ErrorCode::AccountIsSuspended,
            Some(Refusal::AccountState("is suspended")),
        ),
    ] {
        let code = code as u32;
        let run = refused_by_account(&error(code, "refused")).unwrap();
        assert!(!run.ok);
        assert_eq!(run.refusal, refusal, "{code}");
    }
    // Gas run out before `accept` is a balance too low for the message; an
    // account without code gets the executor's own -13; a contract's own 13
    // is its refusal.
    for (exit_code, refusal) in [
        (-14, Some(Refusal::NoFunds)),
        (-13, Some(Refusal::AccountState("has no code"))),
        (13, None),
    ] {
        let mut e = error(ErrorCode::ContractExecutionError as u32, "refused");
        e.data_mut()["exit_code"] = json!(exit_code);
        assert_eq!(
            refused_by_account(&e).unwrap().refusal,
            refusal,
            "{exit_code}"
        );
    }

    let too_large = error(
        ErrorCode::UnknownExecutionError as u32,
        &tvm_types::cell::DataCellError::MaxBOCSizeExceeded.to_string(),
    );
    assert_eq!(
        refused_by_account(&too_large).unwrap().refusal,
        Some(Refusal::TooLarge)
    );
    assert!(refused_by_account(&error(ErrorCode::UnknownExecutionError as u32, "other")).is_none());
}

/// What a returned transaction's phases say stopped it, apart from the
/// contract's own code: the reason its compute phase was skipped, the
/// executor's codes for no code and for gas run out, an action phase short
/// of funds.
#[test]
fn a_local_run_reads_what_stopped_it_from_the_transactions_phases() {
    let skipped = |reason: i64| json!({ "aborted": true, "compute": { "compute_type": 0, "skipped_reason": reason } });
    let failed = |code: i32| json!({ "aborted": true, "compute": { "compute_type": 1, "success": false, "exit_code": code } });
    for (tx, refusal) in [
        (
            skipped(0),
            Some(Refusal::AccountState("has no code or is frozen")),
        ),
        (
            skipped(1),
            Some(Refusal::AccountState("is frozen or deleted")),
        ),
        (skipped(2), Some(Refusal::NoFunds)),
        (skipped(5), Some(Refusal::AccountState("is suspended"))),
        (failed(-13), Some(Refusal::AccountState("has no code"))),
        (failed(-14), Some(Refusal::NoFunds)),
        (failed(13), None),
        (failed(100), None),
        (
            json!({ "aborted": true, "compute": { "compute_type": 1, "success": true, "exit_code": 0 }, "action": { "success": false, "no_funds": true, "result_code": 37 } }),
            Some(Refusal::NoFunds),
        ),
        (json!({ "aborted": true }), None),
    ] {
        for judge in [Judge::Transaction, Judge::ComputePhase] {
            let run = judge_transaction(&tx, judge);
            // An action phase short of funds does not fail a compute phase.
            let expected = if judge == Judge::ComputePhase && tx["action"].is_object() {
                None
            } else {
                refusal
            };
            assert_eq!(run.refusal, expected, "{judge:?} {tx}");
        }
    }
    let ok = json!({ "aborted": false, "compute": { "compute_type": 1, "success": true, "exit_code": 0 } });
    assert_eq!(judge_transaction(&ok, Judge::Transaction), LocalRun {
        ok: true,
        exit_code: Some(0),
        refusal: None,
    });
}

fn result(
    aborted: Option<bool>,
    exit_code: Option<i32>,
    tx_hash: Option<&str>,
) -> ResultOfSendMessage {
    ResultOfSendMessage {
        message_hash: Some("ab".repeat(32)),
        tx_hash: tx_hash.map(str::to_owned),
        aborted,
        exit_code,
        ..Default::default()
    }
}

#[test]
fn an_aborted_answer_is_a_wallet_refusal() {
    let hash = "cd".repeat(32);
    let answer = classify_send(Ok(result(Some(true), Some(0), Some(&hash))));
    assert!(
        matches!(&answer, SendAnswer::WalletRefused { reason } if reason.contains("aborted")),
        "{answer:?}"
    );
}

#[test]
fn a_wallet_exit_code_is_a_wallet_refusal() {
    let answer = classify_send(Err(node_error("TVM_ERROR", Some(100))));
    assert!(
        matches!(&answer, SendAnswer::WalletRefused { reason } if reason.contains("exit code 100")),
        "{answer:?}"
    );
    let answer = classify_send(Ok(result(Some(false), Some(100), Some(&"cd".repeat(32)))));
    assert!(
        matches!(answer, SendAnswer::WalletRefused { .. }),
        "{answer:?}"
    );
    // A TVM error with no exit code says nothing about the wallet.
    let answer = classify_send(Err(node_error("TVM_ERROR", None)));
    assert!(matches!(answer, SendAnswer::InDoubt { .. }), "{answer:?}");
}

/// The wallet's replay protection (52) refuses a message that, or a later
/// one of the wallet, already ran: the SDK's re-post of a delivery whose
/// answer was lost meets it. Its expiry check (57) says the message did not
/// run now, not that it never ran. Neither is the wallet refusing the call.
#[test]
fn a_replayed_or_expired_wallet_message_is_in_doubt() {
    for code in [52, 57] {
        let answer = classify_send(Err(node_error("TVM_ERROR", Some(code))));
        assert!(
            matches!(&answer, SendAnswer::InDoubt { reason } if reason.contains(&code.to_string())),
            "{code}: {answer:?}"
        );
        let answer = classify_send(Ok(result(Some(false), Some(code), Some(&"cd".repeat(32)))));
        assert!(
            matches!(answer, SendAnswer::InDoubt { .. }),
            "{code}: {answer:?}"
        );
        // A compute phase that throws always aborts: the shape a real answer
        // with these codes has.
        let answer = classify_send(Ok(result(Some(true), Some(code), Some(&"cd".repeat(32)))));
        assert!(
            matches!(answer, SendAnswer::InDoubt { .. }),
            "{code}: {answer:?}"
        );
    }
    // An aborted answer with any other exit code, or with none, is a refusal.
    for exit_code in [Some(100), None] {
        let answer = classify_send(Ok(result(Some(true), exit_code, Some(&"cd".repeat(32)))));
        assert!(
            matches!(answer, SendAnswer::WalletRefused { .. }),
            "{exit_code:?}: {answer:?}"
        );
    }
}

#[test]
fn queue_overflow_is_not_taken() {
    let answer = classify_send(Err(node_error("QUEUE_OVERFLOW", Some(0))));
    assert!(
        matches!(&answer, SendAnswer::NotTaken { reason } if reason.contains("QUEUE_OVERFLOW")),
        "{answer:?}"
    );
}

#[test]
fn duplicate_message_and_message_expired_are_in_doubt() {
    for code in ["DUPLICATE_MESSAGE", "MESSAGE_EXPIRED"] {
        let answer = classify_send(Err(node_error(code, Some(0))));
        assert!(
            matches!(&answer, SendAnswer::InDoubt { reason } if reason.contains(code)),
            "{code}: {answer:?}"
        );
    }
}

/// The codes the node's source shows do not prove the message will not run
/// stay in doubt, and so does one nobody has looked at.
#[test]
fn a_node_code_nobody_classified_is_in_doubt() {
    for code in [
        "SOMETHING_NEW",
        "TOO_MANY_REQUESTS_IN_QUEUE",
        "WRONG_PRODUCER",
        "NOT_BLOCK_PRODUCER",
        "THREAD_MISMATCH",
        "COMPUTE_SKIPPED",
        "INTERNAL_ERROR",
        "WRONG_DAPP_ID",
        "UNSIGNED_MINER_MESSAGE",
        "TOKEN_EXPIRED",
    ] {
        let answer = classify_send(Err(node_error(code, Some(2))));
        assert!(
            matches!(&answer, SendAnswer::InDoubt { reason } if reason.contains(code)),
            "{code}: {answer:?}"
        );
    }
}

#[test]
fn a_timeout_is_in_doubt() {
    for e in [
        ClientError::with_code_message(603, "WaitFor failed: timeout".into()),
        ClientError::with_code_message(612, "Fetch failed: connection reset".into()),
    ] {
        let answer = classify_send(Err(e));
        assert!(matches!(answer, SendAnswer::InDoubt { .. }), "{answer:?}");
    }
}

#[test]
fn a_taken_message_is_accepted_by_its_transaction_and_one_without_it_is_in_doubt() {
    let hash = "CD".repeat(32);
    assert_eq!(
        classify_send(Ok(result(Some(false), Some(0), Some(&hash)))),
        SendAnswer::Accepted {
            tx_hash: "cd".repeat(32)
        }
    );
    for tx_hash in [None, Some("None"), Some("abcd")] {
        let answer = classify_send(Ok(result(Some(false), Some(0), tx_hash)));
        assert!(
            matches!(answer, SendAnswer::InDoubt { .. }),
            "{tx_hash:?}: {answer:?}"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────
// Signing and the message's length
// ─────────────────────────────────────────────────────────────────────

/// An IO for a v2 wallet, as if checked; [`SdkWalletIo::check_wallet`] tells
/// the version anew.
fn io_with(
    client: &Arc<FakeClient>,
    node: &Arc<FakeNode>,
    account: &str,
    keys: KeyPair,
) -> SdkWalletIo<FakeClient> {
    SdkWalletIo::new(reader(client), wallet_address(account), keys)
        .unwrap()
        .with_node(node.clone())
        .with_version(WalletVersion::V2)
}

fn io(client: &Arc<FakeClient>, node: &Arc<FakeNode>) -> SdkWalletIo<FakeClient> {
    io_with(
        client,
        node,
        &"dd".repeat(32),
        generate_random_sign_keys(ctx()).unwrap(),
    )
}

#[tokio::test]
async fn the_wallet_call_is_encoded_by_the_v2_abi_with_a_dapp_id() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let io = io(&client, &node);
    let (_, witness) = event(2, 600);
    let before = unix_now_secs();
    let msg = io.sign(&witness, 1_234_000).await.unwrap();
    assert_eq!(msg.value, 1_234_000);
    let decoded = decode_message(ctx(), ParamsOfDecodeMessage {
        abi: wallet_abi(),
        message: msg.boc_base64.clone(),
        allow_partial: false,
        function_name: None,
        data_layout: None,
    })
    .unwrap();
    assert_eq!(decoded.name, "sendTransaction");
    let input = decoded.value.unwrap();
    let mut names: Vec<&str> = input
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(names, [
        "bounce", "cc", "dapp_id", "dest", "flags", "payload", "value"
    ]);
    assert_eq!(input["dest"], format!("0:{BRIDGE}"));
    assert_eq!(input["value"], "1234000");
    assert_eq!(input["cc"], json!({}));
    assert_eq!(input["bounce"], true);
    assert_eq!(input["flags"], "1");
    assert_eq!(input["dapp_id"], format!("0x{BRIDGE_DAPP}"));
    assert_eq!(
        input["payload"],
        finalize_body(&ctx(), &bridge_abi(), &witness)
            .await
            .unwrap()
    );
    // The id and the expiry are the signed message's own.
    let header = decoded.header.unwrap();
    assert_eq!(u64::from(header.expire.unwrap()), msg.expire_unix);
    assert!((before + WALLET_MESSAGE_LIFETIME_SECS
        ..=unix_now_secs() + WALLET_MESSAGE_LIFETIME_SECS)
        .contains(&msg.expire_unix));
    let hash = get_boc_hash(ctx(), ParamsOfGetBocHash {
        boc: msg.boc_base64.clone(),
    })
    .unwrap()
    .hash;
    assert_eq!(msg.message_id, hash);
    // The payload is finalizeDeposit with the witness's arguments.
    let body = decode_message_body(ctx(), ParamsOfDecodeMessageBody {
        abi: bridge_abi(),
        body: input["payload"].as_str().unwrap().to_owned(),
        is_internal: true,
        allow_partial: false,
        function_name: None,
        data_layout: None,
    })
    .unwrap();
    assert_eq!(body.name, "finalizeDeposit");
    let args = body.value.unwrap();
    assert_eq!(args["logIndex"], "2");
    assert_eq!(args["header"], hex::encode(&witness.header));
    assert!(
        node.sent.lock().unwrap().is_empty(),
        "signing sends nothing"
    );
}

/// What is measured is the signed wallet message itself, not the witness: a
/// payload over 45,000 bytes still fits when its message does.
#[tokio::test]
async fn an_encoded_wallet_message_is_judged_by_its_real_length() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let io = io(&client, &node);
    let (_, fits) = event(2, 45_200);
    assert!(fits.payload_len() > 45_000);
    let msg = io.sign(&fits, 1_000_000_000).await.unwrap();
    assert!(
        msg.boc_base64.len() <= deposit_receipt::MAX_MESSAGE_BASE64,
        "{}",
        msg.boc_base64.len()
    );
    check_message_size(msg.boc_base64.len()).unwrap();
    let (_, too_long) = event(2, 48_000);
    let msg = io.sign(&too_long, 1_000_000_000).await.unwrap();
    assert!(msg.boc_base64.len() > deposit_receipt::MAX_MESSAGE_BASE64);
    assert!(check_message_size(msg.boc_base64.len()).is_err());
}

/// The wallet path refuses a deposit whose external message is already too
/// long without looking at the wallet's: that is sound only while the signed
/// wallet message, which carries the same arguments in its payload plus its
/// own header, signature and call, is the longer one.
#[tokio::test]
async fn the_signed_wallet_message_is_longer_than_the_external_one() {
    use acki_nacki_interface::{TvmAckiNacki, TvmClientConfig};

    use crate::submitter::{AnInterfaceSubmitter, AnSubmitConfig, AnSubmitter};

    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let io = io(&client, &node);
    let live = Arc::new(
        TvmAckiNacki::connect(TvmClientConfig {
            graphql_endpoints: vec!["http://127.0.0.1:1/graphql".to_owned()],
            keys: generate_random_sign_keys(ctx()).unwrap(),
            bridge_abi: bridge_abi(),
            watch: Default::default(),
        })
        .unwrap(),
    );
    let dapp = "1a".repeat(32);
    let submitter = AnInterfaceSubmitter::new(live, AnSubmitConfig {
        from: format!("{dapp}::{}", "ff".repeat(32)),
        token_bridge: format!("{dapp}::{dapp}"),
        confirm_timeout_secs: 1,
    });
    for header_len in [600, 20_000] {
        let (_, witness) = event(2, header_len);
        let external = submitter.finalize_message_len(&witness).await.unwrap();
        let wallet = io
            .sign(&witness, 1_000_000_000)
            .await
            .unwrap()
            .boc_base64
            .len();
        assert!(
            wallet > external,
            "header {header_len}: wallet {wallet}, external {external}"
        );
    }
}

/// The node config the local runs execute under is the one the gas limits of
/// the relayer were drawn from: the credit of an external message, the limit
/// of a transaction, the price of gas, and the bridge among the special
/// accounts.
#[test]
fn the_node_config_has_the_limits_the_relayer_assumes() {
    let config: Value = serde_json::from_str(NODE_BLOCKCHAIN_CONFIG_JSON).unwrap();
    let basechain = &config["p21"];
    let number = |v: &Value| v.as_str().unwrap().parse::<u64>().unwrap();
    assert_eq!(
        number(&basechain["gas_credit"]),
        deposit_receipt::AN_GAS_CREDIT
    );
    assert_eq!(
        number(&basechain["gas_limit"]),
        deposit_receipt::AN_TX_GAS_LIMIT
    );
    assert_eq!(
        number(&basechain["gas_price"]) >> 16,
        deposit_receipt::AN_NANO_PER_GAS
    );
    assert!(config["p31"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a == BRIDGE));
    assert!(!node_blockchain_config().unwrap().is_empty());
}

#[test]
fn the_paid_path_never_calls_process_message() {
    let src = include_str!("sdk.rs");
    assert!(!src.contains(concat!("process_", "message(")));
}

// ─────────────────────────────────────────────────────────────────────
// The reader
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_reader_is_built_without_a_wallet_or_keys() {
    let client = Arc::new(FakeClient::default());
    client.script().accounts.insert(
        VOUCHER.to_owned(),
        Ok(AccountInfo {
            active: true,
            code_hash: None,
            data: None,
        }),
    );
    let read = with_voucher_code(reader(&client));
    assert!(read.voucher_active(&shellnet_identity()).await.unwrap());
    assert_eq!(client.calls(), [
        format!("run_getter {} getVersion {{}}", bridge()),
        format!("get_account_info {VOUCHER}"),
    ]);
    // A bridge ABI the paid path cannot work with is refused at once.
    let abi = Abi::Json(r#"{"ABI version": 2, "functions": [], "fields": []}"#.to_owned());
    assert!(SdkWalletRead::new(client, ctx(), bridge(), abi).is_err());
}

#[tokio::test]
async fn incompatible_storage_is_refused_before_reading_or_signing_from_a_wallet() {
    for version in ["1.23.0", "1.24.0", "1.26.0"] {
        let client = Arc::new(FakeClient::default());
        client.script().bridge_version = Some(json!({"value0": version, "value1": "eccBridge"}));
        let read = with_voucher_code(reader(&client));
        assert!(matches!(
            read.voucher_active(&shellnet_identity()).await,
            Err(RelayerError::BridgeStorageVersion(_))
        ));
        let io = io(&client, &Arc::new(FakeNode::default()));
        let (_, witness) = event(2, 600);
        assert!(matches!(
            io.sign(&witness, 1_000_000_000).await,
            Err(RelayerError::BridgeStorageVersion(_))
        ));
        assert!(client
            .calls()
            .iter()
            .all(|call| call.contains("getVersion")));
    }
}

#[tokio::test]
async fn a_voucher_read_that_fails_is_an_error_not_no_voucher() {
    let client = Arc::new(FakeClient::default());
    let read = with_voucher_code(reader(&client));
    assert!(
        !read.voucher_active(&shellnet_identity()).await.unwrap(),
        "no account"
    );
    client
        .script()
        .accounts
        .insert(VOUCHER.to_owned(), Err("connection reset".into()));
    assert!(read.voucher_active(&shellnet_identity()).await.is_err());
    // Without the voucher code no voucher is looked for at all.
    let read = reader(&client);
    assert!(read.voucher_active(&shellnet_identity()).await.is_err());
}

async fn confirm_body(name: &str, evm_token: Option<&str>) -> String {
    let mut input = json!({
        "depositId": "1",
        "contractAddr": "0x32b9e87acaa1ad7d61a81f93dd9d525f64ff4f38",
        "dappId": "0",
        "chainId": "11155111",
        "amount": "2500000",
        "anAccount": format!("0x{}", "77".repeat(32)),
    });
    if let Some(token) = evm_token {
        input["evmToken"] = json!(token);
    }
    encode_message_body(ctx(), ParamsOfEncodeMessageBody {
        abi: bridge_abi(),
        call_set: CallSet {
            function_name: name.to_owned(),
            header: None,
            input: Some(input),
        },
        is_internal: true,
        signer: Signer::None,
        processing_try_index: None,
        address: None,
        signature_id: None,
    })
    .await
    .unwrap()
    .body
}

/// The voucher's history: a transfer to its address before the deploy
/// (aborted), then the deploy, whose message to the bridge is `body`; the
/// bridge's transaction ended with `outcome` and, when it has one, paid the
/// recipient and emitted `DepositFinalized`. The bridge registers the
/// callback's token as USDC.
fn voucher_chain(client: &FakeClient, body: String, outcome: Option<ChildOutcome>) {
    let account_tx = |n: u8, aborted: bool, deploy: bool| AccountTransaction {
        tx_hash: tx(n),
        now: 1_000 + u64::from(n),
        aborted,
        in_message_id: Some(format!("{n:02x}").repeat(32)),
        out_message_ids: vec!["ee".repeat(32)],
        deploy,
    };
    let mut s = client.script();
    s.histories.insert(
        VOUCHER.to_owned(),
        Ok(AccountHistory {
            transactions: vec![account_tx(1, true, false), account_tx(2, false, true)],
            index_time_unix_min: 2_000,
        }),
    );
    let mut children = HashMap::from([(tx(2), vec![ChildTransaction {
        message_id: "ca".repeat(32),
        dst: format!("0:{BRIDGE}"),
        outcome: outcome.clone(),
    }])]);
    s.events.clear();
    if let Some(o) = &outcome {
        children.insert(o.tx_hash, vec![ChildTransaction {
            message_id: "fa".repeat(32),
            dst: format!("0:{}", "77".repeat(32)),
            outcome: None,
        }]);
        s.events
            .insert(o.tx_hash, vec![DEPOSIT_FINALIZED_DST.to_owned()]);
    }
    s.children = Some(children);
    s.getter = Some(json!({ "listed": true, "tokenId": "3" }));
    s.messages.insert(
        "ca".repeat(32),
        Ok(Some(MessageInfo {
            message_id: "ca".repeat(32),
            src: format!("0:{VOUCHER}"),
            dst: format!("0:{BRIDGE}"),
            body_base64: Some(body),
            dst_transaction: None,
        })),
    );
}

#[tokio::test]
async fn the_callback_details_come_from_the_callback_message() {
    let client = Arc::new(FakeClient::default());
    let token = format!("0x{}", "55".repeat(20));
    voucher_chain(
        &client,
        confirm_body("confirmTokenDeposit", Some(&token)).await,
        Some(ChildOutcome {
            tx_hash: tx(3),
            exit_code: Some(241),
            aborted: true,
        }),
    );
    let read = with_voucher_code(reader(&client));
    let callback = read
        .voucher_callback(&shellnet_identity())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(callback, Callback {
        outcome: CallbackOutcome::Failed,
        details: RecoveryDetails {
            chain_id: 11_155_111,
            evm_bridge: "0x32b9e87acaa1ad7d61a81f93dd9d525f64ff4f38"
                .parse()
                .unwrap(),
            deposit_id: 1,
            recipient: format!("0:{}", "77".repeat(32)),
            amount: 2_500_000,
            evm_token: Address::repeat_byte(0x55),
            token_id: Some(3),
            callback_tx: Some(hex::encode(tx(3))),
            callback_exit_code: Some(241),
        },
    });
    // Followed from the voucher's own account, from its deploy; the token is
    // the one the bridge registers for the callback's EVM token.
    assert_eq!(client.calls(), [
        format!("run_getter {} getVersion {{}}", bridge()),
        format!("get_last_deploy_strict {VOUCHER}"),
        format!("get_internal_children {}", hex::encode(tx(2))),
        format!("get_message {}", "ca".repeat(32)),
        format!(
            "run_getter {} getTokenDepositConfig {}",
            bridge(),
            json!({ "chainId": "11155111", "evmToken": format!("0x{}", "55".repeat(20)) })
        ),
    ]);
}

#[tokio::test]
async fn a_callback_is_judged_only_once_its_transaction_is_found() {
    let client = Arc::new(FakeClient::default());
    let body = confirm_body(
        "confirmTokenDeposit",
        Some(&format!("0x{}", "55".repeat(20))),
    )
    .await;
    voucher_chain(&client, body.clone(), None);
    let read = with_voucher_code(reader(&client));
    assert_eq!(
        read.voucher_callback(&shellnet_identity()).await.unwrap(),
        None
    );
    voucher_chain(
        &client,
        body,
        Some(ChildOutcome {
            tx_hash: tx(3),
            exit_code: Some(0),
            aborted: false,
        }),
    );
    let callback = read
        .voucher_callback(&shellnet_identity())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(callback.outcome, CallbackOutcome::Paid);
    // An earlier voucher's confirmDeposit names no token: the bridge's
    // registered USDC is read for the chain.
    voucher_chain(
        &client,
        confirm_body("confirmDeposit", None).await,
        Some(ChildOutcome {
            tx_hash: tx(3),
            exit_code: Some(0),
            aborted: false,
        }),
    );
    client.script().getter =
        Some(json!({ "listed": true, "evmToken": format!("0x{}", "66".repeat(20)) }));
    let callback = read
        .voucher_callback(&shellnet_identity())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(callback.details.evm_token, Address::repeat_byte(0x66));
    assert_eq!(callback.details.token_id, Some(3));
    // A voucher whose history cannot be read is an error.
    client.script().histories.clear();
    assert!(read.voucher_callback(&shellnet_identity()).await.is_err());
}

/// A voucher's history across a release: deployed (`deploy`), its callback
/// in the bridge's transaction `callback`, what that transaction sent and the
/// events it emitted.
struct Incarnation {
    deploy: u8,
    callback: u8,
    sent: Vec<String>,
    events: Vec<&'static str>,
}

/// The voucher's history: each incarnation's deploy, its callback (a
/// success) and what that sent; after every incarnation but the last, the
/// voucher's `release`, which sends what it holds to the bridge.
fn voucher_lives(client: &FakeClient, body: &str, lives: &[Incarnation]) {
    let account_tx = |n: u8, deploy: bool| AccountTransaction {
        tx_hash: tx(n),
        now: 1_000 + u64::from(n),
        aborted: false,
        in_message_id: Some(format!("{n:02x}").repeat(32)),
        out_message_ids: vec![format!("{n:02x}").repeat(32)],
        deploy,
    };
    let to_bridge = |n: u8, outcome: Option<ChildOutcome>| ChildTransaction {
        message_id: format!("{n:02x}").repeat(32),
        dst: format!("0:{BRIDGE}"),
        outcome,
    };
    let mut transactions = vec![];
    let mut children = HashMap::new();
    let mut s = client.script();
    s.events.clear();
    for (i, life) in lives.iter().enumerate() {
        s.events.insert(
            tx(life.callback),
            life.events.iter().map(|e| e.to_string()).collect(),
        );
        transactions.push(account_tx(life.deploy, true));
        children.insert(tx(life.deploy), vec![to_bridge(
            life.deploy,
            Some(ChildOutcome {
                tx_hash: tx(life.callback),
                exit_code: Some(0),
                aborted: false,
            }),
        )]);
        children.insert(
            tx(life.callback),
            life.sent
                .iter()
                .map(|dst| ChildTransaction {
                    message_id: format!("{:02x}", life.callback).repeat(32),
                    dst: dst.clone(),
                    outcome: None,
                })
                .collect(),
        );
        s.messages.insert(
            format!("{:02x}", life.deploy).repeat(32),
            Ok(Some(MessageInfo {
                message_id: format!("{:02x}", life.deploy).repeat(32),
                src: format!("0:{VOUCHER}"),
                dst: format!("0:{BRIDGE}"),
                body_base64: Some(body.to_owned()),
                dst_transaction: None,
            })),
        );
        if i + 1 < lives.len() {
            // The release: the voucher deletes itself and sends what it holds
            // to the bridge. Not a deploy, and not a callback.
            let release = life.deploy + 1;
            transactions.push(account_tx(release, false));
            children.insert(tx(release), vec![to_bridge(
                release,
                Some(ChildOutcome {
                    tx_hash: tx(release + 100),
                    exit_code: Some(0),
                    aborted: false,
                }),
            )]);
        }
    }
    s.histories.insert(
        VOUCHER.to_owned(),
        Ok(AccountHistory {
            transactions,
            index_time_unix_min: 2_000,
        }),
    );
    s.children = Some(children);
    s.getter = Some(json!({ "listed": true, "tokenId": "3" }));
}

/// The bridge released the voucher of a deposit it could not pay, and a
/// later `finalizeDeposit` deployed it again: the callback of the latest
/// deploy decides, and the release's transfer to the bridge is no callback.
#[tokio::test]
async fn the_latest_deploy_of_the_voucher_decides_and_a_release_is_no_callback() {
    let client = Arc::new(FakeClient::default());
    let body = confirm_body(
        "confirmTokenDeposit",
        Some(&format!("0x{}", "55".repeat(20))),
    )
    .await;
    let recipient = format!("0:{}", "77".repeat(32));
    let released = Incarnation {
        deploy: 10,
        callback: 20,
        sent: vec![format!("0:{VOUCHER}")],
        events: vec![DEPOSIT_REFUSED_DST],
    };
    let paid = Incarnation {
        deploy: 30,
        callback: 40,
        sent: vec![recipient],
        events: vec![DEPOSIT_FINALIZED_DST],
    };
    let read = with_voucher_code(reader(&client));
    voucher_lives(&client, &body, &[released, paid]);
    let callback = read
        .voucher_callback(&shellnet_identity())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(callback.outcome, CallbackOutcome::Paid);
    assert_eq!(callback.details.callback_tx, Some(hex::encode(tx(40))));
}

/// A successful callback paid the deposit or released the voucher as the
/// bridge's event in it says, whatever it sent: a deposit may name its own
/// voucher's address as its recipient, and then the payout goes where a
/// release goes. A callback whose event is not seen, or with both, is not
/// judged.
#[tokio::test]
async fn a_successful_callback_is_paid_or_released_by_the_bridges_event() {
    let client = Arc::new(FakeClient::default());
    let body = confirm_body(
        "confirmTokenDeposit",
        Some(&format!("0x{}", "55".repeat(20))),
    )
    .await;
    let read = with_voucher_code(reader(&client));
    let recipient = format!("0:{}", "77".repeat(32));
    let voucher = format!("0:{VOUCHER}");
    for (sent, events, outcome) in [
        (
            &recipient,
            vec![DEPOSIT_FINALIZED_DST],
            Some(CallbackOutcome::Paid),
        ),
        (
            &voucher,
            vec![DEPOSIT_REFUSED_DST],
            Some(CallbackOutcome::Released),
        ),
        (
            &voucher,
            vec![DEPOSIT_FINALIZED_DST],
            Some(CallbackOutcome::Paid),
        ),
        (&recipient, vec![], None),
        (
            &recipient,
            vec![DEPOSIT_FINALIZED_DST, DEPOSIT_REFUSED_DST],
            None,
        ),
    ] {
        voucher_lives(&client, &body, &[Incarnation {
            deploy: 10,
            callback: 20,
            sent: vec![sent.clone()],
            events: events.clone(),
        }]);
        assert_eq!(
            read.voucher_callback(&shellnet_identity())
                .await
                .unwrap()
                .map(|c| c.outcome),
            outcome,
            "{sent} {events:?}"
        );
    }
}

/// The token of a callback is the one the bridge registers for its EVM token
/// on its chain: USDC, NACKL, or none when the bridge does not list it now.
#[tokio::test]
async fn the_token_of_a_callback_is_the_one_the_bridge_registers() {
    let client = Arc::new(FakeClient::default());
    let body = confirm_body(
        "confirmTokenDeposit",
        Some(&format!("0x{}", "55".repeat(20))),
    )
    .await;
    let read = with_voucher_code(reader(&client));
    let failed = Some(ChildOutcome {
        tx_hash: tx(3),
        exit_code: Some(214),
        aborted: true,
    });
    for (registry, token_id) in [
        (json!({ "listed": true, "tokenId": "3" }), Some(3)),
        (json!({ "listed": true, "tokenId": "1" }), Some(1)),
        (json!({ "listed": false, "tokenId": "0" }), None),
    ] {
        voucher_chain(&client, body.clone(), failed.clone());
        client.script().getter = Some(registry.clone());
        let callback = read
            .voucher_callback(&shellnet_identity())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(callback.details.token_id, token_id, "{registry}");
    }
    // A registry that cannot be read is an error, not "no token".
    voucher_chain(&client, body, failed);
    client.script().getter = None;
    assert!(read.voucher_callback(&shellnet_identity()).await.is_err());
}

#[tokio::test]
async fn a_wallet_transaction_is_found_in_its_history_when_the_message_is_not() {
    let client = Arc::new(FakeClient::default());
    let wallet = wallet_address(&"dd".repeat(32));
    let id = "ab".repeat(32);
    client.script().histories.insert(
        "dd".repeat(32),
        Ok(AccountHistory {
            transactions: vec![
                AccountTransaction {
                    tx_hash: tx(1),
                    now: 100,
                    aborted: true,
                    in_message_id: Some("ef".repeat(32)),
                    out_message_ids: vec![],
                    deploy: false,
                },
                AccountTransaction {
                    tx_hash: tx(2),
                    now: 101,
                    aborted: false,
                    in_message_id: Some(id.to_ascii_uppercase()),
                    out_message_ids: vec![],
                    deploy: false,
                },
            ],
            index_time_unix_min: 200,
        }),
    );
    let read = reader(&client);
    // The history is read back to the bound it is given, not from the
    // wallet's first transaction.
    assert_eq!(
        read.wallet_tx(&wallet.to_string(), &id, 1_000)
            .await
            .unwrap(),
        Some(WalletTx {
            hash: tx(2),
            aborted: false
        })
    );
    assert_eq!(client.calls(), [
        format!("get_message {id}"),
        format!("account_transactions {} 1000 {}", "dd".repeat(32), u64::MAX),
    ]);
    // An aborted transaction of the history is reported as one.
    assert_eq!(
        read.wallet_tx(&wallet.to_string(), &"ef".repeat(32), 1_000)
            .await
            .unwrap(),
        Some(WalletTx {
            hash: tx(1),
            aborted: true
        })
    );
    // Not there either: not visible, which proves nothing.
    assert_eq!(
        read.wallet_tx(&wallet.to_string(), &"01".repeat(32), 1_000)
            .await
            .unwrap(),
        None
    );
    // A history that cannot be read is an error.
    let other = wallet_address(&"ee".repeat(32));
    assert!(read
        .wallet_tx(&other.to_string(), &id, 1_000)
        .await
        .is_err());
}

#[tokio::test]
async fn a_message_found_by_its_id_counts_only_if_it_went_to_the_wallet() {
    let client = Arc::new(FakeClient::default());
    let id = "ab".repeat(32);
    let message = |dst: String, aborted: bool| MessageInfo {
        message_id: id.clone(),
        src: String::new(),
        dst,
        body_base64: None,
        dst_transaction: Some(ChildOutcome {
            tx_hash: tx(9),
            exit_code: Some(0),
            aborted,
        }),
    };
    let to_wallet = format!("0:{}", "dd".repeat(32));
    client
        .script()
        .messages
        .insert(id.clone(), Ok(Some(message(to_wallet.clone(), false))));
    let read = reader(&client);
    let wallet = wallet_address(&"dd".repeat(32)).to_string();
    assert_eq!(
        read.wallet_tx(&wallet, &id, 0).await.unwrap(),
        Some(WalletTx {
            hash: tx(9),
            aborted: false
        })
    );
    // An aborted transaction is reported as one.
    client
        .script()
        .messages
        .insert(id.clone(), Ok(Some(message(to_wallet, true))));
    assert_eq!(
        read.wallet_tx(&wallet, &id, 0).await.unwrap(),
        Some(WalletTx {
            hash: tx(9),
            aborted: true
        })
    );
    client.script().messages.insert(
        id.clone(),
        Ok(Some(message(format!("0:{}", "ee".repeat(32)), false))),
    );
    assert!(read.wallet_tx(&wallet, &id, 0).await.is_err());
}

#[tokio::test]
async fn the_bridge_transaction_is_the_one_that_took_the_wallets_message() {
    let client = Arc::new(FakeClient::default());
    let read = reader(&client);
    client.script().children = Some(HashMap::from([
        (tx(1), vec![ChildTransaction {
            message_id: "aa".repeat(32),
            dst: format!("0:{BRIDGE}"),
            outcome: Some(ChildOutcome {
                tx_hash: tx(2),
                exit_code: Some(231),
                aborted: true,
            }),
        }]),
        (tx(3), vec![ChildTransaction {
            message_id: "bb".repeat(32),
            dst: format!("0:{BRIDGE}"),
            outcome: None,
        }]),
        (tx(4), vec![ChildTransaction {
            message_id: "cc".repeat(32),
            dst: format!("0:{}", "99".repeat(32)),
            outcome: None,
        }]),
    ]));
    assert_eq!(
        read.bridge_tx(&tx(1)).await.unwrap(),
        Some(BridgeTx {
            hash: tx(2),
            aborted: true,
            exit_code: Some(231),
        })
    );
    assert_eq!(
        read.bridge_tx(&tx(3)).await.unwrap(),
        None,
        "not visible yet"
    );
    // A wallet transaction whose internal messages all went elsewhere is not
    // this attempt's.
    assert!(read.bridge_tx(&tx(4)).await.is_err());
    // No internal message at all is also what an index that has the
    // transaction but not yet its messages shows: not visible yet.
    assert_eq!(read.bridge_tx(&tx(5)).await.unwrap(), None);
    client.script().children = None;
    assert!(read.bridge_tx(&tx(1)).await.is_err());
}

#[tokio::test]
async fn settle_tells_a_failed_callback_from_a_failed_deploy_and_cannot_settle_without_reads() {
    let client = Arc::new(FakeClient::default());
    let read = reader(&client);
    let child = |n: u8, dst: &str, code: Option<i32>| ChildTransaction {
        message_id: format!("{n:02x}").repeat(32),
        dst: dst.to_owned(),
        outcome: code.map(|c| ChildOutcome {
            tx_hash: tx(n),
            exit_code: Some(c),
            aborted: c != 0,
        }),
    };
    // The callback's transaction emitted `events`, and sent what goes with
    // each: the payout to the recipient, or the voucher's `release`.
    let recipient = format!("0:{}", "43".repeat(32));
    let chain = |deploy: Option<i32>, confirm: Option<i32>, events: &[&str]| {
        let mut s = client.script();
        s.children = Some(HashMap::from([
            (tx(1), vec![child(2, "0:voucher", deploy)]),
            (tx(2), vec![child(3, "0:bridge", confirm)]),
            (
                tx(3),
                events
                    .iter()
                    .map(|e| {
                        let dst = if *e == DEPOSIT_REFUSED_DST {
                            "0:voucher"
                        } else {
                            &recipient
                        };
                        child(4, dst, None)
                    })
                    .collect(),
            ),
        ]));
        s.events = HashMap::from([(tx(3), events.iter().map(|e| e.to_string()).collect())]);
    };
    for (deploy, confirm, events, settled) in [
        (
            Some(0),
            Some(0),
            vec![DEPOSIT_FINALIZED_DST],
            Some(Settled::Credited),
        ),
        (Some(0), Some(241), vec![], Some(Settled::CallbackFailed)),
        (Some(51), None, vec![], Some(Settled::VoucherExisted)),
        // A callback whose event is not visible yet is not a credit.
        (Some(0), Some(0), vec![], None),
        (Some(0), None, vec![], None),
        (None, None, vec![], None),
    ] {
        chain(deploy, confirm, &events);
        assert_eq!(
            read.settle(&tx(1)).await.unwrap(),
            settled,
            "{deploy:?} {confirm:?} {events:?}"
        );
    }
    // A callback that released its voucher minted nothing.
    chain(Some(0), Some(0), &[DEPOSIT_REFUSED_DST]);
    assert!(matches!(
        read.settle(&tx(1)).await.unwrap(),
        Some(Settled::Released { reason }) if reason.contains("released voucher 0:voucher")
    ));
    chain(Some(9), None, &[]);
    assert!(matches!(
        read.settle(&tx(1)).await.unwrap(),
        Some(Settled::VoucherNotDeployed { reason }) if reason.contains("nothing was minted")
    ));
    client.script().children = None;
    assert!(read.settle(&tx(1)).await.is_err());
}

/// `true` only for exit code zero, not aborted; `false` only for aborted or
/// a non-zero exit code; a transaction without an exit code that is not
/// aborted is not judged.
#[tokio::test]
async fn a_callback_without_an_exit_code_is_not_judged() {
    let client = Arc::new(FakeClient::default());
    let body = confirm_body(
        "confirmTokenDeposit",
        Some(&format!("0x{}", "55".repeat(20))),
    )
    .await;
    let read = with_voucher_code(reader(&client));
    let outcome = |exit_code, aborted| {
        Some(ChildOutcome {
            tx_hash: tx(3),
            exit_code,
            aborted,
        })
    };
    voucher_chain(&client, body.clone(), outcome(None, false));
    assert_eq!(
        read.voucher_callback(&shellnet_identity()).await.unwrap(),
        None
    );
    voucher_chain(&client, body, outcome(None, true));
    assert_eq!(
        read.voucher_callback(&shellnet_identity())
            .await
            .unwrap()
            .unwrap()
            .outcome,
        CallbackOutcome::Failed
    );
    // The callback's transaction in `settle`: the same rule.
    let child = |n: u8, exit_code, aborted| ChildTransaction {
        message_id: format!("{n:02x}").repeat(32),
        dst: "0:any".to_owned(),
        outcome: Some(ChildOutcome {
            tx_hash: tx(n),
            exit_code,
            aborted,
        }),
    };
    client.script().children = Some(HashMap::from([
        (tx(1), vec![child(2, Some(0), false)]),
        (tx(2), vec![child(3, None, false)]),
    ]));
    assert_eq!(read.settle(&tx(1)).await.unwrap(), None);
}

/// The wallet path decides on what it reads: an account whose state cannot
/// be read is an error, never "no voucher" or "not active".
#[tokio::test]
async fn an_account_whose_state_cannot_be_read_is_an_error_on_the_wallet_path() {
    let client = Arc::new(FakeClient::default());
    client
        .script()
        .unreadable_accounts
        .insert(VOUCHER.to_owned());
    let read = with_voucher_code(reader(&client));
    assert!(read.voucher_active(&shellnet_identity()).await.is_err());
    let account = "dd".repeat(32);
    client.script().unreadable_accounts.insert(account.clone());
    let node = Arc::new(FakeNode::default());
    let err = io_with(
        &client,
        &node,
        &account,
        generate_random_sign_keys(ctx()).unwrap(),
    )
    .check_wallet()
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains(&account) && err.contains("could not be read"),
        "{err}"
    );
}

/// A transaction answer without the abort flag of a child's transaction is
/// an error on the wallet path, never "not aborted".
#[tokio::test]
async fn a_transaction_answer_without_its_abort_flag_is_an_error_on_the_wallet_path() {
    let client = Arc::new(FakeClient::default());
    let read = reader(&client);
    let child = |n: u8, dst: &str, exit_code: i32, aborted: bool| ChildTransaction {
        message_id: format!("{n:02x}").repeat(32),
        dst: dst.to_owned(),
        outcome: Some(ChildOutcome {
            tx_hash: tx(n),
            exit_code: Some(exit_code),
            aborted,
        }),
    };
    // Wallet transaction 1 to the bridge's 2; the bridge's transaction 5 set
    // off the voucher's 6, whose callback ran in 7, aborted.
    client.script().children = Some(HashMap::from([
        (tx(1), vec![child(2, &format!("0:{BRIDGE}"), 0, true)]),
        (tx(5), vec![child(6, "0:voucher", 0, false)]),
        (tx(6), vec![child(7, &format!("0:{BRIDGE}"), 0, true)]),
    ]));
    client.script().unreadable_children.extend([tx(1), tx(6)]);
    assert!(read.bridge_tx(&tx(1)).await.is_err());
    assert!(read.settle(&tx(5)).await.is_err());
    // The voucher's callback read through an answer without the flag.
    let body = confirm_body(
        "confirmTokenDeposit",
        Some(&format!("0x{}", "55".repeat(20))),
    )
    .await;
    voucher_chain(
        &client,
        body,
        Some(ChildOutcome {
            tx_hash: tx(3),
            exit_code: Some(0),
            aborted: true,
        }),
    );
    client.script().unreadable_children.insert(tx(2));
    let read = with_voucher_code(reader(&client));
    assert!(read.voucher_callback(&shellnet_identity()).await.is_err());
}

/// A public key that does not belong to the secret key would pass the
/// custodian check and then fail every signature: refused at start, and the
/// text does not carry the secret.
#[test]
fn a_key_pair_whose_public_key_is_not_its_secrets_is_refused() {
    let client = Arc::new(FakeClient::default());
    let (ours, theirs) = (
        generate_random_sign_keys(ctx()).unwrap(),
        generate_random_sign_keys(ctx()).unwrap(),
    );
    let account = "dd".repeat(32);
    let mixed = KeyPair {
        public: ours.public.clone(),
        secret: theirs.secret.clone(),
    };
    let err = SdkWalletIo::new(reader(&client), wallet_address(&account), mixed)
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains(&account), "{err}");
    assert!(!err.contains(&theirs.secret), "{err}");
    assert!(SdkWalletIo::new(reader(&client), wallet_address(&account), ours).is_ok());
}

// ─────────────────────────────────────────────────────────────────────
// absence
// ─────────────────────────────────────────────────────────────────────

const EXPIRE: u64 = 1_800_000_000;
const RESERVED: u64 = EXPIRE - 120;

fn attempt() -> WalletAttempt {
    WalletAttempt {
        deposit_id: 3,
        message_id: "ab".repeat(32),
        expire_unix: EXPIRE,
        wallet: wallet_address(&"dd".repeat(32)).to_string(),
        reserved_unix: RESERVED,
        sent: true,
        time_ms: 0,
    }
}

/// The data of an account, base64.
fn data_of(account_boc: &str) -> String {
    let account = tvm_block::Account::construct_from_base64(account_boc).unwrap();
    tvm_types::base64_encode(tvm_types::write_boc(&account.get_data().unwrap()).unwrap())
}

/// `_timestamp` of a wallet's data, read with the whole ABI of its version.
fn timestamp_of(data: &str, abi: Abi) -> u64 {
    let decoded =
        tvm_client::abi::decode_account_data(ctx(), tvm_client::abi::ParamsOfDecodeAccountData {
            abi,
            data: data.to_owned(),
            allow_partial: false,
        })
        .unwrap();
    decoded.data["_timestamp"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

/// A deployed wallet's data and its `_timestamp`: the time of the message
/// that deployed it, which the wallet's replay protection stored.
async fn wallet_data() -> (String, u64) {
    let keys = generate_random_sign_keys(ctx()).unwrap();
    let (_, boc) = deployed_wallet(&keys, &[&keys], 1_000_000_000).await;
    let data = data_of(&boc);
    let timestamp = timestamp_of(&data, wallet_abi());
    assert!(timestamp > 0);
    (data, timestamp)
}

/// The wallet of [`attempt`] with `data`, and the index time of the answer.
fn wallet_state(client: &FakeClient, index_time: Answer<u64>, data: Option<&str>) {
    let mut s = client.script();
    s.index_time = Some(index_time);
    if let Some(data) = data {
        s.accounts.insert(
            "dd".repeat(32),
            Ok(AccountInfo {
                active: true,
                code_hash: None,
                data: Some(data.to_owned()),
            }),
        );
    }
}

/// The wallet's replay protection keeps the time of the last external
/// message it accepted, which is what `absence` reads: a message the wallet
/// ran leaves `_timestamp` at the time it was signed with.
#[tokio::test]
async fn a_message_the_wallet_ran_leaves_its_time_as_the_wallets_timestamp() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let keys = generate_random_sign_keys(ctx()).unwrap();
    let (_, witness) = event(2, 600);
    let value = 1_000_000_000;
    let (account, boc) = deployed_wallet(&keys, &[&keys], 10 * value).await;
    let io = io_with(&client, &node, &account, keys);
    let msg = io.sign(&witness, value).await.unwrap();
    assert!(
        msg.time_ms > timestamp_of(&data_of(&boc), wallet_abi()),
        "{msg:?}"
    );
    let ran = run_executor(ctx(), ParamsOfRunExecutor {
        message: msg.boc_base64.clone(),
        account: AccountForExecutor::Account {
            boc,
            unlimited_balance: Some(false),
        },
        execution_options: Some(node_options().unwrap()),
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(
        timestamp_of(&data_of(&ran.account), wallet_abi()),
        msg.time_ms
    );
}

#[tokio::test]
async fn absence_waits_for_the_index_to_pass_the_messages_expiry() {
    let (data, timestamp) = wallet_data().await;
    for index_time in [EXPIRE + 10, EXPIRE + 60] {
        let client = Arc::new(FakeClient::default());
        wallet_state(&client, Ok(index_time), Some(&data));
        let a = WalletAttempt {
            time_ms: timestamp + 1,
            ..attempt()
        };
        assert_eq!(reader(&client).absence(&a).await.unwrap(), Absence::NotYet);
    }
}

/// A wallet accepts no external message at or before its `_timestamp`. One
/// below the message's time, read once the message has expired, proves the
/// message never ran, however little history the node keeps. At or past it,
/// this message or a later one ran: unknown.
#[tokio::test]
async fn a_wallet_timestamp_below_the_messages_time_confirms_it_never_ran() {
    let (data, timestamp) = wallet_data().await;
    let client = Arc::new(FakeClient::default());
    wallet_state(&client, Ok(EXPIRE + 120), Some(&data));
    let read = reader(&client);
    let at = |time_ms| WalletAttempt {
        time_ms,
        ..attempt()
    };
    assert_eq!(
        read.absence(&at(timestamp + 1)).await.unwrap(),
        Absence::Confirmed
    );
    for time_ms in [timestamp, timestamp - 1] {
        assert_eq!(
            read.absence(&at(time_ms)).await.unwrap(),
            Absence::Unknown(UNKNOWN_RAN_SINCE)
        );
    }
    // An attempt recorded without its message's time cannot be judged by it.
    assert_eq!(
        read.absence(&attempt()).await.unwrap(),
        Absence::Unknown(UNKNOWN_NO_TIME)
    );
    // The wallet's history is not read.
    assert!(
        client
            .calls()
            .iter()
            .all(|c| !c.starts_with("account_transactions")),
        "{:?}",
        client.calls()
    );
}

#[tokio::test]
async fn a_wallet_state_that_cannot_be_read_or_judged_confirms_nothing() {
    let (data, timestamp) = wallet_data().await;
    let a = WalletAttempt {
        time_ms: timestamp + 1,
        ..attempt()
    };
    // The read fails, or the client cannot make it: not yet.
    let client = Arc::new(FakeClient::default());
    wallet_state(&client, Err("down".into()), Some(&data));
    assert_eq!(reader(&client).absence(&a).await.unwrap(), Absence::NotYet);
    let client = Arc::new(FakeClient::default());
    assert_eq!(reader(&client).absence(&a).await.unwrap(), Absence::NotYet);
    // No wallet account, or data that is not a wallet's: unknown.
    let client = Arc::new(FakeClient::default());
    wallet_state(&client, Ok(EXPIRE + 120), None);
    assert_eq!(
        reader(&client).absence(&a).await.unwrap(),
        Absence::Unknown(UNKNOWN_NO_STATE)
    );
    let client = Arc::new(FakeClient::default());
    wallet_state(&client, Ok(EXPIRE + 120), Some("te6ccgEBAQEAAgAAAA=="));
    assert_eq!(
        reader(&client).absence(&a).await.unwrap(),
        Absence::Unknown(UNKNOWN_UNREADABLE)
    );
}

// ─────────────────────────────────────────────────────────────────────
// Sending and awaiting
// ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn send_hands_the_node_exactly_the_signed_message_once() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let io = io(&client, &node);
    let msg = io.sign(&event(2, 600).1, 1_000).await.unwrap();
    *node.send_answer.lock().unwrap() = Some(Err(node_error("QUEUE_OVERFLOW", Some(0))));
    assert!(matches!(io.send(&msg).await, SendAnswer::NotTaken { .. }));
    assert_eq!(*node.sent.lock().unwrap(), [(
        msg.boc_base64.clone(),
        WALLET_DAPP.to_owned()
    )]);
}

#[tokio::test]
async fn await_sent_passes_the_signed_message_and_the_answers_tx_hash() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let io = io(&client, &node);
    let msg = io.sign(&event(2, 600).1, 1_000).await.unwrap();
    let tx_hash = "cd".repeat(32);
    let found = |id: &str, in_msg: &str| ResultOfProcessMessage {
        transaction: json!({ "id": id, "in_msg": in_msg, "aborted": false }),
        ..Default::default()
    };
    *node.wait_answer.lock().unwrap() = Some(Ok(found(&tx_hash, &msg.message_id)));
    assert_eq!(
        io.await_sent(&msg, &tx_hash).await.unwrap(),
        Some([0xcd; 32])
    );
    assert_eq!(*node.waited.lock().unwrap(), [(
        msg.boc_base64.clone(),
        Some(tx_hash.clone())
    )]);
    // Not shown in time: unknown.
    *node.wait_answer.lock().unwrap() = Some(Err(ClientError::with_code_message(
        507,
        "Message expired".into(),
    )));
    assert_eq!(io.await_sent(&msg, &tx_hash).await.unwrap(), None);
    // Another transaction, or one of another message, is not this one.
    *node.wait_answer.lock().unwrap() = Some(Ok(found(&"ef".repeat(32), &msg.message_id)));
    assert!(io.await_sent(&msg, &tx_hash).await.is_err());
    *node.wait_answer.lock().unwrap() = Some(Ok(found(&tx_hash, &"01".repeat(32))));
    assert!(io.await_sent(&msg, &tx_hash).await.is_err());
}

// ─────────────────────────────────────────────────────────────────────
// The wallet's state: check_wallet and its local run
// ─────────────────────────────────────────────────────────────────────

const WALLET_TVC: &[u8] =
    include_bytes!("../../tests/fixtures/UpdateCustodianMultisigWallet_v2.tvc");
const WALLET_V1_TVC: &[u8] =
    include_bytes!("../../tests/fixtures/UpdateCustodianMultisigWallet.tvc");
const BRIDGE_TVC: &[u8] =
    include_bytes!("../../../../contracts/an/0.80.1_compiled/exchange/eccBridge.tvc");

/// A v2 wallet deployed with `owners` as custodians and `grams` of balance:
/// its account id and its state.
async fn deployed_wallet(deployer: &KeyPair, owners: &[&KeyPair], grams: u64) -> (String, String) {
    let input = json!({
        "owners_pubkey": owners.iter().map(|k| format!("0x{}", k.public)).collect::<Vec<_>>(),
        "owners_address": [],
        "reqConfirms": 1,
        "reqConfirmsData": 1,
        "value": 0,
        "minBalance": "0",
        "targetBalance": "0",
    });
    deployed(WALLET_TVC, wallet_abi(), input, deployer, grams).await
}

/// `tvc` deployed by its constructor with `input`, then given `grams` of
/// balance: its account id and its state.
async fn deployed(
    tvc: &[u8],
    abi: Abi,
    input: Value,
    deployer: &KeyPair,
    grams: u64,
) -> (String, String) {
    let ctx = ctx();
    let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
        abi,
        deploy_set: Some(DeploySet {
            tvc: Some(tvm_types::base64_encode(tvc)),
            initial_data: Some(json!({ "_pubkey": format!("0x{}", deployer.public) })),
            ..Default::default()
        }),
        call_set: CallSet::some_with_function_and_input("constructor", input),
        signer: Signer::Keys {
            keys: deployer.clone(),
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let deployed = run_executor(ctx, ParamsOfRunExecutor {
        message: encoded.message,
        account: AccountForExecutor::Uninit,
        execution_options: Some(node_options().unwrap()),
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut account = tvm_block::Account::construct_from_base64(&deployed.account).unwrap();
    account.set_balance(CurrencyCollection::with_grams(grams));
    let id = encoded.address.split_once(':').unwrap().1.to_owned();
    (
        id,
        tvm_types::base64_encode(account.write_to_bytes().unwrap()),
    )
}

fn active(client: &FakeClient, account: &str, active: bool) {
    client.script().accounts.insert(
        account.to_owned(),
        Ok(AccountInfo {
            active,
            code_hash: None,
            data: None,
        }),
    );
}

#[tokio::test]
async fn a_wallet_that_is_not_active_is_reported_at_start() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let keys = generate_random_sign_keys(ctx()).unwrap();
    let account = "dd".repeat(32);
    let io = io_with(&client, &node, &account, keys);
    let err = io.check_wallet().await.unwrap_err().to_string();
    assert!(
        err.contains(&account) && err.contains("no such account"),
        "{err}"
    );
    active(&client, &account, false);
    let err = io.check_wallet().await.unwrap_err().to_string();
    assert!(
        err.contains(&account) && err.contains("not active"),
        "{err}"
    );
    assert!(
        node.reads.lock().unwrap().is_empty(),
        "no state read for an inactive account"
    );
}

#[tokio::test]
async fn a_wallet_with_two_custodians_is_reported_at_start() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let (ours, theirs) = (
        generate_random_sign_keys(ctx()).unwrap(),
        generate_random_sign_keys(ctx()).unwrap(),
    );
    let (account, boc) = deployed_wallet(&ours, &[&ours, &theirs], 1_000_000_000).await;
    active(&client, &account, true);
    node.bocs.lock().unwrap().insert(account.clone(), boc);
    let err = io_with(&client, &node, &account, ours)
        .check_wallet()
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&account) && err.contains("2 custodians"),
        "{err}"
    );
}

#[tokio::test]
async fn a_v2_wallet_of_one_custodian_passes_the_check_only_with_its_key() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let (ours, theirs) = (
        generate_random_sign_keys(ctx()).unwrap(),
        generate_random_sign_keys(ctx()).unwrap(),
    );
    let (account, boc) = deployed_wallet(&ours, &[&ours], 1_000_000_000).await;
    active(&client, &account, true);
    node.bocs.lock().unwrap().insert(account.clone(), boc);
    io_with(&client, &node, &account, ours.clone())
        .check_wallet()
        .await
        .unwrap();
    let err = io_with(&client, &node, &account, theirs.clone())
        .check_wallet()
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&account) && err.contains(&theirs.public),
        "{err}"
    );
}

/// A v1 wallet of one custodian: no `minBalance`, `targetBalance` or
/// `dapp_id`.
async fn deployed_v1_wallet(deployer: &KeyPair, grams: u64) -> (String, String) {
    let input = json!({
        "owners_pubkey": [format!("0x{}", deployer.public)],
        "owners_address": [],
        "reqConfirms": 1,
        "reqConfirmsData": 1,
        "value": 0,
    });
    deployed(WALLET_V1_TVC, wallet_v1_abi(), input, deployer, grams).await
}

/// A v1 wallet of one custodian passes the check, and the call signed for it
/// is its own `sendTransaction`, without `dapp_id`: it runs on the wallet, and
/// leaves the message's time as the wallet's `_timestamp`, as v2 does.
#[tokio::test]
async fn a_v1_wallet_of_one_custodian_passes_the_check_and_runs_its_own_call() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let keys = generate_random_sign_keys(ctx()).unwrap();
    let value = 1_000_000_000;
    let (account, boc) = deployed_v1_wallet(&keys, 10 * value).await;
    active(&client, &account, true);
    node.bocs
        .lock()
        .unwrap()
        .insert(account.clone(), boc.clone());
    let io = SdkWalletIo::new(reader(&client), wallet_address(&account), keys)
        .unwrap()
        .with_node(node.clone());
    assert_eq!(io.version(), None);
    io.check_wallet().await.unwrap();
    assert_eq!(io.version(), Some(WalletVersion::V1));

    let (_, witness) = event(2, 600);
    let msg = io.sign(&witness, value).await.unwrap();
    assert!(io.dry_run_wallet(&msg).await.unwrap().ok);
    let ran = run_executor(ctx(), ParamsOfRunExecutor {
        message: msg.boc_base64.clone(),
        account: AccountForExecutor::Account {
            boc,
            unlimited_balance: Some(false),
        },
        execution_options: Some(node_options().unwrap()),
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(
        timestamp_of(&data_of(&ran.account), wallet_v1_abi()),
        msg.time_ms
    );
    // The relayer's own reading of `_timestamp`, which decodes only the fields
    // both versions share, reads it too.
    assert_eq!(
        super::wallet_timestamp(&ctx(), &data_of(&ran.account)).unwrap(),
        msg.time_ms
    );
}

/// Nothing is signed for a wallet whose version was not told by the check:
/// a call by the wrong ABI would not be its `sendTransaction`.
#[tokio::test]
async fn a_wallet_that_was_not_checked_signs_nothing() {
    let client = Arc::new(FakeClient::default());
    let io = SdkWalletIo::new(
        reader(&client),
        wallet_address(&"dd".repeat(32)),
        generate_random_sign_keys(ctx()).unwrap(),
    )
    .unwrap();
    let (_, witness) = event(2, 600);
    let err = io.sign(&witness, 1).await.unwrap_err().to_string();
    assert!(err.contains("not checked"), "{err}");
}

#[tokio::test]
async fn an_account_that_is_not_a_v2_wallet_is_reported_at_start() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let keys = generate_random_sign_keys(ctx()).unwrap();
    // The bridge's code has a getVersion of the same signature, which names
    // the bridge.
    let input = json!({
        "pubkey": format!("0x{}", keys.public),
        "usdcWallet": format!("0:{}", "00".repeat(32)),
    });
    let (account, boc) = deployed(BRIDGE_TVC, bridge_abi(), input, &keys, 1_000_000_000).await;
    active(&client, &account, true);
    node.bocs.lock().unwrap().insert(account.clone(), boc);
    let err = io_with(&client, &node, &account, keys)
        .check_wallet()
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&account)
            && err.contains("not an UpdateCustodianMultisigWallet 1.x or 2.x")
            && err.contains("\"eccBridge\""),
        "{err}"
    );
}

#[tokio::test]
async fn the_wallets_local_run_reads_its_current_state_and_includes_the_fees() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let keys = generate_random_sign_keys(ctx()).unwrap();
    let (_, witness) = event(2, 600);
    let value = 1_000_000_000;
    let (account, rich) = deployed_wallet(&keys, &[&keys], 10 * value).await;
    let (_, exact) = deployed_wallet(&keys, &[&keys], value).await;
    let io = io_with(&client, &node, &account, keys);
    let msg = io.sign(&witness, value).await.unwrap();
    node.bocs.lock().unwrap().insert(account.clone(), rich);
    assert_eq!(io.dry_run_wallet(&msg).await.unwrap(), LocalRun {
        ok: true,
        exit_code: Some(0),
        refusal: None,
    });
    // The same message on a balance of exactly the value: the forwarding
    // fee and the wallet's own gas do not fit, its action phase fails.
    let mut account_state = tvm_block::Account::construct_from_base64(&exact).unwrap();
    account_state.set_addr(format!("0:{account}").parse().unwrap());
    node.bocs.lock().unwrap().insert(
        account.clone(),
        tvm_types::base64_encode(account_state.write_to_bytes().unwrap()),
    );
    let run = io.dry_run_wallet(&msg).await.unwrap();
    assert!(!run.ok, "{run:?}");
    assert_eq!(run.refusal, Some(Refusal::NoFunds), "{run:?}");
    assert_eq!(*node.reads.lock().unwrap(), [account.clone(), account]);
    // No state is an error, not a run.
    node.bocs.lock().unwrap().clear();
    assert!(io.dry_run_wallet(&msg).await.is_err());
}

/// A message signed with a key that is not the wallet's custodian is refused
/// by the wallet's own code, however rich the wallet: a code, and no refusal
/// that a top-up would lift.
#[tokio::test]
async fn the_wallets_local_run_of_a_strangers_message_is_its_codes_refusal() {
    let (client, node) = (
        Arc::new(FakeClient::default()),
        Arc::new(FakeNode::default()),
    );
    let (owner, stranger) = (
        generate_random_sign_keys(ctx()).unwrap(),
        generate_random_sign_keys(ctx()).unwrap(),
    );
    let (_, witness) = event(2, 600);
    let value = 1_000_000_000;
    let (account, rich) = deployed_wallet(&owner, &[&owner], 10 * value).await;
    let io = io_with(&client, &node, &account, stranger);
    let msg = io.sign(&witness, value).await.unwrap();
    node.bocs.lock().unwrap().insert(account, rich);
    let run = io.dry_run_wallet(&msg).await.unwrap();
    assert!(!run.ok, "{run:?}");
    assert!(run.exit_code.is_some_and(|c| c != 0), "{run:?}");
    assert_eq!(run.refusal, None, "{run:?}");
}
