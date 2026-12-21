//! M5 — emit the **production** light-client "step" `VkBlob` + a sample proof +
//! public-inputs triple, keyed on the **Hermez** KZG ceremony, and self-verify
//! it through the EXACT read + verify path the AN `ZKHALO2VERIFYWITHVK` opcode
//! runs.
//!
//! ## Why Hermez, not the chain ceremony
//!
//! Since 2026-07-23 the `ZKHALO2VERIFYWITHVK` opcode
//! (`tvm-sdk/tvm_vm/src/executor/zk_halo2_utils.rs::KZG_S_G2_BYTES`) is keyed
//! on the **Hermez Perpetual Powers of Tau** `[s]·G2` (`92 8f af b3 …`, valid
//! for any K ≤ 28). A KZG verifier only checks openings against `[s]·G2`, and
//! the VK's fixed / permutation commitments are `Σ cᵢ·[τ^i]G1` — both are
//! ceremony (τ) specific. So a VkBlob + proof the opcode will accept MUST be
//! keyed on the Hermez SRS. The legacy Dark DEX `ZKHALO2VERIFY`
//! (`DARK_DEX_KZG_S_G2_BYTES`, `c6 02 8a cf …`) still uses the chain ceremony —
//! irrelevant here.
//!
//! ## What this emits (`out/step_vkblob/`)
//!
//! - `step_vk_blob.bin`          — **Base v1** `VkBlob` (magic `VKBLOB\0\0`,
//!   version 1, transcript Blake2b, shape Base, `BaseCircuitParams` JSON +
//!   `VerifyingKey::write(RawBytes)`). This is the mature wire the opcode reads
//!   TODAY (Dark DEX / fallback) — the step is a `BaseCircuitBuilder`, so Base
//!   v1 applies directly (no v2/RLC fork-bump dependency).
//! - `step_base_circuit_params.json` — the carried config, for reference.
//! - `step_public_inputs.bin`    — `STEP_INSTANCE_LEN × 32` LE `Fr` (the
//!   opcode's `public_inputs_cell` payload).
//! - `step_proof_blake2b.bin`    — raw SHPLONK proof bytes (the `proof_cell`).
//!
//! ## Opcode-faithful self-check
//!
//! After emitting, this reparses the blob and runs, byte-for-byte, the opcode's
//! Base branch:
//!   `VerifyingKey::read::<_, BaseCircuitBuilder<Fr>>(RawBytes, base_params)`
//! then `verify_proof::<KZG, VerifierSHPLONK, Blake2bRead, SingleStrategy>`
//! against `srs.verifier_params()`. Because the SRS is the Hermez ceremony, its
//! `(g[0], g2, s_g2)` are the same points the opcode rebuilds its params from
//! (`build_shared_kzg_params`), so a PASS here is a faithful proxy for on-AN
//! acceptance. The VK bytes are also asserted byte-stable across a read→write.
//!
//! ## Run (n14)
//!
//! ```bash
//! # 1. Fetch the Hermez k=19 raw SRS (~67 MB) into data/:
//! mkdir -p data && \
//!   wget -O data/kzg_params_19.srs \
//!   https://trusted-setup-halo2kzg.s3.eu-central-1.amazonaws.com/hermez-raw-19
//! # 2. Emit + self-verify (heavy: ~9 min, ~42 GB RSS at k=19):
//! cargo run --release --example export_step_vk_blob
//! ```
//!
//! Overridable via env: `STEP_SRS_PATH` (default `data/kzg_params_19.srs`),
//! `STEP_OUT_DIR` (default `out/step_vkblob`).
//!
//! ## The proving key, generated once
//!
//! The key belongs to the circuit, not to the update it proves, and keygen is
//! two thirds of a run (k=19 on 24 cores: `keygen_vk` 132 s, `keygen_pk` 90 s,
//! `prove` 126 s). Every run keeps it: the key lives in `STEP_KEY_DIR`, or in
//! `step-key/` next to the SRS when that is unset. A run that finds no key
//! there generates it, stores it and proves; every later run reads it and
//! only proves. `STEP_KEYGEN_ONLY=1` stops after the key is in place, without
//! proving.
//!
//! The key is stored with the SHA-256 of the binary that generated it. A key
//! another build generated is replaced, never used: after a prover upgrade
//! that changes the step circuit, the old key still passes the self-check
//! below against its own VK, and the light client would refuse every step.
//!
//! Runs share the key directory: a lock file there makes a run that has to
//! generate the key do it alone, while the others wait and then read it.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::Instant,
};

use eth_light_client_prover::{
    committee::{PUBKEYS_PER_SHARD, SYNC_COMMITTEE_SIZE},
    live_witness::{
        step_witness_from_beacon_with_params, synthetic_step_witness, update_headers, ChainParams,
    },
    rotate::{commit_sync_committee_2level, new_committee_hasher},
    step::{verify_step, StepWitness, STEP_INSTANCE_LEN},
};
use gosh_sha256_chip::Sha256Chip;
use halo2_base::{
    gates::{
        circuit::{builder::BaseCircuitBuilder, BaseCircuitParams, CircuitBuilderStage},
        GateChip, RangeChip,
    },
    halo2_proofs::{
        halo2curves::{
            bn256::{Bn256, Fr, G1Affine},
            ff::PrimeField,
            serde::SerdeObject,
        },
        plonk::{keygen_pk, keygen_vk, verify_proof, ProvingKey, VerifyingKey},
        poly::{
            commitment::{Params, ParamsProver},
            kzg::{
                commitment::{KZGCommitmentScheme, ParamsKZG},
                multiopen::VerifierSHPLONK,
                strategy::SingleStrategy,
            },
        },
        transcript::{Blake2bRead, Challenge255, TranscriptReadBuffer},
        SerdeFormat,
    },
    utils::testing::gen_proof_with_instances,
};

const FIXTURE: &str = include_str!("../fixtures/mainnet/finality_update.json");

/// Frozen `VkBlob` magic (see
/// `crates/bridge-snark-utils/src/halo2_tvm_bundle.rs`).
const VK_BLOB_MAGIC: &[u8; 8] = b"VKBLOB\x00\x00";
/// Hermez `[s]·G2` raw-bytes head — the ceremony the opcode embeds.
const HERMEZ_SG2_HEAD: [u8; 4] = [0x92, 0x8f, 0xaf, 0xb3];

const K: u32 = 19;
const LOOKUP_BITS: usize = 18;

// ---------------------------------------------------------------------------
// Fixture → StepWitness.
// The VK is witness-independent (its shape depends only on the constraint
// system), so the synthetic-committee witness yields the production VK; the
// emitted proof is a valid sample over that witness.
// ---------------------------------------------------------------------------

fn fixture_json() -> anyhow::Result<String> {
    match std::env::var("FINALITY_UPDATE_PATH") {
        Ok(p) => Ok(std::fs::read_to_string(&p)?),
        Err(_) => Ok(FIXTURE.to_string()),
    }
}

fn build_witness() -> anyhow::Result<StepWitness> {
    let finality = fixture_json()?;
    // Signing domain: `BEACON_FORK_VERSION` + `BEACON_GENESIS_VALIDATORS_ROOT`
    // (the relayer fills them from the beacon node), default mainnet Fulu.
    // Witness-only, so the VK below is the same for every network.
    let params = ChainParams::from_env()?;
    println!("Signing domain: {}", params.label());
    if let Ok(p) = std::env::var("COMMITTEE_JSON_PATH").or_else(|_| std::env::var("BOOTSTRAP_PATH"))
    {
        let committee = std::fs::read_to_string(&p)?;
        return step_witness_from_beacon_with_params(&finality, &committee, &params);
    }
    eprintln!(
        "WARN: COMMITTEE_JSON_PATH/BOOTSTRAP_PATH unset — synthetic 512-committee (VK emit only, \
         not chain-valid)"
    );
    Ok(synthetic_step_witness(
        update_headers(&finality, params.gloas_fork_slot)?,
        &params,
    ))
}

// ---------------------------------------------------------------------------
// Base v1 VkBlob writer (byte-identical to bridge-snark-utils'
// `VkBlob::from_native(..).to_bytes()` for the Base shape).
// ---------------------------------------------------------------------------

fn write_chunk(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn encode_base_v1_vkblob(config: &BaseCircuitParams, vk: &VerifyingKey<G1Affine>) -> Vec<u8> {
    let mut vk_bytes = Vec::new();
    vk.write(&mut vk_bytes, SerdeFormat::RawBytes)
        .expect("VerifyingKey::write(RawBytes)");
    let cfg_json = serde_json::to_vec(config).expect("serialise BaseCircuitParams");

    let mut out = Vec::new();
    out.extend_from_slice(VK_BLOB_MAGIC);
    out.push(1); // version = 1 (Base, frozen)
    out.push(0); // transcript_kind = 0 (Blake2b)
    out.push(0); // circuit_shape = 0 (Base; reserved 0 in v1)
    out.extend_from_slice(&[0u8; 5]); // reserved
    write_chunk(&mut out, &cfg_json);
    write_chunk(&mut out, &vk_bytes);
    out
}

/// Reparse a Base v1 VkBlob → (BaseCircuitParams, vk_bytes). Mirrors the header
/// checks in `VkBlob::read` for the Base branch.
fn parse_base_v1_vkblob(bytes: &[u8]) -> (BaseCircuitParams, Vec<u8>) {
    assert!(bytes.len() >= 16, "VkBlob too short");
    assert_eq!(&bytes[0..8], VK_BLOB_MAGIC, "VkBlob magic mismatch");
    assert_eq!(bytes[8], 1, "expected v1 (Base)");
    assert_eq!(bytes[9], 0, "expected Blake2b transcript");
    assert_eq!(bytes[10], 0, "v1 shape byte must be reserved 0");
    let mut off = 16;
    let cfg_len = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
    off += 4;
    let cfg: BaseCircuitParams = serde_json::from_slice(&bytes[off..off + cfg_len]).unwrap();
    off += cfg_len;
    let vk_len = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
    off += 4;
    let vk_bytes = bytes[off..off + vk_len].to_vec();
    (cfg, vk_bytes)
}

/// The files of a stored key in `STEP_KEY_DIR`; the proving key is written
/// last, so its presence means the rest is there.
const KEY_CONFIG_FILE: &str = "step_base_circuit_params.json";
const KEY_BREAK_POINTS_FILE: &str = "step_break_points.json";
const KEY_VK_BLOB_FILE: &str = "step_vk_blob.bin";
const KEY_PK_FILE: &str = "step_pk.bin";
/// SHA-256 of the binary that generated the stored key.
const KEY_BUILD_FILE: &str = "step_prover_build.sha256";
/// Held shared while a run reads the key, exclusive while one generates it.
const KEY_LOCK_FILE: &str = "step_key.lock";

/// SHA-256 of this binary: what a stored key is tied to.
fn this_build() -> anyhow::Result<String> {
    Ok(sha256_hex(&fs::read(std::env::current_exe()?)?))
}

/// Where the proving key lives: `STEP_KEY_DIR`, else `step-key/` in the
/// directory of the SRS.
fn key_dir(srs_path: &str) -> PathBuf {
    match std::env::var_os("STEP_KEY_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(srs_path)
            .parent()
            .unwrap_or(Path::new(""))
            .join("step-key"),
    }
}

/// The build that generated the key in `dir`, when one is recorded.
fn stored_build(dir: &Path) -> Option<String> {
    let stored = fs::read_to_string(dir.join(KEY_BUILD_FILE)).ok()?;
    Some(stored.trim().to_string()).filter(|s| !s.is_empty())
}

/// Whether `dir` holds a whole key that `build` generated.
fn key_is_current(dir: &Path, build: &str) -> bool {
    dir.join(KEY_PK_FILE).is_file() && stored_build(dir).as_deref() == Some(build)
}

/// The lock file of the key directory, created with the directory.
fn open_key_lock(dir: &Path) -> anyhow::Result<fs::File> {
    fs::create_dir_all(dir)?;
    Ok(fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(KEY_LOCK_FILE))?)
}

/// Writes `bytes` to `dir/name` through a temporary file, so a run killed
/// half-way leaves no partial file under the final name.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, dir.join(name))?;
    Ok(())
}

fn store_key(
    dir: &Path,
    config: &BaseCircuitParams,
    break_points: &[Vec<usize>],
    vk_blob: &[u8],
    pk: &ProvingKey<G1Affine>,
    build: &str,
) -> anyhow::Result<()> {
    fs::create_dir_all(dir)?;
    // The old key goes first: a run killed after the new config is written
    // must not leave it next to the old key, which would then read as whole.
    match fs::remove_file(dir.join(KEY_PK_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {},
    }
    write_atomic(dir, KEY_CONFIG_FILE, &serde_json::to_vec_pretty(config)?)?;
    write_atomic(dir, KEY_BUILD_FILE, build.as_bytes())?;
    write_atomic(
        dir,
        KEY_BREAK_POINTS_FILE,
        &serde_json::to_vec(break_points)?,
    )?;
    write_atomic(dir, KEY_VK_BLOB_FILE, vk_blob)?;
    // Streamed: the key is gigabytes, and keygen's peak is still in memory.
    let tmp = dir.join(format!("{KEY_PK_FILE}.tmp"));
    let mut out = std::io::BufWriter::new(fs::File::create(&tmp)?);
    pk.write(&mut out, SerdeFormat::RawBytesUnchecked)?;
    out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    fs::rename(&tmp, dir.join(KEY_PK_FILE))?;
    Ok(())
}

fn load_key(
    dir: &Path,
) -> anyhow::Result<(BaseCircuitParams, Vec<Vec<usize>>, ProvingKey<G1Affine>)> {
    let config: BaseCircuitParams = serde_json::from_slice(&fs::read(dir.join(KEY_CONFIG_FILE))?)?;
    let break_points = serde_json::from_slice(&fs::read(dir.join(KEY_BREAK_POINTS_FILE))?)?;
    let mut reader = std::io::BufReader::new(fs::File::open(dir.join(KEY_PK_FILE))?);
    let pk = ProvingKey::<G1Affine>::read::<_, BaseCircuitBuilder<Fr>>(
        &mut reader,
        SerdeFormat::RawBytesUnchecked,
        config.clone(),
    )?;
    Ok((config, break_points, pk))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

// Compute the same Poseidon commitment used by step and rotate. The
// witness-only context evaluates the gadget without loading an SRS or
// generating a proof.
fn print_committee_commitment() -> anyhow::Result<()> {
    const PUBKEY_BYTES: usize = SYNC_COMMITTEE_SIZE * 48;
    const INPUT_BYTES: usize = PUBKEY_BYTES + 48;
    let mut bytes = Vec::with_capacity(INPUT_BYTES);
    io::stdin()
        .lock()
        .take((INPUT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() == INPUT_BYTES,
        "expected 512 pubkeys and one aggregate pubkey"
    );
    let mut builder = BaseCircuitBuilder::<Fr>::new(true);
    let ctx = builder.main(0);
    let gate = GateChip::<Fr>::default();
    let hasher = new_committee_hasher(ctx, &gate);
    let assigned: Vec<_> = bytes
        .into_iter()
        .map(|byte| ctx.load_witness(Fr::from(u64::from(byte))))
        .collect();
    let (keys, aggregate) = assigned.split_at(PUBKEY_BYTES);
    let commitment =
        commit_sync_committee_2level(&hasher, ctx, &gate, keys, aggregate, PUBKEYS_PER_SHARD);
    let mut word = commitment.value().to_repr();
    word.as_mut().reverse();
    println!("0x{}", hex::encode(word));
    Ok(())
}

fn main() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--committee-commitment") {
        return print_committee_commitment();
    }
    println!("=== M5: export production step VkBlob (Hermez k={K}) ===\n");

    let srs_path =
        std::env::var("STEP_SRS_PATH").unwrap_or_else(|_| "data/kzg_params_19.srs".to_string());
    let out_dir = std::env::var("STEP_OUT_DIR").unwrap_or_else(|_| "out/step_vkblob".to_string());
    fs::create_dir_all(&out_dir)?;

    // ---- Load the Hermez SRS ------------------------------------------------
    if !Path::new(&srs_path).exists() {
        anyhow::bail!(
            "Hermez SRS not found at {srs_path}.\n  Fetch it with:\n    mkdir -p data && wget -O \
             {srs_path} https://trusted-setup-halo2kzg.s3.eu-central-1.amazonaws.com/hermez-raw-{K}"
        );
    }
    println!("Loading SRS {srs_path} ...");
    let mut f = fs::File::open(&srs_path)?;
    let mut params = ParamsKZG::<Bn256>::read(&mut f)?;
    println!("  loaded k={}", params.k());
    if params.k() > K {
        println!("  downsizing {} -> {K}", params.k());
        params.downsize(K);
    }
    anyhow::ensure!(params.k() == K, "SRS k={} != required {K}", params.k());

    // Ceremony sanity: the SRS s_g2 must be the Hermez point the opcode embeds.
    let sg2 = params.s_g2().to_raw_bytes();
    println!(
        "  s_g2 head={:02x?} tail={:02x?}",
        &sg2[0..4],
        &sg2[sg2.len() - 3..]
    );
    anyhow::ensure!(
        sg2[0..4] == HERMEZ_SG2_HEAD,
        "SRS s_g2 head {:02x?} != Hermez {:02x?} — WRONG ceremony (opcode would reject)",
        &sg2[0..4],
        HERMEZ_SG2_HEAD
    );
    println!("  OK: Hermez ceremony (opcode-aligned KZG_S_G2_BYTES)\n");

    let w = build_witness()?;

    let key_dir = key_dir(&srs_path);
    let keygen_only = std::env::var("STEP_KEYGEN_ONLY").is_ok_and(|v| v == "1");
    let build = this_build()?;
    // Shared while reading a key that is there; a run that has to generate it
    // takes the lock exclusively and checks again, since another run may have
    // generated it while this one waited.
    let lock = open_key_lock(&key_dir)?;
    lock.lock_shared()?;
    let mut current = key_is_current(&key_dir, &build);
    if !current {
        lock.unlock()?;
        lock.lock()?;
        current = key_is_current(&key_dir, &build);
    }
    if keygen_only && current {
        let vk_blob = fs::read(key_dir.join(KEY_VK_BLOB_FILE))?;
        println!(
            "=== key already in place: {}/{KEY_VK_BLOB_FILE} ({} B, sha256 {}) ===",
            key_dir.display(),
            vk_blob.len(),
            sha256_hex(&vk_blob)
        );
        return Ok(());
    }
    let (config, break_points, pk, vk_blob) = if current {
        let t = Instant::now();
        let (config, break_points, pk) = load_key(&key_dir)?;
        println!("Circuit config: {config:?}\n");
        println!(
            "proving key read from {} in {:?}",
            key_dir.display(),
            t.elapsed()
        );
        let vk_blob = encode_base_v1_vkblob(&config, pk.get_vk());
        (config, break_points, pk, vk_blob)
    } else {
        match stored_build(&key_dir) {
            Some(other) => println!(
                "the proving key in {} was generated by another build ({other}); this build is \
                 {build}: generating its own",
                key_dir.display()
            ),
            None => println!("no proving key in {}: generating it", key_dir.display()),
        }
        // ---- Keygen circuit -------------------------------------------------
        let mut kb = BaseCircuitBuilder::<Fr>::from_stage(CircuitBuilderStage::Keygen)
            .use_k(K as usize)
            .use_lookup_bits(LOOKUP_BITS)
            .use_instance_columns(1);
        let range = RangeChip::new(LOOKUP_BITS, kb.lookup_manager().clone());
        let sha = Sha256Chip::new(&range);
        let pi = verify_step(kb.pool(0), &range, &sha, &w);
        assert_eq!(pi.instances.len(), STEP_INSTANCE_LEN);
        kb.assigned_instances[0] = pi.instances.clone();
        kb.config_params.lookup_bits = Some(LOOKUP_BITS);
        let config = kb.calculate_params(Some(9));
        println!("Circuit config: {config:?}\n");

        let t = Instant::now();
        let vk = keygen_vk(&params, &kb).map_err(|e| anyhow::anyhow!("keygen_vk: {e:?}"))?;
        println!("keygen_vk {:?}", t.elapsed());

        // Serialise the VkBlob BEFORE keygen_pk moves `vk`.
        let vk_blob = encode_base_v1_vkblob(&config, &vk);

        let t = Instant::now();
        let pk = keygen_pk(&params, vk, &kb).map_err(|e| anyhow::anyhow!("keygen_pk: {e:?}"))?;
        println!("keygen_pk {:?}", t.elapsed());
        let break_points = kb.break_points();
        drop(kb);
        let t = Instant::now();
        store_key(&key_dir, &config, &break_points, &vk_blob, &pk, &build)?;
        println!(
            "proving key written to {} in {:?}",
            key_dir.display(),
            t.elapsed()
        );
        if keygen_only {
            println!(
                "=== key generated: {}/{KEY_VK_BLOB_FILE} ({} B, sha256 {}) ===",
                key_dir.display(),
                vk_blob.len(),
                sha256_hex(&vk_blob)
            );
            return Ok(());
        }
        (config, break_points, pk, vk_blob)
    };
    // The key is in memory; the next run may read or replace the files.
    drop(lock);

    // ---- Prover circuit (identical shape) -----------------------------------
    let mut pb = BaseCircuitBuilder::prover(config.clone(), break_points).use_instance_columns(1);
    let range = RangeChip::new(LOOKUP_BITS, pb.lookup_manager().clone());
    let sha = Sha256Chip::new(&range);
    let pi = verify_step(pb.pool(0), &range, &sha, &w);
    let inst: Vec<Fr> = pi.instances.iter().map(|c| *c.value()).collect();
    pb.assigned_instances[0] = pi.instances.clone();

    let t = Instant::now();
    let proof = gen_proof_with_instances(&params, &pk, pb, &[&inst]);
    println!("prove {:?}", t.elapsed());

    // ---- Encode the public-inputs operand (N × 32 LE Fr) --------------------
    let mut pi_bytes = Vec::with_capacity(inst.len() * 32);
    for fr in &inst {
        pi_bytes.extend_from_slice(fr.to_bytes().as_ref());
    }

    // ---- Opcode-faithful self-check -----------------------------------------
    println!("\nSelf-check (opcode Base read + SHPLONK verify path)...");
    let (cfg_back, vk_bytes_back) = parse_base_v1_vkblob(&vk_blob);
    assert_eq!(cfg_back.k, config.k, "config.k round-trip");
    let mut slice: &[u8] = &vk_bytes_back;
    let vk_reread = VerifyingKey::<G1Affine>::read::<_, BaseCircuitBuilder<Fr>>(
        &mut slice,
        SerdeFormat::RawBytes,
        cfg_back.clone(),
    )
    .map_err(|e| anyhow::anyhow!("opcode-path VerifyingKey::read failed: {e}"))?;
    // VK bytes must be byte-stable across read->write.
    let mut reser = Vec::new();
    vk_reread.write(&mut reser, SerdeFormat::RawBytes)?;
    anyhow::ensure!(
        reser == vk_bytes_back,
        "VK bytes not byte-stable across round-trip"
    );
    anyhow::ensure!(
        vk_reread.get_domain().k() == K,
        "VK domain.k {} != {K}",
        vk_reread.get_domain().k()
    );
    println!("  OK: VK reads back via BaseCircuitBuilder<Fr> + carried BaseCircuitParams");

    let verifier_params = params.verifier_params();
    let strategy = SingleStrategy::new(&params);
    let mut transcript = Blake2bRead::<_, _, Challenge255<_>>::init(proof.as_slice());
    let instance_refs: &[&[Fr]] = &[&inst];
    let ok = verify_proof::<
        KZGCommitmentScheme<Bn256>,
        VerifierSHPLONK<'_, Bn256>,
        Challenge255<G1Affine>,
        Blake2bRead<&[u8], G1Affine, Challenge255<G1Affine>>,
        SingleStrategy<'_, Bn256>,
    >(
        verifier_params,
        &vk_reread,
        strategy,
        &[instance_refs],
        &mut transcript,
    )
    .is_ok();
    anyhow::ensure!(ok, "SHPLONK verify_proof (opcode path) REJECTED the proof");
    println!("  OK: verify_proof (VerifierSHPLONK + Blake2b + Hermez verifier_params) ACCEPTED\n");

    // ---- Write artifacts ----------------------------------------------------
    let vk_blob_path = format!("{out_dir}/step_vk_blob.bin");
    let cfg_path = format!("{out_dir}/step_base_circuit_params.json");
    let pi_path = format!("{out_dir}/step_public_inputs.bin");
    let proof_path = format!("{out_dir}/step_proof_blake2b.bin");
    fs::write(&vk_blob_path, &vk_blob)?;
    fs::write(&cfg_path, serde_json::to_vec_pretty(&config)?)?;
    fs::write(&pi_path, &pi_bytes)?;
    fs::write(&proof_path, &proof)?;

    println!("=== RESULT: PASS — production step VkBlob is opcode-readable ===");
    println!(
        "  {vk_blob_path}  ({} B, sha256 {})",
        vk_blob.len(),
        sha256_hex(&vk_blob)
    );
    println!(
        "  {pi_path}  ({} B = {} × 32 Fr)",
        pi_bytes.len(),
        inst.len()
    );
    println!(
        "  {proof_path}  ({} B, sha256 {})",
        proof.len(),
        sha256_hex(&proof)
    );
    println!("  {cfg_path}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_key_of_this_build_is_current() {
        let dir = std::env::temp_dir().join(format!("step-key-build-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(!key_is_current(&dir, "aa"));
        assert_eq!(stored_build(&dir), None);

        write_atomic(&dir, KEY_BUILD_FILE, b"aa").unwrap();
        // The proving key is written last; without it the key is not whole.
        assert!(!key_is_current(&dir, "aa"));
        write_atomic(&dir, KEY_PK_FILE, b"pk").unwrap();
        assert!(key_is_current(&dir, "aa"));
        assert!(!key_is_current(&dir, "bb"));
        assert_eq!(stored_build(&dir).as_deref(), Some("aa"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_key_sits_next_to_the_srs_unless_step_key_dir_names_another() {
        // Unset in the test process unless a caller exported it.
        if std::env::var_os("STEP_KEY_DIR").is_some() {
            return;
        }
        assert_eq!(
            key_dir("/data/params/kzg_bn254_19.srs"),
            PathBuf::from("/data/params/step-key")
        );
        assert_eq!(key_dir("kzg.srs"), PathBuf::from("step-key"));
    }
}
