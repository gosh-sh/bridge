//! The Acki Nacki contract ABIs, built into the binary (bridge-audit#132):
//! no `*_ABI_PATH` flag, no ABI file read at runtime. Each is the compiled
//! ABI of the contract the relayer talks to, the same copy the CLI builds
//! in; `scripts/check_lc_relayer_abis.py` checks that every function the
//! relayer calls is in it.

/// `EthBeaconLightClient`: `submitUpdate`, `submitRotate`, `submitAncestry`,
/// `rePushAnchor`, the owner calls and the getters.
pub const LIGHT_CLIENT_ABI_JSON: &str =
    include_str!("../../../contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient.abi.json");

/// The CLI's compiled eccBridge ABI supplies the relayers' read-only
/// getters and bridge-owner's flip. Each sender receives its own subset.
pub const BRIDGE_ABI_JSON: &str = include_str!("../../ackinacki-bridge/abi/USDCBridge.abi.json");

/// `ArbitrumBlockVerifier`: `proveBlock` and `getConfig`.
pub const ARBITRUM_VERIFIER_ABI_JSON: &str =
    include_str!("../../../contracts/an/0.81.1_compiled/exchange/ArbitrumBlockVerifier.abi.json");

#[cfg(feature = "live-submit")]
pub fn light_client_abi() -> tvm_client::abi::Abi {
    acki_nacki_interface::bridge::sender_abi(
        serde_json::from_str(LIGHT_CLIENT_ABI_JSON).unwrap(),
        &[
            "submitUpdate",
            "submitRotate",
            "submitAncestry",
            "rePushAnchor",
            "getConfig",
            "getGloasForkSlot",
            "getForkSchedule",
            "getCommitteeState",
            "getTrustState",
            "getHead",
            "nextRecoveryHash",
            "isAncestryAnchor",
            "isProvenExecutionBlockHash",
        ],
    )
}

#[cfg(feature = "live-submit")]
pub fn bridge_abi() -> tvm_client::abi::Abi {
    acki_nacki_interface::bridge::sender_abi(serde_json::from_str(BRIDGE_ABI_JSON).unwrap(), &[
        "getLightClient",
        "getOwnerPubkey",
        "getL2Verifier",
        "isAcceptedBlockHash",
    ])
}

#[cfg(feature = "live-submit")]
pub fn arbitrum_verifier_abi() -> tvm_client::abi::Abi {
    acki_nacki_interface::bridge::sender_abi(
        serde_json::from_str(ARBITRUM_VERIFIER_ABI_JSON).unwrap(),
        &["proveBlock", "getConfig"],
    )
}

/// The function names of one of the ABIs above.
pub fn function_names(abi_json: &str) -> Vec<String> {
    let abi: serde_json::Value = serde_json::from_str(abi_json).expect("built-in ABI is JSON");
    abi["functions"]
        .as_array()
        .map(|fns| {
            fns.iter()
                .filter_map(|f| f["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "live-submit")]
    #[test]
    fn relayer_clients_cannot_encode_owner_calls() {
        for abi in [light_client_abi(), bridge_abi(), arbitrum_verifier_abi()] {
            let tvm_client::abi::Abi::Json(value) = abi else {
                unreachable!()
            };
            for function in function_names(&value) {
                assert!(!matches!(
                    function.as_str(),
                    "setCommitteeCommitment"
                        | "disableOwnerRotation"
                        | "disableOwnerAnchorsOn"
                        | "setGloasForkSlot"
                        | "setForkSchedule"
                        | "reAnchorCheckpoint"
                        | "reAnchorCommittee"
                        | "setPubkey"
                        | "updateCode"
                ));
            }
        }
    }

    #[test]
    fn every_function_the_relayer_calls_is_in_its_built_in_abi() {
        let lc = function_names(LIGHT_CLIENT_ABI_JSON);
        for f in [
            "submitUpdate",
            "submitRotate",
            "submitAncestry",
            "rePushAnchor",
            "disableOwnerRotation",
            "setCommitteeCommitment",
            "setGloasForkSlot",
            "getGloasForkSlot",
            "getForkSchedule",
            "getCommitteeState",
            "getTrustState",
            "reAnchorCheckpoint",
            "getConfig",
        ] {
            assert!(lc.iter().any(|n| n == f), "light client ABI lacks {f}");
        }
        let bridge = function_names(BRIDGE_ABI_JSON);
        for f in [
            "getLightClient",
            "getOwnerPubkey",
            "isOwnerAnchorsEnabled",
            "disableOwnerAnchorsOn",
            "getL2Verifier",
            "isAcceptedBlockHash",
        ] {
            assert!(bridge.iter().any(|n| n == f), "bridge ABI lacks {f}");
        }
        let verifier = function_names(ARBITRUM_VERIFIER_ABI_JSON);
        for f in ["proveBlock", "getConfig"] {
            assert!(verifier.iter().any(|n| n == f), "verifier ABI lacks {f}");
        }
    }
}
