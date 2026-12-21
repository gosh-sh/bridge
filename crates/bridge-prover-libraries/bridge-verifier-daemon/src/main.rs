//! Bridge Verifier Daemon — verifies Circuit 1a + Circuit 2 proofs.
//!
//! Watches the proofs/ directory for combined proof files from the prover daemon.
//! Verifies both proofs, cross-references public instances, updates state.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{error, info, warn};

use bridge_prover_lib::block_id_tree;
use bridge_prover_lib::bootstrap::{self, BootstrapSeed};
use bridge_prover_lib::bridge_state::{BridgeState, MAX_LAYERS};
use bridge_event_prover_lib as event_verifier;
use bridge_prover_lib::ipc;
use bridge_prover_lib::keys::KeyManager;
use bridge_prover_lib::verifier;
use bridge_prover_lib::Fr;

use serde::{Deserialize, Serialize};

use halo2_base::halo2_proofs::halo2curves::group::ff::PrimeField;

const PARAMS_DIR: &str = "./params";
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How often to log a heartbeat summary while the loop is running.
const STATS_LOG_INTERVAL: Duration = Duration::from_secs(60);
// &state_file is resolved at runtime from `bridge_prover_lib::paths`;
// see the `state_file` local in `main()`. This replaces the pre-refactor
// `./state/verifier_state.json` constant so the path can be redirected via
// `BRIDGE_STATE_DIR` / `BRIDGE_CONFIG_DIR` for the per-mode L1/L2 layout.
/// Default GraphQL endpoint when `BRIDGE_GQL_ENDPOINT` is not set. Same env
/// var the prover daemon honours, so a single export in the shell selects the
/// network for both daemons. The verifier makes no GraphQL calls: the
/// endpoint is only logged. The BK-set commitment comes from the verifier
/// state, or from the prover's `bootstrap_seed.json` before the state is
/// initialized.
const DEFAULT_GQL_ENDPOINT: &str = "http://localhost/graphql";
const ENV_GQL_ENDPOINT: &str = "BRIDGE_GQL_ENDPOINT";

// History window size — must match the prover daemon and the node. Sourced
// from the vendored poseidon_dense constant so it can never drift.
const HISTORY_WINDOW_SIZE: usize =
    bridge_prover_lib::poseidon_dense::HISTORY_PROOF_WINDOW_SIZE;

#[derive(Default)]
struct Stats {
    total_proofs: u32,
    both_verified_ok: u32,
    primary_only_ok: u32,
    layer_only_ok: u32,
    both_failed: u32,
    failures: Vec<(u32, String)>,
    // Event-proof (Circuit 4) counters. Independent seqno space from
    // primary/layer above (`bridge-event-prove` writes
    // `proof_event_NNNNNN.json` separately from `proof_NNNNNN.json`).
    event_total: u32,
    event_verified_ok: u32,
    event_anchor_mismatch: u32,
    event_proof_invalid: u32,
    event_failures: Vec<(u32, String)>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    bridge_prover_lib::paths::ensure_state_dir();
    ipc::ensure_proofs_dir();

    let state_file = bridge_prover_lib::paths::verifier_state_file()
        .to_string_lossy()
        .into_owned();
    let proofs_dir = bridge_prover_lib::paths::proofs_dir()
        .to_string_lossy()
        .into_owned();

    let gql_endpoint = std::env::var(ENV_GQL_ENDPOINT)
        .unwrap_or_else(|_| DEFAULT_GQL_ENDPOINT.to_string());

    info!("=== Bridge Verifier Daemon (Circuit 1a + Circuit 2) ===");
    info!("GQL endpoint: {} (unused since 2026-07-22 refactor)", gql_endpoint);
    info!("running indefinitely; send SIGINT (Ctrl-C) to shut down cleanly");

    // Graceful-shutdown flag flipped by the Ctrl-C handler. Checked at the top
    // of each loop iteration so we never tear down mid-verify.
    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let s = shutdown.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                tracing::info!("Ctrl-C received, shutting down at next safe point...");
                s.store(true, Ordering::SeqCst);
            }
        });
    }

    // 1. Load key manager (SRS + VKs only, no PKs needed).
    info!("loading SRS and VKs...");
    let key_manager = KeyManager::new(Path::new(PARAMS_DIR));
    if key_manager.primary.vk_opt().is_none() {
        anyhow::bail!(
            "primary VK not found in {}. Run the prover first to generate keys.",
            PARAMS_DIR
        );
    }
    if key_manager.fallback.vk_opt().is_none() {
        anyhow::bail!(
            "fallback VK not found in {}. Run the prover first to generate keys \
             (the fallback VK is materialised alongside the primary VK on cold start).",
            PARAMS_DIR
        );
    }
    if key_manager.layer.vk_opt().is_none() {
        anyhow::bail!(
            "layer VK not found in {}. Run the prover first to generate keys.",
            PARAMS_DIR
        );
    }
    if key_manager.event.vk_opt().is_none() {
        anyhow::bail!(
            "event VK not found in {}. Run the event prover (Circuit 4) first to generate keys.",
            PARAMS_DIR
        );
    }
    info!("VKs loaded (primary + fallback + layer + event)");

    // 2. Load state. Its BK set commitment is the reference for Circuit 1a
    //    verification; an uninitialized state takes it from the seed below.
    let mut state = BridgeState::load(&state_file, HISTORY_WINDOW_SIZE)?;
    info!(
        "state loaded: initialized={}, last_key_block={}",
        state.initialized, state.stored_last_seen_block_seq_no
    );
    if state.initialized {
        info!(
            "BK set commitment: {} (from {})",
            hex::encode(state.stored_bk_set_commitment),
            state_file,
        );
    }

    // 2a. Cold-start bootstrap from the seed file written by the prover.
    //
    //     This mirrors the on-chain contract receiving its genesis
    //     `GlobalHistoryData` via constructor arguments at deployment:
    //     the prover-as-deployer produces `state/bootstrap_seed.json`, and
    //     the verifier-as-contract consumes it exactly once. Without this,
    //     the L1 window's first key block (block `W` — 128 on `W=128`) was present
    //     in the prover state but absent from the verifier — a one-entry
    //     drift from genesis onward.
    if !state.initialized {
        let seed_path = bootstrap::default_seed_path();
        match BootstrapSeed::load(&seed_path)? {
            Some(seed) => {
                info!(
                    "loading bootstrap seed from {}: seqno={}, height={}, layers={}",
                    seed_path,
                    seed.block_seq_no,
                    seed.block_height,
                    seed.layer_hashes.len(),
                );
                seed.apply(&mut state)?;
                state.save(&state_file)?;
                info!(
                    "initialized from seed: seqno={}, height={}, bk_set_commitment={}",
                    state.stored_last_seen_block_seq_no,
                    state.stored_last_seen_block_height,
                    hex::encode(state.stored_bk_set_commitment),
                );
            }
            None => {
                info!(
                    "no bootstrap seed at {} yet — waiting for prover to write it (it carries the \
                     BK set commitment)",
                    seed_path,
                );
            }
        }
    }

    // 3. Watch for proof files and verify.
    let mut last_seen_seqno: u32 = state.stored_last_seen_block_seq_no as u32;
    // Bk-set-update cursor. Mirrors what the future ETH contract will track
    // as `storedLastBkUpdateSeq`. Starts from the persisted v4 field so a
    // restart resumes from the last verified bk-update without re-applying.
    let mut last_seen_bk_update_seqno: u32 = state.stored_last_bk_set_update_seq_no as u32;
    // Mirror of the contract's retired BK sets.
    //
    // `AckiNackiBridge.sol` keeps every set a rotation replaced, with the
    // rotation block, and `_expectedBkSetFor(seqNo)` picks the set that
    // signed `seqNo`. The mirror below lets the daemon apply the same rule
    // when checking `bundle.bk_set_poseidon_hash` — otherwise a bundle for a
    // block below a rotation verifying with the wrong commitment would be
    // silently accepted by the daemon even though the contract would refuse
    // it.
    //
    // Not persisted in `BridgeState`, to keep its schema. After a restart the
    // mirror knows only the rotations applied since: a bundle for a block at
    // or below `retired_known_from` is refused, as the contract's set for it
    // is unknown here (`expected_bk_set_for`).
    let mut retired_bk_sets: Vec<([u8; 32], u64)> = Vec::new();
    let retired_known_from = state.stored_last_bk_set_update_seq_no;
    // Event-proof seqno tracker. Independent from `last_seen_seqno` because
    // `bridge-event-prove` writes `proof_event_NNNNNN.json` with its own
    // counter (typically 0..N per orchestrator run). Not persisted across
    // restarts — on restart we re-scan from 0, which means any leftover
    // `*.result.json` files get rewritten. That is intentional: the daemon
    // is the source of truth, and re-verification is cheap.
    let mut last_seen_event_seqno: i64 = -1;
    let mut stats = Stats::default();
    let t_total = Instant::now();
    let mut last_stats_log = Instant::now();

    info!(
        "watching {} for incoming proofs (block bundles + event proofs)...",
        proofs_dir,
    );

    loop {
        if shutdown.load(Ordering::SeqCst) {
            info!("shutdown flag set, exiting main loop");
            break;
        }
        if last_stats_log.elapsed() >= STATS_LOG_INTERVAL {
            info!(
                "[heartbeat] bundles: total={}, both_ok={}, primary_only={}, layer_only={}, both_failed={} | events: total={}, ok={}, anchor_miss={}, invalid={} | uptime={:?}",
                stats.total_proofs,
                stats.both_verified_ok,
                stats.primary_only_ok,
                stats.layer_only_ok,
                stats.both_failed,
                stats.event_total,
                stats.event_verified_ok,
                stats.event_anchor_mismatch,
                stats.event_proof_invalid,
                t_total.elapsed()
            );
            last_stats_log = Instant::now();
        }

        // If state is still uninitialized, retry loading the seed file. The
        // prover writes `state/bootstrap_seed.json` on its own cold start; if
        // the verifier was started first, this is the loop point at which it
        // picks it up. Guarded on `state.initialized` rather than a local
        // sticky flag because `append_bundle` also flips `initialized = true`
        // when the first proof arrives before the seed — in that case the
        // state is already past the seed's cursor and re-applying it would
        // regress (and `initialize_bk_set_commitment` panics as a safeguard).
        if !state.initialized {
            let seed_path = bootstrap::default_seed_path();
            match BootstrapSeed::load(&seed_path)? {
                Some(seed) => {
                    info!(
                        "bootstrapping from seed at {}: seqno={}, height={}, layers={}",
                        seed_path,
                        seed.block_seq_no,
                        seed.block_height,
                        seed.layer_hashes.len(),
                    );
                    seed.apply(&mut state)?;
                    state.save(&state_file)?;
                    last_seen_seqno = state.stored_last_seen_block_seq_no as u32;
                    info!(
                        "initialized from seed: bk_set_commitment={}",
                        hex::encode(state.stored_bk_set_commitment),
                    );
                }
                None => {
                    // Seed file not yet written. Stay idle and try again on the
                    // next tick — sleep below covers the wait.
                }
            }
        }

        // Bk-set-update bundles take priority over layer bundles. The
        // prover writes them with `seq_no` set to the bk-update block's
        // seq_no; if a layer bundle also targets the same key block, the
        // contract must rotate the commitment BEFORE the next layer bundle arrives
        // — but the layer bundle for the bk-update block itself uses the
        // OLD commitment and so still verifies. Processing bk-update
        // bundles first preserves that order without extra coordination.
        if let Some(bkupd_seqno) = find_next_bk_update_file(last_seen_bk_update_seqno) {
            process_bk_update_bundle(
                bkupd_seqno,
                &key_manager,
                &mut state,
                &mut last_seen_bk_update_seqno,
                &mut retired_bk_sets,
                &state_file,
            );
            continue;
        }

        // Look for proofs with seq_no > last_seen_seqno.
        // Since key blocks may not be consecutive, scan for any proof file.
        let next_proof = find_next_proof_file(last_seen_seqno);

        if let Some(next_seqno) = next_proof {
            info!("found proof for key block {}", next_seqno);

            let request = match ipc::read_proof_request(next_seqno) {
                Ok(r) => r,
                Err(e) => {
                    error!("block {}: failed to read proof file: {}", next_seqno, e);
                    write_failure(next_seqno, &format!("read error: {}", e));
                    stats.total_proofs += 1;
                    stats.both_failed += 1;
                    stats.failures.push((next_seqno, e.to_string()));
                    last_seen_seqno = next_seqno;
                    continue;
                }
            };

            // V4: last_seen is a public input of Circuit 1 that the
            // contract mirrors verbatim. A mismatch between what the prover
            // baked into the proof and what the daemon (mirroring the
            // contract's future state) tracks means the prover is producing
            // a proof that would be rejected on-chain by the
            // `_expectedLastSeenFor(seqNo)` check. Failing loudly here catches
            // the divergence before we submit and forces a bootstrap-seed
            // resync (or a genuine bug fix), rather than silently advancing.
            if request.last_seen_block_seqno != last_seen_seqno {
                let msg = format!(
                    "last_seen mismatch: prover says {} but verifier tracked {}",
                    request.last_seen_block_seqno, last_seen_seqno
                );
                error!("block {}: {} — rejecting proof", next_seqno, msg);
                write_failure(next_seqno, &msg);
                stats.total_proofs += 1;
                stats.both_failed += 1;
                stats.failures.push((next_seqno, msg));
                last_seen_seqno = next_seqno;
                continue;
            }

            // ---- Verify Circuit 1a ----
            // Schema v6: `block_id_hex` is the raw 32-byte BE chain hash.
            // Reduce to Fr via the same inner-product fold Circuit 1 uses
            // (matches the on-chain Yul `mod(calldataload, f_q)`).
            let block_id_fr = match ipc::hash_hex_to_fr(&request.block_id_hex) {
                Ok(fr) => fr,
                Err(e) => {
                    let msg = format!("invalid block_id_hex: {}", e);
                    error!("block {}: {}", next_seqno, msg);
                    write_failure(next_seqno, &msg);
                    stats.total_proofs += 1;
                    stats.both_failed += 1;
                    last_seen_seqno = next_seqno;
                    continue;
                }
            };

            let bk_set_hash_fr = match ipc::fr_from_hex(&request.bk_set_poseidon_hash_hex) {
                Ok(fr) => fr,
                Err(e) => {
                    let msg = format!("invalid bk_set_poseidon_hash_hex: {}", e);
                    error!("block {}: {}", next_seqno, msg);
                    write_failure(next_seqno, &msg);
                    stats.total_proofs += 1;
                    stats.both_failed += 1;
                    last_seen_seqno = next_seqno;
                    continue;
                }
            };

            // Bind `bk_set_hash_fr` to the commitment the on-chain contract
            // would pick for this block's seq_no (`_expectedBkSetFor`): the
            // retired set whose rotation block is the first at or above it,
            // or the current set above the newest rotation. Without this
            // check, a bundle for a block below a rotation arriving after the
            // daemon rotated would be silently accepted here (Circuit 1
            // verifies against whatever Fr the caller supplies as public
            // input), even though the contract would refuse it. The mirror
            // `retired_bk_sets` above is filled by `process_bk_update_bundle`.
            //
            // Decoding the request hex to `[u8; 32]` matches how
            // `process_bk_update_bundle` compares `l2 vs stored_bk_set_commitment`
            // — the hex is the 32-byte LE Fr repr of the Poseidon output, and
            // the state slots hold the same bytes. So a byte-equality check
            // suffices; no separate Fr conversion of the state slot is needed.
            let bk_set_hash_bytes = match hex::decode(&request.bk_set_poseidon_hash_hex) {
                Ok(b) if b.len() == 32 => {
                    let mut a = [0u8; 32];
                    a.copy_from_slice(&b);
                    a
                }
                _ => {
                    let msg = "bk_set_poseidon_hash_hex: expected 32 bytes".to_string();
                    error!("block {}: {}", next_seqno, msg);
                    write_failure(next_seqno, &msg);
                    stats.total_proofs += 1;
                    stats.both_failed += 1;
                    last_seen_seqno = next_seqno;
                    continue;
                }
            };
            let Some(expected_bk_set) = expected_bk_set_for(
                &retired_bk_sets,
                state.stored_bk_set_commitment,
                retired_known_from,
                next_seqno as u64,
            ) else {
                let msg = format!(
                    "the BK set that signed block {next_seqno} was replaced at or before rotation \
                     {retired_known_from}, before this daemon started; it keeps no copy of it"
                );
                error!("block {}: {}", next_seqno, msg);
                write_failure(next_seqno, &msg);
                stats.total_proofs += 1;
                stats.both_failed += 1;
                stats.failures.push((next_seqno, msg));
                last_seen_seqno = next_seqno;
                continue;
            };
            if bk_set_hash_bytes != expected_bk_set {
                let msg = format!(
                    "bk_set commitment mismatch: bundle asserts {} but selector picks {} \
                     (seq_no={}, stored_last_bk_set_update_seq_no={})",
                    hex::encode(bk_set_hash_bytes),
                    hex::encode(expected_bk_set),
                    next_seqno,
                    state.stored_last_bk_set_update_seq_no,
                );
                error!("block {}: {}", next_seqno, msg);
                write_failure(next_seqno, &msg);
                stats.total_proofs += 1;
                stats.both_failed += 1;
                stats.failures.push((next_seqno, msg));
                last_seen_seqno = next_seqno;
                continue;
            }

            let attestation_proof_bytes = match hex::decode(&request.attestation_proof_hex) {
                Ok(b) => b,
                Err(e) => {
                    let msg = format!("invalid attestation_proof_hex: {}", e);
                    error!("block {}: {}", next_seqno, msg);
                    write_failure(next_seqno, &msg);
                    stats.total_proofs += 1;
                    stats.both_failed += 1;
                    last_seen_seqno = next_seqno;
                    continue;
                }
            };

            let block_seq_no_fr = Fr::from(request.block_seq_no as u64);
            let last_seen_fr = Fr::from(request.last_seen_block_seqno as u64);

            let primary_instances = vec![
                block_id_fr,
                bk_set_hash_fr,
                block_seq_no_fr,
                last_seen_fr,
            ];

            // Pick the verifying key based on which attestation circuit the
            // prover ran. The 4-public-instance layout is identical for 1a
            // and 1b, so only the VK varies; everything else (transcript,
            // SHPLONK, single-strategy) is shared.
            let t = Instant::now();
            let (circuit_label, primary_verified) = match request.attestation_circuit {
                ipc::AttestationCircuit::Primary => (
                    "Circuit 1a (Primary)",
                    verifier::verify_primary_proof(
                        &key_manager,
                        &attestation_proof_bytes,
                        &primary_instances,
                    ),
                ),
                ipc::AttestationCircuit::Fallback => (
                    "Circuit 1b (Fallback)",
                    verifier::verify_fallback_proof(
                        &key_manager,
                        &attestation_proof_bytes,
                        &primary_instances,
                    ),
                ),
            };
            let primary_time = t.elapsed();
            info!(
                "block {}: {} {} ({:?})",
                next_seqno,
                circuit_label,
                if primary_verified { "VERIFIED" } else { "FAILED" },
                primary_time
            );

            // ---- Verify Circuit 2 ----
            let layer_proof_bytes = match hex::decode(&request.layer_proof_hex) {
                Ok(b) => b,
                Err(e) => {
                    let msg = format!("invalid layer_proof_hex: {}", e);
                    error!("block {}: {}", next_seqno, msg);
                    write_failure(next_seqno, &msg);
                    stats.total_proofs += 1;
                    stats.both_failed += 1;
                    last_seen_seqno = next_seqno;
                    continue;
                }
            };

            let prev_hash_fr = match ipc::fr_from_hex(&request.prev_max_level_layer_hash_hex) {
                Ok(fr) => fr,
                Err(e) => {
                    let msg = format!("invalid prev_max_level_layer_hash_hex: {}", e);
                    error!("block {}: {}", next_seqno, msg);
                    write_failure(next_seqno, &msg);
                    stats.total_proofs += 1;
                    stats.both_failed += 1;
                    last_seen_seqno = next_seqno;
                    continue;
                }
            };

            // Build Circuit 2 public instances (14 values). Since the
            // 2026-07-22 Circuit 1 byte-order fix, Circuit 2 binds the same
            // `block_id_fr = uint256(bytes32(root))` as Circuit 1, so we
            // reuse the `block_id_fr` already parsed above for both proofs.
            let mut layer_instances = Vec::with_capacity(14);
            layer_instances.push(block_id_fr);           // [0] block_id
            layer_instances.push(bk_set_hash_fr);        // [1] bk_set_poseidon_hash
            layer_instances.push(Fr::from(request.num_layers as u64)); // [2] num_layers
            for hex_str in &request.layer_hash_frs_hex {
                let fr = ipc::fr_from_hex(hex_str).unwrap_or(Fr::zero());
                layer_instances.push(fr);                // [3..12]
            }
            // Pad to 10 layer hashes if needed.
            while layer_instances.len() < 13 {
                layer_instances.push(Fr::zero());
            }
            layer_instances.push(prev_hash_fr);          // [13]

            let t = Instant::now();
            let layer_verified = verifier::verify_layer_proof(
                &key_manager,
                &layer_proof_bytes,
                &layer_instances,
            );
            let layer_time = t.elapsed();
            info!(
                "block {}: Circuit 2 {} ({:?})",
                next_seqno,
                if layer_verified { "VERIFIED" } else { "FAILED" },
                layer_time
            );

            // Record results.
            stats.total_proofs += 1;
            let result = ipc::VerifyResult {
                block_seq_no: next_seqno,
                primary_verified,
                layer_verified,
                error: if primary_verified && layer_verified {
                    None
                } else {
                    Some(format!(
                        "primary={}, layer={}",
                        primary_verified, layer_verified
                    ))
                },
            };
            ipc::write_result(&result)?;

            if primary_verified && layer_verified {
                stats.both_verified_ok += 1;
                info!("block {}: BOTH VERIFIED OK", next_seqno);

                // ---- Tightened append-bundle semantics ----
                // 1. Refuse to rewind: only append when this block is strictly
                //    newer than what's already mirrored. The contract enforces
                //    the same monotonicity; the verifier daemon mirrors it.
                let next_seq_u64 = next_seqno as u64;
                if state.initialized
                    && next_seq_u64 <= state.stored_last_seen_block_seq_no
                {
                    warn!(
                        "block {}: refusing to append non-monotone bundle \
                         (stored_last_seen={}); state left unchanged",
                        next_seqno, state.stored_last_seen_block_seq_no
                    );
                } else {
                    // 2. Pull only the first `num_layers` slots from the
                    //    proof request and drop any all-zero entries — those
                    //    represent layers the prover left unset.
                    let new_layer_hashes: Vec<([u8; 32], u8)> = request.layer_hash_frs_hex
                        .iter()
                        .take(request.num_layers as usize)
                        .enumerate()
                        .filter_map(|(i, hex_str)| {
                            let fr = ipc::fr_from_hex(hex_str).unwrap_or(Fr::zero());
                            let bytes: [u8; 32] = fr.to_repr();
                            if bytes == [0u8; 32] {
                                None
                            } else {
                                Some((bytes, (i + 1) as u8))
                            }
                        })
                        .collect();
                    // `block_height` is the thread-anchored height from the
                    // node's envelope (carried in `ProofRequest` v2). In
                    // multi-thread Acki Nacki this resets across thread
                    // crossings, so it is NOT the same as `block_seq_no` —
                    // mirroring it explicitly is what keeps `heights[W]`
                    // aligned with the contract's per-layer rolling window.
                    //
                    // `bk_set_hash_fr` was already checked to equal
                    // `state.stored_bk_set_commitment` during Circuit 1a
                    // verification above; `append_bundle` no longer writes
                    // the commitment (single-writer discipline mirroring
                    // Solidity `verifyBlock`). Monotonicity is enforced
                    // inside `append_bundle` too — `?` here is defense in
                    // depth atop the outer guard above.
                    state.append_bundle(
                        &new_layer_hashes,
                        request.block_height,
                        next_seq_u64,
                    )?;
                    state.save(&state_file)?;
                }
                // block_id_fr is informational only in v2 state — no longer
                // stored (the contract mirror tracks per-layer rolling windows,
                // not the latest block_id).
                let _ = block_id_fr;
            } else if primary_verified {
                stats.primary_only_ok += 1;
            } else if layer_verified {
                stats.layer_only_ok += 1;
            } else {
                stats.both_failed += 1;
                stats.failures.push((next_seqno, "both circuits failed".to_string()));
            }

            last_seen_seqno = next_seqno;
        } else if let Some(next_event_seqno) =
            find_next_event_proof_file(last_seen_event_seqno)
        {
            info!("found event proof seq_no={}", next_event_seqno);
            process_event_proof(next_event_seqno, &key_manager, &state, &mut stats);
            last_seen_event_seqno = next_event_seqno as i64;
        } else {
            // No new proof of either kind — keep polling. Idle-shutdown was
            // removed; the verifier now mirrors the contract and runs
            // forever until SIGINT.
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    // Print summary.
    let elapsed = t_total.elapsed();
    info!("\n=== VERIFIER SUMMARY ===");
    info!("total time:             {:?}", elapsed);
    info!("total proofs received:  {}", stats.total_proofs);
    info!("both verified OK:       {}", stats.both_verified_ok);
    info!("primary only OK:        {}", stats.primary_only_ok);
    info!("layer only OK:          {}", stats.layer_only_ok);
    info!("both failed:            {}", stats.both_failed);
    if !stats.failures.is_empty() {
        info!("failures:");
        for (seq_no, err) in &stats.failures {
            info!("  block {}: {}", seq_no, err);
        }
    }
    info!("");
    info!("event proofs received:  {}", stats.event_total);
    info!("event verified OK:      {}", stats.event_verified_ok);
    info!("event anchor mismatch:  {}", stats.event_anchor_mismatch);
    info!("event proof invalid:    {}", stats.event_proof_invalid);
    if !stats.event_failures.is_empty() {
        info!("event failures:");
        for (seq_no, err) in &stats.event_failures {
            info!("  event {}: {}", seq_no, err);
        }
    }

    Ok(())
}

/// Scan proofs/ for any proof file with seq_no > last_seen.
fn find_next_proof_file(last_seen: u32) -> Option<u32> {
    let dir = match std::fs::read_dir(bridge_prover_lib::paths::proofs_dir()) {
        Ok(d) => d,
        Err(_) => return None,
    };
    let mut candidates: Vec<u32> = dir
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("proof_") && name.ends_with(".json") {
                let num_str = name.trim_start_matches("proof_").trim_end_matches(".json");
                num_str.parse::<u32>().ok()
            } else {
                None
            }
        })
        .filter(|&seq| seq > last_seen)
        .collect();
    candidates.sort();
    candidates.first().copied()
}

fn write_failure(seq_no: u32, error: &str) {
    let result = ipc::VerifyResult {
        block_seq_no: seq_no,
        primary_verified: false,
        layer_verified: false,
        error: Some(error.to_string()),
    };
    if let Err(e) = ipc::write_result(&result) {
        error!("failed to write result for block {}: {}", seq_no, e);
    }
}

// =====================================================================
// BK-set-update bundle scanner + verifier (schema v7 — 16-leaf block-id tree)
// =====================================================================
//
// On local devnet the prover never produces `bkupd_*.json` (the BK set is
// fixed at genesis), so the scanner returns `None` every poll and this
// path stays dormant. On shellnet — once Phase 3 lands the prover side —
// the scanner picks up bk-update bundles as they appear and applies them.
//
// The three checks performed here are exactly the three checks the future
// Solidity `applyBkSetUpdate` will perform:
//   1. ZK attestation against `[block_id, L2, block_seq_no, last_seen]`.
//   2. SHA-256 Merkle binding: `root(L2, L3, H0, H23) == block_id`.
//   3. Monotonicity: `block_seq_no > stored_last_bk_set_update_seq_no`.
// The verifier never sees the pubkey list — by design (the ETH contract
// will not store it, so the daemon must not either).

/// Scan proofs/ for any `bkupd_NNNNNN.json` with seq_no > last_seen.
fn find_next_bk_update_file(last_seen: u32) -> Option<u32> {
    let dir = match std::fs::read_dir(bridge_prover_lib::paths::proofs_dir()) {
        Ok(d) => d,
        Err(_) => return None,
    };
    let mut candidates: Vec<u32> = dir
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            // Must distinguish `bkupd_NNNNNN.json` from `bkupd_result_NNNNNN.json`.
            if name.starts_with("bkupd_")
                && name.ends_with(".json")
                && !name.starts_with("bkupd_result_")
            {
                let num_str = name
                    .trim_start_matches("bkupd_")
                    .trim_end_matches(".json");
                num_str.parse::<u32>().ok()
            } else {
                None
            }
        })
        .filter(|&seq| seq > last_seen)
        .collect();
    candidates.sort();
    candidates.first().copied()
}

fn write_bk_update_failure(seq_no: u32, error: &str) {
    let r = ipc::BkUpdateResult {
        block_seq_no: seq_no,
        attestation_verified: false,
        merkle_verified: false,
        monotonicity_ok: false,
        verify_ok: false,
        error: Some(error.to_string()),
    };
    if let Err(e) = ipc::write_bk_update_result(&r) {
        error!("failed to write bk-update result for block {}: {}", seq_no, e);
    }
}

/// The commitment `AckiNackiBridge` requires for `seq_no`, from the sets this
/// daemon saw retired since it started. `None` for a block at or below
/// `known_from`, the newest rotation applied before the start: the set that
/// signed it was replaced then, and the daemon keeps no copy.
fn expected_bk_set_for(
    retired: &[([u8; 32], u64)],
    current: [u8; 32],
    known_from: u64,
    seq_no: u64,
) -> Option<[u8; 32]> {
    if known_from != 0 && seq_no <= known_from {
        return None;
    }
    Some(bridge_prover_lib::bk_set_history::expected_bk_set(
        retired, current, seq_no,
    ))
}

/// Verify and (on success) apply one bk-update bundle. Mirrors the future
/// Solidity entry point shape — three checks, all-or-nothing apply, state
/// touches only the commitment + the bk-update cursor.
fn process_bk_update_bundle(
    seq_no: u32,
    key_manager: &KeyManager,
    state: &mut BridgeState,
    last_seen_bk_update_seqno: &mut u32,
    retired_bk_sets: &mut Vec<([u8; 32], u64)>,
    state_file: &str,
) {
    info!("found bk-update bundle for seq_no={}", seq_no);

    let req = match ipc::read_bk_update_request(seq_no) {
        Ok(r) => r,
        Err(e) => {
            error!("bk-update {}: failed to read file: {}", seq_no, e);
            write_bk_update_failure(seq_no, &format!("read error: {}", e));
            *last_seen_bk_update_seqno = seq_no;
            return;
        }
    };

    // Decode the open payload first — it's cheap and the result file is
    // most useful when the parse failure pinpoints which field was malformed.
    let l2 = match decode_hash32(&req.old_bk_set_poseidon_hash_hex, "old_bk_set_poseidon_hash") {
        Ok(b) => b,
        Err(msg) => return finalize_bk_update_failure(seq_no, &msg, last_seen_bk_update_seqno),
    };
    let l3 = match decode_hash32(&req.new_bk_set_poseidon_hash_hex, "new_bk_set_poseidon_hash") {
        Ok(b) => b,
        Err(msg) => return finalize_bk_update_failure(seq_no, &msg, last_seen_bk_update_seqno),
    };
    let h01 = match decode_hash32(&req.merkle_sibling_h01_hex, "merkle_sibling_h01") {
        Ok(b) => b,
        Err(msg) => return finalize_bk_update_failure(seq_no, &msg, last_seen_bk_update_seqno),
    };
    let h4_7 = match decode_hash32(&req.merkle_sibling_h4_7_hex, "merkle_sibling_h4_7") {
        Ok(b) => b,
        Err(msg) => return finalize_bk_update_failure(seq_no, &msg, last_seen_bk_update_seqno),
    };
    let h8_15 = match decode_hash32(&req.merkle_sibling_h8_15_hex, "merkle_sibling_h8_15") {
        Ok(b) => b,
        Err(msg) => return finalize_bk_update_failure(seq_no, &msg, last_seen_bk_update_seqno),
    };
    // Schema v6: `block_id_hex` carries the raw 32-byte BE chain hash — the
    // same value the SHA-256 Merkle open compares against and the same value
    // the on-chain `applyBkSetUpdate` receives as `uint256 blockId`. The Fr
    // public instance is derived on demand via the inner-product fold
    // (matches Circuit 1's `compute_block_id_fr` and Yul
    // `mod(calldataload, f_q)`), so both the SHPLONK check and the SHA
    // Merkle check are anchored to the same 256-bit source of truth.
    let block_id_bytes = match decode_hash32(&req.block_id_hex, "block_id") {
        Ok(b) => b,
        Err(msg) => return finalize_bk_update_failure(seq_no, &msg, last_seen_bk_update_seqno),
    };
    let block_id_fr = ipc::fold_hash_be_to_fr(&block_id_bytes);

    // (1) Attestation. L2 in the bundle MUST match the verifier's stored
    // commitment — this is what authorises the update.
    let attestation_verified = if l2 != state.stored_bk_set_commitment {
        warn!(
            "bk-update {}: L2 {} != stored commitment {} — attestation rejected without circuit run",
            seq_no,
            hex::encode(l2),
            hex::encode(state.stored_bk_set_commitment),
        );
        false
    } else {
        let bk_set_hash_fr = match ipc::fr_from_hex(&req.old_bk_set_poseidon_hash_hex) {
            Ok(fr) => fr,
            Err(e) => {
                return finalize_bk_update_failure(
                    seq_no,
                    &format!("L2 hex not decodable as Fr: {e}"),
                    last_seen_bk_update_seqno,
                )
            }
        };
        let attestation_proof_bytes = match hex::decode(&req.attestation_proof_hex) {
            Ok(b) => b,
            Err(e) => {
                return finalize_bk_update_failure(
                    seq_no,
                    &format!("invalid attestation_proof_hex: {e}"),
                    last_seen_bk_update_seqno,
                )
            }
        };
        let public_instances = vec![
            block_id_fr,
            bk_set_hash_fr,
            Fr::from(req.block_seq_no as u64),
            Fr::from(req.last_seen_bk_update_seqno as u64),
        ];
        match req.attestation_circuit {
            ipc::AttestationCircuit::Primary => verifier::verify_primary_proof(
                key_manager,
                &attestation_proof_bytes,
                &public_instances,
            ),
            ipc::AttestationCircuit::Fallback => verifier::verify_fallback_proof(
                key_manager,
                &attestation_proof_bytes,
                &public_instances,
            ),
        }
    };

    // (2) Open SHA-256 Merkle over the 16-leaf depth-4 block-id tree, folded
    // by the same helper `AckiNackiBridge.applyBkSetUpdate` mirrors on-chain.
    // Compared against the raw 32-byte chain block hash carried in
    // `block_id_hex` (schema v6+ semantics = `uint256(bytes32(blockId))`).
    // The Fr public instance the Circuit 1a/1b proof binds is derived from
    // exactly these same bytes via the inner-product fold above, so a
    // separate `block_id_hash ↔ block_id_fr` consistency check is no longer
    // needed — the two used to diverge only because the pre-v6 wire format
    // carried both a lossy Fr repr and a raw hash as independent fields.
    let root_calc = block_id_tree::fold_l2_l3_open(&l2, &l3, &[h01, h4_7, h8_15]);
    let merkle_verified = root_calc == block_id_bytes;
    if !merkle_verified {
        warn!(
            "bk-update {}: Merkle root mismatch — computed {} vs block_id {}",
            seq_no,
            hex::encode(root_calc),
            hex::encode(block_id_bytes),
        );
    }

    // (3) Monotonicity. Matches `BridgeState::apply_bk_set_update` precondition.
    let monotonicity_ok = (req.block_seq_no as u64) > state.stored_last_bk_set_update_seq_no;
    if !monotonicity_ok {
        warn!(
            "bk-update {}: not monotone (last applied = {})",
            seq_no, state.stored_last_bk_set_update_seq_no
        );
    }

    let verify_ok = attestation_verified && merkle_verified && monotonicity_ok;
    if verify_ok {
        // Snapshot the outgoing commitment BEFORE rotating. Matches
        // `AckiNackiBridge.applyBkSetUpdate`, which retires the current set
        // with the rotation block before overwriting it. The selector at
        // bundle-verify time reads it back for the blocks it signed.
        let prev_snapshot = state.stored_bk_set_commitment;
        if let Err(e) = state.apply_bk_set_update(l2, l3, req.block_seq_no as u64) {
            // apply_bk_set_update re-checks the preconditions; if it
            // disagrees with what we just verified, something is racing
            // with us. Refuse to advance and surface the error.
            error!("bk-update {}: apply_bk_set_update failed: {}", seq_no, e);
            let r = ipc::BkUpdateResult {
                block_seq_no: seq_no,
                attestation_verified,
                merkle_verified,
                monotonicity_ok,
                verify_ok: false,
                error: Some(format!("apply failed: {e}")),
            };
            let _ = ipc::write_bk_update_result(&r);
            *last_seen_bk_update_seqno = seq_no;
            return;
        }
        // Rotation succeeded — publish the snapshot to the local mirror.
        // Done AFTER `apply_bk_set_update` succeeds so a rejected apply
        // (racing precondition failure) leaves the mirror untouched.
        retired_bk_sets.push((prev_snapshot, req.block_seq_no as u64));
        if let Err(e) = state.save(state_file) {
            error!("bk-update {}: state save failed: {}", seq_no, e);
        } else {
            info!(
                "bk-update {}: APPLIED — stored_bk_set_commitment now {}, retired {}, stored_last_bk_set_update_seq_no={}",
                seq_no,
                hex::encode(state.stored_bk_set_commitment),
                hex::encode(prev_snapshot),
                state.stored_last_bk_set_update_seq_no,
            );
        }
    } else {
        warn!(
            "bk-update {}: REJECTED (attestation={}, merkle={}, monotone={})",
            seq_no, attestation_verified, merkle_verified, monotonicity_ok
        );
    }

    let r = ipc::BkUpdateResult {
        block_seq_no: seq_no,
        attestation_verified,
        merkle_verified,
        monotonicity_ok,
        verify_ok,
        error: if verify_ok {
            None
        } else {
            Some(format!(
                "attestation={}, merkle={}, monotone={}",
                attestation_verified, merkle_verified, monotonicity_ok
            ))
        },
    };
    if let Err(e) = ipc::write_bk_update_result(&r) {
        error!("bk-update {}: failed to write result file: {}", seq_no, e);
    }
    *last_seen_bk_update_seqno = seq_no;
}

/// Decode a 32-byte hex string into a fixed-size array, with a descriptive
/// error message on failure.
fn decode_hash32(hex_str: &str, field: &str) -> Result<[u8; 32], String> {
    let bytes = hex::decode(hex_str).map_err(|e| format!("invalid {field}: {e}"))?;
    if bytes.len() != 32 {
        return Err(format!(
            "invalid {field}: expected 32 bytes, got {}",
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Helper for the early-return arms of `process_bk_update_bundle`. Records
/// the failure result file and advances the cursor so the next poll picks
/// up the following bundle instead of looping on this one.
fn finalize_bk_update_failure(seq_no: u32, msg: &str, last_seen: &mut u32) {
    error!("bk-update {}: {}", seq_no, msg);
    write_bk_update_failure(seq_no, msg);
    *last_seen = seq_no;
}

// =====================================================================
// Circuit 4 (event proof) verification
// =====================================================================
//
// The verifier daemon models the Ethereum bridge contract. Circuit 4
// publishes exactly 12 public instances:
//   [token_id, amount, recipient_hi, recipient_lo, dst_chain_id,
//    sender_acc_fr, dapp_fr, acc_fr, nullifier, final_root, anchor_layer,
//    dst_bridge]
// Slot 9, `final_root`, is the single Poseidon root the prover committed
// to; slot 10 is the 1-indexed layer whose window the contract scans.
// Slot 11, `dst_bridge`, is the EVM bridge the event names; only the
// contract checks it, against its own address.

//
// Acceptance gate: the daemon does an off-circuit membership check —
// `final_root` must appear in the window named by `anchor_layer`
// (`1..=MAX_LAYERS`), matching `AckiNackiBridge._isKnownLayerAnchor`.
//
// TBD: the daemon does not yet enforce a `proven[]` map against the
// `nullifier` slot (replay protection), and `recipient_{hi,lo}` are not
// yet bound to the on-chain `msg.sender`.

/// On-disk schema for `proof_event_NNNNNN.json` produced by
/// `bridge-event-prove`. Kept private (`Deserialize`-only) here so the
/// daemon does not couple to the prover binary's full output schema.
#[derive(Deserialize)]
struct EventProofFile {
    /// Bumped by the prover whenever the file shape changes; the daemon
    /// hard-fails on a mismatch so the orchestrator notices the drift.
    schema_version: u32,
    seq_no: u32,
    proof_hex: String,
    public_instances_hex: Vec<String>,
    /// Prover-side self-verify outcome — informational; the daemon's own
    /// verify is the actual acceptance gate.
    self_verified: bool,
}

const EVENT_PROOF_INPUT_SCHEMA_VERSION: u32 = 1;
const EVENT_PROOF_RESULT_SCHEMA_VERSION: u32 = 1;

/// Result written next to the input as `proof_event_NNNNNN.result.json`.
/// Schema is independent of the input — bump independently if the result
/// shape evolves.
#[derive(Serialize)]
struct EventProofResult<'a> {
    schema_version: u32,
    seq_no: u32,
    /// Final accept/reject. `verified == anchor_matched && proof_valid`.
    verified: bool,
    /// Whether the proof's `final_root` (public instance slot 9) was found
    /// in the window named by `anchor_layer` (slot 10).
    anchor_matched: bool,
    /// Whether the halo2 verifier accepted the proof against the event
    /// VK and the supplied public instances. Not run if anchor mismatched.
    proof_valid: bool,
    /// Prover-side self-verify outcome — passed through for forensics.
    prover_self_verified: bool,
    /// Daemon's `stored_last_seen_block_height` at the moment of verify —
    /// the equivalent of the contract's `storedLastSeenBlockHeight` snapshot.
    verified_at_block_height: u64,
    /// Daemon's `stored_last_seen_block_seq_no` at the moment of verify.
    verified_at_block_seq_no: u64,
    /// Echo of the public-instance hex passed in, so a downstream consumer
    /// (the Python orchestrator) can assert exact pass-through.
    event_public_instances_hex: &'a [String],
    error: Option<String>,
}

fn event_result_file_path(seq_no: u32) -> std::path::PathBuf {
    bridge_prover_lib::paths::proofs_dir()
        .join(format!("proof_event_{:06}.result.json", seq_no))
}

/// Scan `proofs/` for any `proof_event_NNNNNN.json` with seq_no > last_seen.
/// Returns the lowest unseen seq_no, or `None` if nothing new.
fn find_next_event_proof_file(last_seen: i64) -> Option<u32> {
    let dir = match std::fs::read_dir(bridge_prover_lib::paths::proofs_dir()) {
        Ok(d) => d,
        Err(_) => return None,
    };
    let mut candidates: Vec<u32> = dir
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            // Match `proof_event_NNNNNN.json` exactly — NOT
            // `proof_event_NNNNNN.result.json` (the daemon's own output).
            if name.starts_with("proof_event_") && name.ends_with(".json")
                && !name.ends_with(".result.json")
            {
                let num_str = name
                    .trim_start_matches("proof_event_")
                    .trim_end_matches(".json");
                num_str.parse::<u32>().ok()
            } else {
                None
            }
        })
        .filter(|&seq| (seq as i64) > last_seen)
        .collect();
    candidates.sort();
    candidates.first().copied()
}

/// Verify a single event proof file and write its `.result.json` sibling.
/// All failures are non-fatal — they're recorded in `stats` and in the
/// on-disk result file so the orchestrator can diagnose.
fn process_event_proof(
    seq_no: u32,
    key_manager: &KeyManager,
    state: &BridgeState,
    stats: &mut Stats,
) {
    stats.event_total += 1;
    let t_start = Instant::now();

    // ---- Load and parse the input file ----
    let path = bridge_prover_lib::paths::proofs_dir()
        .join(format!("proof_event_{:06}.json", seq_no))
        .to_string_lossy()
        .into_owned();
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("read error: {}", e);
            error!("event {}: {}", seq_no, msg);
            write_event_failure(seq_no, &[], false, state, &msg);
            stats.event_proof_invalid += 1;
            stats.event_failures.push((seq_no, msg));
            return;
        }
    };
    let file: EventProofFile = match serde_json::from_str(&raw) {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("parse error: {}", e);
            error!("event {}: {}", seq_no, msg);
            write_event_failure(seq_no, &[], false, state, &msg);
            stats.event_proof_invalid += 1;
            stats.event_failures.push((seq_no, msg));
            return;
        }
    };
    if file.schema_version != EVENT_PROOF_INPUT_SCHEMA_VERSION {
        let msg = format!(
            "schema mismatch: file v{} != daemon v{}",
            file.schema_version, EVENT_PROOF_INPUT_SCHEMA_VERSION
        );
        error!("event {}: {}", seq_no, msg);
        write_event_failure(seq_no, &file.public_instances_hex, file.self_verified, state, &msg);
        stats.event_proof_invalid += 1;
        stats.event_failures.push((seq_no, msg));
        return;
    }
    if file.seq_no != seq_no {
        warn!(
            "event {}: file's internal seq_no={} disagrees with filename — using filename",
            seq_no, file.seq_no
        );
    }

    // ---- Decode proof bytes + public instances ----
    let proof_bytes = match hex::decode(&file.proof_hex) {
        Ok(b) => b,
        Err(e) => {
            let msg = format!("invalid proof_hex: {}", e);
            error!("event {}: {}", seq_no, msg);
            write_event_failure(seq_no, &file.public_instances_hex, file.self_verified, state, &msg);
            stats.event_proof_invalid += 1;
            stats.event_failures.push((seq_no, msg));
            return;
        }
    };

    // Public instance layout (per `event_verifier.rs`):
    //   [token_id, amount, recipient_hi, recipient_lo, dst_chain_id,
    //    sender_acc_fr, dapp_fr, acc_fr, nullifier, final_root, anchor_layer,
    //    dst_bridge]
    let expected_num_instances = 12;
    if file.public_instances_hex.len() != expected_num_instances {
        let msg = format!(
            "expected {} public instances, got {}",
            expected_num_instances,
            file.public_instances_hex.len()
        );
        error!("event {}: {}", seq_no, msg);
        write_event_failure(seq_no, &file.public_instances_hex, file.self_verified, state, &msg);
        stats.event_proof_invalid += 1;
        stats.event_failures.push((seq_no, msg));
        return;
    }
    let mut instances: Vec<Fr> = Vec::with_capacity(expected_num_instances);
    for (i, h) in file.public_instances_hex.iter().enumerate() {
        match ipc::fr_from_hex(h) {
            Ok(fr) => instances.push(fr),
            Err(e) => {
                let msg = format!("instance[{}] decode error: {}", i, e);
                error!("event {}: {}", seq_no, msg);
                write_event_failure(seq_no, &file.public_instances_hex, file.self_verified, state, &msg);
                stats.event_proof_invalid += 1;
                stats.event_failures.push((seq_no, msg));
                return;
            }
        }
    }

    // ---- Anchor check (the "current bridge state" gate) ----
    //
    // `final_root` (slot 9) must sit in the window named by 1-indexed
    // `anchor_layer` (slot 10). Mirrors
    // `AckiNackiBridge._isKnownLayerAnchor`.
    let layer_repr: [u8; 32] = instances[10].to_repr();
    let layer_canonical = layer_repr[1..].iter().all(|&b| b == 0);
    let layer = layer_repr[0];
    let final_root_bytes: [u8; 32] = instances[9].to_repr();
    let anchor_matched = layer_canonical
        && (1..=MAX_LAYERS as u8).contains(&layer)
        && state
            .window(layer)
            .iter_chronological()
            .any(|(h, _)| h == final_root_bytes);
    if !anchor_matched {
        let msg = format!(
            "anchor mismatch — final_root {} not found in layer {} window",
            hex::encode(final_root_bytes),
            layer,
        );
        warn!("event {}: {}", seq_no, msg);
        let result = EventProofResult {
            schema_version: EVENT_PROOF_RESULT_SCHEMA_VERSION,
            seq_no,
            verified: false,
            anchor_matched: false,
            proof_valid: false,
            prover_self_verified: file.self_verified,
            verified_at_block_height: state.stored_last_seen_block_height,
            verified_at_block_seq_no: state.stored_last_seen_block_seq_no,
            event_public_instances_hex: &file.public_instances_hex,
            error: Some(msg.clone()),
        };
        if let Err(e) = write_event_result(&result) {
            error!("event {}: failed to write result file: {}", seq_no, e);
        }
        stats.event_anchor_mismatch += 1;
        stats.event_failures.push((seq_no, msg));
        return;
    }

    // ---- Cryptographic verification ----
    let t_verify = Instant::now();
    let proof_valid = event_verifier::verify_event_proof(&key_manager.event, &proof_bytes, &instances);
    let verify_elapsed = t_verify.elapsed();
    info!(
        "event {}: Circuit 4 {} ({:?}) | total {:?}",
        seq_no,
        if proof_valid { "VERIFIED" } else { "FAILED" },
        verify_elapsed,
        t_start.elapsed(),
    );

    let result = EventProofResult {
        schema_version: EVENT_PROOF_RESULT_SCHEMA_VERSION,
        seq_no,
        verified: proof_valid,
        anchor_matched: true,
        proof_valid,
        prover_self_verified: file.self_verified,
        verified_at_block_height: state.stored_last_seen_block_height,
        verified_at_block_seq_no: state.stored_last_seen_block_seq_no,
        event_public_instances_hex: &file.public_instances_hex,
        error: if proof_valid {
            None
        } else {
            Some("halo2 verify_proof rejected the Circuit 4 proof".to_string())
        },
    };
    if let Err(e) = write_event_result(&result) {
        error!("event {}: failed to write result file: {}", seq_no, e);
    }

    if proof_valid {
        stats.event_verified_ok += 1;
    } else {
        stats.event_proof_invalid += 1;
        stats.event_failures.push((seq_no, "proof rejected".to_string()));
    }
}

fn write_event_result(result: &EventProofResult<'_>) -> anyhow::Result<()> {
    let path = event_result_file_path(result.seq_no);
    let json = serde_json::to_string_pretty(result)?;
    std::fs::write(&path, json)?;
    Ok(())
}

/// Helper used by every early-return path above to emit a uniform failure
/// result. Keeps the various error branches from diverging in shape.
fn write_event_failure(
    seq_no: u32,
    public_instances_hex: &[String],
    prover_self_verified: bool,
    state: &BridgeState,
    error: &str,
) {
    let result = EventProofResult {
        schema_version: EVENT_PROOF_RESULT_SCHEMA_VERSION,
        seq_no,
        verified: false,
        anchor_matched: false,
        proof_valid: false,
        prover_self_verified,
        verified_at_block_height: state.stored_last_seen_block_height,
        verified_at_block_seq_no: state.stored_last_seen_block_seq_no,
        event_public_instances_hex: public_instances_hex,
        error: Some(error.to_string()),
    };
    if let Err(e) = write_event_result(&result) {
        error!("event {}: failed to write failure result: {}", seq_no, e);
    }
}

#[cfg(test)]
mod tests {
    use super::expected_bk_set_for;

    const S0: [u8; 32] = [0; 32];
    const S1: [u8; 32] = [1; 32];
    const S2: [u8; 32] = [2; 32];
    const S3: [u8; 32] = [3; 32];

    /// Three rotations seen since a fresh start: each block takes the set
    /// that signed it, as the contract picks it.
    #[test]
    fn each_block_takes_the_set_that_signed_it() {
        let retired = [(S0, 100), (S1, 200), (S2, 300)];
        for (seq_no, want) in [(1, S0), (100, S0), (101, S1), (200, S1), (201, S2), (301, S3)] {
            assert_eq!(
                expected_bk_set_for(&retired, S3, 0, seq_no),
                Some(want),
                "seq_no {seq_no}"
            );
        }
    }

    /// After a restart the sets replaced before it are unknown: a block at
    /// or below the newest rotation then is refused, not checked against the
    /// current set. Rotations seen since still select as usual.
    #[test]
    fn a_restart_refuses_blocks_below_the_rotations_it_did_not_see() {
        assert_eq!(expected_bk_set_for(&[], S1, 100, 50), None);
        assert_eq!(expected_bk_set_for(&[], S1, 100, 100), None);
        assert_eq!(expected_bk_set_for(&[], S1, 100, 101), Some(S1));
        let retired = [(S1, 200)];
        assert_eq!(expected_bk_set_for(&retired, S2, 100, 100), None);
        assert_eq!(expected_bk_set_for(&retired, S2, 100, 150), Some(S1));
        assert_eq!(expected_bk_set_for(&retired, S2, 100, 201), Some(S2));
    }
}
