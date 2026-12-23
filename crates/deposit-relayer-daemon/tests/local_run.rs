//! The local runs of the wallet path, through the relayer's own `tvm_client`:
//! `finalizeDeposit` as the wallet's internal message on a bridge built from
//! the compiled `eccBridge.tvc`, and the wallet's signed call on a
//! `UpdateCustodianMultisigWallet_v2` built from its compiled `.tvc`. Both
//! accounts are prepared by running their constructors and the owner's signed
//! calls locally; the witness is a synthetic block. Nothing here touches a
//! network.

use std::sync::Arc;

use acki_nacki_interface::{ExtendedAddress, MockAckiNacki};
use alloy::primitives::{keccak256, Address, Bloom, B256, U64};
use deposit_receipt::{receipt_proof, RpcLog, RpcReceipt, DEPOSIT_TOPIC0};
use deposit_relayer_daemon::{
    bridge_abi,
    wallet::{
        sdk::{
            finalize_body, internal_message, node_blockchain_config, run_locally, wallet_abi,
            Judge, SdkWalletIo, SdkWalletRead, WalletVersion,
        },
        Refusal,
    },
    DepositWitness, LocalRun, SignedSend, WalletIo,
};
use serde_json::{json, Value};
use tvm_block::{CurrencyCollection, Deserializable, MsgAddressInt, Serializable};
use tvm_client::{
    abi::{encode_message, Abi, CallSet, DeploySet, ParamsOfEncodeMessage, Signer},
    crypto::{generate_random_sign_keys, KeyPair},
    tvm::{run_executor, AccountForExecutor, ExecutionOptions, ParamsOfRunExecutor},
    ClientConfig, ClientContext,
};

const BRIDGE_TVC: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../contracts/an/0.80.1_compiled/exchange/eccBridge.tvc"
));
const WALLET_TVC: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/UpdateCustodianMultisigWallet_v2.tvc"
));

/// The bridge's account id on Acki Nacki, one of the node's special accounts.
const BRIDGE_ACCOUNT: &str = "1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a";
const CHAIN_ID: u64 = 421_614;
const EVM_BRIDGE: Address = Address::repeat_byte(0x42);
const EVM_TOKEN: Address = Address::repeat_byte(0x55);
const AMOUNT: u64 = 1_000_000;
/// The bridge's balance: above its `MIN_BALANCE`, so it does not mint.
const BRIDGE_BALANCE: u64 = 1_000_000_000_000;

fn ctx() -> Arc<ClientContext> {
    Arc::new(ClientContext::new(ClientConfig::default()).unwrap())
}

fn word(v: u64) -> B256 {
    B256::left_padding_from(&v.to_be_bytes())
}

fn deposit_log(deposit_id: u64) -> RpcLog {
    RpcLog {
        address: EVM_BRIDGE,
        topics: vec![DEPOSIT_TOPIC0, word(deposit_id), word(0xab)],
        data: [
            word(AMOUNT),
            word(0x77),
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

/// A deposit at transaction 17 of a block of 40, after `transfers` token
/// transfers in its receipt: the proof is three nodes.
fn witness(deposit_id: u64, transfers: usize) -> DepositWitness {
    let mut logs = vec![transfer_log(); transfers];
    logs.push(deposit_log(deposit_id));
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
    let header = alloy::rlp::encode(&alloy::consensus::Header {
        number: 9_000_000,
        receipts_root: root,
        ..Default::default()
    });
    DepositWitness {
        chain_id: CHAIN_ID,
        block_number: 9_000_000,
        block_hash: keccak256(&header),
        header: header.into(),
        tx_index: 17,
        receipt_proof,
        log_index: u16::try_from(transfers).unwrap(),
    }
}

fn options() -> Option<ExecutionOptions> {
    Some(ExecutionOptions {
        blockchain_config: Some(node_blockchain_config().unwrap()),
        ..Default::default()
    })
}

/// Deploys `tvc` with its constructor on an emulated uninitialised account.
async fn deploy(tvc: &[u8], abi: &Abi, input: Value, keys: &KeyPair) -> (String, String) {
    let ctx = ctx();
    let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
        abi: abi.clone(),
        deploy_set: Some(DeploySet {
            tvc: Some(tvm_types::base64_encode(tvc)),
            initial_data: Some(json!({ "_pubkey": format!("0x{}", keys.public) })),
            ..Default::default()
        }),
        call_set: CallSet::some_with_function_and_input("constructor", input),
        signer: Signer::Keys {
            keys: keys.clone(),
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let deployed = run_executor(ctx, ParamsOfRunExecutor {
        message: encoded.message,
        account: AccountForExecutor::Uninit,
        execution_options: options(),
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    let id = encoded.address.split_once(':').unwrap().1.to_owned();
    (id, deployed.account)
}

/// `boc` moved to account `id` with `grams` of vmshell and `shell` of SHELL.
fn placed(boc: &str, id: &str, grams: u64, shell: u128) -> String {
    let mut account = tvm_block::Account::construct_from_base64(boc).unwrap();
    account.set_addr(format!("0:{id}").parse::<MsgAddressInt>().unwrap());
    let mut balance = CurrencyCollection::with_grams(grams);
    if shell > 0 {
        balance.set_other(2, shell).unwrap();
    }
    account.set_balance(balance);
    tvm_types::base64_encode(account.write_to_bytes().unwrap())
}

/// The owner's signed call of `function` on the account `id`; the updated
/// account.
async fn owner_call(
    boc: &str,
    abi: &Abi,
    id: &str,
    keys: &KeyPair,
    function: &str,
    input: Value,
) -> String {
    let ctx = ctx();
    let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
        abi: abi.clone(),
        address: Some(format!("0:{id}")),
        call_set: CallSet::some_with_function_and_input(function, input),
        signer: Signer::Keys {
            keys: keys.clone(),
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let run = run_executor(ctx, ParamsOfRunExecutor {
        message: encoded.message,
        account: AccountForExecutor::Account {
            boc: boc.to_owned(),
            unlimited_balance: Some(false),
        },
        execution_options: options(),
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .unwrap_or_else(|e| panic!("{function}: {e}"));
    run.account
}

/// The bridge, deployed from the compiled code at its account, trusting
/// [`EVM_BRIDGE`] on [`CHAIN_ID`], taking [`EVM_TOKEN`] as USDC there and with
/// the block of `accepted` admitted.
async fn bridge(accepted: &DepositWitness) -> String {
    let owner = generate_random_sign_keys(ctx()).unwrap();
    let abi = bridge_abi();
    let (_, boc) = deploy(
        BRIDGE_TVC,
        &abi,
        json!({
            "pubkey": format!("0x{}", owner.public),
            "usdcWallet": format!("0:{}", "00".repeat(32)),
        }),
        &owner,
    )
    .await;
    let mut boc = placed(&boc, BRIDGE_ACCOUNT, BRIDGE_BALANCE, 0);
    let uint = |b: &[u8]| format!("0x{}", hex::encode(B256::left_padding_from(b)));
    for (function, input) in [
        (
            "setTrustedL1Bridge",
            json!({ "chainId": CHAIN_ID.to_string(), "l1Bridge": uint(EVM_BRIDGE.as_slice()),
                    "allowed": true }),
        ),
        (
            "setBridgeToken",
            json!({ "chainId": CHAIN_ID.to_string(), "evmToken": uint(EVM_TOKEN.as_slice()),
                    "tokenId": 3, "maxTvl": "10000000000", "dailyLimit": "10000000000",
                    "depositsEnabled": true }),
        ),
        (
            "setAcceptedBlockHash",
            json!({ "chainId": CHAIN_ID.to_string(), "blockHash": accepted.block_hash.to_string(),
                    "accepted": true }),
        ),
    ] {
        boc = owner_call(&boc, &abi, BRIDGE_ACCOUNT, &owner, function, input).await;
    }
    boc
}

fn address(id: &str) -> ExtendedAddress {
    ExtendedAddress::parse(&format!("{id}::{id}")).unwrap()
}

/// `finalizeDeposit` for `w` as the wallet's internal message, with the
/// value the witness says a wallet attaches, run on `bridge`.
async fn run_on_bridge(bridge: &str, w: &DepositWitness) -> LocalRun {
    let ctx = ctx();
    let body = finalize_body(&ctx, &bridge_abi(), w).await.unwrap();
    let message = internal_message(
        &address(&"ab".repeat(32)),
        &address(BRIDGE_ACCOUNT),
        w.wallet_value(),
        &body,
    )
    .unwrap();
    run_locally(&ctx, bridge, &message, Judge::ComputePhase)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_valid_internal_finalize_runs_to_the_end_in_the_relayers_own_sdk() {
    let w = witness(8, 250);
    assert!(w.needs_wallet(), "{}", w.estimated_gas());
    let bridge = bridge(&w).await;
    assert_eq!(run_on_bridge(&bridge, &w).await, LocalRun {
        ok: true,
        exit_code: Some(0),
        refusal: None,
    });
}

/// A bridge that runs nothing, its code gone or the account frozen, refuses
/// the internal message, its compute phase skipped or, for an active account
/// without code, ended by the executor with -13: the run names the account's
/// state, so the deposit waits for the owner instead of failing.
#[tokio::test]
async fn a_bridge_without_code_or_frozen_names_its_state_in_the_local_run() {
    let w = witness(8, 250);
    let active = bridge(&w).await;
    let changed = |change: fn(&mut tvm_block::Account)| {
        let mut account = tvm_block::Account::construct_from_base64(&active).unwrap();
        change(&mut account);
        tvm_types::base64_encode(account.write_to_bytes().unwrap())
    };
    for (boc, state) in [
        (changed(|a| a.uninit_account()), "has no code or is frozen"),
        (
            changed(|a| a.try_freeze().unwrap()),
            "has no code or is frozen",
        ),
        (
            changed(|a| a.state_init_mut().unwrap().code = None),
            "has no code",
        ),
    ] {
        let run = run_on_bridge(&boc, &w).await;
        assert!(!run.ok, "{state}: {run:?}");
        assert_eq!(
            run.refusal,
            Some(Refusal::AccountState(state)),
            "{state}: {run:?}"
        );
    }
}

/// The smallest log there is: an address, no topics, no data.
fn empty_log() -> RpcLog {
    RpcLog {
        address: Address::repeat_byte(0x7a),
        topics: vec![],
        data: Default::default(),
    }
}

/// A check of more than a million gas, the most the config built into
/// `tvm_client` allows a transaction, runs to the end under the node's.
#[tokio::test]
async fn a_check_over_a_million_gas_runs_under_the_nodes_limits() {
    let mut logs = vec![empty_log(); 1_500];
    logs.push(deposit_log(9));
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
    let header = alloy::rlp::encode(&alloy::consensus::Header {
        number: 9_000_001,
        receipts_root: root,
        ..Default::default()
    });
    let w = DepositWitness {
        chain_id: CHAIN_ID,
        block_number: 9_000_001,
        block_hash: keccak256(&header),
        header: header.into(),
        tx_index: 17,
        receipt_proof,
        log_index: 1_500,
    };
    assert!(
        w.needs_wallet() && w.estimated_gas() > 1_000_000,
        "{}",
        w.estimated_gas()
    );
    let bridge = bridge(&w).await;
    assert_eq!(run_on_bridge(&bridge, &w).await, LocalRun {
        ok: true,
        exit_code: Some(0),
        refusal: None,
    });
}

/// The bridge's run is not given unlimited gas: a quarter of the value buys
/// too little for the check, and the run ends out of gas before the bridge
/// accepts, which reads as a run its value could not pay for.
#[tokio::test]
async fn the_bridges_run_has_only_the_gas_its_value_buys() {
    let w = witness(8, 250);
    let bridge = bridge(&w).await;
    let ctx = ctx();
    let body = finalize_body(&ctx, &bridge_abi(), &w).await.unwrap();
    let message = internal_message(
        &address(&"ab".repeat(32)),
        &address(BRIDGE_ACCOUNT),
        w.wallet_value() / 4,
        &body,
    )
    .unwrap();
    assert_eq!(
        run_locally(&ctx, &bridge, &message, Judge::ComputePhase)
            .await
            .unwrap(),
        LocalRun {
            ok: false,
            exit_code: Some(-14),
            refusal: Some(Refusal::NoFunds),
        }
    );
}

#[tokio::test]
async fn a_tampered_witness_gives_the_bridges_refusal_code() {
    let w = witness(8, 250);
    let bridge = bridge(&w).await;
    let mut tampered = w.clone();
    let leaf = tampered.receipt_proof.last_mut().unwrap();
    let mut bytes = leaf.to_vec();
    let at = bytes.len() - 1;
    bytes[at] ^= 1;
    *leaf = bytes.into();
    assert_eq!(run_on_bridge(&bridge, &tampered).await, LocalRun {
        ok: false,
        exit_code: Some(302),
        refusal: None,
    });
}

/// A wallet of one custodian, `keys`, with `grams` of vmshell, `shell` of
/// SHELL and its auto top-up set to `min_balance` / `target_balance`.
async fn wallet(keys: &KeyPair, grams: u64, shell: u128, min_balance: u64, target: u64) -> String {
    let (id, boc) = deploy(
        WALLET_TVC,
        &wallet_abi(),
        json!({
            "owners_pubkey": [format!("0x{}", keys.public)],
            "owners_address": [],
            "reqConfirms": 1,
            "reqConfirmsData": 1,
            "value": 0,
            "minBalance": min_balance.to_string(),
            "targetBalance": target.to_string(),
        }),
        keys,
    )
    .await;
    placed(&boc, &id, grams, shell)
}

/// The wallet's `sendTransaction` of `finalizeDeposit` to the bridge, as the
/// relayer signs it, for the wallet whose state is `wallet_boc`.
async fn signed_send(wallet_boc: &str, keys: &KeyPair, w: &DepositWitness) -> SignedSend {
    let account = tvm_block::Account::construct_from_base64(wallet_boc).unwrap();
    let id = account.get_addr().unwrap().address().as_hex_string();
    let client = Arc::new(MockAckiNacki::new());
    client.set_getter(
        &address(BRIDGE_ACCOUNT).to_string(),
        "getVersion",
        json!({}),
        json!({
            "value0": deposit_relayer_daemon::voucher::BRIDGE_STORAGE_VERSION,
            "value1": "eccBridge"
        }),
    );
    let read = SdkWalletRead::new(client, ctx(), address(BRIDGE_ACCOUNT), bridge_abi()).unwrap();
    SdkWalletIo::new(read, address(&id), keys.clone())
        .unwrap()
        .with_version(WalletVersion::V2)
        .sign(w, w.wallet_value())
        .await
        .unwrap()
}

/// The forwarding fee of the big message and the wallet's own gas are paid
/// on top of the value: its action phase runs out of funds (result code 37),
/// a wallet too short for the send.
#[tokio::test]
async fn a_wallet_with_exactly_the_value_and_no_top_up_fails_its_dry_run() {
    let keys = generate_random_sign_keys(ctx()).unwrap();
    let w = witness(8, 250);
    let value = w.wallet_value();
    let boc = wallet(&keys, value, 0, 0, 0).await;
    let message = signed_send(&boc, &keys, &w).await;
    assert_eq!(message.value, value);
    let run = run_locally(&ctx(), &boc, &message.boc_base64, Judge::Transaction)
        .await
        .unwrap();
    assert_eq!(run, LocalRun {
        ok: false,
        exit_code: Some(37),
        refusal: Some(Refusal::NoFunds),
    });
    // A reserve of SHELL alone does not help while the top-up is off.
    let boc = wallet(&keys, value, u128::from(value) * 4, 0, 0).await;
    let message = signed_send(&boc, &keys, &w).await;
    let run = run_locally(&ctx(), &boc, &message.boc_base64, Judge::Transaction)
        .await
        .unwrap();
    assert!(!run.ok, "{run:?}");
    assert_eq!(run.refusal, Some(Refusal::NoFunds), "{run:?}");
}

#[tokio::test]
async fn the_same_balance_with_enough_top_up_passes() {
    let keys = generate_random_sign_keys(ctx()).unwrap();
    let w = witness(8, 250);
    let value = w.wallet_value();
    let boc = wallet(&keys, value, u128::from(value) * 4, value * 2, value * 3).await;
    let message = signed_send(&boc, &keys, &w).await;
    let run = run_locally(&ctx(), &boc, &message.boc_base64, Judge::Transaction)
        .await
        .unwrap();
    assert_eq!(run, LocalRun {
        ok: true,
        exit_code: Some(0),
        refusal: None,
    });
}
