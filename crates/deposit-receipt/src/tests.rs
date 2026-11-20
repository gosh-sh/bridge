use super::*;

const BLOCK: &str = include_str!("fixtures/arbitrum_sepolia_326657966_block.json");
const RECEIPTS: &str = include_str!("fixtures/arbitrum_sepolia_326657966_receipts.json");
/// The same block as `scripts/deposit-receipt/vectors.py live` wrote it: an
/// independent encoder, and the vector the TVM tests prove on-chain.
const VECTOR: &str =
    include_str!("../../../scripts/deposit-receipt/fixtures/arbitrum_sepolia_326657966.json");

fn unhex(s: &str) -> Vec<u8> {
    alloy::primitives::hex::decode(s).unwrap()
}

#[test]
fn a_live_arbitrum_block_rebuilds_its_receipts_root_and_hash() {
    let header: Header = serde_json::from_str(BLOCK).unwrap();
    let mut receipts: Vec<RpcReceipt> = serde_json::from_str(RECEIPTS).unwrap();
    receipts.sort_by_key(|r| r.transaction_index);
    let types: std::collections::BTreeSet<u64> = receipts
        .iter()
        .map(|r| r.ty.map_or(0, |t| t.to()))
        .collect();
    assert_eq!(types, [0, 2, 0x6a].into());

    let values: Vec<Vec<u8>> = receipts.iter().map(RpcReceipt::trie_value).collect();
    let vector: serde_json::Value = serde_json::from_str(VECTOR).unwrap();
    let fd = &vector["finalizeDeposit"];
    let index = fd["txIndex"].as_u64().unwrap() as usize;
    let (root, proof) = receipt_proof(&values, index);
    assert_eq!(root, header.inner.receipts_root);
    let expected: Vec<Vec<u8>> = fd["receiptProof"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| unhex(p.as_str().unwrap()))
        .collect();
    assert_eq!(
        proof.iter().map(|p| p.to_vec()).collect::<Vec<_>>(),
        expected
    );

    let rlp = alloy::rlp::encode(&header.inner);
    assert_eq!(keccak256(&rlp), header.hash);
    assert_eq!(rlp, unhex(fd["header"].as_str().unwrap()));
}

fn rebuilds_root_and_hash(block: &str, receipts: &str) -> std::collections::BTreeSet<u64> {
    let header: Header = serde_json::from_str(block).unwrap();
    let mut receipts: Vec<RpcReceipt> = serde_json::from_str(receipts).unwrap();
    receipts.sort_by_key(|r| r.transaction_index);
    let values: Vec<Vec<u8>> = receipts.iter().map(RpcReceipt::trie_value).collect();
    for index in 0..values.len() {
        assert_eq!(
            receipt_proof(&values, index).0,
            header.inner.receipts_root,
            "{index}"
        );
    }
    assert_eq!(keccak256(alloy::rlp::encode(&header.inner)), header.hash);
    receipts
        .iter()
        .map(|r| r.ty.map_or(0, |t| t.to()))
        .collect()
}

#[test]
fn a_live_op_stack_block_with_canyon_deposit_receipts_rebuilds_its_root() {
    let types = rebuilds_root_and_hash(
        include_str!("fixtures/base_sepolia_55363630_block.json"),
        include_str!("fixtures/base_sepolia_55363630_receipts.json"),
    );
    assert_eq!(types, [0, 2, OP_DEPOSIT_TX_TYPE as u64].into());
}

#[test]
fn a_live_mantle_block_whose_deposit_receipt_has_no_version_rebuilds_its_root() {
    let types = rebuilds_root_and_hash(
        include_str!("fixtures/mantle_102932123_block.json"),
        include_str!("fixtures/mantle_102932123_receipts.json"),
    );
    assert_eq!(types, [0, OP_DEPOSIT_TX_TYPE as u64].into());
}

fn witness(nodes: usize, node_len: usize, header_len: usize, log_index: u16) -> DepositWitness {
    DepositWitness {
        chain_id: 1,
        block_number: 1,
        block_hash: B256::ZERO,
        header: vec![0; header_len].into(),
        tx_index: 0,
        receipt_proof: vec![vec![0; node_len].into(); nodes],
        log_index,
    }
}

/// Gas measured in tvm-debugger up to `tvm.accept()` of eccBridge 1.19.0's
/// `finalizeDeposit` (`scripts/measure_finalize_gas.py`): (proof nodes, header
/// plus proof bytes, logIndex, gas).
const MEASURED: [(usize, usize, u16, u64); 36] = [
    (3, 1825, 0, 93029),     // deposit alone, block 40, transaction 17
    (3, 4966, 20, 139130),   // 20 transfers, block 40, transaction 17
    (3, 11246, 60, 247338),  // 60 transfers, block 40, transaction 17
    (3, 17526, 100, 336616), // 100 transfers, block 40, transaction 17
    (3, 25376, 150, 477079), // 150 transfers, block 40, transaction 17
    (3, 41076, 250, 732888), // 250 transfers, block 40, transaction 17
    (3, 1986, 0, 93198),     // deposit alone, block 3000, transaction 17
    (3, 5127, 20, 139099),   // 20 transfers, block 3000, transaction 17
    (3, 11407, 60, 247407),  // 60 transfers, block 3000, transaction 17
    (3, 17687, 100, 336285), // 100 transfers, block 3000, transaction 17
    (3, 25537, 150, 476948), // 150 transfers, block 3000, transaction 17
    (3, 41237, 250, 733288), // 250 transfers, block 3000, transaction 17
    (3, 31887, 1, 210563),   // one log of 30061 B, block 40, transaction 17
    (3, 12436, 10, 154993),  // 10 logs of 1061 B, block 40, transaction 17
    (3, 28351, 25, 248013),  // 25 logs of 1061 B, block 40, transaction 17
    (3, 44266, 40, 340594),  // 40 logs of 1061 B, block 40, transaction 17
    (7, 2656, 0, 148369),    // deposit alone, block 3000, transaction 2999
    (7, 12077, 60, 302203),  // 60 transfers, block 3000, transaction 2999
    (7, 18357, 100, 391581), // 100 transfers, block 3000, transaction 2999
    (7, 26207, 150, 532044), // 150 transfers, block 3000, transaction 2999
    (7, 41907, 250, 788384), // 250 transfers, block 3000, transaction 2999
    (3, 21260, 158, 473676), // 158 logs of 123 B, block 40, transaction 17
    (3, 21765, 157, 475661), // 157 logs of 127 B, block 40, transaction 17
    (3, 22262, 156, 476248), // 156 logs of 131 B, block 40, transaction 17
    (3, 22751, 155, 471010), // 155 logs of 135 B, block 40, transaction 17
    (3, 23093, 153, 473640), // 153 logs of 139 B, block 40, transaction 17
    (7, 19262, 135, 467846), // 135 logs of 123 B, block 3000, transaction 2999
    (7, 19675, 134, 474775), // 134 logs of 127 B, block 3000, transaction 2999
    (7, 20080, 133, 474956), // 133 logs of 131 B, block 3000, transaction 2999
    (7, 20477, 132, 474562), // 132 logs of 135 B, block 3000, transaction 2999
    (7, 20866, 131, 474268), // 131 logs of 139 B, block 3000, transaction 2999
    (3, 6626, 200, 391536),  // 200 logs of 24 B (no topic, no data), block 40, transaction 17
    (3, 10526, 150, 385374), // 150 logs of 58 B (one topic, no data), block 40, transaction 17
    (3, 25526, 150, 477458), // 150 logs of 158 B (four topics, no data), block 40, transaction 17
    (3, 7346, 230, 441901),  // 230 logs of 24 B (no topic, no data), block 40, transaction 17
    (7, 7217, 190, 437065),  // 190 logs of 24 B (no topic, no data), block 3000, transaction 2999
];

/// The estimate exceeds every measurement by more than 1/25, 4%.
const FLOOR_DIVISOR: u64 = 25;
/// A deposit whose measured gas, raised by 1/20, 5%, still fits the credit is
/// not sent through a wallet. The rule holds for the rows whose logs average
/// 60 bytes or more; cheaper logs (`bytes < 60 * logIndex`) are sent through a
/// wallet from well under the credit, and only the floor applies to them.
const FIT_DIVISOR: u64 = 20;
const CHEAP_LOG_BYTES: usize = 60;

#[test]
fn the_gas_estimate_stays_above_every_measurement_and_refuses_none_that_fits() {
    for (nodes, bytes, log_index, gas) in MEASURED {
        let w = witness(nodes, 0, bytes, log_index);
        let estimate = w.estimated_gas();
        assert!(
            estimate > gas + gas / FLOOR_DIVISOR,
            "{nodes} nodes, {bytes} bytes, log {log_index}: {estimate} vs {gas}"
        );
        if gas + gas / FIT_DIVISOR <= AN_GAS_CREDIT
            && bytes >= CHEAP_LOG_BYTES * usize::from(log_index)
        {
            assert!(
                w.check_gas().is_ok(),
                "{nodes} nodes, {bytes} bytes, log {log_index}: refused at {estimate}, takes {gas}"
            );
        }
        if gas > AN_GAS_CREDIT {
            assert_eq!(w.gas_path(), GasPath::Wallet, "{estimate} vs {gas}");
            assert!(
                w.wallet_value() >= gas * AN_NANO_PER_GAS,
                "{nodes} nodes, {bytes} bytes, log {log_index}: {} vs {gas}",
                w.wallet_value()
            );
        }
    }
}

#[test]
fn a_deposit_over_the_gas_credit_is_not_an_external_message() {
    assert!(witness(3, 500, 600, 60).check_gas().is_ok());
    assert!(witness(3, 500, 600, 240).check_gas().is_err());
    let largest = (AN_GAS_CREDIT - 55_600 - 14_000) / 5;
    assert!(witness(1, 0, largest as usize, 0).check_gas().is_ok());
    assert!(witness(1, 0, largest as usize + 1, 0).check_gas().is_err());
}

#[test]
fn the_gas_path_has_three_outcomes() {
    assert_eq!(witness(3, 500, 600, 100).gas_path(), GasPath::External);
    assert_eq!(witness(3, 500, 600, 250).gas_path(), GasPath::Wallet);
    assert!(witness(3, 500, 600, 250).needs_wallet());
    assert_eq!(witness(3, 500, 600, 10_000).gas_path(), GasPath::TooMuch);
    assert!(witness(3, 500, 600, 10_000).check_wallet().is_err());
    assert!(witness(3, 500, 600, 250).check_wallet().is_ok());
}

#[test]
fn the_gas_path_changes_exactly_above_each_limit() {
    // One node and one log before the deposit cost 69,600 + 1,840 gas; a byte costs
    // 5.
    let at = |limit: u64| witness(1, 0, ((limit - 71_440) / 5) as usize, 1);
    let credit = at(AN_GAS_CREDIT);
    assert_eq!(credit.estimated_gas(), AN_GAS_CREDIT);
    assert_eq!(credit.gas_path(), GasPath::External);
    let above = witness(1, 0, credit.header.len() + 1, 1);
    assert_eq!(above.estimated_gas(), AN_GAS_CREDIT + 5);
    assert_eq!(above.gas_path(), GasPath::Wallet);

    let limit = at(AN_TX_GAS_LIMIT);
    assert_eq!(limit.estimated_gas(), AN_TX_GAS_LIMIT);
    assert_eq!(limit.gas_path(), GasPath::Wallet);
    assert!(limit.check_wallet().is_ok());
    let above = witness(1, 0, limit.header.len() + 1, 1);
    assert_eq!(above.estimated_gas(), AN_TX_GAS_LIMIT + 5);
    assert_eq!(above.gas_path(), GasPath::TooMuch);
    assert!(above.check_wallet().is_err());
}

#[test]
fn the_wallet_value_is_the_estimate_and_a_quarter_at_a_thousand_nano_a_gas() {
    let w = witness(3, 500, 600, 250);
    let gas = w.estimated_gas();
    assert_eq!(w.wallet_value(), (gas + gas / 4) * 1_000);
}

#[test]
fn a_large_witness_is_not_refused_by_its_size_alone() {
    let w = witness(1, 0, 50_000, 0);
    assert!(w.payload_len() > 45_000);
    assert!(w.check_wallet().is_ok());
    assert_eq!(w.gas_path(), GasPath::External);
}

#[test]
fn only_an_encoded_message_is_judged_by_size() {
    assert!(check_message_size(64_000).is_ok());
    assert!(check_message_size(64_001).is_err());
}

#[test]
fn only_the_bridges_six_field_deposit_passes_the_shape_check() {
    let bridge = Address::repeat_byte(0x42);
    let deposit = RpcLog {
        address: bridge,
        topics: vec![
            DEPOSIT_TOPIC0,
            B256::with_last_byte(7),
            B256::with_last_byte(0xab),
        ],
        data: vec![0u8; DEPOSIT_DATA_LEN].into(),
    };
    assert_eq!(
        check_deposit_log(&deposit, bridge),
        Ok(B256::with_last_byte(7))
    );
    assert!(check_deposit_log(&deposit, Address::repeat_byte(0x43)).is_err());

    // The five-field event the bridge emitted before the token was added.
    let legacy = keccak256("Deposit(uint256,address,uint256,bytes32,uint256)");
    let mut log = deposit.clone();
    log.topics[0] = legacy;
    log.data = vec![0u8; 96].into();
    assert!(check_deposit_log(&log, bridge).is_err());

    let mut log = deposit.clone();
    log.data = vec![0u8; DEPOSIT_DATA_LEN + 32].into();
    assert!(check_deposit_log(&log, bridge).is_err());
    let mut log = deposit;
    log.topics.push(B256::ZERO);
    assert!(check_deposit_log(&log, bridge).is_err());
}

#[test]
fn the_topic_is_the_events_signature() {
    assert_eq!(
        keccak256("Deposit(uint256,address,uint256,bytes32,uint256,address)"),
        DEPOSIT_TOPIC0
    );
}

#[test]
fn finalize_params_carry_the_abi_names() {
    let w = DepositWitness {
        chain_id: 421614,
        block_number: 1,
        block_hash: B256::ZERO,
        header: vec![0xf9, 0x01].into(),
        tx_index: 9,
        receipt_proof: vec![vec![0xc0].into()],
        log_index: 1,
    };
    assert_eq!(
        w.finalize_params(),
        json!({"chainId": "421614", "header": "f901", "txIndex": 9, "receiptProof": ["c0"], "logIndex": 1})
    );
    assert_eq!(w.payload_len(), 3);
}

/// The live Arbitrum Sepolia deposit transaction, read through a node that
/// answers `eth_getTransactionReceipt` with `receipt`; the block and its
/// receipts are the real ones. Its `Deposit` log predates the token field, so
/// a fetch that gets as far as the log ends in `NotDeposit`.
async fn fetch_with(receipt: serde_json::Value, log_index: usize) -> Result<DepositWitness, Error> {
    use alloy::{providers::ProviderBuilder, transports::mock::Asserter};
    let vector: serde_json::Value = serde_json::from_str(VECTOR).unwrap();
    let asserter = Asserter::new();
    asserter.push_success(&receipt);
    asserter.push_success(&serde_json::from_str::<serde_json::Value>(BLOCK).unwrap());
    asserter.push_success(&serde_json::from_str::<serde_json::Value>(RECEIPTS).unwrap());
    let provider = ProviderBuilder::new().connect_mocked_client(asserter);
    fetch(
        &provider,
        421_614,
        "0xcee5d884bc1b7f4cc84a31fea74f3c8809d19bd5"
            .parse()
            .unwrap(),
        vector["blockHash"].as_str().unwrap().parse().unwrap(),
        vector["transactionHash"].as_str().unwrap().parse().unwrap(),
        log_index,
    )
    .await
}

/// The deposit transaction's receipt as `eth_getBlockReceipts` returns it.
fn block_receipt() -> serde_json::Value {
    let receipts: Vec<serde_json::Value> = serde_json::from_str(RECEIPTS).unwrap();
    receipts
        .into_iter()
        .find(|r| r["transactionIndex"] == "0x9")
        .unwrap()
}

#[tokio::test]
async fn the_verdict_is_read_from_the_receipt_that_rebuilt_the_block() {
    // A node behind a load balancer answers from a stale branch that the
    // transaction failed. The block's own receipt is a success, and only
    // that one decides: here, that its log is not the current Deposit.
    let mut stale = block_receipt();
    stale["status"] = "0x0".into();
    stale["logs"] = serde_json::json!([]);
    let got = fetch_with(stale, 1).await;
    assert!(
        matches!(
            got,
            Err(Error::NotDeposit {
                index: 1,
                ..
            })
        ),
        "{got:?}"
    );
    let got = fetch_with(block_receipt(), 0).await;
    assert!(
        matches!(
            got,
            Err(Error::NotDeposit {
                index: 0,
                ..
            })
        ),
        "{got:?}"
    );
}

#[tokio::test]
async fn a_receipt_of_another_block_is_retried_never_a_verdict() {
    let mut elsewhere = block_receipt();
    elsewhere["blockHash"] = format!("0x{}", "11".repeat(32)).into();
    elsewhere["status"] = "0x0".into();
    let got = fetch_with(elsewhere, 1).await;
    assert!(matches!(got, Err(Error::BlockChanged(..))), "{got:?}");
}
