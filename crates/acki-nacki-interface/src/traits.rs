//! Traits for Acki Nacki blockchain interaction

use async_trait::async_trait;

use crate::{
    account_watch::AccountWatch,
    address::ExtendedAddress,
    error::{AckiNackiError, Result},
    types::{
        AccountHistory, AccountInfo, AckiNackiTransaction, ChildTransaction, ContractCallRequest,
        ExtOutPage, MessageInfo, TransactionReceipt, TransactionStatus, TxHash,
    },
};

/// Main interface for interacting with Acki Nacki blockchain
#[async_trait]
pub trait IAckiNacki: Send + Sync {
    /// Send a transaction to the blockchain
    async fn send_transaction(&self, tx: AckiNackiTransaction) -> Result<TxHash>;

    /// ABI-encode and deliver a contract call (tvm-sdk 3.0 `dapp_id` wire
    /// format).
    async fn call_contract(&self, call: ContractCallRequest) -> Result<TxHash>;

    /// Get transaction status
    async fn get_transaction_status(&self, tx_hash: &TxHash) -> Result<TransactionStatus>;

    /// Get transaction receipt
    async fn get_transaction_receipt(&self, tx_hash: &TxHash) -> Result<TransactionReceipt>;

    /// Wait for transaction confirmation
    async fn wait_for_confirmation(
        &self,
        tx_hash: &TxHash,
        timeout_secs: u64,
    ) -> Result<TransactionReceipt>;

    /// Get current block number
    async fn get_block_number(&self) -> Result<u64>;

    /// Get account balance
    async fn get_balance(&self, address: &str) -> Result<u64>;

    /// The record of the accounts [`Self::run_getter`] could not read, when
    /// the client keeps one.
    fn account_watch(&self) -> Option<&AccountWatch> {
        None
    }

    /// Local `run_tvm` of a getter (no on-chain message). Used to read
    /// `getAnchorConfig` before `disableOwnerAnchors`.
    async fn run_getter(
        &self,
        to: &str,
        function: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value>;

    /// The internal messages `tx_hash` sent, in send order, each with the
    /// outcome of the transaction it spawned. On TVM a transaction that exits
    /// 0 can still have every message it sent fail at the destination, so
    /// this is what tells a caller whether the call actually did its work.
    async fn get_internal_children(&self, _tx_hash: &TxHash) -> Result<Vec<ChildTransaction>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// [`Self::get_internal_children`] for callers that decide on the answer:
    /// a message or a transaction the answer has but that cannot be read (no
    /// abort flag, no id, no destination, an exit code that is not a number)
    /// is an error, never a default. No transaction in the answer (not
    /// indexed yet) is no children, as there.
    async fn get_internal_children_strict(
        &self,
        _tx_hash: &TxHash,
    ) -> Result<Vec<ChildTransaction>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// The destinations of the external outbound messages `tx_hash` sent, in
    /// send order: where its events went. No transaction in the answer (not
    /// indexed yet) is no events.
    async fn get_events(&self, _tx_hash: &TxHash) -> Result<Vec<String>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// [`Self::get_events`] for callers that decide on the answer: a message
    /// without its type, or an event without its destination, is an error.
    async fn get_events_strict(&self, _tx_hash: &TxHash) -> Result<Vec<String>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// State of the account at `address`; `None` when no such account exists.
    async fn get_account_info(&self, _address: &ExtendedAddress) -> Result<Option<AccountInfo>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// [`Self::get_account_info`] for callers that decide on the answer: a
    /// state that cannot be read is an error, never "not active". `None` only
    /// for an account the node does not know.
    async fn get_account_info_strict(
        &self,
        _address: &ExtendedAddress,
    ) -> Result<Option<AccountInfo>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// Every transaction of `address` with `from_unix <= now <= to_unix`,
    /// oldest first, with the index time the pages were read at. A page that
    /// cannot be read is an error, never a shorter history. The pages are
    /// asked for from the newest back, and none older than `from_unix` is
    /// asked for: the cost is that of the window, not of the account's past.
    async fn account_transactions(
        &self,
        _address: &ExtendedAddress,
        _from_unix: u64,
        _to_unix: u64,
    ) -> Result<AccountHistory> {
        Err(AckiNackiError::NotImplemented)
    }

    /// A message by its hash (hex, any case); `None` when the node answered and
    /// has no such message. Neither `Ok(None)` nor `dst_transaction: None` is
    /// evidence that a message was never executed: a node that does not keep
    /// inbound external messages answers `Ok(None)` for one that ran.
    async fn get_message(&self, _message_id: &str) -> Result<Option<MessageInfo>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// Time of the freshest block this GraphQL node sees, unix seconds.
    async fn index_time_unix(&self) -> Result<u64> {
        Err(AckiNackiError::NotImplemented)
    }

    /// The account's state, read strictly as [`Self::get_account_info_strict`]
    /// does, and the index time (unix seconds) of the node that answered, in
    /// one document. The index time is that of the newest block of any thread
    /// ([`Self::index_time_unix`]); the account's own thread may not be
    /// indexed that far, so the state can be older.
    async fn account_state_at_index(
        &self,
        _address: &ExtendedAddress,
    ) -> Result<(Option<AccountInfo>, u64)> {
        Err(AckiNackiError::NotImplemented)
    }

    /// A signed external message of a call, base64, without sending it: of
    /// the same shape and length as the one `call_contract` sends, so the
    /// length can be measured first. It is not the message that will be sent
    /// (`call_contract` encodes again, so `time`, `expire`, the signature and
    /// the message id differ); its id must not be recorded as the id of a sent
    /// message.
    async fn encode_call(&self, _call: &ContractCallRequest) -> Result<String> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn get_last_deploy(&self, _address: &ExtendedAddress) -> Result<Option<TxHash>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// The account's latest deploy that was not aborted, read back from its
    /// newest transaction and no further. A page that cannot be read is an
    /// error, never "no deploy"; `None` for a history without one.
    async fn get_last_deploy_strict(&self, _address: &ExtendedAddress) -> Result<Option<TxHash>> {
        Err(AckiNackiError::NotImplemented)
    }

    /// One page of the account's events, its external outbound messages, the
    /// newest before the cursor `before`: both forms a node writes, `ExtOut`
    /// and `ExtOutV2`.
    async fn get_ext_out_page(
        &self,
        _address: &ExtendedAddress,
        _before: Option<String>,
    ) -> Result<ExtOutPage> {
        Err(AckiNackiError::NotImplemented)
    }
}

/// Trait for sending transactions with retry logic
#[async_trait]
pub trait TransactionSender: Send + Sync {
    /// Send transaction with automatic retry
    async fn send_with_retry(&self, tx: AckiNackiTransaction, max_retries: u32) -> Result<TxHash>;

    /// Send transaction and wait for confirmation
    async fn send_and_wait(
        &self,
        tx: AckiNackiTransaction,
        timeout_secs: u64,
    ) -> Result<TransactionReceipt>;

    /// Send transaction with retry and wait for confirmation
    async fn send_with_retry_and_wait(
        &self,
        tx: AckiNackiTransaction,
        max_retries: u32,
        timeout_secs: u64,
    ) -> Result<TransactionReceipt>;
}
