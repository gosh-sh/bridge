//! Preflight on the Acki Nacki side: the bridge answers over REST and
//! GraphQL, is new enough, is not paused, trusts this EVM bridge, deploys
//! the voucher this build knows, and the recipient is where `--to` says.

use alloy_primitives::{Address, U256};
use serde_json::json;

use crate::{
    deposit::{
        an::{AccStatus, AccountInfo, AnRead},
        args::AnTarget,
        identity::{BRIDGE_ABI, EXPECTED_VOUCHER_CODE_HASH},
        retry::transient,
        ui::Ui,
    },
    errors::{CliError, CliResult},
};

/// A bridge contract version, `major.minor.patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BridgeVersion(pub u32, pub u32, pub u32);

impl BridgeVersion {
    /// Reads `"1.5.0"`; anything else is `None`.
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.trim().split('.').map(|p| p.parse::<u32>().ok());
        Some(BridgeVersion(it.next()??, it.next()??, it.next()??))
    }
}

impl std::fmt::Display for BridgeVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The oldest bridge this getter-only CLI supports. It reads the limit getters
/// `getWithdrawalWindow`, six-field token configs and `getDepositLimits` as
/// `(maxTvl, dailyLimit, outstanding)`, and the bridge's `finalizeDeposit`
/// checks the deposit's receipt proof, `(chainId, header, txIndex,
/// receiptProof, logIndex)`, at the gas cost the CLI's estimate is fitted to.
pub const MIN_BRIDGE_VERSION: Option<BridgeVersion> = Some(BridgeVersion(1, 20, 0));
/// The newest bridge this build was checked against.
pub const NEWEST_KNOWN_BRIDGE_VERSION: BridgeVersion = BridgeVersion(1, 24, 0);

/// The first bridge with Arbitrum verifiers, `getL2Verifier(l2ChainId)`.
pub const L2_VERIFIER_BRIDGE_VERSION: BridgeVersion = BridgeVersion(1, 14, 0);

/// Read mandatory AN limits without treating RPC or ABI errors as an absent
/// cap.
pub async fn read_volume_limits(
    an: &dyn AnRead,
    bridge: [u8; 32],
    chain_id: u64,
) -> CliResult<crate::deposit::evm::VolumeLimits> {
    let out = an
        .run_getter(
            bridge,
            BRIDGE_ABI,
            "getDepositLimits",
            json!({"chainId": chain_id.to_string()}),
        )
        .await
        .map_err(|e| refuse(format!("getDepositLimits failed: {e:#}")))?;
    let field = |name: &str| -> CliResult<U256> {
        let n = out[name]
            .as_u64()
            .map(u128::from)
            .or_else(|| out[name].as_str().and_then(|v| v.parse::<u128>().ok()));
        n.map(U256::from)
            .ok_or_else(|| refuse(format!("getDepositLimits: invalid {name}: {out}")))
    };
    Ok(crate::deposit::evm::VolumeLimits {
        max_tvl: field("maxTvl")?,
        daily_limit: field("dailyLimit")?,
        outstanding: field("outstanding")?,
    })
}

/// The AN listing must identify the same currency as the EVM listing before
/// the wallet can lock funds on L1. Missing or malformed getter data refuses.
pub async fn read_token_deposit_limits(
    an: &dyn AnRead,
    bridge: [u8; 32],
    chain_id: u64,
    token: Address,
    expected_token_id: u32,
) -> CliResult<crate::deposit::evm::VolumeLimits> {
    let out = an
        .run_getter(
            bridge,
            BRIDGE_ABI,
            "getTokenDepositConfig",
            json!({"chainId": chain_id.to_string(),
               "evmToken": U256::from_be_slice(token.as_slice()).to_string()}),
        )
        .await
        .map_err(|e| refuse(format!("getTokenDepositConfig failed: {e:#}")))?;
    token_deposit_limits(&out, expected_token_id)
}

fn token_deposit_limits(
    out: &serde_json::Value,
    expected_token_id: u32,
) -> CliResult<crate::deposit::evm::VolumeLimits> {
    let invalid = |name: &str| refuse(format!("getTokenDepositConfig: invalid {name}: {out}"));
    let boolean = |name: &str| out[name].as_bool().ok_or_else(|| invalid(name));
    let number = |name: &str| -> CliResult<U256> {
        let n = out[name]
            .as_u64()
            .map(u128::from)
            .or_else(|| out[name].as_str().and_then(|v| v.parse::<u128>().ok()));
        n.map(U256::from).ok_or_else(|| invalid(name))
    };
    if !boolean("listed")? {
        return Err(refuse(
            "the proven token is not registered on the AN bridge".to_owned(),
        ));
    }
    if number("tokenId")? != U256::from(expected_token_id) {
        return Err(refuse(
            "the EVM and AN bridges assign different currency ids to this token".to_owned(),
        ));
    }
    if !boolean("depositsEnabled")? {
        return Err(refuse(
            "deposits for this token are closed on the AN bridge".to_owned(),
        ));
    }
    Ok(crate::deposit::evm::VolumeLimits {
        max_tvl: number("maxTvl")?,
        daily_limit: number("dailyLimit")?,
        outstanding: number("outstanding")?,
    })
}

/// Judges a bridge version: `Err` refuses, `Ok` carries the warnings.
pub fn version_verdict(
    v: BridgeVersion,
    min: Option<BridgeVersion>,
    newest: BridgeVersion,
    dev_unfixed: bool,
) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    match min {
        None if dev_unfixed => warnings.push(format!(
            "development build: bridge {v} is accepted without the replay-protection check; never \
             ship this build"
        )),
        None => {
            return Err(format!(
                "this build does not know which bridge version it needs (bridge is {v}); it \
                 cannot retry finalizeDeposit safely. Install a released CLI"
            ))
        },
        Some(m) if v < m => {
            return Err(format!(
                "the bridge is version {v}; this CLI needs {m} or newer, which finalizes a \
                 deposit from its receipt proof"
            ))
        },
        Some(_) => {},
    }
    // A bridge NEWER than this build knows is refused, not warned about:
    // its finalizeDeposit may take other arguments than the ones this CLI
    // sends, and the deposit would be refused with the USDC already in the
    // EVM bridge. A development build still passes, so a bridge can be
    // upgraded ahead of the CLI while both are being worked on.
    if v > newest {
        if dev_unfixed {
            warnings.push(format!(
                "development build: bridge {v} is newer than {newest} this CLI was built for, and \
                 its finalizeDeposit may take other arguments; never ship this build"
            ));
        } else {
            return Err(format!(
                "the bridge is version {v}, newer than {newest} this CLI was built for: its \
                 finalizeDeposit may take other arguments, and the deposit would be refused with \
                 the USDC already in the EVM bridge. Install a CLI built for {v}"
            ));
        }
    }
    Ok(warnings)
}

/// Where the recipient account stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipientState {
    /// Deployed, in `dapp`, holding `ecc3` micro-USDC.
    Active {
        /// The dapp it lives in.
        dapp: [u8; 32],
        /// Its eccUSDC balance.
        ecc3: u128,
    },
    /// On chain without code.
    NotDeployed {
        /// Its state.
        status: AccStatus,
        /// Its eccUSDC balance.
        ecc3: u128,
    },
    /// Not on chain.
    Missing,
}

/// Judges the recipient: `Err` refuses, `Ok` carries a warning when the dapp
/// cannot be checked yet.
pub fn recipient_verdict(
    target: &AnTarget,
    info: Option<&AccountInfo>,
) -> Result<(RecipientState, Option<String>), String> {
    match info {
        Some(AccountInfo {
            status: AccStatus::Active,
            dapp_id: Some(d),
            ecc3,
            ..
        }) => {
            if *d != target.dapp_id {
                return Err(format!(
                    "--to names dapp {}, but account {} lives in dapp {}",
                    target.dapp_hex(),
                    target.account_hex(),
                    hex::encode(d)
                ));
            }
            Ok((
                RecipientState::Active {
                    dapp: *d,
                    ecc3: *ecc3,
                },
                None,
            ))
        },
        Some(a) => Ok((
            RecipientState::NotDeployed {
                status: a.status,
                ecc3: a.ecc3,
            },
            Some(format!(
                "account {} is not deployed yet ({:?}); the deposited currency will wait on it, \
                 and the dapp in --to cannot be checked until it is deployed",
                target.account_hex(),
                a.status
            )),
        )),
        None => Ok((
            RecipientState::Missing,
            Some(format!(
                "account {} does not exist yet; the deposit will create it with the deposited \
                 currency on it, and it gets its dapp when it is deployed, so the dapp in --to \
                 cannot be checked now",
                target.account_hex()
            )),
        )),
    }
}

/// Reads `"0:<hex>"` into an account id; the zero address is `None`.
pub fn parse_an_address(s: &str) -> Option<[u8; 32]> {
    let (_, h) = s.split_once(':')?;
    let mut out = [0u8; 32];
    hex::decode_to_slice(h, &mut out).ok()?;
    (out != [0u8; 32]).then_some(out)
}

/// What the preflight learned about the Acki Nacki side.
#[derive(Debug, Clone)]
pub struct AnPreflight {
    /// The dapp the bridge account lives in.
    pub bridge_dapp: [u8; 32],
    /// The bridge version.
    pub version: BridgeVersion,
    /// The light client the bridge anchors through, if one is set.
    pub light_client: Option<[u8; 32]>,
    /// The owner may add anchors by hand.
    pub owner_anchors_enabled: bool,
    /// The Arbitrum verifier that admits the deposit chain's blocks, when
    /// that chain is a rollup the bridge has one for. It takes the light
    /// client's place for that chain.
    pub l2_verifier: Option<L2Verifier>,
    /// The code hash of the vouchers the bridge deploys.
    pub voucher_code_hash: [u8; 32],
}

/// The bridge's Arbitrum verifier for the deposit chain (`getL2Verifier`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L2Verifier {
    pub account: [u8; 32],
    /// The chain the rollup posts its assertions on; its light client admits
    /// the blocks the verifier proves from.
    pub parent_chain_id: u64,
}

/// A preflight refusal (exit 2).
fn refuse(reason: String) -> CliError {
    CliError::Preflight {
        reason,
        source: None,
    }
}

/// Runs the preflight. When `resuming`, a pause, lost trust in the EVM bridge
/// and a moved voucher code are warnings and the recipient is not checked;
/// the version is checked either way.
#[allow(clippy::too_many_arguments)]
pub async fn run_with(
    an: &dyn AnRead,
    bridge: [u8; 32],
    chain_id: u64,
    evm_bridge: Address,
    target: &AnTarget,
    ui: &dyn Ui,
    min: Option<BridgeVersion>,
    dev_unfixed: bool,
    resuming: bool,
) -> CliResult<AnPreflight> {
    let hb = hex::encode(bridge);
    an.rest_probe(bridge).await.map_err(|e| {
        refuse(format!(
            "the Acki Nacki REST API (/v2/account) does not answer for the bridge {hb}: {e:#}"
        ))
    })?;
    let info = an
        .account(bridge)
        .await
        .map_err(|e| refuse(format!("the Acki Nacki GraphQL API does not answer: {e:#}")))?
        .ok_or_else(|| refuse(format!("bridge account {hb} not found over GraphQL")))?;
    let bridge_dapp = info.dapp_id.unwrap_or([0u8; 32]);
    let get = |f: &'static str, input: serde_json::Value| async move {
        transient(ui, "reading the Acki Nacki bridge", || {
            an.run_getter(bridge, BRIDGE_ABI, f, input.clone())
        })
        .await
    };
    let v = get("getVersion", json!({})).await;
    let version = v["value0"]
        .as_str()
        .and_then(BridgeVersion::parse)
        .ok_or_else(|| refuse(format!("getVersion answered {v}")))?;
    for w in
        version_verdict(version, min, NEWEST_KNOWN_BRIDGE_VERSION, dev_unfixed).map_err(refuse)?
    {
        ui.warn(&w);
    }
    if get("isPaused", json!({})).await["value0"].as_bool() != Some(false) {
        let msg =
            "the bridge is paused by its owner: deposits would not finalize until it is lifted";
        if !resuming {
            return Err(refuse(msg.into()));
        }
        ui.warn(&format!("{msg}; the resumed run waits for it"));
    }
    let evm_as_uint = U256::from_be_slice(evm_bridge.as_slice()).to_string();
    let trusted = get(
        "isTrustedL1Bridge",
        json!({ "chainId": chain_id.to_string(), "l1Bridge": evm_as_uint }),
    )
    .await;
    if trusted["value0"].as_bool() != Some(true) {
        let msg = format!(
            "the Acki Nacki bridge does not trust {evm_bridge} on chain {chain_id}: a deposit \
             there would never finalize"
        );
        if !resuming {
            return Err(refuse(msg));
        }
        ui.warn(&format!(
            "{msg} until its owner restores the allowlist; finalizeDeposit would be refused with \
             222"
        ));
    }
    let cfg = get("getAnchorConfig", json!({})).await;
    // 1.9.0 keeps one light client per source chain, and `getAnchorConfig`
    // names only the one deployed last. Ask for this deposit's chain, in one
    // classified attempt: a bridge that reports 1.9.0 without the per-chain
    // getter answers "function ID is wrong", and `get` would retry that for
    // ever, since it has no deadline. Version strings are not unique across
    // builds, so that bridge is a real possibility.
    let light_client = if version >= BridgeVersion(1, 9, 0) {
        let input = json!({ "l1ChainId": chain_id.to_string() });
        match an
            .run_getter(bridge, BRIDGE_ABI, "getLightClient", input.clone())
            .await
        {
            Ok(v) => v["value0"].as_str().and_then(parse_an_address),
            Err(e) if is_unknown_function(&e) => {
                ui.warn(&format!(
                    "the bridge reports {version} but has no getLightClient(chainId) ({e:#}); \
                     reading the last deployed client from getAnchorConfig"
                ));
                cfg["lightClient"].as_str().and_then(parse_an_address)
            },
            Err(_) => get("getLightClient", input).await["value0"]
                .as_str()
                .and_then(parse_an_address),
        }
    } else {
        cfg["lightClient"].as_str().and_then(parse_an_address)
    };
    // 1.8.0: `getAnchorConfig().ownerAnchorsEnabled` is the light client's
    // L1 only. The deposit's own chain is `isOwnerAnchorsEnabled`. 1.7.0
    // has no such getter — calling it through `transient` would retry
    // forever — and its `ownerAnchorsEnabled` is still the global flag.
    let owner_anchors_enabled = if version >= BridgeVersion(1, 8, 0) {
        let per_chain = get(
            "isOwnerAnchorsEnabled",
            json!({ "chainId": chain_id.to_string() }),
        )
        .await;
        per_chain["value0"]
            .as_bool()
            .ok_or_else(|| refuse(format!("isOwnerAnchorsEnabled answered {per_chain}")))?
    } else {
        cfg["ownerAnchorsEnabled"]
            .as_bool()
            .ok_or_else(|| refuse(format!("getAnchorConfig answered {cfg}")))?
    };
    let l2_verifier = if version >= L2_VERIFIER_BRIDGE_VERSION {
        read_l2_verifier(an, bridge, chain_id, ui).await?
    } else {
        None
    };
    // With owner anchors off the verifier is the only writer for this chain,
    // and its proofs start from a parent-chain block only that chain's light
    // client admits.
    if let (Some(v), false) = (l2_verifier, owner_anchors_enabled) {
        let input = json!({ "l1ChainId": v.parent_chain_id.to_string() });
        let parent_lc = get("getLightClient", input).await["value0"]
            .as_str()
            .and_then(parse_an_address);
        if parent_lc.is_none() {
            let msg = format!(
                "owner anchors are switched off, and chain {chain_id}'s Arbitrum verifier proves \
                 its blocks from chain {}, which has no light client on the bridge: nothing can \
                 anchor this deposit",
                v.parent_chain_id
            );
            if !resuming {
                return Err(refuse(msg));
            }
            ui.warn(&msg);
        }
    }
    let ch = get("getDepositVoucherCodeHash", json!({})).await;
    let mut voucher_code_hash = [0u8; 32];
    hex::decode_to_slice(
        ch["value0"]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches("0x"),
        &mut voucher_code_hash,
    )
    .map_err(|_| refuse(format!("getDepositVoucherCodeHash answered {ch}")))?;
    if voucher_code_hash != EXPECTED_VOUCHER_CODE_HASH {
        let msg = format!(
            "the bridge deploys voucher code {}, this build knows {}: it cannot find this \
             deposit's voucher",
            hex::encode(voucher_code_hash),
            hex::encode(EXPECTED_VOUCHER_CODE_HASH)
        );
        if !resuming {
            return Err(refuse(format!(
                "{msg}. Use matching CLI and bridge/voucher artifacts from the same release"
            )));
        }
        ui.warn(&format!(
            "{msg}; event confirmation requires this build's event ABI. Earlier event layouts \
             require a CLI matching that deployment"
        ));
    }
    if resuming {
        // The deposit is made; the recipient is whatever it names.
        return Ok(AnPreflight {
            bridge_dapp,
            version,
            light_client,
            owner_anchors_enabled,
            l2_verifier,
            voucher_code_hash,
        });
    }
    let r = transient(ui, "reading the recipient", || {
        an.account(target.account_id)
    })
    .await;
    let (_, warning) = recipient_verdict(target, r.as_ref()).map_err(refuse)?;
    if let Some(w) = warning {
        ui.warn(&w);
    }
    Ok(AnPreflight {
        bridge_dapp,
        version,
        light_client,
        owner_anchors_enabled,
        l2_verifier,
        voucher_code_hash,
    })
}

/// The bridge's Arbitrum verifier for `chain_id`; `None` when the bridge
/// has none for that chain, as for every chain that is not a rollup. A
/// bridge that reports 1.14.0 without `getL2Verifier` is read as having
/// none, with a warning: `transient` would retry an unknown function for
/// ever.
async fn read_l2_verifier(
    an: &dyn AnRead,
    bridge: [u8; 32],
    chain_id: u64,
    ui: &dyn Ui,
) -> CliResult<Option<L2Verifier>> {
    let input = json!({ "l2ChainId": chain_id.to_string() });
    let v = match an
        .run_getter(bridge, BRIDGE_ABI, "getL2Verifier", input.clone())
        .await
    {
        Ok(v) => v,
        Err(e) if is_unknown_function(&e) => {
            ui.warn(&format!(
                "the bridge reports {L2_VERIFIER_BRIDGE_VERSION} or newer but has no \
                 getL2Verifier ({e:#}); reading it as a bridge without Arbitrum verifiers"
            ));
            return Ok(None);
        },
        Err(_) => {
            transient(ui, "reading the Acki Nacki bridge", || {
                an.run_getter(bridge, BRIDGE_ABI, "getL2Verifier", input.clone())
            })
            .await
        },
    };
    let Some(account) = v["verifier"].as_str().and_then(parse_an_address) else {
        return Ok(None);
    };
    let parent_chain_id = v["parentChainId"]
        .as_str()
        .and_then(|s| match s.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => s.parse().ok(),
        })
        .ok_or_else(|| refuse(format!("getL2Verifier answered {v}")))?;
    Ok(Some(L2Verifier {
        account,
        parent_chain_id,
    }))
}

/// The TVM answer for a getter the deployed code does not have. Retrying
/// cannot change it, so a caller must not send it through `transient`.
fn is_unknown_function(e: &anyhow::Error) -> bool {
    let t = format!("{e:#}");
    t.contains("function ID is wrong")
        || t.contains("exit code: 60")
        || t.contains("\"exit_code\": 60")
}

#[cfg(test)]
mod tests {
    use alloy_primitives::address;
    use serde_json::json;

    use super::*;
    use crate::deposit::{an::*, args::AnTarget, testkit::*, ui::RecordingUi};

    const BRIDGE: [u8; 32] = [0x1c; 32];
    const ACC: [u8; 32] = [0xa3; 32];

    fn healthy() -> FakeAn {
        let an = FakeAn::default();
        an.accounts.lock().unwrap().insert(BRIDGE, AccountInfo {
            status: AccStatus::Active,
            dapp_id: Some([0; 32]),
            ecc3: 0,
            ecc: vec![(3, 0)],
        });
        an.getter(BRIDGE, "getVersion", vec![
            json!({ "value0": "1.20.0", "value1": "eccBridge" }),
        ]);
        // A 1.20.0 bridge answers getL2Verifier; this chain is not a rollup,
        // so it names none. Without the answer the read falls into
        // `transient`, which retries for ever.
        an.getter(BRIDGE, "getL2Verifier", vec![
            json!({ "verifier": ":", "parentChainId": "0" }),
        ]);
        an.getter(BRIDGE, "isPaused", vec![json!({ "value0": false })]);
        an.getter(BRIDGE, "isTrustedL1Bridge", vec![json!({ "value0": true })]);
        an.getter(BRIDGE, "getAnchorConfig", vec![
            json!({ "lightClient": format!("0:{}", "20".repeat(32)), "ownerAnchorsEnabled": true }),
        ]);
        an.getter(BRIDGE, "getLightClient", vec![
            json!({ "value0": format!("0:{}", "20".repeat(32)) }),
        ]);
        an.getter(BRIDGE, "isOwnerAnchorsEnabled", vec![
            json!({ "value0": true }),
        ]);
        an.getter(
            BRIDGE,
            "getDepositVoucherCodeHash",
            vec![json!({ "value0": format!("0x{}", hex::encode(crate::deposit::identity::EXPECTED_VOUCHER_CODE_HASH)) })],
        );
        an
    }

    async fn go(an: &FakeAn, dapp: [u8; 32]) -> CliResult<AnPreflight> {
        let ui = RecordingUi::new(true);
        let target = AnTarget {
            dapp_id: dapp,
            account_id: ACC,
        };
        let evm_bridge = address!("0f4f8b7ef2e40587ff1cc5d3393b9c1fb8f02fc7");
        run_with(
            an,
            BRIDGE,
            11_155_111,
            evm_bridge,
            &target,
            &ui,
            MIN_BRIDGE_VERSION,
            false,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn a_bridge_that_still_verifies_a_proof_is_refused_by_version() {
        let an = healthy();
        an.getter(BRIDGE, "getVersion", vec![
            json!({ "value0": "1.19.0", "value1": "eccBridge" }),
        ]);
        let error = go(&an, [0; 32]).await.unwrap_err();
        assert!(error.to_string().contains("1.20.0"), "{error}");
    }

    /// A bridge whose version says 1.20.0 but whose code has no
    /// `getLightClient(chainId)`: the read must fall back once and warn, not
    /// retry for ever — `get` has no deadline.
    #[tokio::test]
    async fn a_mislabelled_bridge_without_the_per_chain_getter_falls_back() {
        let an = healthy();
        an.getter(BRIDGE, "getVersion", vec![
            json!({ "value0": "1.20.0", "value1": "eccBridge" }),
        ]);
        an.getter(BRIDGE, "isOwnerAnchorsEnabled", vec![
            json!({ "value0": true }),
        ]);
        an.unknown_getters
            .lock()
            .unwrap()
            .insert("getLightClient".to_string());
        let ui = RecordingUi::new(true);
        let target = AnTarget {
            dapp_id: [0; 32],
            account_id: ACC,
        };
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_with(
                &an,
                BRIDGE,
                11_155_111,
                address!("0f4f8b7ef2e40587ff1cc5d3393b9c1fb8f02fc7"),
                &target,
                &ui,
                Some(BridgeVersion(1, 6, 0)),
                false,
                false,
            ),
        )
        .await
        .expect("the fallback must not retry for ever")
        .expect("the preflight passes on the last deployed client");
        assert_eq!(out.light_client, Some([0x20; 32]));
        assert!(
            ui.warnings()
                .iter()
                .any(|w| w.contains("getLightClient(chainId)")),
            "{:?}",
            ui.warnings()
        );
    }

    #[tokio::test]
    async fn resuming_turns_pause_and_lost_trust_into_warnings() {
        let an = healthy();
        // A version inside the known range, so only the resume warnings count.
        an.getter(BRIDGE, "getVersion", vec![
            json!({ "value0": "1.20.0", "value1": "eccBridge" }),
        ]);
        an.getter(BRIDGE, "isPaused", vec![json!({ "value0": true })]);
        an.getter(BRIDGE, "isTrustedL1Bridge", vec![
            json!({ "value0": false }),
        ]);
        let ui = RecordingUi::new(true);
        let target = AnTarget {
            dapp_id: [9; 32],
            account_id: ACC,
        }; // not checked on resume
        let evm_bridge = address!("0f4f8b7ef2e40587ff1cc5d3393b9c1fb8f02fc7");
        let min = Some(BridgeVersion(1, 5, 0));
        run_with(
            &an, BRIDGE, 11_155_111, evm_bridge, &target, &ui, min, false, true,
        )
        .await
        .unwrap();
        assert_eq!(ui.warnings().len(), 2);
        // The version is not relaxed: a resend is only safe on a fixed bridge.
        // One above the bridge this build ships, so the refusal is the point
        // being tested rather than an accident of which version the mock
        // reports. Written against the constant so a contract bump cannot
        // quietly turn this into an equality and stop exercising anything.
        let min = Some(BridgeVersion(
            NEWEST_KNOWN_BRIDGE_VERSION.0,
            NEWEST_KNOWN_BRIDGE_VERSION.1,
            NEWEST_KNOWN_BRIDGE_VERSION.2 + 1,
        ));
        assert!(
            run_with(&an, BRIDGE, 11_155_111, evm_bridge, &target, &ui, min, false, true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_moved_voucher_code_only_warns_on_resume() {
        let an = healthy();
        an.getter(BRIDGE, "getDepositVoucherCodeHash", vec![
            json!({ "value0": format!("0x{}", "11".repeat(32)) }),
        ]);
        let ui = RecordingUi::new(true);
        let target = AnTarget {
            dapp_id: [0; 32],
            account_id: ACC,
        };
        let evm_bridge = address!("0f4f8b7ef2e40587ff1cc5d3393b9c1fb8f02fc7");
        run_with(
            &an,
            BRIDGE,
            11_155_111,
            evm_bridge,
            &target,
            &ui,
            Some(BridgeVersion(1, 6, 0)),
            false,
            true,
        )
        .await
        .unwrap();
        assert!(ui.warnings().iter().any(|w| w.contains("voucher")));
        assert!(ui
            .warnings()
            .iter()
            .any(|w| w.contains("Earlier event layouts")));
        assert!(!ui
            .warnings()
            .iter()
            .any(|w| w.contains("will be confirmed")));
    }

    #[test]
    fn getter_only_cli_keeps_compatible_bridge_versions() {
        for minor in 20..=24 {
            for development in [false, true] {
                assert!(version_verdict(
                    BridgeVersion(1, minor, 0),
                    MIN_BRIDGE_VERSION,
                    NEWEST_KNOWN_BRIDGE_VERSION,
                    development
                )
                .unwrap()
                .is_empty());
            }
        }
        for development in [false, true] {
            assert!(version_verdict(
                BridgeVersion(1, 19, 0),
                MIN_BRIDGE_VERSION,
                NEWEST_KNOWN_BRIDGE_VERSION,
                development
            )
            .is_err());
        }
    }

    #[test]
    fn version_rules() {
        let v = BridgeVersion::parse("1.5.0").unwrap();
        let min = Some(BridgeVersion(1, 6, 0));
        assert!(version_verdict(v, min, BridgeVersion(1, 6, 0), false).is_err());
        assert!(
            version_verdict(BridgeVersion(1, 6, 0), min, BridgeVersion(1, 6, 0), false)
                .unwrap()
                .is_empty()
        );
        // Newer than this build knows is a refusal, not a warning: its
        // finalizeDeposit may take other arguments, and the deposit is lost.
        let ahead = version_verdict(BridgeVersion(1, 7, 0), min, BridgeVersion(1, 6, 0), false)
            .unwrap_err();
        assert!(ahead.contains("newer than"), "{ahead}");
        assert!(ahead.contains("finalizeDeposit"), "{ahead}");
        // A development build may run ahead of the bridge, and is told so.
        assert_eq!(
            version_verdict(BridgeVersion(1, 7, 0), min, BridgeVersion(1, 6, 0), true)
                .unwrap()
                .len(),
            1
        );
        let unknown = version_verdict(v, None, BridgeVersion(1, 5, 0), false).unwrap_err();
        assert!(unknown.contains("does not know"), "{unknown}");
        assert_eq!(
            version_verdict(v, None, BridgeVersion(1, 5, 0), true)
                .unwrap()
                .len(),
            1
        );
    }

    /// A bridge newer than `NEWEST_KNOWN_BRIDGE_VERSION` is refused, so the
    /// constant left behind by a contract release refuses every deposit.
    /// This reads the version out of the contract source this build ships
    /// and demands they agree.
    #[test]
    fn the_newest_known_bridge_is_the_contract_this_build_ships() {
        let src = include_str!("../../../../contracts/an/exchange/eccBridge.sol");
        let line = src
            .lines()
            .find(|l| l.trim_start().starts_with("string constant version"))
            .expect("eccBridge.sol declares a version constant");
        let shipped = line
            .split('"')
            .nth(1)
            .expect("the version constant is a quoted string");
        assert_eq!(
            NEWEST_KNOWN_BRIDGE_VERSION.to_string(),
            shipped,
            "NEWEST_KNOWN_BRIDGE_VERSION is {}, the shipped contract is {shipped}",
            NEWEST_KNOWN_BRIDGE_VERSION,
        );
        assert!(MIN_BRIDGE_VERSION.is_some_and(|m| m <= NEWEST_KNOWN_BRIDGE_VERSION));
    }

    #[test]
    fn recipient_rules() {
        let t = AnTarget {
            dapp_id: [1; 32],
            account_id: ACC,
        };
        let other = AccountInfo {
            status: AccStatus::Active,
            dapp_id: Some([2; 32]),
            ecc3: 5,
            ecc: vec![(3, 5)],
        };
        assert!(recipient_verdict(&t, Some(&other))
            .unwrap_err()
            .contains("lives in dapp"));
        let same = AccountInfo {
            dapp_id: Some([1; 32]),
            ..other.clone()
        };
        assert!(matches!(
            recipient_verdict(&t, Some(&same)).unwrap(),
            (RecipientState::Active { .. }, None)
        ));
        let uninit = AccountInfo {
            status: AccStatus::Uninit,
            dapp_id: None,
            ecc3: 5,
            ecc: vec![(3, 5)],
        };
        assert!(matches!(
            recipient_verdict(&t, Some(&uninit)).unwrap(),
            (RecipientState::NotDeployed { .. }, Some(_))
        ));
        assert!(matches!(
            recipient_verdict(&t, None).unwrap(),
            (RecipientState::Missing, Some(_))
        ));
        for a in [Some(&uninit), None] {
            let w = recipient_verdict(&t, a).unwrap().1.unwrap();
            assert!(
                w.contains("deposited currency") && !w.contains("USDC"),
                "{w}"
            );
        }
    }

    #[tokio::test]
    async fn a_healthy_bridge_passes() {
        let p = go(&healthy(), [0; 32]).await.unwrap();
        assert_eq!(p.light_client, Some([0x20; 32]));
        assert!(p.owner_anchors_enabled);
        assert_eq!(p.l2_verifier, None, "the fake answers no getL2Verifier");
    }

    #[tokio::test]
    async fn a_bridge_with_verifiers_names_its_arbitrum_verifier_or_none() {
        let an = healthy();
        an.getter(BRIDGE, "getVersion", vec![
            json!({ "value0": "1.20.0", "value1": "eccBridge" }),
        ]);
        an.getter(BRIDGE, "getL2Verifier", vec![
            json!({ "verifier": format!("0:{}", "a2".repeat(32)), "parentChainId": "11155111" }),
            json!({ "verifier": ":", "parentChainId": "0" }),
        ]);
        assert_eq!(
            go(&an, [0; 32]).await.unwrap().l2_verifier,
            Some(L2Verifier {
                account: [0xa2; 32],
                parent_chain_id: 11_155_111,
            })
        );
        assert_eq!(go(&an, [0; 32]).await.unwrap().l2_verifier, None);
    }

    #[tokio::test]
    async fn with_owner_anchors_off_a_verifier_needs_its_parent_chains_light_client() {
        let an = healthy();
        an.getter(BRIDGE, "getVersion", vec![
            json!({ "value0": "1.20.0", "value1": "eccBridge" }),
        ]);
        an.getter(BRIDGE, "isOwnerAnchorsEnabled", vec![
            json!({ "value0": false }),
        ]);
        an.getter(BRIDGE, "getL2Verifier", vec![
            json!({ "verifier": format!("0:{}", "a2".repeat(32)), "parentChainId": "11155111" }),
        ]);
        // The deposit chain's client, then the parent chain's.
        an.getter(BRIDGE, "getLightClient", vec![
            json!({ "value0": ":" }),
            json!({ "value0": ":" }),
        ]);
        let e = go(&an, [0; 32]).await.unwrap_err();
        assert!(e.to_string().contains("no light client"), "{e}");

        an.getter(BRIDGE, "getLightClient", vec![
            json!({ "value0": ":" }),
            json!({ "value0": format!("0:{}", "20".repeat(32)) }),
        ]);
        assert!(go(&an, [0; 32]).await.unwrap().l2_verifier.is_some());
    }

    #[tokio::test]
    async fn a_much_older_bridge_is_refused() {
        let an = healthy();
        an.getter(BRIDGE, "getVersion", vec![
            json!({ "value0": "1.10.0", "value1": "eccUSDCBridge" }),
        ]);
        let err = go(&an, [0; 32]).await.unwrap_err();
        assert!(err.to_string().contains("needs 1.20.0 or newer"), "{err}");
    }

    #[tokio::test]
    async fn a_1_18_bridge_whose_limit_getters_answer_the_old_shape_is_refused() {
        let an = healthy();
        an.getter(BRIDGE, "getVersion", vec![
            json!({ "value0": "1.18.0", "value1": "eccBridge" }),
        ]);
        let err = go(&an, [0; 32]).await.unwrap_err();
        assert_eq!(err.exit_code(), crate::errors::ExitCode::PreflightRefused);
        assert!(err.to_string().contains("needs 1.20.0 or newer"), "{err}");
    }

    #[tokio::test]
    async fn the_current_bridge_reads_the_per_chain_flag() {
        let an = healthy();
        an.getter(BRIDGE, "getAnchorConfig", vec![
            json!({ "lightClient": format!("0:{}", "20".repeat(32)), "ownerAnchorsEnabled": true }),
        ]);
        an.getter(BRIDGE, "isOwnerAnchorsEnabled", vec![
            json!({ "value0": false }),
        ]);
        let p = go(&an, [0; 32]).await.unwrap();
        assert!(!p.owner_anchors_enabled);
    }

    #[tokio::test]
    async fn each_bridge_refusal_is_exit_2() {
        let paused = healthy();
        paused.getter(BRIDGE, "isPaused", vec![json!({ "value0": true })]);
        let untrusted = healthy();
        untrusted.getter(BRIDGE, "isTrustedL1Bridge", vec![
            json!({ "value0": false }),
        ]);
        let other_code = healthy();
        other_code.getter(BRIDGE, "getDepositVoucherCodeHash", vec![
            json!({ "value0": format!("0x{}", "11".repeat(32)) }),
        ]);
        for (an, needle) in [
            (paused, "paused"),
            (untrusted, "does not trust"),
            (other_code, "voucher"),
        ] {
            let e = go(&an, [0; 32]).await.unwrap_err();
            assert_eq!(e.exit_code(), crate::errors::ExitCode::PreflightRefused);
            assert!(e.to_string().contains(needle), "{needle}: {e}");
        }
    }
}

#[cfg(test)]
mod token_listing_tests {
    use super::*;

    fn listing() -> serde_json::Value {
        json!({"listed": true, "tokenId": "4", "depositsEnabled": true,
               "maxTvl": "10000000000000000000", "dailyLimit": "1000000000000000000",
               "outstanding": "5000000000000000000"})
    }

    #[test]
    fn token_listing_keeps_eighteen_decimal_base_units() {
        let limits = token_deposit_limits(&listing(), 4).unwrap();
        assert_eq!(limits.daily_limit, U256::from(10u128.pow(18)));
        assert_eq!(limits.outstanding, U256::from(5 * 10u128.pow(18)));
    }

    #[test]
    fn token_listing_fails_closed_on_missing_mismatched_or_closed_currency() {
        assert!(token_deposit_limits(&listing(), 3).is_err());
        for field in [
            "listed",
            "tokenId",
            "depositsEnabled",
            "maxTvl",
            "dailyLimit",
            "outstanding",
        ] {
            let mut out = listing();
            out.as_object_mut().unwrap().remove(field);
            assert!(token_deposit_limits(&out, 4).is_err(), "missing {field}");
        }
        for field in ["listed", "depositsEnabled"] {
            let mut out = listing();
            out[field] = json!(false);
            assert!(token_deposit_limits(&out, 4).is_err(), "false {field}");
        }
    }
}
