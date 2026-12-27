//! Beacon REST source (`/eth/v1/beacon/light_client/finality_update`).
//!
//! Also resolves the network's signing domain (`/eth/v1/beacon/genesis` + the
//! fork schedule from `/eth/v1/config/spec`) so the prover gets the
//! `fork_version` that was active in the slot before each update's
//! `signature_slot` instead of a compiled-in mainnet constant.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use alloy::{
    primitives::B256,
    providers::{Provider, ProviderBuilder, RootProvider},
    rpc::types::{Filter, Header as RpcHeader, Log},
};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::Value;

use crate::{
    ancestry::ExecLink,
    error::RelayerError,
    types::{parse_finality_update, BeaconChainParams, FinalityUpdate, GLOAS_NOT_SCHEDULED},
};

#[async_trait]
pub trait BeaconSource: Send + Sync {
    async fn fetch_finality(&self) -> Result<FinalityUpdate, RelayerError>;

    /// `GET /eth/v1/beacon/light_client/updates?start_period=P&count=1`, with
    /// the domain it was signed under. What a rotate proves.
    async fn period_update(&self, period: u64) -> Result<PeriodUpdate, RelayerError>;
}

/// The best update the beacon node holds for one period, as it answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeriodUpdate {
    pub raw_json: String,
    pub chain: Option<BeaconChainParams>,
}

/// `signature_slot` of a `/updates` answer, else its attested slot plus one.
fn update_signature_slot(json: &str) -> Result<u64, RelayerError> {
    let v: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| RelayerError::beacon(format!("light_client/updates JSON: {e}")))?;
    let data = if v.is_array() {
        &v[0]["data"]
    } else if v.get("data").is_some() {
        &v["data"]
    } else {
        &v
    };
    let slot = |x: &serde_json::Value| {
        x.as_u64()
            .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
    };
    slot(&data["signature_slot"])
        .or_else(|| slot(&data["attested_header"]["beacon"]["slot"]).map(|s| s + 1))
        .ok_or_else(|| {
            RelayerError::beacon("light_client/updates: no signature_slot or attested slot")
        })
}

/// Execution header walk used after an accepted checkpoint. Returns the span
/// between two anchors, oldest first — the order `submitAncestry` takes.
/// `Ok(None)` means no payload exists for this pair, and no retry will make
/// one: the older anchor is further back than `max`, or it is not an ancestor
/// of `newer` at all, or the two are adjacent with nothing between them. A
/// transient `Err` is the opposite — the headers may well be fetchable on the
/// next try — so the two must not be treated alike.
#[async_trait]
pub trait ExecutionSource: Send + Sync {
    async fn ancestry_span(
        &self,
        newer: [u8; 32],
        older: [u8; 32],
        max: usize,
    ) -> Result<Option<Vec<Vec<u8>>>, RelayerError>;

    /// The headers from `top` back, oldest first and `top` last: at most
    /// `max`, and none past `stop`, which ends the list when it is reached.
    async fn headers_back(
        &self,
        top: [u8; 32],
        stop: [u8; 32],
        max: usize,
    ) -> Result<Vec<Vec<u8>>, RelayerError>;
}

/// In-memory epoch chain for tests (`Relayer::with_execution`).
pub struct InMemoryExecution {
    chains: Mutex<std::collections::HashMap<[u8; 32], Vec<Vec<u8>>>>,
}

impl InMemoryExecution {
    pub fn single(checkpoint: [u8; 32], headers: Vec<Vec<u8>>) -> Self {
        Self::many(vec![(checkpoint, headers)])
    }

    /// Several spans, each keyed by its newer end — enough to walk more than
    /// one checkpoint in a test.
    pub fn many(spans: Vec<([u8; 32], Vec<Vec<u8>>)>) -> Self {
        Self {
            chains: Mutex::new(spans.into_iter().collect()),
        }
    }
}

#[async_trait]
impl ExecutionSource for InMemoryExecution {
    async fn ancestry_span(
        &self,
        newer: [u8; 32],
        older: [u8; 32],
        max: usize,
    ) -> Result<Option<Vec<Vec<u8>>>, RelayerError> {
        let chains = self.chains.lock().expect("poisoned");
        let headers = chains
            .get(&newer)
            .cloned()
            .ok_or_else(|| RelayerError::other("in-memory execution: unknown checkpoint"))?;
        let max = max.clamp(3, 33);
        let span: Vec<Vec<u8>> = headers.into_iter().take(max).collect();
        let Some(first) = span.first() else {
            return Ok(None);
        };
        if crate::header_rlp::keccak256(first) != older {
            return Ok(None);
        }
        Ok(Some(span))
    }

    async fn headers_back(
        &self,
        top: [u8; 32],
        stop: [u8; 32],
        max: usize,
    ) -> Result<Vec<Vec<u8>>, RelayerError> {
        let chains = self.chains.lock().expect("poisoned");
        let by_hash: std::collections::HashMap<[u8; 32], &Vec<u8>> = chains
            .values()
            .flatten()
            .map(|h| (crate::header_rlp::keccak256(h), h))
            .collect();
        if !by_hash.contains_key(&top) {
            return Err(RelayerError::other("in-memory execution: unknown block"));
        }
        let mut out = Vec::new();
        let mut h = top;
        // A parent the source does not hold ends the list, as the start of
        // the chain would.
        while let Some(rlp) = by_hash.get(&h) {
            out.push((*rlp).clone());
            if h == stop || out.len() >= max.max(1) {
                break;
            }
            h = crate::header_rlp::rlp_parent_hash(rlp)?;
        }
        out.reverse();
        Ok(out)
    }
}

/// Network constants of a beacon node. Genesis root and `SLOTS_PER_EPOCH`
/// do not change. The forks do, when one that was
/// `FAR_FUTURE_EPOCH` gets a real epoch: a cached
/// [`GLOAS_NOT_SCHEDULED`] is therefore fetched again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainSpec {
    pub genesis_validators_root: [u8; 32],
    /// `(activation_epoch, fork_version)` sorted by epoch; unscheduled forks
    /// (`FAR_FUTURE_EPOCH`) are dropped.
    pub fork_schedule: Vec<(u64, [u8; 4])>,
    pub slots_per_epoch: u64,
    /// First Gloas slot, [`GLOAS_NOT_SCHEDULED`] if the network has none.
    pub gloas_fork_slot: u64,
}

impl ChainSpec {
    /// Fork version active at `slot`.
    pub fn fork_version_at_slot(&self, slot: u64) -> Result<[u8; 4], RelayerError> {
        let epoch = slot / self.slots_per_epoch.max(1);
        fork_version_at_epoch(&self.fork_schedule, epoch).ok_or_else(|| {
            RelayerError::beacon(format!("no fork version scheduled at epoch {epoch}"))
        })
    }

    /// The domain of an update signed at `signature_slot`: the committee signs
    /// with the version of the slot before.
    pub fn params_signed_at(&self, signature_slot: u64) -> Result<BeaconChainParams, RelayerError> {
        Ok(BeaconChainParams {
            fork_version: self.fork_version_at_slot(signature_slot.saturating_sub(1))?,
            genesis_validators_root: self.genesis_validators_root,
            gloas_fork_slot: self.gloas_fork_slot,
        })
    }

    /// Whether an update attested at `attested_slot` was signed under a later
    /// fork's version ([`FinalityUpdate::crosses_fork`]).
    pub fn crosses_fork(
        &self,
        attested_slot: u64,
        signature_slot: u64,
    ) -> Result<bool, RelayerError> {
        let signed_under = self.params_signed_at(signature_slot)?.fork_version;
        Ok(signed_under != self.fork_version_at_slot(attested_slot)?)
    }
}

/// `GET /eth/v1/config/spec` → first slot of the Gloas fork
/// (`GLOAS_FORK_EPOCH × SLOTS_PER_EPOCH`); [`GLOAS_NOT_SCHEDULED`] when the
/// epoch is absent or `FAR_FUTURE_EPOCH`.
pub fn parse_gloas_fork_slot(spec_json: &str, slots_per_epoch: u64) -> Result<u64, RelayerError> {
    let v: Value = serde_json::from_str(spec_json)
        .map_err(|e| RelayerError::beacon(format!("spec JSON: {e}")))?;
    let epoch = match &v["data"]["GLOAS_FORK_EPOCH"] {
        Value::String(s) => Some(
            s.parse::<u64>()
                .map_err(|e| RelayerError::beacon(format!("spec: GLOAS_FORK_EPOCH={s}: {e}")))?,
        ),
        Value::Number(n) => n.as_u64(),
        _ => None,
    };
    Ok(epoch
        .filter(|e| *e != u64::MAX)
        .and_then(|e| e.checked_mul(slots_per_epoch))
        .unwrap_or(GLOAS_NOT_SCHEDULED))
}

/// `GET /eth/v1/beacon/genesis` → `data.genesis_validators_root`.
pub fn parse_genesis_validators_root(json: &str) -> Result<[u8; 32], RelayerError> {
    let v: Value = serde_json::from_str(json)
        .map_err(|e| RelayerError::beacon(format!("genesis JSON: {e}")))?;
    let s = v["data"]["genesis_validators_root"]
        .as_str()
        .ok_or_else(|| RelayerError::beacon("missing data.genesis_validators_root"))?;
    let raw = hex::decode(s.trim_start_matches("0x"))
        .map_err(|e| RelayerError::beacon(format!("genesis_validators_root hex: {e}")))?;
    raw.try_into()
        .map_err(|_| RelayerError::beacon("genesis_validators_root must be 32 bytes"))
}

/// `GET /eth/v1/config/spec` → fork schedule. Every `<NAME>_FORK_VERSION` is
/// paired with `<NAME>_FORK_EPOCH` (`GENESIS_FORK_VERSION` activates at epoch
/// 0). Versions without an epoch, or with `FAR_FUTURE_EPOCH`, are skipped.
pub fn parse_fork_schedule(spec_json: &str) -> Result<Vec<(u64, [u8; 4])>, RelayerError> {
    let v: Value = serde_json::from_str(spec_json)
        .map_err(|e| RelayerError::beacon(format!("spec JSON: {e}")))?;
    let data = v["data"]
        .as_object()
        .ok_or_else(|| RelayerError::beacon("spec: missing data object"))?;
    let mut out = Vec::new();
    for (key, val) in data {
        let Some(name) = key.strip_suffix("_FORK_VERSION") else {
            continue;
        };
        let version_hex = val
            .as_str()
            .ok_or_else(|| RelayerError::beacon(format!("spec: {key} is not a string")))?;
        let raw = hex::decode(version_hex.trim_start_matches("0x"))
            .map_err(|e| RelayerError::beacon(format!("spec: {key} hex: {e}")))?;
        let version: [u8; 4] = raw
            .try_into()
            .map_err(|_| RelayerError::beacon(format!("spec: {key} must be 4 bytes")))?;
        let epoch = if name == "GENESIS" {
            0
        } else {
            let Some(e) = data.get(&format!("{name}_FORK_EPOCH")) else {
                continue;
            };
            let e = match e {
                Value::String(s) => s.parse::<u64>().ok(),
                Value::Number(n) => n.as_u64(),
                _ => None,
            };
            match e {
                Some(e) if e != u64::MAX => e,
                _ => continue,
            }
        };
        out.push((epoch, version));
    }
    if out.is_empty() {
        return Err(RelayerError::beacon("spec: no *_FORK_VERSION entries"));
    }
    out.sort();
    Ok(out)
}

/// Latest scheduled fork whose activation epoch is `<= epoch`.
pub fn fork_version_at_epoch(schedule: &[(u64, [u8; 4])], epoch: u64) -> Option<[u8; 4]> {
    schedule
        .iter()
        .filter(|(e, _)| *e <= epoch)
        .max_by_key(|(e, _)| *e)
        .map(|(_, v)| *v)
}

fn parse_slots_per_epoch(spec_json: &str) -> u64 {
    serde_json::from_str::<Value>(spec_json)
        .ok()
        .and_then(|v| {
            v["data"]["SLOTS_PER_EPOCH"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .or_else(|| v["data"]["SLOTS_PER_EPOCH"].as_u64())
        })
        .unwrap_or(32)
}

pub struct HttpBeaconSource {
    client: Client,
    base_url: String,
    spec: Mutex<Option<(Instant, ChainSpec)>>,
}

impl HttpBeaconSource {
    pub fn new(base_url: impl Into<String>) -> Result<Self, RelayerError> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| RelayerError::beacon(e.to_string()))?;
        Ok(Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            spec: Mutex::new(None),
        })
    }

    async fn get_text(&self, url: &str) -> Result<String, RelayerError> {
        let resp = self
            .client
            .get(url)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| RelayerError::beacon(format!("GET {url}: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| RelayerError::beacon(format!("read {url}: {e}")))?;
        if !status.is_success() {
            return Err(RelayerError::beacon(format!(
                "GET {url} -> {status}: {}",
                body.chars().take(200).collect::<String>()
            )));
        }
        Ok(body)
    }

    /// Genesis root + fork schedule of the connected network. A spec whose
    /// Gloas slot is still [`GLOAS_NOT_SCHEDULED`] is fetched again so a
    /// daemon started before the epoch was published picks it up without a
    /// restart; any other is fetched again after [`SPEC_MAX_AGE`], for the
    /// forks scheduled later.
    pub async fn chain_spec(&self) -> Result<ChainSpec, RelayerError> {
        if let Some((at, s)) = self.spec.lock().expect("poisoned").as_ref() {
            if spec_cache_holds(s, at.elapsed()) {
                return Ok(s.clone());
            }
        }
        let genesis = self
            .get_text(&format!("{}/eth/v1/beacon/genesis", self.base_url))
            .await?;
        let spec = self
            .get_text(&format!("{}/eth/v1/config/spec", self.base_url))
            .await?;
        let slots_per_epoch = parse_slots_per_epoch(&spec);
        let resolved = ChainSpec {
            genesis_validators_root: parse_genesis_validators_root(&genesis)?,
            fork_schedule: parse_fork_schedule(&spec)?,
            slots_per_epoch,
            gloas_fork_slot: parse_gloas_fork_slot(&spec, slots_per_epoch)?,
        };
        *self.spec.lock().expect("poisoned") = Some((Instant::now(), resolved.clone()));
        Ok(resolved)
    }

    /// Signing domain for an update signed at `signature_slot`.
    pub async fn chain_params_at(
        &self,
        signature_slot: u64,
    ) -> Result<BeaconChainParams, RelayerError> {
        self.chain_spec().await?.params_signed_at(signature_slot)
    }
}

#[async_trait]
impl BeaconSource for HttpBeaconSource {
    async fn fetch_finality(&self) -> Result<FinalityUpdate, RelayerError> {
        let url = format!(
            "{}/eth/v1/beacon/light_client/finality_update",
            self.base_url
        );
        let body = self.get_text(&url).await?;
        let mut update = parse_finality_update(&body)?;
        let prev = update.committee_update_period();
        update.committee_json = self.fetch_period_update(prev).await?;
        let spec = self.chain_spec().await?;
        update.crosses_fork = spec.crosses_fork(update.attested_slot, update.signature_slot)?;
        update.chain = Some(spec.params_signed_at(update.signature_slot)?);
        Ok(update)
    }

    async fn period_update(&self, period: u64) -> Result<PeriodUpdate, RelayerError> {
        let raw_json = self.fetch_period_update(period).await?;
        let chain = Some(
            self.chain_params_at(update_signature_slot(&raw_json)?)
                .await?,
        );
        Ok(PeriodUpdate {
            raw_json,
            chain,
        })
    }
}

impl HttpBeaconSource {
    /// `GET /eth/v1/beacon/light_client/updates?start_period=P&count=1`
    /// (`next_sync_committee` of period P is the **current** committee of P+1).
    pub async fn fetch_period_update(&self, period: u64) -> Result<String, RelayerError> {
        let url = format!(
            "{}/eth/v1/beacon/light_client/updates?start_period={period}&count=1",
            self.base_url
        );
        let resp = self
            .client
            .get(&url)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| RelayerError::beacon(format!("GET {url}: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| RelayerError::beacon(format!("read {url}: {e}")))?;
        if !status.is_success() {
            return Err(RelayerError::beacon(format!(
                "GET {url} -> {status}: {}",
                body.chars().take(200).collect::<String>()
            )));
        }
        Ok(body)
    }

    /// `GET /eth/v2/beacon/blocks/{slot}` → execution `block_hash` /
    /// `parent_hash`.
    pub async fn fetch_exec_link_at_slot(&self, slot: u64) -> Result<ExecLink, RelayerError> {
        parse_exec_link(&self.fetch_block_json(slot).await?)
    }

    /// The execution hash the light client anchors for the block at `slot`
    /// ([`parse_anchored_exec_hash`]).
    pub async fn fetch_anchored_exec_hash(&self, slot: u64) -> Result<[u8; 32], RelayerError> {
        parse_anchored_exec_hash(&self.fetch_block_json(slot).await?)
    }

    async fn fetch_block_json(&self, slot: u64) -> Result<String, RelayerError> {
        let url = format!("{}/eth/v2/beacon/blocks/{slot}", self.base_url);
        let resp = self
            .client
            .get(&url)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| RelayerError::beacon(format!("GET {url}: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| RelayerError::beacon(format!("read {url}: {e}")))?;
        if !status.is_success() {
            return Err(RelayerError::beacon(format!(
                "GET {url} -> {status}: {}",
                body.chars().take(200).collect::<String>()
            )));
        }
        Ok(body)
    }
}

/// Retry `eth_getLogs` on transient RPC rate limits (HTTP 429 / CU/sec caps).
const GET_LOGS_MAX_ATTEMPTS: u32 = 5;
const GET_LOGS_INITIAL_BACKOFF_MS: u64 = 500;
const GET_LOGS_MAX_BACKOFF_MS: u64 = 8_000;

/// Whether an Ethereum RPC error is likely transient (429 / throughput).
pub fn is_retryable_eth_rpc_error(err: &impl std::fmt::Display) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("429")
        || msg.contains("rate limit")
        || msg.contains("compute units per second")
        || msg.contains("too many requests")
}

/// `eth_getLogs`, retried with backoff while the RPC rate-limits.
pub async fn get_logs_with_retry<P: Provider>(
    provider: &P,
    filter: &Filter,
) -> Result<Vec<Log>, RelayerError> {
    let mut attempt = 0u32;
    let mut backoff_ms = GET_LOGS_INITIAL_BACKOFF_MS;
    loop {
        attempt += 1;
        match provider.get_logs(filter).await {
            Ok(logs) => return Ok(logs),
            Err(e) if is_retryable_eth_rpc_error(&e) && attempt < GET_LOGS_MAX_ATTEMPTS => {
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                backoff_ms = backoff_ms.saturating_mul(2).min(GET_LOGS_MAX_BACKOFF_MS);
            },
            Err(e) => {
                return Err(RelayerError::eth(format!(
                    "get_logs failed after {attempt} attempt(s): {e}"
                )));
            },
        }
    }
}

/// Execution-layer JSON-RPC (`eth_getBlockByHash`) for header RLP.
pub struct EthExecutionRpc {
    provider: RootProvider,
}

impl EthExecutionRpc {
    pub fn new(url: impl Into<String>) -> Result<Self, RelayerError> {
        let url: String = url.into();
        let url = url
            .parse()
            .map_err(|e| RelayerError::eth(format!("ETH_RPC_URL: {e}")))?;
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| RelayerError::eth(e.to_string()))?;
        Ok(Self {
            provider: ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_reqwest(client, url),
        })
    }

    /// Reads only the header fields of the block: the transaction hashes,
    /// uncles and withdrawals beside them are not parsed.
    pub async fn header_rlp(&self, block_hash: [u8; 32]) -> Result<Vec<u8>, RelayerError> {
        let hash = B256::from(block_hash);
        let header: RpcHeader = self
            .provider
            .raw_request::<_, Option<RpcHeader>>("eth_getBlockByHash".into(), (hash, false))
            .await
            .map_err(|e| RelayerError::eth(format!("eth_getBlockByHash: {e}")))?
            .ok_or_else(|| RelayerError::eth(format!("unknown block {hash}")))?;
        Ok(crate::header_rlp::encode_header_rlp(&header)?.to_vec())
    }

    /// The headers from `top` back, oldest first and `top` last: at most
    /// `max`, ending early at `stop`. Each one is checked to hash to the hash
    /// it was fetched for.
    pub async fn headers_back(
        &self,
        top: [u8; 32],
        stop: [u8; 32],
        max: usize,
    ) -> Result<Vec<Vec<u8>>, RelayerError> {
        let mut headers = Vec::new();
        let mut h = top;
        loop {
            let rlp = self.header_rlp(h).await?;
            if crate::header_rlp::keccak256(&rlp) != h {
                return Err(RelayerError::other(
                    "eth_getBlockByHash RLP does not keccak to the requested hash",
                ));
            }
            let parent = crate::header_rlp::rlp_parent_hash(&rlp)?;
            headers.push(rlp);
            if h == stop || headers.len() >= max.max(1) {
                break;
            }
            h = parent;
        }
        headers.reverse();
        Ok(headers)
    }

    /// The span from `older` to `newer` inclusive, oldest first, at most `max`
    /// headers (3 to 33). Walks parents from `newer` and stops on `older`.
    ///
    /// `Ok(None)` means no payload exists to send, never a truncated one,
    /// because `submitAncestry` requires both ends to be proven anchors. It
    /// covers three cases the caller cannot tell apart: `older` is further
    /// back than `max` headers, `older` is not an ancestor of `newer` at all,
    /// and the two are adjacent with nothing in between.
    ///
    /// An `Err` is usually a transport failure, which the caller retries for
    /// free, but not always: a header whose RLP does not hash back to the hash
    /// it was fetched for, and an encoder that is behind the current fork, come
    /// back the same way and fail identically on every attempt. Such a span is
    /// held for the whole fetch grace under a "will retry" warning and then
    /// given up as unfetchable, which is the right end state but a misleading
    /// log on the way to it.
    pub async fn ancestry_span(
        &self,
        newer: [u8; 32],
        older: [u8; 32],
        max: usize,
    ) -> Result<Option<Vec<Vec<u8>>>, RelayerError> {
        let max = max.clamp(3, 33);
        let mut headers = Vec::new();
        let mut h = newer;
        loop {
            let rlp = self.header_rlp(h).await?;
            let got = crate::header_rlp::keccak256(&rlp);
            if got != h {
                return Err(RelayerError::other(
                    "eth_getBlockByHash RLP does not keccak to the requested hash",
                ));
            }
            let parent = crate::header_rlp::rlp_parent_hash(&rlp)?;
            headers.push(rlp);
            if h == older {
                break;
            }
            if headers.len() >= max {
                return Ok(None);
            }
            h = parent;
        }
        if headers.len() < 3 {
            return Ok(None);
        }
        headers.reverse();
        Ok(Some(headers))
    }
}

#[async_trait]
impl ExecutionSource for EthExecutionRpc {
    async fn ancestry_span(
        &self,
        newer: [u8; 32],
        older: [u8; 32],
        max: usize,
    ) -> Result<Option<Vec<Vec<u8>>>, RelayerError> {
        EthExecutionRpc::ancestry_span(self, newer, older, max).await
    }

    async fn headers_back(
        &self,
        top: [u8; 32],
        stop: [u8; 32],
        max: usize,
    ) -> Result<Vec<Vec<u8>>, RelayerError> {
        EthExecutionRpc::headers_back(self, top, stop, max).await
    }
}

fn hex32_exec(s: &str) -> Result<[u8; 32], RelayerError> {
    let raw = hex::decode(s.trim_start_matches("0x"))
        .map_err(|e| RelayerError::beacon(format!("hex: {e}")))?;
    raw.try_into()
        .map_err(|_| RelayerError::beacon("expected 32-byte hash"))
}

fn parse_exec_link(json: &str) -> Result<ExecLink, RelayerError> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| RelayerError::beacon(format!("block JSON: {e}")))?;
    let body = &v["data"]["message"]["body"];
    let payload = &body["execution_payload"];
    // Gloas beacon blocks carry a payload bid instead of the payload.
    // `block_hash` is the EL block this slot produced; `parent_block_hash`
    // is the EL block it built on. Do not treat `parent_block_hash` as both
    // ends — that made every Gloas slot a self-loop and stopped
    // `ancestry-one` one step past the checkpoint.
    let bid = &body["signed_execution_payload_bid"]["message"];
    let block_hash = hex32_exec(
        payload["block_hash"]
            .as_str()
            .or_else(|| bid["block_hash"].as_str())
            .ok_or_else(|| {
                RelayerError::beacon(
                    "missing execution_payload.block_hash / \
                     signed_execution_payload_bid.message.block_hash",
                )
            })?,
    )?;
    let parent_hash = hex32_exec(
        payload["parent_hash"]
            .as_str()
            .or_else(|| bid["parent_block_hash"].as_str())
            .ok_or_else(|| {
                RelayerError::beacon(
                    "missing execution_payload.parent_hash / \
                     signed_execution_payload_bid.message.parent_block_hash",
                )
            })?,
    )?;
    Ok(ExecLink {
        block_hash,
        parent_hash,
    })
}

/// How long a cached spec is used.
const SPEC_MAX_AGE: Duration = Duration::from_secs(3600);

/// A cached spec is only reusable once Gloas has a real slot. Until then
/// `/eth/v1/config/spec` is fetched on every tick.
fn spec_cache_holds(s: &ChainSpec, age: Duration) -> bool {
    s.gloas_fork_slot != GLOAS_NOT_SCHEDULED && age < SPEC_MAX_AGE
}

/// What `submitUpdate` anchors when this block is the finalized one: the
/// payload's `block_hash` before Gloas, and from Gloas the bid's
/// `parent_block_hash` — the bid's own `block_hash` is not proven yet.
fn parse_anchored_exec_hash(json: &str) -> Result<[u8; 32], RelayerError> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| RelayerError::beacon(format!("block JSON: {e}")))?;
    let body = &v["data"]["message"]["body"];
    hex32_exec(
        body["execution_payload"]["block_hash"]
            .as_str()
            .or_else(|| {
                body["signed_execution_payload_bid"]["message"]["parent_block_hash"].as_str()
            })
            .ok_or_else(|| {
                RelayerError::beacon(
                    "missing execution_payload.block_hash / \
                     signed_execution_payload_bid.message.parent_block_hash",
                )
            })?,
    )
}

/// Test source: pop from a queue of updates.
pub struct InMemoryBeaconSource {
    inner: Mutex<Vec<FinalityUpdate>>,
    periods: Mutex<std::collections::HashMap<u64, String>>,
}

impl InMemoryBeaconSource {
    pub fn new(updates: Vec<FinalityUpdate>) -> Self {
        Self {
            inner: Mutex::new(updates),
            periods: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// What `/updates?start_period=period` answers.
    pub fn set_period_update(&self, period: u64, raw_json: impl Into<String>) {
        self.periods
            .lock()
            .expect("poisoned")
            .insert(period, raw_json.into());
    }

    pub fn push(&self, update: FinalityUpdate) {
        self.inner.lock().expect("poisoned").push(update);
    }
}

#[async_trait]
impl BeaconSource for InMemoryBeaconSource {
    async fn fetch_finality(&self) -> Result<FinalityUpdate, RelayerError> {
        let mut q = self.inner.lock().expect("poisoned");
        if q.is_empty() {
            return Err(RelayerError::beacon("in-memory beacon exhausted"));
        }
        if q.len() == 1 {
            return Ok(q[0].clone());
        }
        Ok(q.remove(0))
    }

    async fn period_update(&self, period: u64) -> Result<PeriodUpdate, RelayerError> {
        let raw_json = self
            .periods
            .lock()
            .expect("poisoned")
            .get(&period)
            .cloned()
            .ok_or_else(|| {
                RelayerError::beacon(format!("in-memory beacon: no update for period {period}"))
            })?;
        // The chain of the queued updates: the HTTP source reads one for
        // every answer.
        let chain = self
            .inner
            .lock()
            .expect("poisoned")
            .last()
            .and_then(|u| u.chain);
        Ok(PeriodUpdate {
            raw_json,
            chain,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `header_rlp` parses the `eth_getBlockByHash` answer as a header: the
    /// block body beside it is never read, whatever shape it has.
    #[test]
    fn a_block_answer_parses_as_its_header() {
        let mut v: Value =
            serde_json::from_str(include_str!("fixtures/sepolia_amsterdam.json")).unwrap();
        v["transactions"] = serde_json::json!([format!("0x{}", "11".repeat(32))]);
        v["uncles"] = serde_json::json!([]);
        v["withdrawals"] = serde_json::json!("a shape no block type knows");
        let header: RpcHeader = serde_json::from_value(v).unwrap();
        let rlp = crate::header_rlp::encode_header_rlp(&header).unwrap();
        assert_eq!(crate::header_rlp::keccak256(&rlp), header.hash.0);
    }

    #[test]
    fn is_retryable_detects_429() {
        assert!(is_retryable_eth_rpc_error(
            &"HTTP error 429 with body: compute units per second"
        ));
        assert!(!is_retryable_eth_rpc_error(&"invalid params"));
    }

    #[test]
    fn parse_exec_link_reads_payload_hashes() {
        let json = r#"{
          "data":{"message":{"body":{"execution_payload":{
            "block_hash":"0x1111111111111111111111111111111111111111111111111111111111111111",
            "parent_hash":"0x2222222222222222222222222222222222222222222222222222222222222222"
          }}}}
        }"#;
        let link = parse_exec_link(json).unwrap();
        assert_eq!(link.block_hash, [0x11; 32]);
        assert_eq!(link.parent_hash, [0x22; 32]);
    }

    #[test]
    fn parse_exec_link_rejects_missing_payload() {
        assert!(parse_exec_link(r#"{"data":{}}"#).is_err());
    }

    #[test]
    fn parse_exec_link_reads_gloas_payload_bid() {
        let json = r#"{
          "data":{"message":{"body":{"signed_execution_payload_bid":{"message":{
            "block_hash":"0x1111111111111111111111111111111111111111111111111111111111111111",
            "parent_block_hash":"0x2222222222222222222222222222222222222222222222222222222222222222"
          }}}}}
        }"#;
        let link = parse_exec_link(json).unwrap();
        assert_eq!(link.block_hash, [0x11; 32]);
        assert_eq!(link.parent_hash, [0x22; 32]);
        assert_eq!(parse_anchored_exec_hash(json).unwrap(), [0x22; 32]);
    }

    #[test]
    fn anchored_exec_hash_before_gloas_is_the_payload_hash() {
        let json = r#"{
          "data":{"message":{"body":{"execution_payload":{
            "block_hash":"0x1111111111111111111111111111111111111111111111111111111111111111",
            "parent_hash":"0x2222222222222222222222222222222222222222222222222222222222222222"
          }}}}
        }"#;
        assert_eq!(parse_anchored_exec_hash(json).unwrap(), [0x11; 32]);
    }

    // Trimmed `GET /eth/v1/config/spec` of Sepolia (2026-09-04): Fulu live,
    // Gloas/Heze unscheduled (FAR_FUTURE_EPOCH).
    const SEPOLIA_SPEC: &str = r#"{"data":{
      "GENESIS_FORK_VERSION":"0x90000069",
      "ALTAIR_FORK_VERSION":"0x90000070","ALTAIR_FORK_EPOCH":"50",
      "BELLATRIX_FORK_VERSION":"0x90000071","BELLATRIX_FORK_EPOCH":"100",
      "CAPELLA_FORK_VERSION":"0x90000072","CAPELLA_FORK_EPOCH":"56832",
      "DENEB_FORK_VERSION":"0x90000073","DENEB_FORK_EPOCH":"132608",
      "ELECTRA_FORK_VERSION":"0x90000074","ELECTRA_FORK_EPOCH":"222464",
      "FULU_FORK_VERSION":"0x90000075","FULU_FORK_EPOCH":"272640",
      "GLOAS_FORK_VERSION":"0x90000076","GLOAS_FORK_EPOCH":"18446744073709551615",
      "HEZE_FORK_VERSION":"0x08000000","HEZE_FORK_EPOCH":"18446744073709551615",
      "SLOTS_PER_EPOCH":"32","SYNC_COMMITTEE_SIZE":"512"
    }}"#;

    #[test]
    fn fork_schedule_drops_unscheduled_and_sorts() {
        let s = parse_fork_schedule(SEPOLIA_SPEC).unwrap();
        assert_eq!(s.len(), 7);
        assert_eq!(s[0], (0, [0x90, 0, 0, 0x69]));
        assert_eq!(s[6], (272640, [0x90, 0, 0, 0x75]));
        assert!(s.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn fork_version_picks_latest_activated() {
        let s = parse_fork_schedule(SEPOLIA_SPEC).unwrap();
        assert_eq!(fork_version_at_epoch(&s, 0), Some([0x90, 0, 0, 0x69]));
        assert_eq!(fork_version_at_epoch(&s, 49), Some([0x90, 0, 0, 0x69]));
        assert_eq!(fork_version_at_epoch(&s, 50), Some([0x90, 0, 0, 0x70]));
        assert_eq!(fork_version_at_epoch(&s, 272639), Some([0x90, 0, 0, 0x74]));
        assert_eq!(fork_version_at_epoch(&s, 272640), Some([0x90, 0, 0, 0x75]));
        assert_eq!(
            fork_version_at_epoch(&s, u64::MAX - 1),
            Some([0x90, 0, 0, 0x75])
        );
    }

    #[test]
    fn an_unscheduled_gloas_slot_or_an_old_spec_is_not_kept() {
        let pending = ChainSpec {
            genesis_validators_root: [0; 32],
            fork_schedule: Vec::new(),
            slots_per_epoch: 32,
            gloas_fork_slot: GLOAS_NOT_SCHEDULED,
        };
        assert!(!spec_cache_holds(&pending, Duration::ZERO));
        let mut scheduled = pending.clone();
        scheduled.gloas_fork_slot = 11_296_768;
        assert!(spec_cache_holds(&scheduled, Duration::ZERO));
        assert!(!spec_cache_holds(&scheduled, SPEC_MAX_AGE));
    }

    #[test]
    fn chain_spec_resolves_params_at_signature_slot() {
        let spec = ChainSpec {
            genesis_validators_root: [0xd8; 32],
            fork_schedule: parse_fork_schedule(SEPOLIA_SPEC).unwrap(),
            slots_per_epoch: parse_slots_per_epoch(SEPOLIA_SPEC),
            gloas_fork_slot: parse_gloas_fork_slot(SEPOLIA_SPEC, 32).unwrap(),
        };
        assert_eq!(spec.slots_per_epoch, 32);
        assert_eq!(spec.gloas_fork_slot, GLOAS_NOT_SCHEDULED);
        // Sepolia slot 11_065_463 → epoch 345_795 → Fulu.
        let p = spec.params_signed_at(11_065_463).unwrap();
        assert_eq!(p.fork_version_hex(), "0x90000075");
        assert_eq!(p.genesis_validators_root, [0xd8; 32]);
        // Signed in the first Fulu slot: the domain is still Electra's.
        let p = spec.params_signed_at(272_640 * 32).unwrap();
        assert_eq!(p.fork_version_hex(), "0x90000074");
        let fulu = 272_640 * 32;
        let p = spec.params_signed_at(fulu + 1).unwrap();
        assert_eq!(p.fork_version_hex(), "0x90000075");
        for (attested, signed, crosses) in [
            (fulu - 1, fulu, false),
            (fulu - 1, fulu + 1, true),
            (fulu, fulu + 1, false),
        ] {
            assert_eq!(
                spec.crosses_fork(attested, signed).unwrap(),
                crosses,
                "{attested}"
            );
        }
    }

    /// Sepolia after Gloas was scheduled for epoch 353_024.
    #[test]
    fn gloas_fork_slot_and_version_after_scheduling() {
        let spec_json = SEPOLIA_SPEC.replace(
            r#""GLOAS_FORK_EPOCH":"18446744073709551615""#,
            r#""GLOAS_FORK_EPOCH":"353024""#,
        );
        let spec = ChainSpec {
            genesis_validators_root: [0xd8; 32],
            fork_schedule: parse_fork_schedule(&spec_json).unwrap(),
            slots_per_epoch: 32,
            gloas_fork_slot: parse_gloas_fork_slot(&spec_json, 32).unwrap(),
        };
        assert_eq!(spec.gloas_fork_slot, 353_024 * 32);
        let p = spec.params_signed_at(11_335_777).unwrap();
        assert_eq!(p.fork_version_hex(), "0x90000076");
        assert_eq!(p.gloas_fork_slot, 11_296_768);
        let p = spec.params_signed_at(353_024 * 32).unwrap();
        assert_eq!(p.fork_version_hex(), "0x90000075");
        assert!(parse_gloas_fork_slot(r#"{"data":{"GLOAS_FORK_EPOCH":"x"}}"#, 32).is_err());
        assert_eq!(
            parse_gloas_fork_slot(r#"{"data":{}}"#, 32).unwrap(),
            GLOAS_NOT_SCHEDULED
        );
    }

    #[test]
    fn fork_schedule_rejects_spec_without_versions() {
        assert!(parse_fork_schedule(r#"{"data":{"SLOTS_PER_EPOCH":"32"}}"#).is_err());
        assert!(parse_fork_schedule(r#"{"data":{"X_FORK_VERSION":"0x0102"}}"#).is_err());
    }

    #[test]
    fn genesis_root_parses() {
        let j = r#"{"data":{"genesis_validators_root":"0xd8ea171f3c94aea21ebc42a1ed61052acf3f9209c00e4efbaaddac09ed9b8078","genesis_time":"1655733600"}}"#;
        let g = parse_genesis_validators_root(j).unwrap();
        assert_eq!(g[0], 0xd8);
        assert_eq!(g[31], 0x78);
        assert!(parse_genesis_validators_root(r#"{"data":{}}"#).is_err());
    }
}
