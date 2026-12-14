//! Per-chain light client discovery for deposit and anchor senders.
use serde_json::json;

use crate::{AckiNackiError, ExtendedAddress, IAckiNacki, Result};

/// Resolve every network in EthBeaconLightClient._beaconGenesisTime and
/// any additional parent named by the L2 verifier. A service key must be
/// unprivileged across the bridge, even when it follows only one network.
pub async fn registered_light_clients(
    client: &dyn IAckiNacki,
    bridge: &ExtendedAddress,
    parent: Option<u64>,
) -> Result<Vec<(u64, ExtendedAddress)>> {
    let mut clients = Vec::new();
    let chains = [1, 11_155_111, 560_048];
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
/// never let a sender skip the light client's owner check.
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
        .await?;
    match output["value0"].as_str() {
        Some("") => Ok(None),
        Some(account) if account.starts_with("0:") => {
            let address = ExtendedAddress::from_legacy(account, Some(bridge.dapp_id()))?;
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
