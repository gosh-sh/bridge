//! Per-chain light client discovery for deposit and anchor senders.
use serde_json::json;

use crate::{AckiNackiError, ExtendedAddress, IAckiNacki, Result};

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
