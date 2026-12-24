//! A sender other than the operator lands the next bundle boundary before the
//! operator has landed the current one, on a bridge with stride 16 384.
//!
//! The contract is at `T0`, the operator is proving `T = T0 + 16384`, and the
//! chain is already past `T1 = T + 16384`. The other sender submits `T1`
//! anchored at `R2(T0)`; the contract accepts it and never stores `R2(T)`.
//! The tests pin what the relayer does next: running, restarted, and looking
//! for the anchor of a withdrawal that `R2(T)` covers. The last test skips a
//! layer-3 boundary, whose root the next layer-3 bundle, 128 bundles later,
//! has to pass through.
//!
//! Real code under test: `Relayer::tick`, `startup_decide`,
//! `find_next_bundle_boundary`, `BridgeState::{append_bundle, from_contract,
//! adopt_contract_windows}`, `build_real_chain`, `enrich_witness`, and
//! Circuits 2 and 4 under `MockProver` on the chains over a skipped boundary.
//!
//! Replaced:
//! * the contract: `MockBridgeClient` at stride 16 384, plus the binding of the
//!   attestation proof to `storedLastSeenBlockSeqNo`;
//! * the proofs `Relayer::tick` submits: a chain that does not fold to the
//!   block's top root gets none; an attestation proof carries the `last_seen`
//!   it was made for;
//! * the live driver, which needs proving keys: `DriverSource` restates
//!   `LiveBlockSource::{fetch, adopt_contract_windows}` and `do_ack_bundle`,
//!   and the driver's target pick and `ack_bundle`;
//! * the network: `Chain` has real trees of one layer over made-up roots of the
//!   layers below, and a real layer-1 tree over the burn's block, served by a
//!   GraphQL stand-in on 127.0.0.1.
//!
//! Left out: BK set rotations, the state files, and the daemon's guards around
//! the driver.

use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

use alloy::primitives::{Bytes, U256};
use async_trait::async_trait;
use bridge_event_prover_lib::{build_proof_inputs, default_event_circuit_params};
use bridge_event_witness::{
    enrich_witness, export_from_event_boc_base64, schema::PrivateWitness, AnchorLayerMode,
    BlockContextInput,
};
use bridge_gql_fetcher::gql_client::{create_client, GqlClient, DEFAULT_THREAD_ID_HEX};
use bridge_prover_lib::{
    block_id_tree::{build_layer_hashes_preimage, BlockIdMerkleTree},
    bridge_state::{BridgeState, EthBridgeContractState},
    chain_proof_builder::build_tree_and_proof,
    live_driver::thinning::find_next_bundle_boundary,
    poseidon_dense::{compute_block_leaf_hash, compute_ext_message_leaf_hash, PoseidonHasher},
    real_chain_builder::{build_real_chain, RealChainResult},
    BUNDLE_STRIDE_L2,
};
use bridge_relayer_daemon::{
    startup_decide, AnBlockData, BkSetUpdateData, BkSetUpdateSubmitOutcome, BlockSource,
    BridgeClient, BridgeOnChainState, DecideInputs, EmptyBkUpdateSource, FinalizationType,
    MockBridgeClient, Relayer, RelayerConfig, RelayerError, StartupDecision, SubmitOutcome,
    TickOutcome,
};
use gosh_dense_balanced_tree::bytes_to_fr;
use halo2_base::halo2_proofs::{dev::MockProver, halo2curves::bn256::Fr};
use historical_layer_hashes_movement_checker_circuit::circuit::LayerHashesMovementCheckerCircuit;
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
const W3: u64 = W2 * W; // layer-3 boundaries come every 128 bundles
const BURN: u64 = T - 5000; // the block of a withdrawal
const BURN_L1: u64 = (BURN / W + 1) * W; // the first layer-1 root that covers it
const BK: u64 = 0xBE5E7;
const GENESIS: u64 = 0x5EED;

const BURN_DAPP: [u8; 32] = [0x22; 32];
const BURN_ACCOUNT: [u8; 32] = [0x33; 32];

/// A Merkle opening: the siblings bottom-up and the position of the leaf.
type Link = (Vec<[u8; 32]>, usize);

// ───────────────────────── chain ─────────────────────────

/// The layer roots of a chain. `layer` has real trees; the roots of the layers
/// below it are made up.
struct Chain {
    layer: u8,
    /// Per boundary of `layer`: its root and the opening of leaf 1, where the
    /// root of the boundary before it sits.
    trees: Vec<([u8; 32], Vec<[u8; 32]>)>,
    /// The layer-1 root at `BURN_L1`.
    burn_l1_root: OnceLock<[u8; 32]>,
}

impl Chain {
    /// Layer 2 up to `T2`, below the first layer-3 boundary.
    fn layer2() -> Arc<Chain> {
        // Shared by the tests: a tree takes most of a second to build.
        static CHAIN: OnceLock<Arc<Chain>> = OnceLock::new();
        CHAIN.get_or_init(|| Chain::up_to(T2, 2)).clone()
    }

    fn up_to(last: u64, layer: u8) -> Arc<Chain> {
        let mut chain = Chain {
            layer,
            trees: vec![],
            burn_l1_root: OnceLock::new(),
        };
        for t in (chain.stride()..=last).step_by(chain.stride() as usize) {
            let tree = build_tree_and_proof(&chain.leaves(t), 1);
            chain.trees.push(tree);
        }
        Arc::new(chain)
    }

    /// Blocks between two boundaries of `layer`.
    fn stride(&self) -> u64 {
        W.pow(self.layer as u32)
    }

    fn tree(&self, t: u64) -> &([u8; 32], Vec<[u8; 32]>) {
        &self.trees[(t / self.stride()) as usize - 1]
    }

    fn root(&self, layer: u8, t: u64) -> [u8; 32] {
        assert!(layer <= self.layer, "no layer {layer} on this chain");
        if layer == self.layer {
            self.tree(t).0
        } else if (self.layer, layer, t) == (2, 1, BURN_L1) {
            *self.burn_l1_root.get_or_init(|| {
                let mut leaves = vec![self.root(2, T0), self.root(1, BURN_L1 - W)];
                leaves.extend((BURN_L1 - W..BURN_L1).map(|h| {
                    let id = block_hash(h);
                    compute_block_leaf_hash(&id, &id, &ext_out_root(h))
                }));
                leaves.resize(256, [0u8; 32]);
                build_tree_and_proof(&leaves, 0).0
            })
        } else {
            U256::from(u128::from(layer) << 64 | u128::from(t)).to_le_bytes()
        }
    }

    /// The step along `layer` to the root of `t` from that of the boundary
    /// before it.
    fn step_to(&self, t: u64) -> Link {
        (self.tree(t).1.clone(), 1)
    }

    /// The tree of `layer` at `t`: the root of the layer above before `t` (none
    /// yet), the root of the boundary before `t`, the 128 roots of the layer
    /// below up to `t`, zero padding.
    fn leaves(&self, t: u64) -> Vec<[u8; 32]> {
        let stride = self.stride();
        let mut leaves = vec![[0u8; 32]; 2];
        if t > stride {
            leaves[1] = self.root(self.layer, t - stride);
        }
        leaves.extend((0..W).map(|i| self.root(self.layer - 1, t - (W - 1 - i) * (stride / W))));
        leaves.resize(256, [0u8; 32]);
        leaves
    }

    /// The `history_proofs` of the block at `h`: a root per layer.
    fn history_proofs(&self, h: u64) -> BTreeMap<u8, [u8; 32]> {
        (1..=self.layer)
            .take_while(|l| h.is_multiple_of(W.pow(*l as u32)))
            .map(|l| (l, self.root(l, h)))
            .collect()
    }
}

/// The id of the block at `h`, and its envelope hash.
fn block_hash(h: u64) -> [u8; 32] {
    U256::from(h).to_be_bytes()
}

/// The root of the external messages of the block at `h`: made up, except that
/// the burn's block has the burn as its only message.
fn ext_out_root(h: u64) -> [u8; 32] {
    if h == BURN {
        let message = burn_message_hash();
        compute_ext_message_leaf_hash(&BURN_DAPP, &BURN_ACCOUNT, &message)
    } else {
        block_hash(h)
    }
}

/// The burn as the exporter hands it to `enrich_witness`.
fn burn_witness() -> PrivateWitness {
    let ctx = BlockContextInput {
        block_id: block_hash(BURN),
        block_seq_no: BURN,
        account_dapp_id: BURN_DAPP,
        account_id: BURN_ACCOUNT,
        envelope_hash: block_hash(BURN),
    };
    // The message of the first record.
    let records = include_str!("../../bridge-circuits/bridge-event-prove-circuit/withdrawals.txt");
    export_from_event_boc_base64(records.lines().nth(5).unwrap(), &ctx).unwrap()
}

fn burn_message_hash() -> [u8; 32] {
    let hash = hex::decode(burn_witness().event_message_hash_hex).unwrap();
    hash.try_into().unwrap()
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
        let hash = hex::encode(block_hash(height));
        let messages = if height == BURN {
            json!([{
                "routing": hex::encode([BURN_DAPP, BURN_ACCOUNT].concat()),
                "message_hashes": [hex::encode(burn_message_hash())],
            }])
        } else {
            json!([])
        };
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
            "tracked_ext_out_messages_root": hex::encode(ext_out_root(height)),
            "tracked_ext_out_message_hashes": messages,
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

/// verifyBlock arguments. `proven_last_seen` is the `last_seen` the attestation
/// proof was built for.
fn block(hc: &Chain, seq: u64, prev: U256, proven_last_seen: u64) -> AnBlockData {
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
        layer_hashes_proof: Bytes::new(),
    }
}

/// The operator's bundle at `seq`, one stride after the one before it.
fn next_bundle(hc: &Chain, seq: u64) -> AnBlockData {
    let last_seen = seq - W2;
    let prev = match last_seen {
        0 => U256::from(GENESIS),
        _ => u(hc.root(2, last_seen)),
    };
    block(hc, seq, prev, last_seen)
}

/// Another sender's `verifyBlock(T1)`: anchored at `expectedPrevAnchor(2) =
/// R2(T0)`, attestation proven against `last_seen = T0`, Circuit 2 chain
/// `R2(T0) -> R2(T) -> R2(T1)` along layer 2.
fn other_sender_t1(hc: &Chain) -> AnBlockData {
    let reached = fold_links(hc.root(2, T0), &[hc.step_to(T), hc.step_to(T1)]);
    assert_eq!(reached, hc.root(2, T1));
    block(hc, T1, u(hc.root(2, T0)), T0)
}

// ───────────────────────── contract ─────────────────────────

/// `MockBridgeClient` plus the attestation proof's binding to the contract's
/// `storedLastSeenBlockSeqNo`, checked after the anchor as the contract does.
struct AttestingBridge {
    inner: MockBridgeClient,
}

impl AttestingBridge {
    fn new() -> Self {
        AttestingBridge {
            inner: MockBridgeClient::with_genesis_stride(
                U256::from(BK),
                U256::from(GENESIS),
                BUNDLE_STRIDE_L2,
                Arc::new(|_| true),
            ),
        }
    }

    async fn accept(&self, b: &AnBlockData) {
        let out = self.submit_block(b).await.unwrap();
        assert!(matches!(out, SubmitOutcome::Verified { .. }), "{out:?}");
    }

    /// The state after the accepted blocks.
    async fn full_state(&self) -> EthBridgeContractState {
        self.inner.read_full_state().await.unwrap()
    }
}

#[async_trait]
impl BridgeClient for AttestingBridge {
    async fn read_state(&self) -> Result<BridgeOnChainState, RelayerError> {
        self.inner.read_state().await
    }
    async fn read_full_state(&self) -> Result<EthBridgeContractState, RelayerError> {
        self.inner.read_full_state().await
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
        if fold_links(r.prev_hash, &links) != proofs[&(proofs.len() as u8)] {
            return Err(RelayerError::other(format!(
                "the chain does not lead to the top root of {n}"
            )));
        }
        let last_seen = state.stored_last_seen_block_seq_no;
        Ok(block(&self.hc, n, u(r.prev_hash), last_seen))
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

    async fn adopt_contract_windows(
        &self,
        contract: &EthBridgeContractState,
    ) -> Result<(), RelayerError> {
        let mut driver = self.driver.lock().await;
        driver.state.adopt_contract_windows(contract).unwrap();
        driver.pending = None;
        Ok(())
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

/// A driver state with nothing acked.
fn empty_state() -> BridgeState {
    let mut state = BridgeState::new(W as usize);
    state
        .initialize_bk_set_commitment(U256::from(BK).to_le_bytes())
        .unwrap();
    state.anchor_level = 2;
    state
}

/// The contract after `T0 - W²` and `T0`, and the driver state that acked both.
async fn deployed_and_at_t0(hc: &Chain) -> (Arc<AttestingBridge>, BridgeState) {
    let bridge = Arc::new(AttestingBridge::new());
    let mut local = empty_state();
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

/// The daemon keeps running through the skip. Its bundle `T` is refused; on the
/// next tick the driver takes the windows and the cursor of the contract and
/// proves neither `T` again nor `T1`. Its next bundle `T2` is anchored at
/// `R2(T1)`, which is what the contract holds. A restart after that resumes.
#[tokio::test(flavor = "multi_thread")]
async fn running_daemon_resumes_after_a_skipped_boundary() {
    let hc = Chain::layer2();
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

    // 2: Check B passes (two bundles), the driver catches up with the contract
    // and drops the pending T. T2 does not exist yet.
    let o = relayer.tick().await.unwrap();
    assert!(
        matches!(o, TickOutcome::NotYetAvailable { target_seq_no } if target_seq_no == T1 + 1),
        "{o:?}"
    );
    let local = source.driver_snapshot().await.unwrap();
    assert_eq!(local.stored_last_seen_block_seq_no, T1);
    assert_eq!(local.prev_max_level_layer_hash_for(2), hc.root(2, T1));

    // 3: T2 is produced; the driver proves it from R2(T1) against last_seen T1.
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
    assert_eq!(source.driver.lock().await.proved, [T, T2]);
    assert_eq!(relayer.state().attempts_since_progress, 0);

    // Neither side has the roots of T, and a restart on this state resumes.
    let chain_now = bridge.full_state().await;
    let local_now = source.driver_snapshot().await.unwrap();
    for layer in [1, 2] {
        let root = hc.root(layer, T);
        assert!(!local_now.window(layer).contains_hash(&root));
        assert!(!chain_now.layer_windows[layer as usize - 1].contains_hash(&root));
    }
    let d = decide(&local_now, &chain_now);
    assert!(matches!(d, StartupDecision::WarmResume), "{d:?}");
}

/// The daemon was down during the skip. On a restart it resurrects from the
/// contract when its cursor is behind, and proves `T2` on the first tick. A
/// state that took `T` and `T1` as its own, as older relayers left it, has the
/// cursor of the contract and other windows: startup stops and says to remove
/// it, and the same restart without it resumes.
#[tokio::test(flavor = "multi_thread")]
async fn restart_after_a_skipped_boundary() {
    let hc = Chain::layer2();
    let (bridge, local_t0) = deployed_and_at_t0(&hc).await;
    let remembered = bridge.read_state().await.unwrap();
    // Control: before the skip the same local state resumes.
    let before = decide(&local_t0, &bridge.full_state().await);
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
    let chain_t1 = bridge.full_state().await;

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
    assert!(reason.contains("rm prover_state.json"), "{reason}");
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

/// Withdrawals: a burn that `R2(T)` covers is anchored at `R2(T1)`. The bridge
/// has no `R2(T)`, but the layer-2 tree at `T1` has it at leaf 1, so the chain
/// climbs to `R2(T)` and takes one step along layer 2; Circuit 4 accepts it. If
/// the operator got `T` in, `R2(T)` is the anchor. While neither is on the
/// bridge, there is no anchor yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_burn_under_the_skipped_root_is_anchored_at_the_next_one() {
    let hc = Chain::layer2();
    let gql = spawn_gql(hc.clone()).await;
    let mirror = |state| BridgeState::from_contract(state, W as usize, 2).unwrap();

    let (skipped, _) = deployed_and_at_t0(&hc).await;
    let before = mirror(skipped.full_state().await);
    skipped.accept(&other_sender_t1(&hc)).await;
    let skipped = mirror(skipped.full_state().await);

    let (honest, _) = deployed_and_at_t0(&hc).await;
    for seq in [T, T1] {
        honest.accept(&next_bundle(&hc, seq)).await;
    }
    let honest = mirror(honest.full_state().await);

    // `daemon-withdraw-live` reads this text (`withdraw_claimer.rs`,
    // `witness_failure`) and waits, since T is still ahead of the bridge.
    let e = enrich_witness(&gql, &before, burn_witness(), AnchorLayerMode::Auto, false)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("Event is older than"), "{e:#}");

    for (mirror, links, anchor) in [(&skipped, 2, T1), (&honest, 1, T)] {
        for mode in [AnchorLayerMode::Auto, AnchorLayerMode::Explicit(2)] {
            let enriched = enrich_witness(&gql, mirror, burn_witness(), mode, true)
                .await
                .unwrap();
            let summary = &enriched.summary;
            assert_eq!(summary.layer_idx, 1);
            assert_eq!(summary.thinned_key_block_seq_no, anchor);
            assert_eq!(summary.num_active_chain_steps, links);
            assert_eq!(summary.layer_hash_hex, hex::encode(hc.root(2, anchor)));
            if links == 2 && matches!(mode, AnchorLayerMode::Auto) {
                let inputs =
                    build_proof_inputs(&enriched.witness, default_event_circuit_params()).unwrap();
                MockProver::run(19, &inputs.circuit, vec![inputs.public_instances])
                    .unwrap()
                    .assert_satisfied();
            }
        }
    }
}

/// Runs Circuit 2 on the chain `r` to the top root of the block with
/// `history_proofs`.
fn assert_circuit_2_accepts(history_proofs: &BTreeMap<u8, [u8; 32]>, r: &RealChainResult) {
    let roots: Vec<_> = history_proofs.values().copied().collect();
    let bk_set = Fr::from(BK);
    let preimage = build_layer_hashes_preimage(roots.len(), &roots);
    let mut leaves = [[0x5A; 32]; 16];
    leaves[0] = PoseidonHasher::new().digest(&preimage);
    let block_id = BlockIdMerkleTree::from_leaves(leaves);
    let circuit = LayerHashesMovementCheckerCircuit::new(
        preimage,
        block_id.siblings_for_l0(),
        bytes_to_fr(&r.prev_hash),
        r.num_steps,
        r.chain_links.clone(),
        bk_set,
        17,
        109,
        16,
    );
    let mut instances = vec![
        // SHA-256 is big-endian and may exceed the field modulus.
        bytes_to_fr(&U256::from_be_bytes(block_id.root).to_le_bytes()),
        bk_set,
        Fr::from(roots.len() as u64),
    ];
    instances.extend((0..10).map(|i| roots.get(i).map_or(Fr::zero(), bytes_to_fr)));
    instances.push(bytes_to_fr(&r.prev_hash));
    MockProver::run(17, &circuit, vec![instances])
        .unwrap()
        .assert_satisfied();
}

/// A layer-3 boundary `t` is skipped. The next bundle that carries layer 3,
/// `next`, is anchored at the last layer-3 root on the contract: the one before
/// `t`, or none if `t` was to be the first. The running daemon and one started
/// from the contract's state both get `next` in, and Circuit 2 accepts its
/// chain.
#[tokio::test(flavor = "multi_thread")]
async fn the_feed_passes_the_layer_3_boundary_after_a_skipped_one() {
    let t = 2 * W3;
    let next = 3 * W3;
    let hc = Chain::up_to(next, 3);
    let gql = spawn_gql(hc.clone()).await;

    for (label, first, skip, links) in [
        ("t accepted", W3, false, 1),
        ("t skipped", W3, true, 2),
        ("t skipped, no layer 3 on the contract", W3 + W2, true, 1),
    ] {
        let bridge = Arc::new(AttestingBridge::new());
        let mut local = empty_state();
        for seq in (first..next).step_by(W2 as usize) {
            // The daemon got everything below t in itself; from there on
            // another sender does.
            if seq < t {
                append(&mut local, &hc, seq);
            }
            if skip && seq == t {
                continue;
            }
            let on_chain = bridge.read_state().await.unwrap();
            let layers = hc.history_proofs(seq).len() as u8;
            let prev = bridge.expected_prev_anchor(layers).await.unwrap();
            bridge
                .accept(&block(&hc, seq, prev, on_chain.last_seen_block_seq_no))
                .await;
        }
        let contract = bridge.full_state().await;
        let restarted = BridgeState::from_contract(contract, W as usize, 2).unwrap();
        let r = build_real_chain(&gql, &restarted, &hc.history_proofs(next), next, W)
            .await
            .unwrap();
        assert_eq!(r.num_steps, links, "{label}");
        assert_eq!(
            u(r.prev_hash),
            bridge.expected_prev_anchor(3).await.unwrap()
        );
        assert_circuit_2_accepts(&hc.history_proofs(next), &r);

        let remembered = bridge.read_state().await.unwrap();
        let source = DriverSource::new(&hc, local, next).await;
        let dir = tempfile::tempdir().unwrap();
        let mut relayer = relayer_on(source.clone(), bridge.clone(), remembered, &dir);
        let o = relayer.tick().await.unwrap();
        assert!(
            matches!(o, TickOutcome::Verified { seq_no, .. } if seq_no == next),
            "{label}: {o:?}"
        );
        assert_eq!(source.driver.lock().await.proved, [next], "{label}");
        let after = source.driver_snapshot().await.unwrap();
        let d = decide(&after, &bridge.full_state().await);
        assert!(matches!(d, StartupDecision::WarmResume), "{label}: {d:?}");
    }
}
