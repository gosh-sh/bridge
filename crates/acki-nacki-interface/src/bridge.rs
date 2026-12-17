//! Per-chain light client discovery for deposit and anchor senders.
use alloy_primitives::U256;
use serde_json::{json, Value};

use crate::{AckiNackiError, ExtendedAddress, IAckiNacki, Result};

pub const BEACON_CHAIN_IDS: [u64; 3] = [1, 11_155_111, 560_048];

/// TVM uint256 getters use decimal or hexadecimal strings. The public
/// bytes in the signing key use big-endian order.
fn owner_pubkey(value: &Value, contract: &str) -> Result<[u8; 32]> {
    let owner = value
        .as_str()
        .and_then(|v| v.parse::<U256>().ok())
        .ok_or_else(|| {
            AckiNackiError::ContractError(format!("{contract} has a missing or invalid owner key"))
        })?;
    if owner.is_zero() {
        return Err(AckiNackiError::ContractError(format!(
            "{contract} has a zero owner key"
        )));
    }
    Ok(owner.to_be_bytes())
}

/// The bridge as a missing or unreadable account is named in messages.
fn bridge_account(bridge: &ExtendedAddress) -> String {
    format!("eccBridge at {bridge}")
}

pub async fn bridge_owner(client: &dyn IAckiNacki, bridge: &ExtendedAddress) -> Result<[u8; 32]> {
    let output = client
        .run_getter(&bridge.to_string(), "getOwnerPubkey", json!({}))
        .await
        .map_err(|e| e.naming_account(|| bridge_account(bridge)))?;
    owner_pubkey(&output["value0"], "eccBridge")
}

pub struct LightClientOwner {
    pub key: [u8; 32],
    pub location: String,
    pub config: Value,
}

/// The configured client may be read before its bridge or chain is known.
/// For registered clients prefer the bridge's chain ID, even if initialization
/// failed and the client still reports zero. A client without an account, or
/// whose state the node cannot read now, keeps that error, named after the
/// client and its chain.
pub async fn light_client_owner(
    client: &dyn IAckiNacki,
    address: &str,
    chain: Option<u64>,
) -> Result<LightClientOwner> {
    let location = |id: Option<u64>| match id {
        Some(id) => format!("for chain {id} ({address})"),
        None => format!("at {address}"),
    };
    let config = client
        .run_getter(address, "getConfig", json!({}))
        .await
        .map_err(|e| {
            if e.is_account_state() {
                e.naming_account(|| format!("light client {}", location(chain)))
            } else {
                AckiNackiError::ContractError(format!(
                    "cannot read light client {}: {e}",
                    location(chain)
                ))
            }
        })?;
    let chain = chain.or_else(|| {
        config["l1ChainId"]
            .as_str()?
            .parse::<U256>()
            .ok()?
            .try_into()
            .ok()
            .filter(|id| *id != 0)
    });
    let location = location(chain);
    let key = owner_pubkey(&config["ownerPubkey"], &format!("light client {location}"))?;
    Ok(LightClientOwner {
        key,
        location,
        config,
    })
}

/// Resolve every network in EthBeaconLightClient._beaconGenesisTime and
/// any additional parent named by the L2 verifier. A service key must be
/// unprivileged across the bridge, even when it follows only one network.
pub async fn registered_light_clients(
    client: &dyn IAckiNacki,
    bridge: &ExtendedAddress,
    parent: Option<u64>,
) -> Result<Vec<(u64, ExtendedAddress)>> {
    let mut clients = Vec::new();
    let chains = BEACON_CHAIN_IDS;
    for chain in chains
        .into_iter()
        .chain(parent.filter(|id| !chains.contains(id)))
    {
        if let Some(address) = light_client_address(client, bridge, chain).await? {
            clients.push((chain, address));
        }
    }
    Ok(clients)
}

/// The SDK renders addr_none as an empty string. A malformed reply must
/// never let a sender skip the light client's owner check. A bridge without
/// an account, or whose state the node cannot read now, keeps that error.
pub async fn light_client_address(
    client: &dyn IAckiNacki,
    bridge: &ExtendedAddress,
    chain_id: u64,
) -> Result<Option<ExtendedAddress>> {
    let output = client
        .run_getter(
            &bridge.to_string(),
            "getLightClient",
            json!({"l1ChainId":chain_id.to_string()}),
        )
        .await
        .map_err(|e| {
            if e.is_account_state() {
                e.naming_account(|| bridge_account(bridge))
            } else {
                AckiNackiError::ContractError(format!(
                    "getLightClient({chain_id}) at {bridge}: {e}"
                ))
            }
        })?;
    match output["value0"].as_str() {
        Some("") => Ok(None),
        Some(account) if account.starts_with("0:") => {
            let address =
                ExtendedAddress::from_legacy(account, Some(bridge.dapp_id())).map_err(|e| {
                    AckiNackiError::ContractError(format!(
                        "invalid getLightClient({chain_id}) address {account}: {e}"
                    ))
                })?;
            Ok((!address.account_id().bytes().all(|b| b == b'0')).then_some(address))
        },
        _ => Err(AckiNackiError::ContractError(format!(
            "invalid getLightClient({chain_id}) response: {output}"
        ))),
    }
}

/// Restrict the SDK's encoder to the calls a service needs. Retain the
/// compiled headers, events, storage layout and function signatures.
#[cfg(feature = "tvm-sdk")]
pub fn sender_abi(mut abi: serde_json::Value, allowed: &[&str]) -> tvm_client::abi::Abi {
    let functions = abi["functions"]
        .as_array_mut()
        .expect("compiled ABI functions");
    functions.retain(|f| {
        f["name"]
            .as_str()
            .is_some_and(|name| allowed.contains(&name))
    });
    assert_eq!(
        functions.len(),
        allowed.len(),
        "incomplete built-in sender ABI"
    );
    tvm_client::abi::Abi::Json(abi.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MockAckiNacki;

    fn bridge() -> ExtendedAddress {
        ExtendedAddress::from_legacy(&"11".repeat(32), None).unwrap()
    }

    fn register(client: &MockAckiNacki, chain: u64, reply: Value) {
        client.set_getter(
            &bridge().to_string(),
            "getLightClient",
            json!({"l1ChainId":chain.to_string()}),
            reply,
        );
    }

    #[tokio::test]
    async fn only_empty_or_zero_addresses_mean_no_light_client() {
        let client = MockAckiNacki::new();
        for address in [String::new(), format!("0:{}", "0".repeat(64))] {
            register(&client, 1, json!({"value0":address}));
            assert_eq!(
                light_client_address(&client, &bridge(), 1).await.unwrap(),
                None
            );
        }
        for output in [
            json!({}),
            json!({"value0":0}),
            json!({"value0":"0:01"}),
            json!({"value0":format!("0:{}", "g".repeat(64))}),
            json!({"value0":format!("-1:{}", "0".repeat(64))}),
        ] {
            register(&client, 1, output);
            assert!(light_client_address(&client, &bridge(), 1).await.is_err());
        }
    }

    #[tokio::test]
    async fn registered_clients_share_the_bridge_dapp_and_include_the_parent_once() {
        let client = MockAckiNacki::new();
        let address = |chain: u64| {
            ExtendedAddress::from_legacy(&format!("{chain:064x}"), Some(bridge().dapp_id()))
                .unwrap()
        };
        for id in BEACON_CHAIN_IDS {
            register(&client, id, json!({"value0":format!("0:{id:064x}")}));
        }
        let mut expected = BEACON_CHAIN_IDS.map(|id| (id, address(id))).to_vec();
        for parent in [None, Some(11_155_111)] {
            assert_eq!(
                registered_light_clients(&client, &bridge(), parent)
                    .await
                    .unwrap(),
                expected
            );
        }
        let error = registered_light_clients(&client, &bridge(), Some(42))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("getLightClient(42)"));
        register(&client, 42, json!({"value0":format!("0:{:064x}", 42)}));
        expected.push((42, address(42)));
        assert_eq!(
            registered_light_clients(&client, &bridge(), Some(42))
                .await
                .unwrap(),
            expected
        );
    }

    #[test]
    fn owner_keys_are_big_endian_nonzero_uint256_values() {
        let key = std::array::from_fn(|i| i as u8);
        for value in [
            json!(U256::from_be_bytes(key).to_string()),
            json!(format!("0x{}", hex::encode(key))),
        ] {
            assert_eq!(owner_pubkey(&value, "eccBridge").unwrap(), key);
        }
        for invalid in [
            json!(null),
            json!(""),
            json!("0"),
            json!("0x00"),
            json!("bad"),
            json!(format!("0x1{}", "0".repeat(64))),
        ] {
            assert!(owner_pubkey(&invalid, "eccBridge").is_err());
        }
    }

    #[tokio::test]
    async fn missing_accounts_keep_their_error_and_are_named_by_role() {
        let client = MockAckiNacki::new();
        let missing = || crate::MockAccountError::NotFound {
            thread_id: "00ab".into(),
            height: 7,
        };
        client.set_account_error(&bridge().to_string(), Some(missing()));
        let error = bridge_owner(&client, &bridge()).await.unwrap_err();
        assert!(matches!(error, AckiNackiError::AccountNotFound { .. }));
        assert_eq!(
            error.to_string(),
            format!(
                "eccBridge at {} does not exist in thread 00ab at height 7",
                bridge()
            )
        );
        let error = registered_light_clients(&client, &bridge(), None)
            .await
            .unwrap_err();
        assert!(error.to_string().starts_with("eccBridge at "), "{error}");
        assert!(matches!(error, AckiNackiError::AccountNotFound {
            height: Some(7),
            ..
        }));

        client.set_account_error(
            &bridge().to_string(),
            Some(crate::MockAccountError::Unavailable),
        );
        let error = light_client_address(&client, &bridge(), 1)
            .await
            .unwrap_err();
        assert!(matches!(error, AckiNackiError::StateUnavailable { .. }));

        // A failure that tells nothing about the account is a plain failure.
        client.set_account_error(
            &bridge().to_string(),
            Some(crate::MockAccountError::Unknown),
        );
        let error = light_client_address(&client, &bridge(), 1)
            .await
            .unwrap_err();
        assert!(matches!(error, AckiNackiError::ContractError(_)));

        let address = format!("{}::{}", bridge().dapp_id(), "ab".repeat(32));
        client.set_account_error(&address, Some(missing()));
        let error = light_client_owner(&client, &address, Some(560_048))
            .await
            .err()
            .unwrap();
        assert!(matches!(error, AckiNackiError::AccountNotFound { .. }));
        assert_eq!(
            error.to_string(),
            format!(
                "light client for chain 560048 ({address}) does not exist in thread 00ab at \
                 height 7"
            )
        );
    }

    #[tokio::test]
    async fn failed_owner_reads_identify_the_registered_chain_even_before_initialization() {
        let client = MockAckiNacki::new();
        let address = format!("{}::{}", bridge().dapp_id(), "ab".repeat(32));
        for reply in [
            None,
            Some(json!({"l1ChainId":"0","ownerPubkey":"0"})),
            Some(json!({})),
        ] {
            if let Some(output) = reply {
                client.set_getter(&address, "getConfig", json!({}), output);
            }
            let err = light_client_owner(&client, &address, Some(560_048))
                .await
                .err()
                .unwrap();
            assert!(err
                .to_string()
                .contains(&format!("chain 560048 ({address})")));
        }
    }
}
