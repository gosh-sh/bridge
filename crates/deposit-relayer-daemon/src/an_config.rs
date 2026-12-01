//! Acki Nacki endpoint configuration for live submission.
//!
//! Holds the GraphQL endpoint used by [`acki_nacki_interface::TvmAckiNacki`],
//! the AN-side `TokenBridge` address, and the relayer's signing account. Used
//! by [`crate::submitter::AnInterfaceSubmitter`] when the daemon runs without
//! `--dry-run` and [`AnConfig::is_live_submit_ready`] is satisfied.
//!
//! The old REST-based reachability probe (`/v2/bk_set` on port 8600) was
//! removed on 2026-07-30: the endpoint has been internal-only on public
//! shellnet since AN v0.16.3 (2026-06-16), and `deposit-relayer-daemon`
//! never consumed the BK set for anything cryptographic — the probe was
//! purely cosmetic reachability metadata.

use std::sync::Arc;

use acki_nacki_interface::ExtendedAddress;
use serde::{Deserialize, Serialize};
use tvm_client::{abi::Abi, net::NetworkConfig, ClientConfig, ClientContext};

use crate::{error::RelayerError, submitter::AnSubmitConfig};

/// The ABI of the AN-side bridge (`eccBridge`, `USDCBridge.abi.json`),
/// built in: the same copy the CLI uses, kept in sync with the contract by
/// `scripts/check_bridge_abi_in_sync.sh`. No ABI is read from a file at
/// runtime (bridge-audit#132).
pub const BRIDGE_ABI_JSON: &str = include_str!("../../ackinacki-bridge/abi/USDCBridge.abi.json");

/// The built-in bridge ABI as `tvm_client` wants it.
pub fn bridge_abi() -> Abi {
    Abi::Json(BRIDGE_ABI_JSON.to_string())
}

fn default_confirm_timeout_secs() -> u64 {
    60
}

/// Endpoint + account configuration for the Acki Nacki side of the bridge.
///
/// Loadable from a JSON file (`AnConfig::from_file`) or constructed directly;
/// the CLI also exposes the fields as flags / env vars.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnConfig {
    /// tvm_client 3.0 endpoint (e.g. `http://127.0.0.1:11000/graphql`).
    /// The host must serve GraphQL *and* `/v2/messages`; a gateway that
    /// only answers `/graphql` cannot `send_message`. Required for live
    /// submission.
    #[serde(default)]
    pub graphql_url: String,
    /// Path to the relayer's tvm-cli keys JSON (signer for `finalizeDeposit`).
    #[serde(default)]
    pub keys_path: String,
    /// AN-side bridge contract in SDK 3.0 `dapp_id::account_id` form.
    #[serde(default)]
    pub token_bridge: String,
    /// Relayer signer account in SDK 3.0 `dapp_id::account_id` form.
    #[serde(default)]
    pub sender: String,
    /// Seconds to wait for a finalize tx to confirm.
    #[serde(default = "default_confirm_timeout_secs")]
    pub confirm_timeout_secs: u64,
    /// The operator's `UpdateCustodianMultisigWallet` (1.x) or
    /// `UpdateCustodianMultisigWallet_v2` (2.x), of one custodian,
    /// that sends `finalizeDeposit` for a deposit an external message cannot
    /// carry, in `dapp_id::account_id` form. Empty: no wallet. Set together
    /// with `wallet_keys_path`.
    #[serde(default)]
    pub wallet: String,
    /// Path to the tvm-cli keys JSON of the wallet's custodian.
    #[serde(default)]
    pub wallet_keys_path: String,
}

impl Default for AnConfig {
    fn default() -> Self {
        Self {
            graphql_url: String::new(),
            keys_path: String::new(),
            token_bridge: String::new(),
            sender: String::new(),
            confirm_timeout_secs: default_confirm_timeout_secs(),
            wallet: String::new(),
            wallet_keys_path: String::new(),
        }
    }
}

impl AnConfig {
    /// Load from a JSON config file.
    pub fn from_file(path: impl AsRef<std::path::Path>) -> Result<Self, RelayerError> {
        let bytes = std::fs::read(path.as_ref())?;
        let cfg: AnConfig = serde_json::from_slice(&bytes)?;
        Ok(cfg)
    }

    /// Parse `token_bridge` as an SDK 3.0 extended address.
    pub fn token_bridge_address(&self) -> Result<ExtendedAddress, RelayerError> {
        if self.token_bridge.is_empty() {
            return Err(RelayerError::other(
                "token_bridge is required (dapp_id::account_id form)",
            ));
        }
        ExtendedAddress::parse(&self.token_bridge).map_err(RelayerError::from)
    }

    /// Parse `sender` as an SDK 3.0 extended address.
    pub fn sender_address(&self) -> Result<ExtendedAddress, RelayerError> {
        if self.sender.is_empty() {
            return Err(RelayerError::other(
                "sender is required (dapp_id::account_id form)",
            ));
        }
        ExtendedAddress::parse(&self.sender).map_err(RelayerError::from)
    }

    /// The operator's wallet and the path to its keys, when both are set.
    /// One without the other is an error; a wallet address that is not in
    /// `dapp_id::account_id` form too.
    pub fn wallet_settings(&self) -> Result<Option<(ExtendedAddress, String)>, RelayerError> {
        match (self.wallet.is_empty(), self.wallet_keys_path.is_empty()) {
            (true, true) => Ok(None),
            (false, false) => Ok(Some((
                ExtendedAddress::parse(&self.wallet).map_err(|e| {
                    RelayerError::other(format!(
                        "the wallet {} is not a dapp_id::account_id address: {e}",
                        self.wallet
                    ))
                })?,
                self.wallet_keys_path.clone(),
            ))),
            _ => Err(RelayerError::other(
                "the wallet and its keys are set together: --an-wallet with --an-wallet-keys",
            )),
        }
    }

    /// A `tvm_client` context for `graphql_url`, configured as the live
    /// client's: what the wallet path encodes, runs locally and sends with.
    /// Nothing is connected until a call needs the network.
    pub fn sdk_context(&self) -> Result<Arc<ClientContext>, RelayerError> {
        if self.graphql_url.is_empty() {
            return Err(RelayerError::other("the GraphQL endpoint is required"));
        }
        ClientContext::new(ClientConfig {
            network: NetworkConfig {
                endpoints: Some(vec![self.graphql_url.clone()]),
                sending_endpoint_count: 1,
                ..Default::default()
            },
            ..Default::default()
        })
        .map(Arc::new)
        .map_err(|e| RelayerError::AckiNacki(format!("tvm_client context: {e}")))
    }

    /// Whether the config has enough fields for live tvm_client submission.
    pub fn is_live_submit_ready(&self) -> bool {
        !self.graphql_url.is_empty()
            && !self.keys_path.is_empty()
            && !self.token_bridge.is_empty()
            && !self.sender.is_empty()
    }

    /// Produce the submitter configuration (maps `sender → from`).
    pub fn to_submit_config(&self) -> AnSubmitConfig {
        AnSubmitConfig {
            from: self.sender.clone(),
            token_bridge: self.token_bridge.clone(),
            confirm_timeout_secs: self.confirm_timeout_secs,
        }
    }

    /// Validate the GraphQL endpoint for live submission (QC-OFF-04).
    ///
    /// Production endpoints must use HTTPS unless loopback or
    /// `allow_insecure` is set.
    pub fn validate_live_graphql_endpoint(&self, allow_insecure: bool) -> Result<(), RelayerError> {
        if self.graphql_url.is_empty() {
            return Ok(());
        }
        let lower = self.graphql_url.to_ascii_lowercase();
        if lower.starts_with("https://") {
            return Ok(());
        }
        if lower.starts_with("http://127.0.0.1") || lower.starts_with("http://localhost") {
            return Ok(());
        }
        if allow_insecure {
            return Ok(());
        }
        Err(RelayerError::other(format!(
            "GraphQL URL must use HTTPS for live submit (got {}). \
             Local dev may use http://127.0.0.1; pass --allow-insecure-graphql to override.",
            self.graphql_url
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_empty_with_60s_timeout() {
        let cfg = AnConfig::default();
        assert!(cfg.graphql_url.is_empty());
        assert_eq!(cfg.confirm_timeout_secs, 60);
    }

    #[test]
    fn parses_from_json_with_partial_fields() {
        // Only the fields the operator cares about; the rest default.
        let dapp = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let bridge_acc = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let sender_acc = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let json = format!(
            r#"{{
            "graphql_url": "http://127.0.0.1:11000/graphql",
            "token_bridge": "{dapp}::{bridge_acc}",
            "sender": "{dapp}::{sender_acc}"
        }}"#
        );
        let cfg: AnConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.graphql_url, "http://127.0.0.1:11000/graphql");
        assert_eq!(cfg.token_bridge, format!("{dapp}::{bridge_acc}"));
        assert_eq!(cfg.confirm_timeout_secs, 60); // defaulted
    }

    #[test]
    fn to_submit_config_maps_sender_to_from() {
        let dapp = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let bridge = format!("{dapp}::{dapp}");
        let sender =
            format!("{dapp}::dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd");
        let cfg = AnConfig {
            token_bridge: bridge.clone(),
            sender: sender.clone(),
            confirm_timeout_secs: 7,
            ..AnConfig::default()
        };
        let sc = cfg.to_submit_config();
        assert_eq!(sc.from, sender);
        assert_eq!(sc.token_bridge, bridge);
        assert_eq!(sc.confirm_timeout_secs, 7);
    }

    #[test]
    fn the_built_in_bridge_abi_is_the_full_contract_abi() {
        let abi: serde_json::Value = serde_json::from_str(BRIDGE_ABI_JSON).unwrap();
        let functions: Vec<&str> = abi["functions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        assert!(functions.contains(&"finalizeDeposit"), "{functions:?}");
        assert!(functions.contains(&"isAcceptedBlockHash"), "{functions:?}");
        // The voucher check reads the bridge's storage layout.
        assert!(!abi["fields"].as_array().unwrap().is_empty());
        assert!(matches!(bridge_abi(), Abi::Json(_)));
    }

    #[test]
    fn the_wallet_and_its_keys_are_set_together() {
        let wallet = format!("{}::{}", "cc".repeat(32), "dd".repeat(32));
        let cfg = |wallet: &str, keys: &str| AnConfig {
            wallet: wallet.to_owned(),
            wallet_keys_path: keys.to_owned(),
            ..AnConfig::default()
        };
        assert!(cfg("", "").wallet_settings().unwrap().is_none());
        let (address, keys) = cfg(&wallet, "/keys.json")
            .wallet_settings()
            .unwrap()
            .unwrap();
        assert_eq!(address.to_string(), wallet);
        assert_eq!(keys, "/keys.json");
        assert!(cfg(&wallet, "").wallet_settings().is_err());
        assert!(cfg("", "/keys.json").wallet_settings().is_err());
        assert!(cfg("0:dd", "/keys.json").wallet_settings().is_err());
        // The wallet fields are optional in a config file.
        let parsed: AnConfig = serde_json::from_str("{}").unwrap();
        assert!(parsed.wallet_settings().unwrap().is_none());
    }

    #[test]
    fn the_sdk_context_needs_an_endpoint_and_connects_to_nothing_yet() {
        assert!(AnConfig::default().sdk_context().is_err());
        let cfg = AnConfig {
            graphql_url: "http://127.0.0.1:1/graphql".into(),
            ..AnConfig::default()
        };
        assert!(cfg.sdk_context().is_ok());
    }

    #[test]
    fn graphql_https_ok() {
        let cfg = AnConfig {
            graphql_url: "https://shellnet.ackinacki.org/graphql".into(),
            ..AnConfig::default()
        };
        assert!(cfg.validate_live_graphql_endpoint(false).is_ok());
    }

    #[test]
    fn graphql_http_rejected_without_override() {
        let cfg = AnConfig {
            graphql_url: "http://shellnet.ackinacki.org/graphql".into(),
            ..AnConfig::default()
        };
        assert!(cfg.validate_live_graphql_endpoint(false).is_err());
        assert!(cfg.validate_live_graphql_endpoint(true).is_ok());
    }

    #[test]
    fn graphql_loopback_http_allowed() {
        let cfg = AnConfig {
            graphql_url: "http://127.0.0.1:11000/graphql".into(),
            ..AnConfig::default()
        };
        assert!(cfg.validate_live_graphql_endpoint(false).is_ok());
    }
}
