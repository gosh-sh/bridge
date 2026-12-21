//! Owner-signed operations. Build and run on the owner's machine.
use std::{path::PathBuf, sync::Arc};

use acki_nacki_interface::{ExtendedAddress, IAckiNacki, TvmAckiNacki, TvmClientConfig};
use alloy::primitives::U256;
use clap::{Parser, Subcommand};
use eth_light_client_relayer::{
    abi::{BRIDGE_ABI_JSON, LIGHT_CLIENT_ABI_JSON},
    le_word_to_uint256_hex,
    redact::{redact_urls, Redacting},
    submitter::{is_zero_tvm_account, same_tvm_account, OwnerFunction},
    AnSubmitConfig, RelayerError, StepProofBundle, SubmitOutcome, SLOTS_PER_SYNC_PERIOD,
};
use serde_json::json;
use tracing::info;
use tvm_client::crypto::KeyPair;

#[derive(Parser)]
#[command(about = "Administer the Acki Nacki light client from the owner's machine")]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
    #[arg(long, global = true, env = "AN_GRAPHQL_URL", hide_env_values = true)]
    an_graphql_url: Option<String>,
    /// Light-client owner's key file.
    #[arg(long, global = true, env = "AN_KEYS_PATH")]
    an_keys_path: Option<PathBuf>,
    #[arg(long, global = true, env = "AN_LIGHT_CLIENT")]
    an_light_client: Option<String>,
    #[arg(long, global = true, env = "AN_SENDER")]
    an_sender: Option<String>,
}

#[derive(clap::Args, Debug)]
struct BeaconTrustArgs {
    /// Independently authenticated beacon anchor JSON for this write.
    #[arg(long)]
    trusted_beacon_anchor: PathBuf,
    #[arg(long, env = "BEACON_URL", hide_env_values = true)]
    beacon_url: String,
    #[arg(long, env = "INDEPENDENT_BEACON_URL", hide_env_values = true)]
    independent_beacon_url: String,
    #[arg(long, env = "LIGHT_CLIENT_STEP_PROVER_BIN")]
    step_prover_bin: PathBuf,
}

#[derive(Subcommand)]
enum Cmd {
    /// Install an independently verified finalized checkpoint and committee.
    ReAnchorCheckpoint {
        #[arg(long)]
        checkpoint: PathBuf,
        #[command(flatten)]
        trust: BeaconTrustArgs,
    },
    /// Bootstrap the signing committee from a verified step bundle while owner
    /// rotation is enabled.
    SetCommittee {
        #[arg(long)]
        bundle_dir: PathBuf,
        /// Signing period. Required for attestations in the last epoch of a
        /// period.
        #[arg(long)]
        period: Option<u64>,
        /// Set the operator-approved network fork slot after all preflight
        /// checks and before installing the verified committee.
        #[arg(long)]
        gloas_fork_slot: Option<u64>,
        #[command(flatten)]
        trust: BeaconTrustArgs,
    },
    /// Recover a committee while the contract's owner trust window is active.
    ReAnchorCommittee {
        #[arg(long)]
        bundle_dir: PathBuf,
        #[arg(long)]
        period: Option<u64>,
        #[command(flatten)]
        trust: BeaconTrustArgs,
    },
    /// Pin the Gloas fork slot before proving updates or rotations.
    SetGloasForkSlot {
        #[arg(long)]
        slot: u64,
    },
    /// Disable bridge owner anchors for this L1, then light-client owner
    /// rotation.
    FlipOwner {
        #[arg(long, env = "AN_USDC_BRIDGE")]
        an_usdc_bridge: String,
        /// eccBridge owner's key file. Defaults to the light-client owner's key
        /// file.
        #[arg(long, env = "AN_BRIDGE_KEYS_PATH")]
        an_bridge_keys_path: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_writer(Redacting(std::io::stderr))
        .init();
    match run(Args::parse()).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {}", redact_urls(&format!("{error:#}")));
            std::process::ExitCode::FAILURE
        },
    }
}

fn connect(
    url: &str,
    path: &std::path::Path,
    abi: tvm_client::abi::Abi,
) -> anyhow::Result<(Arc<TvmAckiNacki>, U256)> {
    let bytes = std::fs::read(path).map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
    // A JSON parser error can quote the secret.
    let keys: KeyPair = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("invalid keys file {}", path.display()))?;
    let public = keys
        .decode()
        .map_err(|_| anyhow::anyhow!("invalid key pair in {}", path.display()))?
        .verifying_key()
        .to_bytes();
    Ok((
        Arc::new(
            TvmAckiNacki::connect(TvmClientConfig {
                graphql_endpoints: vec![url.to_owned()],
                keys,
                bridge_abi: abi,
                watch: Default::default(),
            })
            .map_err(|e| anyhow::anyhow!("tvm connect: {e}"))?,
        ),
        U256::from_be_bytes(public),
    ))
}

async fn run(args: Args) -> anyhow::Result<()> {
    use anyhow::Context;
    // Bind the exact proposal before reading keys or connecting a signer.
    let prepared = prepare_manual_write(&args.cmd).await?;
    let bootstrap_slot = match &args.cmd {
        Cmd::SetCommittee {
            gloas_fork_slot, ..
        } => *gloas_fork_slot,
        _ => None,
    };
    let url = args.an_graphql_url.context("missing --an-graphql-url")?;
    let key = args.an_keys_path.context("missing --an-keys-path")?;
    let light_client = args.an_light_client.context("missing --an-light-client")?;
    let signer = || {
        connect(
            &url,
            &key,
            tvm_client::abi::Abi::Json(LIGHT_CLIENT_ABI_JSON.into()),
        )
    };
    let (client, public_key) = if let Some(write) = &prepared {
        // Getters encode with Signer::None. No owner key is read or decoded
        // while checking the destination network.
        let reader = TvmAckiNacki::connect(TvmClientConfig {
            graphql_endpoints: vec![url.clone()],
            keys: KeyPair {
                public: String::new(),
                secret: String::new(),
            },
            bridge_abi: tvm_client::abi::Abi::Json(LIGHT_CLIENT_ABI_JSON.into()),
            watch: Default::default(),
        })?;
        after_chain_check(&reader, &light_client, write.chain_id, signer).await?
    } else {
        signer()?
    };
    let owner = Owner {
        client,
        public_key,
        config: AnSubmitConfig {
            from: args.an_sender.context("missing --an-sender")?,
            light_client,
            confirm_timeout_secs: 120,
        },
    };
    // The daemon reconciles periods and re-anchors from the chain. Never
    // require access to its host or a copy of its state file.
    let outcome = match args.cmd {
        Cmd::ReAnchorCheckpoint {
            ..
        }
        | Cmd::SetCommittee {
            ..
        }
        | Cmd::ReAnchorCommittee {
            ..
        } => {
            let prepared = prepared.context("manual write was not verified")?;
            owner.verified_write(prepared, bootstrap_slot).await?
        },
        Cmd::SetGloasForkSlot {
            slot,
        } => {
            owner
                .call(
                    OwnerFunction::SetGloasForkSlot,
                    json!({"gloasForkSlot":slot}),
                )
                .await?
        },
        Cmd::FlipOwner {
            an_usdc_bridge,
            an_bridge_keys_path,
        } => {
            let path = bridge_keys(&key, an_bridge_keys_path.as_deref());
            let (bridge, bridge_key) = connect(
                &url,
                path,
                tvm_client::abi::Abi::Json(BRIDGE_ABI_JSON.into()),
            )?;
            Flip {
                owner,
                bridge,
                bridge_key,
                address: an_usdc_bridge,
            }
            .flip_owner()
            .await?
        },
    };
    match outcome {
        SubmitOutcome::Accepted {
            tx_hash,
        } => info!(tx = ?tx_hash.map(hex::encode), "owner operation accepted"),
        other => {
            anyhow::bail!("owner operation: {other:?}; check the on-chain state before retrying")
        },
    }
    Ok(())
}

struct PreparedOwnerWrite {
    function: OwnerFunction,
    params: serde_json::Value,
    chain_id: u64,
}

async fn prepare_manual_write(command: &Cmd) -> anyhow::Result<Option<PreparedOwnerWrite>> {
    let (function, params, trust, proposal) = match command {
        Cmd::ReAnchorCheckpoint {
            checkpoint,
            trust,
        } => {
            let params = checkpoint_params(checkpoint)?;
            let proposal = json!({
                "period":params["period"], "commitment":params["committeeCommitment"],
                "checkpoint":&params,
            });
            (OwnerFunction::ReAnchorCheckpoint, params, trust, proposal)
        },
        Cmd::SetCommittee {
            bundle_dir,
            period,
            trust,
            ..
        }
        | Cmd::ReAnchorCommittee {
            bundle_dir,
            period,
            trust,
        } => {
            let bundle = StepProofBundle::from_dir(bundle_dir)?;
            let commitment = bundle.parsed.committee_commitment;
            let period = committee_period(&commitment, bundle.parsed.attested_slot, *period)?;
            let word = le_word_to_uint256_hex(&commitment);
            let proposal = json!({ "period":period, "attestedSlot":bundle.parsed.attested_slot, "commitment":word });
            let function = if matches!(command, Cmd::ReAnchorCommittee { .. }) {
                OwnerFunction::ReAnchorCommittee
            } else {
                OwnerFunction::SetCommitteeCommitment
            };
            (
                function,
                json!({"committeeCommitment":word,"period":period}),
                trust,
                proposal,
            )
        },
        _ => return Ok(None),
    };
    let chain_id = verify_beacon_write(trust, proposal).await?;
    Ok(Some(PreparedOwnerWrite {
        function,
        params,
        chain_id,
    }))
}

fn beacon_verifier_command(trust: &BeaconTrustArgs) -> tokio::process::Command {
    use std::process::Stdio;
    let mut command = tokio::process::Command::new("python3");
    command
        .arg("-I")
        .arg("-c")
        .arg(include_str!("verify_beacon_anchor.py"))
        .arg("--trusted-anchor")
        .arg(&trust.trusted_beacon_anchor)
        .arg("--request-stdin")
        .arg("--step-prover-bin")
        .arg(&trust.step_prover_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn verify_beacon_write(
    trust: &BeaconTrustArgs,
    proposal: serde_json::Value,
) -> anyhow::Result<u64> {
    use tokio::io::AsyncWriteExt;
    let mut child = beacon_verifier_command(trust).spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no beacon verifier stdin"))?;
    input
        .write_all(&serde_json::to_vec(&json!({
            "proposal": proposal,
            "beaconUrl": trust.beacon_url,
            "independentBeaconUrl": trust.independent_beacon_url,
        }))?)
        .await?;
    drop(input);
    let output = child.wait_with_output().await?;
    anyhow::ensure!(
        output.status.success(),
        "independent beacon anchor verification failed"
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn bridge_keys<'a>(
    light_client: &'a std::path::Path,
    bridge: Option<&'a std::path::Path>,
) -> &'a std::path::Path {
    bridge.unwrap_or(light_client)
}

fn committee_period(
    commitment: &[u8; 32],
    attested: u64,
    period: Option<u64>,
) -> anyhow::Result<u64> {
    anyhow::ensure!(
        *commitment != [0; 32],
        "bundle public inputs carry a zero committee commitment"
    );
    signing_period(attested, period)
}

// The signature can cross a period boundary in the last epoch. Only the
// attested slot is in the bundle, so require the operator's signing period
// then.
fn signing_period(attested: u64, period: Option<u64>) -> anyhow::Result<u64> {
    let period = match period {
        Some(period) => period,
        None if attested % SLOTS_PER_SYNC_PERIOD >= SLOTS_PER_SYNC_PERIOD - 32 => {
            anyhow::bail!(
                "the bundle's attested slot {attested} is in the last epoch of period {}: its \
                 signature may fall in the next one; pass --period",
                attested / SLOTS_PER_SYNC_PERIOD
            )
        },
        None => attested / SLOTS_PER_SYNC_PERIOD,
    };

    Ok(period)
}

fn checkpoint_params(path: &std::path::Path) -> anyhow::Result<serde_json::Value> {
    let params: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let fields = [
        "committeeCommitment",
        "period",
        "finalizedSlot",
        "finalizedBeaconRoot",
        "executionBlockHash",
    ];
    let object = params
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("checkpoint must be a JSON object"))?;
    if object.len() != fields.len() || fields.iter().any(|name| !object.contains_key(*name)) {
        anyhow::bail!("checkpoint requires exactly: {}", fields.join(", "));
    }
    for name in [
        "committeeCommitment",
        "finalizedBeaconRoot",
        "executionBlockHash",
    ] {
        let value: alloy::primitives::U256 = params[name]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("{name} must be a uint256 string"))?
            .parse()?;
        if value.is_zero() {
            anyhow::bail!("{name} must be nonzero");
        }
    }
    for name in ["period", "finalizedSlot"] {
        if params[name].as_u64().is_none() {
            anyhow::bail!("{name} must be a uint64 JSON number");
        }
    }
    Ok(params)
}

struct Owner<C> {
    client: Arc<C>,
    public_key: U256,
    config: AnSubmitConfig,
}

async fn after_chain_check<C: IAckiNacki, F, T>(
    reader: &C,
    light_client: &str,
    expected: u64,
    signer: F,
) -> anyhow::Result<T>
where
    F: FnOnce() -> anyhow::Result<T>,
{
    let config = reader
        .run_getter(light_client, "getConfig", json!({}))
        .await?;
    let chain = config.get("l1ChainId").and_then(|value| {
        value
            .as_u64()
            .map(U256::from)
            .or_else(|| value.as_str()?.parse::<U256>().ok())
    });
    anyhow::ensure!(
        chain == Some(U256::from(expected)),
        "light client chain differs from trusted chain {expected}"
    );
    signer()
}

impl<C: IAckiNacki> Owner<C> {
    async fn verified_write(
        &self,
        write: PreparedOwnerWrite,
        bootstrap_slot: Option<u64>,
    ) -> Result<SubmitOutcome, RelayerError> {
        if let Some(slot) = bootstrap_slot {
            let outcome = self
                .call(
                    OwnerFunction::SetGloasForkSlot,
                    json!({"gloasForkSlot": slot}),
                )
                .await?;
            if !matches!(outcome, SubmitOutcome::Accepted { .. }) {
                return Ok(outcome);
            }
        }
        self.call(write.function, write.params).await
    }

    async fn call(
        &self,
        function: OwnerFunction,
        params: serde_json::Value,
    ) -> Result<SubmitOutcome, RelayerError> {
        self.config
            .call_owner(
                self.client.as_ref(),
                &self.config.light_client,
                function,
                params,
            )
            .await
    }
}

/// A failed precondition: nothing was signed.
fn rejected(reason: impl Into<String>) -> Result<SubmitOutcome, RelayerError> {
    Ok(SubmitOutcome::Rejected {
        reason: reason.into(),
        exit_code: None,
    })
}

struct Flip<C> {
    owner: Owner<C>,
    bridge: Arc<C>,
    bridge_key: U256,
    address: String,
}

impl<C: IAckiNacki> Flip<C> {
    async fn flip_owner(&self) -> Result<SubmitOutcome, RelayerError> {
        let usdc_addr = &self.address;
        let usdc_client = &self.bridge;
        let owner = &self.owner;
        let expected =
            ExtendedAddress::parse(&owner.config.light_client).map_err(RelayerError::from)?;
        // The bridge keeps one light client per source chain, so every read
        // here is keyed by the chain this client follows rather than by
        // `getAnchorConfig`, which names only the one deployed last.
        let lc_cfg = match owner
            .client
            .run_getter(&owner.config.light_client, "getConfig", json!({}))
            .await
        {
            Ok(cfg) => cfg,
            Err(e) => return rejected(format!("light client getConfig failed: {e}")),
        };
        let Some(chain_id) = lc_cfg
            .get("l1ChainId")
            .and_then(|v| v.as_str())
            .map(String::from)
        else {
            return rejected(format!("light client getConfig answered {lc_cfg}"));
        };
        let cfg = match usdc_client
            .run_getter(
                usdc_addr,
                "getLightClient",
                json!({ "l1ChainId": chain_id }),
            )
            .await
        {
            Ok(cfg) => cfg,
            Err(e) => return rejected(format!("getLightClient failed: {e}")),
        };
        let on_chain = cfg.get("value0").and_then(|v| v.as_str()).unwrap_or("");
        if is_zero_tvm_account(on_chain) || !same_tvm_account(on_chain, expected.account_id()) {
            return rejected(format!(
                "getLightClient({chain_id})={on_chain} != AN_LIGHT_CLIENT {}",
                expected.workchain_address()
            ));
        }
        // The bridge and light client take separate transactions. Check the
        // second transaction's owner and bootstrap requirements before the first.
        let uint = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<U256>().ok());
        if uint(&lc_cfg["ownerPubkey"]) != Some(owner.public_key) {
            return rejected("AN_KEYS_PATH must hold the light-client owner key");
        }
        let committee = owner
            .client
            .run_getter(&owner.config.light_client, "getCommitteeState", json!({}))
            .await?;
        if uint(&committee["currentCommittee"]).is_none_or(|value| value.is_zero()) {
            return rejected("flip-owner requires a bootstrapped committee");
        }
        // The flip does not revert a second call, so the getter is the only
        // "already flipped" signal; anything but an explicit `false` sends the
        // call. Every other chain's owner writer stays on.
        let already_off = match usdc_client
            .run_getter(
                usdc_addr,
                "isOwnerAnchorsEnabled",
                json!({ "chainId": chain_id }),
            )
            .await
        {
            Ok(v) => v.get("value0").and_then(|v| v.as_bool()) == Some(false),
            Err(e) => return rejected(format!("isOwnerAnchorsEnabled failed: {e}")),
        };
        let anchors = if already_off {
            format!("eccBridge owner anchors already disabled on chain {chain_id}")
        } else {
            let key = usdc_client
                .run_getter(usdc_addr, "getOwnerPubkey", json!({}))
                .await?;
            if uint(&key["value0"]) != Some(self.bridge_key) {
                return rejected(
                    "expected the eccBridge owner key in AN_BRIDGE_KEYS_PATH (defaults to \
                     AN_KEYS_PATH)",
                );
            }
            match owner
                .config
                .call_owner(
                    usdc_client.as_ref(),
                    usdc_addr,
                    OwnerFunction::DisableOwnerAnchorsOn,
                    json!({ "chainId": chain_id }),
                )
                .await?
            {
                SubmitOutcome::Accepted {
                    tx_hash,
                } => format!(
                    "eccBridge owner anchors disabled on chain {chain_id} (disableOwnerAnchorsOn \
                     tx {})",
                    tx_hash.map(hex::encode).unwrap_or_else(|| "unknown".into())
                ),
                other => return Ok(other),
            }
        };
        info!("{anchors}");
        let failure = |details: String| {
            RelayerError::other(format!(
                "{anchors}. disableOwnerRotation was not confirmed ({details}). Check \
                 getCommitteeState.ownerRotationEnabled. If still enabled, rerun bridge-owner \
                 flip-owner to finish the second step."
            ))
        };
        match owner
            .call(OwnerFunction::DisableOwnerRotation, json!({}))
            .await
        {
            Ok(
                accepted @ SubmitOutcome::Accepted {
                    ..
                },
            ) => Ok(accepted),
            Ok(other) => Err(failure(format!("{other:?}"))),
            Err(error) => Err(failure(error.to_string())),
        }
    }
}
#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use acki_nacki_interface::{
        AckiNackiError, AckiNackiTransaction, ContractCallRequest, TransactionReceipt,
        TransactionStatus,
    };
    use async_trait::async_trait;
    use serde_json::{json, Value};

    use super::*;
    #[test]
    fn checkpoint_file_requires_the_complete_explicit_nonzero_tuple() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("checkpoint.json");
        let valid = serde_json::json!({
            "committeeCommitment": "0xcafe", "period": 1500, "finalizedSlot": 12288000,
            "finalizedBeaconRoot": "0x1234", "executionBlockHash": "0x5678",
        });
        std::fs::write(&file, serde_json::to_vec(&valid).unwrap()).unwrap();
        assert_eq!(checkpoint_params(&file).unwrap(), valid);
        for name in [
            "committeeCommitment",
            "period",
            "finalizedSlot",
            "finalizedBeaconRoot",
            "executionBlockHash",
        ] {
            let mut bad = valid.clone();
            bad.as_object_mut().unwrap().remove(name);
            std::fs::write(&file, serde_json::to_vec(&bad).unwrap()).unwrap();
            assert!(checkpoint_params(&file).is_err(), "missing {name}");
        }
        for bad_hash in ["0x0", "invalid", "-1"] {
            let mut bad = valid.clone();
            bad["executionBlockHash"] = serde_json::json!(bad_hash);
            std::fs::write(&file, serde_json::to_vec(&bad).unwrap()).unwrap();
            assert!(checkpoint_params(&file).is_err(), "{bad_hash}");
        }
    }

    #[tokio::test]
    async fn a_failed_beacon_check_stops_before_reading_owner_keys() {
        let dir = tempfile::tempdir().unwrap();
        let checkpoint = dir.path().join("checkpoint.json");
        std::fs::write(
            &checkpoint,
            serde_json::to_vec(&json!({
                "committeeCommitment":"0xcafe", "period":1500, "finalizedSlot":12288000,
                "finalizedBeaconRoot":"0x1234", "executionBlockHash":"0x5678",
            }))
            .unwrap(),
        )
        .unwrap();
        let error = run(Args {
            cmd: Cmd::ReAnchorCheckpoint {
                checkpoint,
                trust: BeaconTrustArgs {
                    trusted_beacon_anchor: dir.path().join("missing-anchor.json"),
                    beacon_url: "https://beacon-a.invalid".into(),
                    independent_beacon_url: "https://beacon-b.invalid".into(),
                    step_prover_bin: dir.path().join("unused-prover"),
                },
            },
            an_graphql_url: Some("https://unused.invalid/graphql".into()),
            an_keys_path: Some(dir.path().join("owner-key-must-not-be-read.json")),
            an_light_client: Some(extended(&lc())),
            an_sender: Some(extended(&"55".repeat(32))),
        })
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("independent beacon anchor verification failed"),
            "{error}"
        );
        assert!(
            !error.to_string().contains("owner-key-must-not-be-read"),
            "{error}"
        );
    }

    fn lc() -> String {
        "22".repeat(32)
    }

    fn bridge() -> String {
        "1a".repeat(32)
    }

    fn extended(account: &str) -> String {
        format!("{account}::{account}")
    }

    #[derive(Clone)]
    enum Reply {
        Err(String),
        WaitError,
        Reverted(i32),
        Pending,
    }

    /// Records `(account_id, function)` for every getter and call, in order,
    /// in one log shared by the light-client and the bridge client. Each
    /// client stands for one contract's ABI; a call it is asked to send to
    /// the other contract is logged as `"<function> via <account> client"`.
    struct RecordingClient {
        serves: String,
        calls: Arc<Mutex<Vec<(String, String)>>>,
        getter: std::result::Result<Value, String>,
        getters: HashMap<&'static str, std::result::Result<Value, String>>,
        replies: HashMap<&'static str, Reply>,
        sent: Mutex<HashMap<[u8; 32], String>>,
    }

    impl RecordingClient {
        fn new(getter: std::result::Result<Value, String>) -> Self {
            Self {
                serves: String::new(),
                calls: Arc::new(Mutex::new(Vec::new())),
                getter,
                getters: HashMap::new(),
                replies: HashMap::new(),
                sent: Mutex::new(HashMap::new()),
            }
        }

        fn reply(mut self, function: &'static str, reply: Reply) -> Self {
            self.replies.insert(function, reply);
            self
        }

        /// Answer one getter by name; others fall back to the single script.
        fn getter(
            mut self,
            function: &'static str,
            out: std::result::Result<Value, String>,
        ) -> Self {
            self.getters.insert(function, out);
            self
        }

        /// A client for `account`'s contract sharing this one's log and script.
        fn serving(&self, account: String) -> Self {
            Self {
                serves: account,
                calls: self.calls.clone(),
                getter: self.getter.clone(),
                getters: self.getters.clone(),
                replies: self.replies.clone(),
                sent: Mutex::new(HashMap::new()),
            }
        }

        /// The ABIs built into bridge-owner: a call this mock accepts but the
        /// built-in ABI cannot encode would fail only against a live chain,
        /// which is how a missing `getConfig` reached review.
        fn in_abi(account: &str, function: &str) -> bool {
            const LC: &str = eth_light_client_relayer::abi::LIGHT_CLIENT_ABI_JSON;
            const BRIDGE: &str = eth_light_client_relayer::abi::BRIDGE_ABI_JSON;
            // Everything that is not the bridge is a light client: tests
            // use other accounts for it, including the zero one.
            let abi = if account == bridge() { BRIDGE } else { LC };
            serde_json::from_str::<Value>(abi).unwrap()["functions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["name"] == function)
        }

        fn record(&self, account: &str, function: &str) -> usize {
            assert!(
                Self::in_abi(account, function),
                "{function} is missing from the built-in ABI of {account}"
            );
            let entry = if account == self.serves {
                function.to_string()
            } else {
                format!("{function} via {} client", self.serves)
            };
            let mut calls = self.calls.lock().unwrap();
            calls.push((account.to_string(), entry));
            calls.len()
        }

        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl IAckiNacki for RecordingClient {
        async fn send_transaction(
            &self,
            _tx: AckiNackiTransaction,
        ) -> acki_nacki_interface::Result<[u8; 32]> {
            unimplemented!("flip_owner does not send raw transactions")
        }

        async fn call_contract(
            &self,
            call: ContractCallRequest,
        ) -> acki_nacki_interface::Result<[u8; 32]> {
            let function = call.function.clone();
            let n = self.record(call.to.account_id(), &function);
            if let Some(Reply::Err(msg)) = self.replies.get(function.as_str()) {
                return Err(AckiNackiError::ContractError(msg.clone()));
            }
            let hash = [n as u8; 32];
            self.sent.lock().unwrap().insert(hash, function);
            Ok(hash)
        }

        async fn get_transaction_status(
            &self,
            _tx_hash: &[u8; 32],
        ) -> acki_nacki_interface::Result<TransactionStatus> {
            unimplemented!()
        }

        async fn get_transaction_receipt(
            &self,
            _tx_hash: &[u8; 32],
        ) -> acki_nacki_interface::Result<TransactionReceipt> {
            unimplemented!()
        }

        async fn wait_for_confirmation(
            &self,
            tx_hash: &[u8; 32],
            _timeout_secs: u64,
        ) -> acki_nacki_interface::Result<TransactionReceipt> {
            let function = self.sent.lock().unwrap()[tx_hash].clone();
            let (status, exit_code) = match self.replies.get(function.as_str()) {
                Some(Reply::WaitError) => return Err(AckiNackiError::Timeout),
                Some(Reply::Reverted(code)) => (TransactionStatus::Reverted, Some(*code)),
                Some(Reply::Pending) => (TransactionStatus::Pending, None),
                _ => (TransactionStatus::Confirmed, Some(0)),
            };
            let mut receipt = TransactionReceipt::new(*tx_hash, status, None, 0, Vec::new());
            receipt.exit_code = exit_code;
            Ok(receipt)
        }

        async fn get_block_number(&self) -> acki_nacki_interface::Result<u64> {
            unimplemented!()
        }

        async fn get_balance(&self, _address: &str) -> acki_nacki_interface::Result<u64> {
            unimplemented!()
        }

        async fn run_getter(
            &self,
            to: &str,
            function: &str,
            _params: Value,
        ) -> acki_nacki_interface::Result<Value> {
            self.record(ExtendedAddress::parse(to).unwrap().account_id(), function);
            self.getters
                .get(function)
                .cloned()
                .unwrap_or_else(|| self.getter.clone())
                .map_err(AckiNackiError::NetworkError)
        }
    }

    fn submitter(script: RecordingClient) -> (Flip<RecordingClient>, Arc<RecordingClient>) {
        submitter_for(script, lc())
    }

    fn submitter_for(
        script: RecordingClient,
        light_client: String,
    ) -> (Flip<RecordingClient>, Arc<RecordingClient>) {
        let client = Arc::new(script.serving(light_client.clone()));
        let owner = Owner {
            client: client.clone(),
            public_key: U256::from(1),
            config: AnSubmitConfig {
                from: extended(&"33".repeat(32)),
                light_client: extended(&light_client),
                confirm_timeout_secs: 1,
            },
        };
        (
            Flip {
                owner,
                address: extended(&bridge()),
                bridge: Arc::new(script.serving(bridge())),
                bridge_key: U256::from(2),
            },
            client,
        )
    }

    /// Sepolia, as the light client reports it from `getConfig`.
    const CHAIN: &str = "0xaa36a7";

    fn lc_config(chain_id: &str) -> Value {
        json!({
            "l1ChainId": chain_id,
            "usdcBridge": format!("0:{}", bridge()),
            "ownerPubkey": "0x1",
        })
    }

    /// The bridge's per-chain getters: which client serves `CHAIN`, and
    /// whether the owner may still write there.
    fn script(client_of_chain: &str, owner_anchors_enabled: bool) -> RecordingClient {
        RecordingClient::new(Ok(json!({})))
            .getter(
                "getGloasForkSlot",
                Ok(json!({ "gloasForkSlot": 11_296_768u64, "isSet": true })),
            )
            .getter("getConfig", Ok(lc_config(CHAIN)))
            .getter("getOwnerPubkey", Ok(json!({"value0":"0x02"})))
            .getter(
                "getCommitteeState",
                Ok(json!({"currentCommittee":"0x1234"})),
            )
            .getter(
                "getLightClient",
                Ok(json!({ "value0": format!("0:{client_of_chain}") })),
            )
            .getter(
                "isOwnerAnchorsEnabled",
                Ok(json!({ "value0": owner_anchors_enabled })),
            )
    }

    fn call(account: String, function: &str) -> (String, String) {
        (account, function.to_string())
    }

    #[tokio::test]
    async fn wrong_light_client_key_or_missing_committee_leaves_bridge_unchanged() {
        let mut wrong_owner = lc_config(CHAIN);
        wrong_owner["ownerPubkey"] = json!("2");
        for scenario in [
            script(&lc(), true).getter("getConfig", Ok(wrong_owner)),
            script(&lc(), true).getter("getCommitteeState", Ok(json!({"currentCommittee":"0"}))),
            script(&lc(), true).getter("getCommitteeState", Ok(json!({}))),
        ] {
            let (owner, client) = submitter(scenario);
            assert!(matches!(
                owner.flip_owner().await.unwrap(),
                SubmitOutcome::Rejected { .. }
            ));
            assert!(client
                .calls()
                .iter()
                .all(|(_, name)| name.starts_with("get")));
        }
    }

    #[tokio::test]
    async fn flips_bridge_anchors_then_light_client_rotation() {
        let (s, client) = submitter(script(&lc(), true));
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Accepted { .. }
        ));
        assert_eq!(client.calls(), vec![
            call(lc(), "getConfig"),
            call(bridge(), "getLightClient"),
            call(lc(), "getCommitteeState"),
            call(bridge(), "isOwnerAnchorsEnabled"),
            call(bridge(), "getOwnerPubkey"),
            call(bridge(), "disableOwnerAnchorsOn"),
            call(lc(), "disableOwnerRotation"),
        ]);
    }

    /// A client deployed for another chain afterwards moves
    /// `getAnchorConfig`, which this path must not consult: the flip follows
    /// the chain the selected light client reports.
    #[tokio::test]
    async fn a_later_client_on_another_chain_does_not_block_this_one() {
        let other = "44".repeat(32);
        let s = script(&lc(), true).getter(
            "getAnchorConfig",
            Ok(json!({ "lightClient": format!("0:{other}"), "ownerAnchorsEnabled": true })),
        );
        let (s, client) = submitter(s);
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Accepted { .. }
        ));
        assert!(
            !client
                .calls()
                .iter()
                .any(|(_, f)| f.starts_with("getAnchorConfig")),
            "{:?}",
            client.calls()
        );
    }

    #[tokio::test]
    async fn another_light_client_on_the_bridge_sends_nothing() {
        let other = "44".repeat(32);
        let (s, client) = submitter(script(&other, true));
        match s.flip_owner().await.unwrap() {
            SubmitOutcome::Rejected {
                reason, ..
            } => {
                assert!(reason.contains(&other), "{reason}");
                assert!(reason.contains(&lc()), "{reason}");
            },
            other => panic!("{other:?}"),
        }
        assert_eq!(client.calls(), vec![
            call(lc(), "getConfig"),
            call(bridge(), "getLightClient"),
        ]);
    }

    #[tokio::test]
    async fn no_client_deployed_for_the_chain_sends_nothing() {
        // `AN_LIGHT_CLIENT` is zero too, so only the zero check can refuse.
        let zero = "00".repeat(32);
        let (s, client) = submitter_for(script(&zero, true), zero.clone());
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Rejected { .. }
        ));
        assert_eq!(client.calls(), vec![
            call(zero.clone(), "getConfig"),
            call(bridge(), "getLightClient"),
        ]);
    }

    #[tokio::test]
    async fn malformed_getter_output_sends_nothing() {
        let (s, client) =
            submitter(script(&lc(), true).getter("getLightClient", Ok(json!({ "nope": 1 }))));
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Rejected { .. }
        ));
        assert_eq!(client.calls(), vec![
            call(lc(), "getConfig"),
            call(bridge(), "getLightClient"),
        ]);
    }

    #[tokio::test]
    async fn a_light_client_without_a_chain_id_sends_nothing() {
        let (s, client) =
            submitter(script(&lc(), true).getter("getConfig", Ok(json!({ "usdcBridge": "0:1" }))));
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Rejected { .. }
        ));
        assert_eq!(client.calls(), vec![call(lc(), "getConfig"),]);
    }

    #[tokio::test]
    async fn owner_anchors_already_off_goes_straight_to_rotation() {
        let (s, client) = submitter(script(&lc(), false));
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Accepted { .. }
        ));
        assert_eq!(client.calls(), vec![
            call(lc(), "getConfig"),
            call(bridge(), "getLightClient"),
            call(lc(), "getCommitteeState"),
            call(bridge(), "isOwnerAnchorsEnabled"),
            call(lc(), "disableOwnerRotation"),
        ]);
    }

    #[tokio::test]
    async fn missing_owner_anchors_flag_still_disables_them() {
        let (s, client) = submitter(
            script(&lc(), true).getter("isOwnerAnchorsEnabled", Ok(json!({ "nope": 1 }))),
        );
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Accepted { .. }
        ));
        assert_eq!(client.calls()[5], call(bridge(), "disableOwnerAnchorsOn"));
    }

    /// The error text carries addresses and message ids, so a code that
    /// appears in it by chance must not read as "already disabled".
    #[tokio::test]
    async fn failed_disable_stops_before_rotation_whatever_its_text() {
        let text = format!(
            "contract call aborted (exit_code=209) account=0:{}225 OWNER_ANCHORS_DISABLED",
            "ab".repeat(30)
        );
        let client = script(&lc(), true).reply("disableOwnerAnchorsOn", Reply::Err(text));
        let (s, client) = submitter(client);
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Rejected { .. }
        ));
        assert_eq!(client.calls(), vec![
            call(lc(), "getConfig"),
            call(bridge(), "getLightClient"),
            call(lc(), "getCommitteeState"),
            call(bridge(), "isOwnerAnchorsEnabled"),
            call(bridge(), "getOwnerPubkey"),
            call(bridge(), "disableOwnerAnchorsOn"),
        ]);
    }

    #[tokio::test]
    async fn reverted_or_pending_disable_stops_before_rotation() {
        for reply in [Reply::Reverted(225), Reply::Pending] {
            let client = script(&lc(), true).reply("disableOwnerAnchorsOn", reply);
            let (s, client) = submitter(client);
            let out = s.flip_owner().await.unwrap();
            assert!(
                matches!(
                    out,
                    SubmitOutcome::Rejected { .. } | SubmitOutcome::Pending { .. }
                ),
                "{out:?}"
            );
            assert_eq!(client.calls().len(), 6, "{:?}", client.calls());
        }
    }

    #[tokio::test]
    async fn getter_failure_is_a_rejection_not_an_error() {
        let (s, client) =
            submitter(script(&lc(), true).getter("getLightClient", Err("empty boc".into())));
        match s.flip_owner().await.unwrap() {
            SubmitOutcome::Rejected {
                reason, ..
            } => assert!(reason.contains("getLightClient"), "{reason}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(client.calls(), vec![
            call(lc(), "getConfig"),
            call(bridge(), "getLightClient"),
        ]);
    }

    #[tokio::test]
    async fn unscheduled_gloas_still_flips() {
        let (s, client) = submitter(script(&lc(), true).getter(
            "getGloasForkSlot",
            Ok(json!({
                "gloasForkSlot": eth_light_client_relayer::types::GLOAS_NOT_SCHEDULED.to_string(),
                "isSet": true
            })),
        ));
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Accepted { .. }
        ));
        assert!(
            !client.calls().iter().any(|(_, f)| f == "getGloasForkSlot"),
            "{:?}",
            client.calls()
        );
    }

    #[test]
    fn zero_commitment_is_rejected_even_with_an_explicit_period() {
        assert!(committee_period(&[0; 32], 0, Some(0)).is_err());
        assert_eq!(committee_period(&[1; 32], 0, Some(0)).unwrap(), 0);
    }

    #[tokio::test]
    async fn wrong_bridge_key_stops_before_signing() {
        for output in [json!({"value0":"1"}), json!({})] {
            let (s, client) = submitter(script(&lc(), true).getter("getOwnerPubkey", Ok(output)));
            assert!(matches!(
                s.flip_owner().await.unwrap(),
                SubmitOutcome::Rejected { .. }
            ));
            assert_eq!(
                client.calls().last(),
                Some(&call(bridge(), "getOwnerPubkey"))
            );
        }
    }

    #[tokio::test]
    async fn lost_confirmation_reports_both_transaction_hashes() {
        let (s, _) = submitter(script(&lc(), true).reply("disableOwnerRotation", Reply::WaitError));
        let message = s.flip_owner().await.unwrap_err().to_string();
        for hash in ["06", "07"] {
            assert!(message.contains(&hash.repeat(32)), "{message}");
        }
    }

    #[test]
    fn ambiguous_period_needs_the_signing_period() {
        let p = SLOTS_PER_SYNC_PERIOD;
        assert_eq!(signing_period(2 * p - 33, None).unwrap(), 1);
        assert!(signing_period(2 * p - 32, None).is_err());
        assert_eq!(signing_period(2 * p - 1, Some(2)).unwrap(), 2);
        assert_eq!(signing_period(2 * p, None).unwrap(), 2);
    }

    #[test]
    fn bridge_key_defaults_to_the_light_client_key() {
        let lc = std::path::Path::new("lc.json");
        let bridge = std::path::Path::new("bridge.json");
        assert_eq!(bridge_keys(lc, None), lc);
        assert_eq!(bridge_keys(lc, Some(bridge)), bridge);
    }

    #[test]
    fn provider_credentials_are_not_in_the_child_process_arguments() {
        let trust = BeaconTrustArgs {
            trusted_beacon_anchor: "approved-anchor.json".into(),
            beacon_url: "https://operator:private-primary@primary.invalid".into(),
            independent_beacon_url: "https://operator:private-secondary@independent.invalid".into(),
            step_prover_bin: "./chosen-prover".into(),
        };
        let command = beacon_verifier_command(&trust);
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect();
        assert!(args.iter().any(|arg| arg == "--request-stdin"));
        for arg in args {
            assert!(!arg.contains("private-primary"));
            assert!(!arg.contains("private-secondary"));
            assert!(!arg.contains("https://operator:"));
        }
    }

    #[tokio::test]
    async fn destination_chain_is_checked_before_the_signer_is_initialized() {
        for config in [lc_config("1"), json!({}), json!({"l1ChainId": "bad"})] {
            let reader = RecordingClient::new(Ok(config)).serving(lc());
            let touched = std::cell::Cell::new(false);
            let result = after_chain_check(&reader, &extended(&lc()), 11155111, || {
                touched.set(true);
                Ok(())
            })
            .await;
            assert!(result.is_err());
            assert!(!touched.get(), "wrong destination must not read owner keys");
            assert_eq!(reader.calls(), vec![call(lc(), "getConfig")]);
        }
        let reader = RecordingClient::new(Ok(lc_config(CHAIN))).serving(lc());
        let value = after_chain_check(&reader, &extended(&lc()), 11155111, || {
            Ok("signer initialized")
        })
        .await
        .unwrap();
        assert_eq!(value, "signer initialized");
    }

    #[tokio::test]
    async fn verified_bootstrap_orders_writes_and_stops_when_the_fork_slot_is_rejected() {
        for failure in [None, Some(Reply::Reverted(209)), Some(Reply::Pending)] {
            let script = match failure {
                Some(reply) => script(&lc(), true).reply("setGloasForkSlot", reply),
                None => script(&lc(), true),
            };
            let (s, client) = submitter(script);
            let write = PreparedOwnerWrite {
                function: OwnerFunction::SetCommitteeCommitment,
                params: json!({"committeeCommitment": "0x1234", "period": 1500}),
                chain_id: 11155111,
            };
            let outcome = s.owner.verified_write(write, Some(11296768)).await.unwrap();
            if matches!(outcome, SubmitOutcome::Accepted { .. }) {
                assert_eq!(client.calls(), vec![
                    call(lc(), "setGloasForkSlot"),
                    call(lc(), "setCommitteeCommitment")
                ]);
            } else {
                assert_eq!(client.calls(), vec![call(lc(), "setGloasForkSlot")]);
            }
        }
    }

    #[tokio::test]
    async fn unfinished_flip_reports_the_confirmed_transaction_and_recovery() {
        for reply in [
            Reply::Pending,
            Reply::Reverted(225),
            Reply::Err("RPC error".into()),
        ] {
            let (s, _) = submitter(script(&lc(), true).reply("disableOwnerRotation", reply));
            let message = s.flip_owner().await.unwrap_err().to_string();
            for expected in [
                "anchors disabled",
                &"06".repeat(32),
                "disableOwnerRotation",
                "rerun bridge-owner flip-owner",
            ] {
                assert!(message.contains(expected), "{message}");
            }
        }
    }
}
