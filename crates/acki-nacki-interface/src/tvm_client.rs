//! Live [`IAckiNacki`] backed by tvm_client 3.0.0 (`dapp_id` API).
//!
//! Requires the `tvm-sdk` feature. See
//! <https://github.com/tvmlabs/tvm-sdk/blob/main/docs/MIGRATION-3.0.md>.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use serde_json::Value;
use tvm_client::{
    abi::{encode_message, Abi, CallSet, FunctionHeader, ParamsOfEncodeMessage, Signer},
    account::{get_account, ParamsOfGetAccount},
    crypto::KeyPair,
    error::{ClientError, ClientResult},
    net::{query, NetworkConfig, ParamsOfQuery},
    processing::{
        send_message, wait_for_transaction, ParamsOfSendMessage, ParamsOfWaitForTransaction,
        ResultOfProcessMessage, ResultOfSendMessage,
    },
    tvm::{run_tvm, ParamsOfRunTvm},
    ClientConfig, ClientContext,
};

use crate::{
    account_read::{account_error, read_with_retries, worth_another_read},
    account_reads::{
        last_deploy_strict, normalize_message_id, parse_account_state_at_index, parse_history_page,
        parse_index_time, parse_message, HistoryReader,
    },
    account_watch::AccountWatch,
    address::ExtendedAddress,
    children::{
        last_deploy, parse_events, parse_events_strict, parse_ext_out_page,
        parse_internal_children, parse_internal_children_strict, parse_message_dst_transaction,
        parse_message_dst_transaction_strict,
    },
    error::{AckiNackiError, Result},
    traits::IAckiNacki,
    types::{
        AccountHistory, AccountInfo, AckiNackiTransaction, ChildTransaction, ContractCallRequest,
        ExtOutPage, MessageInfo, TransactionReceipt, TransactionStatus, TxHash,
    },
};

/// Default HD derivation path in tvm-sdk 3.0.0 (was `m/44'/396'/0'/0/0` in
/// 2.x).
pub const HD_PATH_V3: &str = "m/44'/1331'/0'/0/0";

/// StdContractError: contract cannot be redeployed (DepositVoucher collision).
pub const EXIT_CONSTRUCTOR_ALREADY_CALLED: i32 = 51;

/// Configuration for a live GraphQL tvm_client connection.
#[derive(Clone, Debug)]
pub struct TvmClientConfig {
    /// GraphQL endpoints (e.g. `http://127.0.0.1:11000/graphql`).
    pub graphql_endpoints: Vec<String>,
    /// Relayer signer keys.
    pub keys: KeyPair,
    /// USDCBridge (or TokenBridge) contract ABI.
    pub bridge_abi: Abi,
}

/// Live Acki Nacki client using tvm_client 3.0.
pub struct TvmAckiNacki {
    context: Arc<ClientContext>,
    bridge_abi: Abi,
    keys: KeyPair,
    /// Receipts captured at `wait_for_transaction` time, keyed by tx hash.
    ///
    /// `wait_for_transaction` already produces and confirms the transaction and
    /// returns it in full, so this is the authoritative outcome. Caching it
    /// lets `wait_for_confirmation` answer without a second GraphQL round-trip
    /// — which matters because the legacy `query_collection` collection
    /// endpoint is disabled on current AN networks and the blockchain-API
    /// fallback can lag the transaction by longer than the confirm timeout.
    receipts: Arc<Mutex<HashMap<TxHash, TransactionReceipt>>>,
    /// Every read of an account for a getter, as it ended.
    watch: AccountWatch,
}

impl TvmAckiNacki {
    /// Connect to the AN GraphQL endpoint(s) with the supplied config.
    pub fn connect(config: TvmClientConfig) -> Result<Self> {
        if config.graphql_endpoints.is_empty() {
            return Err(AckiNackiError::InvalidTransaction(
                "at least one GraphQL endpoint is required".to_string(),
            ));
        }
        let client_config = ClientConfig {
            network: NetworkConfig {
                endpoints: Some(config.graphql_endpoints),
                sending_endpoint_count: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let context = ClientContext::new(client_config)
            .map_err(|e| AckiNackiError::NetworkError(e.to_string()))?;
        Ok(Self {
            context: Arc::new(context),
            bridge_abi: config.bridge_abi,
            keys: config.keys,
            receipts: Arc::new(Mutex::new(HashMap::new())),
            watch: AccountWatch::new(),
        })
    }

    /// Load a contract ABI from a JSON file path.
    pub fn load_abi(path: &str) -> Result<Abi> {
        let json = std::fs::read_to_string(path)
            .map_err(|e| AckiNackiError::SerializationError(e.to_string()))?;
        Ok(Abi::Json(json))
    }

    /// [`read_account_boc`] over this client's connection, recorded in its
    /// [`AccountWatch`].
    pub async fn fetch_account_boc(&self, addr: &ExtendedAddress) -> Result<String> {
        let address = addr.to_string();
        let read = read_account_boc(self.context.clone(), addr).await;
        match &read {
            Ok(_) => self.watch.found(&address),
            Err(e) => self.watch.failed(&address, e),
        }
        read
    }
}

/// The account's state, read with SDK 3.0 `ParamsOfGetAccount { account_id,
/// dapp_id }` from the finalized state of its thread.
///
/// A read the server could not answer, or whose answer tells nothing, is made
/// again, a bounded number of times. Then a missing account is
/// [`AckiNackiError::AccountNotFound`], a server with no state to read it from
/// [`AckiNackiError::StateUnavailable`], and any other failure a
/// `NetworkError`, which tells nothing about the account.
pub async fn read_account_boc(
    context: Arc<ClientContext>,
    addr: &ExtendedAddress,
) -> Result<String> {
    let params = ParamsOfGetAccount {
        account_id: addr.account_id().to_owned(),
        dapp_id: addr.dapp_id().to_owned(),
    };
    let res = read_with_retries(
        || get_account(context.clone(), params.clone()),
        |e: &ClientError| worth_another_read(e.code()),
    )
    .await
    .map_err(|e| {
        account_error(&addr.to_string(), e.code(), e.message(), e.data())
            .unwrap_or_else(|| AckiNackiError::NetworkError(e.to_string()))
    })?;
    Ok(res.boc)
}

#[async_trait]
impl IAckiNacki for TvmAckiNacki {
    async fn send_transaction(&self, tx: AckiNackiTransaction) -> Result<TxHash> {
        Err(AckiNackiError::InvalidTransaction(format!(
            "raw send_transaction is not supported on the tvm-sdk 3.0 path; use call_contract \
             (from={}, to={})",
            tx.from, tx.to
        )))
    }

    async fn call_contract(&self, call: ContractCallRequest) -> Result<TxHash> {
        // Sign exactly once per caller check. The SDK's process_message can
        // sign a fresh message on expiry. Keep send_message's routing retries
        // for the original bytes and leave a new signature to the caller.
        let message = self.encode_call(&call).await?;
        let result = send_and_wait(
            ParamsOfSendMessage {
                message,
                abi: Some(self.bridge_abi.clone()),
                thread_id: None,
                send_events: false,
                dapp_id: call.to.dapp_id().to_owned(),
            },
            |params| send_message(self.context.clone(), params, |_| async {}),
            |params| wait_for_transaction(self.context.clone(), params, |_| async {}),
        )
        .await?;

        let (status, exit_code, aborted) = classify_tx_json(&result.transaction);
        if !matches!(
            status,
            TransactionStatus::Confirmed | TransactionStatus::Included
        ) {
            return Err(AckiNackiError::TransactionFailed {
                message: format!(
                    "contract call aborted (exit_code={exit_code:?}, aborted={aborted})"
                ),
                exit_code,
            });
        }

        let tx_id = result
            .transaction
            .get("id")
            .and_then(|v| v.as_str())
            .or_else(|| result.transaction.get("hash").and_then(|v| v.as_str()));
        let hash = parse_tx_hash(tx_id)?;

        // Cache the authoritative receipt from `wait_for_transaction` so
        // `wait_for_confirmation` resolves without a second (deprecated /
        // laggy) GraphQL query.
        let gas_used = result
            .transaction
            .get("compute")
            .and_then(|c| c.get("gas_used"))
            .and_then(|g| g.as_u64())
            .unwrap_or(0);
        let block_number = result.transaction.get("now").and_then(|n| n.as_u64());
        if let Ok(mut cache) = self.receipts.lock() {
            cache.insert(
                hash,
                TransactionReceipt::with_compute(
                    hash,
                    status,
                    block_number,
                    gas_used,
                    exit_code,
                    aborted,
                ),
            );
        }
        Ok(hash)
    }

    async fn get_transaction_status(&self, tx_hash: &TxHash) -> Result<TransactionStatus> {
        Ok(self.get_transaction_receipt(tx_hash).await?.status)
    }

    async fn get_transaction_receipt(&self, tx_hash: &TxHash) -> Result<TransactionReceipt> {
        // Prefer the receipt captured at `wait_for_transaction` time — it is the
        // authoritative outcome and needs no network round-trip.
        if let Ok(cache) = self.receipts.lock() {
            if let Some(receipt) = cache.get(tx_hash) {
                return Ok(receipt.clone());
            }
        }
        let id = hex::encode(tx_hash);
        // Query via the modern `blockchain { transaction(hash:) }` API. The
        // legacy `query_collection("transactions", …)` collection endpoint is
        // disabled on current AN networks (shellnet returns "Deprecated API is
        // disabled") — even though `wait_for_transaction`, which already produced
        // and confirmed this tx, succeeds. Re-querying the deprecated
        // collection here made a fully-successful `finalizeDeposit`
        // report as a network error. The blockchain API is what
        // `tvm-cli` 3.0 uses.
        let gql = format!(
            "{{ blockchain {{ transaction(hash:\"{id}\") {{ aborted now compute {{ exit_code \
             success }} }} }} }}"
        );
        let res = self.gql(gql).await?;
        let tx = res
            .get("blockchain")
            .and_then(|b| b.get("transaction"))
            .filter(|t| !t.is_null());
        let Some(tx) = tx else {
            // Not yet indexed by the blockchain API — treat as pending so the
            // caller's `wait_for_confirmation` loop keeps polling.
            return Ok(TransactionReceipt::with_compute(
                *tx_hash,
                TransactionStatus::Pending,
                None,
                0,
                None,
                false,
            ));
        };
        let (status, exit_code, aborted) = classify_tx_json(tx);
        let block_number = tx.get("now").and_then(|n| n.as_u64());
        Ok(TransactionReceipt::with_compute(
            *tx_hash,
            status,
            block_number,
            0, // gas_used not exposed by the blockchain transaction query
            exit_code,
            aborted,
        ))
    }

    async fn wait_for_confirmation(
        &self,
        tx_hash: &TxHash,
        timeout_secs: u64,
    ) -> Result<TransactionReceipt> {
        let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
        loop {
            let receipt = self.get_transaction_receipt(tx_hash).await?;
            if receipt.status.is_finalized() {
                return Ok(receipt);
            }
            if std::time::Instant::now() >= deadline {
                return Ok(receipt); // still Pending
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn get_block_number(&self) -> Result<u64> {
        Err(AckiNackiError::NotImplemented)
    }

    async fn get_balance(&self, address: &str) -> Result<u64> {
        let addr = ExtendedAddress::parse(address)?;
        // Balance decoding is deployment-specific; return non-zero when account
        // exists. Not recorded: an account without a balance may be missing.
        match read_account_boc(self.context.clone(), &addr).await {
            Ok(_) => Ok(1),
            Err(AckiNackiError::AccountNotFound {
                ..
            }) => Ok(0),
            Err(e) => Err(e),
        }
    }

    fn account_watch(&self) -> Option<&AccountWatch> {
        Some(&self.watch)
    }

    async fn run_getter(&self, to: &str, function: &str, params: Value) -> Result<Value> {
        let addr = ExtendedAddress::parse(to)?;
        let boc = self.fetch_account_boc(&addr).await?;
        let encoded = encode_message(self.context.clone(), ParamsOfEncodeMessage {
            abi: self.bridge_abi.clone(),
            address: Some(addr.workchain_address()),
            call_set: Some(CallSet {
                function_name: function.to_string(),
                header: None,
                input: Some(params),
            }),
            signer: Signer::None,
            ..Default::default()
        })
        .await
        .map_err(|e| AckiNackiError::NetworkError(format!("encode {function}: {e}")))?;
        let run = run_tvm(self.context.clone(), ParamsOfRunTvm {
            message: encoded.message,
            account: boc,
            abi: Some(self.bridge_abi.clone()),
            return_updated_account: Some(false),
            ..Default::default()
        })
        .await
        .map_err(|e| AckiNackiError::NetworkError(format!("run_tvm {function}: {e}")))?;
        run.decoded.and_then(|d| d.output).ok_or_else(|| {
            AckiNackiError::NetworkError(format!("run_tvm {function}: no decoded output"))
        })
    }

    async fn get_internal_children(&self, tx_hash: &TxHash) -> Result<Vec<ChildTransaction>> {
        let gql = format!(
            "{{ blockchain {{ transaction(hash:\"{}\") {{ out_messages {{ id dst msg_type_name \
             dst_transaction {{ id aborted compute {{ exit_code }} }} }} }} }} }}",
            hex::encode(tx_hash)
        );
        let mut children = parse_internal_children(&self.gql(gql).await?);
        // Nested under `out_messages` the link can come back null (shellnet
        // does this) while the same message queried on its own carries it.
        for child in children.iter_mut().filter(|c| c.outcome.is_none()) {
            let gql = format!(
                "{{ blockchain {{ message(hash:\"{}\") {{ dst_transaction {{ id aborted compute \
                 {{ exit_code }} }} }} }} }}",
                child.message_id
            );
            child.outcome = parse_message_dst_transaction(&self.gql(gql).await?);
        }
        Ok(children)
    }

    async fn get_internal_children_strict(
        &self,
        tx_hash: &TxHash,
    ) -> Result<Vec<ChildTransaction>> {
        let gql = format!(
            "{{ blockchain {{ transaction(hash:\"{}\") {{ out_messages {{ id dst msg_type_name \
             dst_transaction {{ id aborted compute {{ exit_code }} }} }} }} }} }}",
            hex::encode(tx_hash)
        );
        let mut children = parse_internal_children_strict(&self.gql(gql).await?)?;
        // Nested under `out_messages` the link can come back null while the
        // same message queried on its own carries it.
        for child in children.iter_mut().filter(|c| c.outcome.is_none()) {
            let gql = format!(
                "{{ blockchain {{ message(hash:\"{}\") {{ dst_transaction {{ id aborted compute \
                 {{ exit_code }} }} }} }} }}",
                child.message_id
            );
            child.outcome = parse_message_dst_transaction_strict(&self.gql(gql).await?)?;
        }
        Ok(children)
    }

    async fn get_account_info(&self, address: &ExtendedAddress) -> Result<Option<AccountInfo>> {
        let gql = format!(
            "{{ blockchain {{ account(account_id:\"{}\", dapp_id:\"{}\") {{ info {{ acc_type \
             code_hash data }} }} }} }}",
            address.account_id(),
            address.dapp_id()
        );
        Ok(AccountInfo::from_blockchain_api(&self.gql(gql).await?))
    }

    async fn get_account_info_strict(
        &self,
        address: &ExtendedAddress,
    ) -> Result<Option<AccountInfo>> {
        AccountInfo::from_blockchain_api_strict(&self.gql(account_info_query(address)).await?)
    }

    async fn account_transactions(
        &self,
        address: &ExtendedAddress,
        from_unix: u64,
        to_unix: u64,
    ) -> Result<AccountHistory> {
        if from_unix > to_unix {
            return Err(AckiNackiError::InvalidTransaction(format!(
                "the window is inverted: {from_unix} > {to_unix}"
            )));
        }
        // Read before the first page, as a request of its own: whatever the
        // node saw when it answered the pages is at least this fresh, so the
        // minimum is a lower bound even for a history of a single page.
        let index_time_before = self.index_time_unix().await?;
        let mut reader = HistoryReader::new(from_unix, to_unix, index_time_before)?;
        while !reader.is_finished() {
            // Newest first: the reader stops at the first page that reaches
            // below the window, so an old account is not read from its start.
            let before = reader
                .next_cursor()
                .map(|c| format!(", before: {}", Value::String(c.to_owned())))
                .unwrap_or_default();
            let data = self.gql(history_page_query(address, &before)).await?;
            reader.push(parse_history_page(&data, local_unix_time())?)?;
        }
        reader.finish()
    }

    async fn get_last_deploy_strict(&self, address: &ExtendedAddress) -> Result<Option<TxHash>> {
        last_deploy_strict(
            |before| {
                let before = before
                    .map(|c| format!(", before: {}", Value::String(c)))
                    .unwrap_or_default();
                let query = history_page_query(address, &before);
                async move { self.gql(query).await }
            },
            local_unix_time(),
        )
        .await
    }

    async fn get_events(&self, tx_hash: &TxHash) -> Result<Vec<String>> {
        Ok(parse_events(&self.gql(events_query(tx_hash)).await?))
    }

    async fn get_events_strict(&self, tx_hash: &TxHash) -> Result<Vec<String>> {
        parse_events_strict(&self.gql(events_query(tx_hash)).await?)
    }

    async fn get_message(&self, message_id: &str) -> Result<Option<MessageInfo>> {
        let message_id = &normalize_message_id(message_id)?;
        let gql = format!(
            "{{ blockchain {{ message(hash:\"{message_id}\") {{ id src dst body dst_transaction \
             {{ id aborted compute {{ exit_code }} }} }} }} }}"
        );
        parse_message(&self.gql(gql).await?, message_id)
    }

    async fn index_time_unix(&self) -> Result<u64> {
        let data = self.gql("{ info { lastBlockTime } }".to_owned()).await?;
        parse_index_time(&data, local_unix_time())
    }

    async fn account_state_at_index(
        &self,
        address: &ExtendedAddress,
    ) -> Result<(Option<AccountInfo>, u64)> {
        let gql = format!(
            "{{ info {{ lastBlockTime }} blockchain {{ account(account_id:\"{}\", dapp_id:\"{}\") \
             {{ info {{ acc_type code_hash data }} }} }} }}",
            address.account_id(),
            address.dapp_id()
        );
        parse_account_state_at_index(&self.gql(gql).await?, local_unix_time())
    }

    async fn encode_call(&self, call: &ContractCallRequest) -> Result<String> {
        let encoded = encode_message(self.context.clone(), self.call_encode_params(call)?)
            .await
            .map_err(format_tvm_client_error)?;
        Ok(encoded.message)
    }

    async fn get_last_deploy(&self, address: &ExtendedAddress) -> Result<Option<TxHash>> {
        last_deploy(|before| {
            let before = before
                .map(|cursor| format!(", before: \"{cursor}\""))
                .unwrap_or_default();
            self.gql(format!(
                "{{ blockchain {{ account(account_id:\"{}\", dapp_id:\"{}\") {{ \
                 transactions(last: 50{before}, archive: true) {{ edges {{ node {{ id aborted \
                 orig_status_name end_status_name }} }} pageInfo {{ hasPreviousPage startCursor \
                 }} }} }} }} }}",
                address.account_id(),
                address.dapp_id()
            ))
        })
        .await
    }

    async fn get_ext_out_page(
        &self,
        address: &ExtendedAddress,
        before: Option<String>,
    ) -> Result<ExtOutPage> {
        let before = before
            .map(|cursor| {
                format!(
                    ", before: {}",
                    serde_json::to_string(&cursor).unwrap_or_default()
                )
            })
            .unwrap_or_default();
        // gql-server's `ExtOut` filter matches both forms of an event,
        // `ExtOut` and `ExtOutV2`; its `ExtOutV2` filter matches the second
        // alone.
        let gql = format!(
            "{{ blockchain {{ account(account_id:\"{}\", dapp_id:\"{}\") {{ messages(msg_type: \
             [ExtOut], archive: true, last: 50{before}) {{ edges {{ node {{ dst body created_at \
             }} }} pageInfo {{ hasPreviousPage startCursor }} }} }} }} }}",
            address.account_id(),
            address.dapp_id()
        );
        Ok(parse_ext_out_page(&self.gql(gql).await?))
    }
}

/// One page of `address`'s transactions, the newest before the cursor
/// clause `before` (empty for the newest page), with the index time: what
/// [`parse_history_page`] reads.
fn history_page_query(address: &ExtendedAddress, before: &str) -> String {
    format!(
        "{{ info {{ lastBlockTime }} blockchain {{ account(account_id:\"{}\", dapp_id:\"{}\") {{ \
         info {{ acc_type }} transactions(last: 50, archive: true{before}) {{ edges {{ node {{ id \
         now aborted in_msg out_msgs orig_status_name end_status_name }} }} pageInfo {{ \
         hasPreviousPage startCursor }} }} }} }} }}",
        address.account_id(),
        address.dapp_id()
    )
}

/// The out-messages of `tx_hash` with their type and destination: what
/// [`parse_events`] reads.
fn events_query(tx_hash: &TxHash) -> String {
    format!(
        "{{ blockchain {{ transaction(hash:\"{}\") {{ out_messages {{ msg_type_name dst }} }} }} \
         }}",
        hex::encode(tx_hash)
    )
}

/// The query `get_account_info` sends, for its strict variant.
fn account_info_query(address: &ExtendedAddress) -> String {
    format!(
        "{{ blockchain {{ account(account_id:\"{}\", dapp_id:\"{}\") {{ info {{ acc_type \
         code_hash data }} }} }} }}",
        address.account_id(),
        address.dapp_id()
    )
}

fn local_unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl TvmAckiNacki {
    /// The parameters of the external message for `call`. `call_contract`
    /// sends exactly what these encode and `encode_call` encodes exactly
    /// these, so the length measured by one is the length sent by the other.
    fn call_encode_params(&self, call: &ContractCallRequest) -> Result<ParamsOfEncodeMessage> {
        let mut call_set =
            CallSet::some_with_function_and_input(&call.function, call.params.clone());
        if call.function == "finalizeDeposit" {
            let config = tvm_client::client::config(self.context.clone())
                .map_err(format_tvm_client_error)?;
            let lifetime = (config.abi.message_expiration_timeout / 1000).clamp(1, 240);
            if let Some(call) = call_set.as_mut() {
                call.header = Some(FunctionHeader {
                    expire: Some((local_unix_time() + u64::from(lifetime)) as u32),
                    ..Default::default()
                });
            }
        }
        Ok(ParamsOfEncodeMessage {
            abi: self.bridge_abi.clone(),
            address: Some(call.to.workchain_address()),
            call_set,
            signer: Signer::Keys {
                keys: self.keys.clone(),
            },
            ..Default::default()
        })
    }

    async fn gql(&self, query_text: String) -> Result<Value> {
        let res = query(self.context.clone(), ParamsOfQuery {
            query: query_text,
            variables: None,
        })
        .await
        .map_err(|e| AckiNackiError::NetworkError(e.to_string()))?;
        // `net::query` returns the whole GraphQL response, `{ "data": … }`.
        Ok(match res.result {
            Value::Object(mut obj) if obj.contains_key("data") => obj.remove("data").unwrap(),
            other => other,
        })
    }
}

/// Classify a tvm-sdk transaction JSON into status + compute exit code.
///
/// Prefers `compute.exit_code` (canonical transaction / GraphQL shape);
/// falls back to a top-level `exit_code` for older fixtures.
pub fn classify_tx_json(tx: &Value) -> (TransactionStatus, Option<i32>, bool) {
    let aborted = tx.get("aborted").and_then(|v| v.as_bool()).unwrap_or(false);
    let exit_code = tx
        .get("compute")
        .and_then(|c| c.get("exit_code"))
        .and_then(|v| v.as_i64())
        .or_else(|| tx.get("exit_code").and_then(|v| v.as_i64()))
        .map(|c| c as i32);
    let bad = aborted || exit_code.is_some_and(|c| c != 0);
    let status = if bad {
        TransactionStatus::Reverted
    } else {
        TransactionStatus::Confirmed
    };
    (status, exit_code, aborted)
}

fn replay_or_expiry(exit: i64) -> bool {
    use tvm_client::tvm::StdContractError;
    exit == StdContractError::ReplayProtection as i64
        || exit == StdContractError::ExtMessageExpired as i64
}

/// A node or transport failure for a message whose outcome is unknown, on
/// one line and bounded. Such an error carries no exit code: whatever its
/// text quotes is not a receipt.
fn sdk_diagnostic(error: &tvm_client::error::ClientError) -> String {
    fn excerpt(text: &str, limit: usize) -> String {
        let mut chars = text.chars();
        let mut line: String = chars
            .by_ref()
            .take(limit)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if chars.next().is_some() {
            line.push('…');
        }
        line
    }

    let node = crate::node_error::node_code(error.data())
        .map(|code| format!(", node {}", excerpt(code, 64)))
        .unwrap_or_default();
    format!(
        "SDK {}{node}: {}",
        error.code(),
        excerpt(error.message(), 200)
    )
}

/// A broadcast and its confirmation must refer to the same signed bytes.
/// Only the send phase can establish that the message never left the client.
async fn send_and_wait(
    params: ParamsOfSendMessage,
    send: impl AsyncFnOnce(ParamsOfSendMessage) -> ClientResult<ResultOfSendMessage>,
    wait: impl AsyncFnOnce(ParamsOfWaitForTransaction) -> ClientResult<ResultOfProcessMessage>,
) -> Result<ResultOfProcessMessage> {
    let message = params.message.clone();
    let abi = params.abi.clone();
    let sent = send(params).await.map_err(|error| {
        use tvm_client::processing::ErrorCode;

        let code = error.code();
        // Even a queue overflow or duplicate can carry an exit_code. Only
        // a TVM error establishes a refusal. A replay or expiry on a routing
        // retry says nothing about the first delivery.
        let refused = crate::node_error::node_code(error.data()) == Some("TVM_ERROR")
            && crate::node_error::node_exit_code(error.data())
                .is_some_and(|exit| exit != 0 && !replay_or_expiry(exit));
        if code == ErrorCode::MessageAlreadyExpired as u32 {
            AckiNackiError::ExpiredBeforeSend
        } else if refused
            || [
                ErrorCode::MessageHasNotDestinationAddress as u32,
                ErrorCode::InvalidMessageBoc as u32,
                ErrorCode::InvalidThread as u32,
                ErrorCode::DappIdRequired as u32,
            ]
            .contains(&code)
        {
            format_tvm_client_error(error)
        } else {
            // The node may have accepted the message before its reply was lost.
            AckiNackiError::TransactionNotFound(format!(
                "broadcast unconfirmed ({}, outcome unknown)",
                sdk_diagnostic(&error)
            ))
        }
    })?;
    let replay = sent
        .exit_code
        .is_some_and(|code| replay_or_expiry(i64::from(code)));
    let Some(tx_hash) = sent.tx_hash.filter(|hash| !hash.is_empty()) else {
        if (sent.aborted == Some(true) || sent.exit_code.is_some_and(|code| code != 0)) && !replay {
            return Err(AckiNackiError::TransactionFailed {
                message: format!("contract call aborted (exit_code={:?})", sent.exit_code),
                exit_code: sent.exit_code,
            });
        }
        return Err(AckiNackiError::TransactionNotFound(format!(
            "confirmation unavailable for message {} (no transaction hash, outcome unknown)",
            sent.message_hash.as_deref().unwrap_or("unknown")
        )));
    };
    let confirmed = wait(ParamsOfWaitForTransaction {
        message,
        abi,
        send_events: false,
        shard_block_id: String::new(),
        sending_endpoints: Some(Vec::new()),
        tx_hash: Some(tx_hash.clone()),
    })
    .await
    .map_err(|error| {
        use tvm_client::{processing::ErrorCode as WaitError, tvm::ErrorCode};

        // A failed poll is not a failed transaction. Preserve actual execution
        // failures from the SDK, but never take a transport failure for one.
        let code = error.code();
        let execution_error = [
            ErrorCode::TransactionAborted as u32,
            ErrorCode::ActionPhaseFailed as u32,
            ErrorCode::ContractExecutionError as u32,
        ]
        .contains(&code);
        if replay
            || (execution_error
                && error.data()["exit_code"]
                    .as_i64()
                    .is_some_and(replay_or_expiry))
        {
            AckiNackiError::TransactionNotFound(format!(
                "replay or expiry for transaction {tx_hash} (first delivery unknown, {})",
                sdk_diagnostic(&error)
            ))
        } else if sent.aborted == Some(true) {
            // The producer already reported an abort. A failed SDK lookup
            // for extra details cannot undo it, even with compute exit zero.
            AckiNackiError::TransactionFailed {
                message: format!(
                    "transaction {tx_hash} aborted (exit_code={:?}), confirmation failed ({})",
                    sent.exit_code,
                    sdk_diagnostic(&error)
                ),
                exit_code: sent.exit_code,
            }
        } else if execution_error {
            format_tvm_client_error(error)
        } else if [
            WaitError::MessageExpired as u32,
            WaitError::TransactionWaitTimeout as u32,
        ]
        .contains(&code)
        {
            // The SDK simulates a timed-out message locally and can put that
            // exit code in both the text and the JSON. Neither is a receipt.
            let id = error.data()["message_id"].as_str().unwrap_or("unknown");
            AckiNackiError::TransactionNotFound(format!(
                "confirmation timeout for message {id} ({}, outcome unknown)",
                sdk_diagnostic(&error)
            ))
        } else {
            AckiNackiError::TransactionNotFound(format!(
                "confirmation unavailable for transaction {tx_hash} ({}, outcome unknown)",
                sdk_diagnostic(&error)
            ))
        }
    })?;
    if classify_tx_json(&confirmed.transaction)
        .1
        .is_some_and(|exit| replay_or_expiry(i64::from(exit)))
    {
        return Err(AckiNackiError::TransactionNotFound(format!(
            "replay or expiry for transaction {tx_hash} (first delivery unknown)"
        )));
    }
    Ok(confirmed)
}

/// A refusal or a failed execution the SDK reported, with the exit code its
/// data carries: the code itself, then the local run's, then the
/// transaction's compute phase's, then the one in the node's own answer. The
/// message names them for people.
fn format_tvm_client_error(e: tvm_client::error::ClientError) -> AckiNackiError {
    let mut msg = e.message().to_string();
    let data = e.data();
    let exit_code = data
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .or_else(|| data.pointer("/local_error/data/exit_code")?.as_i64())
        .or_else(|| data.pointer("/transaction/compute/exit_code")?.as_i64())
        .or_else(|| data.pointer("/compute/exit_code")?.as_i64())
        .or_else(|| crate::node_error::node_exit_code(data))
        .and_then(|code| i32::try_from(code).ok());
    if let Some(code) = data.get("exit_code").and_then(|v| v.as_i64()) {
        msg.push_str(&format!(" (exit_code={code})"));
    }
    if let Some(local) = data.get("local_error") {
        if let Some(local_code) = local
            .get("data")
            .and_then(|d| d.get("exit_code"))
            .and_then(|v| v.as_i64())
        {
            msg.push_str(&format!(" (local_exit_code={local_code})"));
        }
        if let Some(local_msg) = local.get("message").and_then(|v| v.as_str()) {
            msg.push_str(&format!(" [{local_msg}]"));
        }
    }
    // Nested compute.exit_code inside error data.
    if let Some(code) = data
        .pointer("/transaction/compute/exit_code")
        .and_then(|v| v.as_i64())
        .or_else(|| data.pointer("/compute/exit_code").and_then(|v| v.as_i64()))
    {
        if !msg.contains("exit_code=") {
            msg.push_str(&format!(" (exit_code={code})"));
        }
    }
    // A message the node refused before accepting it: the SDK files the
    // node's answer under `node_error.extensions.details`
    // (`send_message_server_error`), and the node puts the compute-phase exit
    // code there. Read from nowhere else, the code never reached the message,
    // and callers took a contract refusal for one that carries no code.
    if let Some(code) = crate::node_error::node_exit_code(data) {
        if !msg.contains("exit_code=") {
            msg.push_str(&format!(" (exit_code={code})"));
        }
    }
    if let Some(addr) = data.get("account_address").and_then(|v| v.as_str()) {
        msg.push_str(&format!(" (account={addr})"));
    }
    if !data.as_object().is_none_or(|o| o.len() <= 1) {
        if let Ok(extra) = serde_json::to_string(data) {
            if extra.len() < 512 {
                msg.push_str(&format!(" data={extra}"));
            }
        }
    }
    AckiNackiError::TransactionFailed {
        message: msg,
        exit_code,
    }
}

fn parse_tx_hash(id: Option<&str>) -> Result<TxHash> {
    let unavailable = || {
        AckiNackiError::TransactionNotFound(
            "confirmation has no valid transaction id (outcome unknown)".into(),
        )
    };
    let id = id.ok_or_else(unavailable)?.trim_start_matches("0x");
    if id.is_empty() || id.len() > 64 {
        return Err(unavailable());
    }
    // Some nodes omit leading zero bytes.
    let bytes = hex::decode(id).map_err(|_| unavailable())?;
    let mut hash = [0u8; 32];
    hash[32 - bytes.len()..].copy_from_slice(&bytes);
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn local_expiry_skips_confirmation() {
        let result = send_and_wait(
            ParamsOfSendMessage::default(),
            |_| async {
                Err(tvm_client::error::ClientError::new(
                    501,
                    "expired",
                    json!({}),
                ))
            },
            |_| async { panic!("no message was sent") },
        )
        .await;
        assert!(matches!(result, Err(AckiNackiError::ExpiredBeforeSend)));
    }

    #[tokio::test]
    async fn a_lost_send_reply_is_distinct_from_a_node_refusal() {
        let node = |kind, exit| {
            json!({"node_error":{"extensions":{
                "code":kind, "details":{"exit_code":exit}
            }}})
        };
        for (code, data, refused) in [
            (11, json!({}), false),
            (623, json!({"exit_code": 224}), false),
            (505, node("QUEUE_OVERFLOW", 0), false),
            (621, node("DUPLICATE_MESSAGE", 0), false),
            (621, node("INTERNAL_ERROR", 2), false),
            (621, node("TVM_ERROR", 0), false),
            (621, node("TVM_ERROR", 52), false),
            (621, node("TVM_ERROR", 57), false),
            (621, node("TVM_ERROR", 224), true),
        ] {
            let error = send_and_wait(
                ParamsOfSendMessage::default(),
                |_| async move {
                    Err(tvm_client::error::ClientError::new(
                        code,
                        "send failed",
                        data,
                    ))
                },
                |_| async { panic!("no transaction hash to poll") },
            )
            .await
            .unwrap_err();
            if refused {
                assert!(matches!(error, AckiNackiError::TransactionFailed { .. }));
                assert_eq!(error.exit_code(), Some(224));
                assert!(error.to_string().contains("exit_code=224"));
            } else {
                assert!(matches!(error, AckiNackiError::TransactionNotFound(_)));
                assert_eq!(error.exit_code(), None);
            }
        }
    }

    #[tokio::test]
    async fn unknown_outcomes_preserve_bounded_diagnostics_without_an_exit_code() {
        for broadcast in [true, false] {
            let failure = || {
                tvm_client::error::ClientError::new(
                    621,
                    format!(
                        "queue full\nexit_code=259 local_exit_code=Some(262) \"exit_code\":224 \
                         STALE_UPDATE {}end",
                        "\u{754c}".repeat(300)
                    ),
                    json!({"node_error":{"extensions":{"code":"QUEUE_OVERFLOW"}}}),
                )
            };
            let result = send_and_wait(
                ParamsOfSendMessage::default(),
                |_| async {
                    if broadcast {
                        Err(failure())
                    } else {
                        Ok(ResultOfSendMessage {
                            tx_hash: Some("abc".into()),
                            ..Default::default()
                        })
                    }
                },
                |_| async { Err(failure()) },
            )
            .await
            .unwrap_err();
            assert!(matches!(result, AckiNackiError::TransactionNotFound(_)));
            let msg = result.to_string();
            assert!(
                msg.contains("SDK 621")
                    && msg.contains("QUEUE_OVERFLOW")
                    && msg.contains("queue full")
            );
            assert!(msg.contains('…') && !msg.contains("end") && !msg.contains('\n'));
            assert_eq!(result.exit_code(), None);
        }
    }

    #[tokio::test]
    async fn a_failed_lookup_cannot_hide_a_reported_action_abort() {
        for (exit, failed) in [
            (None, true),
            (Some(0), true),
            (Some(52), false),
            (Some(57), false),
        ] {
            for code in [601, 508] {
                let result = send_and_wait(
                    ParamsOfSendMessage::default(),
                    |_| async {
                        Ok(ResultOfSendMessage {
                            aborted: Some(true),
                            exit_code: exit,
                            tx_hash: Some("abc".into()),
                            ..Default::default()
                        })
                    },
                    |p: ParamsOfWaitForTransaction| async move {
                        assert_eq!(p.tx_hash.as_deref(), Some("abc"));
                        Err(tvm_client::error::ClientError::new(
                            code,
                            "unknown account field, exit_code=51",
                            json!({}),
                        ))
                    },
                )
                .await
                .unwrap_err();
                if failed {
                    assert!(matches!(result, AckiNackiError::TransactionFailed { .. }));
                    assert_eq!(result.exit_code(), exit);
                } else {
                    assert!(matches!(result, AckiNackiError::TransactionNotFound(_)));
                }
                let msg = result.to_string();
                assert!(msg.contains("abc") && msg.contains("unknown account field"));
            }
        }
    }

    #[tokio::test]
    async fn a_replay_does_not_establish_the_first_delivery_failed() {
        for exit in [52, 57] {
            for hash in [None, Some("abc".to_string())] {
                let result = send_and_wait(
                    ParamsOfSendMessage::default(),
                    |_| async move {
                        Ok(ResultOfSendMessage {
                            aborted: Some(true),
                            exit_code: Some(exit),
                            tx_hash: hash,
                            ..Default::default()
                        })
                    },
                    |_| async {
                        Err(tvm_client::error::ClientError::new(
                            414,
                            "failed",
                            json!({"exit_code": exit}),
                        ))
                    },
                )
                .await;
                assert!(matches!(
                    result,
                    Err(AckiNackiError::TransactionNotFound(_))
                ));
            }
        }
    }

    #[tokio::test]
    async fn a_broadcast_without_a_hash_cannot_be_confirmed() {
        let result = send_and_wait(
            ParamsOfSendMessage::default(),
            |_| async { Ok(ResultOfSendMessage::default()) },
            |_| async { panic!("no transaction hash to poll") },
        )
        .await;
        assert!(matches!(
            result,
            Err(AckiNackiError::TransactionNotFound(_))
        ));
        for id in [
            None,
            Some(""),
            Some("0x"),
            Some("broken"),
            Some(&"aa".repeat(33)),
        ] {
            assert!(matches!(
                parse_tx_hash(id),
                Err(AckiNackiError::TransactionNotFound(_))
            ));
        }
    }

    #[tokio::test]
    async fn distinguish_failed_polls_from_failed_execution() {
        for code in [601, 414] {
            let error = send_and_wait(
                ParamsOfSendMessage::default(),
                |_| async {
                    Ok(ResultOfSendMessage {
                        tx_hash: Some("abc".into()),
                        ..Default::default()
                    })
                },
                |_| async {
                    Err(tvm_client::error::ClientError::new(
                        code,
                        "failed",
                        json!({"exit_code": 224}),
                    ))
                },
            )
            .await
            .unwrap_err();
            if code == 414 {
                assert!(matches!(error, AckiNackiError::TransactionFailed { .. }));
                assert_eq!(error.exit_code(), Some(224));
                assert!(error.to_string().contains("exit_code=224"));
            } else {
                assert!(matches!(error, AckiNackiError::TransactionNotFound(_)));
                assert_eq!(error.exit_code(), None);
            }
        }
    }

    #[tokio::test]
    async fn wait_timeout_never_reports_a_simulated_contract_refusal() {
        for code in [507, 508] {
            for exit in [259, 262] {
                let error = tvm_client::error::ClientError::new(
                    code,
                    format!("Possible reason: exit_code={exit}"),
                    json!({
                        "message_id": "abc",
                        "local_error": { "data": { "exit_code": exit } }
                    }),
                );
                let error = send_and_wait(
                    ParamsOfSendMessage {
                        message: "signed".into(),
                        ..Default::default()
                    },
                    |params: ParamsOfSendMessage| async move {
                        assert_eq!(params.message, "signed");
                        Ok(ResultOfSendMessage {
                            tx_hash: Some("hash".into()),
                            ..Default::default()
                        })
                    },
                    |params: ParamsOfWaitForTransaction| async move {
                        assert_eq!(params.message, "signed");
                        assert_eq!(params.tx_hash.as_deref(), Some("hash"));
                        Err(error)
                    },
                )
                .await
                .unwrap_err();
                assert!(matches!(error, AckiNackiError::TransactionNotFound(_)));
                assert_eq!(error.exit_code(), None);
                let msg = error.to_string();
                assert!(msg.contains("abc") && msg.contains(&code.to_string()));
            }
        }
    }

    #[test]
    fn a_failed_execution_reports_the_exit_code_its_data_carries() {
        let node =
            |exit: Value| json!({"node_error":{"extensions":{"details":{"exit_code":exit}}}});
        for (data, exit) in [
            (
                json!({"exit_code": 224, "local_error": {"data": {"exit_code": 51}}}),
                Some(224),
            ),
            (
                json!({"local_error": {"data": {"exit_code": 51}, "message": "local"}}),
                Some(51),
            ),
            (
                json!({"transaction": {"compute": {"exit_code": 242}}}),
                Some(242),
            ),
            (json!({"compute": {"exit_code": 0}}), Some(0)),
            (node(json!(259)), Some(259)),
            (node(json!("262")), Some(262)),
            (
                json!({"exit_code": "224", "account_address": "0:244"}),
                None,
            ),
            (json!({}), None),
        ] {
            let error = format_tvm_client_error(tvm_client::error::ClientError::new(
                414,
                "Contract execution was terminated with error, exit code: 1",
                data.clone(),
            ));
            assert!(matches!(error, AckiNackiError::TransactionFailed { .. }));
            assert_eq!(error.exit_code(), exit, "{data}");
        }
    }

    #[test]
    fn classify_success() {
        let tx = json!({
            "aborted": false,
            "compute": { "exit_code": 0, "gas_used": 100 }
        });
        let (status, code, aborted) = classify_tx_json(&tx);
        assert_eq!(status, TransactionStatus::Confirmed);
        assert_eq!(code, Some(0));
        assert!(!aborted);
    }

    #[test]
    fn classify_an_aborted_transaction_by_its_exit_code() {
        let tx = json!({
            "aborted": true,
            "compute": { "exit_code": 220 }
        });
        let (status, code, aborted) = classify_tx_json(&tx);
        assert_eq!(status, TransactionStatus::Reverted);
        assert_eq!(code, Some(220));
        assert!(aborted);
    }

    #[test]
    fn classify_redeploy_51() {
        let tx = json!({
            "aborted": true,
            "compute": { "exit_code": 51 }
        });
        let (status, code, _) = classify_tx_json(&tx);
        assert_eq!(status, TransactionStatus::Reverted);
        assert_eq!(code, Some(EXIT_CONSTRUCTOR_ALREADY_CALLED));
    }

    const FINALIZE_ABI: &str = r#"{
        "ABI version": 2, "version": "2.4", "header": ["pubkey", "time", "expire"],
        "functions": [{ "name": "finalizeDeposit", "inputs": [
            {"name": "chainId", "type": "uint256"}, {"name": "header", "type": "bytes"},
            {"name": "txIndex", "type": "uint16"}, {"name": "receiptProof", "type": "bytes[]"},
            {"name": "logIndex", "type": "uint16"}], "outputs": [] }]
    }"#;

    fn offline_client() -> TvmAckiNacki {
        let keys = tvm_client::crypto::generate_random_sign_keys(Arc::new(
            ClientContext::new(ClientConfig::default()).unwrap(),
        ))
        .unwrap();
        TvmAckiNacki::connect(TvmClientConfig {
            graphql_endpoints: vec!["http://127.0.0.1:1/graphql".to_owned()],
            keys,
            bridge_abi: Abi::Json(FINALIZE_ABI.to_owned()),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn an_encoded_finalize_deposit_decodes_back_to_its_parameters() {
        let client = offline_client();
        let params = json!({
            "chainId": "42161",
            "header": "f90211a0",
            "txIndex": 7,
            "receiptProof": ["aabb", "ccddee"],
            "logIndex": 3,
        });
        let call = ContractCallRequest {
            from: ExtendedAddress::parse(&format!("{}::{}", "11".repeat(32), "22".repeat(32)))
                .unwrap(),
            to: ExtendedAddress::parse(&format!("{}::{}", "33".repeat(32), "44".repeat(32)))
                .unwrap(),
            function: "finalizeDeposit".to_owned(),
            params: params.clone(),
        };
        let message = client.encode_call(&call).await.unwrap();
        assert!(!message.is_empty());
        let decoded = tvm_client::abi::decode_message(
            client.context.clone(),
            tvm_client::abi::ParamsOfDecodeMessage {
                abi: Abi::Json(FINALIZE_ABI.to_owned()),
                message,
                allow_partial: false,
                function_name: None,
                data_layout: None,
            },
        )
        .unwrap();
        assert_eq!(decoded.name, "finalizeDeposit");
        let input = decoded.value.unwrap();
        assert_eq!(input["header"], "f90211a0");
        assert_eq!(input["receiptProof"], json!(["aabb", "ccddee"]));
        assert_eq!(input["txIndex"], "7");
        assert_eq!(input["logIndex"], "3");
        assert_eq!(
            input["chainId"],
            "0x000000000000000000000000000000000000000000000000000000000000a4b1"
        );
        // The header carries the expiry that `call_contract` also sets.
        let header = decoded.header.unwrap();
        assert!(header.expire.unwrap() as u64 >= local_unix_time());
    }
}
