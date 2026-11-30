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

#[test]
fn the_walk_reaches_every_receipt_of_the_live_blocks_including_the_typed_ones() {
    // Every receipt of a real block, whatever its type (legacy, 0x2, the OP
    // Stack deposit 0x7e, the Arbitrum 0x6a), is reached from the real
    // `receiptsRoot`: log 0 is the fixture's own, the receipt has none, or it
    // failed.
    let mut walked = std::collections::BTreeSet::new();
    for (block, receipts) in [
        (BLOCK, RECEIPTS),
        (
            include_str!("fixtures/base_sepolia_55363630_block.json"),
            include_str!("fixtures/base_sepolia_55363630_receipts.json"),
        ),
        (
            include_str!("fixtures/mantle_102932123_block.json"),
            include_str!("fixtures/mantle_102932123_receipts.json"),
        ),
    ] {
        let header: Header = serde_json::from_str(block).unwrap();
        let mut receipts: Vec<RpcReceipt> = serde_json::from_str(receipts).unwrap();
        receipts.sort_by_key(|r| r.transaction_index);
        let values: Vec<Vec<u8>> = receipts.iter().map(RpcReceipt::trie_value).collect();
        for (index, receipt) in receipts.iter().enumerate() {
            let (root, receipt_proof) = receipt_proof(&values, index);
            assert_eq!(root, header.inner.receipts_root);
            let w = DepositWitness {
                chain_id: 1,
                block_number: header.inner.number,
                block_hash: header.hash,
                header: alloy::rlp::encode(&header.inner).into(),
                tx_index: index.try_into().unwrap(),
                receipt_proof,
                log_index: 0,
            };
            match receipt.logs.first() {
                _ if !receipt.succeeded() => assert_eq!(
                    w.proven_log().unwrap_err(),
                    "the transaction failed: the bridge proves only a successful receipt",
                    "receipt {index}"
                ),
                Some(expected) => {
                    let log = w.proven_log().unwrap();
                    assert_eq!(log.address, expected.address, "receipt {index}");
                    assert_eq!(log.topics, expected.topics, "receipt {index}");
                    assert_eq!(log.data, expected.data, "receipt {index}");
                },
                None => assert_eq!(
                    w.proven_log().unwrap_err(),
                    "log 0 is past the end of the receipt's 0 logs",
                    "receipt {index}"
                ),
            }
            walked.insert(receipt.ty.map_or(0, |t| t.to::<u64>()));
        }
    }
    assert_eq!(walked, [0, 2, 0x6a, u64::from(OP_DEPOSIT_TX_TYPE)].into());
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

/// Gas measured in tvm-debugger up to `tvm.accept()` of eccBridge 1.20.0's
/// `finalizeDeposit` (`scripts/measure_finalize_gas.py`): (proof nodes, header
/// plus proof bytes, logIndex, gas).
const MEASURED: [(usize, usize, u16, u64); 36] = [
    (3, 1825, 0, 92568),     // deposit alone, block 40, transaction 17
    (3, 4966, 20, 138669),   // 20 transfers, block 40, transaction 17
    (3, 11246, 60, 246877),  // 60 transfers, block 40, transaction 17
    (3, 17526, 100, 336055), // 100 transfers, block 40, transaction 17
    (3, 25376, 150, 476618), // 150 transfers, block 40, transaction 17
    (3, 41076, 250, 732427), // 250 transfers, block 40, transaction 17
    (3, 1986, 0, 92737),     // deposit alone, block 3000, transaction 17
    (3, 5127, 20, 138638),   // 20 transfers, block 3000, transaction 17
    (3, 11407, 60, 246946),  // 60 transfers, block 3000, transaction 17
    (3, 17687, 100, 335824), // 100 transfers, block 3000, transaction 17
    (3, 25537, 150, 476487), // 150 transfers, block 3000, transaction 17
    (3, 41237, 250, 732827), // 250 transfers, block 3000, transaction 17
    (3, 31887, 1, 210102),   // one log of 30061 B, block 40, transaction 17
    (3, 12436, 10, 154532),  // 10 logs of 1061 B, block 40, transaction 17
    (3, 28351, 25, 247552),  // 25 logs of 1061 B, block 40, transaction 17
    (3, 44266, 40, 340133),  // 40 logs of 1061 B, block 40, transaction 17
    (7, 2656, 0, 147908),    // deposit alone, block 3000, transaction 2999
    (7, 12077, 60, 301742),  // 60 transfers, block 3000, transaction 2999
    (7, 18357, 100, 391120), // 100 transfers, block 3000, transaction 2999
    (7, 26207, 150, 531583), // 150 transfers, block 3000, transaction 2999
    (7, 41907, 250, 787923), // 250 transfers, block 3000, transaction 2999
    (3, 21260, 158, 473215), // 158 logs of 123 B, block 40, transaction 17
    (3, 21765, 157, 475200), // 157 logs of 127 B, block 40, transaction 17
    (3, 22262, 156, 475787), // 156 logs of 131 B, block 40, transaction 17
    (3, 22751, 155, 470549), // 155 logs of 135 B, block 40, transaction 17
    (3, 23093, 153, 473179), // 153 logs of 139 B, block 40, transaction 17
    (7, 19262, 135, 467385), // 135 logs of 123 B, block 3000, transaction 2999
    (7, 19675, 134, 474314), // 134 logs of 127 B, block 3000, transaction 2999
    (7, 20080, 133, 474495), // 133 logs of 131 B, block 3000, transaction 2999
    (7, 20477, 132, 474101), // 132 logs of 135 B, block 3000, transaction 2999
    (7, 20866, 131, 473807), // 131 logs of 139 B, block 3000, transaction 2999
    (3, 6626, 200, 391075),  // 200 logs of 24 B (no topic, no data), block 40, transaction 17
    (3, 10526, 150, 384913), // 150 logs of 58 B (one topic, no data), block 40, transaction 17
    (3, 25526, 150, 476997), // 150 logs of 158 B (four topics, no data), block 40, transaction 17
    (3, 7346, 230, 441440),  // 230 logs of 24 B (no topic, no data), block 40, transaction 17
    (7, 7217, 190, 436604),  // 190 logs of 24 B (no topic, no data), block 3000, transaction 2999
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
fn the_gas_checks_do_not_refuse_a_large_witness() {
    let w = witness(1, 0, 50_000, 0);
    assert!(w.payload_len() > 45_000);
    assert!(w.check_wallet().is_ok());
    assert_eq!(w.gas_path(), GasPath::External);
}

#[test]
fn an_encoded_message_is_judged_by_its_length_in_base64() {
    assert!(check_message_size(MAX_MESSAGE_BASE64).is_ok());
    assert!(check_message_size(MAX_MESSAGE_BASE64 + 1).is_err());
}

/// The length of the request a node gets for a message whose base64 is
/// `body_len` characters, as tvm-sdk's `send_message` builds it
/// (`ExtMessageV3`, the same in v3.0.6.an and v3.1.0.an): the message's id,
/// the message itself as `body`, no expiry, the thread id (34 bytes in hex),
/// the block manager's token as acki-nacki's `ext-messages-auth` issues it
/// (`unsigned` in milliseconds, a hex signature, the issuer's hex key), and
/// the destination's dapp and account ids. The order of the fields does not
/// change the length.
fn request_len(body_len: usize) -> usize {
    let token = serde_json::json!({
        "unsigned": "1".repeat(13),
        "signature": "ab".repeat(64),
        "issuer": { "bm": "cd".repeat(32) },
    });
    serde_json::json!([{
        "id": "ef".repeat(32),
        "body": "A".repeat(body_len),
        "expire_at": null,
        "thread_id": "00".repeat(34),
        "ext_message_token": token,
        "dapp_id": "12".repeat(32),
        "account_id": "34".repeat(32),
    }])
    .to_string()
    .len()
}

/// A node reads a request body of up to 64 KiB. The longest message the
/// relayer and the CLI send fits it with today's token, and gives away at
/// most a little room for a longer token: a message that would fit is not
/// called too long.
#[test]
fn the_longest_message_fits_one_request_with_little_room_to_spare() {
    assert!(request_len(MAX_MESSAGE_BASE64) <= MAX_REQUEST_BODY);
    assert!(
        MAX_REQUEST_BODY - request_len(MAX_MESSAGE_BASE64) < 72,
        "{} bytes of the request are left unused",
        MAX_REQUEST_BODY - request_len(MAX_MESSAGE_BASE64)
    );
    assert_eq!(
        MAX_MESSAGE_BASE64 % 4,
        0,
        "a base64 length is a multiple of 4"
    );
}

/// 48,639 bytes are 64,852 characters in base64: a payload of that size may
/// still fit, and one byte more cannot, whatever the rest of the message.
#[test]
fn a_payload_longer_in_base64_than_a_node_takes_is_refused_before_any_encoding() {
    let at = witness(1, 100, 48_539, 0);
    assert_eq!(at.payload_len(), 48_639);
    assert_eq!(at.check_payload_size(), Ok(()));

    let over = witness(1, 100, 48_540, 0);
    assert_eq!(over.payload_len(), 48_640);
    let reason = over.check_payload_size().unwrap_err();
    assert!(
        reason.contains("48640 bytes")
            && reason.contains("64856 characters in base64")
            && reason.contains(&format!("over the {MAX_MESSAGE_BASE64} a node accepts")),
        "{reason}"
    );

    // A receipt of 300,000 bytes: a wallet's gas, and no message can carry it.
    let receipt = witness(1, 300_000, 600, 0);
    assert_eq!(receipt.gas_path(), GasPath::Wallet);
    assert!(receipt.check_payload_size().is_err());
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
    fetch_from(
        receipt,
        serde_json::from_str(BLOCK).unwrap(),
        serde_json::from_str(RECEIPTS).unwrap(),
        log_index,
    )
    .await
}

/// The live deposit transaction through a node that answers with `receipt`,
/// `block` and `receipts`.
async fn fetch_from(
    receipt: serde_json::Value,
    block: serde_json::Value,
    receipts: serde_json::Value,
    log_index: usize,
) -> Result<DepositWitness, Error> {
    use alloy::{providers::ProviderBuilder, transports::mock::Asserter};
    let vector: serde_json::Value = serde_json::from_str(VECTOR).unwrap();
    let block_hash = block["hash"].as_str().unwrap().parse().unwrap();
    let asserter = Asserter::new();
    asserter.push_success(&receipt);
    asserter.push_success(&block);
    asserter.push_success(&receipts);
    let provider = ProviderBuilder::new().connect_mocked_client(asserter);
    fetch(
        &provider,
        421_614,
        LIVE_BRIDGE.parse().unwrap(),
        block_hash,
        vector["transactionHash"].as_str().unwrap().parse().unwrap(),
        log_index,
    )
    .await
}

/// The EVM bridge of the live deposit.
const LIVE_BRIDGE: &str = "0xcee5d884bc1b7f4cc84a31fea74f3c8809d19bd5";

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

// ---------------------------------------------------- the witness checked

/// Another live deposit, written as `VECTOR` was.
const OTHER_VECTOR: &str =
    include_str!("../../../scripts/deposit-receipt/fixtures/arbitrum_sepolia_326615634.json");

/// A topic or data word holding `v`.
fn word(v: u64) -> B256 {
    B256::left_padding_from(&v.to_be_bytes())
}

/// The EVM bridge of the synthetic blocks.
fn bridge() -> Address {
    Address::repeat_byte(0x42)
}

/// The bridge's `Deposit` of `deposit_id` as the EVM bridge emits it:
/// amount, recipient, timestamp and token.
fn deposit_log(emitter: Address, deposit_id: u64) -> RpcLog {
    RpcLog {
        address: emitter,
        topics: vec![DEPOSIT_TOPIC0, word(deposit_id), word(0xab)],
        data: [word(1_000_000), word(0x77), word(1_760_000_000), word(0x55)]
            .map(|w| w.0)
            .concat()
            .into(),
    }
}

/// A token transfer, the log a deposit transaction holds beside the
/// bridge's.
fn transfer_log() -> RpcLog {
    RpcLog {
        address: Address::repeat_byte(0x7a),
        topics: vec![
            keccak256("Transfer(address,address,uint256)"),
            word(1),
            word(2),
        ],
        data: word(1_000_000).to_vec().into(),
    }
}

fn receipt(ty: u64, status: u64, gas: u64, logs: Vec<RpcLog>) -> RpcReceipt {
    RpcReceipt {
        ty: Some(U64::from(ty)),
        status: Some(U64::from(status)),
        cumulative_gas_used: U64::from(gas),
        logs_bloom: Bloom::ZERO,
        logs,
        transaction_hash: B256::ZERO,
        transaction_index: U64::ZERO,
        block_hash: B256::ZERO,
        deposit_nonce: None,
        deposit_receipt_version: None,
    }
}

/// The trie value of a receipt that holds a transfer and then the bridge's
/// `Deposit` of `deposit_id`: the deposit is log 1.
fn deposit_receipt(deposit_id: u64) -> Vec<u8> {
    receipt(2, 1, 50_000, vec![
        transfer_log(),
        deposit_log(bridge(), deposit_id),
    ])
    .trie_value()
}

/// A block header with these roots, fields 4, 5 and 6.
fn synthetic_header(state_root: B256, transactions_root: B256, receipts_root: B256) -> Vec<u8> {
    alloy::rlp::encode(&alloy::consensus::Header {
        number: 9_000_000,
        state_root,
        transactions_root,
        receipts_root,
        ..Default::default()
    })
}

/// The witness of log `log_index` of `value`, the receipt-trie value of
/// transaction `tx_index` in a block of `txs` transactions whose other
/// receipts hold a transfer or nothing.
fn block_witness(value: &[u8], txs: usize, tx_index: usize, log_index: u16) -> DepositWitness {
    let values: Vec<Vec<u8>> = (0..txs)
        .map(|i| {
            if i == tx_index {
                return value.to_vec();
            }
            let logs = if i % 3 == 0 {
                vec![]
            } else {
                vec![transfer_log()]
            };
            receipt(2, 1, 21_000 * (i as u64 + 1), logs).trie_value()
        })
        .collect();
    let (root, receipt_proof) = receipt_proof(&values, tx_index);
    let header = synthetic_header(keccak256("state"), keccak256("transactions"), root);
    DepositWitness {
        chain_id: 421_614,
        block_number: 9_000_000,
        block_hash: keccak256(&header),
        header: header.into(),
        tx_index: u16::try_from(tx_index).unwrap(),
        receipt_proof,
        log_index,
    }
}

/// A deposit at transaction 17 of a block of 40, log 1 of its receipt: the
/// proof is the root branch, the branch of keys 0x10 to 0x1f and the leaf.
fn synthetic_witness() -> DepositWitness {
    block_witness(&deposit_receipt(7), 40, 17, 1)
}

fn identity(emitter: Address, deposit_id: u64) -> WitnessIdentity {
    WitnessIdentity {
        chain_id: 421_614,
        emitter,
        deposit_id: U256::from(deposit_id),
    }
}

/// `w` with proof node `at` replaced by `node`, and every reference above it,
/// the header's receiptsRoot and blockHash rebuilt to match: every hash in the
/// witness holds, so its check reads what `node` holds.
fn with_node(w: &DepositWitness, mut at: usize, mut node: Vec<u8>) -> DepositWitness {
    let mut out = w.clone();
    loop {
        let (old, new) = (keccak256(&out.receipt_proof[at]), keccak256(&node));
        out.receipt_proof[at] = node.into();
        if at == 0 {
            out.header = replace_hash(&out.header, old, new).into();
            out.block_hash = keccak256(&out.header);
            return out;
        }
        at -= 1;
        node = replace_hash(&out.receipt_proof[at], old, new);
    }
}

/// `bytes` with its one occurrence of `old` replaced by `new`.
fn replace_hash(bytes: &[u8], old: B256, new: B256) -> Vec<u8> {
    let found: Vec<usize> = bytes
        .windows(32)
        .enumerate()
        .filter(|(_, w)| *w == old.as_slice())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(found.len(), 1, "{old}");
    let mut out = bytes.to_vec();
    out[found[0]..found[0] + 32].copy_from_slice(new.as_slice());
    out
}

/// The RLP list of `items`, each already encoded.
fn rlp_list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload = items.concat();
    let mut out = Vec::new();
    alloy::rlp::Header {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut out);
    out.extend(payload);
    out
}

/// The items of an RLP list, each encoded whole.
fn rlp_items(list: &[u8]) -> Vec<Vec<u8>> {
    match alloy::rlp::Header::decode_raw(&mut &list[..]).unwrap() {
        alloy::rlp::PayloadView::List(items) => items.iter().map(|i| i.to_vec()).collect(),
        alloy::rlp::PayloadView::String(_) => panic!("not a list"),
    }
}

/// The three fields of `log`, each encoded.
fn raw_log(log: &RpcLog) -> [Vec<u8>; 3] {
    let topics: Vec<Vec<u8>> = log.topics.iter().map(alloy::rlp::encode).collect();
    [
        alloy::rlp::encode(log.address),
        rlp_list(&topics),
        alloy::rlp::encode(&log.data),
    ]
}

/// A type 2 receipt-trie value of `status` and `logs` as they are encoded.
fn raw_receipt(status: &[u8], logs: &[Vec<u8>]) -> Vec<u8> {
    let fields = [
        status.to_vec(),
        alloy::rlp::encode(50_000u64),
        alloy::rlp::encode([0u8; 256]),
        rlp_list(logs),
    ];
    [vec![2], rlp_list(&fields)].concat()
}

/// Each byte of the header changed in turn: the header no longer hashes to
/// blockHash.
fn every_changed_header_byte_is_refused(w: &DepositWitness) {
    assert!(w.verify().is_ok());
    for i in 0..w.header.len() {
        let mut header = w.header.to_vec();
        header[i] ^= 0x01;
        let changed = DepositWitness {
            header: header.into(),
            ..w.clone()
        };
        assert!(changed.verify().is_err(), "header byte {i}");
    }
}

/// Each byte of each proof node changed in turn: the node is no longer the
/// one its parent, or the header for the root, refers to.
fn every_changed_node_byte_is_refused(w: &DepositWitness) {
    assert!(w.verify().is_ok());
    for (n, node) in w.receipt_proof.iter().enumerate() {
        for i in 0..node.len() {
            let mut proof = w.receipt_proof.clone();
            let mut changed = node.to_vec();
            changed[i] ^= 0x01;
            proof[n] = changed.into();
            let changed = DepositWitness {
                receipt_proof: proof,
                ..w.clone()
            };
            assert!(changed.verify().is_err(), "node {n}, byte {i}");
        }
    }
}

#[tokio::test]
async fn a_live_witness_verifies_and_names_its_deposit() {
    use alloy::primitives::hex;
    // The live block with the deposit's log brought to the six-field event
    // the bridge reads now (the live one predates the token field), and the
    // block's receiptsRoot and hash rebuilt over it. Every other receipt is
    // the block's own; `fetch` builds the witness as from a node.
    let mut receipts: Vec<serde_json::Value> = serde_json::from_str(RECEIPTS).unwrap();
    let deposit = receipts
        .iter_mut()
        .find(|r| r["transactionIndex"] == "0x9")
        .unwrap();
    let event = &mut deposit["logs"][1];
    event["topics"][0] = hex::encode_prefixed(DEPOSIT_TOPIC0).into();
    let data = format!(
        "{}{}",
        event["data"].as_str().unwrap(),
        hex::encode(word(0x55))
    );
    event["data"] = data.into();
    let mut parsed: Vec<RpcReceipt> = receipts
        .iter()
        .map(|r| serde_json::from_value(r.clone()).unwrap())
        .collect();
    parsed.sort_by_key(|r| r.transaction_index);
    let values: Vec<Vec<u8>> = parsed.iter().map(RpcReceipt::trie_value).collect();
    let mut block: serde_json::Value = serde_json::from_str(BLOCK).unwrap();
    block["receiptsRoot"] = hex::encode_prefixed(receipt_proof(&values, 9).0).into();
    let header: Header = serde_json::from_value(block.clone()).unwrap();
    let hash = hex::encode_prefixed(keccak256(alloy::rlp::encode(&header.inner)));
    block["hash"] = hash.clone().into();
    for r in &mut receipts {
        r["blockHash"] = hash.clone().into();
    }
    let deposit = receipts
        .iter()
        .find(|r| r["transactionIndex"] == "0x9")
        .unwrap()
        .clone();
    let w = fetch_from(deposit.clone(), block, receipts.into(), 1)
        .await
        .unwrap();

    let event = &deposit["logs"][1];
    let emitter: Address = event["address"].as_str().unwrap().parse().unwrap();
    let deposit_id: B256 = event["topics"][1].as_str().unwrap().parse().unwrap();
    assert_eq!(emitter, LIVE_BRIDGE.parse::<Address>().unwrap());
    assert_eq!(
        w.verify(),
        Ok(WitnessIdentity {
            chain_id: 421_614,
            emitter,
            deposit_id: U256::from_be_bytes(deposit_id.0),
        })
    );
    // The token transfer before the deposit, the bridge's other event after
    // it, the end of the logs; the transactions beside it.
    for log_index in [0, 2, 3] {
        let other = DepositWitness {
            log_index,
            ..w.clone()
        };
        assert!(other.verify().is_err(), "log {log_index}");
    }
    for tx_index in [8, 10] {
        let other = DepositWitness {
            tx_index,
            ..w.clone()
        };
        assert!(other.verify().is_err(), "transaction {tx_index}");
    }
    every_changed_header_byte_is_refused(&w);
    every_changed_node_byte_is_refused(&w);
}

#[test]
fn the_live_vectors_walk_to_their_logs_and_the_bridge_refuses_their_legacy_deposit() {
    // The live vectors as `scripts/deposit-receipt/vectors.py` wrote them, an
    // encoder of its own: the walk reaches the log each names, and that log is
    // the five-field `Deposit` from before the token field, which the bridge
    // does not read.
    for vector in [VECTOR, OTHER_VECTOR] {
        let v: serde_json::Value = serde_json::from_str(vector).unwrap();
        let fd = &v["finalizeDeposit"];
        let w = DepositWitness {
            chain_id: v["chainId"].as_u64().unwrap(),
            block_number: v["blockNumber"].as_u64().unwrap(),
            block_hash: v["blockHash"].as_str().unwrap().parse().unwrap(),
            header: unhex(fd["header"].as_str().unwrap()).into(),
            tx_index: fd["txIndex"].as_u64().unwrap().try_into().unwrap(),
            receipt_proof: fd["receiptProof"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| unhex(p.as_str().unwrap()).into())
                .collect(),
            log_index: fd["logIndex"].as_u64().unwrap().try_into().unwrap(),
        };
        let event = &v["logs"][0];
        assert_eq!(event["index"], fd["logIndex"]);
        let log = w.proven_log().unwrap();
        assert_eq!(
            log.address,
            event["address"]
                .as_str()
                .unwrap()
                .parse::<Address>()
                .unwrap()
        );
        let topics: Vec<B256> = event["topics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap().parse().unwrap())
            .collect();
        assert_eq!(log.topics, topics);
        assert_eq!(log.data.to_vec(), unhex(event["data"].as_str().unwrap()));
        assert_eq!(
            log.topics[0],
            keccak256("Deposit(uint256,address,uint256,bytes32,uint256)")
        );
        let refused = w.verify().unwrap_err();
        assert!(
            refused.contains("not the bridge's Deposit event"),
            "{refused}"
        );
    }
}

#[test]
fn a_synthetic_witness_verifies() {
    // Keys of every length rlp(txIndex) takes (0x80, one byte, 0x81 xx and
    // 0x82 xx xx), a trie of one leaf, and legacy, typed and OP Stack deposit
    // receipts.
    for (txs, tx_index) in [
        (1, 0),
        (2, 1),
        (40, 0),
        (40, 17),
        (130, 127),
        (130, 128),
        (300, 256),
        (300, 299),
    ] {
        for ty in [0, 2, u64::from(OP_DEPOSIT_TX_TYPE)] {
            let logs = vec![transfer_log(), deposit_log(bridge(), 7)];
            let value = receipt(ty, 1, 50_000, logs).trie_value();
            assert_eq!(
                block_witness(&value, txs, tx_index, 1).verify(),
                Ok(identity(bridge(), 7)),
                "{txs} transactions, receipt {tx_index}, type {ty}"
            );
        }
    }
}

#[test]
fn a_changed_tx_index_is_refused() {
    for (txs, tx_index) in [(40, 17), (300, 128)] {
        let w = block_witness(&deposit_receipt(7), txs, tx_index, 1);
        assert_eq!(w.verify(), Ok(identity(bridge(), 7)));
        // Its neighbours, transactions elsewhere in the trie, and ones the
        // block does not hold.
        let at = w.tx_index;
        for other in [at - 1, at + 1, 0, 1, 127, 128, 255, 256, 299, 300, u16::MAX] {
            if other != at {
                let changed = DepositWitness {
                    tx_index: other,
                    ..w.clone()
                };
                assert!(changed.verify().is_err(), "{at} as {other}");
            }
        }
    }
}

#[test]
fn a_changed_header_is_refused() {
    let w = synthetic_witness();
    every_changed_header_byte_is_refused(&w);
    let other_hash = DepositWitness {
        block_hash: keccak256(w.block_hash),
        ..w.clone()
    };
    assert!(other_hash.verify().is_err());

    // Headers that hash to their blockHash: the proof holds against the
    // receiptsRoot, field 6, and against no other root of the header.
    let (state, transactions) = (keccak256("state"), keccak256("transactions"));
    let (receipts, other) = (keccak256(&w.receipt_proof[0]), keccak256("other"));
    for (roots, verifies) in [
        ((state, transactions, receipts), true),
        ((state, transactions, other), false),
        ((receipts, transactions, other), false),
        ((state, receipts, other), false),
    ] {
        let header = synthetic_header(roots.0, roots.1, roots.2);
        let changed = DepositWitness {
            block_hash: keccak256(&header),
            header: header.into(),
            ..w.clone()
        };
        assert_eq!(changed.verify().is_ok(), verifies, "{roots:?}");
    }
}

#[test]
fn a_changed_node_is_refused() {
    every_changed_node_byte_is_refused(&synthetic_witness());
}

#[test]
fn a_log_index_of_another_event_is_refused() {
    // A transfer, the deposit, and another event of the bridge itself.
    let other = RpcLog {
        address: bridge(),
        topics: vec![keccak256("Other(uint256)"), word(7)],
        data: word(1).to_vec().into(),
    };
    let logs = vec![transfer_log(), deposit_log(bridge(), 7), other];
    let w = block_witness(&receipt(2, 1, 50_000, logs).trie_value(), 40, 17, 1);
    assert_eq!(w.verify(), Ok(identity(bridge(), 7)));
    for log_index in [0, 2] {
        let changed = DepositWitness {
            log_index,
            ..w.clone()
        };
        assert!(changed.verify().is_err(), "log {log_index}");
    }
}

#[test]
fn a_log_index_past_the_end_is_refused() {
    let w = synthetic_witness();
    assert!(w.verify().is_ok());
    for log_index in [2, 3, u16::MAX] {
        let changed = DepositWitness {
            log_index,
            ..w.clone()
        };
        assert!(changed.verify().is_err(), "log {log_index}");
    }
    let no_logs = receipt(2, 1, 50_000, vec![]).trie_value();
    assert!(block_witness(&no_logs, 40, 17, 0).verify().is_err());
}

#[test]
fn two_deposits_in_one_receipt_verify_separately() {
    let logs = vec![
        deposit_log(bridge(), 5),
        transfer_log(),
        deposit_log(bridge(), 6),
    ];
    let first = block_witness(&receipt(2, 1, 90_000, logs).trie_value(), 40, 17, 0);
    let second = DepositWitness {
        log_index: 2,
        ..first.clone()
    };
    assert_eq!(first.verify(), Ok(identity(bridge(), 5)));
    assert_eq!(second.verify(), Ok(identity(bridge(), 6)));
    assert_ne!(
        first.verify().unwrap().deposit_id,
        second.verify().unwrap().deposit_id
    );
}

#[test]
fn a_failed_receipt_is_refused() {
    let logs = vec![transfer_log(), deposit_log(bridge(), 7)];
    for ty in [0, 2] {
        let succeeded = receipt(ty, 1, 50_000, logs.clone()).trie_value();
        assert!(block_witness(&succeeded, 40, 17, 1).verify().is_ok());
        let failed = receipt(ty, 0, 50_000, logs.clone()).trie_value();
        assert!(
            block_witness(&failed, 40, 17, 1).verify().is_err(),
            "type {ty}"
        );
    }
    // A state root where the status is now (receipts before Byzantium), the
    // status byte as a one-byte string, and statuses other than 1.
    let logs: Vec<Vec<u8>> = logs.iter().map(|l| rlp_list(&raw_log(l))).collect();
    assert!(block_witness(&raw_receipt(&[0x01], &logs), 40, 17, 1)
        .verify()
        .is_ok());
    for status in [
        alloy::rlp::encode(keccak256("state")),
        vec![0x81, 0x01],
        vec![0x80],
        vec![0x02],
    ] {
        let w = block_witness(&raw_receipt(&status, &logs), 40, 17, 1);
        assert!(w.verify().is_err(), "{status:02x?}");
    }
}

#[test]
fn a_deposit_the_bridge_cannot_mint_is_refused() {
    let with_word = |i: usize, value: B256| {
        let mut log = deposit_log(bridge(), 7);
        let mut data = log.data.to_vec();
        data[32 * i..32 * (i + 1)].copy_from_slice(value.as_slice());
        log.data = data.into();
        log
    };
    let verify = |log: RpcLog| {
        let value = receipt(2, 1, 50_000, vec![transfer_log(), log]).trie_value();
        block_witness(&value, 40, 17, 1).verify()
    };
    assert_eq!(
        verify(with_word(0, word(u64::MAX))),
        Ok(identity(bridge(), 7))
    );
    // An amount over the bridge's uint64, no amount, no recipient, no emitter,
    // no token.
    let over = B256::left_padding_from(&[1, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(verify(with_word(0, over)).is_err());
    assert!(verify(with_word(0, B256::ZERO)).is_err());
    assert!(verify(with_word(1, B256::ZERO)).is_err());
    assert!(verify(with_word(3, B256::ZERO)).is_err());
    assert!(verify(deposit_log(Address::ZERO, 7)).is_err());
}

#[test]
fn a_log_of_another_shape_is_refused() {
    let deposit = deposit_log(bridge(), 7);
    let verify = |log: Vec<u8>| {
        let logs = [rlp_list(&raw_log(&transfer_log())), log];
        block_witness(&raw_receipt(&[0x01], &logs), 40, 17, 1).verify()
    };
    assert_eq!(
        verify(rlp_list(&raw_log(&deposit))),
        Ok(identity(bridge(), 7))
    );

    let mut legacy = deposit.clone();
    legacy.topics[0] = keccak256("Deposit(uint256,address,uint256,bytes32,uint256)");
    legacy.data = legacy.data[..96].to_vec().into();
    let mut short = deposit.clone();
    short.data = deposit.data[..96].to_vec().into();
    let mut long = deposit.clone();
    long.data = [deposit.data.to_vec(), vec![0; 32]].concat().into();
    let mut more_topics = deposit.clone();
    more_topics.topics.push(word(1));
    let mut fewer_topics = deposit.clone();
    fewer_topics.topics.pop();
    for log in [legacy, short, long, more_topics, fewer_topics] {
        assert!(verify(rlp_list(&raw_log(&log))).is_err(), "{log:?}");
    }

    // The deposit's fields and a fourth item after them; its data as a list;
    // a topic of 31 bytes.
    let [address, topics, data] = raw_log(&deposit);
    let short_topic = rlp_list(&[
        alloy::rlp::encode(DEPOSIT_TOPIC0),
        alloy::rlp::encode(word(7)),
        alloy::rlp::encode(&word(0xab)[1..]),
    ]);
    for log in [
        rlp_list(&[
            address.clone(),
            topics.clone(),
            data.clone(),
            alloy::rlp::encode(1u64),
        ]),
        rlp_list(&[
            address.clone(),
            topics.clone(),
            rlp_list(std::slice::from_ref(&data)),
        ]),
        rlp_list(&[address, short_topic, data]),
    ] {
        assert!(verify(log.clone()).is_err(), "{log:02x?}");
    }
}

#[test]
fn a_node_no_receipt_trie_holds_is_refused() {
    let w = synthetic_witness();
    // The root branch; the deposit's path, rlp(17) = 0x11, goes through its
    // child 1.
    let root = rlp_items(&w.receipt_proof[0]);
    assert_eq!(root.len(), 17);
    let with_root = |items: &[Vec<u8>]| with_node(&w, 0, rlp_list(items));
    let with_child = |at: usize, item: Vec<u8>| {
        let mut items = root.clone();
        items[at] = item;
        with_root(&items)
    };
    // A node under 32 bytes, held inline: refused on the path, as the bridge
    // refuses it, and stepped over beside it.
    let inline = rlp_list(&[vec![0x31], alloy::rlp::encode([0x80u8; 20])]);
    assert!(inline.len() < 32);
    assert!(with_child(1, inline.clone()).verify().is_err());
    assert_eq!(with_child(0, inline).verify(), Ok(identity(bridge(), 7)));
    // A value in the branch; a child neither empty, a reference nor a node;
    // a branch of 16 items and one of 18.
    assert!(with_child(16, alloy::rlp::encode(&b"value"[..]))
        .verify()
        .is_err());
    assert!(with_child(0, alloy::rlp::encode([7u8; 31]))
        .verify()
        .is_err());
    assert!(with_root(&root[..16]).verify().is_err());
    let mut eighteen = root.clone();
    eighteen.push(vec![0x80]);
    assert!(with_root(&eighteen).verify().is_err());
    // A byte past the end of the node's list.
    let trailing = [w.receipt_proof[0].to_vec(), vec![0x80]].concat();
    assert!(with_node(&w, 0, trailing).verify().is_err());

    // A trie of one transaction is one leaf, its path the whole key [8, 0];
    // a leaf of the path [8] ends before the key does.
    let single = block_witness(&deposit_receipt(7), 1, 0, 1);
    let leaf = rlp_items(&single.receipt_proof[0]);
    assert_eq!(leaf[0], vec![0x82, 0x20, 0x80]);
    let short = with_node(&single, 0, rlp_list(&[vec![0x38], leaf[1].clone()]));
    assert!(short.verify().is_err());

    // An extension of no nibbles above the root branch.
    let above = rlp_list(&[
        vec![0x00],
        alloy::rlp::encode(keccak256(&w.receipt_proof[0])),
    ]);
    let mut longer = w.clone();
    longer.receipt_proof.insert(0, w.receipt_proof[0].clone());
    assert!(with_node(&longer, 0, above).verify().is_err());

    // The leaf, its path empty after the two branches (0x20): paths with a
    // flag hex-prefix does not write, or an even path with a stray nibble.
    let last = w.receipt_proof.len() - 1;
    let leaf = rlp_items(&w.receipt_proof[last]);
    assert_eq!(leaf[0], vec![0x20]);
    for path in [vec![0x40], vec![0x21], vec![0x80]] {
        let changed = with_node(&w, last, rlp_list(&[path.clone(), leaf[1].clone()]));
        assert!(changed.verify().is_err(), "{path:02x?}");
    }
}

/// The witness with no proof nodes.
fn empty_proof() -> DepositWitness {
    DepositWitness {
        receipt_proof: vec![],
        ..synthetic_witness()
    }
}

/// The leaf cut ten bytes short, the references above it rebuilt.
fn truncated_last_node() -> DepositWitness {
    let w = synthetic_witness();
    let last = w.receipt_proof.len() - 1;
    let node = &w.receipt_proof[last];
    with_node(&w, last, node[..node.len() - 10].to_vec())
}

/// A header of one byte, the start of a long list, and its hash.
fn one_byte_header() -> DepositWitness {
    let header = vec![0xf9];
    DepositWitness {
        block_hash: keccak256(&header),
        header: header.into(),
        ..synthetic_witness()
    }
}

/// The root branch cut inside its second child, a reference, with the
/// list's header made to fit the cut: the list is whole, the reference in it
/// is not.
fn node_cut_inside_an_item() -> DepositWitness {
    let w = synthetic_witness();
    let items = rlp_items(&w.receipt_proof[0]);
    assert_eq!(items[1].len(), 33);
    let mut payload = items.concat();
    payload.truncate(items[0].len() + 10);
    let mut node = Vec::new();
    alloy::rlp::Header {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut node);
    node.extend(payload);
    with_node(&w, 0, node)
}

#[test]
fn a_malformed_witness_is_an_error_not_a_panic() {
    for w in [
        empty_proof(),
        truncated_last_node(),
        one_byte_header(),
        node_cut_inside_an_item(),
    ] {
        assert_eq!(keccak256(&w.header), w.block_hash);
        assert!(w.verify().is_err(), "{w:?}");
    }
    // An empty header, one that is not a list, an empty list, the first five
    // fields only; the proof without its leaf and with its leaf twice.
    let w = synthetic_witness();
    for header in [
        vec![],
        vec![0x01],
        vec![0xc0],
        rlp_list(&rlp_items(&w.header)[..5]),
    ] {
        let changed = DepositWitness {
            block_hash: keccak256(&header),
            header: header.clone().into(),
            ..w.clone()
        };
        assert!(changed.verify().is_err(), "{header:02x?}");
    }
    let mut short = w.clone();
    short.receipt_proof.pop();
    assert!(short.verify().is_err());
    let mut long = w.clone();
    long.receipt_proof.push(w.receipt_proof[2].clone());
    assert!(long.verify().is_err());
    // A receipt with a byte past its end, and a receipt cut inside its logs.
    let receipt = deposit_receipt(7);
    let trailing = [receipt.clone(), vec![0x00]].concat();
    assert!(block_witness(&trailing, 40, 17, 1).verify().is_err());
    let cut = &receipt[..receipt.len() - 40];
    assert!(block_witness(cut, 40, 17, 1).verify().is_err());
}

#[test]
fn no_change_to_a_witness_makes_it_panic() {
    // Each byte of the header and of each node set to two of the bytes that
    // start an RLP item of another kind or a length (zero, the empty string
    // and list, a length of one byte and of eight), in turn, and each node cut
    // at every length, with every hash rebuilt so that the check reads the
    // change.
    let w = synthetic_witness();
    let kinds = [0x00, 0x80, 0xb8, 0xbf, 0xc0, 0xf8, 0xff];
    let two = |i: usize| [kinds[i % kinds.len()], kinds[(i + 3) % kinds.len()]];
    for i in 0..w.header.len() {
        for b in two(i) {
            let mut header = w.header.to_vec();
            header[i] = b;
            let changed = DepositWitness {
                block_hash: keccak256(&header),
                header: header.into(),
                ..w.clone()
            };
            let _ = changed.verify();
        }
    }
    for (n, node) in w.receipt_proof.iter().enumerate() {
        for i in 0..node.len() {
            for b in two(i).into_iter().filter(|b| *b != node[i]) {
                let mut changed = node.to_vec();
                changed[i] = b;
                let _ = with_node(&w, n, changed).verify();
            }
        }
        for len in 0..node.len() {
            let cut = with_node(&w, n, node[..len].to_vec());
            assert!(cut.verify().is_err(), "node {n} cut to {len} bytes");
        }
    }
}

#[test]
fn the_witness_names_the_deposit_it_proves() {
    let mut receipts: Vec<RpcReceipt> = serde_json::from_str(RECEIPTS).unwrap();
    receipts.sort_by_key(|r| r.transaction_index);
    let vector: serde_json::Value = serde_json::from_str(VECTOR).unwrap();
    let fd = &vector["finalizeDeposit"];
    let tx_index = fd["txIndex"].as_u64().unwrap() as usize;
    let log_index = fd["logIndex"].as_u64().unwrap() as u16;
    let values: Vec<Vec<u8>> = receipts.iter().map(RpcReceipt::trie_value).collect();
    let mut w = witness(0, 0, 0, log_index);
    w.receipt_proof = receipt_proof(&values, tx_index).1;
    let log = &receipts[tx_index].logs[usize::from(log_index)];
    assert_eq!(w.deposit_log(), Some((log.address, log.topics[1])));
    w.log_index = 1000;
    assert_eq!(w.deposit_log(), None);
    w.receipt_proof = vec![];
    assert_eq!(w.deposit_log(), None);
}
