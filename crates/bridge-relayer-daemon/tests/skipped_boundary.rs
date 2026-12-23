//! A sender other than the operator lands the next bundle boundary before the
//! operator has landed the current one, on a bridge with stride 16 384.
//!
//! The contract is at `T0`, the operator is proving `T = T0 + 16384`, and the
//! chain is already past `T1 = T + 16384`. The other sender submits `T1`
//! anchored at `R2(T0)`; the contract accepts it and never stores `R2(T)`.
//! The tests pin what the relayer does next: running, restarted, and looking
//! for the anchor of a withdrawal that `R2(T)` covers.
//!
//! Real code under test: `Relayer::tick`, `startup_decide`,
//! `find_next_bundle_boundary`, `BridgeState::{append_bundle, from_contract}`,
//! `build_real_chain`, and the anchor-layer resolution of `enrich_witness`.
//!
//! Replaced:
//! * the contract: `MockBridgeClient` at stride 16 384, plus the binding of the
//!   attestation proof to `storedLastSeenBlockSeqNo`;
//! * proofs: a Circuit 2 proof is valid iff the chain folds to the block's top
//!   root; an attestation proof carries the `last_seen` it was made for;
//! * the live driver, which needs proving keys: `DriverSource` restates
//!   `LiveBlockSource::fetch` and `do_ack_bundle`, and the driver's target pick
//!   and `ack_bundle`;
//! * the network: `Chain` has real layer-2 trees over made-up layer-1 roots,
//!   served by a GraphQL stand-in on 127.0.0.1.
//!
//! Left out: BK set rotations, the state files, and the daemon's guards around
//! the driver.

use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

use alloy::primitives::{Bytes, U256};
use async_trait::async_trait;
use bridge_event_witness::{
    enrich_witness,
    schema::{BlockContext, CellRecord, PrivateWitness, WithdrawalInitiated, SCHEMA_VERSION},
    AnchorLayerMode,
};
use bridge_gql_fetcher::gql_client::{create_client, GqlClient, DEFAULT_THREAD_ID_HEX};
use bridge_prover_lib::{
    bridge_state::{BridgeState, EthBridgeContractState, HistoryWindow},
    chain_proof_builder::build_tree_and_proof,
    live_driver::thinning::find_next_bundle_boundary,
    poseidon_dense::PoseidonHasher,
    real_chain_builder::{build_real_chain, l1_anchor_boundaries, l2_anchor_boundaries},
    BUNDLE_STRIDE_L2, THINNING_FACTOR_P,
};
use bridge_relayer_daemon::{
    bridge::VerifierDecision, startup_decide, AnBlockData, BkSetUpdateData,
    BkSetUpdateSubmitOutcome, BlockSource, BridgeClient, BridgeOnChainState, DecideInputs,
    EmptyBkUpdateSource, FinalizationType, MockBridgeClient, Relayer, RelayerConfig, RelayerError,
    StartupDecision, SubmitOutcome, TickOutcome,
};
use serde_json::{json, Value};
use tokio::sync::Mutex;

#[path = "../src/test_endpoint.rs"]
mod test_endpoint;

const W: u64 = 128;
const W2: u64 = BUNDLE_STRIDE_L2;

const T0: u64 = 2 * W2; // last boundary on the contract
const T: u64 = 3 * W2; // the boundary the operator is proving
const T1: u64 = 4 * W2; // the other sender's boundary
const T2: u64 = 5 * W2; // the operator's next boundary
const BK: u64 = 0xBE5E7;
const GENESIS: u64 = 0x5EED;

/// A Merkle opening: the siblings bottom-up and the position of the leaf.
type Link = (Vec<[u8; 32]>, usize);

// ───────────────────────── chain ─────────────────────────

/// The layer roots of a chain up to `T2`. Below the first W³ boundary a block
/// carries at most two layers.
struct Chain {
    /// Per boundary `W², 2·W², …`: the layer-2 root and its opening at leaf 1,
    /// where the layer-2 root of the previous boundary sits.
    l2: Vec<([u8; 32], Vec<[u8; 32]>)>,
}

impl Chain {
    fn get() -> Arc<Chain> {
        // Shared by the tests: a layer-2 tree takes most of a second to build.
        static CHAIN: OnceLock<Arc<Chain>> = OnceLock::new();
        CHAIN
            .get_or_init(|| {
                let mut chain = Chain {
                    l2: vec![],
                };
                for t in (W2..=T2).step_by(W2 as usize) {
                    let tree = build_tree_and_proof(&chain.l2_leaves(t), 1);
                    chain.l2.push(tree);
                }
                Arc::new(chain)
            })
            .clone()
    }

    fn l2(&self, t: u64) -> &([u8; 32], Vec<[u8; 32]>) {
        &self.l2[(t / W2) as usize - 1]
    }

    fn root(&self, layer: u8, t: u64) -> [u8; 32] {
        match layer {
            1 => U256::from(t).to_le_bytes(),
            2 => self.l2(t).0,
            _ => panic!("no layer {layer} below W³"),
        }
    }

    /// The step along layer 2 from `R2(t - W²)` to `R2(t)`.
    fn step_to(&self, t: u64) -> Link {
        (self.l2(t).1.clone(), 1)
    }

    /// The layer-2 tree at `t`: the layer-3 root before `t` (none yet), the
    /// layer-2 root at `t - W²`, the 128 layer-1 roots up to `t`, zero padding.
    fn l2_leaves(&self, t: u64) -> Vec<[u8; 32]> {
        let mut leaves = vec![[0u8; 32]; 2];
        if t > W2 {
            leaves[1] = self.root(2, t - W2);
        }
        leaves.extend((0..W).map(|i| self.root(1, t - (W - 1 - i) * W)));
        leaves.resize(256, [0u8; 32]);
        leaves
    }

    /// The `history_proofs` of the block at `h`: a root per layer.
    fn history_proofs(&self, h: u64) -> BTreeMap<u8, [u8; 32]> {
        let layers = if h.is_multiple_of(W2) {
            2
        } else if h.is_multiple_of(W) {
            1
        } else {
            0
        };
        (1..=layers).map(|l| (l, self.root(l, h))).collect()
    }
}

/// The root a chain of links leads to from `start`.
fn fold_links(start: [u8; 32], links: &[Link]) -> [u8; 32] {
    let hasher = PoseidonHasher::new();
    let mut node = start;
    for (siblings, position) in links {
        for (level, sibling) in siblings.iter().enumerate() {
            let pair = match (position >> level) & 1 {
                0 => [node, *sibling],
                _ => [*sibling, node],
            };
            node = hasher.digest(&pair.concat());
        }
    }
    node
}

/// Serves `blockByHeight` for the blocks of `chain` on 127.0.0.1.
async fn spawn_gql(chain: Arc<Chain>) -> GqlClient {
    let respond = move |request: &Value| {
        let query = request["query"].as_str().expect("a GraphQL query");
        let (_, height) = query.split_once("height: ").expect("a blockByHeight query");
        let height = height.split(')').next().unwrap().parse().unwrap();
        let hash = format!("{height:064x}");
        let history_proofs: Vec<_> = chain
            .history_proofs(height)
            .iter()
            .map(|(layer, root)| json!({ "layer": layer, "root_hash": hex::encode(root) }))
            .collect();
        let block = json!({
            "id": hash,
            "block_id": hash,
            "thread_id": DEFAULT_THREAD_ID_HEX,
            "height": height,
            "envelope_hash": hash,
            "tracked_ext_out_messages_root": hash,
            "tracked_ext_out_message_hashes": [],
            "history_proofs": history_proofs,
            "block_merkle_tree_leaves": null,
        });
        Some((
            200,
            json!({ "data": { "blockchain": { "blockByHeight": block } } }),
        ))
    };
    let (url, _) = test_endpoint::endpoint(Arc::new(respond)).await;
    create_client(url.as_str()).unwrap()
}

fn u(x: [u8; 32]) -> U256 {
    U256::from_le_bytes(x)
}

/// verifyBlock arguments. `c2_ok` stands for the Circuit 2 proof,
/// `proven_last_seen` for the `last_seen` the attestation proof was built for.
fn block(hc: &Chain, seq: u64, prev: U256, c2_ok: bool, proven_last_seen: u64) -> AnBlockData {
    let proofs = hc.history_proofs(seq);
    let mut layer_hashes = [U256::ZERO; 10];
    for (l, r) in &proofs {
        layer_hashes[*l as usize - 1] = u(*r);
    }
    AnBlockData {
        fin_type: FinalizationType::Primary,
        block_id: U256::from(seq + 0xB10C),
        bk_set_commitment: U256::from(BK),
        block_seq_no: seq,
        num_layers: proofs.len() as u8,
        layer_hashes,
        prev_max_level_layer_hash: prev,
        attestation_proof: Bytes::from(proven_last_seen.to_le_bytes().to_vec()),
        layer_hashes_proof: Bytes::from(vec![c2_ok as u8]),
    }
}

/// The operator's bundle at `seq`, one stride after the one before it.
fn next_bundle(hc: &Chain, seq: u64) -> AnBlockData {
    let last_seen = seq - W2;
    let prev = match last_seen {
        0 => U256::from(GENESIS),
        _ => u(hc.root(2, last_seen)),
    };
    block(hc, seq, prev, true, last_seen)
}

/// Another sender's `verifyBlock(T1)`: anchored at `expectedPrevAnchor(2) =
/// R2(T0)`, attestation proven against `last_seen = T0`, Circuit 2 chain
/// `R2(T0) -> R2(T) -> R2(T1)` along layer 2.
fn other_sender_t1(hc: &Chain) -> AnBlockData {
    let reached = fold_links(hc.root(2, T0), &[hc.step_to(T), hc.step_to(T1)]);
    assert_eq!(reached, hc.root(2, T1));
    block(hc, T1, u(hc.root(2, T0)), true, T0)
}

// ───────────────────────── contract ─────────────────────────

/// `MockBridgeClient` plus the attestation proof's binding to the contract's
/// `storedLastSeenBlockSeqNo`, checked after the anchor as the contract does.
struct AttestingBridge {
    inner: MockBridgeClient,
}

impl AttestingBridge {
    fn new() -> Self {
        let verifier: VerifierDecision =
            Arc::new(|b: &AnBlockData| b.layer_hashes_proof.as_ref() == [1u8]);
        AttestingBridge {
            inner: MockBridgeClient::with_genesis_stride(
                U256::from(BK),
                U256::from(GENESIS),
                BUNDLE_STRIDE_L2,
                verifier,
            ),
        }
    }

    async fn accept(&self, b: &AnBlockData) {
        let out = self.submit_block(b).await.unwrap();
        assert!(matches!(out, SubmitOutcome::Verified { .. }), "{out:?}");
    }

    /// The contract state as `read_full_state` reads it: four scalars and the
    /// windows the accepted blocks appended to (the contract stores no
    /// heights).
    fn full_state(&self) -> EthBridgeContractState {
        let mut windows: [HistoryWindow; 10] =
            std::array::from_fn(|_| HistoryWindow::new(W as usize));
        let mut last_seen = 0;
        for b in self.inner.accepted_log() {
            for (window, root) in windows
                .iter_mut()
                .zip(&b.layer_hashes[..b.num_layers as usize])
            {
                window.append(root.to_le_bytes(), b.block_seq_no);
            }
            last_seen = b.block_seq_no;
        }
        for w in windows.iter_mut() {
            w.heights.fill(0);
        }
        EthBridgeContractState {
            last_seen_block_seq_no: last_seen,
            bk_set_commitment: U256::from(BK).to_le_bytes(),
            last_bk_set_update_seq_no: 0,
            prev_bk_set_commitment: [0u8; 32],
            next_bundle_bk_set_commitment: Some(U256::from(BK).to_le_bytes()),
            genesis_prev_max_level_layer_hash: U256::from(GENESIS).to_le_bytes(),
            layer_windows: windows,
        }
    }
}

#[async_trait]
impl BridgeClient for AttestingBridge {
    async fn read_state(&self) -> Result<BridgeOnChainState, RelayerError> {
        self.inner.read_state().await
    }
    async fn submit_block(&self, b: &AnBlockData) -> Result<SubmitOutcome, RelayerError> {
        let s = self.inner.read_state().await?;
        let anchor = self.inner.expected_prev_anchor(b.num_layers).await?;
        if b.block_seq_no > s.last_seen_block_seq_no && b.prev_max_level_layer_hash == anchor {
            let proven = u64::from_le_bytes(b.attestation_proof[..8].try_into().unwrap());
            if proven != s.last_seen_block_seq_no {
                return Ok(SubmitOutcome::Reverted {
                    reason: format!(
                        "AttestationProofRejected (proven for last_seen {proven}, stored {})",
                        s.last_seen_block_seq_no
                    ),
                });
            }
        }
        self.inner.submit_block(b).await
    }
    async fn submit_bk_set_update(
        &self,
        upd: &BkSetUpdateData,
    ) -> Result<BkSetUpdateSubmitOutcome, RelayerError> {
        self.inner.submit_bk_set_update(upd).await
    }
    async fn expected_prev_anchor(&self, n: u8) -> Result<U256, RelayerError> {
        self.inner.expected_prev_anchor(n).await
    }
    async fn expected_bk_set(&self, seq: u64) -> Result<U256, RelayerError> {
        self.inner.expected_bk_set(seq).await
    }
}

// ───────────────────────── driver ─────────────────────────

/// `LiveBlockSource` over a driver whose proving is replaced by the real chain
/// builder plus the Circuit 2 relation.
struct DriverSource {
    hc: Arc<Chain>,
    gql: GqlClient,
    driver: Mutex<Driver>,
}

struct Driver {
    /// `LiveProverDriver.state`.
    state: BridgeState,
    /// `LiveBlockSource.pending_bundle`.
    pending: Option<AnBlockData>,
    /// Chain head the driver sees.
    head: u64,
    /// Another sender's verifyBlock that lands while the driver proves.
    race: Option<(Arc<AttestingBridge>, AnBlockData)>,
    /// Boundaries the driver proved, in order.
    proved: Vec<u64>,
}

impl Driver {
    /// `LiveProverDriver::ack_bundle`: a no-op at or below the cursor.
    fn ack(&mut self, hc: &Chain, n: u64) {
        if n > self.state.stored_last_seen_block_seq_no {
            append(&mut self.state, hc, n);
        }
    }
}

impl DriverSource {
    async fn new(hc: &Arc<Chain>, state: BridgeState, head: u64) -> Arc<Self> {
        Arc::new(DriverSource {
            hc: hc.clone(),
            gql: spawn_gql(hc.clone()).await,
            driver: Mutex::new(Driver {
                state,
                pending: None,
                head,
                race: None,
                proved: vec![],
            }),
        })
    }

    async fn prove(&self, state: &BridgeState, n: u64) -> Result<AnBlockData, RelayerError> {
        let proofs = self.hc.history_proofs(n);
        let r = build_real_chain(&self.gql, state, &proofs, n, W)
            .await
            .map_err(|e| RelayerError::other(format!("build_real_chain: {e:#}")))?;
        let links: Vec<Link> = r
            .chain_links
            .into_iter()
            .take(r.num_steps as usize)
            .map(|l| (l.siblings, l.position))
            .collect();
        let c2_ok = fold_links(r.prev_hash, &links) == proofs[&(proofs.len() as u8)];
        let last_seen = state.stored_last_seen_block_seq_no;
        Ok(block(&self.hc, n, u(r.prev_hash), c2_ok, last_seen))
    }
}

#[async_trait]
impl BlockSource for DriverSource {
    async fn fetch(&self, target: u64) -> Result<Option<AnBlockData>, RelayerError> {
        let mut driver = self.driver.lock().await;
        if let Some(p) = &driver.pending {
            if p.block_seq_no >= target {
                return Ok(Some(p.clone()));
            }
            driver.pending = None;
        }
        let last = driver.state.stored_last_seen_block_seq_no;
        let Some(n) = find_next_bundle_boundary(last, driver.head, BUNDLE_STRIDE_L2) else {
            return Ok(None);
        };
        let b = self.prove(&driver.state, n).await?;
        driver.proved.push(n);
        if let Some((bridge, other)) = driver.race.take() {
            bridge.accept(&other).await;
        }
        if n < target {
            driver.ack(&self.hc, n);
            return Ok(None);
        }
        driver.pending = Some(b.clone());
        Ok(Some(b))
    }

    async fn ack_last_bundle(&self, seq_no: u64) -> Result<(), RelayerError> {
        let mut driver = self.driver.lock().await;
        let b = driver
            .pending
            .take()
            .ok_or_else(|| RelayerError::other("no pending bundle to ack"))?;
        assert_eq!(b.block_seq_no, seq_no);
        driver.ack(&self.hc, seq_no);
        Ok(())
    }

    async fn driver_snapshot(&self) -> Option<BridgeState> {
        Some(self.driver.lock().await.state.clone())
    }
}

// ───────────────────────── helpers ─────────────────────────

/// Appends the bundle at `n` to a local state, as an ack does.
fn append(state: &mut BridgeState, hc: &Chain, n: u64) {
    let layers: Vec<_> = hc
        .history_proofs(n)
        .into_iter()
        .map(|(layer, root)| (root, layer))
        .collect();
    state.append_bundle(&layers, n, n).unwrap();
}

/// The contract after `T0 - W²` and `T0`, and the driver state that acked both.
async fn deployed_and_at_t0(hc: &Chain) -> (Arc<AttestingBridge>, BridgeState) {
    let bridge = Arc::new(AttestingBridge::new());
    let mut local = BridgeState::new(W as usize);
    local
        .initialize_bk_set_commitment(U256::from(BK).to_le_bytes())
        .unwrap();
    local.anchor_level = 2;
    for seq in [T0 - W2, T0] {
        bridge.accept(&next_bundle(hc, seq)).await;
        append(&mut local, hc, seq);
    }
    (bridge, local)
}

fn relayer_on(
    source: Arc<DriverSource>,
    bridge: Arc<AttestingBridge>,
    remembered: BridgeOnChainState,
    dir: &tempfile::TempDir,
) -> Relayer<DriverSource, EmptyBkUpdateSource, AttestingBridge> {
    let mut relayer = Relayer::new(
        RelayerConfig::new(dir.path().join("state.json"), BUNDLE_STRIDE_L2),
        source,
        Arc::new(EmptyBkUpdateSource),
        bridge,
    )
    .unwrap();
    relayer.state_mut().last_observed_on_chain = Some(remembered);
    relayer
}

fn decide(local: &BridgeState, chain: &EthBridgeContractState) -> StartupDecision {
    startup_decide(DecideInputs {
        local,
        chain,
        bootstrap_seqno: None,
        window_size: W as usize,
        anchor_level: 2,
    })
}

/// Why startup stops on `local`.
#[track_caller]
fn stop_reason(local: &BridgeState, chain: &EthBridgeContractState) -> String {
    match decide(local, chain) {
        StartupDecision::Stop {
            reason,
        } => reason,
        d => panic!("expected Stop, got {d:?}"),
    }
}

/// The state startup rebuilds from the contract in place of `local`.
#[track_caller]
fn resurrected(local: &BridgeState, chain: &EthBridgeContractState) -> BridgeState {
    match decide(local, chain) {
        StartupDecision::Resurrect {
            fresh_state,
        } => *fresh_state,
        d => panic!("expected Resurrect, got {d:?}"),
    }
}

// ───────────────────────── tests ─────────────────────────

/// The daemon keeps running through the skip. Its bundle `T` is refused, the
/// driver proves `T` again, then `T1`, takes both as already on the contract,
/// and its next bundle `T2` is anchored at `R2(T1)`, which is what the
/// contract holds: the contract accepts it. A restart after that stops,
/// because the local windows still hold the roots of `T`.
#[tokio::test(flavor = "multi_thread")]
async fn running_daemon_resumes_after_a_skipped_boundary() {
    let hc = Chain::get();
    let (bridge, local) = deployed_and_at_t0(&hc).await;
    let source = DriverSource::new(&hc, local, T1).await;
    source.driver.lock().await.race = Some((bridge.clone(), other_sender_t1(&hc)));
    let dir = tempfile::tempdir().unwrap();
    let remembered = bridge.read_state().await.unwrap();
    let mut relayer = relayer_on(source.clone(), bridge.clone(), remembered, &dir);

    // 1: the driver proves T; the other sender's T1 lands meanwhile; the
    // pre-submit check refuses T without sending it.
    let o = relayer.tick().await.unwrap();
    assert!(
        matches!(&o, TickOutcome::BridgeReverted { reason, .. } if reason.contains("expectedPrevAnchor(2)")),
        "{o:?}"
    );
    assert_eq!(
        bridge.read_state().await.unwrap().last_seen_block_seq_no,
        T1
    );
    assert_eq!(
        bridge.expected_prev_anchor(2).await.unwrap(),
        u(hc.root(2, T1))
    );

    // 2 and 3: Check B passes (two bundles); the pending T is stale, the
    // driver proves T, then T1, and acks each as already on the contract.
    for i in 2..=3 {
        let o = relayer.tick().await.unwrap();
        assert!(
            matches!(o, TickOutcome::NotYetAvailable { target_seq_no } if target_seq_no == T1 + 1),
            "tick {i}: {o:?}"
        );
    }
    let local = source.driver_snapshot().await.unwrap();
    assert_eq!(local.stored_last_seen_block_seq_no, T1);
    assert_eq!(local.prev_max_level_layer_hash_for(2), hc.root(2, T1));

    // 4: T2 does not exist yet.
    let o = relayer.tick().await.unwrap();
    assert!(matches!(o, TickOutcome::NotYetAvailable { .. }), "{o:?}");

    // 5: T2 is produced; the driver proves it from R2(T1) against last_seen T1.
    source.driver.lock().await.head = T2;
    let o = relayer.tick().await.unwrap();
    assert!(
        matches!(o, TickOutcome::Verified { seq_no, .. } if seq_no == T2),
        "{o:?}"
    );
    assert_eq!(
        bridge.inner.accepted_count(),
        4,
        "T0-W², T0, the other sender's T1, T2"
    );
    assert_eq!(source.driver.lock().await.proved, [T, T, T1, T2]);
    assert_eq!(relayer.state().attempts_since_progress, 0);

    // Restart on the same state: the cursors match, the windows do not.
    let chain_now = bridge.full_state();
    let local_now = source.driver_snapshot().await.unwrap();
    for layer in [1, 2] {
        let root = hc.root(layer, T);
        assert!(local_now.window(layer).contains_hash(&root));
        assert!(!chain_now.layer_windows[layer as usize - 1].contains_hash(&root));
    }
    let reason = stop_reason(&local_now, &chain_now);
    assert!(reason.contains("per-layer windows diverge"), "{reason}");
    let fresh = resurrected(&BridgeState::new(W as usize), &chain_now);
    assert_eq!(fresh.stored_last_seen_block_seq_no, T2);
}

/// The daemon was down during the skip. On a restart it resurrects from the
/// contract when its cursor is behind, and proves `T2` on the first tick. If it
/// had already taken `T` and `T1` locally, the cursors match, startup stops,
/// and the same restart without the local state resumes.
#[tokio::test(flavor = "multi_thread")]
async fn restart_after_a_skipped_boundary() {
    let hc = Chain::get();
    let (bridge, local_t0) = deployed_and_at_t0(&hc).await;
    let remembered = bridge.read_state().await.unwrap();
    // Control: before the skip the same local state resumes.
    let before = decide(&local_t0, &bridge.full_state());
    assert!(matches!(before, StartupDecision::WarmResume), "{before:?}");
    // The attestation has to be proven against the bridge's cursor, T0.
    let t1 = other_sender_t1(&hc);
    let mut stale = t1.clone();
    stale.attestation_proof = Bytes::from((T0 - W2).to_le_bytes().to_vec());
    let out = bridge.submit_block(&stale).await.unwrap();
    assert!(
        matches!(&out, SubmitOutcome::Reverted { reason } if reason.contains("AttestationProofRejected")),
        "{out:?}"
    );
    bridge.accept(&t1).await;
    let chain_t1 = bridge.full_state();

    let mut local_t = local_t0.clone();
    append(&mut local_t, &hc, T);
    let mut local_t1 = local_t.clone();
    append(&mut local_t1, &hc, T1);

    for behind in [&local_t0, &local_t] {
        let fresh = resurrected(behind, &chain_t1);
        assert_eq!(fresh.stored_last_seen_block_seq_no, T1);
    }
    let reason = stop_reason(&local_t1, &chain_t1);
    assert!(reason.contains("per-layer windows diverge"), "{reason}");
    // The state moved aside: the same restart resurrects.
    let fresh = resurrected(&BridgeState::new(W as usize), &chain_t1);
    assert_eq!(fresh.prev_max_level_layer_hash_for(2), hc.root(2, T1));

    // The daemon still remembers the contract at T0: its first tick checks the
    // jump of two bundles against that snapshot.
    let source = DriverSource::new(&hc, fresh, T2).await;
    let dir = tempfile::tempdir().unwrap();
    let mut relayer = relayer_on(source.clone(), bridge.clone(), remembered, &dir);
    let o = relayer.tick().await.unwrap();
    assert!(
        matches!(o, TickOutcome::Verified { seq_no, .. } if seq_no == T2),
        "{o:?}"
    );
    assert_eq!(source.driver.lock().await.proved, [T2]);
}

fn partial_witness(event_seq: u64) -> PrivateWitness {
    let zero = "00".repeat(32);
    PrivateWitness {
        schema_version: SCHEMA_VERSION,
        event_message_hash_hex: zero.clone(),
        block_id_hex: zero.clone(),
        block_seq_no: event_seq,
        event: WithdrawalInitiated {
            dst_chain_id_hex: zero.clone(),
            amount_hex: "00".repeat(16),
            token_id: 0,
            dst_bridge_hex: "00".repeat(20),
            recipient_hex: "00".repeat(20),
            sender_hex: String::new(),
        },
        entries: std::array::from_fn(|_| CellRecord {
            repr_hash_hex: zero.clone(),
            refs_count: 0,
            childs_repr_hashes_offset: None,
            cell_repr_data_hex: String::new(),
        }),
        block_context: BlockContext {
            account_dapp_id_hex: zero.clone(),
            account_id_hex: zero.clone(),
            envelope_hash_hex: zero.clone(),
        },
        events_tree_proof: None,
        block_tree_proof: None,
        anchor: None,
    }
}

/// How far `enrich_witness` gets for a burn at `event_seq` against `mirror`.
/// The stand-in serves no events, so a resolved anchor shows as a failure in
/// the events-tree step that comes right after it.
async fn anchor_for(gql: &GqlClient, mirror: &BridgeState, event_seq: u64) -> String {
    let err = enrich_witness(
        gql,
        mirror,
        partial_witness(event_seq),
        AnchorLayerMode::Auto,
        false,
    )
    .await
    .expect_err("the stand-in serves no events");
    format!("{err:#}")
}

/// Withdrawals: the witness builder finds no anchor for a burn that `R2(T)`
/// covers. It looks for the burn's own L1 and L2 anchors and stops at the
/// highest active layer; an L3 anchor needs a verified L3 boundary. The bridge
/// does hold a root the burn leads to, `R2(T1)`: the L2 tree at `T1` has
/// `R2(T)` at leaf 1. The builder only climbs layers and does not take that
/// step. A burn under `R2(T1)` resolves to L2 as usual, and so does the same
/// burn when the operator got `T` in.
#[tokio::test(flavor = "multi_thread")]
async fn witness_builder_finds_no_anchor_under_the_skipped_root() {
    let hc = Chain::get();
    let gql = spawn_gql(hc.clone()).await;

    let (skipped, _) = deployed_and_at_t0(&hc).await;
    skipped.accept(&other_sender_t1(&hc)).await;
    let skipped = BridgeState::from_contract(skipped.full_state(), W as usize, 2).unwrap();

    let (honest, _) = deployed_and_at_t0(&hc).await;
    for seq in [T, T1] {
        honest.accept(&next_bundle(&hc, seq)).await;
    }
    let honest = BridgeState::from_contract(honest.full_state(), W as usize, 2).unwrap();

    let under_t = T - 5000;
    let under_t1 = T1 - 5000;

    let r = anchor_for(&gql, &skipped, under_t).await;
    assert!(r.contains("resolving anchor layer"), "{r}");
    assert!(r.contains(&format!("L2: T_2={T}")), "{r}");
    // `daemon-withdraw-live` parks a claim on this text, on its retry with
    // `AnchorLayerMode::Auto`, when no boundary of L2..=the highest active
    // layer that covers the burn is still ahead of the bridge
    // (`withdraw_claimer.rs`, `witness_failure`). That holds here: two active
    // layers, and `T` is behind. With L3 active it would retry until the
    // burn's L3 boundary.
    assert!(r.contains("Event is older than"), "{r}");
    assert!(T <= skipped.stored_last_seen_block_seq_no && skipped.num_active_layers() == 2);

    // The path the builder does not try: the burn's L1 root, up to R2(T), then
    // along layer 2 to R2(T1).
    let (l1_boundary, l2_boundary, position) = l2_anchor_boundaries(under_t, W);
    assert_eq!(l2_boundary, T);
    let (_, siblings) = build_tree_and_proof(&hc.l2_leaves(T), position);
    let up = (siblings, position);
    let reached = fold_links(hc.root(1, l1_boundary), &[up, hc.step_to(T1)]);
    assert_eq!(reached, hc.root(2, T1));
    assert!(skipped.window(2).contains_hash(&reached));

    for (mirror, seq) in [(&skipped, under_t1), (&honest, under_t)] {
        // Not L1: the root of the burn's L1 anchor is not on the bridge.
        let (_, l1_anchor, _) = l1_anchor_boundaries(seq, W, THINNING_FACTOR_P);
        assert!(!mirror.window(1).contains_hash(&hc.root(1, l1_anchor)));
        let r = anchor_for(&gql, mirror, seq).await;
        assert!(!r.contains("resolving anchor layer"), "{r}");
        assert!(r.contains("events_tree_proof"), "{r}");
    }
}
