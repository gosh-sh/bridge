//! Validate both deposit signing roles, including a light client deployed
//! after the daemon starts.
use std::sync::Arc;

use acki_nacki_interface::{
    account_watch::{AccountWatch, Verdict},
    bridge::{bridge_owner, light_client_owner, registered_light_clients},
    ExtendedAddress, IAckiNacki,
};
use alloy::primitives::U256;
use serde_json::{json, Value};
use tracing::{error, warn};
use tvm_client::abi::Abi;

use crate::{metrics as prom, RelayerError};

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
    /// The accounts the check found missing, and its failures in a row.
    watch: AccountWatch,
}

/// What a check that fails at start does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartCheck {
    /// Any failure is an error: `finalize-one`.
    MustPass,
    /// An account that is missing, or whose state the node cannot read now,
    /// is logged and the check is returned: the daemon checks again before
    /// every send and signs nothing until a check passes. Any other failure
    /// is an error.
    RetryBeforeSends,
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
        start: StartCheck,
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
            watch: AccountWatch::new(),
        };
        match check.verify().await {
            Ok(()) => {},
            Err(RelayerError::An(error)) if start == StartCheck::RetryBeforeSends => warn!(
                %error,
                "the sender check did not pass at start; it runs again before every send, and \
                 nothing is signed until it passes"
            ),
            Err(e) => return Err(e),
        }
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

    fn reject_owner(&self, owner: [u8; 32], label: String) -> Result<(), RelayerError> {
        for (role, key) in [
            ("AN_KEYS_PATH", self.sender),
            ("wallet custodian", self.wallet),
        ] {
            if Some(owner) == key {
                return Err(RelayerError::OwnerKey {
                    role,
                    owner: label,
                });
            }
        }
        Ok(())
    }

    /// Check both signing roles against the owners of the bridge and of
    /// every light client it registers. A failure signs nothing; one on an
    /// account that has stayed missing while its thread moved on becomes
    /// [`RelayerError::AccountGone`], which stops the daemon.
    pub(crate) async fn verify(&self) -> Result<(), RelayerError> {
        let result = match self.verify_once().await {
            Ok(()) => {
                self.watch.passed();
                Ok(())
            },
            Err(e) if e.stops_daemon() => Err(e),
            Err(e) => {
                let account = match &e {
                    RelayerError::An(account) => Some(account),
                    _ => None,
                };
                match self.watch.failed(account) {
                    Verdict::Retry => Err(e),
                    Verdict::Gone(why) => {
                        error!(%why, "an account the sender check reads is gone; stopping");
                        Err(RelayerError::AccountGone(why))
                    },
                }
            },
        };
        prom::set_sender_check_failures(self.watch.failures_in_row());
        result
    }

    async fn verify_once(&self) -> Result<(), RelayerError> {
        self.reject_owner(
            bridge_owner(self.client.as_ref(), &self.bridge).await?,
            format!("eccBridge owner key at {}", self.bridge),
        )?;
        // The receipt does not authenticate the witness's chain ID.
        let parent = self.configured_parent().await?;
        for (chain, address) in
            registered_light_clients(self.client.as_ref(), &self.bridge, parent).await?
        {
            let owner =
                light_client_owner(self.client.as_ref(), &address.to_string(), Some(chain)).await?;
            self.reject_owner(
                owner.key,
                format!("EthBeaconLightClient owner key {}", owner.location),
            )?;
        }
        Ok(())
    }

    async fn configured_parent(&self) -> Result<Option<u64>, RelayerError> {
        if self.chain_id == deposit_chain_ids::CHAIN_ID_SEPOLIA {
            return Ok(None);
        }
        let output = self
            .client
            .run_getter(
                &self.bridge.to_string(),
                "getL2Verifier",
                json!({"l2ChainId":self.chain_id.to_string()}),
            )
            .await
            .map_err(|e| e.naming_account(|| format!("eccBridge at {}", self.bridge)))?;
        let parent = output["parentChainId"]
            .as_str()
            .and_then(|s| s.parse::<U256>().ok())
            .and_then(|n| u64::try_from(n).ok());
        match (output["verifier"].as_str(), parent) {
            // Deployments can install the parent client before the verifier.
            (Some(""), Some(0)) => Ok(None),
            (Some(verifier), Some(id)) if id != 0 && verifier.starts_with("0:") => {
                ExtendedAddress::from_legacy(verifier, None)?;
                Ok(Some(id))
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

    /// A Sepolia check whose bridge at `11::11` registers the light client
    /// at `11::22` for chain 11155111; the owners' keys are 1 and 2.
    fn sepolia_bridge() -> (Arc<MockAckiNacki>, ExtendedAddress, String) {
        let client = Arc::new(MockAckiNacki::new());
        let bridge = ExtendedAddress::from_legacy(&"11".repeat(32), None).unwrap();
        let lc = format!("{}::{}", bridge.dapp_id(), "22".repeat(32));
        let addr = bridge.to_string();
        client.set_getter(&addr, "getOwnerPubkey", json!({}), json!({"value0":"1"}));
        for (id, value) in [
            ("1", String::new()),
            ("11155111", format!("0:{}", "22".repeat(32))),
            ("560048", String::new()),
        ] {
            client.set_getter(
                &addr,
                "getLightClient",
                json!({"l1ChainId":id}),
                json!({"value0":value}),
            );
        }
        client.set_getter(&lc, "getConfig", json!({}), json!({"ownerPubkey":"2"}));
        (client, bridge, lc)
    }

    fn start(
        client: &Arc<MockAckiNacki>,
        bridge: &ExtendedAddress,
        start: StartCheck,
    ) -> impl std::future::Future<Output = Result<SenderCheck, RelayerError>> {
        SenderCheck::start(
            client.clone(),
            bridge.clone(),
            deposit_chain_ids::CHAIN_ID_SEPOLIA,
            Some([9; 32]),
            None,
            start,
        )
    }

    /// The daemon starts while an account is missing or its state cannot be
    /// read now, and checks again before every send; `finalize-one` does
    /// not start. A failure that tells nothing about the account stops both,
    /// as before.
    #[tokio::test]
    async fn only_the_daemon_starts_while_an_account_cannot_be_read() {
        use acki_nacki_interface::MockAccountError;

        let (client, bridge, lc) = sepolia_bridge();
        for (address, error, daemon_starts) in [
            (
                lc.clone(),
                MockAccountError::NotFound {
                    thread_id: "00ab".into(),
                    height: 7,
                },
                true,
            ),
            (bridge.to_string(), MockAccountError::Unavailable, true),
            (lc.clone(), MockAccountError::Unknown, false),
        ] {
            client.set_account_error(&address, Some(error.clone()));
            let refused = start(&client, &bridge, StartCheck::MustPass)
                .await
                .err()
                .unwrap();
            assert!(!refused.stops_daemon(), "{refused}");
            let daemon = start(&client, &bridge, StartCheck::RetryBeforeSends).await;
            assert_eq!(daemon.is_ok(), daemon_starts, "{error:?}");
            client.set_account_error(&address, None);
        }
        assert!(start(&client, &bridge, StartCheck::MustPass).await.is_ok());
    }

    /// A state the node cannot read now, or a read that tells nothing about
    /// the account (a BK of an earlier release answers every failure with a
    /// bare 404), is retried for as long as it lasts; a missing account until
    /// its thread moves on.
    #[tokio::test]
    async fn the_check_stops_only_on_an_account_that_stays_missing() {
        use acki_nacki_interface::{account_watch::ABSENT_FOR_BLOCKS, MockAccountError};

        let (client, bridge, lc) = sepolia_bridge();
        let check = start(&client, &bridge, StartCheck::MustPass).await.unwrap();
        for (address, error) in [
            (bridge.to_string(), MockAccountError::Unavailable),
            (lc.clone(), MockAccountError::Unknown),
        ] {
            client.set_account_error(&address, Some(error));
            for _ in 0..30 {
                assert!(!check.verify().await.unwrap_err().stops_daemon());
            }
            client.set_account_error(&address, None);
            check.verify().await.unwrap();
        }
        let missing = |height| {
            Some(MockAccountError::NotFound {
                thread_id: "00ab".into(),
                height,
            })
        };
        client.set_account_error(&bridge.to_string(), missing(100));
        let error = check.verify().await.unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "eccBridge at {bridge} does not exist in thread 00ab at height 100"
            )),
            "{error}"
        );
        client.set_account_error(&bridge.to_string(), missing(100 + ABSENT_FOR_BLOCKS - 1));
        assert!(!check.verify().await.unwrap_err().stops_daemon());
        client.set_account_error(&bridge.to_string(), missing(100 + ABSENT_FOR_BLOCKS));
        assert!(matches!(
            check.verify().await,
            Err(RelayerError::AccountGone(why)) if why.contains("moved from height 100 to 1100")
        ));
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
            let start = || {
                SenderCheck::start(
                    client.clone(),
                    bridge.clone(),
                    l2,
                    Some([0xab; 32]),
                    None,
                    StartCheck::MustPass,
                )
            };
            let location = format!("chain {parent} ({}::{})", bridge.dapp_id(), "22".repeat(32));
            assert!(
                matches!(start().await, Err(RelayerError::OwnerKey { owner, .. }) if owner.contains(&location))
            );
            client.set_getter(&addr, "getL2Verifier", params, json!({"parentChainId":"0"}));
            assert!(matches!(start().await, Err(RelayerError::Other(_))));
        }
    }
}
