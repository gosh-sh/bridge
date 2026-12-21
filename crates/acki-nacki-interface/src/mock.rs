//! Mock implementations for testing

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use tokio::time::{sleep, Duration};

use crate::{
    account_watch::AccountWatch,
    address::ExtendedAddress,
    error::{AckiNackiError, Result},
    traits::{IAckiNacki, TransactionSender},
    types::{
        AccountInfo, AckiNackiTransaction, ChildTransaction, ContractCallRequest, ExtOutMessage,
        ExtOutPage, TransactionReceipt, TransactionStatus, TxHash,
    },
};

type GetterResponses = HashMap<(String, String, String), serde_json::Value>;

/// How a node answers a read of an account, in place of its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MockAccountError {
    /// `AccountNotFound` from the finalized state of `thread_id` at `height`.
    NotFound { thread_id: String, height: u64 },
    /// `StateUnavailable`: no state to read the account from right now.
    Unavailable,
    /// A failure that tells nothing about the account: a BK that predates
    /// the typed answers, a proxy, a lost connection.
    Unknown,
}

impl MockAccountError {
    /// [`Self::NotFound`] from thread `00ab` at `height`.
    pub fn missing_at(height: u64) -> Self {
        Self::NotFound {
            thread_id: "00ab".into(),
            height,
        }
    }

    fn error(&self, address: &str) -> AckiNackiError {
        let account = format!("account {address}");
        match self {
            Self::NotFound {
                thread_id,
                height,
            } => AckiNackiError::AccountNotFound {
                account,
                address: address.to_owned(),
                thread_id: Some(thread_id.clone()),
                height: Some(*height),
            },
            Self::Unavailable => AckiNackiError::StateUnavailable {
                account,
                address: address.to_owned(),
                thread_id: None,
                message: "Account state is unavailable, retry later: HTTP 503".to_owned(),
            },
            Self::Unknown => AckiNackiError::NetworkError(format!(
                "Resource not found: /v2/account for {address}"
            )),
        }
    }
}

/// Mock Acki Nacki blockchain for testing
#[derive(Debug, Clone)]
pub struct MockAckiNacki {
    /// Stored transactions
    transactions: Arc<Mutex<HashMap<TxHash, AckiNackiTransaction>>>,
    /// Transaction receipts
    receipts: Arc<Mutex<HashMap<TxHash, TransactionReceipt>>>,
    /// Current block number
    block_number: Arc<Mutex<u64>>,
    /// Whether to simulate failures
    fail_mode: Arc<Mutex<bool>>,
    next_call_error: Arc<Mutex<Option<AckiNackiError>>>,
    getter_responses: Arc<Mutex<GetterResponses>>,
    /// What `run_getter` returns; `None` makes it fail.
    getter_response: Arc<Mutex<Option<serde_json::Value>>>,
    /// What `get_internal_children` returns per parent tx; unknown parents
    /// have no children.
    children: Arc<Mutex<HashMap<TxHash, Vec<ChildTransaction>>>>,
    /// What `get_events` returns per transaction; unknown ones emitted none.
    events: Arc<Mutex<HashMap<TxHash, Vec<String>>>>,
    /// Accounts `get_account_info` knows, keyed by account id.
    accounts: Arc<Mutex<HashMap<String, AccountInfo>>>,
    deploys: Arc<Mutex<HashMap<String, TxHash>>>,
    ext_out: Arc<Mutex<HashMap<String, Vec<ExtOutMessage>>>>,
    /// Accounts every `run_getter` of fails, keyed by address.
    account_errors: Arc<Mutex<HashMap<String, MockAccountError>>>,
    /// Every `run_getter`, as it ended, by the account it read.
    watch: Arc<AccountWatch>,
}

impl MockAckiNacki {
    /// Create a new mock instance
    pub fn new() -> Self {
        Self {
            transactions: Arc::new(Mutex::new(HashMap::new())),
            receipts: Arc::new(Mutex::new(HashMap::new())),
            block_number: Arc::new(Mutex::new(1)),
            fail_mode: Arc::new(Mutex::new(false)),
            next_call_error: Default::default(),
            getter_responses: Default::default(),
            getter_response: Arc::new(Mutex::new(None)),
            children: Arc::new(Mutex::new(HashMap::new())),
            events: Arc::new(Mutex::new(HashMap::new())),
            accounts: Arc::new(Mutex::new(HashMap::new())),
            deploys: Arc::new(Mutex::new(HashMap::new())),
            ext_out: Arc::new(Mutex::new(HashMap::new())),
            account_errors: Default::default(),
            watch: Default::default(),
        }
    }

    /// This mock with its getters recorded in `watch`, as
    /// `TvmClientConfig::watch` has a live client do.
    pub fn recording_in(mut self, watch: Arc<AccountWatch>) -> Self {
        self.watch = watch;
        self
    }

    /// Fail every `run_getter` of the account at `address` (as `to` names
    /// it) with `error`, or answer again when `None`.
    pub fn set_account_error(&self, address: &str, error: Option<MockAccountError>) {
        let mut errors = self.account_errors.lock().unwrap();
        match error {
            Some(error) => errors.insert(address.to_owned(), error),
            None => errors.remove(address),
        };
    }

    pub fn set_deploy(&self, account_id: &str, tx: TxHash) {
        self.deploys
            .lock()
            .unwrap()
            .insert(account_id.to_owned(), tx);
    }

    pub fn push_ext_out(&self, account_id: &str, dst: &str, body: &str) {
        self.ext_out
            .lock()
            .unwrap()
            .entry(account_id.to_owned())
            .or_default()
            .push(ExtOutMessage {
                dst: dst.to_owned(),
                body: Some(body.to_owned()),
                created_at: 0,
            });
    }

    /// Return this error once, before recording a contract call.
    pub fn fail_next_call(&self, error: AckiNackiError) {
        *self.next_call_error.lock().unwrap() = Some(error);
    }

    /// Hash every successful `call_contract` returns.
    pub const CALL_TX_HASH: TxHash = {
        let mut h = [0u8; 32];
        h[0] = 0xCC;
        h
    };

    /// Set what `get_internal_children(parent)` returns.
    pub fn set_children(&self, parent: TxHash, children: Vec<ChildTransaction>) {
        self.children.lock().unwrap().insert(parent, children);
    }

    /// Set the destinations of the events `get_events(tx)` returns.
    pub fn set_events(&self, tx: TxHash, events: Vec<String>) {
        self.events.lock().unwrap().insert(tx, events);
    }

    /// Make `get_account_info` report `info` for `account_id`.
    pub fn set_account(&self, account_id: &str, info: AccountInfo) {
        self.accounts
            .lock()
            .unwrap()
            .insert(account_id.to_owned(), info);
    }

    /// Match a getter by contract, method and ABI arguments. Unmatched calls
    /// fail unless a fallback has been configured.
    pub fn set_getter(
        &self,
        to: &str,
        function: &str,
        params: serde_json::Value,
        output: serde_json::Value,
    ) {
        self.getter_responses
            .lock()
            .unwrap()
            .insert((to.into(), function.into(), params.to_string()), output);
    }

    /// Set the decoded output every `run_getter` call returns.
    pub fn set_getter_response(&self, output: serde_json::Value) {
        *self.getter_response.lock().unwrap() = Some(output);
    }

    /// Enable failure mode (all transactions will fail)
    pub fn enable_fail_mode(&self) {
        *self.fail_mode.lock().unwrap() = true;
    }

    /// Disable failure mode
    pub fn disable_fail_mode(&self) {
        *self.fail_mode.lock().unwrap() = false;
    }

    /// Advance block number
    pub fn advance_block(&self) {
        let mut block = self.block_number.lock().unwrap();
        *block += 1;
    }

    /// Get number of transactions
    pub fn transaction_count(&self) -> usize {
        self.transactions.lock().unwrap().len()
    }

    fn getter_answer(
        &self,
        to: &str,
        function: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        if let Some(error) = self.account_errors.lock().unwrap().get(to) {
            return Err(error.error(to));
        }
        if let Some(output) = self.getter_responses.lock().unwrap().get(&(
            to.into(),
            function.into(),
            params.to_string(),
        )) {
            return Ok(output.clone());
        }
        self.getter_response.lock().unwrap().clone().ok_or_else(|| {
            AckiNackiError::NetworkError(format!(
                "MockAckiNacki: no getter response set for {function}"
            ))
        })
    }
}

impl Default for MockAckiNacki {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl IAckiNacki for MockAckiNacki {
    async fn send_transaction(&self, tx: AckiNackiTransaction) -> Result<TxHash> {
        let fail_mode = *self.fail_mode.lock().unwrap();
        if fail_mode {
            return Err(AckiNackiError::transaction_failed(
                "Mock failure mode enabled",
            ));
        }

        let tx_hash = *tx.hash();

        // Store transaction
        self.transactions.lock().unwrap().insert(tx_hash, tx);

        // Create receipt
        let block_number = *self.block_number.lock().unwrap();
        let receipt = TransactionReceipt::new(
            tx_hash,
            TransactionStatus::Confirmed,
            Some(block_number),
            50000,
            vec![],
        );

        self.receipts.lock().unwrap().insert(tx_hash, receipt);

        Ok(tx_hash)
    }

    async fn call_contract(&self, call: ContractCallRequest) -> Result<TxHash> {
        if let Some(error) = self.next_call_error.lock().unwrap().take() {
            return Err(error);
        }
        let tx = AckiNackiTransaction::new(
            Self::CALL_TX_HASH,
            call.from.to_string(),
            call.to.to_string(),
            serde_json::to_vec(&call.params)
                .map_err(|e| AckiNackiError::SerializationError(e.to_string()))?,
            1_000_000,
            0,
        );
        self.send_transaction(tx).await
    }

    async fn get_transaction_status(&self, tx_hash: &TxHash) -> Result<TransactionStatus> {
        let receipts = self.receipts.lock().unwrap();
        receipts
            .get(tx_hash)
            .map(|r| r.status)
            .ok_or_else(|| AckiNackiError::TransactionNotFound(hex::encode(tx_hash)))
    }

    async fn get_transaction_receipt(&self, tx_hash: &TxHash) -> Result<TransactionReceipt> {
        let receipts = self.receipts.lock().unwrap();
        receipts
            .get(tx_hash)
            .cloned()
            .ok_or_else(|| AckiNackiError::TransactionNotFound(hex::encode(tx_hash)))
    }

    async fn wait_for_confirmation(
        &self,
        tx_hash: &TxHash,
        timeout_secs: u64,
    ) -> Result<TransactionReceipt> {
        let start = std::time::Instant::now();

        loop {
            if start.elapsed().as_secs() > timeout_secs {
                return Err(AckiNackiError::Timeout);
            }

            match self.get_transaction_receipt(tx_hash).await {
                Ok(receipt) if receipt.status.is_finalized() => return Ok(receipt),
                Ok(_) => {
                    sleep(Duration::from_millis(100)).await;
                },
                Err(_) => {
                    sleep(Duration::from_millis(100)).await;
                },
            }
        }
    }

    async fn get_block_number(&self) -> Result<u64> {
        Ok(*self.block_number.lock().unwrap())
    }

    async fn get_balance(&self, _address: &str) -> Result<u64> {
        Ok(1_000_000) // Mock balance
    }

    async fn run_getter(
        &self,
        to: &str,
        function: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let answer = self.getter_answer(to, function, &params);
        match &answer {
            Ok(_) => self.watch.found(to),
            Err(e) => self.watch.failed(to, e),
        }
        answer
    }

    fn account_watch(&self) -> Option<&AccountWatch> {
        Some(&self.watch)
    }

    async fn get_internal_children(&self, tx_hash: &TxHash) -> Result<Vec<ChildTransaction>> {
        Ok(self
            .children
            .lock()
            .unwrap()
            .get(tx_hash)
            .cloned()
            .unwrap_or_default())
    }

    async fn get_account_info(&self, address: &ExtendedAddress) -> Result<Option<AccountInfo>> {
        Ok(self
            .accounts
            .lock()
            .unwrap()
            .get(address.account_id())
            .cloned())
    }

    /// The mock holds read values, not answers: nothing is unreadable.
    async fn get_internal_children_strict(
        &self,
        tx_hash: &TxHash,
    ) -> Result<Vec<ChildTransaction>> {
        self.get_internal_children(tx_hash).await
    }

    /// The mock holds read values, not answers: nothing is unreadable.
    async fn get_account_info_strict(
        &self,
        address: &ExtendedAddress,
    ) -> Result<Option<AccountInfo>> {
        self.get_account_info(address).await
    }

    async fn get_last_deploy(&self, address: &ExtendedAddress) -> Result<Option<TxHash>> {
        Ok(self
            .deploys
            .lock()
            .unwrap()
            .get(address.account_id())
            .copied())
    }

    /// The mock holds read values, not answers: nothing is unreadable.
    async fn get_last_deploy_strict(&self, address: &ExtendedAddress) -> Result<Option<TxHash>> {
        self.get_last_deploy(address).await
    }

    async fn get_events(&self, tx_hash: &TxHash) -> Result<Vec<String>> {
        Ok(self
            .events
            .lock()
            .unwrap()
            .get(tx_hash)
            .cloned()
            .unwrap_or_default())
    }

    /// The mock holds read values, not answers: nothing is unreadable.
    async fn get_events_strict(&self, tx_hash: &TxHash) -> Result<Vec<String>> {
        self.get_events(tx_hash).await
    }

    async fn get_ext_out_page(
        &self,
        address: &ExtendedAddress,
        _before: Option<String>,
    ) -> Result<ExtOutPage> {
        Ok(ExtOutPage {
            messages: self
                .ext_out
                .lock()
                .unwrap()
                .get(address.account_id())
                .cloned()
                .unwrap_or_default(),
            older: None,
        })
    }
}

/// Mock transaction sender with retry logic
#[derive(Debug, Clone)]
pub struct MockTransactionSender {
    client: MockAckiNacki,
}

impl MockTransactionSender {
    /// Create a new mock transaction sender
    pub fn new(client: MockAckiNacki) -> Self {
        Self {
            client,
        }
    }
}

#[async_trait]
impl TransactionSender for MockTransactionSender {
    async fn send_with_retry(&self, tx: AckiNackiTransaction, max_retries: u32) -> Result<TxHash> {
        let mut last_error = None;

        for attempt in 0..=max_retries {
            match self.client.send_transaction(tx.clone()).await {
                Ok(hash) => return Ok(hash),
                Err(e) => {
                    last_error = Some(e);
                    if attempt < max_retries {
                        sleep(Duration::from_millis(100 * (attempt as u64 + 1))).await;
                    }
                },
            }
        }

        Err(last_error
            .unwrap_or_else(|| AckiNackiError::transaction_failed("Max retries exceeded")))
    }

    async fn send_and_wait(
        &self,
        tx: AckiNackiTransaction,
        timeout_secs: u64,
    ) -> Result<TransactionReceipt> {
        let tx_hash = self.client.send_transaction(tx).await?;
        self.client
            .wait_for_confirmation(&tx_hash, timeout_secs)
            .await
    }

    async fn send_with_retry_and_wait(
        &self,
        tx: AckiNackiTransaction,
        max_retries: u32,
        timeout_secs: u64,
    ) -> Result<TransactionReceipt> {
        let tx_hash = self.send_with_retry(tx, max_retries).await?;
        self.client
            .wait_for_confirmation(&tx_hash, timeout_secs)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mock_send_transaction() {
        let mock = MockAckiNacki::new();
        let tx = AckiNackiTransaction::new(
            [1u8; 32],
            "sender".to_string(),
            "recipient".to_string(),
            vec![],
            100000,
            1,
        );

        let result = mock.send_transaction(tx).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_mock_fail_mode() {
        let mock = MockAckiNacki::new();
        mock.enable_fail_mode();

        let tx = AckiNackiTransaction::new(
            [1u8; 32],
            "sender".to_string(),
            "recipient".to_string(),
            vec![],
            100000,
            1,
        );

        let result = mock.send_transaction(tx).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_transaction_sender_retry() {
        let mock = MockAckiNacki::new();
        let sender = MockTransactionSender::new(mock.clone());

        // Enable fail mode temporarily
        mock.enable_fail_mode();

        let tx = AckiNackiTransaction::new(
            [1u8; 32],
            "sender".to_string(),
            "recipient".to_string(),
            vec![],
            100000,
            1,
        );

        // Should fail after retries
        let result = sender.send_with_retry(tx.clone(), 2).await;
        assert!(result.is_err());

        // Disable fail mode
        mock.disable_fail_mode();

        // Should succeed
        let result = sender.send_with_retry(tx, 2).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_run_getter_returns_the_set_response() {
        let mock = MockAckiNacki::new();
        let to = format!("{0}::{0}", "1a".repeat(32));
        assert!(mock
            .run_getter(&to, "getAnchorConfig", serde_json::json!({}))
            .await
            .is_err());
        let output = serde_json::json!({ "ownerAnchorsEnabled": false });
        mock.set_getter_response(output.clone());
        let got = mock
            .run_getter(&to, "getAnchorConfig", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(got, output);
    }
}
