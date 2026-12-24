//! A real `UpdateCustodianMultisigWallet` account, built offline, so a
//! test can put one on the wire.
//!
//! `preflight::run` does not read fields off a JSON blob it could be
//! handed: it parses an account BOC with `tvm_block::Account`, checks
//! `status()` and `get_code_hash()`, reads ECC[3] out of the balance
//! collection, and then RUNS `getCustodians` on the account's own code
//! through the TVM. A hand-written fixture cannot satisfy the last of
//! those, and that check is the one that decides whether `--from-keys`
//! matches the on-chain owner.
//!
//! So the fixture is a genuine deploy, executed locally: encode the
//! constructor message the repo's own `deploy_msig_and_mint.py` sends,
//! run it against an emulated uninitialised account, and take the
//! resulting account state. No node is involved — `encode_message` and
//! `run_executor` are in-process — which is what makes this usable from
//! a unit test.
//!
//! The ECC[3] balance is added afterwards. On chain it arrives from the
//! giver's `sendCurrencyWithFlag`; here it is added to the account's
//! currency collection directly, because what the CLI reads is the
//! balance, not how it got there.
#![cfg(test)]

use std::sync::Arc;

use serde_json::json;
use tvm_block::{Account, CurrencyCollection, Deserializable, Serializable};
use tvm_client::{
    abi::{encode_message, Abi, CallSet, DeploySet, ParamsOfEncodeMessage, Signer},
    crypto::KeyPair,
    tvm::{run_executor, AccountForExecutor, ParamsOfRunExecutor},
    ClientConfig, ClientContext,
};

use crate::test_keys::{PAIR_PUBLIC, PAIR_SECRET};

/// The contract this CLI signs for, kept beside its ABI for the same
/// reason that copy is kept: the deploy artifact and the interface the
/// CLI encodes against have to move together.
const MULTISIG_TVC: &[u8] = include_bytes!("../abi/UpdateCustodianMultisigWallet.tvc");

/// The multisig ABI the fake chain encodes and executes against —
/// the shipped one, so a fixture cannot drift from production.
const MULTISIG_ABI_JSON: &str = include_str!("../abi/UpdateCustodianMultisigWallet.abi.json");

/// A deployed single-custodian multisig owned by [`PAIR_PUBLIC`], with
/// `ecc3` in ECC[3].
///
/// Returns `(account_id_hex, account_boc_base64)`. The id is what a
/// `--from` of the form `dapp_id::account_id` carries in both halves —
/// the repo's deploy script sets the dapp id equal to the account id
/// (`msig.py`), and the CLI's own address parsing accepts that.
pub(crate) async fn deployed_multisig(ecc3: u128) -> (String, String) {
    deployed_multisig_for_token(ecc3, 3).await
}

/// Deploy the production multisig with balance in the selected ECC currency.
async fn deployed_multisig_for_token(ecc3: u128, token_id: u32) -> (String, String) {
    // No endpoints: nothing here talks to a node, and giving it one
    // would let a mistake reach the network from a unit test.
    let ctx =
        Arc::new(ClientContext::new(ClientConfig::default()).expect("an offline client context"));
    let abi = Abi::Json(MULTISIG_ABI_JSON.to_string());

    // The same five constructor arguments `deploy_msig_and_mint.py`
    // sends, in the same shapes. `reqConfirms: 1` is what makes this a
    // single-custodian wallet, which is the only kind preflight accepts.
    let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
        abi: abi.clone(),
        deploy_set: Some(DeploySet {
            tvc: Some(tvm_types::base64_encode(MULTISIG_TVC)),
            // ABI 2.4: the initial public key is explicit rather than
            // taken from the signer.
            initial_data: Some(json!({ "_pubkey": format!("0x{PAIR_PUBLIC}") })),
            ..Default::default()
        }),
        call_set: Some(CallSet {
            function_name: "constructor".to_string(),
            input: Some(json!({
                "owners_pubkey": [format!("0x{PAIR_PUBLIC}")],
                "owners_address": [],
                "reqConfirms": 1,
                "reqConfirmsData": 1,
                "value": 100_000_000u64,
            })),
            ..Default::default()
        }),
        signer: Signer::Keys {
            keys: KeyPair {
                public: PAIR_PUBLIC.to_string(),
                secret: PAIR_SECRET.to_string(),
            },
        },
        ..Default::default()
    })
    .await
    .expect("the constructor message encodes offline");

    let deployed = run_executor(ctx, ParamsOfRunExecutor {
        message: encoded.message,
        // Emulates the uninitialised account the deploy message lands
        // on, with the balance the executor needs for gas.
        account: AccountForExecutor::Uninit,
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .expect("the deploy transaction executes against an uninit account");

    let mut account =
        Account::construct_from_base64(&deployed.account).expect("the executor returns an account");

    // ECC[3] is the withdrawable USDC. On chain the giver sends it; here
    // it is added to the collection the CLI reads.
    if ecc3 > 0 {
        let mut funds = CurrencyCollection::default();
        funds
            .set_other_ex(token_id, &ecc3.into())
            .expect("ECC[3] fits the collection");
        account
            .add_funds(&funds)
            .expect("adding ECC to a deployed account");
    }

    let boc = tvm_types::base64_encode(
        account
            .write_to_bytes()
            .expect("the account serialises back"),
    );
    let account_id = encoded
        .address
        .split_once(':')
        .expect("the encoder returns a `0:<hex>` address")
        .1
        .to_string();
    (account_id, boc)
}

/// The USDCBridge contract, as compiled for the bridge account. Its ABI is
/// the one the CLI ships (`abi/USDCBridge.abi.json`, kept identical to the
/// compiled one by CI).
pub(crate) const USDC_BRIDGE_TVC: &[u8] =
    include_bytes!("../../../contracts/an/0.80.1_compiled/exchange/eccBridge.tvc");

/// The EVM bridge [`deployed_usdc_bridge`] binds Sepolia withdrawals to, and
/// the `--bridge-address` of [`fake_world`].
pub(crate) const BOUND_EVM_BRIDGE: alloy::primitives::Address =
    alloy::primitives::Address::repeat_byte(1);

/// A deployed USDCBridge owned by [`PAIR_PUBLIC`], paused by its owner when
/// `paused`, with empty bridged inventory, binding Sepolia withdrawals to
/// [`BOUND_EVM_BRIDGE`].
pub(crate) async fn deployed_usdc_bridge(paused: bool) -> (String, String) {
    deployed_usdc_bridge_with(paused, 0, 0).await
}

/// [`deployed_usdc_bridge`], then the bridged minted/burned totals that
/// `getTotalBridged(3)` reads. `fake_world` seeds minted so orchestrator
/// dry-runs pass the 233 inventory check; the unit test that names 233
/// keeps minted at zero.
pub(crate) async fn deployed_usdc_bridge_with(
    paused: bool,
    bridged_minted: u128,
    bridged_burned: u128,
) -> (String, String) {
    let (account_id, boc) = deployed_bridge_artifact(
        USDC_BRIDGE_TVC,
        crate::burn::USDC_BRIDGE_ABI_JSON,
        paused,
        bridged_minted,
        bridged_burned,
    )
    .await;
    let ctx = Arc::new(ClientContext::new(ClientConfig::default()).unwrap());
    let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
        abi: Abi::Json(crate::burn::USDC_BRIDGE_ABI_JSON.to_string()),
        address: Some(format!("0:{account_id}")),
        call_set: Some(CallSet {
            function_name: "setBridgeToken".into(),
            input: Some(json!({"chainId": "11155111", "evmToken": "28656894849625547415758526131691823914822206725",
                "tokenId": 3, "maxTvl": "10000000000", "dailyLimit": "50000000",
                "depositsEnabled": true})),
            ..Default::default()
        }),
        signer: Signer::Keys {
            keys: KeyPair {
                public: PAIR_PUBLIC.into(),
                secret: PAIR_SECRET.into(),
            },
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let boc = run_executor(ctx, ParamsOfRunExecutor {
        message: encoded.message,
        account: AccountForExecutor::Account {
            boc,
            unlimited_balance: Some(true),
        },
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .unwrap()
    .account;
    (account_id, boc)
}

/// Deploy a bridge artifact with its own constructor schema, including legacy
/// fixtures.
pub(crate) async fn deployed_bridge_artifact(
    tvc: &[u8],
    abi_json: &str,
    paused: bool,
    bridged_minted: u128,
    bridged_burned: u128,
) -> (String, String) {
    let ctx =
        Arc::new(ClientContext::new(ClientConfig::default()).expect("an offline client context"));
    let abi = Abi::Json(abi_json.to_owned());
    let owner = || Signer::Keys {
        keys: KeyPair {
            public: PAIR_PUBLIC.to_string(),
            secret: PAIR_SECRET.to_string(),
        },
    };
    let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
        abi: abi.clone(),
        deploy_set: Some(DeploySet {
            tvc: Some(tvm_types::base64_encode(tvc)),
            initial_data: Some(json!({ "_pubkey": format!("0x{PAIR_PUBLIC}") })),
            ..Default::default()
        }),
        call_set: Some(CallSet {
            function_name: "constructor".to_string(),
            input: Some({
                let mut input = json!({"pubkey": format!("0x{PAIR_PUBLIC}")});
                let schema: serde_json::Value = serde_json::from_str(abi_json).unwrap();
                let constructor = schema["functions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|f| f["name"] == "constructor")
                    .unwrap();
                if constructor["inputs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|field| field["name"] == "usdcWallet")
                {
                    input["usdcWallet"] = json!(format!("0:{}", "00".repeat(32)));
                }
                input
            }),
            ..Default::default()
        }),
        signer: owner(),
        ..Default::default()
    })
    .await
    .expect("the bridge constructor encodes offline");
    let deployed = run_executor(ctx.clone(), ParamsOfRunExecutor {
        message: encoded.message,
        account: AccountForExecutor::Uninit,
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .expect("the bridge deploys against an uninit account");
    let mut boc = deployed.account;

    let bind = encode_message(ctx.clone(), ParamsOfEncodeMessage {
        abi: abi.clone(),
        address: Some(encoded.address.clone()),
        call_set: Some(CallSet {
            function_name: "setEvmBridge".to_string(),
            input: Some(json!({
                "dstChainId": "11155111",
                "evmBridge": BOUND_EVM_BRIDGE.to_string(),
            })),
            ..Default::default()
        }),
        signer: owner(),
        ..Default::default()
    })
    .await
    .expect("setEvmBridge encodes offline");
    boc = run_executor(ctx.clone(), ParamsOfRunExecutor {
        message: bind.message,
        account: AccountForExecutor::Account {
            boc,
            unlimited_balance: Some(true),
        },
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .expect("the owner's setEvmBridge executes")
    .account;

    if paused {
        let call = encode_message(ctx.clone(), ParamsOfEncodeMessage {
            abi: abi.clone(),
            address: Some(encoded.address.clone()),
            call_set: Some(CallSet {
                function_name: "setPaused".to_string(),
                input: Some(json!({ "paused": true })),
                ..Default::default()
            }),
            signer: owner(),
            ..Default::default()
        })
        .await
        .expect("setPaused encodes offline");
        boc = run_executor(ctx.clone(), ParamsOfRunExecutor {
            message: call.message,
            account: AccountForExecutor::Account {
                boc,
                unlimited_balance: Some(true),
            },
            return_updated_account: Some(true),
            ..Default::default()
        })
        .await
        .expect("the owner's setPaused executes")
        .account;
    }

    if bridged_minted > 0 || bridged_burned > 0 {
        boc = with_bridged_totals(&boc, bridged_minted, bridged_burned);
    }

    let account_id = encoded
        .address
        .split_once(':')
        .expect("the encoder returns a `0:<hex>` address")
        .1
        .to_string();
    (account_id, boc)
}

/// Write `_totalMintedBridgeByToken[3]` / `_totalBurnedBridgeByToken[3]` into
/// a deployed USDCBridge account so `getTotalBridged` answers those totals.
/// The contract has no owner setter for them; tests decode the storage
/// fields, replace those two maps, seed the USDC registry counter, and pack
/// the same layout back. Registration later preserves the seeded counter.
fn with_bridged_totals(boc: &str, minted: u128, burned: u128) -> String {
    let mut account = Account::construct_from_base64(boc).expect("the executor returns an account");
    let data = account.get_data().expect("a deployed bridge has data");
    let contract = tvm_abi::Contract::load(crate::burn::USDC_BRIDGE_ABI_JSON.as_bytes())
        .expect("the shipped ABI loads");
    let slice = tvm_types::SliceData::load_cell(data).expect("bridge data is a slice");
    let mut tokens = contract
        .decode_storage_fields(slice, false)
        .expect("USDCBridge data decodes against the shipped ABI");
    for token in &mut tokens {
        if token.name == "_totalMintedBridgeByToken" {
            token.value = u32_u128_map(minted);
        }
        if token.name == "_totalBurnedBridgeByToken" {
            token.value = u32_u128_map(burned);
        }
        if token.name == "_bridgeTokens" {
            let field = contract
                .fields()
                .iter()
                .find(|field| field.name == token.name)
                .expect("the registry field is in the shipped ABI");
            token.value = tvm_abi::token::Tokenizer::tokenize_parameter(
                &field.kind,
                &json!({"11155111": {"3": {
                    "evmToken": "0", "maxTvl": "0", "dailyLimit": "0",
                    "outstanding": minted.saturating_sub(burned).to_string(),
                    "depositsEnabled": false
                }}}),
                &token.name,
            )
            .expect("the initial USDC registry counter matches the shipped ABI");
        }
    }
    let builder = tvm_abi::TokenValue::pack_values_into_chain(
        &tokens,
        Vec::new(),
        &tvm_abi::contract::ABI_VERSION_2_4,
    )
    .expect("bridged totals pack");
    let new_data = builder.into_cell().expect("packed data is a cell");
    assert!(
        account.set_data(new_data),
        "set_data on an Active USDCBridge"
    );
    tvm_types::base64_encode(
        account
            .write_to_bytes()
            .expect("the account serialises back"),
    )
}

/// A lane for a currency the production bridge refuses to register: register
/// USDC through the owner method, move that entry to `token_id` in storage and
/// seed its bridged inventory. The CLI is token-agnostic; this keeps that
/// covered.
async fn bridge_with_token_lane(
    boc: &str,
    account_id: &str,
    token_id: u32,
    amount: u128,
) -> String {
    let ctx = Arc::new(ClientContext::new(ClientConfig::default()).unwrap());
    let abi = Abi::Json(crate::burn::USDC_BRIDGE_ABI_JSON.to_string());
    let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
        abi,
        address: Some(format!("0:{account_id}")),
        call_set: Some(CallSet {
            function_name: "setBridgeToken".into(),
            input: Some(
                json!({"chainId": "11155111", "evmToken": "28656894849625547415758526131691823914822206725", "tokenId": 3,
                "maxTvl": "10000000000", "dailyLimit": "50000000", "depositsEnabled": true}),
            ),
            ..Default::default()
        }),
        signer: Signer::Keys {
            keys: KeyPair {
                public: PAIR_PUBLIC.into(),
                secret: PAIR_SECRET.into(),
            },
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let result = run_executor(ctx, ParamsOfRunExecutor {
        message: encoded.message,
        account: AccountForExecutor::Account {
            boc: boc.to_owned(),
            unlimited_balance: Some(true),
        },
        return_updated_account: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut account = Account::construct_from_base64(&result.account).unwrap();
    let contract = tvm_abi::Contract::load(crate::burn::USDC_BRIDGE_ABI_JSON.as_bytes()).unwrap();
    let mut fields = contract
        .decode_storage_fields(
            tvm_types::SliceData::load_cell(account.get_data().unwrap()).unwrap(),
            false,
        )
        .unwrap();
    for field in &mut fields {
        if field.name == "_totalMintedBridgeByToken" {
            if let tvm_abi::TokenValue::Map(_, _, map) = &mut field.value {
                map.insert(
                    token_id.to_string(),
                    tvm_abi::TokenValue::Uint(tvm_abi::Uint::new(amount, 128)),
                );
            } else {
                panic!("minted totals must be a map");
            }
        }
        if field.name == "_bridgeTokens" {
            let tvm_abi::TokenValue::Map(_, _, chains) = &mut field.value else {
                panic!("chain map");
            };
            let tvm_abi::TokenValue::Map(_, _, tokens) = chains
                .iter_mut()
                .find(|(key, _)| {
                    key.parse::<alloy::primitives::U256>().ok()
                        == Some(alloy::primitives::U256::from(11_155_111u64))
                })
                .expect("registered chain")
                .1
            else {
                panic!("token map");
            };
            let mut entry = tokens.remove(&3u32.to_string()).expect("registered USDC");
            let tvm_abi::TokenValue::Tuple(config) = &mut entry else {
                panic!("token config");
            };
            for (name, value) in [
                ("maxTvl", amount * 10),
                ("dailyLimit", amount),
                ("outstanding", amount),
            ] {
                config.iter_mut().find(|f| f.name == name).unwrap().value =
                    tvm_abi::TokenValue::Uint(tvm_abi::Uint::new(value, 128));
            }
            tokens.insert(token_id.to_string(), entry);
        }
        if field.name == "_bridgeTokenIds" {
            let tvm_abi::TokenValue::Map(_, _, chains) = &mut field.value else {
                panic!("chain map");
            };
            let tvm_abi::TokenValue::Map(_, _, ids) = chains
                .iter_mut()
                .find(|(key, _)| {
                    key.parse::<alloy::primitives::U256>().ok()
                        == Some(alloy::primitives::U256::from(11_155_111u64))
                })
                .expect("registered chain")
                .1
            else {
                panic!("token id map");
            };
            for id in ids.values_mut() {
                *id = tvm_abi::TokenValue::Uint(tvm_abi::Uint::new(u128::from(token_id), 32));
            }
        }
    }
    let data = tvm_abi::TokenValue::pack_values_into_chain(
        &fields,
        Vec::new(),
        &tvm_abi::contract::ABI_VERSION_2_4,
    )
    .unwrap()
    .into_cell()
    .unwrap();
    assert!(account.set_data(data));
    tvm_types::base64_encode(account.write_to_bytes().unwrap())
}

/// A `mapping(uint32 => uint128)` with ECC[3] set to `value`, or empty when
/// `value` is 0.
fn u32_u128_map(value: u128) -> tvm_abi::TokenValue {
    let mut map = std::collections::BTreeMap::new();
    if value > 0 {
        map.insert(
            3u32.to_string(),
            tvm_abi::TokenValue::Uint(tvm_abi::Uint::new(value, 128)),
        );
    }
    tvm_abi::TokenValue::Map(
        tvm_abi::ParamType::Uint(32),
        tvm_abi::ParamType::Uint(128),
        map,
    )
}

/// What the fake node knows about the withdrawal under test.
pub(crate) struct NodeFixture {
    /// The `--from` multisig, as [`deployed_multisig`] returned it.
    pub account_id: String,
    pub account_boc: String,
    /// The USDCBridge account id the run is pointed at. Answered
    /// `Active`, with a dapp id equal to itself — the shape
    /// `deploy_msig_and_mint.py` produces.
    pub usdc_bridge_account_id: String,
    /// The USDCBridge's account BOC, as [`deployed_usdc_bridge`] returned it.
    /// `usdc_bridge_account_id` is that account's id.
    pub usdc_bridge_boc: String,
}

/// A running fake TVM node. Drop the handle and the listener dies with
/// the test.
pub(crate) struct FakeNode {
    /// Pass this as `--gql-endpoint`.
    pub url: String,
    /// Every request line the node served, in order. Tests assert on
    /// what the run actually asked for rather than on what it logged.
    pub seen: std::sync::Arc<tokio::sync::Mutex<Vec<String>>>,
    /// What the node objected to, if anything.
    ///
    /// The checks in [`answer`] are assertions, and they run inside a
    /// detached `tokio::spawn`: a panic there kills the TASK, not the
    /// test. The socket then closes, the SDK reports a network failure,
    /// and the run under test is refused with a sentence about the
    /// chain — which is exactly the "refusal about the fake, wearing the
    /// clothes of a refusal about the withdrawal" this node was hardened
    /// to stop producing. So the complaint is caught and kept, and
    /// [`FakeNode::complaint`] is what a test reads before believing its
    /// own refusal.
    complaint: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl FakeNode {
    /// Fail the test with what the node objected to, if it objected.
    ///
    /// Called after the run rather than during it, because the run's own
    /// refusal is usually the more interesting failure — unless the
    /// reason for it is that this node refused to answer.
    pub(crate) fn complaint(&self) {
        if let Some(what) = self
            .complaint
            .lock()
            .expect("the fake node's complaint")
            .take()
        {
            panic!(
                "the fake node refused to answer, so what the run reported is not the \
                 withdrawal's fault: {what}"
            );
        }
    }
}

/// Serve one withdrawal's worth of TVM node, on an ephemeral port.
///
/// A raw listener rather than a framework, like `preflight::tests::
/// mock_rpc`, and every request on a connection is served rather than
/// just the first: the SDK keeps the connection alive across endpoint
/// resolution, the account fetch and the send, and a handler that
/// answered once and returned closed the socket underneath it.
///
/// Requests are read to their `Content-Length` rather than to whatever
/// one `read` happened to return. That is not pedantry about a loopback
/// socket: a body split across two segments left the second half in the
/// buffer, and the fake then answered the wrong shape to the next
/// request on the same connection — a failure that would arrive as a
/// puzzling refusal in whichever test was unlucky.
///
/// The version is answered `0.54.0` on purpose: below 1.0.0 the SDK
/// takes the v2 REST form for `get_account`, which is one `GET` with the
/// address in the query string. The v3 form exists to carry a dapp id
/// the fixture does not need.
pub(crate) async fn fake_node(fixture: NodeFixture) -> FakeNode {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let complaint: std::sync::Arc<std::sync::Mutex<Option<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));

    let fixture = std::sync::Arc::new(fixture);
    let seen_bg = seen.clone();
    let complaint_bg = complaint.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let fixture = fixture.clone();
            let seen = seen_bg.clone();
            let complaint = complaint_bg.clone();
            tokio::spawn(async move {
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = vec![0u8; 65536];
                loop {
                    let head_end = loop {
                        if let Some(at) = end_of_headers(&buf) {
                            break at;
                        }
                        // An error is not an EOF, and `unwrap_or(0)`
                        // said it was: a socket that failed mid-request
                        // looked to this loop exactly like a client that
                        // had finished, and the test saw a clean close.
                        match sock.read(&mut chunk).await {
                            Ok(0) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            Err(e) => {
                                object(&complaint, format!("reading a request: {e}"));
                                return;
                            },
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let length = content_length(&head);
                    while buf.len() < head_end + length {
                        match sock.read(&mut chunk).await {
                            Ok(0) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            Err(e) => {
                                object(&complaint, format!("reading a body: {e}"));
                                return;
                            },
                        }
                    }
                    let body =
                        String::from_utf8_lossy(&buf[head_end..head_end + length]).to_string();
                    buf.drain(..head_end + length);

                    let line = head.lines().next().unwrap_or("").to_string();
                    seen.lock().await.push(line.clone());

                    // Caught, so an assertion in `answer` reaches the
                    // test as itself rather than as a closed socket.
                    let answered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        answer(&fixture, &line, &body)
                    }));
                    let payload = match answered {
                        Ok(json) => serde_json::to_string(&json).unwrap(),
                        Err(panic) => {
                            let what = panic
                                .downcast_ref::<String>()
                                .cloned()
                                .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_string()))
                                .unwrap_or_else(|| "a panic with no message".to_string());
                            object(&complaint, what.clone());
                            serde_json::json!({ "errors": [{ "message": what }] }).to_string()
                        },
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                         {}\r\nConnection: keep-alive\r\n\r\n{}",
                        payload.len(),
                        payload,
                    );
                    if sock.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });

    FakeNode {
        url: format!("{url}/graphql"),
        seen,
        complaint,
    }
}

/// Keep the FIRST objection. A closed connection produces more of them,
/// and the first one is the one that explains the rest.
fn object(complaint: &std::sync::Mutex<Option<String>>, what: String) {
    let mut slot = complaint.lock().expect("the fake node's complaint");
    if slot.is_none() {
        *slot = Some(what);
    }
}

/// Where the request head ends, body included from there on.
fn end_of_headers(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// `Content-Length`, or zero for the GETs that carry no body.
fn content_length(head: &str) -> usize {
    head.lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|l| l.split_once(':'))
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0)
}

/// The whole protocol, in one place.
///
/// Four shapes reach a node during stages 1-3, and they are worth naming
/// because none of them is guessed — each was read off the SDK or off
/// this crate:
///
/// * `GET /graphql?query={info…}` — endpoint resolution
///   (`tvm_client/src/net/endpoint.rs`, `QUERY_INFO`).
/// * `GET /v2/account?account_id=0:…` — `get_account` on tvm-sdk 3.0.6. The
///   pre-1.0.0 query used `address=` and is still accepted.
/// * `POST /graphql` — everything `bridge_gql_fetcher::GqlClient` asks, which
///   for preflight is the USDCBridge account's `info`.
/// * `POST /v2/messages` — `send_message` (`tvm_client/src/net/server_link.rs`,
///   an array of `ExtMessageV2`).
///
/// Anything else PANICS, naming what was asked. The previous default was
/// `{"data": null}`, which every caller in this crate turns into a named
/// refusal — so a test that reached an unimplemented shape would fail
/// with a refusal about the chain rather than about the fake, and one
/// that reached `wait_for_transaction` would poll a null answer until
/// its timeout. A shape this node has not been taught is a defect in the
/// test, and it should read like one.
fn answer(fixture: &NodeFixture, request_line: &str, body: &str) -> serde_json::Value {
    let is_get = request_line.starts_with("GET ");
    if is_get && request_line.contains("/graphql") {
        assert!(
            request_line.contains("version"),
            "the fake node answers `{{info{{version…}}}}` to a GET, and this is not it: \
             {request_line}",
        );
        // A version below 1.0.0 selects the v2 REST form for the account
        // fetch.
        return json!({
            "data": { "info": {
                "version": "0.54.0",
                "time": 1_700_000_000i64,
                "latency": 1i64,
                "rempEnabled": false,
            } }
        });
    }
    if is_get && request_line.contains("/v2/account") {
        // The ADDRESS is checked. Answering with the one account it has,
        // whatever it is asked for, is a fake that cannot tell a run
        // reading the right account from a run reading any other:
        // measured, with a `--from` pointing at an account the node had
        // never heard of and the suite green.
        let asked = request_line
            .split_once("account_id=")
            .or_else(|| request_line.split_once("address="))
            .map(|(_, rest)| rest)
            .and_then(|rest| rest.split([' ', '&']).next())
            .unwrap_or_default();
        let asked = asked
            .strip_prefix("0:")
            .or_else(|| asked.strip_prefix("0%3A"))
            .or_else(|| asked.strip_prefix("0%3a"))
            .unwrap_or(asked);
        if asked == fixture.usdc_bridge_account_id {
            return json!({
                "boc": fixture.usdc_bridge_boc,
                "dapp_id": fixture.usdc_bridge_account_id,
                "state_timestamp": 1_700_000_000i64,
                "account_id": fixture.usdc_bridge_account_id,
            });
        }
        assert_eq!(
            asked, fixture.account_id,
            "this node knows two accounts (the multisig and the USDCBridge) and was asked for \
             another. A fake that answers anyway makes every check downstream of it vacuous",
        );
        return json!({
            "boc": fixture.account_boc,
            "dapp_id": fixture.account_id,
            "state_timestamp": 1_700_000_000i64,
            "account_id": fixture.account_id,
        });
    }
    if request_line.contains("/v2/messages") {
        // The hash comes from the BYTES that arrived, and the id the
        // client claims is checked against them. One constant hash for
        // every message is a fake that cannot tell a run that composed
        // the right message from a run that composed any other, and the
        // hash is what the whole resume path is keyed on.
        let sent: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| {
            panic!("`/v2/messages` takes a JSON array of messages: {e}: {body}")
        });
        let message = sent
            .get(0)
            .unwrap_or_else(|| panic!("`/v2/messages` takes a non-empty array: {body}"));
        let boc = message["body"]
            .as_str()
            .unwrap_or_else(|| panic!("a message carries its BOC in `body`: {message}"));
        let cell = tvm_types::read_single_root_boc(
            tvm_types::base64_decode(boc).expect("the SDK sends base64"),
        )
        .expect("the SDK sends a message BOC");
        let hash = cell.repr_hash().as_hex_string();
        assert_eq!(
            message["id"].as_str().unwrap_or_default(),
            hash,
            "the id the client claims is not the hash of the message it sent",
        );
        return json!({
            "result": {
                "message_hash": hash,
                "thread_id": null,
                "producers": [],
                "account_id": fixture.account_id,
                "dapp_id": fixture.account_id,
            },
            "error": null,
            "ext_message_token": null,
        });
    }

    // POST /graphql. Dispatch on what the query asks for, not on an
    // index: the run sends several and their order is the SDK's business.
    let query = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("query").and_then(|q| q.as_str()).map(str::to_string))
        .unwrap_or_else(|| body.to_string());

    if query.contains("acc_type_name") {
        return json!({ "data": { "blockchain": { "account": { "info": {
            "dapp_id": fixture.usdc_bridge_account_id,
            "acc_type_name": "Active",
        } } } } });
    }

    panic!("the fake node has no answer for `{request_line}` / `{query}`. Teach it one here");
}

/// Both chains, faked, plus the arguments that point a run at them.
///
/// The tempdirs are fields rather than locals because dropping either
/// takes the state directory or the key file out from under a run that
/// is still going.
pub(crate) struct FakeWorld {
    decimals: u8,
    args: Option<crate::args::WithdrawArgs>,
    pub node: FakeNode,
    pub state_dir: tempfile::TempDir,
    _keys: tempfile::TempDir,
    _plumbing: Option<tempfile::TempDir>,
}

impl FakeWorld {
    /// The identity these arguments name, parsed the way `run` parses it.
    fn identity(
        &self,
    ) -> (
        crate::args::FromAddress,
        crate::args::ToAddress,
        crate::args::UsdcAmount,
    ) {
        let args = self.args.as_ref().expect("the arguments are still here");
        (
            crate::args::parse_from(&args.from).expect("the fixture's --from parses"),
            crate::args::parse_to(&args.to, args.to_chain).expect("the fixture's --to parses"),
            if args.token_id == 3 {
                crate::args::parse_amount(&args.amount)
            } else {
                crate::args::parse_token_amount(&args.amount, self.decimals)
            }
            .expect("the fixture's --amount parses"),
        )
    }

    /// Leave behind what a first run leaves when the send returns
    /// nothing: a `Reserved` record with no `an_tx_hash`.
    ///
    /// Published by `reserve` rather than written by hand, so it is the
    /// record the code produces — including the cross-field invariants
    /// `read_record` will hold it to.
    ///
    /// This is the population that cannot say whether a burn is on the
    /// wire, and it is the one every exit-code claim in this pipeline is
    /// measured against.
    pub(crate) fn leave_a_hash_less_reservation(&self) -> std::path::PathBuf {
        let (from, to, amount) = self.identity();
        let (record, _) = crate::idempotency::reserve_for_token(
            self.state_dir.path(),
            &from,
            &to,
            &amount,
            self.args.as_ref().unwrap().token_id,
            false,
        )
        .expect("the first reservation is uncontested");
        assert!(
            record.an_tx_hash.is_none(),
            "a fresh reservation has no hash"
        );
        crate::idempotency::record_path(self.state_dir.path(), &record.key)
    }

    /// Pass `--allow-retry`, which a resume over a recorded burn needs.
    pub(crate) fn with_allow_retry(&mut self) {
        self.args
            .as_mut()
            .expect("the arguments are still here")
            .allow_retry = true;
    }

    /// Leave behind a withdrawal whose burn is on the wire: a `Burned`
    /// record carrying its AN tx hash, written through `update` so it is a
    /// record `read_record` accepts.
    pub(crate) fn leave_a_burned_record(&self) -> std::path::PathBuf {
        let (from, to, amount) = self.identity();
        let (mut record, _) = crate::idempotency::reserve_for_token(
            self.state_dir.path(),
            &from,
            &to,
            &amount,
            self.args.as_ref().unwrap().token_id,
            false,
        )
        .expect("the first reservation is uncontested");
        record.status = crate::idempotency::Status::Burned;
        record.an_tx_hash = Some(format!("0x{}", "ab".repeat(32)));
        crate::idempotency::update(
            self.state_dir.path(),
            &record,
            &crate::idempotency::LockSlot::empty().hold(),
        )
        .expect("the fixture writes its own record");
        crate::idempotency::record_path(self.state_dir.path(), &record.key)
    }

    /// Leave behind a withdrawal that has already PAID OUT: a
    /// `Confirmed` record carrying both hashes.
    ///
    /// Written through `update` rather than by hand, so it is a record
    /// `read_record` accepts and `Status::Confirmed.disposition()`
    /// classifies as `Terminal` — the one state `--allow-retry` cannot
    /// reopen.
    pub(crate) fn leave_a_paid_out_record(&self) -> std::path::PathBuf {
        let (from, to, amount) = self.identity();
        let (mut record, _) = crate::idempotency::reserve_for_token(
            self.state_dir.path(),
            &from,
            &to,
            &amount,
            self.args.as_ref().unwrap().token_id,
            false,
        )
        .expect("the first reservation is uncontested");
        record.status = crate::idempotency::Status::Confirmed;
        record.an_tx_hash = Some(format!("0x{}", "ab".repeat(32)));
        record.eth_tx_hash = Some(format!("0x{}", "cd".repeat(32)));
        record.withdrawal_msg_id = Some(format!("0x{}", "ef".repeat(32)));
        crate::idempotency::update(
            self.state_dir.path(),
            &record,
            &crate::idempotency::LockSlot::empty().hold(),
        )
        .expect("the fixture writes its own record");
        crate::idempotency::record_path(self.state_dir.path(), &record.key)
    }

    /// Point the run at an anchor layer, valid or not.
    ///
    /// `--anchor-layer` is fed by `BRIDGE_ANCHOR_LAYER`, so a re-run
    /// under a different profile can arrive with a value the last one
    /// did not have. That is why its refusal has to know whether a
    /// record exists.
    pub(crate) fn with_anchor_layer(&mut self, layer: &str) {
        self.args
            .as_mut()
            .expect("the arguments are still here")
            .prove
            .anchor_layer = layer.to_string();
    }

    /// Fill in the five submit-only values a real run demands before it
    /// will look at the burn branch.
    ///
    /// Directories only — empty ones. What they are pointed AT is the
    /// wall this fixture cannot climb, and the wall is two checks deep.
    /// An empty `--params-dir` is refused by `resolve_ceremony`, which
    /// scans it and finds nothing: "no Hermez ceremony of degree >= 20".
    /// What stops the fixture from simply WRITING one is the check
    /// further in — `assert_hermez_srs` identifies Perpetual Powers of
    /// Tau by its `s_g2` head, so a locally generated SRS cannot pass,
    /// because every proof under one would be forgeable.
    ///
    /// Which makes this the honest boundary of the harness, and it is
    /// worth a test of its own rather than a sentence: a real run gets
    /// through argument parsing, the state directory, the record, the
    /// plumbing, both halves of preflight against two fake chains and
    /// the burner key, and stops on the ceremony.
    pub(crate) fn with_submit_plumbing(&mut self) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_path_buf();
        // The verifier bytecode has to be there, because supplying
        // `--verifiers-dir` makes stage 1 do MORE: `check_bridge_deploy`
        // reads it and compares it against the deployed Yul runtime.
        // Without it a "real run" stops in the EVM preflight, which is
        // neither the wall this fixture is about nor the one the last
        // round named.
        //
        // The bytes are the pairing `preflight::tests::
        // a_matching_deployed_verifier_passes` uses: a 32-byte CREATE
        // prelude followed by the four bytes `mock_rpc` answers
        // `eth_getCode` with.
        let mut verifier = vec![0u8; 32];
        verifier.extend_from_slice(&[0x60, 0x80, 0x60, 0x40]);
        std::fs::write(
            path.join("BridgeWithdrawalAggregatorVerifier.bin"),
            &verifier,
        )
        .unwrap();
        // 3 712 B, word 24 zero. `full_walk`'s vkDigest answer is the zero
        // word, so step 3b matches and the run continues to the ceremony.
        std::fs::write(
            path.join("BridgeWithdrawalAggregatorVerifier_calldata.bin"),
            vec![0u8; bridge_relayer_daemon::withdrawal::WITHDRAWAL_CALLDATA_LEN],
        )
        .unwrap();
        let args = self.args.as_mut().expect("the arguments are still here");
        args.prove.eth_private_key = Some("1a".repeat(32));
        args.prove.aggregator_dir = Some(path.clone());
        args.prove.verifiers_dir = Some(path.clone());
        args.prove.params_dir = Some(path.clone());
        args.prove.work_dir = Some(path);
        self._plumbing = Some(dir);
    }

    /// Put a run through this world.
    ///
    /// `--dry-run` lives in TWO places — the field `main` parses out of
    /// the command line, and the parameter `run` actually branches on —
    /// and the fixture used to set the field to `false` while the only
    /// test calling it passed `true`. Nothing read the field, so nothing
    /// noticed; a fixture that contradicts its own caller documents
    /// whatever the reader guesses. One argument sets both here.
    ///
    /// `skip_prompt` is always true: there is no TTY under `cargo test`,
    /// and `confirm_before_burn` refuses without one before anything
    /// else in the branch runs.
    pub(crate) async fn run(
        &mut self,
        dry_run: bool,
    ) -> crate::errors::CliResult<crate::orchestrator::WithdrawSuccess> {
        let mut args = self.args.take().expect("a world puts one run through it");
        args.dry_run = dry_run;
        let outcome = crate::orchestrator::run(args, crate::orchestrator::Part::Whole, true).await;
        // Before the caller reads the outcome: a refusal caused by this
        // node refusing to answer is not a fact about the withdrawal.
        self.node.complaint();
        outcome
    }
}

/// A world where a DRY withdrawal of `amount` from a multisig holding
/// `ecc3` passes every check it makes.
///
/// Dry, and the qualifier is the honest half of this sentence. A real
/// run is refused before the burn branch twice over, and the first of
/// the two is this fixture's own doing: it leaves the five submit-only
/// values unset, so `require_submit_plumbing` refuses. That is a
/// deliberate default — it is the state the exit-code test needs — and
/// [`FakeWorld::with_submit_plumbing`] fills them in.
///
/// Past it lies the wall proper: `check_prover_artifacts` loads the
/// ceremony at k=20 and k=21 before the burn branch, and it is a ~256 MB
/// Hermez file that this fixture cannot fabricate.
/// Not "has not fabricated yet": `assert_hermez_srs` identifies the
/// Perpetual Powers of Tau ceremony by its `s_g2` head precisely so that
/// a locally generated SRS cannot pass, because one that did would make
/// every proof under it forgeable. A fixture that got past that check
/// would be a fixture that had defeated it.
///
/// So the money path below stage 1 is reachable from a test only where
/// those artifacts are really provisioned, and the refusals that live
/// between the reservation and the send are tested where they are
/// raised — `reserve_and_decide_holding`, `idempotency::reserve` — which
/// is a test of the same code and not of a stub.
///
/// The EVM half is `preflight`'s own `full_walk`, which is the only
/// answer set in this crate that gets `check_bridge_deploy` to `Ok` —
/// with the two identity words overridden, because the pair the bridge
/// is pinned to has to equal the one THIS withdrawal will prove, and
/// that is computed from the USDCBridge ids the fake node serves.
pub(crate) async fn fake_world(ecc3: u128, amount: &str) -> FakeWorld {
    fake_world_with(ecc3, amount, WorldKnobs::default()).await
}

/// What a [`fake_world_with`] can be told to get wrong.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WorldKnobs {
    /// `AckiNackiBridge.paused()` answers true.
    pub evm_paused: bool,
    /// The USDCBridge's owner has called `setPaused(true)`.
    pub an_paused: bool,
}

/// [`fake_world`], with the bridges in the state `knobs` names.
pub(crate) async fn fake_world_with(ecc3: u128, amount: &str, knobs: WorldKnobs) -> FakeWorld {
    fake_world_for_token(ecc3, amount, knobs, 3, 6).await
}

/// Drive the real CLI preflight against a selected token's production AN
/// account state.
pub(crate) async fn fake_world_for_token(
    ecc3: u128,
    amount: &str,
    knobs: WorldKnobs,
    token_id: u32,
    decimals: u8,
) -> FakeWorld {
    use crate::preflight::tests::{full_walk, full_walk_code, mock_rpc_code_for};

    let (account_id, account_boc) = deployed_multisig_for_token(ecc3, token_id).await;
    // Bridged minted must cover the burn: owner/TIP-3 ECC does not add
    // inventory. Seed a round 1_000 USDC so any fixture amount here passes.
    let (usdc_bridge_account_id, mut usdc_bridge_boc) =
        deployed_usdc_bridge_with(knobs.an_paused, 1_000_000_000, 0).await;
    if token_id != 3 {
        usdc_bridge_boc =
            bridge_with_token_lane(&usdc_bridge_boc, &usdc_bridge_account_id, token_id, ecc3).await;
    }
    let node = fake_node(NodeFixture {
        account_id: account_id.clone(),
        account_boc,
        usdc_bridge_account_id: usdc_bridge_account_id.clone(),
        usdc_bridge_boc,
    })
    .await;

    // The fake serves a USDCBridge whose dapp id equals its account id,
    // which is the shape `deploy_msig_and_mint.py` produces.
    let mut id = [0u8; 32];
    hex::decode_to_slice(&usdc_bridge_account_id, &mut id).unwrap();
    let (dapp_fr, acc_fr) = crate::preflight::withdrawal_identity_frs(&id, &id);
    let mut answers = full_walk(&[
        (
            crate::preflight::tests::SEL_DAPP_FR,
            format!("0x{dapp_fr:064x}"),
        ),
        (
            crate::preflight::tests::SEL_ACC_FR,
            format!("0x{acc_fr:064x}"),
        ),
        (
            crate::preflight::tests::SEL_PAUSED,
            format!("0x{:064x}", u8::from(knobs.evm_paused)),
        ),
    ]);
    if token_id != 3 {
        answers.insert(
            "68fb1109",
            format!(
                "0x{:0>64}{:064x}{:064x}{:064x}{:064x}{:064x}",
                "05".repeat(20),
                decimals,
                1u8,
                ecc3 * 10,
                ecc3,
                ecc3
            ),
        );
        answers.insert("d8201475", format!("0x{ecc3:064x}{:064x}", 0u8));
    }
    let rpc = mock_rpc_code_for(&full_walk_code(), answers).await;

    let keys_dir = tempfile::TempDir::new().unwrap();
    let keys = keys_dir.path().join("keys.json");
    std::fs::write(
        &keys,
        format!(r#"{{"public":"{PAIR_PUBLIC}","secret":"{PAIR_SECRET}"}}"#),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o400)).unwrap();
    }

    let state_dir = tempfile::TempDir::new().unwrap();
    let args = crate::args::WithdrawArgs {
        token_id,
        from: format!("{account_id}::{account_id}"),
        from_keys: keys,
        to: "0x742d35Cc6634C0532925a3b844Bc454e4438f44e".to_string(),
        to_chain: Some(11_155_111),
        amount: amount.to_string(),
        dry_run: false,
        allow_retry: false,
        state_dir: Some(state_dir.path().to_path_buf()),
        prove: crate::args::ProveArgs {
            allow_verifier_drift: false,
            gql_endpoint: node.url.clone(),
            usdc_bridge_account: usdc_bridge_account_id,
            anchor_layer: "1".to_string(),
            i_know_the_wait: false,
            rpc_url: rpc,
            bridge_address: BOUND_EVM_BRIDGE,
            eth_private_key: None,
            aggregator_dir: None,
            verifiers_dir: None,
            params_dir: None,
            snark_dir: state_dir.path().join("snark"),
            pk_cache_dir: None,
            prover_out_dir: None,
            prover_timeout_s: 60,
            work_dir: None,
        },
    };

    FakeWorld {
        decimals,
        args: Some(args),
        node,
        state_dir,
        _keys: keys_dir,
        _plumbing: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPECIAL_ACCOUNT: &str =
        "04f64c6afbff3dd10d8ba6707790ac9670d540f37a9448b0337baa6a5a92acac";

    /// A fixture for the two checks the node makes on what it is asked.
    /// Any BOC serves as the message: the node hashes the bytes that
    /// arrive, which is the property under test.
    async fn one_account_node() -> (NodeFixture, String) {
        let (account_id, boc) = deployed_multisig(0).await;
        let (usdc_bridge_account_id, usdc_bridge_boc) = deployed_usdc_bridge(false).await;
        (
            NodeFixture {
                account_id: account_id.clone(),
                account_boc: boc.clone(),
                usdc_bridge_account_id,
                usdc_bridge_boc,
            },
            boc,
        )
    }

    /// Execute an owner message without treating ExtOut events as getter
    /// responses.
    async fn owner_call_for_upgrade(
        ctx: &Arc<ClientContext>,
        address: &str,
        boc: &str,
        name: &str,
        input: serde_json::Value,
    ) -> Result<tvm_client::tvm::ResultOfRunExecutor, tvm_client::error::ClientError> {
        let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
            abi: Abi::Json(crate::burn::USDC_BRIDGE_ABI_JSON.into()),
            address: Some(address.to_owned()),
            call_set: Some(CallSet {
                function_name: name.into(),
                input: Some(input),
                ..Default::default()
            }),
            signer: Signer::Keys {
                keys: KeyPair {
                    public: PAIR_PUBLIC.into(),
                    secret: PAIR_SECRET.into(),
                },
            },
            ..Default::default()
        })
        .await?;
        run_executor(ctx.clone(), ParamsOfRunExecutor {
            message: encoded.message,
            account: AccountForExecutor::Account {
                boc: boc.into(),
                unlimited_balance: Some(true),
            },
            return_updated_account: Some(true),
            ..Default::default()
        })
        .await
    }

    /// `boc` moved to an address the client's default config lists as
    /// special, as the zerostate bridge is: only a special account's
    /// `mintecc` passes the action phase.
    fn at_special_address(boc: &str) -> (String, String) {
        use std::str::FromStr;

        use tvm_block::Serializable;

        let address = format!("0:{SPECIAL_ACCOUNT}");
        let mut account = Account::construct_from_base64(boc).expect("the fixture BOC parses");
        account.set_addr(tvm_block::MsgAddressInt::from_str(&address).expect("a std address"));
        let cell = account.serialize().expect("the account serializes");
        let boc = tvm_types::base64_encode(tvm_types::write_boc(&cell).expect("the cell writes"));
        (address, boc)
    }

    #[tokio::test]
    async fn dedicated_bridge_upgrade_preserves_usdc_nonce_registry_and_replay() {
        use tvm_client::boc::{get_code_from_tvc, ParamsOfGetCodeFromTvc};
        let ctx = Arc::new(ClientContext::new(ClientConfig::default()).unwrap());
        let (_, deployed) = deployed_bridge_artifact(
            USDC_BRIDGE_TVC,
            crate::burn::USDC_BRIDGE_ABI_JSON,
            false,
            0,
            0,
        )
        .await;
        let (address, mut boc) = at_special_address(&deployed);
        let getter = |boc: String, name: &'static str, input: serde_json::Value| {
            let ctx = ctx.clone();
            let address = address.clone();
            async move {
                crate::preflight::call_bridge_getter(&ctx, &address, &boc, name, input)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            getter(boc.clone(), "getVersion", json!({})).await["value0"],
            "1.22.0"
        );
        boc = owner_call_for_upgrade(&ctx, &address, &boc, "mintAndSendBridged", json!({
            "recipient": format!("0:{}", "ab".repeat(32)), "value": "1000000", "nonce": "1", "chainId": "11155111"
        })).await.unwrap().account;
        let code = |tvc: &[u8]| {
            get_code_from_tvc(ctx.clone(), ParamsOfGetCodeFromTvc {
                tvc: tvm_types::base64_encode(tvc),
            })
            .unwrap()
            .code
        };
        let before_inventory = getter(boc.clone(), "getTotalBridged", json!({"tokenId": 3})).await;
        let before_nonce = getter(boc.clone(), "getNonces", json!({})).await;
        let before_registry = getter(boc.clone(), "getTokenDepositConfig", json!({"chainId": "11155111", "evmToken": "28656894849625547415758526131691823914822206725"})).await;
        let payload =
            tvm_types::base64_encode(tvm_types::write_boc(&tvm_types::Cell::default()).unwrap());
        boc = owner_call_for_upgrade(
            &ctx,
            &address,
            &boc,
            "updateCode",
            json!({"newcode": code(USDC_BRIDGE_TVC), "userCell": payload}),
        )
        .await
        .unwrap()
        .account;
        assert_eq!(
            getter(boc.clone(), "getVersion", json!({})).await["value0"],
            "1.24.0"
        );
        assert_eq!(
            getter(
                boc.clone(),
                "getDepositLimits",
                json!({"chainId": "11155111"})
            )
            .await["outstanding"],
            "1000000"
        );
        assert_eq!(
            getter(boc.clone(), "getTotalBridged", json!({"tokenId": 3})).await,
            before_inventory
        );
        assert_eq!(
            getter(boc.clone(), "getNonces", json!({})).await,
            before_nonce
        );
        assert_eq!(getter(boc.clone(), "getTokenDepositConfig", json!({"chainId": "11155111", "evmToken": "28656894849625547415758526131691823914822206725"})).await, before_registry);
        let refused = owner_call_for_upgrade(&ctx, &address, &boc, "setBridgeToken", json!({"chainId": "11155111", "evmToken": "85", "tokenId": 4,
            "maxTvl": "10000000000000000000", "dailyLimit": "1000000000000000000", "depositsEnabled": true}))
        .await
        .expect("a special account records the refused call")
        .transaction;
        assert_eq!(
            refused["compute"]["exit_code"].as_i64(),
            Some(242),
            "{refused}"
        );
        let recovery = json!({"recipient": format!("0:{}", "ab".repeat(32)), "value": "1000000", "nonce": "1", "chainId": "11155111", "tokenId": 3});
        boc = owner_call_for_upgrade(
            &ctx,
            &address,
            &boc,
            "setBridgeToken",
            json!({"chainId": "11155111", "evmToken": "85", "tokenId": 3,
            "maxTvl": "10000000000", "dailyLimit": "50000000", "depositsEnabled": true}),
        )
        .await
        .unwrap()
        .account;
        let reused_nonce = owner_call_for_upgrade(
            &ctx,
            &address,
            &boc,
            "mintAndSendTokenBridged",
            recovery.clone(),
        )
        .await
        .expect("a special account records the refused call")
        .transaction;
        assert_eq!(
            reused_nonce["compute"]["exit_code"].as_i64(),
            Some(215),
            "{reused_nonce}"
        );
        let mut next = recovery;
        next["nonce"] = json!("2");
        boc = owner_call_for_upgrade(&ctx, &address, &boc, "mintAndSendTokenBridged", next)
            .await
            .unwrap()
            .account;
        assert_eq!(
            getter(boc.clone(), "getTotalBridged", json!({"tokenId": 3})).await["minted"],
            "2000000"
        );
        assert_eq!(
            getter(
                boc,
                "getTokenWithdrawalConfig",
                json!({"chainId": "11155111", "tokenId": 3})
            )
            .await["outstanding"],
            "2000000"
        );
    }

    #[tokio::test]
    async fn legacy_1_15_upgrade_to_dedicated_layout_is_rejected() {
        use tvm_client::boc::{get_code_from_tvc, ParamsOfGetCodeFromTvc};
        let ctx = Arc::new(ClientContext::new(ClientConfig::default()).unwrap());
        let (_, deployed) = deployed_bridge_artifact(
            include_bytes!("../tests/fixtures/upgrade/eccUSDCBridge-1.15.0.tvc"),
            include_str!("../tests/fixtures/upgrade/eccUSDCBridge-1.15.0.abi.json"),
            false,
            0,
            0,
        )
        .await;
        let (address, boc) = at_special_address(&deployed);
        let code = get_code_from_tvc(ctx.clone(), ParamsOfGetCodeFromTvc {
            tvc: tvm_types::base64_encode(USDC_BRIDGE_TVC),
        })
        .unwrap()
        .code;
        let empty =
            tvm_types::base64_encode(tvm_types::write_boc(&tvm_types::Cell::default()).unwrap());
        let result = owner_call_for_upgrade(
            &ctx,
            &address,
            &boc,
            "updateCode",
            json!({"newcode": code, "userCell": empty}),
        )
        .await;
        match result {
            Ok(result) => {
                let exit = result.transaction["compute"]["exit_code"]
                    .as_i64()
                    .expect("executor must report the compute outcome");
                assert_ne!(
                    exit, 0,
                    "legacy layout must not upgrade successfully: {}",
                    result.transaction
                );
                let old = Account::construct_from_base64(&boc).unwrap();
                let retained = Account::construct_from_base64(&result.account).unwrap();
                assert_eq!(
                    retained.get_code(),
                    old.get_code(),
                    "committed legacy rollback must retain old code"
                );
                let legacy = tvm_abi::Contract::load(
                    include_str!("../tests/fixtures/upgrade/eccUSDCBridge-1.15.0.abi.json")
                        .as_bytes(),
                )
                .unwrap();
                let decode = |account: &Account| {
                    legacy
                        .decode_storage_fields(
                            tvm_types::SliceData::load_cell(account.get_data().unwrap()).unwrap(),
                            false,
                        )
                        .unwrap()
                        .into_iter()
                        // Legacy updateCode commits request replay bookkeeping before
                        // installing code. A rejected layout preserves business state,
                        // while the accepted owner's request remains recorded.
                        .filter(|t| !matches!(t.name.as_str(),
                            "_timestamp" | "_messages" | "_messageHash" | "_messageExpire"))
                        .map(|t| format!("{:?}", t))
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    decode(&retained),
                    decode(&old),
                    "legacy business state must survive rejection"
                );
                let request_hash = |account: &Account| {
                    legacy
                        .decode_storage_fields(
                            tvm_types::SliceData::load_cell(account.get_data().unwrap()).unwrap(),
                            false,
                        )
                        .unwrap()
                        .into_iter()
                        .find(|field| field.name == "_messageHash")
                        .map(|field| format!("{:?}", field.value))
                        .unwrap()
                };
                assert_ne!(
                    request_hash(&retained),
                    request_hash(&old),
                    "legacy commit records the rejected upgrade request"
                );
            },
            Err(error) => {
                let exit = error
                    .data()
                    .get("exit_code")
                    .and_then(|v| v.as_i64())
                    .expect(
                        "failure must be a genuine TVM compute error, not encoding/transport \
                         failure",
                    );
                assert_ne!(exit, 0, "{error}");
            },
        }
    }

    #[tokio::test]
    async fn the_node_answers_with_the_hash_of_the_message_it_was_sent() {
        let (fixture, boc) = one_account_node().await;
        let hash = tvm_types::read_single_root_boc(tvm_types::base64_decode(&boc).unwrap())
            .unwrap()
            .repr_hash()
            .as_hex_string();

        let body = json!([{ "id": hash, "body": boc }]).to_string();
        let answered = answer(&fixture, "POST /v2/messages HTTP/1.1", &body);
        assert_eq!(
            answered["result"]["message_hash"], hash,
            "one constant hash for every message cannot tell one burn from another, and the \
             resume path is keyed on the hash",
        );
    }

    #[tokio::test]
    #[should_panic(expected = "is not the hash of the message it sent")]
    async fn the_node_checks_the_id_against_the_bytes() {
        let (fixture, boc) = one_account_node().await;
        let body = json!([{ "id": "00".repeat(32), "body": boc }]).to_string();
        answer(&fixture, "POST /v2/messages HTTP/1.1", &body);
    }

    #[tokio::test]
    #[should_panic(expected = "and was asked for another")]
    async fn the_node_refuses_an_account_it_has_never_heard_of() {
        // Measured before this check existed: a production `--from`
        // pointing at an account the node knew nothing about walked the
        // whole of preflight green, because the fake answered with the
        // only account it had.
        let (fixture, _) = one_account_node().await;
        let line = format!("GET /v2/account?account_id=0:{} HTTP/1.1", "ab".repeat(32));
        answer(&fixture, &line, "");
    }

    #[tokio::test]
    #[should_panic(expected = "has no answer for")]
    async fn a_shape_the_node_has_not_been_taught_is_a_failure_and_not_an_empty_answer() {
        // `{"data": null}` was the default, and it is the worst of both:
        // a caller in this crate turns it into a refusal about the chain,
        // and `wait_for_transaction` polls it until the timeout.
        let (fixture, _) = one_account_node().await;
        answer(
            &fixture,
            "POST /graphql HTTP/1.1",
            &json!({ "query": "query{blockchain{transaction(hash:\"x\"){boc}}}" }).to_string(),
        );
    }

    #[tokio::test]
    async fn compiled_bridge_tvc_code_hash_matches_the_changelog() {
        let (_id, boc) = deployed_usdc_bridge(false).await;
        let account = Account::construct_from_base64(&boc).expect("the fixture BOC parses");
        let hash = account
            .get_code_hash()
            .expect("an Active bridge has a code hash")
            .as_hex_string();
        // sold 0.80.1 build of dedicated eccBridge 1.24.0 with the owner and chain
        // checks in deployLightClient.
        assert_eq!(
            &hash[..8],
            "9e027794",
            "full code hash {hash} — put the first eight hex digits in CHANGELOG"
        );
    }

    #[tokio::test]
    async fn registry_layout_version_refuses_released_cli_deposit_checks() {
        use crate::deposit::an_preflight::{
            version_verdict, BridgeVersion, MIN_BRIDGE_VERSION, NEWEST_KNOWN_BRIDGE_VERSION,
        };
        let ctx = Arc::new(ClientContext::new(ClientConfig::default()).unwrap());
        let (id, boc) = deployed_usdc_bridge(false).await;
        let answer = crate::preflight::call_bridge_getter(
            &ctx,
            &format!("0:{id}"),
            &boc,
            "getVersion",
            json!({}),
        )
        .await
        .unwrap();
        let version = BridgeVersion::parse(answer["value0"].as_str().unwrap()).unwrap();
        let released = version_verdict(
            version,
            Some(BridgeVersion(1, 20, 0)),
            BridgeVersion(1, 23, 0),
            false,
        )
        .expect_err("the released deposit CLI must refuse the changed storage-layout version");
        assert!(released.contains("newer than"), "{released}");
        assert!(version_verdict(
            version,
            MIN_BRIDGE_VERSION,
            NEWEST_KNOWN_BRIDGE_VERSION,
            false,
        )
        .unwrap()
        .is_empty());
    }

    /// A signed body cannot be replayed by changing unsigned envelope fields.
    #[tokio::test]
    async fn signed_owner_replay_rejects_changed_external_envelopes() {
        let ctx = Arc::new(ClientContext::new(ClientConfig::default()).unwrap());
        let abi = Abi::Json(crate::burn::USDC_BRIDGE_ABI_JSON.to_string());
        let (id, mut boc) = deployed_usdc_bridge(false).await;
        let mut pause = String::new();
        for paused in [true, false] {
            let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
                abi: abi.clone(),
                address: Some(format!("0:{id}")),
                call_set: Some(CallSet {
                    function_name: "setPaused".into(),
                    input: Some(json!({"paused": paused})),
                    ..Default::default()
                }),
                signer: Signer::Keys {
                    keys: KeyPair {
                        public: PAIR_PUBLIC.into(),
                        secret: PAIR_SECRET.into(),
                    },
                },
                ..Default::default()
            })
            .await
            .unwrap();
            if paused {
                pause = encoded.message.clone();
            }
            boc = run_executor(ctx.clone(), ParamsOfRunExecutor {
                message: encoded.message,
                account: AccountForExecutor::Account {
                    boc,
                    unlimited_balance: Some(true),
                },
                return_updated_account: Some(true),
                ..Default::default()
            })
            .await
            .unwrap()
            .account;
        }
        let original = tvm_block::Message::construct_from_base64(&pause).unwrap();
        for (fee, body_in_ref) in [(1u64, None), (2, Some(true))] {
            let mut wrapped = original.clone();
            wrapped.ext_in_header_mut().unwrap().import_fee = fee.into();
            wrapped.set_serialization_params(body_in_ref, None);
            assert_ne!(
                wrapped.serialize().unwrap().repr_hash(),
                original.serialize().unwrap().repr_hash()
            );
            assert_eq!(wrapped.body(), original.body());
            let result = run_executor(ctx.clone(), ParamsOfRunExecutor {
                message: tvm_types::base64_encode(wrapped.write_to_bytes().unwrap()),
                account: AccountForExecutor::Account {
                    boc: boc.clone(),
                    unlimited_balance: Some(true),
                },
                skip_transaction_check: Some(true),
                return_updated_account: Some(true),
                ..Default::default()
            })
            .await;
            let exit = match result {
                Ok(run) => run
                    .transaction
                    .pointer("/compute/exit_code")
                    .and_then(|v| v.as_i64()),
                Err(error) => error.data().get("exit_code").and_then(|v| v.as_i64()),
            };
            assert_eq!(
                exit,
                Some(400),
                "re-wrapped pause executed: fee={fee}, ref={body_in_ref:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_bridge_fixture_is_an_active_account_both_ways() {
        for paused in [false, true] {
            let (id, boc) = deployed_usdc_bridge(paused).await;
            assert_eq!(id.len(), 64, "{id}");
            let account = Account::construct_from_base64(&boc).expect("the fixture BOC parses");
            assert_eq!(account.status(), tvm_block::AccountStatus::AccStateActive);
        }
    }

    /// Everything `preflight::run` asks of the `--from` account, asked
    /// here so a failure names the fixture rather than surfacing three
    /// layers away as a preflight refusal about somebody's test.
    #[tokio::test]
    async fn the_fixture_satisfies_what_preflight_reads_off_the_account() {
        let (account_id, boc) = deployed_multisig(5_000_000).await;
        assert_eq!(
            account_id.len(),
            64,
            "a bare 64-hex account id: {account_id}"
        );

        let account = Account::construct_from_base64(&boc).expect("the fixture BOC parses");
        assert_eq!(
            account.status(),
            tvm_block::AccountStatus::AccStateActive,
            "preflight refuses anything but Active",
        );
        assert!(
            account.get_code_hash().is_some(),
            "Active with no code is the corruption preflight names",
        );

        let ecc3 = account
            .balance()
            .and_then(|b| b.other.get(&3).ok().flatten())
            .map(|v| v.value().to_string())
            .expect("ECC[3] is present");
        assert_eq!(
            ecc3, "5000000",
            "the balance the withdrawal is checked against"
        );
    }
}

#[cfg(test)]
mod l2_verifier_tests {
    //! The bridge's half of the Arbitrum block verifier: deploying one from
    //! `_l2VerifierCode`, and admitting the hashes it sends only from that
    //! verifier and only once the parent-chain block is accepted. The
    //! verifier's own proof checks run on real chain data in
    //! `scripts/l2-block-proof-bench`.
    use tvm_client::{
        abi::{encode_internal_message, ParamsOfEncodeInternalMessage},
        tvm::{run_tvm, ParamsOfRunTvm},
    };

    use super::*;

    const VERIFIER_TVC: &[u8] =
        include_bytes!("../../../contracts/an/0.81.1_compiled/exchange/ArbitrumBlockVerifier.tvc");
    const LIGHT_CLIENT_TVC: &[u8] =
        include_bytes!("../../../contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient.tvc");
    const ARB_SEPOLIA: u64 = 421_614;
    const SEPOLIA: u64 = 11_155_111;
    const ROLLUP: &str = "0x042b2e6c5e99d4c521bd49beed5e99651d9b0cf4";
    const PARENT: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
    const BLOCK: &str = "0x2222222222222222222222222222222222222222222222222222222222222222";

    const ERR_INVALID_SENDER: i64 = 207;
    const ERR_UNKNOWN_BLOCK: i64 = 224;
    const ERR_OWNER_ANCHORS_DISABLED: i64 = 225;
    const ERR_LIGHT_CLIENT_UNSET: i64 = 226;
    const ERR_L2_VERIFIER_UNSET: i64 = 237;
    const ERR_L2_VERIFIER_DEPLOYED: i64 = 238;
    const ERR_PARENT_OWNER_ANCHORS_ENABLED: i64 = 240;

    fn ctx() -> Arc<ClientContext> {
        Arc::new(ClientContext::new(ClientConfig::default()).expect("an offline client context"))
    }

    fn abi() -> Abi {
        Abi::Json(crate::burn::USDC_BRIDGE_ABI_JSON.to_string())
    }

    fn verifier_code() -> String {
        code_of(VERIFIER_TVC)
    }

    fn light_client_code() -> String {
        code_of(LIGHT_CLIENT_TVC)
    }

    fn code_of(tvc: &[u8]) -> String {
        let init = tvm_block::StateInit::construct_from_bytes(tvc).expect("the TVC parses");
        let code = init.code.expect("the TVC carries code");
        tvm_types::base64_encode(tvm_types::write_boc(&code).expect("the code serializes"))
    }

    fn number(v: &serde_json::Value) -> u64 {
        let s = v.as_str().expect("a number as a string");
        match s.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).expect("hex number"),
            None => s.parse().expect("decimal number"),
        }
    }

    /// Runs `message` on `boc`: the account after it and the compute exit code.
    async fn exec(boc: &str, message: String) -> (String, i64) {
        let run = run_executor(ctx(), ParamsOfRunExecutor {
            message,
            account: AccountForExecutor::Account {
                boc: boc.to_string(),
                unlimited_balance: Some(true),
            },
            skip_transaction_check: Some(true),
            return_updated_account: Some(true),
            ..Default::default()
        })
        .await;
        match run {
            Ok(run) => {
                let exit = run
                    .transaction
                    .pointer("/compute/exit_code")
                    .and_then(|v| v.as_i64());
                (run.account, exit.expect("the compute phase ran"))
            },
            Err(error) => (
                boc.to_string(),
                error
                    .data()
                    .get("exit_code")
                    .and_then(|v| v.as_i64())
                    .expect("an exit code"),
            ),
        }
    }

    async fn owner_call(
        address: &str,
        boc: &str,
        function: &str,
        input: serde_json::Value,
    ) -> (String, i64) {
        let encoded = encode_message(ctx(), ParamsOfEncodeMessage {
            abi: abi(),
            address: Some(address.to_string()),
            call_set: Some(CallSet {
                function_name: function.to_string(),
                input: Some(input),
                ..Default::default()
            }),
            signer: Signer::Keys {
                keys: KeyPair {
                    public: PAIR_PUBLIC.to_string(),
                    secret: PAIR_SECRET.to_string(),
                },
            },
            ..Default::default()
        })
        .await
        .expect("the owner call encodes offline");
        exec(boc, encoded.message).await
    }

    async fn internal_call(
        address: &str,
        src: &str,
        boc: &str,
        function: &str,
        input: serde_json::Value,
    ) -> (String, i64) {
        let encoded = encode_internal_message(ctx(), ParamsOfEncodeInternalMessage {
            abi: Some(abi()),
            address: Some(address.to_string()),
            src_address: Some(src.to_string()),
            deploy_set: None,
            call_set: Some(CallSet {
                function_name: function.to_string(),
                header: None,
                input: Some(input),
            }),
            value: "2000000000".into(),
            bounce: Some(false),
            enable_ihr: None,
        })
        .expect("the internal message encodes offline");
        exec(boc, encoded.message).await
    }

    async fn getter(
        address: &str,
        boc: &str,
        function: &str,
        input: serde_json::Value,
    ) -> serde_json::Value {
        let encoded = encode_message(ctx(), ParamsOfEncodeMessage {
            abi: abi(),
            address: Some(address.to_string()),
            call_set: Some(CallSet {
                function_name: function.to_string(),
                input: Some(input),
                ..Default::default()
            }),
            signer: Signer::None,
            ..Default::default()
        })
        .await
        .expect("the getter call encodes offline");
        run_tvm(ctx(), ParamsOfRunTvm {
            message: encoded.message,
            account: boc.to_string(),
            abi: Some(abi()),
            execution_options: None,
            boc_cache: None,
            return_updated_account: Some(false),
        })
        .await
        .expect("the getter runs")
        .decoded
        .and_then(|d| d.output)
        .expect("the getter output decodes")
    }

    /// A bridge with the Arbitrum Sepolia verifier deployed, and that
    /// verifier's address.
    async fn bridge_with_verifier() -> (String, String, String) {
        let (id, boc) = deployed_usdc_bridge(false).await;
        let bridge = format!("0:{id}");
        let (boc, exit) = owner_call(
            &bridge,
            &boc,
            "setL2VerifierCode",
            json!({ "code": verifier_code() }),
        )
        .await;
        assert_eq!(exit, 0, "setL2VerifierCode");
        let (boc, exit) = owner_call(
            &bridge,
            &boc,
            "deployL2Verifier",
            json!({ "l2ChainId": ARB_SEPOLIA, "parentChainId": SEPOLIA, "rollup": ROLLUP }),
        )
        .await;
        assert_eq!(exit, 0, "deployL2Verifier");
        let got = getter(
            &bridge,
            &boc,
            "getL2Verifier",
            json!({ "l2ChainId": ARB_SEPOLIA }),
        )
        .await;
        assert_eq!(number(&got["parentChainId"]), SEPOLIA);
        let verifier = got["verifier"].as_str().expect("an address").to_string();
        assert_ne!(
            verifier,
            format!("0:{}", "00".repeat(32)),
            "a verifier is recorded"
        );
        (bridge, boc, verifier)
    }

    /// Deploys the Sepolia light client and turns the owner writer off for
    /// Sepolia, the parent chain of the Arbitrum Sepolia verifier.
    async fn close_parent_chain(bridge: &str, boc: String) -> String {
        let (boc, exit) = owner_call(
            bridge,
            &boc,
            "setLightClientCode",
            json!({ "code": light_client_code() }),
        )
        .await;
        assert_eq!(exit, 0, "setLightClientCode");
        let (boc, exit) = owner_call(
            bridge,
            &boc,
            "deployLightClient",
            json!({
                "pubkey": format!("0x{PAIR_PUBLIC}"),
                "l1ChainId": SEPOLIA,
                "bootstrapCommittee": "0",
                "bootstrapPeriod": "0",
            }),
        )
        .await;
        assert_eq!(exit, 0, "deployLightClient");
        let (boc, exit) = owner_call(
            bridge,
            &boc,
            "disableOwnerAnchorsOn",
            json!({ "chainId": SEPOLIA }),
        )
        .await;
        assert_eq!(exit, 0, "the parent chain closes");
        boc
    }

    #[tokio::test]
    async fn a_verifier_is_deployed_only_from_installed_code() {
        let (id, boc) = deployed_usdc_bridge(false).await;
        let bridge = format!("0:{id}");
        let (_, exit) = owner_call(
            &bridge,
            &boc,
            "deployL2Verifier",
            json!({ "l2ChainId": ARB_SEPOLIA, "parentChainId": SEPOLIA, "rollup": ROLLUP }),
        )
        .await;
        assert_eq!(exit, ERR_L2_VERIFIER_UNSET);
        bridge_with_verifier().await;
    }

    /// The same code reaches the recorded verifier, which keeps its first
    /// configuration: the bridge refuses the call rather than record a parent
    /// chain the verifier does not have.
    #[tokio::test]
    async fn the_recorded_verifier_is_not_deployed_again() {
        let (bridge, boc, verifier) = bridge_with_verifier().await;
        let (boc, exit) = owner_call(
            &bridge,
            &boc,
            "deployL2Verifier",
            json!({ "l2ChainId": ARB_SEPOLIA, "parentChainId": 1, "rollup": ROLLUP }),
        )
        .await;
        assert_eq!(exit, ERR_L2_VERIFIER_DEPLOYED);
        let got = getter(
            &bridge,
            &boc,
            "getL2Verifier",
            json!({ "l2ChainId": ARB_SEPOLIA }),
        )
        .await;
        assert_eq!(
            number(&got["parentChainId"]),
            SEPOLIA,
            "the parent chain stays"
        );
        assert_eq!(got["verifier"].as_str(), Some(verifier.as_str()));
    }

    #[tokio::test]
    async fn a_verifier_hash_is_admitted_from_the_verifier_after_its_parent_block() {
        let (bridge, boc, verifier) = bridge_with_verifier().await;
        let input =
            json!({ "l2ChainId": ARB_SEPOLIA, "parentBlockHash": PARENT, "blockHash": BLOCK });

        let stranger = format!("0:{}", "ab".repeat(32));
        let (boc, exit) = internal_call(
            &bridge,
            &stranger,
            &boc,
            "acceptBlockHashFromL2Verifier",
            input.clone(),
        )
        .await;
        assert_eq!(
            exit, ERR_INVALID_SENDER,
            "only the recorded verifier may write"
        );

        let (boc, exit) = internal_call(
            &bridge,
            &verifier,
            &boc,
            "acceptBlockHashFromL2Verifier",
            input.clone(),
        )
        .await;
        assert_eq!(
            exit, ERR_UNKNOWN_BLOCK,
            "the parent-chain block is not accepted yet"
        );

        let (boc, exit) = owner_call(
            &bridge,
            &boc,
            "setAcceptedBlockHash",
            json!({ "chainId": SEPOLIA, "blockHash": PARENT, "accepted": true }),
        )
        .await;
        assert_eq!(
            exit, 0,
            "the parent block stands in for the light client here"
        );

        let (boc, exit) = internal_call(
            &bridge,
            &verifier,
            &boc,
            "acceptBlockHashFromL2Verifier",
            input,
        )
        .await;
        assert_eq!(exit, 0);
        let on = |chain: u64| json!({ "chainId": chain, "blockHash": BLOCK });
        let arb = getter(&bridge, &boc, "isAcceptedBlockHash", on(ARB_SEPOLIA)).await;
        assert_eq!(arb["value0"], json!(true), "admitted for Arbitrum Sepolia");
        let sep = getter(&bridge, &boc, "isAcceptedBlockHash", on(SEPOLIA)).await;
        assert_eq!(sep["value0"], json!(false), "and for no other chain");
    }

    #[tokio::test]
    async fn owner_anchors_turn_off_for_a_chain_with_a_verifier() {
        let (id, boc) = deployed_usdc_bridge(false).await;
        let bridge = format!("0:{id}");
        let (_, exit) = owner_call(
            &bridge,
            &boc,
            "disableOwnerAnchorsOn",
            json!({ "chainId": ARB_SEPOLIA }),
        )
        .await;
        assert_eq!(exit, ERR_LIGHT_CLIENT_UNSET, "no verifier, no light client");

        let (bridge, boc, _) = bridge_with_verifier().await;
        let (_, exit) = owner_call(
            &bridge,
            &boc,
            "disableOwnerAnchorsOn",
            json!({ "chainId": ARB_SEPOLIA }),
        )
        .await;
        assert_eq!(
            exit, ERR_PARENT_OWNER_ANCHORS_ENABLED,
            "the owner still anchors Sepolia, whose blocks the verifier builds on"
        );

        let boc = close_parent_chain(&bridge, boc).await;
        let (boc, exit) = owner_call(
            &bridge,
            &boc,
            "disableOwnerAnchorsOn",
            json!({ "chainId": ARB_SEPOLIA }),
        )
        .await;
        assert_eq!(exit, 0);
        for chain in [ARB_SEPOLIA, SEPOLIA] {
            let (_, exit) = owner_call(
                &bridge,
                &boc,
                "setAcceptedBlockHash",
                json!({ "chainId": chain, "blockHash": BLOCK, "accepted": true }),
            )
            .await;
            assert_eq!(exit, ERR_OWNER_ANCHORS_DISABLED, "chain {chain}");
        }
    }

    #[tokio::test]
    async fn a_new_verifier_cannot_hang_a_closed_chain_from_an_anchored_parent() {
        let (bridge, boc, _) = bridge_with_verifier().await;
        let boc = close_parent_chain(&bridge, boc).await;
        let (boc, exit) = owner_call(
            &bridge,
            &boc,
            "disableOwnerAnchorsOn",
            json!({ "chainId": ARB_SEPOLIA }),
        )
        .await;
        assert_eq!(exit, 0);
        // Other code deploys at another address, as a new verifier build
        // does; the bridge does not look inside it.
        let (boc, exit) = owner_call(
            &bridge,
            &boc,
            "setL2VerifierCode",
            json!({ "code": light_client_code() }),
        )
        .await;
        assert_eq!(exit, 0);
        let redeploy = |parent: u64| json!({ "l2ChainId": ARB_SEPOLIA, "parentChainId": parent, "rollup": ROLLUP });
        let (_, exit) = owner_call(&bridge, &boc, "deployL2Verifier", redeploy(1)).await;
        assert_eq!(
            exit, ERR_PARENT_OWNER_ANCHORS_ENABLED,
            "the owner still anchors Ethereum mainnet"
        );
        let (_, exit) = owner_call(&bridge, &boc, "deployL2Verifier", redeploy(SEPOLIA)).await;
        assert_eq!(exit, 0, "a parent the owner no longer anchors");
    }
}
