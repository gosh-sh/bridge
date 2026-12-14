//! Owner-signed operations. Build and run on the owner's machine.
use std::{path::PathBuf, sync::Arc};

use acki_nacki_interface::{ExtendedAddress, IAckiNacki, TvmAckiNacki, TvmClientConfig};
use alloy::primitives::U256;
use clap::{Parser, Subcommand};
use eth_light_client_relayer::{
    abi::{bridge_abi, light_client_abi},
    le_word_to_uint256_hex,
    redact::{redact_urls, Redacting},
    submitter::{is_zero_tvm_account, same_tvm_account},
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

#[derive(Subcommand)]
enum Cmd {
    /// Install an independently verified finalized checkpoint and committee.
    ReAnchorCheckpoint {
        #[arg(long)]
        checkpoint: PathBuf,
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
    let keys: KeyPair = serde_json::from_slice(&std::fs::read(path)?)?;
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
            })
            .map_err(|e| anyhow::anyhow!("tvm connect: {e}"))?,
        ),
        U256::from_be_bytes(public),
    ))
}

async fn run(args: Args) -> anyhow::Result<()> {
    use anyhow::Context;
    let url = args.an_graphql_url.context("missing --an-graphql-url")?;
    let key = args.an_keys_path.context("missing --an-keys-path")?;
    let usdc = match &args.cmd {
        Cmd::FlipOwner {
            an_usdc_bridge,
            an_bridge_keys_path,
        } => Some((
            an_usdc_bridge.clone(),
            connect(
                &url,
                an_bridge_keys_path.as_deref().unwrap_or(&key),
                bridge_abi(),
            )?
            .0,
        )),
        _ => None,
    };
    let (client, public_key) = connect(&url, &key, light_client_abi())?;
    let owner = Owner {
        client,
        public_key,
        config: AnSubmitConfig {
            from: args.an_sender.context("missing --an-sender")?,
            light_client: args.an_light_client.context("missing --an-light-client")?,
            confirm_timeout_secs: 120,
            usdc_bridge: usdc.as_ref().map(|(address, _)| address.clone()),
        },
        usdc,
    };
    // The daemon reconciles periods and re-anchors from the chain. Never
    // require access to its host or a copy of its state file.
    let outcome = match args.cmd {
        Cmd::ReAnchorCheckpoint {
            checkpoint,
        } => {
            owner
                .call("reAnchorCheckpoint", checkpoint_params(&checkpoint)?)
                .await?
        },
        Cmd::SetGloasForkSlot {
            slot,
        } => {
            owner
                .call("setGloasForkSlot", json!({"gloasForkSlot":slot}))
                .await?
        },
        Cmd::SetCommittee {
            bundle_dir,
            period,
        } => {
            let bundle = StepProofBundle::from_dir(&bundle_dir)?;
            let commitment = bundle.parsed.committee_commitment;
            if commitment == [0u8; 32] {
                anyhow::bail!("bundle public inputs carry a zero committee commitment");
            }
            // The committee is filed under the period it signs in, which the bundle
            // does not carry: the signature slot comes after the attested one, and a
            // header in the last epoch of a period may be signed in the next.
            let attested = bundle.parsed.attested_slot;
            let period = match period {
                Some(period) => period,
                None if attested % SLOTS_PER_SYNC_PERIOD >= SLOTS_PER_SYNC_PERIOD - 32 => {
                    anyhow::bail!(
                        "the bundle's attested slot {attested} is in the last epoch of period {}: \
                         its signature may fall in the next one; pass --period",
                        attested / SLOTS_PER_SYNC_PERIOD
                    )
                },
                None => attested / SLOTS_PER_SYNC_PERIOD,
            };

            info!(period, commitment = %le_word_to_uint256_hex(&commitment), "setCommitteeCommitment");
            owner
                .call(
                    "setCommitteeCommitment",
                    json!({
                        "committeeCommitment":le_word_to_uint256_hex(&commitment),
                        "period":period,
                    }),
                )
                .await?
        },
        Cmd::FlipOwner {
            ..
        } => owner.flip_owner().await?,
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
    usdc: Option<(String, Arc<C>)>,
}

impl<C: IAckiNacki> Owner<C> {
    async fn call(
        &self,
        function: &str,
        params: serde_json::Value,
    ) -> Result<SubmitOutcome, RelayerError> {
        self.config
            .call_on(
                self.client.as_ref(),
                &self.config.light_client,
                function,
                params,
            )
            .await
    }

    async fn flip_owner(&self) -> Result<SubmitOutcome, RelayerError> {
        // `disableOwnerRotation` alone would report a flip while the owner
        // still admits anchors, so both contracts are required.
        let Some((usdc_addr, usdc_client)) = &self.usdc else {
            return Ok(SubmitOutcome::Rejected {
                reason: "flip-owner needs USDCBridge (AN_USDC_BRIDGE)".into(),
            });
        };
        let expected =
            ExtendedAddress::parse(&self.config.light_client).map_err(RelayerError::from)?;
        // The bridge keeps one light client per source chain, so every read
        // here is keyed by the chain this client follows rather than by
        // `getAnchorConfig`, which names only the one deployed last.
        let lc_cfg = match self
            .client
            .run_getter(&self.config.light_client, "getConfig", json!({}))
            .await
        {
            Ok(cfg) => cfg,
            Err(e) => {
                return Ok(SubmitOutcome::Rejected {
                    reason: format!("light client getConfig failed: {e}"),
                })
            },
        };
        let Some(chain_id) = lc_cfg
            .get("l1ChainId")
            .and_then(|v| v.as_str())
            .map(String::from)
        else {
            return Ok(SubmitOutcome::Rejected {
                reason: format!("light client getConfig answered {lc_cfg}"),
            });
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
            Err(e) => {
                return Ok(SubmitOutcome::Rejected {
                    reason: format!("getLightClient failed: {e}"),
                })
            },
        };
        let on_chain = cfg.get("value0").and_then(|v| v.as_str()).unwrap_or("");
        if is_zero_tvm_account(on_chain) || !same_tvm_account(on_chain, expected.account_id()) {
            return Ok(SubmitOutcome::Rejected {
                reason: format!(
                    "getLightClient({chain_id})={on_chain} != AN_LIGHT_CLIENT {}",
                    expected.workchain_address()
                ),
            });
        }
        // The bridge and light client take separate transactions. Check the
        // second transaction's owner and bootstrap requirements before the first.
        let uint = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<U256>().ok());
        if uint(&lc_cfg["ownerPubkey"]) != Some(self.public_key) {
            return Ok(SubmitOutcome::Rejected {
                reason: "AN_KEYS_PATH must hold the light-client owner key".into(),
            });
        }
        let committee = self
            .client
            .run_getter(&self.config.light_client, "getCommitteeState", json!({}))
            .await?;
        if uint(&committee["currentCommittee"]).is_none_or(|value| value.is_zero()) {
            return Ok(SubmitOutcome::Rejected {
                reason: "flip-owner requires a bootstrapped committee".into(),
            });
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
            Err(e) => {
                return Ok(SubmitOutcome::Rejected {
                    reason: format!("isOwnerAnchorsEnabled failed: {e}"),
                })
            },
        };
        if !already_off {
            match self
                .config
                .call_on(
                    usdc_client.as_ref(),
                    usdc_addr,
                    "disableOwnerAnchorsOn",
                    json!({ "chainId": chain_id }),
                )
                .await?
            {
                SubmitOutcome::Accepted {
                    ..
                } => {},
                other => return Ok(other),
            }
        }
        self.call("disableOwnerRotation", json!({})).await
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
    use eth_light_client_relayer::{AnInterfaceSubmitter, AnSubmitter};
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

        /// The ABIs built into the daemon: a call this mock accepts but the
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
                "{function} is missing from the trimmed ABI of {account}"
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

    fn submitter(
        script: RecordingClient,
        with_usdc: bool,
    ) -> (Owner<RecordingClient>, Arc<RecordingClient>) {
        submitter_for(script, with_usdc, lc())
    }

    /// `light_client` is `AN_LIGHT_CLIENT`'s account. The returned client is
    /// the light-client one; its log also holds the bridge client's calls.
    fn submitter_for(
        script: RecordingClient,
        with_usdc: bool,
        light_client: String,
    ) -> (Owner<RecordingClient>, Arc<RecordingClient>) {
        let lc_client = Arc::new(script.serving(light_client.clone()));

        let config = AnSubmitConfig {
            from: extended(&"33".repeat(32)),
            light_client: extended(&light_client),
            confirm_timeout_secs: 1,
            usdc_bridge: with_usdc.then(|| extended(&bridge())),
        };
        let s = Owner {
            client: lc_client.clone(),
            public_key: U256::from(1),
            config,
            usdc: with_usdc.then(|| (extended(&bridge()), Arc::new(script.serving(bridge())))),
        };
        (s, lc_client)
    }

    #[tokio::test]
    async fn daemon_rejects_either_owner_before_sending() {
        for (sender, allowed) in [(1, false), (2, false), (3, true)] {
            let client = script(&lc(), true).getter("getOwnerPubkey", Ok(json!({"value0":"2"})));
            let (s, log) = submitter(client, true);
            let (address, bridge_client) = s.usdc.unwrap();
            let relayer =
                AnInterfaceSubmitter::new(s.client, s.config).with_usdc(address, bridge_client);
            let mut key = [0; 32];
            key[31] = sender;
            assert_eq!(relayer.check_sender(key).await.is_ok(), allowed);
            let mut expected = vec![call(lc(), "getConfig")];
            if sender != 1 {
                expected.push(call(bridge(), "getOwnerPubkey"));
            }
            assert_eq!(log.calls(), expected);
        }
    }

    #[tokio::test]
    async fn trust_getter_preserves_ethereum_hash_byte_order_and_rejects_partial_output() {
        let hash: [u8; 32] = std::array::from_fn(|i| i as u8);
        let output = json!({
            "ethereumPeriod": "1500", "committeePeriod": "1499", "reAnchorsApplied": "1",
            "active": "true", "checkpointReady": true,
            "finalizedSlot": "12288000", "executionBlockHash": format!("0x{}", hex::encode(hash)),
        });
        let (s, _) = submitter(RecordingClient::new(Ok(output.clone())), false);
        let state = AnInterfaceSubmitter::new(s.client, s.config)
            .get_trust_state()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.execution_block_hash, hash);
        assert_eq!(state.ethereum_period, 1500);
        assert!(state.active && state.checkpoint_ready);
        let mut partial = output;
        partial.as_object_mut().unwrap().remove("active");
        let (s, _) = submitter(RecordingClient::new(Ok(partial)), false);
        assert!(AnInterfaceSubmitter::new(s.client, s.config)
            .get_trust_state()
            .await
            .is_err());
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
            let (owner, client) = submitter(scenario, true);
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
        let (s, client) = submitter(script(&lc(), true), true);
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Accepted { .. }
        ));
        assert_eq!(client.calls(), vec![
            call(lc(), "getConfig"),
            call(bridge(), "getLightClient"),
            call(lc(), "getCommitteeState"),
            call(bridge(), "isOwnerAnchorsEnabled"),
            call(bridge(), "disableOwnerAnchorsOn"),
            call(lc(), "disableOwnerRotation"),
        ]);
    }

    /// A client deployed for another chain afterwards moves
    /// `getAnchorConfig`, which this path must not consult: the flip follows
    /// the chain this relayer's own client reports.
    #[tokio::test]
    async fn a_later_client_on_another_chain_does_not_block_this_one() {
        let other = "44".repeat(32);
        let s = script(&lc(), true).getter(
            "getAnchorConfig",
            Ok(json!({ "lightClient": format!("0:{other}"), "ownerAnchorsEnabled": true })),
        );
        let (s, client) = submitter(s, true);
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
        let (s, client) = submitter(script(&other, true), true);
        match s.flip_owner().await.unwrap() {
            SubmitOutcome::Rejected {
                reason,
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
        let (s, client) = submitter_for(script(&zero, true), true, zero.clone());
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
        let (s, client) = submitter(
            script(&lc(), true).getter("getLightClient", Ok(json!({ "nope": 1 }))),
            true,
        );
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
        let (s, client) = submitter(
            script(&lc(), true).getter("getConfig", Ok(json!({ "usdcBridge": "0:1" }))),
            true,
        );
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Rejected { .. }
        ));
        assert_eq!(client.calls(), vec![call(lc(), "getConfig"),]);
    }

    #[tokio::test]
    async fn owner_anchors_already_off_goes_straight_to_rotation() {
        let (s, client) = submitter(script(&lc(), false), true);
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
            true,
        );
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Accepted { .. }
        ));
        assert_eq!(client.calls()[4], call(bridge(), "disableOwnerAnchorsOn"));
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
        let (s, client) = submitter(client, true);
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Rejected { .. }
        ));
        assert_eq!(client.calls(), vec![
            call(lc(), "getConfig"),
            call(bridge(), "getLightClient"),
            call(lc(), "getCommitteeState"),
            call(bridge(), "isOwnerAnchorsEnabled"),
            call(bridge(), "disableOwnerAnchorsOn"),
        ]);
    }

    #[tokio::test]
    async fn reverted_or_pending_disable_stops_before_rotation() {
        for reply in [Reply::Reverted(225), Reply::Pending] {
            let client = script(&lc(), true).reply("disableOwnerAnchorsOn", reply);
            let (s, client) = submitter(client, true);
            let out = s.flip_owner().await.unwrap();
            assert!(
                matches!(
                    out,
                    SubmitOutcome::Rejected { .. } | SubmitOutcome::Pending { .. }
                ),
                "{out:?}"
            );
            assert_eq!(client.calls().len(), 5, "{:?}", client.calls());
        }
    }

    #[tokio::test]
    async fn getter_failure_is_a_rejection_not_an_error() {
        let (s, client) = submitter(
            script(&lc(), true).getter("getLightClient", Err("empty boc".into())),
            true,
        );
        match s.flip_owner().await.unwrap() {
            SubmitOutcome::Rejected {
                reason,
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
        let (s, client) = submitter(
            script(&lc(), true).getter(
                "getGloasForkSlot",
                Ok(json!({
                    "gloasForkSlot": eth_light_client_relayer::types::GLOAS_NOT_SCHEDULED.to_string(),
                    "isSet": true
                })),
            ),
            true,
        );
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

    #[tokio::test]
    async fn without_the_bridge_client_nothing_is_sent() {
        let (s, client) = submitter(script(&lc(), true), false);
        assert!(matches!(
            s.flip_owner().await.unwrap(),
            SubmitOutcome::Rejected { .. }
        ));
        assert!(client.calls().is_empty());
    }
}
