//! Off-chain derivation of a deposit's `DepositVoucher` address.
//!
//! `eccBridge.finalizeDeposit` deploys one voucher per deposit at the
//! address of
//! `StateInit { code: _depositVoucherCode, data: { _depositHash } }`, where
//! `_depositHash = tvm.hash(abi.encode(depositId, contractAddr, dappId,
//! chainId))` and `dappId` is pinned to 0. An active account at that address
//! means the voucher constructor ran, i.e. the deposit was finalized.

use std::sync::Arc;

use acki_nacki_interface::{ExtendedAddress, IAckiNacki};
use alloy::primitives::U256;
use serde_json::json;
use tvm_client::{
    abi::{
        decode_account_data, encode_boc as abi_encode_boc, encode_initial_data, Abi, AbiParam,
        ParamsOfAbiEncodeBoc, ParamsOfDecodeAccountData, ParamsOfEncodeInitialData,
    },
    boc::{encode_state_init, get_boc_hash, ParamsOfEncodeStateInit, ParamsOfGetBocHash},
    ClientConfig, ClientContext,
};

use crate::error::RelayerError;

/// ABI of the `DepositVoucher` the bridge deploys; only its storage layout is
/// used.
const VOUCHER_ABI: &str =
    include_str!("../../../contracts/an/0.81.0_compiled/exchange/DepositVoucher.abi.json");

/// The bridge storage layout decoded by this build's embedded ABI.
/// Getter compatibility alone does not make another storage layout readable.
pub const BRIDGE_STORAGE_VERSION: &str = "1.25.0";

/// Check the deployed layout before reading storage or sending a deposit.
/// An unreadable version propagates as a read error; a different layout stops
/// the daemon and requires a coordinated bridge/relayer upgrade.
pub async fn require_bridge_storage_version<C: IAckiNacki>(
    client: &C,
    bridge: &ExtendedAddress,
) -> Result<(), RelayerError> {
    let answer = client
        .run_getter(&bridge.to_string(), "getVersion", json!({}))
        .await?;
    if answer.get("value0").and_then(serde_json::Value::as_str) != Some(BRIDGE_STORAGE_VERSION)
        || answer.get("value1").and_then(serde_json::Value::as_str) != Some("eccBridge")
    {
        return Err(RelayerError::BridgeStorageVersion(format!(
            "{bridge} getVersion answered {answer}; this deposit-relayer requires eccBridge \
             {BRIDGE_STORAGE_VERSION} storage. Stop deposits and install bridge and relayer \
             binaries from the same commit before resuming"
        )));
    }
    Ok(())
}

/// Proof-bound deposit identity, as `finalizeDeposit` hashes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DepositIdentity {
    pub deposit_id: U256,
    pub contract_addr: U256,
    pub chain_id: U256,
}

fn err(what: &str, e: impl std::fmt::Display) -> RelayerError {
    RelayerError::other(format!("voucher address: {what}: {e}"))
}

fn uint(v: U256) -> String {
    format!("0x{v:064x}")
}

/// Offline tvm_client context for the ABI/BOC helpers; no network is used.
pub fn offline_context() -> Result<Arc<ClientContext>, RelayerError> {
    ClientContext::new(ClientConfig::default())
        .map(Arc::new)
        .map_err(|e| err("client context", e))
}

/// `tvm.hash(abi.encode(depositId, contractAddr, 0, chainId))`.
pub fn deposit_hash(ctx: &Arc<ClientContext>, id: &DepositIdentity) -> Result<U256, RelayerError> {
    let param = |name: &str| AbiParam {
        name: name.to_string(),
        param_type: "uint256".to_string(),
        ..Default::default()
    };
    let encoded = abi_encode_boc(ctx.clone(), ParamsOfAbiEncodeBoc {
        params: vec![param("a"), param("b"), param("c"), param("d")],
        data: json!({
            "a": uint(id.deposit_id),
            "b": uint(id.contract_addr),
            "c": uint(U256::ZERO),
            "d": uint(id.chain_id),
        }),
        boc_cache: None,
    })
    .map_err(|e| err("abi.encode", e))?;
    let hash = get_boc_hash(ctx.clone(), ParamsOfGetBocHash {
        boc: encoded.boc,
    })
    .map_err(|e| err("hash", e))?
    .hash;
    hash.parse::<U256>()
        .or_else(|_| U256::from_str_radix(&hash, 16))
        .map_err(|e| err("hash hex", e))
}

/// Account id (64 hex chars, no workchain) of the voucher `voucher_code`
/// deploys for `id`.
pub fn voucher_account_id(
    ctx: &Arc<ClientContext>,
    voucher_code: &str,
    id: &DepositIdentity,
) -> Result<String, RelayerError> {
    voucher_account_id_with_abi(ctx, voucher_code, id, VOUCHER_ABI)
}

fn voucher_account_id_with_abi(
    ctx: &Arc<ClientContext>,
    voucher_code: &str,
    id: &DepositIdentity,
    voucher_abi: &str,
) -> Result<String, RelayerError> {
    let data = encode_initial_data(ctx.clone(), ParamsOfEncodeInitialData {
        abi: Abi::Json(voucher_abi.to_string()),
        // The bridge deploys with no pubkey.
        initial_data: Some(json!({
            "_pubkey": uint(U256::ZERO),
            "_depositHash": uint(deposit_hash(ctx, id)?),
        })),
        initial_pubkey: None,
        boc_cache: None,
    })
    .map_err(|e| err("initial data", e))?
    .data;
    let state_init = encode_state_init(ctx.clone(), ParamsOfEncodeStateInit {
        code: Some(voucher_code.to_string()),
        data: Some(data),
        ..Default::default()
    })
    .map_err(|e| err("state init", e))?
    .state_init;
    Ok(get_boc_hash(ctx.clone(), ParamsOfGetBocHash {
        boc: state_init,
    })
    .map_err(|e| err("state init hash", e))?
    .hash)
}

/// `_depositVoucherCode` out of the bridge's account data (base64 BOC).
pub fn voucher_code_from_bridge_data(
    ctx: &Arc<ClientContext>,
    bridge_abi: &Abi,
    bridge_data: &str,
) -> Result<String, RelayerError> {
    let decoded = decode_account_data(ctx.clone(), ParamsOfDecodeAccountData {
        abi: bridge_abi.clone(),
        data: bridge_data.to_string(),
        allow_partial: true,
    })
    .map_err(|e| err("decode bridge data", e))?
    .data;
    decoded
        .get("_depositVoucherCode")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| err("bridge data", "no _depositVoucherCode field"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_version_matches_the_shipped_bridge() {
        let source = include_str!("../../../contracts/an/exchange/eccBridge.sol");
        assert!(source.contains(&format!(
            "string constant version = \"{BRIDGE_STORAGE_VERSION}\";"
        )));
    }

    #[tokio::test]
    async fn incompatible_and_unreadable_versions_are_refused() {
        use acki_nacki_interface::MockAckiNacki;

        let client = MockAckiNacki::new();
        let bridge =
            ExtendedAddress::parse(&format!("{}::{}", "1a".repeat(32), "1a".repeat(32))).unwrap();
        for answer in [
            json!({"value0": "1.24.0", "value1": "eccBridge"}),
            json!({"value0": "1.26.0", "value1": "eccBridge"}),
            json!({"value0": BRIDGE_STORAGE_VERSION, "value1": "another contract"}),
            json!({"value0": BRIDGE_STORAGE_VERSION}),
            json!({"value0": 124, "value1": "eccBridge"}),
            json!(null),
        ] {
            client.set_getter(&bridge.to_string(), "getVersion", json!({}), answer);
            let err = require_bridge_storage_version(&client, &bridge)
                .await
                .unwrap_err();
            assert!(matches!(&err, RelayerError::BridgeStorageVersion(_)));
            assert!(err.stops_daemon());
        }
        client.set_getter(
            &bridge.to_string(),
            "getVersion",
            json!({}),
            json!({"value0": BRIDGE_STORAGE_VERSION, "value1": "eccBridge"}),
        );
        require_bridge_storage_version(&client, &bridge)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_failed_version_read_is_propagated_without_sending() {
        let client = acki_nacki_interface::MockAckiNacki::new();
        let bridge =
            ExtendedAddress::parse(&format!("{}::{}", "1a".repeat(32), "1a".repeat(32))).unwrap();
        assert!(matches!(
            require_bridge_storage_version(&client, &bridge).await,
            Err(RelayerError::An(_))
        ));
        assert_eq!(client.transaction_count(), 0);
    }

    /// Shellnet, 2026-10-12: the voucher `finalizeDeposit` tx `4b722bbe…`
    /// deployed. Code is the voucher account's own (hash `bd44b82a…`); the
    /// identity is decoded from its constructor message `9aa9755e…`.
    const SHELLNET_VOUCHER_CODE: &str = include_str!("../tests/fixtures/deposit_voucher_code.b64");
    const SHELLNET_VOUCHER: &str =
        "ffd5c4e7770b73e67ad8a44c828c0d2ee2e642cbbff53096ffd0c68ed0f9a80e";

    fn shellnet_identity() -> DepositIdentity {
        DepositIdentity {
            deposit_id: U256::from(DEPOSIT_ID),
            contract_addr: U256::from_str_radix(CONTRACT_ADDR, 16).unwrap(),
            chain_id: U256::from(CHAIN_ID),
        }
    }

    const DEPOSIT_ID: u64 = 1;
    const CONTRACT_ADDR: &str = "32b9e87acaa1ad7d61a81f93dd9d525f64ff4f38";
    const CHAIN_ID: u64 = 11_155_111; // Sepolia

    #[test]
    fn reproduces_a_shellnet_voucher_address() {
        let ctx = offline_context().unwrap();
        let got = voucher_account_id_with_abi(
            &ctx,
            SHELLNET_VOUCHER_CODE.trim(),
            &shellnet_identity(),
            include_str!("../tests/fixtures/deposit_voucher_legacy.abi.json"),
        )
        .unwrap();
        assert_eq!(got, SHELLNET_VOUCHER);
    }

    #[test]
    fn current_voucher_matches_the_compiled_bridge_state_init() {
        // Independent oracle: eccBridge's abi.encodeStateInit via the existing
        // TVM testVoucher hook, deposit 1, the shellnet identity, current code.
        let code = include_str!("../tests/fixtures/deposit_voucher_1_7_code.b64").trim();
        let ctx = offline_context().unwrap();
        let got = voucher_account_id(&ctx, code, &shellnet_identity()).unwrap();
        assert_eq!(
            got,
            "6d180c8d86e385dd34d6ea4ef65dc8b597c245731c16a134b3397bd2f583fff0"
        );
    }

    #[test]
    fn identity_changes_the_address() {
        let ctx = offline_context().unwrap();
        let mut other = shellnet_identity();
        other.chain_id += U256::from(1u8);
        let a = voucher_account_id(&ctx, SHELLNET_VOUCHER_CODE.trim(), &shellnet_identity());
        let b = voucher_account_id(&ctx, SHELLNET_VOUCHER_CODE.trim(), &other);
        assert_ne!(a.unwrap(), b.unwrap());
    }
}
