//! Daemon-side enrichment of a partial [`PrivateWitness`] into a full one
//! that `bridge-event-halo2-prover --fixture` can consume.
//!
//! Formerly all of this logic lived inline in
//! `bin/build.rs`. It has been lifted into a library module so that
//! in-process orchestrators (the withdraw-E2E driver plumbed into
//! Sergey's relayer) can call it without shelling out.
//!
//! The `bridge-event-witness-builder` binary is now a thin CLI wrapper
//! over [`enrich_witness`] plus the ambient I/O (state file / partial
//! JSON / output path).
//!
//! ### Fields filled in
//!
//! * `events_tree_proof` — Poseidon Merkle proof from
//!   `ext_msg_leaf = Poseidon96(dapp || account || repr_hash)` up to the
//!   block's `ext_out_messages_root`.
//! * `block_tree_proof` — Poseidon Merkle proof from
//!   `block_leaf = Poseidon96(block_id || envelope_hash || ext_out_root)`
//!   up to `root_1` (the L1 window root the verifier mirrors).
//! * `anchor` — references the L(target_layer) hash the verifier mirrors,
//!   with a dense chain from H_e to the verifier-side key block.
//!
//! Behavior mirrors what the standalone binary used to do; the only
//! surface change is that `guard_wait_time` and `resolve_anchor_layer`
//! are now internal helpers with a stable public entrypoint.

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use bridge_gql_fetcher::gql_client::GqlClient;
use bridge_prover_lib::bridge_state::{BridgeState, MAX_LAYERS};
use bridge_prover_lib::chain_proof_builder::build_tree_and_proof;
use bridge_prover_lib::real_chain_builder;

use gosh_dense_balanced_tree::{DenseChainLink, MAX_CHAIN_LEN};

use crate::schema::{
    AnchorRef, DenseChainLinkSer, MerkleProofData, PrivateWitness, SCHEMA_VERSION,
};

pub const HISTORY_WINDOW_SIZE: u64 =
    bridge_prover_lib::poseidon_dense::HISTORY_PROOF_WINDOW_SIZE as u64;

pub const THINNING_FACTOR_P: u64 = bridge_prover_lib::THINNING_FACTOR_P;

/// Anchor-layer selection mode. See the `bin/build.rs` module docblock
/// for the full semantics of each variant.
///
/// * `Explicit(n)` — strict: use L(n), error out if the proof's root is
///   not in `layer_windows[n-1]`.
/// * `Auto` — try L1 first; if L1's K has rolled out of the L1 window,
///   escalate through L2, L3, …, L(num_active_layers) and take the first
///   layer whose window still covers the event. Implies opt-in to the
///   wait budget of the chosen layer.
///
/// For n ≥ 2 both accept a later boundary of the layer when the bridge has no
/// root for the event's own (another sender's `verifyBlock` skipped it, or it
/// left the window): the later root commits to the skipped one. `Auto` prefers
/// the event's own boundary of any layer over a later one.
#[derive(Debug, Clone, Copy)]
pub enum AnchorLayerMode {
    Explicit(u8),
    Auto,
}

/// Summary of one enrichment run — mirrors the JSON line the standalone
/// binary prints as its last stdout line. Owned strings so the caller
/// can serialize / stash it however it likes.
#[derive(Debug, Clone)]
pub struct EnrichSummary {
    pub schema_version: u32,
    pub event_message_hash_hex: String,
    pub block_seq_no: u64,
    /// Event's own W-aligned key block `H_e` (covers the block_tree_proof).
    pub key_block_seq_no: u64,
    /// Verifier-side anchor key block seqno. Named `thinned_*` for
    /// backwards compat with existing JSON consumers.
    pub thinned_key_block_seq_no: u64,
    /// 0-indexed layer (0 = L1, 1 = L2, …).
    pub layer_idx: u32,
    pub layer_hash_hex: String,
    pub events_tree_depth: usize,
    pub block_tree_depth: usize,
    pub num_active_chain_steps: u32,
    /// Whether `AnchorLayerMode::Auto` escalated past L1.
    pub auto_escalated: bool,
}

/// Enriched witness returned by [`enrich_witness`] — the mutated
/// `PrivateWitness` (with `events_tree_proof`, `block_tree_proof`,
/// `anchor` all populated) plus a summary the caller can log or persist.
#[derive(Debug, Clone)]
pub struct EnrichedWitness {
    pub witness: PrivateWitness,
    pub summary: EnrichSummary,
}

/// Enrich a partial `PrivateWitness` (from the hermetic exporter) with
/// daemon-side fields — the core function the standalone binary
/// `bridge-event-witness-builder` and any in-process orchestrator both
/// go through.
///
/// * `gql` — GraphQL client pointed at the AN node.
/// * `bridge_state` — already-loaded snapshot (usually
///   `state/prover_state.json`; the schema is shared with
///   `verifier_state.json`).
/// * `partial` — partial witness JSON from
///   [`crate::export_from_event_boc_base64`]. Consumed and returned in
///   enriched form.
/// * `anchor_mode` — see [`AnchorLayerMode`].
/// * `i_know_the_wait` — opt-in to expensive anchor layers when
///   `anchor_mode = Explicit(n)` and `n ≥ 2`. Ignored for L1. Auto mode
///   counts as an implicit opt-in.
pub async fn enrich_witness(
    gql: &GqlClient,
    bridge_state: &BridgeState,
    mut partial: PrivateWitness,
    anchor_mode: AnchorLayerMode,
    i_know_the_wait: bool,
) -> Result<EnrichedWitness> {
    if partial.schema_version != SCHEMA_VERSION {
        bail!(
            "partial witness schema_version={} but expected {SCHEMA_VERSION}",
            partial.schema_version,
        );
    }

    if !bridge_state.initialized {
        bail!("bridge state is uninitialized — no key blocks processed yet");
    }
    info!(
        "bridge state: window_size={}, active_layers={}, last_seen_seq_no={}, last_seen_height={}",
        bridge_state.window_size,
        bridge_state.num_active_layers(),
        bridge_state.stored_last_seen_block_seq_no,
        bridge_state.stored_last_seen_block_height,
    );

    let event_seq = partial.block_seq_no;
    let event_repr_hash =
        parse_hex32("event_message_hash_hex", &partial.event_message_hash_hex)?;
    let dapp = parse_hex32(
        "block_context.account_dapp_id_hex",
        &partial.block_context.account_dapp_id_hex,
    )?;
    let acc = parse_hex32(
        "block_context.account_id_hex",
        &partial.block_context.account_id_hex,
    )?;
    info!(
        "partial witness: event_repr_hash={}, block_seq_no={}",
        hex::encode(event_repr_hash),
        event_seq,
    );

    // Resolve anchor layer (auto probe or explicit passthrough).
    let AnchorChoice {
        layer: anchor_layer,
        layer_steps,
        escalated: escalated_from_auto,
    } = resolve_anchor_layer(gql, bridge_state, event_seq, anchor_mode)
        .await
        .context("resolving anchor layer")?;
    info!(
        "resolved anchor: L{} plus {} steps along it (mode={:?}, auto_escalated={})",
        anchor_layer, layer_steps, anchor_mode, escalated_from_auto,
    );

    // Wait-time guard. Auto mode counts as implicit acknowledgement —
    // the caller opted in to escalation.
    let implicit_optin = matches!(anchor_mode, AnchorLayerMode::Auto);
    guard_wait_time(
        anchor_layer,
        i_know_the_wait || implicit_optin,
        HISTORY_WINDOW_SIZE,
    )?;

    // events_tree_proof.
    let events_tree_proof =
        build_events_tree_proof(gql, event_seq, &dapp, &acc, &event_repr_hash)
            .await
            .context("building events_tree_proof failed")?;
    info!(
        "events_tree_proof: position={}, depth={}",
        events_tree_proof.position,
        events_tree_proof.siblings_hex.len(),
    );

    // H_e (event's L1 key block).
    let w = HISTORY_WINDOW_SIZE;
    let p = THINNING_FACTOR_P;
    let key_block_seq = ((event_seq / w) * w) + w;
    let window_start = key_block_seq - w;
    let block_offset_in_window = event_seq - window_start;
    info!(
        "H_e={} (event's W-aligned KB, window=[{}..{}), offset={})",
        key_block_seq, window_start, key_block_seq, block_offset_in_window,
    );

    // block_tree_proof.
    let (block_tree_proof, l1_root_self_computed) =
        build_block_tree_proof(gql, key_block_seq, w, block_offset_in_window)
            .await
            .context("building block_tree_proof failed")?;
    info!(
        "block_tree_proof: position={}, depth={}, root_self_computed={}",
        block_tree_proof.position,
        block_tree_proof.siblings_hex.len(),
        hex::encode(l1_root_self_computed),
    );

    // Event-anchor chain (L1 horizontal, or L(n≥2) vertical and then along L(n)).
    let chain_result = real_chain_builder::build_event_anchor_chain(
        gql,
        event_seq,
        l1_root_self_computed,
        anchor_layer,
        layer_steps,
        w,
        p,
    )
    .await
    .with_context(|| {
        format!(
            "building event-anchor chain (target_layer=L{}) failed",
            anchor_layer
        )
    })?;
    let num_active = chain_result.active_links.len();
    if num_active > MAX_CHAIN_LEN {
        bail!(
            "internal: {} active chain links exceed MAX_CHAIN_LEN={} \
             (anchor_layer=L{}, event_seq={}, W={}, P={}, anchor_kb={})",
            num_active,
            MAX_CHAIN_LEN,
            anchor_layer,
            event_seq,
            w,
            p,
            chain_result.anchor_kb_seqno,
        );
    }
    info!(
        "chain built: anchor_layer=L{}, anchor_kb={}, active_links={}, final_root={}",
        anchor_layer,
        chain_result.anchor_kb_seqno,
        num_active,
        hex::encode(chain_result.final_chain_root),
    );

    // `withdrawByProof` accepts the proof only if its final root is in the
    // anchor layer's window (`_isKnownLayerAnchor`): the same test, here.
    let anchor_key_block_seq = chain_result.anchor_kb_seqno;
    let chosen_layer_hash = chain_result.final_chain_root;
    if !bridge_state
        .window(anchor_layer)
        .contains_hash(&chosen_layer_hash)
    {
        bail!(
            "proof root {} for anchor key block {} not found in L{} window — the block has \
             rolled out of the L{} rolling window, or the root rebuilt here is not the one the \
             node published. Re-run with `--anchor-layer auto` (probes L1 then L2) or explicitly \
             pick a higher layer if the state has progressed to it.",
            hex::encode(chosen_layer_hash),
            anchor_key_block_seq,
            anchor_layer,
            anchor_layer,
        );
    }
    let key_block_height = fetch_block_observed_height(gql, anchor_key_block_seq)
        .await
        .with_context(|| {
            format!(
                "fetching observed_height for anchor key block {anchor_key_block_seq} \
                 (target_layer=L{})",
                anchor_layer,
            )
        })?;
    info!(
        "anchor key block {} observed_height = {}, root in the L{} window",
        anchor_key_block_seq, key_block_height, anchor_layer,
    );

    // Assemble MAX_CHAIN_LEN links.
    let inactive_depth = block_tree_proof.siblings_hex.len();
    let mut dense_chain_native: Vec<DenseChainLink> = Vec::with_capacity(MAX_CHAIN_LEN);
    dense_chain_native.extend(chain_result.active_links);
    for _ in num_active..MAX_CHAIN_LEN {
        dense_chain_native.push(DenseChainLink::inactive(chosen_layer_hash, inactive_depth));
    }
    debug_assert_eq!(dense_chain_native.len(), MAX_CHAIN_LEN);
    let dense_chain_ser: Vec<DenseChainLinkSer> = dense_chain_native
        .iter()
        .map(|link| DenseChainLinkSer {
            active: link.active,
            position: link.position as u32,
            siblings_hex: link.siblings.iter().map(hex::encode).collect(),
            leaf_hex: hex::encode(link.leaf_native),
        })
        .collect();

    let anchor = AnchorRef {
        layer_idx: (anchor_layer - 1) as u32,
        height: key_block_height,
        layer_hash_hex: hex::encode(chosen_layer_hash),
        dense_chain: dense_chain_ser,
        num_active_chain_steps: num_active as u32,
    };

    let events_tree_depth = events_tree_proof.siblings_hex.len();
    let block_tree_depth = block_tree_proof.siblings_hex.len();
    let layer_hash_hex = anchor.layer_hash_hex.clone();

    partial.events_tree_proof = Some(events_tree_proof);
    partial.block_tree_proof = Some(block_tree_proof);
    partial.anchor = Some(anchor);

    let summary = EnrichSummary {
        schema_version: partial.schema_version,
        event_message_hash_hex: partial.event_message_hash_hex.clone(),
        block_seq_no: partial.block_seq_no,
        key_block_seq_no: key_block_seq,
        thinned_key_block_seq_no: anchor_key_block_seq,
        layer_idx: (anchor_layer - 1) as u32,
        layer_hash_hex,
        events_tree_depth,
        block_tree_depth,
        num_active_chain_steps: num_active as u32,
        auto_escalated: escalated_from_auto,
    };

    Ok(EnrichedWitness {
        witness: partial,
        summary,
    })
}

// ============================================================================
// Helpers — internal to enrichment. Kept `pub(crate)` so tests could reach
// them if needed but not part of the stable library surface.
// ============================================================================

/// Where the event's chain ends: which layer, and how many boundaries of it
/// past the event's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AnchorChoice {
    /// 1-indexed: 1 = L1, 2 = L2, …, up to `MAX_LAYERS`.
    pub(crate) layer: u8,
    /// Index into [`real_chain_builder::layer_anchor_boundaries`]; 0 for L1.
    pub(crate) layer_steps: u64,
    /// `Auto` went past L1.
    pub(crate) escalated: bool,
}

/// Resolve the requested [`AnchorLayerMode`] into a concrete anchor.
///
/// * `Explicit(n)` — layer `n`: the event's own boundary, or the nearest later
///   one with a root in the window when the event's own has none. If there is
///   no such boundary either, the event's own is returned and the check of the
///   proof's root against the window reports it.
/// * `Auto` — probes the verifier state, cheapest layer first:
///   1. Compute `K` via [`real_chain_builder::l1_anchor_boundaries`] and
///      fetch the L1 root it published. If that root is in
///      `layer_windows[0]`, pick L1 (cheapest wait budget).
///   2. Otherwise, loop `n = 2..=num_active_layers` (capped at `MAX_LAYERS`).
///      For each `n`, fetch the L(n) root `T_n` published and check
///      `layer_windows[n-1]`. First match wins.
///   3. Otherwise, the same loop over the later boundaries of each layer
///      ([`real_chain_builder::layer_anchor_boundaries`]). They come after step
///      2 because the event's own boundary of a higher layer stays in its
///      window for longer.
///   4. Otherwise fail — event is older than the verifier's coverage.
pub(crate) async fn resolve_anchor_layer(
    gql: &GqlClient,
    bridge_state: &BridgeState,
    event_seq: u64,
    mode: AnchorLayerMode,
) -> Result<AnchorChoice> {
    let w = HISTORY_WINDOW_SIZE;
    let p = THINNING_FACTOR_P;

    if let AnchorLayerMode::Explicit(n) = mode {
        let candidates = if (2..=MAX_LAYERS as u8).contains(&n) {
            verified_boundaries(bridge_state, event_seq, n)
        } else {
            vec![]
        };
        let known = first_known_root(gql, bridge_state, &candidates).await?;
        return Ok(AnchorChoice {
            layer: n,
            layer_steps: known.map_or(0, |c| c.layer_steps),
            escalated: false,
        });
    }

    // Probe L1.
    let (_h_e, k, _hops) = real_chain_builder::l1_anchor_boundaries(event_seq, w, p);
    let k_root = published_layer_root(gql, k, 1)
        .await
        .with_context(|| format!("auto-probe: fetching the L1 root of anchor K={k}"))?;
    if k_root.is_some_and(|root| bridge_state.window(1).contains_hash(&root)) {
        info!("auto: L1 root of K={} is in the window; using L1", k);
        return Ok(AnchorChoice {
            layer: 1,
            layer_steps: 0,
            escalated: false,
        });
    }
    info!("auto: L1 root of K={} is not in the L1 window — probing L2+", k);

    // Escalate L2 → … → L(min(num_active_layers, MAX_LAYERS)).
    let num_active = bridge_state.num_active_layers() as u8;
    if num_active < 2 {
        bail!(
            "auto: L1 root of anchor K={} is not in the L1 rolling window and the verifier state \
             has only {} active layer(s) — no higher layer to escalate to. Event is older than \
             L1 coverage; L(N≥2) escalation requires the verifier to have observed at least one \
             L(N) boundary.",
            k,
            num_active,
        );
    }
    let candidates = auto_candidates(bridge_state, event_seq);
    if let Some(known) = first_known_root(gql, bridge_state, &candidates).await? {
        info!(
            "auto: escalating L1 → L{} for event_seq={}, anchor {} ({} steps along the layer)",
            known.layer, event_seq, known.seqno, known.layer_steps,
        );
        return Ok(AnchorChoice {
            layer: known.layer,
            layer_steps: known.layer_steps,
            escalated: true,
        });
    }

    let probed = candidates
        .iter()
        .map(|c| format!("L{} at {}", c.layer, c.seqno))
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "auto: neither L1 (K={}) nor any higher active layer has a root in its rolling window \
         that the event leads to. Event is older than verifier coverage. Probed: {}. \
         num_active_layers={}, MAX_LAYERS={}.",
        k,
        probed,
        num_active,
        MAX_LAYERS,
    );
}

/// A boundary whose L(`layer`) root the event's chain can end at.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    layer: u8,
    layer_steps: u64,
    seqno: u64,
}

/// The candidates of layer `n`, nearest first, as far as the bridge has
/// verified.
fn verified_boundaries(bridge_state: &BridgeState, event_seq: u64, n: u8) -> Vec<Candidate> {
    real_chain_builder::layer_anchor_boundaries(event_seq, HISTORY_WINDOW_SIZE, n)
        .into_iter()
        .take_while(|seqno| *seqno <= bridge_state.stored_last_seen_block_seq_no)
        .zip(0..)
        .map(|(seqno, layer_steps)| Candidate {
            layer: n,
            layer_steps,
            seqno,
        })
        .collect()
}

/// The candidates `Auto` probes above L1, in order: the event's own boundary of
/// every active layer, then the later ones.
fn auto_candidates(bridge_state: &BridgeState, event_seq: u64) -> Vec<Candidate> {
    let top = bridge_state.num_active_layers().min(MAX_LAYERS) as u8;
    let mut candidates: Vec<_> = (2..=top)
        .flat_map(|n| verified_boundaries(bridge_state, event_seq, n))
        .collect();
    candidates.sort_by_key(|c| c.layer_steps > 0);
    candidates
}

/// The first candidate whose published root is in the bridge's window.
async fn first_known_root(
    gql: &GqlClient,
    bridge_state: &BridgeState,
    candidates: &[Candidate],
) -> Result<Option<Candidate>> {
    for candidate in candidates {
        let Candidate {
            layer,
            seqno,
            ..
        } = *candidate;
        let root = published_layer_root(gql, seqno, layer)
            .await
            .with_context(|| {
                format!("anchor probe: fetching the L{layer} root of block {seqno}")
            })?;
        if root.is_some_and(|root| bridge_state.window(layer).contains_hash(&root)) {
            return Ok(Some(*candidate));
        }
        info!("anchor probe: the L{layer} root of block {seqno} is not in its window");
    }
    Ok(None)
}

/// Empirical verifier catch-up rate on shellnet — see notes in the
/// original `bin/build.rs`. Used only for the human-readable wait
/// estimate emitted by [`guard_wait_time`].
const VERIFIER_SECS_PER_SEQNO: f64 = 0.5;

/// Wait-time guard threshold: worst-case verifier catch-up above this
/// requires opt-in.
const WAIT_TIME_WARN_THRESHOLD_SECS: f64 = 15.0 * 60.0;

/// Return the worst-case verifier catch-up window (in seq_no units) for
/// the chosen anchor layer.
pub(crate) fn worst_case_wait_blocks(anchor_layer: u8, w: u64, p: u64) -> u64 {
    match anchor_layer {
        1 => w * p - 1,
        n => w.saturating_pow(n as u32).saturating_sub(1),
    }
}

/// Warn about the wait time for the chosen anchor layer; error out if
/// the worst case exceeds [`WAIT_TIME_WARN_THRESHOLD_SECS`] and the
/// caller has not passed `i_know_the_wait = true`.
pub(crate) fn guard_wait_time(anchor_layer: u8, i_know_the_wait: bool, w: u64) -> Result<()> {
    let p = THINNING_FACTOR_P;
    let max_blocks = worst_case_wait_blocks(anchor_layer, w, p);
    let max_secs = (max_blocks as f64) * VERIFIER_SECS_PER_SEQNO;

    if max_secs <= WAIT_TIME_WARN_THRESHOLD_SECS {
        return Ok(());
    }

    let max_minutes = max_secs / 60.0;
    if !i_know_the_wait {
        bail!(
            "--anchor-layer {} has an impractical wait budget: worst case {} blocks \
             (≈ {:.0} min at ~{:.1}s per seq_no verifier catch-up). Re-run with \
             --i-know-the-wait if this is intentional; typical E2E callers should \
             stick with --anchor-layer 1 (L1, ≤ W·P−1 blocks ≈ 4 min).",
            anchor_layer,
            max_blocks,
            max_minutes,
            VERIFIER_SECS_PER_SEQNO,
        );
    }
    warn!(
        "anchor_layer=L{}: worst-case verifier catch-up ≈ {} blocks (~{:.0} min); \
         proceeding because --i-know-the-wait was passed",
        anchor_layer, max_blocks, max_minutes,
    );
    Ok(())
}

pub(crate) fn parse_hex32(label: &str, s: &str) -> Result<[u8; 32]> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    let bytes = hex::decode(s).with_context(|| format!("{label}: invalid hex"))?;
    if bytes.len() != 32 {
        bail!("{label}: expected 32 bytes, got {}", bytes.len());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Fetch the event's block envelope, rebuild the same Poseidon dense Merkle
/// tree the node uses for `tracked_ext_out_messages`, locate the leaf for
/// this event, and return its proof in schema form.
pub(crate) async fn build_events_tree_proof(
    gql: &GqlClient,
    event_seq: u64,
    dapp: &[u8; 32],
    acc: &[u8; 32],
    event_repr_hash: &[u8; 32],
) -> Result<MerkleProofData> {
    use bridge_prover_lib::poseidon_dense::{
        compute_ext_message_leaf_hash, dense_merkle_proof, PoseidonHasher,
    };

    let block = gql
        .query_proof_block_by_seqno(event_seq)
        .await
        .with_context(|| format!("fetching proof block for event block seq={event_seq}"))?;

    let mut leaves: Vec<[u8; 32]> = Vec::new();
    for (account_routing, messages) in block.tracked_ext_out_messages.iter() {
        let (route_dapp, route_acc) = account_routing.unpack_for_hash();
        for msg in messages {
            leaves.push(compute_ext_message_leaf_hash(&route_dapp, &route_acc, msg));
        }
    }
    if leaves.is_empty() {
        bail!(
            "block seq={event_seq} has no tracked_ext_out_messages — \
             cannot have emitted a WithdrawalInitiated event there"
        );
    }

    let target_leaf = compute_ext_message_leaf_hash(dapp, acc, event_repr_hash);
    let position = leaves.iter().position(|l| *l == target_leaf).ok_or_else(|| {
        anyhow::anyhow!(
            "target event leaf {} not found in block seq={}'s tracked_ext_out_messages",
            hex::encode(target_leaf),
            event_seq,
        )
    })?;

    let hasher = PoseidonHasher::new();
    let siblings = dense_merkle_proof(&hasher, &leaves, position);

    Ok(MerkleProofData {
        position: position as u32,
        siblings_hex: siblings.iter().map(hex::encode).collect(),
    })
}

/// Build the L1 history-window tree for the given key block and return the
/// Merkle proof for the block at `block_offset_in_window`, together with
/// the L1 root we computed.
///
/// Leaf 0 comes from [`real_chain_builder::build_layer1_tree`]: the L2 root
/// of the latest L2 key block strictly before `key_block_seq`, or 32 zero
/// bytes before the first boundary. A missing layer root is an error. The
/// rebuilt root must equal layer 1 of `history_proofs` on `key_block_seq`.
pub(crate) async fn build_block_tree_proof(
    gql: &GqlClient,
    key_block_seq: u64,
    w: u64,
    block_offset_in_window: u64,
) -> Result<(MerkleProofData, [u8; 32])> {
    let prev_key_block_seq = key_block_seq.saturating_sub(w);
    let prev_same_layer_root = if prev_key_block_seq == 0 {
        [0u8; 32]
    } else {
        real_chain_builder::fetch_layer_root(gql, prev_key_block_seq, 1)
            .await
            .with_context(|| {
                format!("fetching previous L1 root from key block {prev_key_block_seq}")
            })?
    };

    let tree = real_chain_builder::build_layer1_tree(gql, key_block_seq, prev_same_layer_root, w)
        .await
        .with_context(|| format!("building L1 tree at key block {key_block_seq}"))?;

    let leaf_position = (2 + block_offset_in_window) as usize;
    if leaf_position >= tree.leaves.len() {
        bail!(
            "internal: leaf_position {} >= leaves.len() {} (W={}, offset={})",
            leaf_position,
            tree.leaves.len(),
            w,
            block_offset_in_window,
        );
    }

    let (root, siblings) = build_tree_and_proof(&tree.leaves, leaf_position);
    let published = real_chain_builder::fetch_layer_root(gql, key_block_seq, 1)
        .await
        .with_context(|| format!("fetching the published L1 root of key block {key_block_seq}"))?;
    if published != root {
        bail!(
            "rebuilt L1 root {} does not match the L1 root key block {} published ({}). \
             The withdrawal proof would not match the anchor the bridge stores.",
            hex::encode(root),
            key_block_seq,
            hex::encode(published),
        );
    }

    Ok((
        MerkleProofData {
            position: leaf_position as u32,
            siblings_hex: siblings.iter().map(hex::encode).collect(),
        },
        root,
    ))
}

/// The root block `seq` published for `layer`, `None` if it published none:
/// such a block cannot be the anchor of that layer.
async fn published_layer_root(gql: &GqlClient, seq: u64, layer: u8) -> Result<Option<[u8; 32]>> {
    let block = gql.query_proof_block_by_seqno(seq).await?;
    Ok(block.history_proofs.get(&layer).copied())
}

/// Resolve a block's `observed_height` (= `common_section.block_height.height()`).
pub(crate) async fn fetch_block_observed_height(gql: &GqlClient, seq: u64) -> Result<u64> {
    let block = gql.query_proof_block_by_seqno(seq).await?;
    Ok(block.height)
}

#[cfg(test)]
mod tests {
    use super::{auto_candidates, build_block_tree_proof};
    use bridge_gql_fetcher::gql_client::create_client;
    use bridge_prover_lib::bridge_state::BridgeState;
    use bridge_prover_lib::real_chain_builder::{fetch_layer_root, prev_l2_key_block};

    /// The event's own boundary of every active layer comes before a later
    /// boundary of any, and nothing past the bridge's cursor is probed.
    #[test]
    fn auto_probes_the_events_own_boundaries_first() {
        const L2: u64 = 128 * 128;
        const L3: u64 = L2 * 128;
        let probed = |active_layers: u8, last_seen: u64| -> Vec<(u8, u64, u64)> {
            let mut state = BridgeState::new(128);
            for layer in 1..=active_layers {
                state.append_layer(layer, [layer; 32], last_seen);
            }
            state.stored_last_seen_block_seq_no = last_seen;
            auto_candidates(&state, L3 - 5)
                .iter()
                .map(|c| (c.layer, c.layer_steps, c.seqno))
                .collect()
        };
        assert_eq!(probed(3, L3 + 2 * L2), [
            (2, 0, L3),
            (3, 0, L3),
            (2, 1, L3 + L2),
            (2, 2, L3 + 2 * L2),
        ]);
        assert_eq!(probed(2, L3 + L2), [(2, 0, L3), (2, 1, L3 + L2)]);
        assert!(probed(3, L3 - L2).is_empty());
        // Ten steps along layer 2 and nine along layer 3 fill a chain.
        assert_eq!(probed(3, 100 * L3).len(), 11 + 10);
    }

    /// Reads the public shellnet and rebuilds two L1 trees: the L2 boundary
    /// at or just below the chain head, and the L1 key block one window
    /// before it. [`build_block_tree_proof`] returns only when the rebuilt
    /// root matches the root that key block published.
    ///
    /// Left ignored because it needs the network. Point
    /// `BRIDGE_GQL_ENDPOINT` elsewhere to run it against another chain.
    #[tokio::test]
    #[ignore]
    async fn live_l1_root_matches_published_on_and_off_an_l2_boundary() {
        let endpoint = std::env::var("BRIDGE_GQL_ENDPOINT")
            .unwrap_or_else(|_| "https://shellnet.ackinacki.org/graphql".to_string());
        let gql = create_client(&endpoint).expect("graphql client");
        let latest = gql.query_latest_blocks(1).await.expect("latest block");
        let head = latest.iter().map(|(_, seq)| *seq).max().expect("no blocks");
        let w = 128u64;
        let l2 = w * w;
        let boundary = (head / l2) * l2;
        assert!(
            boundary >= l2,
            "chain head {head} is not past the first L2 boundary"
        );
        let prev_seq = prev_l2_key_block(boundary, w);
        assert_eq!(prev_seq, boundary - l2);
        let own = fetch_layer_root(&gql, boundary, 2).await.expect("boundary L2 root");
        // Block 0 has no layer-2 root. On a chain whose head is still in
        // [16384, 32768) the previous boundary is 0, and fetching it errors.
        // Leaf 0 there is 32 zero bytes. Today's shellnet no longer serves
        // block 16384, so that tree is built by
        // `first_l2_boundary_leaf0_is_32_zero_bytes_and_block_0_is_not_fetched`.
        if prev_seq > 0 {
            let prev = fetch_layer_root(&gql, prev_seq, 2)
                .await
                .expect("previous L2 root");
            assert_ne!(
                own, prev,
                "L2 root at {boundary} equals the previous one, so the old leaf 0 would still match"
            );
        }

        for key in [boundary - w, boundary] {
            let (proof, root) = build_block_tree_proof(&gql, key, w, 0)
                .await
                .unwrap_or_else(|err| panic!("key block {key}: {err:#}"));
            assert_eq!(proof.position, 2, "offset 0 is leaf 2");
            assert!(root.iter().any(|byte| *byte != 0), "key block {key} rebuilt a zero root");
        }
    }
}
