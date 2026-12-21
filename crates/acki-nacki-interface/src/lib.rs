//! Acki Nacki blockchain interface
//!
//! This crate provides an abstract interface for interacting with the Acki
//! Nacki blockchain. The actual implementation will be provided by the Acki
//! Nacki team.

#[cfg_attr(not(feature = "tvm-sdk"), allow(dead_code))]
mod account_read;
#[cfg_attr(not(feature = "tvm-sdk"), allow(dead_code))]
mod account_reads;
pub mod account_watch;
pub mod address;
pub mod bridge;
#[cfg_attr(not(feature = "tvm-sdk"), allow(dead_code))]
mod children;
pub mod error;
pub mod mock;
#[cfg_attr(not(feature = "tvm-sdk"), allow(dead_code))]
mod node_error;
pub mod traits;
#[cfg(feature = "tvm-sdk")]
pub mod tvm_client;
pub mod types;

pub use address::ExtendedAddress;
pub use error::{AckiNackiError, Result};
pub use mock::{MockAccountError, MockAckiNacki, MockTransactionSender};
pub use traits::{IAckiNacki, TransactionSender};
#[cfg(feature = "tvm-sdk")]
pub use tvm_client::{TvmAckiNacki, TvmClientConfig, EXIT_CONSTRUCTOR_ALREADY_CALLED, HD_PATH_V3};
pub use types::{
    AccountHistory, AccountInfo, AccountTransaction, AckiNackiTransaction, ChildOutcome,
    ChildTransaction, ContractCallRequest, ExtOutMessage, ExtOutPage, MessageInfo,
    TransactionReceipt, TransactionStatus,
};

#[cfg(test)]
mod tests;
