//! The live client of `finalize-one` run with a wallet and without a signer
//! of its own (`--an-keys-path`).
//!
//! It reads Acki Nacki, and measures the external `finalizeDeposit` message:
//! the length of that message does not depend on the key that signs it, and a
//! deposit whose external message is too long is refused before anything is
//! run or signed from the wallet. The key it signs the measured message with
//! is generated when the client is made and never leaves it. Nothing it
//! offers sends a message or gives one out: the sends and the encoding of a
//! call refuse, and the measured message leaves only as its length.

use acki_nacki_interface::{
    types::TxHash, AccountHistory, AccountInfo, AckiNackiError, AckiNackiTransaction,
    ChildTransaction, ContractCallRequest, ExtendedAddress, IAckiNacki, MessageInfo,
    TransactionReceipt, TransactionStatus, TvmAckiNacki, TvmClientConfig,
};
use alloy::primitives::B256;
use async_trait::async_trait;
use tvm_client::{abi::Abi, crypto::generate_random_sign_keys};

use crate::{
    error::RelayerError,
    manual::BridgeChecks,
    submitter::{accepted_block_hash, finalize_call},
    voucher,
    witness::DepositWitness,
};

/// What a send through this client answers.
const NO_SIGNER: &str = "this client has no signer: it reads and measures, and sends nothing";

/// Reads, and measures the external `finalizeDeposit` message; sends nothing.
pub struct MeasuringClient {
    /// Holds the generated key; never handed out.
    inner: TvmAckiNacki,
    /// The bridge: the destination of the measured call, and its sender too,
    /// since an external message has none.
    bridge: ExtendedAddress,
}

impl MeasuringClient {
    /// A client of the GraphQL endpoint `graphql_url` for the bridge `bridge`,
    /// whose ABI is `bridge_abi`, signing what it measures with a key
    /// generated here. Nothing is connected until a read needs the network.
    pub fn connect(
        graphql_url: &str,
        bridge: ExtendedAddress,
        bridge_abi: Abi,
    ) -> Result<Self, RelayerError> {
        let keys = generate_random_sign_keys(voucher::offline_context()?)
            .map_err(|e| RelayerError::other(format!("generate a key to measure with: {e}")))?;
        let inner = TvmAckiNacki::connect(TvmClientConfig {
            graphql_endpoints: vec![graphql_url.to_owned()],
            keys,
            bridge_abi,
            watch: Default::default(),
        })?;
        Ok(Self {
            inner,
            bridge,
        })
    }
}

#[async_trait]
impl BridgeChecks for MeasuringClient {
    /// The call a signer sends, encoded and signed by the live client as it
    /// encodes before a send, with the generated key; the message is dropped
    /// here, and only its length leaves.
    async fn encoded_len(&self, witness: &DepositWitness) -> Result<usize, RelayerError> {
        let call = finalize_call(self.bridge.clone(), self.bridge.clone(), witness);
        Ok(self.inner.encode_call(&call).await?.len())
    }

    async fn is_block_accepted(
        &self,
        chain_id: u64,
        block_hash: B256,
    ) -> Result<bool, RelayerError> {
        accepted_block_hash(&self.inner, &self.bridge.to_string(), chain_id, block_hash).await
    }
}

/// The reads go to the live client; the sends and the encoding of a call are
/// refused.
#[async_trait]
impl IAckiNacki for MeasuringClient {
    async fn send_transaction(
        &self,
        _tx: AckiNackiTransaction,
    ) -> acki_nacki_interface::Result<TxHash> {
        Err(AckiNackiError::InvalidTransaction(NO_SIGNER.to_owned()))
    }

    async fn call_contract(
        &self,
        _call: ContractCallRequest,
    ) -> acki_nacki_interface::Result<TxHash> {
        Err(AckiNackiError::InvalidTransaction(NO_SIGNER.to_owned()))
    }

    async fn encode_call(
        &self,
        _call: &ContractCallRequest,
    ) -> acki_nacki_interface::Result<String> {
        Err(AckiNackiError::InvalidTransaction(NO_SIGNER.to_owned()))
    }

    async fn get_transaction_status(
        &self,
        tx_hash: &TxHash,
    ) -> acki_nacki_interface::Result<TransactionStatus> {
        self.inner.get_transaction_status(tx_hash).await
    }

    async fn get_transaction_receipt(
        &self,
        tx_hash: &TxHash,
    ) -> acki_nacki_interface::Result<TransactionReceipt> {
        self.inner.get_transaction_receipt(tx_hash).await
    }

    async fn wait_for_confirmation(
        &self,
        tx_hash: &TxHash,
        timeout_secs: u64,
    ) -> acki_nacki_interface::Result<TransactionReceipt> {
        self.inner
            .wait_for_confirmation(tx_hash, timeout_secs)
            .await
    }

    async fn get_block_number(&self) -> acki_nacki_interface::Result<u64> {
        self.inner.get_block_number().await
    }

    async fn get_balance(&self, address: &str) -> acki_nacki_interface::Result<u64> {
        self.inner.get_balance(address).await
    }

    async fn run_getter(
        &self,
        to: &str,
        function: &str,
        params: serde_json::Value,
    ) -> acki_nacki_interface::Result<serde_json::Value> {
        self.inner.run_getter(to, function, params).await
    }

    fn account_watch(&self) -> Option<&acki_nacki_interface::account_watch::AccountWatch> {
        self.inner.account_watch()
    }

    async fn get_internal_children(
        &self,
        tx_hash: &TxHash,
    ) -> acki_nacki_interface::Result<Vec<ChildTransaction>> {
        self.inner.get_internal_children(tx_hash).await
    }

    async fn get_internal_children_strict(
        &self,
        tx_hash: &TxHash,
    ) -> acki_nacki_interface::Result<Vec<ChildTransaction>> {
        self.inner.get_internal_children_strict(tx_hash).await
    }

    async fn get_account_info(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<Option<AccountInfo>> {
        self.inner.get_account_info(address).await
    }

    async fn get_account_info_strict(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<Option<AccountInfo>> {
        self.inner.get_account_info_strict(address).await
    }

    async fn account_transactions(
        &self,
        address: &ExtendedAddress,
        from_unix: u64,
        to_unix: u64,
    ) -> acki_nacki_interface::Result<AccountHistory> {
        self.inner
            .account_transactions(address, from_unix, to_unix)
            .await
    }

    async fn get_message(
        &self,
        message_id: &str,
    ) -> acki_nacki_interface::Result<Option<MessageInfo>> {
        self.inner.get_message(message_id).await
    }

    async fn index_time_unix(&self) -> acki_nacki_interface::Result<u64> {
        self.inner.index_time_unix().await
    }

    async fn get_events(&self, tx_hash: &TxHash) -> acki_nacki_interface::Result<Vec<String>> {
        self.inner.get_events(tx_hash).await
    }

    async fn get_events_strict(
        &self,
        tx_hash: &TxHash,
    ) -> acki_nacki_interface::Result<Vec<String>> {
        self.inner.get_events_strict(tx_hash).await
    }

    async fn get_last_deploy(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<Option<TxHash>> {
        self.inner.get_last_deploy(address).await
    }

    async fn get_last_deploy_strict(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<Option<TxHash>> {
        self.inner.get_last_deploy_strict(address).await
    }

    async fn account_state_at_index(
        &self,
        address: &ExtendedAddress,
    ) -> acki_nacki_interface::Result<(Option<AccountInfo>, u64)> {
        self.inner.account_state_at_index(address).await
    }

    async fn get_ext_out_page(
        &self,
        address: &ExtendedAddress,
        before: Option<String>,
    ) -> acki_nacki_interface::Result<acki_nacki_interface::types::ExtOutPage> {
        self.inner.get_ext_out_page(address, before).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy::primitives::{Address, U256};

    use super::*;
    use crate::{
        an_config::bridge_abi,
        submitter::{AnInterfaceSubmitter, AnSubmitConfig, AnSubmitter},
        types::DepositEvent,
        witness::MockWitnessBuilder,
    };

    fn witness(log_index: u64) -> DepositWitness {
        MockWitnessBuilder::new().witness_for(&DepositEvent {
            deposit_id: 5,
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
            source_chain_id: 1,
        })
    }

    /// The length does not depend on the key: a client without a signer
    /// measures what a signer's client sends. And it sends nothing, and gives
    /// no signed message out.
    #[tokio::test]
    async fn a_client_without_a_signer_measures_what_a_signer_sends_and_sends_nothing() {
        let dapp = "1a".repeat(32);
        let bridge = ExtendedAddress::parse(&format!("{dapp}::{dapp}")).unwrap();
        let endpoint = "http://127.0.0.1:1/graphql";
        let measuring = MeasuringClient::connect(endpoint, bridge.clone(), bridge_abi()).unwrap();
        let signer = AnInterfaceSubmitter::new(
            Arc::new(
                TvmAckiNacki::connect(TvmClientConfig {
                    graphql_endpoints: vec![endpoint.to_owned()],
                    keys: generate_random_sign_keys(voucher::offline_context().unwrap()).unwrap(),
                    bridge_abi: bridge_abi(),
                    watch: Default::default(),
                })
                .unwrap(),
            ),
            AnSubmitConfig {
                from: format!("{dapp}::{}", "ff".repeat(32)),
                token_bridge: bridge.to_string(),
                confirm_timeout_secs: 1,
            },
        );
        for log_index in [0, 7, 250] {
            let w = witness(log_index);
            assert_eq!(
                measuring.encoded_len(&w).await.unwrap(),
                signer.finalize_message_len(&w).await.unwrap(),
                "log {log_index}"
            );
        }

        let call = finalize_call(bridge.clone(), bridge.clone(), &witness(0));
        assert!(measuring.call_contract(call.clone()).await.is_err());
        assert!(measuring.encode_call(&call).await.is_err());
        assert!(measuring
            .send_transaction(AckiNackiTransaction {
                tx_hash: [0; 32],
                from: bridge.to_string(),
                to: bridge.to_string(),
                data: vec![],
                gas_limit: 0,
                nonce: 0,
            })
            .await
            .is_err());
    }
}
