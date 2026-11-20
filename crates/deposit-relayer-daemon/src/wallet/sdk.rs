//! [`WalletRead`] and [`WalletIo`] over `tvm_client` and an [`IAckiNacki`]
//! client: [`SdkWalletRead`] reads what the node's index and account states
//! show, [`SdkWalletIo`] signs, runs locally and sends from the operator's
//! `UpdateCustodianMultisigWallet_v2`.
//!
//! Each method reports what it observed and nothing it inferred. A read that
//! fails is an `Err`; "not visible in this node's index" is never "did not
//! happen"; the message sent is the one that was signed and recorded, handed
//! to the node with `send_message` and awaited with `wait_for_transaction`.
//! Nothing here re-encodes a message or hands it over a second time (the
//! SDK's own deliveries of the same message are described at
//! [`classify_send`]).

use std::sync::{Arc, OnceLock};

use acki_nacki_interface::{
    types::TxHash, AccountTransaction, ChildOutcome, ExtendedAddress, IAckiNacki,
};
use alloy::primitives::{Address, U256};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::OnceCell;
use tracing::{debug, warn};
use tvm_block::{CurrencyCollection, InternalMessageHeader, Message, MsgAddressInt, Serializable};
use tvm_client::{
    abi::{
        decode_message_body, encode_message, encode_message_body, Abi, CallSet, FunctionHeader,
        ParamsOfDecodeMessageBody, ParamsOfEncodeMessage, ParamsOfEncodeMessageBody, Signer,
    },
    account::{get_account, ParamsOfGetAccount},
    crypto::KeyPair,
    error::ClientError,
    processing::{
        send_message, wait_for_transaction, ParamsOfSendMessage, ParamsOfWaitForTransaction,
        ResultOfProcessMessage, ResultOfSendMessage,
    },
    tvm::{
        run_executor, run_tvm, AccountForExecutor, ExecutionOptions, ParamsOfRunExecutor,
        ParamsOfRunTvm,
    },
    ClientContext,
};

use super::{
    BridgeTx, Callback, LocalRun, RecoveryDetails, SendAnswer, Settled, SignedSend, WalletIo,
    WalletRead,
};
use crate::{
    error::RelayerError,
    state::{unix_now_secs, WalletAttempt},
    submitter::{finalize_verdict, FinalizeVerdict},
    voucher::{self, DepositIdentity},
    witness::DepositWitness,
};

/// The ABI of `UpdateCustodianMultisigWallet_v2`, whose `sendTransaction`
/// takes the recipient's `dapp_id` as its seventh parameter.
pub const WALLET_ABI_JSON: &str =
    include_str!("../../abi/UpdateCustodianMultisigWallet_v2.abi.json");

/// The name the v2 wallet's `getVersion` answers with.
pub const WALLET_CONTRACT: &str = "UpdateCustodianMultisigWallet_v2";

/// The blockchain config an Acki Nacki node executes under, a copy of the
/// node's `node/blockchain.conf.json`, which the node compiles in. The local
/// runs take the gas limits and prices, the forwarding prices, the special
/// accounts and the capabilities from it: the config built into `tvm_client`
/// allows a tenth of the gas, and the bridge's account is one of the node's
/// special accounts.
pub const NODE_BLOCKCHAIN_CONFIG_JSON: &str = include_str!("../../an/blockchain.conf.json");

/// How long a signed wallet message stays valid. The wallet path sends it
/// only with at least 30 seconds of that left, after the wallet's local run
/// and a durable save of the attempt.
pub const WALLET_MESSAGE_LIFETIME_SECS: u64 = 120;

/// The bridge's USDC currency, the only deposit token this bridge registers.
const USDC_ECC_ID: u32 = 3;

/// `sendTransaction` flags: the wallet pays the forwarding fee on top of the
/// value.
const SEND_FLAGS: u8 = 1;

/// The wallet's ABI as `tvm_client` wants it.
pub fn wallet_abi() -> Abi {
    Abi::Json(WALLET_ABI_JSON.to_owned())
}

fn sdk_err(what: &str, e: impl std::fmt::Display) -> RelayerError {
    RelayerError::AckiNacki(format!("{what}: {e}"))
}

// ─────────────────────────────────────────────────────────────────────
// Local runs
// ─────────────────────────────────────────────────────────────────────

/// [`NODE_BLOCKCHAIN_CONFIG_JSON`] as the BOC `run_executor` takes.
pub fn node_blockchain_config() -> Result<String, RelayerError> {
    static CONFIG: OnceLock<Result<String, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let map: serde_json::Map<String, Value> =
                serde_json::from_str(NODE_BLOCKCHAIN_CONFIG_JSON).map_err(|e| e.to_string())?;
            let params = tvm_block_json::parse_config(&map).map_err(|e| e.to_string())?;
            let bytes = params.write_to_bytes().map_err(|e| e.to_string())?;
            Ok(tvm_types::base64_encode(bytes))
        })
        .clone()
        .map_err(|e| sdk_err("the node's blockchain config", e))
}

/// The body of the internal `finalizeDeposit` call for `witness`: the
/// wallet's `payload`, and what the bridge's local run is given.
pub async fn finalize_body(
    ctx: &Arc<ClientContext>,
    bridge_abi: &Abi,
    witness: &DepositWitness,
) -> Result<String, RelayerError> {
    Ok(encode_message_body(ctx.clone(), ParamsOfEncodeMessageBody {
        abi: bridge_abi.clone(),
        call_set: CallSet {
            function_name: "finalizeDeposit".to_owned(),
            header: None,
            input: Some(witness.finalize_params()),
        },
        is_internal: true,
        signer: Signer::None,
        processing_try_index: None,
        address: None,
        signature_id: None,
    })
    .await
    .map_err(|e| sdk_err("encode the finalizeDeposit body", e))?
    .body)
}

/// The bounceable internal message `from` sends `to` with `value` attached
/// and `body_base64` as its body: what the wallet's transfer produces.
pub fn internal_message(
    from: &ExtendedAddress,
    to: &ExtendedAddress,
    value: u64,
    body_base64: &str,
) -> Result<String, RelayerError> {
    let address = |a: &ExtendedAddress| {
        a.workchain_address()
            .parse::<MsgAddressInt>()
            .map_err(|e| sdk_err("address", e))
    };
    let body = tvm_types::base64_decode(body_base64)
        .map_err(|e| sdk_err("body", e))
        .and_then(|bytes| tvm_types::read_single_root_boc(bytes).map_err(|e| sdk_err("body", e)))?;
    let header = InternalMessageHeader::with_addresses_and_bounce(
        address(from)?,
        address(to)?,
        CurrencyCollection::with_grams(value),
        true,
    );
    let message = Message::with_int_header_and_body(
        header,
        tvm_types::SliceData::load_cell(body).map_err(|e| sdk_err("body", e))?,
    );
    Ok(tvm_types::base64_encode(
        message
            .write_to_bytes()
            .map_err(|e| sdk_err("message", e))?,
    ))
}

/// How much of a local run must succeed for [`LocalRun::ok`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Judge {
    /// The whole transaction: not aborted, and its compute phase succeeded
    /// with exit code 0.
    Transaction,
    /// The compute phase alone, succeeded with exit code 0.
    ComputePhase,
}

/// Runs `message` locally on the account `account_boc`, as the whole
/// transaction a node would execute (storage, credit, compute and action
/// phases, the fees of each), under the node's blockchain config.
///
/// The gas is what the executor grants: for an internal message, what its
/// value buys at the node's gas price, up to the node's limit, until the
/// contract accepts it; for an external message, the node's gas credit.
/// Nothing is unlimited and no balance is added.
///
/// `ok` is decided by `judge`. The exit code is the compute phase's when it
/// failed or exited non-zero, otherwise the action phase's result code when
/// that is non-zero. An external message the account refuses before it
/// accepts it, a compute phase the account cannot run (no state, no gas) and
/// a message the executor refuses for the size of its cell tree are `ok:
/// false`; the last two carry no code. Any other failure of the run is an
/// `Err`.
pub async fn run_locally(
    ctx: &Arc<ClientContext>,
    account_boc: &str,
    message: &str,
    judge: Judge,
) -> Result<LocalRun, RelayerError> {
    let result = run_executor(ctx.clone(), ParamsOfRunExecutor {
        message: message.to_owned(),
        account: AccountForExecutor::Account {
            boc: account_boc.to_owned(),
            unlimited_balance: Some(false),
        },
        execution_options: Some(node_options()?),
        abi: None,
        // The aborted transaction is returned, not turned into an error: its
        // phases say what failed.
        skip_transaction_check: Some(true),
        boc_cache: None,
        return_updated_account: Some(false),
    })
    .await;
    match result {
        Ok(run) => Ok(judge_transaction(&run.transaction, judge)),
        Err(e) => refused_by_account(&e).ok_or_else(|| sdk_err("local run", e)),
    }
}

fn node_options() -> Result<ExecutionOptions, RelayerError> {
    Ok(ExecutionOptions {
        blockchain_config: Some(node_blockchain_config()?),
        ..Default::default()
    })
}

fn judge_transaction(tx: &Value, judge: Judge) -> LocalRun {
    let compute = &tx["compute"];
    let compute_code = compute["exit_code"].as_i64().map(|c| c as i32);
    let computed = compute["success"].as_bool() == Some(true) && compute_code == Some(0);
    let aborted = tx["aborted"].as_bool() != Some(false);
    let ok = match judge {
        Judge::Transaction => computed && !aborted,
        Judge::ComputePhase => computed,
    };
    let action_code = tx["action"]["result_code"]
        .as_i64()
        .map(|c| c as i32)
        .filter(|c| *c != 0);
    let exit_code = match compute_code {
        Some(0) | None => action_code.or(compute_code),
        code => code,
    };
    LocalRun {
        ok,
        exit_code,
    }
}

/// An executor error that is the account refusing the message, as `ok:
/// false`: a contract exception before it accepted the message (with its
/// code), no gas, no state, a frozen or suspended account. A cell tree over
/// the executor's limit is one too: the node records such a message as a
/// compute phase skipped for a bad state (acki-nacki
/// `node/src/block/producer/builder/build_actions.rs:366-371`), so it does
/// not run. `None` for any other error, such as an unreadable account or
/// message.
fn refused_by_account(e: &ClientError) -> Option<LocalRun> {
    use tvm_client::tvm::ErrorCode;
    let exit_code = e
        .data()
        .get("exit_code")
        .and_then(Value::as_i64)
        .map(|c| c as i32);
    let refused = [
        ErrorCode::ContractExecutionError as u32,
        ErrorCode::LowBalance as u32,
        ErrorCode::AccountCodeMissing as u32,
        ErrorCode::AccountFrozenOrDeleted as u32,
        ErrorCode::AccountIsSuspended as u32,
    ]
    .contains(&e.code());
    let too_large = e.code() == ErrorCode::UnknownExecutionError as u32
        && e.message()
            .contains(&tvm_types::cell::DataCellError::MaxBOCSizeExceeded.to_string());
    (refused || too_large).then_some(LocalRun {
        ok: false,
        exit_code: exit_code.filter(|_| refused),
    })
}

// ─────────────────────────────────────────────────────────────────────
// The node's answer to `send_message`
// ─────────────────────────────────────────────────────────────────────

/// The node's own code for a refusal, the `code` of its `/v2/messages` error,
/// which the SDK files under `node_error.extensions`.
fn node_code(e: &ClientError) -> Option<&str> {
    e.data()
        .pointer("/node_error/extensions/code")
        .and_then(Value::as_str)
}

fn node_exit_code(e: &ClientError) -> Option<i32> {
    e.data()
        .pointer("/node_error/extensions/details/exit_code")
        .and_then(Value::as_i64)
        .and_then(|c| i32::try_from(c).ok())
}

fn is_tx_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Classifies the node's answer to `send_message` of the wallet's message.
///
/// Only an answer for which the node's own code shows the message cannot run
/// frees the attempt ([`SendAnswer::NotTaken`]). The wallet's exit code, or an
/// answer with `aborted = true`, is the wallet refusing it. Everything else,
/// known or unknown, is in doubt. The code references are to the acki-nacki
/// node's source (`http-server/src/api/ext_messages/`,
/// `node/src/external_messages/thread_state.rs`,
/// `node/src/block/producer/builder/build_actions.rs`).
///
/// The SDK delivers the same message again, unchanged, after a network error
/// and when the node redirects it to another producer
/// (`tvm_client/src/net/server_link.rs`, `query_http` and `send_message`);
/// the answer classified here is the last delivery's.
pub fn classify_send(result: Result<ResultOfSendMessage, ClientError>) -> SendAnswer {
    match result {
        Ok(answer) => classify_result(answer),
        Err(e) => classify_error(&e),
    }
}

fn classify_result(answer: ResultOfSendMessage) -> SendAnswer {
    let message = answer
        .message_hash
        .clone()
        .unwrap_or_else(|| "?".to_owned());
    let tx = answer.tx_hash.clone().unwrap_or_else(|| "?".to_owned());
    // A result is answered only for a transaction whose compute phase exited
    // 0 and that has no error (`ext_messages/mod.rs:75`); it carries the
    // transaction's `aborted` (`:89`). An aborted transaction of an external
    // message is not put in the block (`build_actions.rs:418-436`), so no
    // transaction will show for it.
    if answer.aborted == Some(true) {
        return SendAnswer::WalletRefused {
            reason: format!(
                "the node ran the wallet's message {message} and its transaction {tx} aborted \
                 (exit_code={:?}); the wallet's action phase failed, so nothing was sent to the \
                 bridge",
                answer.exit_code
            ),
        };
    }
    if let Some(code) = answer.exit_code.filter(|c| *c != 0) {
        return SendAnswer::WalletRefused {
            reason: format!("the wallet refused its message {message} with exit code {code}"),
        };
    }
    // Without a transaction hash nothing can be awaited: the node prints
    // "None" when the feedback has none (`ext_messages/mod.rs:73`).
    match answer.tx_hash.filter(|h| is_tx_hash(h)) {
        Some(tx_hash) => SendAnswer::Accepted {
            tx_hash: tx_hash.to_ascii_lowercase(),
        },
        None => SendAnswer::InDoubt {
            reason: format!(
                "the node answered for message {message} without a transaction hash ({tx})"
            ),
        },
    }
}

fn classify_error(e: &ClientError) -> SendAnswer {
    let detail = || {
        format!(
            "{} (code {}): {}",
            node_code(e).unwrap_or("no node code"),
            e.code(),
            e.message()
        )
    };
    match node_code(e) {
        // The compute phase of the wallet's transaction exited non-zero; the
        // node answers with its exit code (`build_actions.rs:3133-3143`). The
        // transaction is aborted and not put in the block. A block that is
        // given up hands its messages back to the queue
        // (`block_producer.rs:708, 874`), and the message meets the same
        // wallet state again; should a later run go through all the same, the
        // voucher, checked from its account before any next send, shows it.
        Some("TVM_ERROR") => match node_exit_code(e).filter(|c| *c != 0) {
            Some(code) => SendAnswer::WalletRefused {
                reason: format!(
                    "the wallet refused its message with exit code {code}: {}",
                    detail()
                ),
            },
            None => SendAnswer::InDoubt {
                reason: format!(
                    "the node reported a TVM error without an exit code: {}",
                    detail()
                ),
            },
        },
        // Answered by the producer of the wallet's thread (a node that is not
        // producing answers NOT_BLOCK_PRODUCER first, `thread_state.rs:243`),
        // after it found no copy of the message in its queue (the duplicate
        // check comes first, `:272`), for a message its queue rejected: it was
        // not inserted and its hash not recorded (`:276-313`;
        // `node/libs/inbound-external-messages/src/state.rs:300-320` only
        // collects it as unused). The message is in no queue of that producer
        // and will not run.
        Some("QUEUE_OVERFLOW") => SendAnswer::NotTaken {
            reason: format!(
                "the node's queue was full and it did not take the message: {}",
                detail()
            ),
        },
        // A copy of the message is queued (`thread_state.rs:272`), already in
        // the block being built (`build_actions.rs:2561-2571`) or still in
        // flight (`node/src/multithreading/routing/service.rs:479-489`): that
        // copy may run.
        Some("DUPLICATE_MESSAGE") => in_doubt("a copy of the message is with the node", e),
        // Declared (`ext_messages/mod.rs:192-193`) but produced nowhere in the
        // node's code: nothing shows what it means.
        Some("MESSAGE_EXPIRED") | Some("TOO_MANY_REQUESTS_IN_QUEUE") => {
            in_doubt("the node gave a code nothing in its source produces", e)
        },
        // Answered by a node that is not the producer of the thread, before
        // the message reaches its queue (`ext_messages/v2.rs:188-207`). The SDK
        // resends to the producer it names; the producer may hold a copy from
        // an earlier delivery.
        Some("WRONG_PRODUCER") => in_doubt("the node is not the thread's producer", e),
        // A node that stopped producing answers so for new messages and for
        // every message it had queued (`thread_state.rs:243-262`, drained by
        // `clear_queue_for_non_producer`, `:333-370`), including one a block it
        // was building may already hold.
        Some("NOT_BLOCK_PRODUCER") => in_doubt("the node stopped producing the thread", e),
        // A producer of another thread dropped the message at block build
        // (`build_actions.rs:2580-2587`); the SDK resends it to the right
        // thread, whose producer may hold a copy.
        Some("THREAD_MISMATCH") => in_doubt("the message reached another thread", e),
        // Feedback from a block under construction (`build_actions.rs:3144-
        // 3156`); a block that is not finalized gives its messages back to the
        // queue (`node/src/block/producer/producer_service/block_producer.rs:
        // 708, 874`), and the message runs again.
        Some("COMPUTE_SKIPPED") => in_doubt(
            "the wallet's compute phase was skipped in a block under construction",
            e,
        ),
        // The destination is a redirect account (`build_actions.rs:2649-2660`):
        // the wallet moved, and its new place may take the message.
        Some("WRONG_DAPP_ID") => in_doubt("the node found the wallet moved", e),
        // Only for a message to a Miner contract (`build_actions.rs:2602-2622`),
        // which the wallet is not: an answer that does not fit.
        Some("UNSIGNED_MINER_MESSAGE") => in_doubt("the node took the wallet for a Miner", e),
        // The message router failed to forward the message or to read the
        // producer's answer (`message-router/src/process_ext_messages.rs:247,
        // 301, 345, 382`); the producer may have taken it.
        Some("INTERNAL_ERROR") => in_doubt("the node's message router failed", e),
        Some(_) => in_doubt("the node gave a code the relayer does not classify", e),
        // No node code: a timeout, a broken connection, an HTTP error, the
        // SDK's own failure. The message may have reached the node.
        None => in_doubt("no answer from the node", e),
    }
}

fn in_doubt(what: &str, e: &ClientError) -> SendAnswer {
    SendAnswer::InDoubt {
        reason: format!(
            "{what}: {} (code {}): {}",
            node_code(e).unwrap_or("no node code"),
            e.code(),
            e.message()
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────
// The SDK's network calls
// ─────────────────────────────────────────────────────────────────────

/// The network calls of the wallet's side, behind a seam for tests.
#[async_trait]
trait SdkNode: Send + Sync {
    /// The account's state as a BOC; an account without one is an `Err`.
    async fn account_boc(&self, address: &ExtendedAddress) -> Result<String, RelayerError>;
    async fn send_message(
        &self,
        params: ParamsOfSendMessage,
    ) -> Result<ResultOfSendMessage, ClientError>;
    async fn wait_for_transaction(
        &self,
        params: ParamsOfWaitForTransaction,
    ) -> Result<ResultOfProcessMessage, ClientError>;
}

/// The calls over a `tvm_client` context connected to the node.
struct LiveNode {
    ctx: Arc<ClientContext>,
}

#[async_trait]
impl SdkNode for LiveNode {
    async fn account_boc(&self, address: &ExtendedAddress) -> Result<String, RelayerError> {
        let account = get_account(self.ctx.clone(), ParamsOfGetAccount {
            account_id: address.account_id().to_owned(),
            dapp_id: address.dapp_id().to_owned(),
        })
        .await
        .map_err(|e| sdk_err(&format!("read the account {address}"), e))?;
        if account.boc.is_empty() {
            return Err(RelayerError::AckiNacki(format!(
                "the account {address} has no state on Acki Nacki"
            )));
        }
        Ok(account.boc)
    }

    async fn send_message(
        &self,
        params: ParamsOfSendMessage,
    ) -> Result<ResultOfSendMessage, ClientError> {
        send_message(self.ctx.clone(), params, |_| async {}).await
    }

    async fn wait_for_transaction(
        &self,
        params: ParamsOfWaitForTransaction,
    ) -> Result<ResultOfProcessMessage, ClientError> {
        wait_for_transaction(self.ctx.clone(), params, |_| async {}).await
    }
}

/// `send_message` of exactly `msg`, to the wallet's dapp. No ABI: the SDK
/// would then refuse an expired message itself, before posting it, and the
/// expiry is checked right before the send already.
fn send_params(msg: &SignedSend, wallet: &ExtendedAddress) -> ParamsOfSendMessage {
    ParamsOfSendMessage {
        message: msg.boc_base64.clone(),
        abi: None,
        thread_id: None,
        send_events: false,
        dapp_id: wallet.dapp_id().to_owned(),
    }
}

/// `wait_for_transaction` of `msg` by the transaction hash the node
/// answered with: the SDK requires both.
fn wait_params(msg: &SignedSend, tx_hash: &str) -> ParamsOfWaitForTransaction {
    ParamsOfWaitForTransaction {
        abi: None,
        message: msg.boc_base64.clone(),
        shard_block_id: String::new(),
        send_events: false,
        sending_endpoints: None,
        tx_hash: Some(tx_hash.to_owned()),
    }
}

// ─────────────────────────────────────────────────────────────────────
// SdkWalletRead
// ─────────────────────────────────────────────────────────────────────

/// The reads of the wallet path: neither the wallet nor its keys. A saved
/// attempt is reconciled by the wallet recorded with it, so this works after a
/// restart with other wallet settings or none.
pub struct SdkWalletRead<C: IAckiNacki> {
    client: Arc<C>,
    ctx: Arc<ClientContext>,
    bridge: ExtendedAddress,
    bridge_abi: Abi,
    /// `_depositVoucherCode`, read from the bridge's account once.
    voucher_code: Arc<OnceCell<String>>,
}

impl<C: IAckiNacki> Clone for SdkWalletRead<C> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            ctx: self.ctx.clone(),
            bridge: self.bridge.clone(),
            bridge_abi: self.bridge_abi.clone(),
            voucher_code: self.voucher_code.clone(),
        }
    }
}

impl<C: IAckiNacki> SdkWalletRead<C> {
    /// A reader of the bridge `bridge`. `ctx` is a `tvm_client` context for
    /// the same node as `client`; the reads themselves go through `client`.
    /// `bridge_abi` must be the deployed bridge's: its `finalizeDeposit`,
    /// `confirmTokenDeposit` and `_depositVoucherCode` field are what the reads
    /// and the local runs use.
    pub fn new(
        client: Arc<C>,
        ctx: Arc<ClientContext>,
        bridge: ExtendedAddress,
        bridge_abi: Abi,
    ) -> Result<Self, RelayerError> {
        check_bridge_abi(&bridge_abi)?;
        Ok(Self {
            client,
            ctx,
            bridge,
            bridge_abi,
            voucher_code: Arc::new(OnceCell::new()),
        })
    }

    fn is_bridge(&self, dst: &str) -> bool {
        is_account(dst, self.bridge.account_id())
    }

    async fn voucher_code(&self) -> Result<String, RelayerError> {
        self.voucher_code
            .get_or_try_init(|| async {
                let data = self
                    .client
                    .get_account_info(&self.bridge)
                    .await?
                    .and_then(|info| info.data)
                    .ok_or_else(|| {
                        RelayerError::AckiNacki(format!(
                            "the bridge account {} has no data",
                            self.bridge
                        ))
                    })?;
                voucher::voucher_code_from_bridge_data(&self.ctx, &self.bridge_abi, &data)
            })
            .await
            .cloned()
    }

    /// The deposit's voucher: the root of its own dapp.
    async fn voucher_address(&self, id: &DepositIdentity) -> Result<ExtendedAddress, RelayerError> {
        let code = self.voucher_code().await?;
        let account = voucher::voucher_account_id(&self.ctx, &code, id)?;
        Ok(ExtendedAddress::parse(&format!("{account}::{account}"))?)
    }

    /// The payout the voucher's callback carried, from its body, and why
    /// its transaction ended as it did.
    async fn recovery_details(
        &self,
        body: &str,
        callback: &ChildOutcome,
    ) -> Result<RecoveryDetails, RelayerError> {
        let decoded = decode_message_body(self.ctx.clone(), ParamsOfDecodeMessageBody {
            abi: self.bridge_abi.clone(),
            body: body.to_owned(),
            is_internal: true,
            allow_partial: false,
            function_name: None,
            data_layout: None,
        })
        .map_err(|e| sdk_err("decode the voucher's callback by the bridge's ABI", e))?;
        let v = decoded.value.unwrap_or(Value::Null);
        let chain_id = to_u64(uint(&v, "chainId")?, "chainId")?;
        let evm_token = match decoded.name.as_str() {
            "confirmTokenDeposit" => to_address(uint(&v, "evmToken")?, "evmToken")?,
            // The callback of an earlier voucher names no token: the bridge
            // paid the USDC it registered for the chain, an association that
            // never changes once made.
            "confirmDeposit" => self.registered_usdc(chain_id).await?,
            other => {
                return Err(RelayerError::other(format!(
                    "the voucher's callback to the bridge is {other}, not confirmTokenDeposit"
                )))
            },
        };
        Ok(RecoveryDetails {
            chain_id,
            evm_bridge: to_address(uint(&v, "contractAddr")?, "contractAddr")?,
            deposit_id: to_u64(uint(&v, "depositId")?, "depositId")?,
            recipient: format!("0:{:064x}", uint(&v, "anAccount")?),
            amount: u128::try_from(uint(&v, "amount")?)
                .map_err(|_| RelayerError::other("the callback's amount does not fit a uint128"))?,
            evm_token,
            // This bridge registers no deposit token but USDC: setBridgeToken
            // takes only USDC_ECC_ID.
            usdc: true,
            callback_tx: Some(hex::encode(callback.tx_hash)),
            callback_exit_code: callback.exit_code,
        })
    }

    async fn registered_usdc(&self, chain_id: u64) -> Result<Address, RelayerError> {
        let config = self
            .client
            .run_getter(
                &self.bridge.to_string(),
                "getTokenWithdrawalConfig",
                json!({ "chainId": chain_id.to_string(), "tokenId": USDC_ECC_ID }),
            )
            .await?;
        if config.get("listed").and_then(Value::as_bool) != Some(true) {
            return Err(RelayerError::other(format!(
                "the bridge registers no USDC for chain {chain_id}"
            )));
        }
        to_address(uint(&config, "evmToken")?, "evmToken")
    }
}

fn check_bridge_abi(abi: &Abi) -> Result<(), RelayerError> {
    let Abi::Json(json) = abi else {
        return Err(RelayerError::other("the bridge ABI must be given as JSON"));
    };
    let abi: Value = serde_json::from_str(json)
        .map_err(|e| RelayerError::other(format!("the bridge ABI is not JSON: {e}")))?;
    let names = |key: &str| -> Vec<String> {
        abi[key]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let functions = names("functions");
    for function in ["finalizeDeposit", "confirmTokenDeposit"] {
        if !functions.iter().any(|f| f == function) {
            return Err(RelayerError::other(format!(
                "the bridge ABI has no {function}"
            )));
        }
    }
    if !names("fields").iter().any(|f| f == "_depositVoucherCode") {
        return Err(RelayerError::other(
            "the bridge ABI has no _depositVoucherCode field",
        ));
    }
    Ok(())
}

/// `dst`, as the node prints a destination (`0:<hex>`), is the account
/// `account_id`.
fn is_account(dst: &str, account_id: &str) -> bool {
    dst.strip_prefix("0:")
        .is_some_and(|hex| hex.eq_ignore_ascii_case(account_id))
}

fn uint(v: &Value, name: &str) -> Result<U256, RelayerError> {
    v.get(name)
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<U256>().ok())
        .ok_or_else(|| RelayerError::other(format!("no readable {name} in {v}")))
}

fn to_u64(v: U256, name: &str) -> Result<u64, RelayerError> {
    u64::try_from(v).map_err(|_| RelayerError::other(format!("{name} {v} does not fit a u64")))
}

fn to_address(v: U256, name: &str) -> Result<Address, RelayerError> {
    if v >> 160 != U256::ZERO {
        return Err(RelayerError::other(format!(
            "{name} {v:#x} is not an EVM address"
        )));
    }
    Ok(Address::from_slice(&v.to_be_bytes::<32>()[12..]))
}

fn has_message(tx: &AccountTransaction, message_id: &str) -> bool {
    tx.in_message_id
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case(message_id))
}

#[async_trait]
impl<C: IAckiNacki + 'static> WalletRead for SdkWalletRead<C> {
    /// The voucher account's state through `get_account_info`: active is a
    /// voucher, no account or one not active is none, a read that fails or a
    /// client that cannot read accounts is an `Err`.
    async fn voucher_active(&self, id: &DepositIdentity) -> Result<bool, RelayerError> {
        let address = self.voucher_address(id).await?;
        let info = self.client.get_account_info(&address).await?;
        debug!(voucher = %address, ?info, "voucher read for the wallet path");
        Ok(info.is_some_and(|i| i.active))
    }

    /// The voucher's history, oldest first; its first transaction that is
    /// not aborted and sends an internal message to the bridge is its
    /// constructor's (a voucher has no other function that sends anything);
    /// that message's transaction at the bridge; and the message's body.
    async fn voucher_callback(
        &self,
        id: &DepositIdentity,
    ) -> Result<Option<Callback>, RelayerError> {
        let voucher = self.voucher_address(id).await?;
        let history = self
            .client
            .account_transactions(&voucher, 0, u64::MAX)
            .await?;
        for tx in history
            .transactions
            .iter()
            .filter(|t| !t.aborted && !t.out_message_ids.is_empty())
        {
            let children = self.client.get_internal_children(&tx.tx_hash).await?;
            let Some(callback) = children.iter().find(|c| self.is_bridge(&c.dst)) else {
                continue;
            };
            let Some(outcome) = &callback.outcome else {
                return Ok(None);
            };
            let Some(body) = self
                .client
                .get_message(&callback.message_id)
                .await?
                .and_then(|m| m.body_base64)
            else {
                return Ok(None);
            };
            return Ok(Some(Callback {
                success: outcome.is_success(),
                details: self.recovery_details(&body, outcome).await?,
            }));
        }
        Ok(None)
    }

    /// The message by its id first, accepted only when its destination is
    /// `wallet`; then the wallet's whole history, by each transaction's
    /// inbound message. The first lookup's "not found" or failure decides
    /// nothing; the history read failing is an `Err`.
    async fn wallet_tx(
        &self,
        wallet: &str,
        message_id: &str,
    ) -> Result<Option<TxHash>, RelayerError> {
        let wallet = ExtendedAddress::parse(wallet)?;
        match self.client.get_message(message_id).await {
            Ok(Some(info)) => {
                if let Some(tx) = info.dst_transaction {
                    if !is_account(&info.dst, wallet.account_id()) {
                        return Err(RelayerError::other(format!(
                            "message {message_id} went to {}, not to the wallet {wallet}",
                            info.dst
                        )));
                    }
                    return Ok(Some(tx.tx_hash));
                }
            },
            Ok(None) => {},
            Err(e) => debug!(message_id, error = %e, "message lookup failed; reading the history"),
        }
        let history = self
            .client
            .account_transactions(&wallet, 0, u64::MAX)
            .await?;
        Ok(history
            .transactions
            .iter()
            .find(|t| has_message(t, message_id))
            .map(|t| t.tx_hash))
    }

    async fn bridge_tx(&self, wallet_tx: &TxHash) -> Result<Option<BridgeTx>, RelayerError> {
        let children = self.client.get_internal_children(wallet_tx).await?;
        let Some(to_bridge) = children.iter().find(|c| self.is_bridge(&c.dst)) else {
            return Err(RelayerError::other(format!(
                "wallet transaction {} sent no internal message to the bridge {} (its internal \
                 messages: {:?})",
                hex::encode(wallet_tx),
                self.bridge,
                children.iter().map(|c| &c.dst).collect::<Vec<_>>()
            )));
        };
        Ok(to_bridge.outcome.as_ref().map(|o| BridgeTx {
            hash: o.tx_hash,
            aborted: o.aborted,
            exit_code: o.exit_code,
        }))
    }

    /// The external path's reading of the same transactions
    /// ([`finalize_verdict`]), whose verdicts separate a failed voucher deploy
    /// from a failed callback. A client that cannot read child transactions is
    /// an `Err`.
    async fn settle(&self, bridge_tx: &TxHash) -> Result<Option<Settled>, RelayerError> {
        Ok(finalize_verdict(self.client.as_ref(), bridge_tx)
            .await?
            .map(|verdict| match verdict {
                FinalizeVerdict::Credited => Settled::Credited,
                FinalizeVerdict::VoucherExisted => Settled::VoucherExisted,
                FinalizeVerdict::VoucherNotDeployed {
                    reason,
                } => Settled::VoucherNotDeployed {
                    reason,
                },
                FinalizeVerdict::CallbackFailed {
                    ..
                } => Settled::CallbackFailed,
            }))
    }

    async fn absence_confirmed(&self, attempt: &WalletAttempt) -> Result<bool, RelayerError> {
        let past = attempt.expire_unix.saturating_add(60);
        // 1. The index time, read first, and before any history.
        let index_time = match self.client.index_time_unix().await {
            Ok(t) => t,
            Err(e) => {
                debug!(error = %e, "index time unreadable: absence not confirmed");
                return Ok(false);
            },
        };
        if index_time <= past {
            return Ok(false);
        }
        // 2. The saved wallet's whole history over the message's lifetime.
        let wallet = ExtendedAddress::parse(&attempt.wallet)?;
        let history = match self
            .client
            .account_transactions(&wallet, attempt.reserved_unix.saturating_sub(3600), past)
            .await
        {
            Ok(h) => h,
            Err(e) => {
                debug!(wallet = %wallet, error = %e, "history unreadable: absence not confirmed");
                return Ok(false);
            },
        };
        // 3. Read from an index that is past the window too.
        if history.index_time_unix_min <= past {
            return Ok(false);
        }
        // 4. No transaction took the message.
        Ok(!history
            .transactions
            .iter()
            .any(|t| has_message(t, &attempt.message_id)))
    }
}

// ─────────────────────────────────────────────────────────────────────
// SdkWalletIo
// ─────────────────────────────────────────────────────────────────────

/// Signing, local runs and sending from the operator's wallet, over the
/// reads of [`SdkWalletRead`].
pub struct SdkWalletIo<C: IAckiNacki> {
    read: SdkWalletRead<C>,
    wallet: ExtendedAddress,
    keys: KeyPair,
    node: Arc<dyn SdkNode>,
}

impl<C: IAckiNacki> SdkWalletIo<C> {
    /// The wallet `wallet`, signed for with `keys`. Nothing is read: see
    /// [`Self::check_wallet`].
    pub fn new(
        read: SdkWalletRead<C>,
        wallet: ExtendedAddress,
        keys: KeyPair,
    ) -> Result<Self, RelayerError> {
        let hex32 = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !hex32(&keys.public) || !hex32(&keys.secret) {
            return Err(RelayerError::other(format!(
                "the keys of the wallet {wallet} are not an ed25519 pair of 64 hex digits each"
            )));
        }
        let node = Arc::new(LiveNode {
            ctx: read.ctx.clone(),
        });
        Ok(Self {
            read,
            wallet,
            keys,
            node,
        })
    }

    #[cfg(test)]
    fn with_node(mut self, node: Arc<dyn SdkNode>) -> Self {
        self.node = node;
        self
    }

    /// The account is active and is a v2 multisig of one custodian whose key
    /// is `keys`. The account state is read from the node; that it is a v2
    /// wallet is told by running its `getVersion` on its own code with the v2
    /// ABI (it must answer [`WALLET_CONTRACT`] and a version 2); the custodians
    /// by running its `getCustodians`. Every refusal names the address and
    /// the reason.
    pub async fn check_wallet(&self) -> Result<(), RelayerError> {
        let wallet = &self.wallet;
        let refuse = |reason: String| {
            Err(RelayerError::other(format!(
                "the wallet {wallet} cannot send finalizeDeposit: {reason}"
            )))
        };
        let info = match self.read.client.get_account_info(wallet).await {
            Ok(info) => info,
            Err(e) => return refuse(format!("its account could not be read: {e}")),
        };
        match info {
            None => return refuse("there is no such account on Acki Nacki".to_owned()),
            Some(info) if !info.active => {
                return refuse("the account is not active (not deployed, or frozen)".to_owned())
            },
            Some(_) => {},
        }
        let boc = match self.node.account_boc(wallet).await {
            Ok(boc) => boc,
            Err(e) => return refuse(format!("its state could not be read: {e}")),
        };
        let version = match self.getter(&boc, "getVersion").await {
            Ok(v) => v,
            Err(e) => {
                return refuse(format!(
                    "it is not an {WALLET_CONTRACT}: its getVersion does not answer by the v2 ABI \
                     ({e})"
                ))
            },
        };
        let (number, name) = (
            version["value0"].as_str().unwrap_or_default(),
            version["value1"].as_str().unwrap_or_default(),
        );
        if name != WALLET_CONTRACT || !number.starts_with("2.") {
            return refuse(format!(
                "it is not an {WALLET_CONTRACT}: its getVersion answers {name:?} {number:?}"
            ));
        }
        let custodians = match self.getter(&boc, "getCustodians").await {
            Ok(v) => v["custodians"].as_array().cloned().unwrap_or_default(),
            Err(e) => return refuse(format!("its getCustodians does not answer ({e})")),
        };
        if custodians.len() != 1 {
            return refuse(format!(
                "it has {} custodians; the relayer sends only from a wallet of one",
                custodians.len()
            ));
        }
        let key = custodians[0]["owner_pubkey"]
            .as_str()
            .and_then(|k| k.parse::<U256>().ok());
        let ours = U256::from_str_radix(&self.keys.public, 16).ok();
        if key.is_none() || key != ours {
            return refuse(format!(
                "its custodian is {}, not the key of --an-wallet-keys ({})",
                custodians[0], self.keys.public
            ));
        }
        Ok(())
    }

    /// A getter of the wallet, run on `boc` with the v2 ABI.
    async fn getter(&self, boc: &str, function: &str) -> Result<Value, RelayerError> {
        let ctx = &self.read.ctx;
        let message = encode_message(ctx.clone(), ParamsOfEncodeMessage {
            abi: wallet_abi(),
            address: Some(self.wallet.workchain_address()),
            call_set: CallSet::some_with_function(function),
            signer: Signer::None,
            ..Default::default()
        })
        .await
        .map_err(|e| sdk_err(function, e))?
        .message;
        run_tvm(ctx.clone(), ParamsOfRunTvm {
            message,
            account: boc.to_owned(),
            execution_options: Some(node_options()?),
            abi: Some(wallet_abi()),
            boc_cache: None,
            return_updated_account: Some(false),
        })
        .await
        .map_err(|e| sdk_err(function, e))?
        .decoded
        .and_then(|d| d.output)
        .ok_or_else(|| sdk_err(function, "no output"))
    }
}

#[async_trait]
impl<C: IAckiNacki + 'static> WalletRead for SdkWalletIo<C> {
    async fn voucher_active(&self, id: &DepositIdentity) -> Result<bool, RelayerError> {
        self.read.voucher_active(id).await
    }

    async fn voucher_callback(
        &self,
        id: &DepositIdentity,
    ) -> Result<Option<Callback>, RelayerError> {
        self.read.voucher_callback(id).await
    }

    async fn wallet_tx(
        &self,
        wallet: &str,
        message_id: &str,
    ) -> Result<Option<TxHash>, RelayerError> {
        self.read.wallet_tx(wallet, message_id).await
    }

    async fn bridge_tx(&self, wallet_tx: &TxHash) -> Result<Option<BridgeTx>, RelayerError> {
        self.read.bridge_tx(wallet_tx).await
    }

    async fn settle(&self, bridge_tx: &TxHash) -> Result<Option<Settled>, RelayerError> {
        self.read.settle(bridge_tx).await
    }

    async fn absence_confirmed(&self, attempt: &WalletAttempt) -> Result<bool, RelayerError> {
        self.read.absence_confirmed(attempt).await
    }
}

#[async_trait]
impl<C: IAckiNacki + 'static> WalletIo for SdkWalletIo<C> {
    fn wallet(&self) -> String {
        self.wallet.to_string()
    }

    /// The bridge's current account state from the node, and on it the
    /// internal message the wallet's transfer would deliver: `finalizeDeposit`
    /// from the wallet with `value` attached. Judged by the compute phase:
    /// the gas before the bridge accepts is what `value` buys, and every check
    /// of the deposit runs before that. The action phase spends the bridge's
    /// own balance, which on a node it tops up by minting, which a local run
    /// does not do.
    async fn dry_run_bridge(
        &self,
        witness: &DepositWitness,
        value: u64,
    ) -> Result<LocalRun, RelayerError> {
        let ctx = &self.read.ctx;
        let boc = self.node.account_boc(&self.read.bridge).await?;
        let body = finalize_body(ctx, &self.read.bridge_abi, witness).await?;
        let message = internal_message(&self.wallet, &self.read.bridge, value, &body)?;
        run_locally(ctx, &boc, &message, Judge::ComputePhase).await
    }

    /// `sendTransaction(dest = the bridge, value, cc = {}, bounce = true,
    /// flags = 1, payload = the finalizeDeposit body, dapp_id = the bridge's
    /// dapp)`, by the v2 ABI, expiring [`WALLET_MESSAGE_LIFETIME_SECS`] from
    /// now. The id is the signed message's hash.
    async fn sign(&self, witness: &DepositWitness, value: u64) -> Result<SignedSend, RelayerError> {
        let ctx = &self.read.ctx;
        let bridge = &self.read.bridge;
        let payload = finalize_body(ctx, &self.read.bridge_abi, witness).await?;
        let expire_unix = unix_now_secs() + WALLET_MESSAGE_LIFETIME_SECS;
        let expire = u32::try_from(expire_unix)
            .map_err(|_| RelayerError::other(format!("expiry {expire_unix} does not fit u32")))?;
        let encoded = encode_message(ctx.clone(), ParamsOfEncodeMessage {
            abi: wallet_abi(),
            address: Some(self.wallet.workchain_address()),
            call_set: Some(CallSet {
                function_name: "sendTransaction".to_owned(),
                header: Some(FunctionHeader {
                    expire: Some(expire),
                    ..Default::default()
                }),
                input: Some(json!({
                    "dest": bridge.workchain_address(),
                    "value": value.to_string(),
                    "cc": {},
                    "bounce": true,
                    "flags": SEND_FLAGS,
                    "payload": payload,
                    "dapp_id": format!("0x{}", bridge.dapp_id()),
                })),
            }),
            signer: Signer::Keys {
                keys: self.keys.clone(),
            },
            ..Default::default()
        })
        .await
        .map_err(|e| sdk_err("sign the wallet's sendTransaction", e))?;
        Ok(SignedSend {
            boc_base64: encoded.message,
            message_id: encoded.message_id,
            expire_unix,
            value,
        })
    }

    /// The wallet's current account state from the node, and on it the
    /// signed message, as the whole transaction: the wallet's own gas, the
    /// import and forwarding fees, its top-up from its SHELL reserve and the
    /// transfer in its action phase.
    async fn dry_run_wallet(&self, msg: &SignedSend) -> Result<LocalRun, RelayerError> {
        let boc = self.node.account_boc(&self.wallet).await?;
        run_locally(&self.read.ctx, &boc, &msg.boc_base64, Judge::Transaction).await
    }

    async fn send(&self, msg: &SignedSend) -> SendAnswer {
        classify_send(self.node.send_message(send_params(msg, &self.wallet)).await)
    }

    /// The transaction the node named, found by its hash, must be the one
    /// that took `msg`: anything else is an `Err`. Not found in time, or a
    /// wait that fails, is `Ok(None)`.
    async fn await_sent(
        &self,
        msg: &SignedSend,
        tx_hash: &str,
    ) -> Result<Option<TxHash>, RelayerError> {
        let result = match self
            .node
            .wait_for_transaction(wait_params(msg, tx_hash))
            .await
        {
            Ok(result) => result,
            Err(e) => {
                warn!(
                    message_id = %msg.message_id,
                    tx_hash,
                    error = %e,
                    "the wallet's transaction did not show in time",
                );
                return Ok(None);
            },
        };
        let tx = &result.transaction;
        let id = tx["id"].as_str().unwrap_or_default();
        let in_msg = tx["in_msg"].as_str().unwrap_or_default();
        if !id.eq_ignore_ascii_case(tx_hash) || !in_msg.eq_ignore_ascii_case(&msg.message_id) {
            return Err(RelayerError::other(format!(
                "awaited transaction {tx_hash} of message {}, got transaction {id:?} of message \
                 {in_msg:?}",
                msg.message_id
            )));
        }
        let mut hash = [0u8; 32];
        hex::decode_to_slice(id, &mut hash)
            .map_err(|e| RelayerError::other(format!("transaction id {id:?}: {e}")))?;
        Ok(Some(hash))
    }
}

#[cfg(test)]
#[path = "sdk_tests.rs"]
mod tests;
