//! Validate both deposit signing roles, including a light client deployed
//! after the daemon starts.
use std::sync::Arc;

use acki_nacki_interface::{bridge::light_client_address, ExtendedAddress, IAckiNacki};
use alloy::primitives::U256;
use serde_json::{json, Value};
use tvm_client::abi::Abi;

use crate::RelayerError;

/// The same SDK client reads the bridge and its light client's configuration.
/// Only add the getter to the bridge ABI, leaving its storage layout intact.
pub fn deposit_client_abi() -> Abi {
    let mut bridge: Value = serde_json::from_str(crate::BRIDGE_ABI_JSON).unwrap();
    let lc: Value = serde_json::from_str(include_str!(
        "../../../contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient.abi.json"
    ))
    .unwrap();
    let config = lc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "getConfig")
        .unwrap();
    bridge["functions"]
        .as_array_mut()
        .unwrap()
        .push(config.clone());
    acki_nacki_interface::bridge::sender_abi(bridge, &[
        "getConfig",
        "getOwnerPubkey",
        "getLightClient",
        "getL2Verifier",
        "getTokenDepositConfig",
        "getTokenWithdrawalConfig",
        "isAcceptedBlockHash",
        "finalizeDeposit",
    ])
}

pub struct SenderCheck {
    client: Arc<dyn IAckiNacki>,
    bridge: ExtendedAddress,
    chain_id: u64,
    sender: Option<[u8; 32]>,
    wallet: Option<[u8; 32]>,
}

impl SenderCheck {
    /// Check the loaded signers before startup and retain them for subsequent
    /// sends.
    pub async fn start(
        client: Arc<dyn IAckiNacki>,
        bridge: ExtendedAddress,
        chain_id: u64,
        sender: Option<[u8; 32]>,
        wallet: Option<&str>,
    ) -> Result<Self, RelayerError> {
        if !deposit_chain_ids::is_supported_deposit_chain(chain_id) {
            return Err(RelayerError::other(format!(
                "unsupported deposit chain {chain_id}, expected one of {}",
                deposit_chain_ids::supported_deposit_chains_display()
            )));
        }
        let wallet = wallet
            .map(|s| {
                hex::decode(s)
                    .ok()
                    .and_then(|b| b.try_into().ok())
                    .ok_or_else(|| RelayerError::other("invalid custodian public key"))
            })
            .transpose()?;
        let check = Self {
            client,
            bridge,
            chain_id,
            sender,
            wallet,
        };
        check.verify().await?;
        Ok(check)
    }

    pub(crate) fn require_chain(&self, chain_id: u64) -> Result<(), RelayerError> {
        if chain_id != self.chain_id {
            return Err(RelayerError::other(format!(
                "deposit chain {chain_id} differs from the checked sender chain {}",
                self.chain_id
            )));
        }
        Ok(())
    }

    fn reject_owner(&self, value: &Value, contract: &'static str) -> Result<(), RelayerError> {
        let owner = value
            .as_str()
            .and_then(|s| s.parse::<U256>().ok())
            .filter(|n| !n.is_zero())
            .ok_or_else(|| RelayerError::other(format!("invalid {contract} owner pubkey")))?
            .to_be_bytes::<32>();
        for (role, key) in [
            ("AN_KEYS_PATH", self.sender),
            ("wallet custodian", self.wallet),
        ] {
            if Some(owner) == key {
                return Err(RelayerError::OwnerKey {
                    role,
                    contract,
                });
            }
        }
        Ok(())
    }

    pub(crate) async fn verify(&self) -> Result<(), RelayerError> {
        let output = self
            .client
            .run_getter(&self.bridge.to_string(), "getOwnerPubkey", json!({}))
            .await?;
        self.reject_owner(&output["value0"], "eccBridge")?;
        // The receipt does not authenticate the witness's chain ID. Check
        // every L1 known to EthBeaconLightClient._beaconGenesisTime, even
        // when the witness points at a different supported network.
        let parent = self.parent_chain().await?;
        self.check_light_client(parent).await?;
        for chain in [1, deposit_chain_ids::CHAIN_ID_SEPOLIA, 560_048] {
            if chain != parent {
                self.check_light_client(chain).await?;
            }
        }
        Ok(())
    }

    async fn check_light_client(&self, parent: u64) -> Result<(), RelayerError> {
        let Some(address) =
            light_client_address(self.client.as_ref(), &self.bridge, parent).await?
        else {
            return Ok(());
        };
        let config = self
            .client
            .run_getter(&address.to_string(), "getConfig", json!({}))
            .await?;
        self.reject_owner(&config["ownerPubkey"], "EthBeaconLightClient")
    }

    async fn parent_chain(&self) -> Result<u64, RelayerError> {
        use deposit_chain_ids::{CHAIN_ID_ARBITRUM_SEPOLIA, CHAIN_ID_SEPOLIA};
        if self.chain_id == CHAIN_ID_SEPOLIA {
            return Ok(self.chain_id);
        }
        let output = self
            .client
            .run_getter(
                &self.bridge.to_string(),
                "getL2Verifier",
                json!({"l2ChainId":self.chain_id.to_string()}),
            )
            .await?;
        let parent = output["parentChainId"]
            .as_str()
            .and_then(|s| s.parse::<U256>().ok())
            .and_then(|n| u64::try_from(n).ok());
        match (output["verifier"].as_str(), parent) {
            // Deployments can install the parent client before the verifier.
            // All supported production L2s settle on Ethereum mainnet.
            (Some(""), Some(0)) => Ok(if self.chain_id == CHAIN_ID_ARBITRUM_SEPOLIA {
                CHAIN_ID_SEPOLIA
            } else {
                1
            }),
            (Some(verifier), Some(id)) if id != 0 && verifier.starts_with("0:") => {
                ExtendedAddress::from_legacy(verifier, None)?;
                Ok(id)
            },
            _ => Err(RelayerError::other(
                "invalid eccBridge.getL2Verifier response",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use acki_nacki_interface::MockAckiNacki;
    use tvm_client::abi::{encode_message, CallSet, ParamsOfEncodeMessage, Signer};

    use super::*;

    #[tokio::test]
    async fn sender_abi_can_read_both_owners_but_cannot_rotate_them() {
        let ctx = crate::voucher::offline_context().unwrap();
        for (function, input, allowed) in [
            ("getOwnerPubkey", json!({}), true),
            ("getConfig", json!({}), true),
            ("getLightClient", json!({"l1ChainId":"11155111"}), true),
            ("getL2Verifier", json!({"l2ChainId":"421614"}), true),
            ("setPubkey", json!({"pubkey":"1"}), false),
        ] {
            let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
                abi: deposit_client_abi(),
                address: Some(format!("0:{}", "11".repeat(32))),
                call_set: Some(CallSet {
                    function_name: function.to_string(),
                    header: None,
                    input: Some(input),
                }),
                signer: Signer::None,
                ..Default::default()
            })
            .await;
            assert_eq!(encoded.is_ok(), allowed, "{function}: {:?}", encoded.err());
        }
    }

    #[tokio::test]
    async fn parent_client_is_checked_before_verifier_deployment() {
        let bridge = ExtendedAddress::from_legacy(&"11".repeat(32), None).unwrap();
        let client = Arc::new(MockAckiNacki::new());
        let addr = bridge.to_string();
        client.set_getter(&addr, "getOwnerPubkey", json!({}), json!({"value0":"1"}));
        for l1 in ["1", "11155111", "560048"] {
            client.set_getter(
                &addr,
                "getLightClient",
                json!({"l1ChainId":l1}),
                json!({"value0":""}),
            );
        }
        for (l2, parent) in [(421614u64, "11155111"), (42161, "1")] {
            let params = json!({"l2ChainId":l2.to_string()});
            client.set_getter(
                &addr,
                "getL2Verifier",
                params.clone(),
                json!({"verifier":"","parentChainId":"0"}),
            );
            client.set_getter(
                &addr,
                "getLightClient",
                json!({"l1ChainId":parent}),
                json!({"value0":format!("0:{}", "22".repeat(32))}),
            );
            client.set_getter(
                &format!("{}::{}", bridge.dapp_id(), "22".repeat(32)),
                "getConfig",
                json!({}),
                json!({"ownerPubkey":format!("0x{}", "ab".repeat(32))}),
            );
            let start =
                || SenderCheck::start(client.clone(), bridge.clone(), l2, Some([0xab; 32]), None);
            assert!(matches!(start().await, Err(RelayerError::OwnerKey { .. })));
            client.set_getter(&addr, "getL2Verifier", params, json!({"parentChainId":"0"}));
            assert!(matches!(start().await, Err(RelayerError::Other(_))));
        }
    }
}
