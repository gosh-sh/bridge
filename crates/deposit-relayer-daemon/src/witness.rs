//! [`WitnessBuilder`] — turns a confirmed [`DepositEvent`] into the
//! arguments of `eccBridge.finalizeDeposit(chainId, header, txIndex,
//! receiptProof, logIndex)`.
//!
//! The bridge proves the deposit on chain: it requires the header to hash to
//! an accepted block, walks the receipt proof against the header's
//! `receiptsRoot` and reads the `Deposit` log of that receipt. All the relayer
//! has to collect is the header and the receipt proof:
//!
//! - [`ReceiptWitnessBuilder`] — production. [`deposit_receipt::fetch`] over
//!   the relayer's Ethereum RPC: `eth_getTransactionReceipt`,
//!   `eth_getBlockByHash` and `eth_getBlockReceipts` of the deposit's block,
//!   checked the way the bridge will check them.
//! - [`MockWitnessBuilder`] — deterministic, no RPC, for tests.

use alloy::{
    network::Ethereum,
    primitives::{Address, Bytes, U256},
    providers::Provider,
};
use async_trait::async_trait;
pub use deposit_receipt::DepositWitness;
use deposit_receipt::GasPath;

use crate::{error::RelayerError, types::DepositEvent};

/// Produces the `finalizeDeposit` arguments for a confirmed [`DepositEvent`].
///
/// [`RelayerError::Unprovable`] means the deposit cannot be finalized from its
/// receipt, now or later; any other error is retried.
#[async_trait]
pub trait WitnessBuilder: Send + Sync {
    async fn build(&self, event: &DepositEvent) -> Result<DepositWitness, RelayerError>;
}

/// Refuses a witness an external message cannot carry: the bridge could not
/// check it within the gas such a message may spend before it is accepted
/// ([`deposit_receipt::AN_GAS_CREDIT`]). Only a witness over the gas of a
/// whole transaction ([`GasPath::TooMuch`]) is final,
/// [`RelayerError::Unprovable`]; one between the two limits
/// ([`GasPath::Wallet`]) is [`RelayerError::NeedsWallet`], since a wallet can
/// send it.
pub fn check_gas_credit(witness: &DepositWitness) -> Result<(), RelayerError> {
    match witness.gas_path() {
        GasPath::External => Ok(()),
        GasPath::Wallet => witness.check_gas().map_err(RelayerError::NeedsWallet),
        GasPath::TooMuch => witness.check_wallet().map_err(RelayerError::Unprovable),
    }
}

/// Refuses a witness of another deposit: another chain, another block (the
/// deposit was reorganised into a different block since it was found) or
/// another log. Which deposit the log at that place is, the proof itself
/// tells; [`check_witness_proves`] reads it when the witness is built.
pub fn check_witness_matches(
    event: &DepositEvent,
    witness: &DepositWitness,
) -> Result<(), RelayerError> {
    let mismatch = |what: &str, got: String, want: String| {
        Err(RelayerError::ProofGeneration(format!(
            "receipt proof {what} {got} != deposit {what} {want}"
        )))
    };
    if witness.chain_id != event.source_chain_id {
        return mismatch(
            "chainId",
            witness.chain_id.to_string(),
            event.source_chain_id.to_string(),
        );
    }
    if witness.block_hash != event.block_hash {
        return mismatch(
            "block hash",
            witness.block_hash.to_string(),
            event.block_hash.to_string(),
        );
    }
    if u64::from(witness.log_index) != event.log_index {
        return mismatch(
            "log index",
            witness.log_index.to_string(),
            event.log_index.to_string(),
        );
    }
    Ok(())
}

/// [`check_witness_matches`], and the deposit the proof leads to is the
/// event's: the log it proves, checked as the bridge will check it
/// ([`DepositWitness::verify`]), is the `Deposit` of the event's `depositId`
/// from the event's bridge. After a send, what the bridge credited is read
/// from the bridge's own transactions, so a proof of another deposit would be
/// taken for the event's credit. The event comes from the RPC's logs and the
/// proof from the block's receipts, checked against its header: only an RPC
/// whose answers disagree tells them apart, and that is retried. A proven log
/// the bridge would refuse is [`RelayerError::Unprovable`].
pub fn check_witness_proves(
    event: &DepositEvent,
    witness: &DepositWitness,
) -> Result<(), RelayerError> {
    check_witness_matches(event, witness)?;
    let proven = witness.verify().map_err(RelayerError::Unprovable)?;
    if proven.emitter != event.source_contract || proven.deposit_id != U256::from(event.deposit_id)
    {
        return Err(RelayerError::ProofGeneration(format!(
            "the receipt proof proves depositId {} of {}, not the deposit's depositId {} of {}",
            proven.deposit_id, proven.emitter, event.deposit_id, event.source_contract
        )));
    }
    Ok(())
}

fn classify(e: deposit_receipt::Error) -> RelayerError {
    use deposit_receipt::Error;
    match e {
        Error::Failed(_)
        | Error::NotDeposit {
            ..
        }
        | Error::TooLarge {
            ..
        } => RelayerError::Unprovable(e.to_string()),
        Error::Rpc {
            ..
        }
        | Error::NotFound(_)
        | Error::BlockChanged(..)
        | Error::ReceiptsRoot(_)
        | Error::Header(_) => RelayerError::ProofGeneration(e.to_string()),
    }
}

/// Production builder: [`deposit_receipt::fetch`] over an Ethereum RPC that
/// serves `eth_getBlockReceipts` for the deposit's block.
pub struct ReceiptWitnessBuilder<P> {
    provider: P,
    bridge: Address,
}

impl<P> ReceiptWitnessBuilder<P> {
    pub fn new(provider: P, bridge: Address) -> Self {
        Self {
            provider,
            bridge,
        }
    }
}

#[async_trait]
impl<P> WitnessBuilder for ReceiptWitnessBuilder<P>
where
    P: Provider<Ethereum> + Send + Sync,
{
    async fn build(&self, event: &DepositEvent) -> Result<DepositWitness, RelayerError> {
        let log_index = usize::try_from(event.log_index).map_err(|_| {
            RelayerError::Unprovable(format!(
                "log index {} does not fit the bridge's uint16",
                event.log_index
            ))
        })?;
        let witness = deposit_receipt::fetch::<Ethereum, _>(
            &self.provider,
            event.source_chain_id,
            self.bridge,
            event.block_hash,
            event.tx_hash,
            log_index,
        )
        .await
        .map_err(classify)?;
        check_witness_proves(event, &witness)?;
        Ok(witness)
    }
}

/// Deterministic builder for tests: a witness that matches the event, with a
/// placeholder header and proof.
#[derive(Clone, Debug)]
pub struct MockWitnessBuilder {
    /// When set, `build` fails (retryably) for this `deposit_id`.
    pub fail_on: Option<u64>,
    /// When set, `build` answers [`RelayerError::Unprovable`] for this
    /// `deposit_id`.
    pub unprovable_on: Option<u64>,
    /// Length of the placeholder header.
    pub header_len: usize,
}

impl Default for MockWitnessBuilder {
    fn default() -> Self {
        Self {
            fail_on: None,
            unprovable_on: None,
            header_len: 600,
        }
    }
}

impl MockWitnessBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn failing_on(deposit_id: u64) -> Self {
        Self {
            fail_on: Some(deposit_id),
            ..Self::default()
        }
    }

    pub fn unprovable_on(deposit_id: u64) -> Self {
        Self {
            unprovable_on: Some(deposit_id),
            ..Self::default()
        }
    }

    pub fn with_header_len(header_len: usize) -> Self {
        Self {
            header_len,
            ..Self::default()
        }
    }

    /// The witness this builder returns for `event`.
    pub fn witness_for(&self, event: &DepositEvent) -> DepositWitness {
        DepositWitness {
            chain_id: event.source_chain_id,
            block_number: event.block_number,
            block_hash: event.block_hash,
            header: Bytes::from(vec![0xf9; self.header_len]),
            tx_index: 0,
            receipt_proof: vec![Bytes::from(vec![0xf8; 100])],
            log_index: u16::try_from(event.log_index).unwrap_or(u16::MAX),
        }
    }
}

#[async_trait]
impl WitnessBuilder for MockWitnessBuilder {
    async fn build(&self, event: &DepositEvent) -> Result<DepositWitness, RelayerError> {
        if self.unprovable_on == Some(event.deposit_id) {
            return Err(RelayerError::Unprovable(format!(
                "mock configured as unprovable on depositId={}",
                event.deposit_id
            )));
        }
        if self.fail_on == Some(event.deposit_id) {
            return Err(RelayerError::ProofGeneration(format!(
                "mock configured to fail on depositId={}",
                event.deposit_id
            )));
        }
        Ok(self.witness_for(event))
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{B256, U256};

    use super::*;

    fn event(id: u64) -> DepositEvent {
        DepositEvent {
            deposit_id: id,
            token: Address::repeat_byte(0x7c),
            sender: Address::repeat_byte(0x11),
            amount: U256::from(1_000_000u64),
            an_account: B256::repeat_byte(0x33),
            timestamp: U256::from(1_700_000_000u64),
            tx_hash: B256::repeat_byte(0xaa),
            log_index: 2,
            block_number: 500,
            block_hash: B256::repeat_byte(0xcd),
            source_contract: Address::repeat_byte(0x22),
            source_chain_id: 1,
        }
    }

    #[tokio::test]
    async fn mock_witness_matches_its_event() {
        let ev = event(9);
        let w = MockWitnessBuilder::new().build(&ev).await.unwrap();
        check_witness_matches(&ev, &w).unwrap();
        check_gas_credit(&w).unwrap();
        assert!(MockWitnessBuilder::failing_on(9).build(&ev).await.is_err());
        assert!(matches!(
            MockWitnessBuilder::unprovable_on(9).build(&ev).await,
            Err(RelayerError::Unprovable(_))
        ));
    }

    #[test]
    fn a_witness_of_another_block_chain_or_log_is_refused() {
        let ev = event(1);
        let w = MockWitnessBuilder::new().witness_for(&ev);
        for other in [
            DepositEvent {
                block_hash: B256::repeat_byte(0x01),
                ..ev.clone()
            },
            DepositEvent {
                source_chain_id: 11_155_111,
                ..ev.clone()
            },
            DepositEvent {
                log_index: 3,
                ..ev.clone()
            },
        ] {
            assert!(matches!(
                check_witness_matches(&other, &w),
                Err(RelayerError::ProofGeneration(_))
            ));
        }
    }

    /// Over the gas credit a deposit needs a wallet, which is not final; only
    /// over the gas of a whole transaction can it not be finalized at all. The
    /// log index moves the estimate here: a larger header would also make the
    /// message too long, which is a different refusal.
    #[test]
    fn a_proof_over_the_gas_credit_needs_a_wallet_and_only_one_over_a_transaction_is_unprovable() {
        let at = |log_index| {
            MockWitnessBuilder::new().witness_for(&DepositEvent {
                log_index,
                ..event(1)
            })
        };
        check_gas_credit(&at(2)).unwrap();
        let over_credit = at(250);
        assert_eq!(over_credit.gas_path(), GasPath::Wallet);
        assert!(matches!(
            check_gas_credit(&over_credit),
            Err(RelayerError::NeedsWallet(_))
        ));
        let over_limit = at(6_000);
        assert_eq!(over_limit.gas_path(), GasPath::TooMuch);
        assert!(matches!(
            check_gas_credit(&over_limit),
            Err(RelayerError::Unprovable(_))
        ));
    }

    #[test]
    fn failed_transactions_and_foreign_logs_cannot_be_finalized_rpc_errors_retry() {
        use deposit_receipt::Error;
        for e in [
            Error::Failed(B256::ZERO),
            Error::NotDeposit {
                tx: B256::ZERO,
                index: 0,
                reason: "x".into(),
            },
            Error::TooLarge {
                what: "txIndex",
                value: 70_000,
            },
        ] {
            assert!(matches!(classify(e), RelayerError::Unprovable(_)));
        }
        for e in [
            Error::Rpc {
                method: "eth_getBlockReceipts",
                message: "method not found".into(),
            },
            Error::NotFound("eth_getTransactionReceipt".into()),
            Error::ReceiptsRoot(B256::ZERO),
            Error::Header(B256::ZERO),
            Error::BlockChanged(B256::ZERO, "x"),
        ] {
            assert!(matches!(classify(e), RelayerError::ProofGeneration(_)));
        }
    }

    fn word(v: u64) -> B256 {
        B256::left_padding_from(&v.to_be_bytes())
    }

    /// `emitter`'s `Deposit` of `deposit_id` and `amount`.
    fn deposit_log(emitter: Address, deposit_id: u64, amount: u64) -> deposit_receipt::RpcLog {
        deposit_receipt::RpcLog {
            address: emitter,
            topics: vec![
                deposit_receipt::DEPOSIT_TOPIC0,
                word(deposit_id),
                word(0xab),
            ],
            data: [
                word(amount),
                word(0x77),
                word(1_760_000_000),
                B256::left_padding_from(Address::repeat_byte(0x55).as_slice()),
            ]
            .map(|w| w.0)
            .concat()
            .into(),
        }
    }

    /// A block of one transaction whose receipt holds `log` alone, and the
    /// witness of that log, which verifies; `ev` moved to that block and log.
    fn proven(ev: &DepositEvent, log: deposit_receipt::RpcLog) -> (DepositEvent, DepositWitness) {
        use alloy::primitives::{keccak256, Bloom, U64};
        let value = deposit_receipt::RpcReceipt {
            ty: Some(U64::from(2)),
            status: Some(U64::from(1)),
            cumulative_gas_used: U64::from(50_000),
            logs_bloom: Bloom::ZERO,
            logs: vec![log],
            transaction_hash: B256::ZERO,
            transaction_index: U64::ZERO,
            block_hash: B256::ZERO,
            deposit_nonce: None,
            deposit_receipt_version: None,
        }
        .trie_value();
        let (root, receipt_proof) = deposit_receipt::receipt_proof(&[value], 0);
        let header = alloy::rlp::encode(&alloy::consensus::Header {
            number: ev.block_number,
            receipts_root: root,
            ..Default::default()
        });
        let witness = DepositWitness {
            chain_id: ev.source_chain_id,
            block_number: ev.block_number,
            block_hash: keccak256(&header),
            header: header.into(),
            tx_index: 0,
            receipt_proof,
            log_index: 0,
        };
        let ev = DepositEvent {
            block_hash: witness.block_hash,
            log_index: 0,
            ..ev.clone()
        };
        (ev, witness)
    }

    #[test]
    fn a_proof_of_the_events_deposit_passes() {
        let ev = event(7);
        let (ev, w) = proven(&ev, deposit_log(ev.source_contract, 7, 1_000_000));
        assert!(w.verify().is_ok());
        check_witness_proves(&ev, &w).unwrap();
    }

    /// The event comes from the RPC's logs and the proof from the block's
    /// receipts: an RPC whose answers disagree makes the proof lead to
    /// another deposit at the event's block and log. That is retried, never
    /// sent: the bridge would credit the deposit the proof leads to.
    #[test]
    fn a_proof_of_another_deposit_id_or_emitter_is_retried() {
        let ev = event(7);
        for log in [
            deposit_log(ev.source_contract, 8, 1_000_000),
            deposit_log(Address::repeat_byte(0x23), 7, 1_000_000),
        ] {
            let (ev, w) = proven(&ev, log);
            assert!(w.verify().is_ok());
            let got = check_witness_proves(&ev, &w);
            assert!(
                matches!(&got, Err(RelayerError::ProofGeneration(m)) if m.contains("proves depositId")),
                "{got:?}"
            );
        }
    }

    /// What the bridge would refuse in the proven log cannot be finalized
    /// from it, now or later; the event's block, chain and log are still
    /// checked first.
    #[test]
    fn a_proven_log_the_bridge_refuses_is_unprovable_and_another_block_is_retried() {
        let ev = event(7);
        let (ev, w) = proven(&ev, deposit_log(ev.source_contract, 7, 0));
        assert!(matches!(
            check_witness_proves(&ev, &w),
            Err(RelayerError::Unprovable(m)) if m.contains("amount is zero")
        ));
        let (ev, w) = proven(&ev, deposit_log(ev.source_contract, 7, 1_000_000));
        let other_block = DepositEvent {
            block_hash: B256::repeat_byte(0x01),
            ..ev
        };
        assert!(matches!(
            check_witness_proves(&other_block, &w),
            Err(RelayerError::ProofGeneration(m)) if m.contains("block hash")
        ));
    }

    /// [`ReceiptWitnessBuilder::build`] on an RPC that answers for a block of
    /// one transaction whose receipt holds `log` alone, the emitter of `log`
    /// taken for the bridge; `ev` moved to that block, transaction and log.
    async fn built(
        ev: &DepositEvent,
        log: deposit_receipt::RpcLog,
    ) -> (DepositEvent, Result<DepositWitness, RelayerError>) {
        use alloy::{primitives::Bloom, providers::ProviderBuilder, transports::mock::Asserter};
        use serde_json::json;
        let tx_hash = B256::repeat_byte(0xaa);
        let mut receipt = json!({
            "type": "0x2",
            "status": "0x1",
            "cumulativeGasUsed": "0xc350",
            "logsBloom": Bloom::ZERO,
            "logs": [{ "address": log.address, "topics": log.topics, "data": log.data }],
            "transactionHash": tx_hash,
            "transactionIndex": "0x0",
            "blockHash": B256::ZERO,
        });
        let value = serde_json::from_value::<deposit_receipt::RpcReceipt>(receipt.clone())
            .unwrap()
            .trie_value();
        let (root, _) = deposit_receipt::receipt_proof(&[value], 0);
        let header = alloy::rpc::types::Header::new(alloy::consensus::Header {
            number: ev.block_number,
            receipts_root: root,
            ..Default::default()
        });
        receipt["blockHash"] = json!(header.hash);
        let asserter = Asserter::new();
        asserter.push_success(&receipt);
        asserter.push_success(&header);
        asserter.push_success(&json!([receipt]));
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let ev = DepositEvent {
            block_hash: header.hash,
            tx_hash,
            log_index: 0,
            ..ev.clone()
        };
        let got = ReceiptWitnessBuilder::new(provider, log.address)
            .build(&ev)
            .await;
        (ev, got)
    }

    /// The production builder checks what it built against the event: the
    /// receipt of the event's own deposit gives its witness, and one whose
    /// `Deposit` is another deposit's is retried, never handed on.
    #[tokio::test]
    async fn the_production_builder_hands_on_only_a_proof_of_the_events_deposit() {
        let ev = event(7);
        let (ev, got) = built(&ev, deposit_log(ev.source_contract, 7, 1_000_000)).await;
        let w = got.unwrap();
        assert_eq!((w.block_hash, w.log_index), (ev.block_hash, 0));
        check_witness_proves(&ev, &w).unwrap();

        let (_, got) = built(&ev, deposit_log(ev.source_contract, 8, 1_000_000)).await;
        assert!(
            matches!(&got, Err(RelayerError::ProofGeneration(m)) if m.contains("proves depositId")),
            "{got:?}"
        );
    }
}
