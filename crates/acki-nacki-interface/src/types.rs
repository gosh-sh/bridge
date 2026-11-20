//! Types for Acki Nacki transactions and data structures

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::address::ExtendedAddress;

/// Transaction hash type (32 bytes)
pub type TxHash = [u8; 32];

/// ABI-encoded contract call routed through tvm_client 3.0 (`dapp_id` on the
/// wire).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ContractCallRequest {
    /// Sender in extended `dapp_id::account_id` form.
    pub from: ExtendedAddress,
    /// Destination contract in extended `dapp_id::account_id` form.
    pub to: ExtendedAddress,
    /// Contract function name (e.g. `finalizeDeposit`).
    pub function: String,
    /// JSON function arguments matching the contract ABI.
    pub params: Value,
}

/// Transaction on Acki Nacki blockchain
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AckiNackiTransaction {
    /// Transaction hash
    pub tx_hash: TxHash,
    /// Sender address
    pub from: String,
    /// Recipient address (contract)
    pub to: String,
    /// Transaction data (encoded function call)
    pub data: Vec<u8>,
    /// Gas limit
    pub gas_limit: u64,
    /// Nonce
    pub nonce: u64,
}

impl AckiNackiTransaction {
    /// Create a new transaction
    pub fn new(
        tx_hash: TxHash,
        from: String,
        to: String,
        data: Vec<u8>,
        gas_limit: u64,
        nonce: u64,
    ) -> Self {
        Self {
            tx_hash,
            from,
            to,
            data,
            gas_limit,
            nonce,
        }
    }

    /// Get transaction hash
    pub fn hash(&self) -> &TxHash {
        &self.tx_hash
    }
}

/// Status of a transaction
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransactionStatus {
    /// Transaction is pending
    Pending,
    /// Transaction is included in a block
    Included,
    /// Transaction is confirmed
    Confirmed,
    /// Transaction failed
    Failed,
    /// Transaction was reverted
    Reverted,
}

impl TransactionStatus {
    /// Check if transaction is finalized (confirmed or failed)
    pub fn is_finalized(&self) -> bool {
        matches!(
            self,
            TransactionStatus::Confirmed | TransactionStatus::Failed | TransactionStatus::Reverted
        )
    }

    /// Check if transaction succeeded
    pub fn is_success(&self) -> bool {
        matches!(self, TransactionStatus::Confirmed)
    }
}

/// Receipt for a transaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionReceipt {
    /// Transaction hash
    pub tx_hash: TxHash,
    /// Status
    pub status: TransactionStatus,
    /// Block number
    pub block_number: Option<u64>,
    /// Gas used
    pub gas_used: u64,
    /// Logs/events
    pub logs: Vec<Log>,
    /// TVM compute-phase exit code (`compute.exit_code`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether the transaction was aborted.
    #[serde(default)]
    pub aborted: bool,
}

impl TransactionReceipt {
    /// Create a new receipt (successful / unknown exit code).
    pub fn new(
        tx_hash: TxHash,
        status: TransactionStatus,
        block_number: Option<u64>,
        gas_used: u64,
        logs: Vec<Log>,
    ) -> Self {
        Self {
            tx_hash,
            status,
            block_number,
            gas_used,
            logs,
            exit_code: None,
            aborted: false,
        }
    }

    /// Create a receipt with compute-phase details.
    pub fn with_compute(
        tx_hash: TxHash,
        status: TransactionStatus,
        block_number: Option<u64>,
        gas_used: u64,
        exit_code: Option<i32>,
        aborted: bool,
    ) -> Self {
        Self {
            tx_hash,
            status,
            block_number,
            gas_used,
            logs: vec![],
            exit_code,
            aborted,
        }
    }

    /// Check if transaction succeeded
    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }
}

/// One internal message a transaction sent, and what the transaction it
/// spawned at the destination did with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildTransaction {
    /// Message hash.
    pub message_id: String,
    /// Destination in `workchain:account_id` form.
    pub dst: String,
    /// Outcome at the destination; `None` while that transaction is not yet
    /// executed or not yet indexed.
    pub outcome: Option<ChildOutcome>,
}

/// Compute-phase result of a [`ChildTransaction`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildOutcome {
    /// Hash of the destination transaction.
    pub tx_hash: TxHash,
    /// `compute.exit_code`, when the transaction reached the compute phase.
    pub exit_code: Option<i32>,
    /// Whether the transaction was aborted.
    pub aborted: bool,
}

impl ChildOutcome {
    /// Neither aborted nor a non-zero exit code.
    pub fn is_success(&self) -> bool {
        !self.aborted && self.exit_code.unwrap_or(0) == 0
    }
}

/// One transaction of an account, as its history lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountTransaction {
    /// Transaction hash.
    pub tx_hash: TxHash,
    /// Transaction time, unix seconds.
    pub now: u64,
    /// Whether the transaction was aborted.
    pub aborted: bool,
    /// Hash of the message that triggered the transaction, when it has one.
    pub in_message_id: Option<String>,
    /// Hashes of the messages the transaction sent.
    pub out_message_ids: Vec<String>,
}

/// A message read by its hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageInfo {
    /// Message hash.
    pub message_id: String,
    /// Source, as the node prints it; empty for an external inbound message.
    pub src: String,
    /// Destination, as the node prints it; empty when the message has none.
    pub dst: String,
    /// Body as a base64 BOC, when the node returns one.
    pub body_base64: Option<String>,
    /// The transaction that took the message at its destination: its hash,
    /// whether it was aborted and its compute exit code. `None` when this node
    /// has not indexed a transaction for the message (yet); that is not
    /// evidence that none ran.
    pub dst_transaction: Option<ChildOutcome>,
}

/// The transactions of an account over a time window, and how fresh the
/// index they were read from was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountHistory {
    /// Oldest first; every page up to the last one was read.
    pub transactions: Vec<AccountTransaction>,
    /// The smallest of the index time (unix seconds) read before the first
    /// page, as a request of its own, and the index times read with each page
    /// (in the same document as the transactions, so from the node that served
    /// them). The first bounds from below what any later page saw; the others
    /// tie each page to its node.
    pub index_time_unix_min: u64,
}

/// State of an account as the blockchain API reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// Deployed and running code (`acc_type` Active), as opposed to uninit
    /// or frozen.
    pub active: bool,
    /// Hex hash of the account's code, when it has code.
    pub code_hash: Option<String>,
    /// Account data as a base64 BOC, when it has data.
    pub data: Option<String>,
}

impl AccountInfo {
    /// Read a `blockchain { account { info { acc_type code_hash data } } }`
    /// response; `None` when the API knows no such account.
    pub fn from_blockchain_api(res: &Value) -> Option<Self> {
        let info = res
            .pointer("/blockchain/account/info")
            .filter(|i| !i.is_null())?;
        let text = |k: &str| info.get(k).and_then(|v| v.as_str()).map(str::to_owned);
        Some(Self {
            // `acc_type`: 0 uninit, 1 active, 2 frozen, 3 non-exist.
            active: info.get("acc_type").and_then(|v| v.as_i64()) == Some(1),
            code_hash: text("code_hash"),
            data: text("data"),
        })
    }
}

/// Event log from a transaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Log {
    /// Contract address that emitted the log
    pub address: String,
    /// Topics (indexed parameters)
    pub topics: Vec<TxHash>,
    /// Data (non-indexed parameters)
    pub data: Vec<u8>,
}

impl Log {
    /// Create a new log
    pub fn new(address: String, topics: Vec<TxHash>, data: Vec<u8>) -> Self {
        Self {
            address,
            topics,
            data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transaction_creation() {
        let tx = AckiNackiTransaction::new(
            [1u8; 32],
            "sender".to_string(),
            "recipient".to_string(),
            vec![1, 2, 3],
            100000,
            1,
        );

        assert_eq!(tx.from, "sender");
        assert_eq!(tx.to, "recipient");
        assert_eq!(tx.gas_limit, 100000);
    }

    #[test]
    fn test_transaction_status() {
        assert!(TransactionStatus::Confirmed.is_finalized());
        assert!(TransactionStatus::Failed.is_finalized());
        assert!(!TransactionStatus::Pending.is_finalized());

        assert!(TransactionStatus::Confirmed.is_success());
        assert!(!TransactionStatus::Failed.is_success());
    }

    #[test]
    fn test_receipt_creation() {
        let receipt = TransactionReceipt::new(
            [1u8; 32],
            TransactionStatus::Confirmed,
            Some(12345),
            50000,
            vec![],
        );

        assert!(receipt.is_success());
        assert_eq!(receipt.block_number, Some(12345));
    }

    #[test]
    fn account_info_from_blockchain_api() {
        let active = serde_json::json!({ "blockchain": { "account": { "info": {
            "acc_type": 1, "code_hash": "bd44", "data": "te6c" } } } });
        assert_eq!(
            AccountInfo::from_blockchain_api(&active),
            Some(AccountInfo {
                active: true,
                code_hash: Some("bd44".into()),
                data: Some("te6c".into()),
            })
        );
        let uninit = serde_json::json!({ "blockchain": { "account": { "info": {
            "acc_type": 0, "code_hash": null, "data": null } } } });
        assert!(!AccountInfo::from_blockchain_api(&uninit).unwrap().active);
        let absent = serde_json::json!({ "blockchain": { "account": { "info": null } } });
        assert_eq!(AccountInfo::from_blockchain_api(&absent), None);
    }
}
