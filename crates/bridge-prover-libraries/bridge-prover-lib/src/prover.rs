use std::collections::HashMap;

use anyhow::Context;
use halo2_base::halo2_proofs::{
    dev::MockProver,
    halo2curves::bn256::{Bn256, Fr, G1Affine},
    plonk::{create_proof, Circuit, ProvingKey},
    poly::kzg::{commitment::{KZGCommitmentScheme, ParamsKZG}, multiopen::ProverSHPLONK},
    transcript::{Blake2bWrite, Challenge255, EncodedChallenge, TranscriptWrite, TranscriptWriterBuffer},
};
use rand::rngs::OsRng;
use tracing::{info, warn};

use attestation_bls_checker_circuit::primary_circuit::PrimaryAttestationBlsCheckerCircuit;
use attestation_bls_checker_circuit::fallback_circuit::FallbackAttestationBlsCheckerCircuit;
use attestation_bls_checker_circuit::attestation_data_parser::{
    attestation_data_offset, compute_block_id_fr, parse_num_signers, parse_signer_entries,
};

use crate::keys::{self, KeyManager};
use bridge_poseidon::compute_bk_set_poseidon;
use crate::transcript::{PoseidonWrite, TranscriptKind};

/// Largest BK set Circuits 1A/1B can prove. The only place this limit is set;
/// it is not the circuits' width ([`keys::circuit_max_signers`]), which the
/// commitment is padded to.
pub const MAX_BK_SET_SIZE: usize = keys::circuit_max_signers();

/// A Circuit 1A/1B witness the circuit constructors would panic on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WitnessError {
    #[error("the BK set holds {size} keys, Circuits 1A/1B take at most {max}")]
    BkSetTooLarge { size: usize, max: usize },
    #[error("signers {missing:?} are not in the BK set of {size} keys")]
    SignersNotInBkSet { missing: Vec<u16>, size: usize },
}

/// Refuse a set above [`MAX_BK_SET_SIZE`].
pub fn check_bk_set_size(size: usize) -> Result<(), WitnessError> {
    if size > MAX_BK_SET_SIZE {
        return Err(WitnessError::BkSetTooLarge {
            size,
            max: MAX_BK_SET_SIZE,
        });
    }
    Ok(())
}

/// Refuse signers the set does not hold. They are named in ascending order.
pub fn check_signers(
    signers: impl IntoIterator<Item = u16>,
    bk_set: &HashMap<u16, Vec<u8>>,
) -> Result<(), WitnessError> {
    let missing: std::collections::BTreeSet<u16> =
        signers.into_iter().filter(|i| !bk_set.contains_key(i)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(WitnessError::SignersNotInBkSet {
        missing: missing.into_iter().collect(),
        size: bk_set.len(),
    })
}

fn check_witness(
    attestations: &[&[u8]],
    bk_set: &HashMap<u16, Vec<u8>>,
) -> Result<(), WitnessError> {
    check_bk_set_size(bk_set.len())?;
    let signers = attestations
        .iter()
        .flat_map(|att| parse_signer_entries(att))
        .map(|(index, _count)| index);
    check_signers(signers, bk_set)
}

/// Circuit 1A over the witness, checked first.
fn primary_circuit(
    attestation_bytes: &[u8],
    bk_set: &HashMap<u16, Vec<u8>>,
    last_seen_block_seqno: u32,
) -> Result<PrimaryAttestationBlsCheckerCircuit<Fr>, WitnessError> {
    check_witness(&[attestation_bytes], bk_set)?;
    Ok(PrimaryAttestationBlsCheckerCircuit::<Fr>::new(
        attestation_bytes.to_vec(),
        bk_set.clone(),
        last_seen_block_seqno,
        keys::circuit_k() as usize,
        keys::circuit_num_unusable_rows(),
        keys::circuit_lookup_bits(),
        keys::circuit_limb_bits(),
        keys::circuit_num_limbs(),
        keys::circuit_max_signers(),
    ))
}

/// Circuit 1B over the witness, checked first.
fn fallback_circuit(
    attestation_primary_bytes: &[u8],
    attestation_fallback_bytes: &[u8],
    bk_set: &HashMap<u16, Vec<u8>>,
    last_seen_block_seqno: u32,
) -> Result<FallbackAttestationBlsCheckerCircuit<Fr>, WitnessError> {
    check_witness(&[attestation_primary_bytes, attestation_fallback_bytes], bk_set)?;
    Ok(FallbackAttestationBlsCheckerCircuit::<Fr>::new(
        attestation_primary_bytes.to_vec(),
        attestation_fallback_bytes.to_vec(),
        bk_set.clone(),
        last_seen_block_seqno,
        keys::circuit_k() as usize,
        keys::circuit_num_unusable_rows(),
        keys::circuit_lookup_bits(),
        keys::circuit_limb_bits(),
        keys::circuit_num_limbs(),
        keys::circuit_max_signers(),
    ))
}

/// Output of a proof generation.
#[derive(Debug, Clone)]
pub struct ProofOutput {
    pub proof_bytes: Vec<u8>,
    pub block_id_fr: Fr,
    pub bk_set_commitment_fr: Fr,
    pub block_seq_no: u32,
    pub last_seen_block_seqno: u32,
}

/// Generate a primary attestation proof (Blake2b transcript — AN-side default).
///
/// Thin wrapper around [`generate_primary_proof_with_transcript`] that pins the
/// Fiat–Shamir transcript to [`TranscriptKind::Blake2b`]. This is the flavour
/// the AN VM's `ZKHALO2VERIFYWITHVK` opcode accepts; use it for every
/// AN-facing code path.
pub fn generate_primary_proof(
    key_manager: &KeyManager,
    attestation_bytes: &[u8],
    bk_set: &HashMap<u16, Vec<u8>>,
    last_seen_block_seqno: u32,
) -> anyhow::Result<ProofOutput> {
    generate_primary_proof_with_transcript(
        key_manager,
        attestation_bytes,
        bk_set,
        last_seen_block_seqno,
        TranscriptKind::Blake2b,
    )
}

/// Generate a primary attestation proof with the chosen Fiat–Shamir transcript.
///
/// - [`TranscriptKind::Blake2b`] — default, matches what `ZKHALO2VERIFYWITHVK`
///   expects on the AN side.
/// - [`TranscriptKind::Poseidon`] — for ETH-side aggregator consumption (R15
///   pipeline, `crates/bridge-evm-aggregator/`). Produces the same proof bytes
///   as `snark-verifier-sdk`'s `PoseidonTranscript<NativeLoader, _>`, so the
///   proof can be fed into a downstream `AggregationCircuit` without
///   re-proving. Proofs in this flavour MUST NOT be shipped to the AN side;
///   the opcode rejects them.
///
/// A BK set above [`MAX_BK_SET_SIZE`], or a signer outside the set, is a
/// [`WitnessError`].
pub fn generate_primary_proof_with_transcript(
    key_manager: &KeyManager,
    attestation_bytes: &[u8],
    bk_set: &HashMap<u16, Vec<u8>>,
    last_seen_block_seqno: u32,
    transcript: TranscriptKind,
) -> anyhow::Result<ProofOutput> {
    // Compute expected public instances.
    let block_id_fr = compute_block_id_fr(attestation_bytes);
    let (bk_set_commitment_fr, _) = compute_bk_set_poseidon(bk_set);
    let block_seq_no = extract_block_seq_no(attestation_bytes);
    let block_seq_no_fr = Fr::from(block_seq_no as u64);
    let last_seen_fr = Fr::from(last_seen_block_seqno as u64);

    info!(
        "generating primary proof: block_seq_no={}, last_seen={}, bk_set_size={}, transcript={:?}",
        block_seq_no, last_seen_block_seqno, bk_set.len(), transcript
    );

    let mut circuit = primary_circuit(attestation_bytes, bk_set, last_seen_block_seqno)?;
    circuit.override_base_circuit_params(key_manager.primary_config().clone());

    // Generate proof.
    let instances = vec![block_id_fr, bk_set_commitment_fr, block_seq_no_fr, last_seen_fr];

    // Optional MockProver diagnostic. Gated by env to keep normal runs fast (k=20 is
    // very slow under MockProver). Set BRIDGE_MOCK_PROVE=1 to enable.
    if std::env::var("BRIDGE_MOCK_PROVE").ok().as_deref() == Some("1") {
        let k = keys::circuit_k();
        info!("BRIDGE_MOCK_PROVE=1: running MockProver at k={} (this can take minutes)...", k);
        let t = std::time::Instant::now();
        match MockProver::run(k, &circuit, vec![instances.clone()]) {
            Ok(prover) => match prover.verify() {
                Ok(()) => info!("MockProver verify OK ({:?})", t.elapsed()),
                Err(failures) => {
                    warn!(
                        "MockProver verify FAILED ({:?}): {} failure(s)",
                        t.elapsed(),
                        failures.len()
                    );
                    for (i, f) in failures.iter().take(10).enumerate() {
                        warn!("  failure[{}]: {:?}", i, f);
                    }
                    if failures.len() > 10 {
                        warn!("  ... ({} more failures suppressed)", failures.len() - 10);
                    }
                }
            },
            Err(e) => warn!("MockProver::run errored: {:?}", e),
        }
    }

    let proof_bytes = run_kzg_create_proof(
        key_manager.primary.srs(),
        key_manager.primary_pk(),
        circuit,
        &instances,
        transcript,
    )?;

    Ok(ProofOutput {
        proof_bytes,
        block_id_fr,
        bk_set_commitment_fr,
        block_seq_no,
        last_seen_block_seqno,
    })
}

/// Generate a fallback attestation proof (Circuit 1b) with the Blake2b
/// Fiat–Shamir transcript. Thin wrapper around
/// [`generate_fallback_proof_with_transcript`] pinned to
/// [`TranscriptKind::Blake2b`] — see the primary variant for details on when
/// to pick which transcript.
///
/// Consumes both attestations from the fallback evidence pair:
///   * `attestation_primary_bytes`  — PRIMARY-type prefinalization (>N/2 signers)
///   * `attestation_fallback_bytes` — FALLBACK-type target proof  (>N/2 signers)
///
/// Both share the same `block_id`; that equality is enforced in-circuit by
/// `FallbackAttestationBlsCheckerCircuit`. The public-instance shape is
/// identical to Circuit 1a (`[block_id, bk_set_commitment, block_seq_no,
/// last_seen]`), so downstream verifiers and IPC consumers only need to
/// discriminate via the verifying key (1a vs 1b) — not via instance layout.
pub fn generate_fallback_proof(
    key_manager: &KeyManager,
    attestation_primary_bytes: &[u8],
    attestation_fallback_bytes: &[u8],
    bk_set: &HashMap<u16, Vec<u8>>,
    last_seen_block_seqno: u32,
) -> anyhow::Result<ProofOutput> {
    generate_fallback_proof_with_transcript(
        key_manager,
        attestation_primary_bytes,
        attestation_fallback_bytes,
        bk_set,
        last_seen_block_seqno,
        TranscriptKind::Blake2b,
    )
}

/// Generate a Circuit 1b (fallback attestation) proof with the chosen
/// Fiat–Shamir transcript. See
/// [`generate_primary_proof_with_transcript`] for transcript semantics.
///
/// A BK set above [`MAX_BK_SET_SIZE`], or a signer outside the set, is a
/// [`WitnessError`].
pub fn generate_fallback_proof_with_transcript(
    key_manager: &KeyManager,
    attestation_primary_bytes: &[u8],
    attestation_fallback_bytes: &[u8],
    bk_set: &HashMap<u16, Vec<u8>>,
    last_seen_block_seqno: u32,
    transcript: TranscriptKind,
) -> anyhow::Result<ProofOutput> {
    // Public instances are derived from the PRIMARY half of the pair; the
    // FALLBACK half is constrained in-circuit to share the same block_id.
    let block_id_fr = compute_block_id_fr(attestation_primary_bytes);
    let (bk_set_commitment_fr, _) = compute_bk_set_poseidon(bk_set);
    let block_seq_no = extract_block_seq_no(attestation_primary_bytes);
    let block_seq_no_fr = Fr::from(block_seq_no as u64);
    let last_seen_fr = Fr::from(last_seen_block_seqno as u64);

    info!(
        "generating fallback proof: block_seq_no={}, last_seen={}, bk_set_size={}, \
         primary_sig_len={}, fallback_sig_len={}, transcript={:?}",
        block_seq_no, last_seen_block_seqno, bk_set.len(),
        attestation_primary_bytes.len(), attestation_fallback_bytes.len(),
        transcript,
    );

    let mut circuit = fallback_circuit(
        attestation_primary_bytes,
        attestation_fallback_bytes,
        bk_set,
        last_seen_block_seqno,
    )?;
    circuit.override_base_circuit_params(key_manager.fallback_config().clone());

    let instances = vec![block_id_fr, bk_set_commitment_fr, block_seq_no_fr, last_seen_fr];

    if std::env::var("BRIDGE_MOCK_PROVE").ok().as_deref() == Some("1") {
        let k = keys::circuit_k();
        info!("BRIDGE_MOCK_PROVE=1: running MockProver (fallback) at k={}...", k);
        let t = std::time::Instant::now();
        match MockProver::run(k, &circuit, vec![instances.clone()]) {
            Ok(prover) => match prover.verify() {
                Ok(()) => info!("MockProver (fallback) verify OK ({:?})", t.elapsed()),
                Err(failures) => {
                    warn!("MockProver (fallback) verify FAILED ({:?}): {} failure(s)",
                          t.elapsed(), failures.len());
                    for (i, f) in failures.iter().take(10).enumerate() {
                        warn!("  failure[{}]: {:?}", i, f);
                    }
                }
            },
            Err(e) => warn!("MockProver::run errored: {:?}", e),
        }
    }

    let proof_bytes = run_kzg_create_proof(
        key_manager.fallback.srs(),
        key_manager.fallback_pk(),
        circuit,
        &instances,
        transcript,
    )?;

    Ok(ProofOutput {
        proof_bytes,
        block_id_fr,
        bk_set_commitment_fr,
        block_seq_no,
        last_seen_block_seqno,
    })
}

/// Drive Halo2 KZG/SHPLONK proving with a caller-supplied Fiat–Shamir
/// transcript writer.
///
/// The lib's high-level Blake2b paths (`generate_primary_proof`,
/// `generate_fallback_proof`, `generate_layer_proof`) hard-wire the Blake2b
/// transcript via [`run_kzg_create_proof`]. This helper exposes the
/// underlying `create_proof` call so consumers outside this crate (e.g. the
/// gnark-wrapping pipeline in `bridge-snark-utils`, which needs both
/// Blake2b — for the AN-side `ZKHALO2VERIFYWITHVK` opcode — and a Poseidon
/// transcript for snark-verifier consumption) can plug in their own
/// transcript flavour without re-implementing the proving plumbing.
pub fn create_proof_with_transcript<E, T, C>(
    srs: &ParamsKZG<Bn256>,
    pk: &ProvingKey<G1Affine>,
    circuit: C,
    instances: &[Fr],
    transcript: &mut T,
) -> anyhow::Result<()>
where
    E: EncodedChallenge<G1Affine>,
    T: TranscriptWrite<G1Affine, E>,
    C: Circuit<Fr>,
{
    let instance_refs: &[&[Fr]] = &[instances];
    create_proof::<
        KZGCommitmentScheme<Bn256>,
        ProverSHPLONK<'_, Bn256>,
        E,
        _,
        T,
        _,
    >(
        srs,
        pk,
        &[circuit],
        &[instance_refs],
        OsRng,
        transcript,
    )
    .context("create_proof_with_transcript: proof generation failed")?;
    Ok(())
}

/// Shared KZG/SHPLONK proof core. The two attestation circuits
/// (1a Primary, 1b Fallback) differ only in their constraint system and
/// proving key; the multiopen / commitment scheme is identical, and the
/// Fiat–Shamir transcript is picked here based on `transcript_kind`.
fn run_kzg_create_proof<C>(
    srs: &ParamsKZG<Bn256>,
    pk: &ProvingKey<G1Affine>,
    circuit: C,
    instances: &[Fr],
    transcript_kind: TranscriptKind,
) -> anyhow::Result<Vec<u8>>
where
    C: Circuit<Fr>,
{
    let instance_refs: &[&[Fr]] = &[instances];
    match transcript_kind {
        TranscriptKind::Blake2b => {
            let mut transcript = Blake2bWrite::<_, G1Affine, Challenge255<_>>::init(vec![]);
            create_proof::<
                KZGCommitmentScheme<Bn256>,
                ProverSHPLONK<'_, Bn256>,
                Challenge255<G1Affine>,
                _,
                Blake2bWrite<Vec<u8>, G1Affine, Challenge255<G1Affine>>,
                _,
            >(
                srs,
                pk,
                &[circuit],
                &[instance_refs],
                OsRng,
                &mut transcript,
            )
            .context("proof generation failed (Blake2b transcript)")?;
            Ok(transcript.finalize())
        },
        TranscriptKind::Poseidon => {
            let mut transcript = PoseidonWrite::init(vec![]);
            create_proof::<
                KZGCommitmentScheme<Bn256>,
                ProverSHPLONK<'_, Bn256>,
                _,
                _,
                PoseidonWrite<Vec<u8>>,
                _,
            >(
                srs,
                pk,
                &[circuit],
                &[instance_refs],
                OsRng,
                &mut transcript,
            )
            .context("proof generation failed (Poseidon transcript)")?;
            Ok(transcript.finalize())
        },
    }
}

/// Extract block_seq_no (u32) from raw attestation bytes.
fn extract_block_seq_no(attestation_bytes: &[u8]) -> u32 {
    const BLOCK_SEQ_NO_REL_OFFSET: usize = 80;

    let num_signers = parse_num_signers(attestation_bytes);
    let abs_offset = attestation_data_offset(num_signers) + BLOCK_SEQ_NO_REL_OFFSET;
    let seqno_bytes = &attestation_bytes[abs_offset..abs_offset + 4];
    u32::from_le_bytes(seqno_bytes.try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use bridge_test_data_gen::generator;

    use super::*;

    const TOO_LARGE: WitnessError = WitnessError::BkSetTooLarge {
        size: MAX_BK_SET_SIZE + 1,
        max: MAX_BK_SET_SIZE,
    };

    #[test]
    fn a_set_above_the_limit_is_an_error_in_both_circuits() {
        let data = generator::generate_test_data_fallback_all_sign(MAX_BK_SET_SIZE + 1).unwrap();
        let (primary, fallback) = (data.attestation_bytes, data.attestation_2_bytes.unwrap());

        assert_eq!(primary_circuit(&primary, &data.bk_set, 0).err(), Some(TOO_LARGE));
        assert_eq!(
            fallback_circuit(&primary, &fallback, &data.bk_set, 0).err(),
            Some(TOO_LARGE)
        );
    }

    #[test]
    fn a_signer_outside_the_set_is_an_error_in_both_circuits() {
        let mut data = generator::generate_test_data_fallback_all_sign(4).unwrap();
        let (primary, fallback) = (data.attestation_bytes, data.attestation_2_bytes.unwrap());
        let gone = *data.bk_set.keys().max().unwrap();
        data.bk_set.remove(&gone);
        let expected = WitnessError::SignersNotInBkSet {
            missing: vec![gone],
            size: 3,
        };

        assert_eq!(
            primary_circuit(&primary, &data.bk_set, 0).err(),
            Some(expected.clone())
        );
        assert_eq!(
            fallback_circuit(&primary, &fallback, &data.bk_set, 0).err(),
            Some(expected)
        );
    }

    /// The fallback half is checked too, not only the attestation the public
    /// inputs come from.
    #[test]
    fn a_stray_signer_of_the_fallback_half_is_an_error() {
        let small = generator::generate_test_data_fallback_all_sign(3).unwrap();
        let large = generator::generate_test_data_fallback_all_sign(4).unwrap();
        let err = fallback_circuit(
            &small.attestation_bytes,
            &large.attestation_2_bytes.unwrap(),
            &small.bk_set,
            0,
        )
        .err();
        assert!(
            matches!(&err, Some(WitnessError::SignersNotInBkSet { missing, size: 3 }) if missing.len() == 1),
            "{err:?}"
        );
    }

    #[test]
    fn a_set_at_the_limit_builds_both_circuits() {
        let data = generator::generate_test_data_fallback_all_sign(MAX_BK_SET_SIZE).unwrap();
        let (primary, fallback) = (data.attestation_bytes, data.attestation_2_bytes.unwrap());

        assert!(primary_circuit(&primary, &data.bk_set, 0).is_ok());
        assert!(fallback_circuit(&primary, &fallback, &data.bk_set, 0).is_ok());
    }
}
