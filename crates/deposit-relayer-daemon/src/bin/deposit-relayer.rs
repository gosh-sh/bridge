//! Deposit relayer CLI (EVM→AN direction).
//!
//! Subcommands:
//!
//! - `watch` — read-only. Connects to an Ethereum RPC, reads the bridge's
//!   `depositCounter()`, and lists the confirmed `Deposit` events from a
//!   starting id. No proving, no AN side. Handy for confirming the relayer can
//!   see the deposits before running it in earnest.
//!
//! - `prove-one` — finds a single `depositId`, collects its block header and
//!   receipt proof, and writes them to `--out-dir` as `witness.json`: the
//!   `finalizeDeposit` arguments, without an AN node. Pass `--tx-hash` +
//!   `--log-index` to skip `eth_getLogs` and locate the deposit via receipt
//!   only. A deposit an external message cannot carry is written too, with the
//!   value a wallet attaches to send it.
//!
//! - `finalize-one` — checks the `witness.json` of a `prove-one`, then the
//!   deposit's voucher, and sends the witness to `eccBridge.finalizeDeposit` on
//!   Acki Nacki: as an external message, or from the wallet given with
//!   `--an-wallet` and `--an-wallet-keys`. Exits 0 only for a credited deposit.
//!
//! - `daemon` — long-running loop: listen → collect the receipt proof → submit,
//!   with exponential backoff and SIGINT/SIGTERM-aware shutdown. Live submit
//!   uses tvm_client 3.0 (`dapp_id::account_id` addresses); pass `--dry-run` to
//!   mock the AN side. A deposit an external message cannot carry is sent from
//!   the operator's wallet (`--an-wallet`, `--an-wallet-keys`), at most
//!   `--wallet-max-sends-per-day` times in any 24 hours.
//!
//! - `status` — print the state file path.
//!
//! `daemon` writes only into the directories it is given (`--state-dir`,
//! `--log-dir`; bridge-audit#132), and `prove-one` only into `--out-dir`:
//! never the system temp directory, `$HOME` or the current directory. The
//! bridge ABI is built in; no ABI file is read.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use acki_nacki_interface::{IAckiNacki, TvmAckiNacki, TvmClientConfig};
use alloy::{primitives::Address, providers::ProviderBuilder};
use clap::{Parser, Subcommand};
use deposit_relayer_daemon::{
    bridge_abi, fetch_deposit_from_receipt, manual,
    measuring::MeasuringClient,
    prepare_dir, refuse_unrecognised_state, resolve_from_block,
    sender::{deposit_client_abi, SenderCheck, StartCheck},
    state::unix_now_secs,
    wallet::sdk::{SdkWalletIo, SdkWalletRead},
    AnConfig, AnInterfaceSubmitter, AnSubmitter, BackoffConfig, DeploymentIdentity, DepositSource,
    DepositWitness, EthLogSource, MockAnSubmitter, ReceiptWitnessBuilder, Relayer, RelayerConfig,
    RelayerMetrics, RelayerState, ServiceDirs, StateLock, WalletIo, WalletRead, WitnessBuilder,
    BRIDGE_DEPLOY_BLOCK_ENV, LOG_FILE_PREFIX, STATE_FILE_NAME,
};
use tracing::{error, info, warn};
use tvm_client::crypto::KeyPair;

#[derive(Parser, Debug)]
#[command(
    name = "deposit-relayer",
    about = "EVM→Acki Nacki deposit bridge relayer: listen for Deposit events, collect their \
             receipt proofs, finalize on AN."
)]
struct Args {
    /// Removed: the state is a directory now. Kept hidden so an old command
    /// line or `DEPOSIT_RELAYER_STATE` in the environment fails with the
    /// migration hint instead of a bare "unexpected argument".
    #[arg(long, env = "DEPOSIT_RELAYER_STATE", hide = true, global = true)]
    state: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

/// The two directories of `daemon` (bridge-audit#132).
#[derive(clap::Args, Debug)]
struct DirArgs {
    /// Directory for `deposit-relayer-state.json`, its lock and the
    /// temporary file of its atomic write. Created when missing.
    #[arg(long, env = "DEPOSIT_RELAYER_STATE_DIR")]
    state_dir: PathBuf,
    /// Directory for the daemon's own log (one file per day, beside stdout).
    /// Created when missing.
    #[arg(long, env = "DEPOSIT_RELAYER_LOG_DIR")]
    log_dir: PathBuf,
}

/// The operator's wallet of `daemon`: it sends `finalizeDeposit` for a
/// deposit whose receipt check takes more gas than an external message may
/// spend, and pays for it.
#[derive(clap::Args, Debug, Clone)]
struct WalletArgs {
    /// The operator's wallet, an `UpdateCustodianMultisigWallet` (1.x) or
    /// `UpdateCustodianMultisigWallet_v2` (2.x) of one custodian
    /// (`dapp_id::account_id`). Given with `--an-wallet-keys`;
    /// checked at start. Without it a deposit that needs a wallet waits in
    /// `wallet_deposit_ids`. Ignored by `--dry-run`.
    #[arg(long, env = "AN_WALLET", requires = "an_wallet_keys")]
    an_wallet: Option<String>,
    /// Path to the tvm-cli keys JSON of the wallet's custodian.
    #[arg(long, env = "AN_WALLET_KEYS", requires = "an_wallet")]
    an_wallet_keys: Option<PathBuf>,
    /// At most this many sends from the wallet in any 24 hours; `0` keeps
    /// them off (the wallet is still checked at start).
    #[arg(long, env = "WALLET_MAX_SENDS_PER_DAY", default_value_t = 20)]
    wallet_max_sends_per_day: u32,
}

/// The wallet of `finalize-one`, for one send. Named on the command line only:
/// unlike the daemon's, these settings are not read from the environment, so
/// a shell that carries the daemon's settings does not pay from its wallet.
#[derive(clap::Args, Debug, Clone)]
struct OneSendWalletArgs {
    /// A wallet to send `finalizeDeposit` from when an external message
    /// cannot carry the deposit: an `UpdateCustodianMultisigWallet` (1.x) or
    /// `UpdateCustodianMultisigWallet_v2` (2.x) of one custodian
    /// (`dapp_id::account_id`), anyone's. Given with
    /// `--an-wallet-keys`, on the command line only; checked before anything
    /// is sent. It attaches the value `prove-one` names and pays the fees on
    /// top.
    #[arg(long, requires = "an_wallet_keys")]
    an_wallet: Option<String>,
    /// Path to the tvm-cli keys JSON of the wallet's custodian. On the
    /// command line only.
    #[arg(long, requires = "an_wallet")]
    an_wallet_keys: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Read-only: list confirmed Deposit events from `--start`.
    Watch {
        /// EVM JSON-RPC. Must serve `eth_getLogs` back to `--from-block`.
        #[arg(long, env = "RPC_URL", hide_env_values = true)]
        rpc_url: String,
        #[arg(long, env = "BRIDGE_ADDRESS")]
        bridge_address: Address,
        /// Lower bound for the log scan (bridge deploy block). When `0`, falls
        /// back to `BRIDGE_DEPLOY_BLOCK`.
        #[arg(long, default_value_t = 0)]
        from_block: u64,
        /// Confirmation depth before a deposit is surfaced.
        #[arg(long, default_value_t = 12)]
        confirmations: u64,
        /// First depositId to list.
        #[arg(long, default_value_t = 0)]
        start: u64,
        /// How many deposit ids to probe.
        #[arg(long, default_value_t = 16)]
        count: u64,
        /// Optional expected `eth_chainId` (must be a supported deposit chain).
        /// When set, the CLI aborts if the RPC chain does not match.
        #[arg(long, env = "EXPECT_CHAIN_ID")]
        expect_chain_id: Option<u64>,
    },
    /// Find one depositId, write its `finalizeDeposit` arguments to
    /// `--out-dir/witness.json`.
    ///
    /// Refused only when the bridge could not check the deposit within a
    /// transaction's gas. A deposit an external message cannot carry is
    /// written too, and the command says what a wallet attaches to send it
    /// with `finalize-one --an-wallet`.
    ProveOne {
        /// EVM JSON-RPC. Must serve `eth_getLogs`, transaction receipts and
        /// `eth_getBlockReceipts` for at least the last 7 days (30 preferred).
        #[arg(long, env = "RPC_URL", hide_env_values = true)]
        rpc_url: String,
        #[arg(long, env = "BRIDGE_ADDRESS")]
        bridge_address: Address,
        #[arg(long)]
        deposit_id: u64,
        /// Lower bound for the log scan (bridge deploy block). When `0`, falls
        /// back to `BRIDGE_DEPLOY_BLOCK`. Ignored when `--tx-hash` is set.
        #[arg(long, default_value_t = 0)]
        from_block: u64,
        #[arg(long, default_value_t = 12)]
        confirmations: u64,
        /// Deposit transaction hash. With `--log-index`, skips `eth_getLogs`.
        #[arg(long, requires = "log_index")]
        tx_hash: Option<String>,
        /// Receipt-local log index (position in `receipt.logs[]`). Required
        /// with `--tx-hash`.
        #[arg(long, requires = "tx_hash")]
        log_index: Option<u64>,
        /// Where to write `witness.json`. Created when missing.
        #[arg(long)]
        out_dir: PathBuf,
        /// Optional expected `eth_chainId` (must be a supported deposit chain).
        #[arg(long, env = "EXPECT_CHAIN_ID")]
        expect_chain_id: Option<u64>,
    },
    /// Long-running listen→collect→submit loop.
    Daemon {
        #[command(flatten)]
        dirs: DirArgs,
        /// EVM JSON-RPC. Must serve `eth_getLogs`, transaction receipts and
        /// `eth_getBlockReceipts` for at least the last 7 days (30 preferred),
        /// and `eth_getLogs` back to `--from-block` on a start without a
        /// state file. One that keeps ~10 000 blocks cannot catch up after a
        /// stall.
        #[arg(long, env = "RPC_URL", hide_env_values = true)]
        rpc_url: String,
        #[arg(long, env = "BRIDGE_ADDRESS")]
        bridge_address: Address,
        /// Lower bound for the log scan (bridge deploy block). When `0`, falls
        /// back to `BRIDGE_DEPLOY_BLOCK`.
        #[arg(long, default_value_t = 0)]
        from_block: u64,
        #[arg(long, default_value_t = 12)]
        confirmations: u64,
        /// First depositId to target on a fresh start.
        #[arg(long, default_value_t = 0)]
        start_deposit_id: u64,
        /// tvm_client 3.0 endpoint. The host must serve GraphQL *and*
        /// `/v2/messages` (`send_message`). A public gateway that only
        /// answers `/graphql` is not enough. Example:
        /// `http://127.0.0.1:11000/graphql`.
        #[arg(long, env = "AN_GRAPHQL_URL")]
        an_graphql_url: Option<String>,
        /// Path to the unprivileged sender keys for `finalizeDeposit`.
        /// The bridge and light-client owners cannot sign for this service.
        #[arg(long, env = "AN_KEYS_PATH")]
        an_keys_path: Option<String>,
        /// Bridge contract address (`dapp_id::account_id`, SDK 3.0 form).
        #[arg(long, env = "AN_TOKEN_BRIDGE")]
        an_token_bridge: Option<String>,
        /// Relayer signer address (`dapp_id::account_id`, SDK 3.0 form).
        #[arg(long, env = "AN_SENDER")]
        an_sender: Option<String>,
        #[command(flatten)]
        wallet: Box<WalletArgs>,
        /// Run the submit stage against an in-memory mock AN instead of
        /// tvm_client. Nothing is read from Acki Nacki and nothing is sent
        /// from a wallet.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value_t = 5)]
        backoff_initial_secs: u64,
        #[arg(long, default_value_t = 120)]
        backoff_max_secs: u64,
        #[arg(long, default_value_t = 2)]
        backoff_multiplier: u32,
        /// Accept a state file stamped for another deployment (chain or
        /// bridge) by starting it over: progress, scan cursor and parked
        /// ids are discarded and the daemon begins at `--start-deposit-id`.
        #[arg(long)]
        force_state: bool,
        /// After this many consecutive failures on one deposit, park it in
        /// `state.json` and stop retrying it (0 = disabled). Waiting for a
        /// deposit that is not made yet is not a failure. A failed deposit
        /// otherwise stays outstanding and is retried with backoff; it does
        /// not block later ids.
        #[arg(long, env = "SKIP_AFTER_ATTEMPTS", default_value_t = 0)]
        skip_after_attempts: u32,
        /// Base delay in seconds before retrying a failed deposit. Doubled
        /// on each later failure of that id, up to 64×. Anchor waits use the
        /// larger of that failure delay and age / 4 seconds (age component
        /// capped at 60). `0` disables both per-id delays.
        #[arg(long, env = "OUTSTANDING_BACKOFF_SECS", default_value_t = 2)]
        outstanding_backoff_secs: u64,
        /// Warn after this many seconds waiting for an AN block anchor.
        /// `0` warns immediately (default); repeats are limited to once per
        /// 15 minutes per deposit. Set a delay only when block coverage is
        /// monitored separately and anchor delivery latency is understood.
        #[arg(long, env = "ANCHOR_WAIT_WARN_AFTER_SECS", default_value_t = 0)]
        anchor_wait_warn_after_secs: u64,
        /// Allow non-HTTPS GraphQL endpoints for live submit (local dev only).
        #[arg(long)]
        allow_insecure_graphql: bool,
        /// Optional expected `eth_chainId`. The RPC's chain is checked against
        /// the deposit allowlist either way.
        #[arg(long, env = "EXPECT_CHAIN_ID")]
        expect_chain_id: Option<u64>,
        /// Bind address of the Prometheus text exporter (`GET /metrics`), e.g.
        /// `127.0.0.1:9467`. Unset = no exporter. Metric names are listed in
        /// `deposit_relayer_daemon::metrics`.
        #[arg(long, env = "DEPOSIT_RELAYER_METRICS_ADDR")]
        metrics_addr: Option<SocketAddr>,
    },
    /// Send the `witness.json` of a `prove-one` to `eccBridge.finalizeDeposit`
    /// on Acki Nacki, bypassing the Ethereum stages.
    ///
    /// This is the operator path for finalising a specific deposit — one the
    /// daemon parked after `--skip-after-attempts` or set aside in
    /// `wallet_deposit_ids` — and the contract/node readiness self-test.
    /// Anyone can run it for any deposit. The deposit's block must already be
    /// accepted by the AN bridge (exit 224 otherwise).
    ///
    /// The witness is checked first, before anything is read from Acki
    /// Nacki, then the deposit's voucher: a deposit whose voucher exists is
    /// not sent again. A deposit an external message cannot carry is sent
    /// from the wallet of `--an-wallet` and `--an-wallet-keys`, which is all
    /// such a deposit needs: `--an-keys-path` and `--an-sender` only sign an
    /// external message. Nothing is recorded between runs. Exits 0 only when
    /// the deposit is credited: its voucher's callback was found and
    /// succeeded.
    FinalizeOne {
        /// Directory holding `witness.json` — a `prove-one --out-dir`.
        #[arg(long)]
        bundle_dir: PathBuf,
        /// tvm_client 3.0 endpoint. The host must serve GraphQL *and*
        /// `/v2/messages` (`send_message`). A public gateway that only
        /// answers `/graphql` is not enough. Example: shellnet
        /// `https://shellnet.ackinacki.org/graphql`.
        #[arg(long, env = "AN_GRAPHQL_URL")]
        an_graphql_url: String,
        /// Path to a tvm-cli keys JSON that signs the external
        /// `finalizeDeposit` message. Use a key distinct from both the
        /// bridge and light-client owners, also for the wallet. Given with
        /// `--an-sender`. It can be left out with `--an-wallet` and
        /// `--an-wallet-keys`; then a deposit an external message carries is
        /// refused, and nothing is sent.
        #[arg(
            long,
            env = "AN_KEYS_PATH",
            required_unless_present = "an_wallet",
            requires = "an_sender"
        )]
        an_keys_path: Option<String>,
        /// Bridge contract address (`dapp_id::account_id`, SDK 3.0 form).
        #[arg(long, env = "AN_TOKEN_BRIDGE")]
        an_token_bridge: String,
        /// An address in `dapp_id::account_id` form, given with
        /// `--an-keys-path`. An external message has no sender: the address is
        /// checked for its form only, and is used neither to encode nor to
        /// sign the message.
        #[arg(
            long,
            env = "AN_SENDER",
            required_unless_present = "an_wallet",
            requires = "an_keys_path"
        )]
        an_sender: Option<String>,
        #[command(flatten)]
        wallet: OneSendWalletArgs,
    },
    /// Print the state file path and exit.
    Status {
        /// The daemon's state directory.
        #[arg(long, env = "DEPOSIT_RELAYER_STATE_DIR")]
        state_dir: PathBuf,
    },
}

/// Rust's default for an error out of `main` is `Error: {e:?}` on stderr,
/// unredacted: a transport error quotes the RPC URL, key included, and
/// under compose that line lands in the container log on every restart.
#[tokio::main]
async fn main() -> std::process::ExitCode {
    match real_main().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {}", redact_urls(&format!("{e:?}")));
            std::process::ExitCode::FAILURE
        },
    }
}

async fn real_main() -> anyhow::Result<()> {
    let args = Args::parse();
    if let Some(old) = args.state {
        // Before bridge-audit#132 the state was a file path. The lock and
        // the temporary file were derived from it; now they live in the
        // directory with it.
        anyhow::bail!(
            "--state / DEPOSIT_RELAYER_STATE ({}) is gone: the state is a directory now. Move the \
             file into a directory as {} and pass that directory as --state-dir / \
             DEPOSIT_RELAYER_STATE_DIR; see CHANGELOG.md.",
            old.display(),
            deposit_relayer_daemon::STATE_FILE_NAME,
        );
    }
    let log_dir = match &args.cmd {
        Cmd::Daemon {
            dirs, ..
        } => Some(dirs.log_dir.clone()),
        _ => None,
    };
    if let Some(dir) = &log_dir {
        prepare_dir("log", dir).map_err(|e| anyhow::anyhow!(e))?;
    }
    init_tracing(log_dir.as_deref()).map_err(|e| anyhow::anyhow!("log file: {e}"))?;

    match args.cmd {
        Cmd::Status {
            state_dir,
        } => {
            info!(
                "deposit-relayer state file = {}",
                state_dir
                    .join(deposit_relayer_daemon::STATE_FILE_NAME)
                    .display()
            );
            Ok(())
        },
        Cmd::Watch {
            rpc_url,
            bridge_address,
            from_block,
            confirmations,
            start,
            count,
            expect_chain_id,
        } => watch(
            rpc_url,
            bridge_address,
            resolve_from_block(from_block),
            confirmations,
            start,
            count,
            expect_chain_id,
        )
        .await
        .map_err(log_err("watch")),
        Cmd::ProveOne {
            rpc_url,
            bridge_address,
            deposit_id,
            from_block,
            confirmations,
            tx_hash,
            log_index,
            out_dir,
            expect_chain_id,
        } => prove_one(
            rpc_url,
            bridge_address,
            deposit_id,
            resolve_from_block(from_block),
            confirmations,
            tx_hash,
            log_index,
            out_dir,
            expect_chain_id,
        )
        .await
        .map_err(log_err("prove-one")),
        Cmd::FinalizeOne {
            bundle_dir,
            an_graphql_url,
            an_keys_path,
            an_token_bridge,
            an_sender,
            wallet,
        } => finalize_one(
            bundle_dir,
            finalize_one_an_config(
                an_graphql_url,
                an_keys_path,
                an_token_bridge,
                an_sender,
                wallet,
            ),
        )
        .await
        .map_err(log_err("finalize-one")),
        Cmd::Daemon {
            dirs,
            rpc_url,
            bridge_address,
            from_block,
            confirmations,
            start_deposit_id,
            an_graphql_url,
            an_keys_path,
            an_token_bridge,
            an_sender,
            wallet,
            dry_run,
            backoff_initial_secs,
            backoff_max_secs,
            backoff_multiplier,
            force_state,
            skip_after_attempts,
            outstanding_backoff_secs,
            anchor_wait_warn_after_secs,
            allow_insecure_graphql,
            expect_chain_id,
            metrics_addr,
        } => {
            if let Some(addr) = metrics_addr {
                install_metrics_exporter(addr)?;
            }
            let service_dirs = ServiceDirs {
                state: dirs.state_dir,
                log: dirs.log_dir,
            };
            service_dirs.prepare().map_err(|e| anyhow::anyhow!(e))?;
            info!(
                state_dir = %service_dirs.state.display(),
                log_dir = %service_dirs.log.display(),
                "service directories",
            );
            let backoff = BackoffConfig {
                initial: Duration::from_secs(backoff_initial_secs),
                max: Duration::from_secs(backoff_max_secs),
                multiplier: backoff_multiplier,
            };
            backoff.validate().map_err(|e| anyhow::anyhow!(e))?;
            let an_cfg = daemon_an_config(
                an_graphql_url,
                an_keys_path,
                an_token_bridge,
                an_sender,
                &wallet,
            );
            run_daemon(
                service_dirs.state_file(),
                rpc_url,
                bridge_address,
                resolve_from_block(from_block),
                confirmations,
                start_deposit_id,
                an_cfg,
                wallet.wallet_max_sends_per_day,
                dry_run,
                backoff,
                force_state,
                skip_after_attempts,
                outstanding_backoff_secs,
                anchor_wait_warn_after_secs,
                allow_insecure_graphql,
                expect_chain_id,
            )
            .await
            .map_err(log_err("daemon"))
        },
    }
}

/// The Acki Nacki settings of `finalize-one`, from its flags.
fn finalize_one_an_config(
    an_graphql_url: String,
    an_keys_path: Option<String>,
    an_token_bridge: String,
    an_sender: Option<String>,
    wallet: OneSendWalletArgs,
) -> AnConfig {
    AnConfig {
        graphql_url: an_graphql_url,
        keys_path: an_keys_path.unwrap_or_default(),
        token_bridge: an_token_bridge,
        sender: an_sender.unwrap_or_default(),
        wallet: wallet.an_wallet.unwrap_or_default(),
        wallet_keys_path: wallet
            .an_wallet_keys
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        ..AnConfig::default()
    }
}

/// `finalize-one`: the witness is read and checked before anything is read
/// from Acki Nacki; the wallet, when one is given and the deposit needs it, is
/// named and checked before anything is sent; [`manual::finalize_one`] does
/// the rest. Without a
/// signer of its own the command runs on a [`MeasuringClient`], which reads
/// and measures and cannot send.
async fn finalize_one(bundle_dir: PathBuf, an_cfg: AnConfig) -> anyhow::Result<()> {
    let witness = manual::read_witness(&bundle_dir)?;
    let found = manual::witness_identity(&witness)?;
    info!(
        chain_id = found.chain_id,
        evm_bridge = %found.emitter,
        deposit_id = %found.deposit_id,
        block_hash = %witness.block_hash,
        tx_index = witness.tx_index,
        log_index = witness.log_index,
        payload_len = witness.payload_len(),
        gas_path = ?witness.gas_path(),
        "the witness proves this deposit against its own header; whether the bridge accepts the \
         block is the bridge's to say",
    );

    let outcome = if an_cfg.keys_path.is_empty() {
        // The flags allow no signer only with the wallet's.
        let client = Arc::new(MeasuringClient::connect(
            &an_cfg.graphql_url,
            an_cfg.token_bridge_address()?,
            deposit_client_abi(),
        )?);
        send_one(
            &witness,
            client.clone(),
            &an_cfg,
            None,
            manual::External::ChecksOnly(client.as_ref()),
        )
        .await?
    } else {
        let (tvm, sender) = live_client(&an_cfg)?;
        let submitter = AnInterfaceSubmitter::new(tvm.clone(), an_cfg.to_submit_config())
            .with_voucher_check(bridge_abi())?;
        send_one(
            &witness,
            tvm,
            &an_cfg,
            Some(sender),
            manual::External::Sender(&submitter),
        )
        .await?
    };
    info!("{}", outcome.report(&found));
    Ok(())
}

/// The reader and, when it is given and the deposit needs it, the wallet,
/// named and checked, then [`manual::finalize_one`]. For a deposit that does
/// not need a wallet, only the wallet's address given is parsed: its account
/// and its keys file are not read, and neither holds such a deposit back.
async fn send_one<C: IAckiNacki + 'static>(
    witness: &DepositWitness,
    client: Arc<C>,
    an_cfg: &AnConfig,
    sender: Option<[u8; 32]>,
    external: manual::External<'_>,
) -> anyhow::Result<manual::FinalizeOneOutcome> {
    let (reader, io) = if witness.needs_wallet() {
        build_paid_path(client.clone(), an_cfg)?
    } else {
        if let Some((address, _)) = an_cfg.wallet_settings()? {
            info!(
                wallet = %address,
                gas_path = ?witness.gas_path(),
                "the deposit is not one a wallet sends: the wallet's account and its keys file are \
                 not read",
            );
        }
        (build_reader(client.clone(), an_cfg)?, None)
    };
    SenderCheck::start(
        client,
        an_cfg.token_bridge_address()?,
        witness.chain_id,
        sender,
        io.as_ref().map(SdkWalletIo::public_key),
        StartCheck::MustPass,
    )
    .await?;
    if let Some(io) = &io {
        info!(
            wallet = %io.wallet(),
            value_nano_shell = witness.wallet_value(),
            "finalize-one sends from this wallet, attaching this value, unless the deposit's \
             voucher or the checks before a send stop it",
        );
        io.check_wallet().await?;
        info!(
            wallet = %io.wallet(),
            version = ?io.version(),
            "the wallet is a multisig of one custodian with the given key",
        );
    }
    Ok(manual::finalize_one(
        witness,
        &reader,
        io.as_ref().map(|io| io as &dyn WalletIo),
        external,
        unix_now_secs,
        an_cfg.confirm_timeout_secs,
    )
    .await?)
}

/// The live client of either command, signing an external message with the
/// keys of `--an-keys-path`.
fn live_client(an_cfg: &AnConfig) -> anyhow::Result<(Arc<TvmAckiNacki>, [u8; 32])> {
    let keys = read_keys(
        &an_cfg.keys_path,
        "the signer of the external message (--an-keys-path)",
    )?;
    let public = keys
        .decode()
        .map_err(|_| anyhow::anyhow!("invalid key pair in {}", an_cfg.keys_path))?
        .verifying_key()
        .to_bytes();
    Ok((
        Arc::new(
            TvmAckiNacki::connect(TvmClientConfig {
                graphql_endpoints: vec![an_cfg.graphql_url.clone()],
                keys,
                bridge_abi: deposit_client_abi(),
                watch: Default::default(),
            })
            .map_err(|e| anyhow::anyhow!("connect tvm_client: {e}"))?,
        ),
        public,
    ))
}

async fn ensure_supported_rpc_chain(
    provider: &impl alloy::providers::Provider,
    expect_chain_id: Option<u64>,
) -> anyhow::Result<u64> {
    use deposit_relayer_daemon::{is_supported_deposit_chain, supported_deposit_chains_display};
    let id = provider.get_chain_id().await?;
    if !is_supported_deposit_chain(id) {
        anyhow::bail!(
            "RPC eth_chainId {id} is not a supported deposit chain; supported: {}",
            supported_deposit_chains_display()
        );
    }
    if let Some(expected) = expect_chain_id {
        if id != expected {
            anyhow::bail!("RPC eth_chainId {id} != --expect-chain-id {expected}");
        }
    }
    Ok(id)
}

async fn watch(
    rpc_url: String,
    bridge_address: Address,
    from_block: u64,
    confirmations: u64,
    start: u64,
    count: u64,
    expect_chain_id: Option<u64>,
) -> anyhow::Result<()> {
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let chain_id = ensure_supported_rpc_chain(&provider, expect_chain_id).await?;
    let source = EthLogSource::new(provider, bridge_address, from_block, confirmations);

    let counter = source.deposit_counter().await?;
    info!(%bridge_address, chain_id, deposit_counter = %counter, "bridge state");

    for id in start..start.saturating_add(count) {
        match source.fetch(id).await? {
            Some(ev) => info!(
                deposit_id = ev.deposit_id,
                sender = %ev.sender,
                amount = %ev.amount,
                tx = %ev.tx_hash,
                block = ev.block_number,
                "confirmed deposit",
            ),
            None => info!(deposit_id = id, "not visible / not yet confirmed"),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn prove_one(
    rpc_url: String,
    bridge_address: Address,
    deposit_id: u64,
    from_block: u64,
    confirmations: u64,
    tx_hash: Option<String>,
    log_index: Option<u64>,
    out_dir: PathBuf,
    expect_chain_id: Option<u64>,
) -> anyhow::Result<()> {
    if tx_hash.is_none() && from_block == 0 {
        warn!(
            "from_block is 0 and no --tx-hash supplied; eth_getLogs will scan from genesis. Set \
             {BRIDGE_DEPLOY_BLOCK_ENV} or pass --from-block to the bridge deploy block.",
        );
    }

    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    ensure_supported_rpc_chain(&provider, expect_chain_id).await?;

    let event = if let (Some(tx_hash), Some(log_index)) = (tx_hash, log_index) {
        let tx_hash = alloy::primitives::B256::from_str(&tx_hash)
            .map_err(|e| anyhow::anyhow!("invalid --tx-hash: {e}"))?;
        info!(
            deposit_id,
            tx = %tx_hash,
            log_index,
            "fast path: locating deposit via receipt (skipping eth_getLogs)",
        );
        match fetch_deposit_from_receipt(
            &provider,
            bridge_address,
            tx_hash,
            log_index,
            deposit_id,
            confirmations,
        )
        .await?
        {
            Some(e) => e,
            None => {
                anyhow::bail!(
                    "depositId {deposit_id} in tx {tx_hash:#x} not confirmed yet (needs \
                     {confirmations} confirmations)"
                );
            },
        }
    } else {
        let source = EthLogSource::new(provider.clone(), bridge_address, from_block, confirmations);
        match source.fetch(deposit_id).await? {
            Some(e) => e,
            None => {
                anyhow::bail!("depositId {deposit_id} not visible / not confirmed yet");
            },
        }
    };
    info!(
        deposit_id = event.deposit_id,
        tx = %event.tx_hash,
        log_index = event.log_index,
        "found deposit; collecting its block header and receipt proof",
    );

    let builder = ReceiptWitnessBuilder::new(provider, bridge_address);
    let proved = manual::prove_one(&builder, &event, &out_dir).await?;
    let witness = &proved.witness;
    info!(
        file = %proved.path.display(),
        chain_id = witness.chain_id,
        block_number = witness.block_number,
        block_hash = %witness.block_hash,
        tx_index = witness.tx_index,
        log_index = witness.log_index,
        payload_len = witness.payload_len(),
        "wrote the finalizeDeposit arguments",
    );
    if let Some(hint) = proved.wallet_hint() {
        info!("{hint}");
    }
    Ok(())
}

/// The Acki Nacki settings of `daemon`, from its flags.
fn daemon_an_config(
    an_graphql_url: Option<String>,
    an_keys_path: Option<String>,
    an_token_bridge: Option<String>,
    an_sender: Option<String>,
    wallet: &WalletArgs,
) -> AnConfig {
    AnConfig {
        graphql_url: an_graphql_url.unwrap_or_default(),
        keys_path: an_keys_path.unwrap_or_default(),
        token_bridge: an_token_bridge.unwrap_or_default(),
        sender: an_sender.unwrap_or_default(),
        wallet: wallet.an_wallet.clone().unwrap_or_default(),
        wallet_keys_path: wallet
            .an_wallet_keys
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        ..AnConfig::default()
    }
}

/// The wallet path of a live daemon.
struct PaidPath {
    sender_check: SenderCheck,
    /// Reads that need neither the wallet nor its keys: always set, so that
    /// a recorded send is settled by the wallet recorded with it, whatever
    /// wallet is configured now, or none.
    reader: Arc<dyn WalletRead>,
    /// The operator's wallet and its daily cap, when `--an-wallet` is set.
    wallet: Option<(Arc<dyn WalletIo>, u32)>,
}

/// What `--dry-run` runs against: the in-memory mock of the bridge and no
/// wallet path. Nothing is read from Acki Nacki and nothing is signed or
/// sent; wallet settings are ignored, with a warning.
fn dry_run_side(an_cfg: &AnConfig) -> (Arc<MockAnSubmitter>, Option<PaidPath>) {
    if !an_cfg.wallet.is_empty() || !an_cfg.wallet_keys_path.is_empty() {
        warn!(
            wallet = %an_cfg.wallet,
            "--dry-run ignores --an-wallet and --an-wallet-keys: nothing is read from Acki Nacki \
             and nothing is sent from a wallet; a deposit that needs a wallet waits in \
             wallet_deposit_ids"
        );
    }
    (Arc::new(MockAnSubmitter::accepting()), None)
}

/// The reader of the wallet path and, when `--an-wallet` is set, the
/// wallet: built from the settings and the keys file, nothing read from the
/// network yet.
#[allow(clippy::type_complexity)]
fn build_paid_path<C: IAckiNacki + 'static>(
    client: Arc<C>,
    an_cfg: &AnConfig,
) -> anyhow::Result<(SdkWalletRead<C>, Option<SdkWalletIo<C>>)> {
    let reader = build_reader(client, an_cfg)?;
    let Some((address, keys_path)) = an_cfg.wallet_settings()? else {
        return Ok((reader, None));
    };
    let keys = read_keys(&keys_path, &format!("the wallet {address}"))?;
    let io = SdkWalletIo::new(reader.clone(), address, keys)?;
    Ok((reader, Some(io)))
}

/// The reads of the wallet path, which need neither a wallet nor its keys.
fn build_reader<C: IAckiNacki + 'static>(
    client: Arc<C>,
    an_cfg: &AnConfig,
) -> anyhow::Result<SdkWalletRead<C>> {
    Ok(SdkWalletRead::new(
        client,
        an_cfg.sdk_context()?,
        an_cfg.token_bridge_address()?,
        bridge_abi(),
    )?)
}

/// The keys file at `path`, of `whose` keys. Its errors name the path and
/// never what is in the file: a parser's message quotes the content it met,
/// which may be the secret key.
fn read_keys(path: &str, whose: &str) -> anyhow::Result<KeyPair> {
    let json = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("read the keys of {whose} from {path}: {e}"))?;
    serde_json::from_str(&json).map_err(|_| {
        anyhow::anyhow!(
            "{path} is not a keys file of {whose}: a JSON object with `public` and `secret` is \
             expected"
        )
    })
}

/// The wallet path of a live daemon: the reads always, and the operator's
/// wallet when it is set, checked before the first tick, whatever its daily
/// cap. A wallet that fails the check stops the daemon with the reason.
async fn live_paid_path<C: IAckiNacki + 'static>(
    client: Arc<C>,
    an_cfg: &AnConfig,
    max_sends_per_day: u32,
    chain_id: u64,
    sender: [u8; 32],
) -> anyhow::Result<PaidPath> {
    let (reader, io) = build_paid_path(client.clone(), an_cfg)?;
    let sender_check = SenderCheck::start(
        client,
        an_cfg.token_bridge_address()?,
        chain_id,
        Some(sender),
        io.as_ref().map(SdkWalletIo::public_key),
        StartCheck::RetryBeforeSends,
    )
    .await?;
    let wallet = match io {
        None => {
            info!(
                "no --an-wallet: a deposit that needs a wallet waits in wallet_deposit_ids; \
                 configure --an-wallet and --an-wallet-keys, or finalize it by hand with \
                 finalize-one"
            );
            None
        },
        Some(io) => {
            io.check_wallet().await?;
            info!(
                wallet = %io.wallet(),
                version = ?io.version(),
                max_sends_per_day,
                "the operator's wallet is a multisig of one custodian with the given key{}",
                if max_sends_per_day == 0 {
                    "; sends from it are off (--wallet-max-sends-per-day 0)"
                } else {
                    ""
                },
            );
            Some((Arc::new(io) as Arc<dyn WalletIo>, max_sends_per_day))
        },
    };
    Ok(PaidPath {
        sender_check,
        reader: Arc::new(reader),
        wallet,
    })
}

/// `relayer` with the wallet path `paid`, if any.
fn with_paid_path<S, W, A>(relayer: Relayer<S, W, A>, paid: Option<PaidPath>) -> Relayer<S, W, A>
where
    S: DepositSource,
    W: WitnessBuilder,
    A: AnSubmitter,
{
    let Some(paid) = paid else {
        return relayer;
    };
    let relayer = relayer
        .with_sender_check(paid.sender_check)
        .with_wallet_reader(paid.reader);
    match paid.wallet {
        Some((io, max_sends_per_day)) => relayer.with_wallet(io, max_sends_per_day),
        None => relayer,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_daemon(
    state_path: PathBuf,
    rpc_url: String,
    bridge_address: Address,
    from_block: u64,
    confirmations: u64,
    start_deposit_id: u64,
    an_cfg: AnConfig,
    wallet_max_sends_per_day: u32,
    dry_run: bool,
    backoff: BackoffConfig,
    force_state: bool,
    skip_after_attempts: u32,
    outstanding_backoff_secs: u64,
    anchor_wait_warn_after_secs: u64,
    allow_insecure_graphql: bool,
    expect_chain_id: Option<u64>,
) -> anyhow::Result<()> {
    refuse_unrecognised_state(&state_path, STATE_FILE_NAME)?;
    let _state_lock = StateLock::acquire(&state_path)
        .map_err(|e| anyhow::anyhow!("failed to acquire state lock: {e}"))?;

    let existing_state = RelayerState::load(&state_path)?.unwrap_or_default();
    let scan_cursor = Arc::new(Mutex::new(existing_state.scan_done_through_block));

    // Same gate as `watch` / `prove-one`: the AN-side bridge has no allowlist
    // entry for an unsupported chain, so fail before the first deposit.
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let chain_id = ensure_supported_rpc_chain(&provider, expect_chain_id).await?;
    info!(
        chain_id,
        chain = deposit_relayer_daemon::supported_deposit_chain_name(chain_id).unwrap_or("?"),
        "deposit source chain",
    );
    let deployment = DeploymentIdentity::new(chain_id, bridge_address);

    let witness = Arc::new(ReceiptWitnessBuilder::new(provider.clone(), bridge_address));
    let source = Arc::new(
        EthLogSource::new(provider, bridge_address, from_block, confirmations)
            .with_scan_cursor(scan_cursor.clone()),
    );
    deposit_relayer_daemon::metrics::set_build_info();
    spawn_deposit_counter_poller(source.clone());

    let skip_after = if skip_after_attempts == 0 {
        None
    } else {
        Some(skip_after_attempts)
    };

    if dry_run {
        warn!(
            "running in --dry-run mode: receipt proofs are built from the real chain but deposits \
             are 'finalized' only in an in-memory mock AN"
        );
        let (submitter, paid) = dry_run_side(&an_cfg);
        run_daemon_loop(
            state_path,
            start_deposit_id,
            backoff,
            deployment,
            force_state,
            skip_after,
            outstanding_backoff_secs,
            anchor_wait_warn_after_secs,
            scan_cursor,
            source,
            witness,
            submitter,
            paid,
        )
        .await
    } else {
        if !an_cfg.is_live_submit_ready() {
            anyhow::bail!(
                "live submit requires --an-graphql-url, --an-keys-path, --an-token-bridge and \
                 --an-sender (addresses in dapp_id::account_id form). Or pass --dry-run to \
                 exercise the Ethereum side only."
            );
        }
        an_cfg
            .validate_live_graphql_endpoint(allow_insecure_graphql)
            .map_err(|e| anyhow::anyhow!(e))?;
        if !allow_insecure_graphql && an_cfg.graphql_url.starts_with("http://") {
            warn!(
                graphql_url = %an_cfg.graphql_url,
                "GraphQL uses HTTP on loopback or dev; use HTTPS in production",
            );
        }
        let (tvm, sender) = live_client(&an_cfg)?;
        deposit_relayer_daemon::voucher::require_bridge_storage_version(
            tvm.as_ref(),
            &an_cfg.token_bridge_address()?,
        )
        .await?;
        let paid = live_paid_path(
            tvm.clone(),
            &an_cfg,
            wallet_max_sends_per_day,
            chain_id,
            sender,
        )
        .await?;
        let submit_cfg = an_cfg.to_submit_config();
        let submitter =
            AnInterfaceSubmitter::new(tvm, submit_cfg).with_voucher_check(bridge_abi())?;
        run_daemon_loop(
            state_path,
            start_deposit_id,
            backoff,
            deployment,
            force_state,
            skip_after,
            outstanding_backoff_secs,
            anchor_wait_warn_after_secs,
            scan_cursor,
            source,
            witness,
            Arc::new(submitter),
            Some(paid),
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_daemon_loop<S, W, A>(
    state_path: PathBuf,
    start_deposit_id: u64,
    backoff: BackoffConfig,
    deployment: DeploymentIdentity,
    force_state: bool,
    skip_after_attempts: Option<u32>,
    outstanding_backoff_secs: u64,
    anchor_wait_warn_after_secs: u64,
    scan_cursor: Arc<Mutex<Option<u64>>>,
    source: Arc<S>,
    witness: Arc<W>,
    submitter: Arc<A>,
    paid: Option<PaidPath>,
) -> anyhow::Result<()>
where
    S: DepositSource,
    W: WitnessBuilder,
    A: AnSubmitter,
{
    let cfg = RelayerConfig {
        state_path,
        start_deposit_id,
        poll_interval: backoff.initial,
        deployment: Some(deployment),
        force_state,
        skip_after_attempts,
        outstanding_backoff_secs,
        anchor_wait_warn_after_secs,
        scan_cursor: Some(scan_cursor),
    };
    let mut relayer = with_paid_path(Relayer::new(cfg, source, witness, submitter)?, paid);
    let metrics = RelayerMetrics::new();

    let shutdown = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = match signal(SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => {
                    warn!(?e, "failed to install SIGTERM handler; SIGINT only");
                    let _ = tokio::signal::ctrl_c().await;
                    return;
                },
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => info!("SIGINT received"),
                _ = sigterm.recv() => info!("SIGTERM received"),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            info!("SIGINT received");
        }
    };

    info!(?backoff, "deposit daemon starting");
    let summary = relayer
        .run_until_shutdown(backoff, Some(metrics.clone()), shutdown)
        .await?;
    info!(?summary, snapshot = ?metrics.snapshot(), "deposit daemon stopped");
    Ok(())
}

/// Serve the Prometheus text format at `http://<addr>/metrics` for the
/// lifetime of the process. Every `metrics::*` macro in this binary and in
/// `deposit_relayer_daemon` records into it. Same buckets as the AN→ETH
/// relayer, so one scrape config fits both.
fn install_metrics_exporter(addr: SocketAddr) -> anyhow::Result<()> {
    use metrics_exporter_prometheus::PrometheusBuilder;

    const BUCKETS: &[f64] = &[
        0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0,
    ];
    PrometheusBuilder::new()
        .with_http_listener(addr)
        .set_buckets(BUCKETS)
        .map_err(|e| anyhow::anyhow!("metrics exporter buckets: {e}"))?
        .install()
        .map_err(|e| anyhow::anyhow!("metrics exporter on {addr}: {e}"))?;
    deposit_relayer_daemon::metrics::describe();
    info!(%addr, "metrics exporter listening (GET /metrics)");
    Ok(())
}

/// How often the daemon reads `depositCounter()` for the backlog gauge.
const DEPOSIT_COUNTER_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Keep `deposit_relayer_eth_deposit_counter` fresh: one `eth_call` a minute,
/// independent of the tick loop, so the backlog stays visible during long
/// retries.
fn spawn_deposit_counter_poller<P>(source: Arc<EthLogSource<P>>)
where
    P: alloy::providers::Provider<alloy::network::Ethereum> + 'static,
{
    tokio::spawn(async move {
        loop {
            match source.deposit_counter().await {
                Ok(counter) => {
                    let value = u64::try_from(counter).unwrap_or(u64::MAX);
                    metrics::gauge!(deposit_relayer_daemon::metrics::ETH_DEPOSIT_COUNTER)
                        .set(value as f64);
                },
                Err(e) => warn!(error = %e, "depositCounter() poll failed"),
            }
            tokio::time::sleep(DEPOSIT_COUNTER_POLL_INTERVAL).await;
        }
    });
}

fn log_err(stage: &'static str) -> impl Fn(anyhow::Error) -> anyhow::Error {
    move |e| {
        error!(stage, ?e, "command failed");
        e
    }
}

use deposit_relayer_daemon::redact::{redact_urls, Redacting};

/// Daily files kept in the log directory before the oldest is deleted.
const LOG_KEEP_FILES: usize = 14;

/// stdout always; with a log directory also one file per day there
/// (`LOG_FILE_PREFIX.<date>`), written synchronously so nothing is lost when
/// the process exits through `std::process::exit`.
fn init_tracing(log_dir: Option<&Path>) -> std::io::Result<()> {
    use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // Both sinks redact URLs: transport errors quote the RPC URL, key included.
    let stdout = fmt::layer().with_writer(Redacting(std::io::stdout));
    match log_dir {
        Some(dir) => {
            let file_appender = tracing_appender::rolling::RollingFileAppender::builder()
                .rotation(tracing_appender::rolling::Rotation::DAILY)
                .filename_prefix(LOG_FILE_PREFIX)
                .max_log_files(LOG_KEEP_FILES)
                .build(dir)
                .map_err(std::io::Error::other)?;
            let file = fmt::layer()
                .with_ansi(false)
                .with_writer(Redacting(file_appender));
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(stdout)
                .with(file)
                .try_init();
        },
        None => {
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(stdout)
                .try_init();
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use acki_nacki_interface::{
        types::TxHash, AccountHistory, AckiNackiError, AckiNackiTransaction, ContractCallRequest,
        MessageInfo, MockAckiNacki, TransactionReceipt, TransactionStatus,
    };
    use alloy::primitives::{B256, U256};
    use async_trait::async_trait;
    use deposit_relayer_daemon::{
        state::WalletAttempt, DepositEvent, DepositLogRef, InMemoryDepositSource,
        MockWitnessBuilder, TickOutcome,
    };

    use super::*;

    const BRIDGE: &str = "1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c";
    const NOW: u64 = 1_800_000_000;

    fn wallet(account: &str) -> String {
        format!("{}::{account}", "cc".repeat(32))
    }

    /// Parsing reads the process's environment: a test that sets a variable
    /// holds this while it is set, and every parse holds it too.
    static ENVIRONMENT: Mutex<()> = Mutex::new(());

    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        let mut argv = vec![
            "deposit-relayer",
            "daemon",
            "--state-dir",
            "/state",
            "--log-dir",
            "/log",
            "--rpc-url",
            "http://127.0.0.1:1",
            "--bridge-address",
            "0x0000000000000000000000000000000000000001",
        ];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv)
    }

    fn daemon(extra: &[&str]) -> Result<Args, clap::Error> {
        let _environment = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
        parse(extra)
    }

    fn wallet_args(args: Args) -> WalletArgs {
        match args.cmd {
            Cmd::Daemon {
                wallet, ..
            } => *wallet,
            other => panic!("not daemon: {other:?}"),
        }
    }

    #[test]
    fn the_wallet_and_its_keys_are_given_together() {
        let address = wallet(&"dd".repeat(32));
        for one in [vec!["--an-wallet", address.as_str()], vec![
            "--an-wallet-keys",
            "/keys/wallet.json",
        ]] {
            let err = daemon(&one).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{err}"
            );
        }
        let both = wallet_args(
            daemon(&[
                "--an-wallet",
                &address,
                "--an-wallet-keys",
                "/keys/wallet.json",
            ])
            .unwrap(),
        );
        assert_eq!(both.an_wallet.as_deref(), Some(address.as_str()));
        assert_eq!(
            both.an_wallet_keys,
            Some(PathBuf::from("/keys/wallet.json"))
        );
        assert_eq!(both.wallet_max_sends_per_day, 20);
        let none = wallet_args(daemon(&[]).unwrap());
        assert!(none.an_wallet.is_none() && none.an_wallet_keys.is_none());
        let off = wallet_args(daemon(&["--wallet-max-sends-per-day", "0"]).unwrap());
        assert_eq!(off.wallet_max_sends_per_day, 0);
    }

    /// `requires` holds for values given through the environment as it does
    /// for flags.
    #[test]
    fn the_wallet_and_its_keys_from_the_environment_are_given_together() {
        let _environment = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
        let address = wallet(&"dd".repeat(32));
        for (name, value) in [
            ("AN_WALLET", address.as_str()),
            ("AN_WALLET_KEYS", "/keys/wallet.json"),
        ] {
            std::env::set_var(name, value);
            let parsed = parse(&[]);
            std::env::remove_var(name);
            let err = parsed.unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{name}: {err}"
            );
        }
        std::env::set_var("AN_WALLET", &address);
        std::env::set_var("AN_WALLET_KEYS", "/keys/wallet.json");
        std::env::set_var("WALLET_MAX_SENDS_PER_DAY", "0");
        let parsed = parse(&[]);
        for name in ["AN_WALLET", "AN_WALLET_KEYS", "WALLET_MAX_SENDS_PER_DAY"] {
            std::env::remove_var(name);
        }
        let both = wallet_args(parsed.unwrap());
        assert_eq!(both.an_wallet.as_deref(), Some(address.as_str()));
        assert_eq!(
            both.an_wallet_keys,
            Some(PathBuf::from("/keys/wallet.json"))
        );
        assert_eq!(both.wallet_max_sends_per_day, 0);
    }

    /// The signer of `finalize-one`'s external message.
    const SIGNER: [&str; 4] = [
        "--an-keys-path",
        "/keys/sender.json",
        "--an-sender",
        "1a::ee",
    ];

    /// The Acki Nacki settings `finalize-one` builds from its flags, `extra`
    /// after the witness's directory, the endpoint and the bridge, with the
    /// environment as it is.
    fn finalize_one_parse(extra: &[&str]) -> Result<AnConfig, clap::Error> {
        let bridge = format!("{BRIDGE}::{BRIDGE}");
        let mut argv = vec![
            "deposit-relayer",
            "finalize-one",
            "--bundle-dir",
            "/bundle",
            "--an-graphql-url",
            "http://127.0.0.1:1/graphql",
            "--an-token-bridge",
            &bridge,
        ];
        argv.extend_from_slice(extra);
        match Args::try_parse_from(argv)?.cmd {
            Cmd::FinalizeOne {
                an_graphql_url,
                an_keys_path,
                an_token_bridge,
                an_sender,
                wallet,
                ..
            } => Ok(finalize_one_an_config(
                an_graphql_url,
                an_keys_path,
                an_token_bridge,
                an_sender,
                wallet,
            )),
            other => panic!("not finalize-one: {other:?}"),
        }
    }

    fn missing(parsed: Result<AnConfig, clap::Error>, what: &str) {
        assert_eq!(
            parsed.unwrap_err().kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "{what}"
        );
    }

    /// With the wallet flags `finalize-one` needs no signer of its own; the
    /// wallet and its keys come together, as the signer and its address do,
    /// and one of the two is needed.
    #[test]
    fn finalize_one_with_a_wallet_needs_no_signer_of_its_own() {
        let _environment = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
        let address = wallet(&"dd".repeat(32));
        let with_wallet = [
            "--an-wallet",
            address.as_str(),
            "--an-wallet-keys",
            "/keys/wallet.json",
        ];
        let alone = finalize_one_parse(&with_wallet).unwrap();
        let (got, keys) = alone.wallet_settings().unwrap().unwrap();
        assert_eq!(got.to_string(), address);
        assert_eq!(keys, "/keys/wallet.json");
        assert!(alone.keys_path.is_empty() && alone.sender.is_empty());

        let both = finalize_one_parse(&[&with_wallet[..], &SIGNER[..]].concat()).unwrap();
        assert_eq!(both.keys_path, "/keys/sender.json");
        assert_eq!(both.sender, "1a::ee");
        let signer = finalize_one_parse(&SIGNER).unwrap();
        assert!(signer.wallet_settings().unwrap().is_none());

        missing(finalize_one_parse(&[]), "neither");
        missing(
            finalize_one_parse(&[&with_wallet[..], &SIGNER[..2]].concat()),
            "a signer without its address",
        );
        missing(
            finalize_one_parse(&[&with_wallet[..], &SIGNER[2..]].concat()),
            "an address without its signer",
        );
        missing(
            finalize_one_parse(&[&SIGNER[..], &with_wallet[..2]].concat()),
            "a wallet without its keys",
        );
        missing(
            finalize_one_parse(&[&SIGNER[..], &with_wallet[2..]].concat()),
            "keys without their wallet",
        );
    }

    /// Finds no voucher; asked anything else, it says it was not to be.
    struct NoVoucher;

    #[async_trait]
    impl WalletRead for NoVoucher {
        async fn voucher_active(
            &self,
            _: &deposit_relayer_daemon::DepositIdentity,
        ) -> Result<bool, deposit_relayer_daemon::RelayerError> {
            Ok(false)
        }

        async fn voucher_callback(
            &self,
            _: &deposit_relayer_daemon::DepositIdentity,
        ) -> Result<Option<deposit_relayer_daemon::Callback>, deposit_relayer_daemon::RelayerError>
        {
            Err(deposit_relayer_daemon::RelayerError::other(
                "not to be asked",
            ))
        }

        async fn wallet_tx(
            &self,
            _: &str,
            _: &str,
            _: u64,
        ) -> Result<Option<deposit_relayer_daemon::WalletTx>, deposit_relayer_daemon::RelayerError>
        {
            Err(deposit_relayer_daemon::RelayerError::other(
                "not to be asked",
            ))
        }

        async fn bridge_tx(
            &self,
            _: &TxHash,
        ) -> Result<Option<deposit_relayer_daemon::BridgeTx>, deposit_relayer_daemon::RelayerError>
        {
            Err(deposit_relayer_daemon::RelayerError::other(
                "not to be asked",
            ))
        }

        async fn settle(
            &self,
            _: &TxHash,
        ) -> Result<Option<deposit_relayer_daemon::Settled>, deposit_relayer_daemon::RelayerError>
        {
            Err(deposit_relayer_daemon::RelayerError::other(
                "not to be asked",
            ))
        }

        async fn absence(
            &self,
            _: &WalletAttempt,
        ) -> Result<deposit_relayer_daemon::Absence, deposit_relayer_daemon::RelayerError> {
            Err(deposit_relayer_daemon::RelayerError::other(
                "not to be asked",
            ))
        }
    }

    /// An external sender that records its calls; it measures a short message
    /// and finds no block accepted.
    #[derive(Default)]
    struct Recorded(Mutex<Vec<&'static str>>);

    #[async_trait]
    impl manual::BridgeChecks for Recorded {
        async fn encoded_len(
            &self,
            _: &deposit_relayer_daemon::DepositWitness,
        ) -> Result<usize, deposit_relayer_daemon::RelayerError> {
            self.0.lock().unwrap().push("encoded_len");
            Ok(1_000)
        }

        async fn is_block_accepted(
            &self,
            _: u64,
            _: B256,
        ) -> Result<bool, deposit_relayer_daemon::RelayerError> {
            self.0.lock().unwrap().push("is_block_accepted");
            Ok(false)
        }
    }

    #[async_trait]
    impl manual::ExternalFinalize for Recorded {
        async fn submit(
            &self,
            _: &deposit_relayer_daemon::DepositWitness,
        ) -> Result<deposit_relayer_daemon::SubmitOutcome, deposit_relayer_daemon::RelayerError>
        {
            self.0.lock().unwrap().push("submit");
            Err(deposit_relayer_daemon::RelayerError::other(
                "not to be sent",
            ))
        }
    }

    /// A deposit after 250 transfers in its receipt, in a block of its own:
    /// it verifies, and only a wallet can send it.
    fn wallet_path_witness() -> deposit_relayer_daemon::DepositWitness {
        witness_after(250)
    }

    /// A deposit after `transfers` transfers in its receipt, in a block of its
    /// own.
    fn witness_after(transfers: usize) -> deposit_relayer_daemon::DepositWitness {
        use alloy::primitives::{keccak256, Bloom, U64};
        use deposit_receipt::{receipt_proof, RpcLog, RpcReceipt, DEPOSIT_TOPIC0};

        let word = |v: u64| B256::left_padding_from(&v.to_be_bytes());
        let transfer = RpcLog {
            address: Address::repeat_byte(0x7a),
            topics: vec![
                keccak256("Transfer(address,address,uint256)"),
                word(1),
                word(2),
            ],
            data: word(1).to_vec().into(),
        };
        let deposit = RpcLog {
            address: Address::repeat_byte(0x42),
            topics: vec![DEPOSIT_TOPIC0, word(8), word(0xab)],
            data: [word(1_000_000), word(0x77), word(1_760_000_000), word(0x55)]
                .map(|w| w.0)
                .concat()
                .into(),
        };
        let mut logs = vec![transfer.clone(); transfers];
        logs.push(deposit);
        let receipt = |logs: Vec<RpcLog>| {
            RpcReceipt {
                ty: Some(U64::from(2)),
                status: Some(U64::from(1)),
                cumulative_gas_used: U64::from(50_000),
                logs_bloom: Bloom::ZERO,
                logs,
                transaction_hash: B256::ZERO,
                transaction_index: U64::ZERO,
                block_hash: B256::ZERO,
                deposit_nonce: None,
                deposit_receipt_version: None,
            }
            .trie_value()
        };
        let values: Vec<Vec<u8>> = (0..20)
            .map(|i| {
                if i == 5 {
                    receipt(logs.clone())
                } else {
                    receipt(vec![transfer.clone()])
                }
            })
            .collect();
        let (root, receipt_proof) = receipt_proof(&values, 5);
        let header = alloy::rlp::encode(&alloy::consensus::Header {
            number: 9_000_000,
            receipts_root: root,
            ..Default::default()
        });
        deposit_relayer_daemon::DepositWitness {
            chain_id: 421_614,
            block_number: 9_000_000,
            block_hash: keccak256(&header),
            header: header.into(),
            tx_index: 5,
            receipt_proof,
            log_index: u16::try_from(transfers).unwrap(),
        }
    }

    /// `finalize-one` takes its wallet from the command line only: a shell
    /// that carries the daemon's wallet settings does not send from that
    /// wallet. A deposit only a wallet can send is refused with the hint, and
    /// nothing is sent.
    #[tokio::test]
    async fn finalize_one_takes_the_wallet_from_the_command_line_only() {
        let parsed = {
            let _environment = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
            std::env::set_var("AN_WALLET", wallet(&"dd".repeat(32)));
            std::env::set_var("AN_WALLET_KEYS", "/keys/wallet.json");
            let parsed = finalize_one_parse(&SIGNER);
            std::env::remove_var("AN_WALLET");
            std::env::remove_var("AN_WALLET_KEYS");
            parsed
        };
        let cfg = parsed.unwrap();
        assert!(cfg.wallet_settings().unwrap().is_none());
        let (_, io) = build_paid_path(Arc::new(MockAckiNacki::new()), &cfg).unwrap();
        assert!(io.is_none());

        let w = wallet_path_witness();
        assert!(w.needs_wallet(), "{}", w.estimated_gas());
        let external = Recorded::default();
        let err = manual::finalize_one(
            &w,
            &NoVoucher,
            io.as_ref().map(|io| io as &dyn WalletIo),
            manual::External::Sender(&external),
            unix_now_secs,
            cfg.confirm_timeout_secs,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, deposit_relayer_daemon::RelayerError::NeedsWallet(_)),
            "{err:?}"
        );
        assert!(
            err.to_string()
                .contains("--an-wallet <dapp_id::account_id>"),
            "{err}"
        );
        assert_eq!(*external.0.lock().unwrap(), ["encoded_len"]);
    }

    /// The daemon's settings from its flags.
    fn daemon_config(args: Args) -> AnConfig {
        match args.cmd {
            Cmd::Daemon {
                an_graphql_url,
                an_keys_path,
                an_token_bridge,
                an_sender,
                wallet,
                ..
            } => daemon_an_config(
                an_graphql_url,
                an_keys_path,
                an_token_bridge,
                an_sender,
                &wallet,
            ),
            other => panic!("not daemon: {other:?}"),
        }
    }

    /// The signer's keys file of either command, when it is not one or cannot
    /// be read, is named by its path, without what is in it.
    #[test]
    fn a_signer_keys_file_that_is_not_one_is_refused_without_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "5ec2e7".repeat(10);
        let bad = dir.path().join("sender.keys.json");
        std::fs::write(&bad, format!("\"{secret}\"")).unwrap();
        let gone = dir.path().join("missing.json");
        for path in [&bad, &gone] {
            let path = path.to_str().unwrap();
            let configs = [
                daemon_config(
                    daemon(&[
                        "--an-graphql-url",
                        "http://127.0.0.1:1/graphql",
                        "--an-keys-path",
                        path,
                    ])
                    .unwrap(),
                ),
                {
                    let _environment = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
                    finalize_one_parse(&["--an-keys-path", path, "--an-sender", "1a::ee"]).unwrap()
                },
            ];
            for cfg in configs {
                let err = live_client(&cfg).err().unwrap().to_string();
                assert!(err.contains(path), "{err}");
                assert!(!err.contains(&secret), "{err}");
            }
        }
    }

    /// A wallet keys file that is not one is named by its path, without
    /// what is in it: a parser's message quotes the content it met.
    #[test]
    fn a_wallet_keys_file_that_is_not_one_is_refused_without_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "5ec2e7".repeat(10);
        let path = dir.path().join("wallet.keys.json");
        std::fs::write(&path, format!("\"{secret}\"")).unwrap();
        let args = wallet_args(
            daemon(&[
                "--an-wallet",
                &wallet(&"dd".repeat(32)),
                "--an-wallet-keys",
                path.to_str().unwrap(),
            ])
            .unwrap(),
        );
        let err = build_paid_path(Arc::new(MockAckiNacki::new()), &live_config(&args))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains(path.to_str().unwrap()), "{err}");
        assert!(!err.contains(&secret), "{err}");
    }

    fn mock_owners(client: &MockAckiNacki, cfg: &AnConfig, owner: &str, lc_owner: &str) {
        use serde_json::json;
        let address = cfg.token_bridge_address().unwrap();
        let bridge = address.to_string();
        client.set_getter(
            &bridge,
            "getOwnerPubkey",
            json!({}),
            json!({"value0":owner}),
        );
        client.set_getter(
            &bridge,
            "getL2Verifier",
            json!({"l2ChainId":"421614"}),
            json!({"verifier":format!("0:{}", "ab".repeat(32)), "parentChainId":"0xaa36a7"}),
        );
        for l1 in ["1", "560048"] {
            client.set_getter(
                &bridge,
                "getLightClient",
                json!({"l1ChainId":l1}),
                json!({"value0":""}),
            );
        }
        let lc = "34".repeat(32);
        client.set_getter(
            &bridge,
            "getLightClient",
            json!({"l1ChainId":"11155111"}),
            json!({"value0":if lc_owner.is_empty(){String::new()}else{format!("0:{lc}")}}),
        );
        client.set_getter(
            &format!("{}::{lc}", address.dapp_id()),
            "getConfig",
            json!({}),
            json!({"ownerPubkey":lc_owner}),
        );
    }

    #[tokio::test]
    async fn daemon_checks_both_owners_and_rechecks_after_deployment() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = live_config(&wallet_args(daemon(&[]).unwrap()));
        cfg.keys_path = keys_file(dir.path()).display().to_string();
        let public = format!("0x{}", read_keys(&cfg.keys_path, "test").unwrap().public);
        let (_, sender) = live_client(&cfg).unwrap();
        let client = Arc::new(MockAckiNacki::new());
        let start = || live_paid_path(client.clone(), &cfg, 0, 421614, sender);
        assert!(start().await.is_err());
        for (owner, lc_owner, contract) in [
            (public.as_str(), "1", "eccBridge"),
            ("1", public.as_str(), "EthBeaconLightClient"),
        ] {
            mock_owners(&client, &cfg, owner, lc_owner);
            assert!(start()
                .await
                .err()
                .unwrap()
                .to_string()
                .contains(&format!("{contract} owner")));
        }
        mock_owners(&client, &cfg, "1", "2");
        let live = start().await.unwrap();
        mock_owners(&client, &cfg, "1", "0");
        assert!(start().await.is_err());
        let build = |paid, source_chain_id| {
            let source = Arc::new(InMemoryDepositSource::new());
            source.insert(DepositEvent {
                source_chain_id,
                ..wallet_deposit(0)
            });
            with_paid_path(
                Relayer::new(
                    RelayerConfig::new(dir.path().join("state.json")),
                    source,
                    Arc::new(MockWitnessBuilder::new()),
                    Arc::new(MockAnSubmitter::accepting()),
                )
                .unwrap(),
                Some(paid),
            )
        };
        mock_owners(&client, &cfg, "1", "2");
        let err = build(start().await.unwrap(), 42161)
            .tick()
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("deposit chain 42161 differs"),
            "{err}"
        );
        mock_owners(&client, &cfg, &public, "2");
        assert!(matches!(
            build(live, 421614).tick().await,
            Err(deposit_relayer_daemon::RelayerError::OwnerKey { .. })
        ));
        mock_owners(&client, &cfg, "1", "");
        let mut relayer = build(start().await.unwrap(), 421614);
        mock_owners(&client, &cfg, "1", &public);
        assert!(matches!(
            relayer.tick().await,
            Err(deposit_relayer_daemon::RelayerError::OwnerKey { .. })
        ));
    }

    fn keys_file(dir: &Path) -> PathBuf {
        let ctx = deposit_relayer_daemon::voucher::offline_context().unwrap();
        let keys = tvm_client::crypto::generate_random_sign_keys(ctx).unwrap();
        let path = dir.join("wallet.keys.json");
        std::fs::write(&path, serde_json::to_vec(&keys).unwrap()).unwrap();
        path
    }

    fn live_config(wallet_args: &WalletArgs) -> AnConfig {
        daemon_an_config(
            Some("http://127.0.0.1:1/graphql".to_owned()),
            Some("/keys/sender.json".to_owned()),
            Some(format!("{BRIDGE}::{BRIDGE}")),
            Some(wallet(&"ee".repeat(32))),
            wallet_args,
        )
    }

    /// Over the gas an external message may spend: a wallet must send it.
    fn wallet_deposit(id: u64) -> DepositEvent {
        DepositEvent {
            deposit_id: id,
            token: Address::repeat_byte(0x7c),
            sender: Address::repeat_byte(0x11),
            amount: U256::from(1_000_001u64),
            an_account: B256::repeat_byte(0x33),
            timestamp: U256::from(1_700_000_000u64),
            tx_hash: B256::repeat_byte(0xaa),
            log_index: 250,
            block_number: 100 + id,
            block_hash: B256::repeat_byte(0xcd),
            source_contract: Address::repeat_byte(0x22),
            source_chain_id: 1,
        }
    }

    #[tokio::test]
    async fn a_dry_run_with_a_wallet_path_deposit_touches_neither_acki_nacki_nor_the_wallet() {
        let dir = tempfile::tempdir().unwrap();
        // The wallet settings point at a keys file that is not there: a dry
        // run that read them would fail.
        let args = wallet_args(
            daemon(&[
                "--dry-run",
                "--an-wallet",
                &wallet(&"dd".repeat(32)),
                "--an-wallet-keys",
                dir.path().join("missing.json").to_str().unwrap(),
            ])
            .unwrap(),
        );
        let an_cfg = daemon_an_config(None, None, None, None, &args);
        let (submitter, paid) = dry_run_side(&an_cfg);
        assert!(paid.is_none());

        let source = Arc::new(InMemoryDepositSource::new());
        source.insert(wallet_deposit(0));
        let cfg = RelayerConfig {
            outstanding_backoff_secs: 0,
            ..RelayerConfig::new(dir.path().join("state.json"))
        };
        let mut relayer = with_paid_path(
            Relayer::new(
                cfg,
                source,
                Arc::new(MockWitnessBuilder::new()),
                submitter.clone(),
            )
            .unwrap(),
            paid,
        );
        assert!(matches!(
            relayer.tick().await.unwrap(),
            TickOutcome::WalletNeeded {
                deposit_id: 0
            }
        ));
        assert_eq!(relayer.state().wallet_deposit_ids, [0]);
        assert!(
            !submitter.calls().contains(&"submit"),
            "{:?}",
            submitter.calls()
        );
    }

    /// Records the reads the wallet path makes, and has nothing to show.
    #[derive(Default)]
    struct RecordingClient(Mutex<Vec<String>>);

    #[async_trait]
    impl IAckiNacki for RecordingClient {
        async fn send_transaction(
            &self,
            _: AckiNackiTransaction,
        ) -> acki_nacki_interface::Result<TxHash> {
            Err(AckiNackiError::NotImplemented)
        }

        async fn call_contract(
            &self,
            _: ContractCallRequest,
        ) -> acki_nacki_interface::Result<TxHash> {
            Err(AckiNackiError::NotImplemented)
        }

        async fn get_transaction_status(
            &self,
            _: &TxHash,
        ) -> acki_nacki_interface::Result<TransactionStatus> {
            Err(AckiNackiError::NotImplemented)
        }

        async fn get_transaction_receipt(
            &self,
            _: &TxHash,
        ) -> acki_nacki_interface::Result<TransactionReceipt> {
            Err(AckiNackiError::NotImplemented)
        }

        async fn wait_for_confirmation(
            &self,
            _: &TxHash,
            _: u64,
        ) -> acki_nacki_interface::Result<TransactionReceipt> {
            Err(AckiNackiError::NotImplemented)
        }

        async fn get_block_number(&self) -> acki_nacki_interface::Result<u64> {
            Err(AckiNackiError::NotImplemented)
        }

        async fn get_balance(&self, _: &str) -> acki_nacki_interface::Result<u64> {
            Err(AckiNackiError::NotImplemented)
        }

        async fn run_getter(
            &self,
            _: &str,
            method: &str,
            _: serde_json::Value,
        ) -> acki_nacki_interface::Result<serde_json::Value> {
            match method {
                "getOwnerPubkey" => Ok(serde_json::json!({"value0":"1"})),
                "getLightClient" => Ok(serde_json::json!({"value0":""})),
                _ => Err(AckiNackiError::NotImplemented),
            }
        }

        async fn get_message(
            &self,
            message_id: &str,
        ) -> acki_nacki_interface::Result<Option<MessageInfo>> {
            self.0
                .lock()
                .unwrap()
                .push(format!("get_message {message_id}"));
            Ok(None)
        }

        async fn account_transactions(
            &self,
            address: &acki_nacki_interface::ExtendedAddress,
            _: u64,
            _: u64,
        ) -> acki_nacki_interface::Result<AccountHistory> {
            self.0
                .lock()
                .unwrap()
                .push(format!("account_transactions {address}"));
            Ok(AccountHistory {
                transactions: vec![],
                index_time_unix_min: NOW,
            })
        }

        async fn index_time_unix(&self) -> acki_nacki_interface::Result<u64> {
            self.0.lock().unwrap().push("index_time_unix".to_owned());
            Ok(NOW)
        }

        async fn account_state_at_index(
            &self,
            address: &acki_nacki_interface::ExtendedAddress,
        ) -> acki_nacki_interface::Result<(Option<acki_nacki_interface::AccountInfo>, u64)>
        {
            self.0
                .lock()
                .unwrap()
                .push(format!("account_state_at_index {address}"));
            Ok((None, NOW))
        }
    }

    #[tokio::test]
    async fn a_daemon_without_wallet_settings_still_resolves_a_saved_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        // A send recorded from wallet A, then a start with no wallet at all.
        let saved = wallet(&"aa".repeat(32));
        let deposit = DepositEvent {
            source_chain_id: 11155111,
            ..wallet_deposit(0)
        };
        let mut state = RelayerState::default();
        state.record_pending(
            0,
            NOW - 120,
            0,
            Some(DepositLogRef {
                block_number: deposit.block_number,
                tx_hash: deposit.tx_hash,
                log_index: deposit.log_index,
            }),
        );
        state
            .reserve_wallet_attempt(
                WalletAttempt {
                    deposit_id: 0,
                    message_id: "ab".repeat(32),
                    expire_unix: NOW + 60,
                    wallet: saved.clone(),
                    reserved_unix: 0,
                    sent: false,
                    time_ms: 0,
                },
                NOW - 120,
            )
            .unwrap();
        state.save(&path).unwrap();

        let none = wallet_args(daemon(&[]).unwrap());
        let client = Arc::new(RecordingClient::default());
        let paid = live_paid_path(client.clone(), &live_config(&none), 20, 11155111, [1; 32])
            .await
            .unwrap();
        assert!(paid.wallet.is_none());

        let source = Arc::new(InMemoryDepositSource::new());
        source.insert(deposit);
        let cfg = RelayerConfig {
            outstanding_backoff_secs: 0,
            ..RelayerConfig::new(&path)
        };
        let submitter = Arc::new(MockAnSubmitter::accepting());
        let mut relayer = with_paid_path(
            Relayer::new(
                cfg,
                source,
                Arc::new(MockWitnessBuilder::new()),
                submitter.clone(),
            )
            .unwrap()
            .with_clock(|| NOW),
            Some(paid),
        );
        assert!(matches!(
            relayer.tick().await.unwrap(),
            TickOutcome::WalletWaiting {
                deposit_id: 0,
                ..
            }
        ));
        let calls = client.0.lock().unwrap().clone();
        // The saved wallet's state is read, with the index time, from the
        // saved wallet: not past the message's expiry, nothing is decided.
        assert_eq!(calls, [
            format!("get_message {}", "ab".repeat(32)),
            format!("account_transactions {saved}"),
            format!("account_state_at_index {saved}"),
        ]);
        assert!(
            relayer.state().open_wallet_attempt(0).is_some(),
            "still open"
        );
        assert!(!submitter.calls().contains(&"submit"));
    }

    #[tokio::test]
    async fn changing_the_witness_chain_cannot_hide_a_light_client_owner() {
        let cfg = finalize_one_parse(&SIGNER).unwrap();
        let mut witness = witness_after(0);
        witness.chain_id = 42161;
        let external = Recorded::default();
        let client = Arc::new(MockAckiNacki::new());
        let sender = [7; 32];
        mock_owners(&client, &cfg, "1", &format!("0x{}", hex::encode(sender)));
        client.set_getter(
            &cfg.token_bridge_address().unwrap().to_string(),
            "getL2Verifier",
            serde_json::json!({"l2ChainId":"42161"}),
            serde_json::json!({"verifier":"","parentChainId":"0"}),
        );
        let result = send_one(
            &witness,
            client,
            &cfg,
            Some(sender),
            manual::External::Sender(&external),
        )
        .await;
        assert!(result
            .err()
            .unwrap()
            .to_string()
            .contains("EthBeaconLightClient owner"));
        assert!(external.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn finalize_one_refuses_a_witness_from_an_unsupported_chain() {
        let cfg = finalize_one_parse(&SIGNER).unwrap();
        let mut witness = witness_after(0);
        witness.chain_id = 560_048; // Hoodi
        let external = Recorded::default();
        let result = send_one(
            &witness,
            Arc::new(MockAckiNacki::new()),
            &cfg,
            Some([7; 32]),
            manual::External::Sender(&external),
        )
        .await;
        assert!(result
            .err()
            .unwrap()
            .to_string()
            .contains("unsupported deposit chain 560048"));
        assert!(external.0.lock().unwrap().is_empty());
    }

    /// `finalize-one --an-wallet` for a deposit an external message carries
    /// neither reads nor checks the wallet: one that could not send, given
    /// with a keys file that is not there, does not stop the external send.
    #[tokio::test]
    async fn finalize_one_sends_an_external_deposit_whatever_the_wallet_given() {
        let dir = tempfile::tempdir().unwrap();
        let account = "dd".repeat(32);
        let keys = dir.path().join("missing.json");
        let mut extra = SIGNER.to_vec();
        let address = wallet(&account);
        extra.extend_from_slice(&[
            "--an-wallet",
            &address,
            "--an-wallet-keys",
            keys.to_str().unwrap(),
        ]);
        let cfg = finalize_one_parse(&extra).unwrap();
        let client = Arc::new(MockAckiNacki::new());
        client.set_account(&account, acki_nacki_interface::AccountInfo {
            active: false,
            code_hash: None,
            data: None,
        });
        let w = witness_after(0);
        assert_eq!(w.gas_path(), deposit_receipt::GasPath::External);
        let external = Recorded::default();
        let sender = [7; 32];
        mock_owners(&client, &cfg, "1", &format!("0x{}", hex::encode(sender)));
        let refused = send_one(
            &w,
            client.clone(),
            &cfg,
            Some(sender),
            manual::External::Sender(&external),
        )
        .await;
        assert!(refused
            .err()
            .unwrap()
            .to_string()
            .contains("EthBeaconLightClient owner"));
        assert!(external.0.lock().unwrap().is_empty());
        mock_owners(&client, &cfg, "1", "2");
        let got = send_one(
            &w,
            client,
            &cfg,
            Some(sender),
            manual::External::Sender(&external),
        )
        .await;
        let err = got.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!err.contains("not active"), "{err}");
        assert!(
            external.0.lock().unwrap().contains(&"submit"),
            "{:?}: {err}",
            external.0.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn wallet_only_finalize_checks_both_owners_before_using_the_wallet() {
        let dir = tempfile::tempdir().unwrap();
        let path = keys_file(dir.path());
        let keys = path.to_str().unwrap();
        let cfg = finalize_one_parse(&[
            "--an-wallet",
            &wallet(&"dd".repeat(32)),
            "--an-wallet-keys",
            keys,
        ])
        .unwrap();
        let public = format!("0x{}", read_keys(keys, "test").unwrap().public);
        let client = Arc::new(MockAckiNacki::new());
        let checks = Recorded::default();
        for (bridge, lc, contract) in [
            (public.as_str(), "1", "eccBridge"),
            ("1", public.as_str(), "EthBeaconLightClient"),
        ] {
            mock_owners(&client, &cfg, bridge, lc);
            let result = send_one(
                &wallet_path_witness(),
                client.clone(),
                &cfg,
                None,
                manual::External::ChecksOnly(&checks),
            )
            .await;
            assert!(result
                .err()
                .unwrap()
                .to_string()
                .contains(&format!("wallet custodian is the {contract} owner")));
            assert!(checks.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_wallet_that_cannot_send_stops_the_daemon_before_its_first_tick() {
        let dir = tempfile::tempdir().unwrap();
        let account = "dd".repeat(32);
        let keys = keys_file(dir.path());
        let args = wallet_args(
            daemon(&[
                "--an-wallet",
                &wallet(&account),
                "--an-wallet-keys",
                keys.to_str().unwrap(),
                "--wallet-max-sends-per-day",
                "0",
            ])
            .unwrap(),
        );
        let an_cfg = live_config(&args);
        // Built from the settings and the keys, even with sends off.
        let (_, io) = build_paid_path(Arc::new(MockAckiNacki::new()), &an_cfg).unwrap();
        assert_eq!(io.unwrap().wallet(), wallet(&account));
        // Checked before the first tick, even with sends off.
        let client = Arc::new(MockAckiNacki::new());
        client.set_account(&account, acki_nacki_interface::AccountInfo {
            active: false,
            code_hash: None,
            data: None,
        });
        let owner = format!(
            "0x{}",
            read_keys(keys.to_str().unwrap(), "test").unwrap().public
        );
        mock_owners(&client, &an_cfg, &owner, "2");
        let err = live_paid_path(client.clone(), &an_cfg, 0, 11155111, [1; 32])
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("eccBridge owner"));
        mock_owners(&client, &an_cfg, "1", &owner);
        let err = live_paid_path(client.clone(), &an_cfg, 0, 11155111, [1; 32])
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("EthBeaconLightClient owner"));
        mock_owners(&client, &an_cfg, "1", "2");
        let err = live_paid_path(client, &an_cfg, 0, 11155111, [1; 32])
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains(&wallet(&account)) && err.contains("not active"),
            "{err}"
        );
        // Keys that cannot be read stop it too, naming the file.
        let missing = dir.path().join("missing.json");
        let cfg = AnConfig {
            wallet_keys_path: missing.display().to_string(),
            ..an_cfg
        };
        let err = build_paid_path(Arc::new(MockAckiNacki::new()), &cfg)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains(&missing.display().to_string()), "{err}");
    }
}
