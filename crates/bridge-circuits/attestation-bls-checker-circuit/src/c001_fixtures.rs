//! Deterministic-structure fixtures for the C001 fake-quorum regression tests.
//!
//! No node, RPC endpoint, KZG proof, or serialized fixture files are required.
//! Keys and signatures are generated locally; the malicious field witnesses are
//! then substituted explicitly so the tests reach the circuit constraints.

use std::collections::HashMap;

use bridge_poseidon::PADDING_SIGNER_INDEX;
use bridge_test_data_gen::{
    generator::{
        build_bk_set_map, create_attestation_data, generate_bls_keypairs,
        generate_bls_keypairs_with_indices, generate_test_data_fallback_all_sign,
        sign_attestation_multi,
    },
    types::AttestationTargetType,
};
use gosh_bls_verification::helpers::{deserialize_g1_pubkey, deserialize_g2_signature};
use halo2_base::halo2_proofs::halo2curves::{
    bls12_381::{G1Affine, G2Affine},
    bn256::Fr,
    group::ff::Field,
};

use crate::attestation_data_parser::{parse_signature_bytes, parse_signer_entries};

pub(crate) struct SingleSigner {
    pub(crate) index: u16,
    pub(crate) pubkey: G1Affine,
    pub(crate) outside_committed_set: bool,
}

pub(crate) struct C001Fixture {
    pub(crate) attestation_primary: Vec<u8>,
    pub(crate) attestation_fallback: Vec<u8>,
    pub(crate) signature_primary: G2Affine,
    pub(crate) signature_fallback: G2Affine,
    pub(crate) signer_entries_primary: Vec<(Fr, Fr)>,
    pub(crate) signer_entries_fallback: Vec<(Fr, Fr)>,
    pub(crate) bk_set: HashMap<u16, Vec<u8>>,
    pub(crate) bk_set_pubkeys: Vec<G1Affine>,
    pub(crate) sorted_bk_set_indices: Vec<u16>,
    pub(crate) is_real_flags: Vec<Fr>,
    pub(crate) actual_bk_set_size: usize,
    pub(crate) max_signers: usize,
    pub(crate) single_signer: Option<SingleSigner>,
}

fn phantom_signers(phantoms: usize, real_position: usize) -> Vec<(Fr, Fr)> {
    // In the field representation used by the vulnerable gadget these values
    // are strictly increasing, pass the upper-bound check, and select no key.
    let mut entries: Vec<(Fr, Fr)> = (1..=phantoms)
        .rev()
        .map(|magnitude| (-Fr::from(magnitude as u64), Fr::ONE))
        .collect();
    entries.push((Fr::from(real_position as u64), Fr::ONE));
    entries
}

fn zero_x_g1() -> G1Affine {
    // x=0 gives y^2=4. The subgroup-unchecked decoder is intentional: the
    // circuit checks curve membership, while this point need not be in the
    // prime-order subgroup.
    let mut compressed = [0u8; 48];
    compressed[0] = 0x80;
    let point = G1Affine::from_compressed_unchecked_be(&compressed)
        .expect("x=0 must decode to a point on the BLS12-381 curve");
    assert_eq!(point.x.to_bytes(), [0u8; 48]);
    point
}

fn sign_with_single_key(
    secret: &bridge_test_data_gen::bls::Secret,
    signer_index: u16,
    block_id: [u8; 32],
) -> (Vec<u8>, Vec<u8>) {
    let primary = sign_attestation_multi(
        create_attestation_data(block_id, AttestationTargetType::Primary),
        &[(signer_index, secret)],
    )
    .unwrap();
    let fallback = sign_attestation_multi(
        create_attestation_data(block_id, AttestationTargetType::Fallback),
        &[(signer_index, secret)],
    )
    .unwrap();
    (
        bincode::serialize(&primary).unwrap(),
        bincode::serialize(&fallback).unwrap(),
    )
}

fn raw_entries(attestation: &[u8]) -> Vec<(Fr, Fr)> {
    parse_signer_entries(attestation)
        .into_iter()
        .map(|(index, count)| (Fr::from(index as u64), Fr::from(count as u64)))
        .collect()
}

/// An honest all-sign fixture passed through the same raw-witness test path as
/// the malicious cases. This is the positive control for both Circuit 1A/1B.
pub(crate) fn honest_fixture() -> C001Fixture {
    let test_data = generate_test_data_fallback_all_sign(8).unwrap();
    let attestation_primary = test_data.attestation_bytes.clone();
    let attestation_fallback = test_data.attestation_2_bytes.clone().unwrap();
    let signature_primary = deserialize_g2_signature(parse_signature_bytes(&attestation_primary));
    let signature_fallback = deserialize_g2_signature(parse_signature_bytes(&attestation_fallback));
    let signer_entries_primary = raw_entries(&attestation_primary);
    let signer_entries_fallback = raw_entries(&attestation_fallback);

    let bk_set = test_data.bk_set;
    let actual_bk_set_size = bk_set.len();
    let max_signers = 10;
    let mut sorted_bk_set_indices: Vec<u16> = bk_set.keys().copied().collect();
    sorted_bk_set_indices.sort();
    let mut bk_set_pubkeys: Vec<G1Affine> = sorted_bk_set_indices
        .iter()
        .map(|index| deserialize_g1_pubkey(&bk_set[index]))
        .collect();
    bk_set_pubkeys.resize(max_signers, G1Affine::generator());
    sorted_bk_set_indices.resize(max_signers, PADDING_SIGNER_INDEX);
    let mut is_real_flags = vec![Fr::ONE; actual_bk_set_size];
    is_real_flags.resize(max_signers, Fr::ZERO);

    C001Fixture {
        attestation_primary,
        attestation_fallback,
        signature_primary,
        signature_fallback,
        signer_entries_primary,
        signer_entries_fallback,
        bk_set,
        bk_set_pubkeys,
        sorted_bk_set_indices,
        is_real_flags,
        actual_bk_set_size,
        max_signers,
        single_signer: None,
    }
}

/// Full C001 chain: phantom signer indices plus non-canonical `is_real` flags.
/// The only native signature belongs to a key absent from the committed BK set.
pub(crate) fn hidden_attacker_fixture(
    actual_bk_set_size: usize,
    max_signers: usize,
    primary_phantoms: usize,
    fallback_phantoms: usize,
) -> C001Fixture {
    assert_eq!(actual_bk_set_size + 2, max_signers);
    let indices: Vec<u16> = (0..=actual_bk_set_size as u16).collect();
    let keypairs = generate_bls_keypairs_with_indices(&indices);
    let bk_set = build_bk_set_map(&keypairs[..actual_bk_set_size]);
    let native_signer_index = actual_bk_set_size as u16;
    assert!(!bk_set.contains_key(&native_signer_index));

    let (attestation_primary, attestation_fallback) = sign_with_single_key(
        &keypairs[actual_bk_set_size].0,
        native_signer_index,
        [0xA5; 32],
    );
    let signature_primary = deserialize_g2_signature(parse_signature_bytes(&attestation_primary));
    let signature_fallback = deserialize_g2_signature(parse_signature_bytes(&attestation_fallback));

    let sorted_keys: Vec<u16> = (0..actual_bk_set_size as u16).collect();
    let mut bk_set_pubkeys: Vec<G1Affine> = sorted_keys
        .iter()
        .map(|index| deserialize_g1_pubkey(&bk_set[index]))
        .collect();
    let native_signer_pubkey = deserialize_g1_pubkey(&keypairs[actual_bk_set_size].1.to_bytes());
    bk_set_pubkeys.push(native_signer_pubkey);
    bk_set_pubkeys.push(zero_x_g1());

    let mut sorted_bk_set_indices = sorted_keys;
    sorted_bk_set_indices.resize(max_signers, PADDING_SIGNER_INDEX);

    // N honest keys, hidden attacker (is_real=0), then x=0 counted as real.
    // The resulting Poseidon preimage equals the canonical honest N-key set.
    let mut is_real_flags = vec![Fr::ONE; actual_bk_set_size];
    is_real_flags.push(Fr::ZERO);
    is_real_flags.push(Fr::ONE);

    C001Fixture {
        attestation_primary,
        attestation_fallback,
        signature_primary,
        signature_fallback,
        signer_entries_primary: phantom_signers(primary_phantoms, actual_bk_set_size),
        signer_entries_fallback: phantom_signers(fallback_phantoms, actual_bk_set_size),
        bk_set,
        bk_set_pubkeys,
        sorted_bk_set_indices,
        is_real_flags,
        actual_bk_set_size,
        max_signers,
        single_signer: Some(SingleSigner {
            index: native_signer_index,
            pubkey: native_signer_pubkey,
            outside_committed_set: true,
        }),
    }
}

/// Isolate the first C001 root cause: canonical BK-set flags and padding, one
/// genuine BK signature, and phantom indices supplying the remaining quorum.
pub(crate) fn one_bk_fixture(
    actual_bk_set_size: usize,
    max_signers: usize,
    primary_phantoms: usize,
    fallback_phantoms: usize,
) -> C001Fixture {
    let keypairs = generate_bls_keypairs(actual_bk_set_size);
    let bk_set = build_bk_set_map(&keypairs);
    let native_signer_index = 0u16;
    let (attestation_primary, attestation_fallback) =
        sign_with_single_key(&keypairs[0].0, native_signer_index, [0x5A; 32]);
    let signature_primary = deserialize_g2_signature(parse_signature_bytes(&attestation_primary));
    let signature_fallback = deserialize_g2_signature(parse_signature_bytes(&attestation_fallback));

    let sorted_keys: Vec<u16> = (0..actual_bk_set_size as u16).collect();
    let mut bk_set_pubkeys: Vec<G1Affine> = sorted_keys
        .iter()
        .map(|index| deserialize_g1_pubkey(&bk_set[index]))
        .collect();
    bk_set_pubkeys.resize(max_signers, G1Affine::generator());
    let mut sorted_bk_set_indices = sorted_keys;
    sorted_bk_set_indices.resize(max_signers, PADDING_SIGNER_INDEX);
    let mut is_real_flags = vec![Fr::ONE; actual_bk_set_size];
    is_real_flags.resize(max_signers, Fr::ZERO);
    let native_signer_pubkey = deserialize_g1_pubkey(&keypairs[0].1.to_bytes());

    C001Fixture {
        attestation_primary,
        attestation_fallback,
        signature_primary,
        signature_fallback,
        signer_entries_primary: phantom_signers(primary_phantoms, 0),
        signer_entries_fallback: phantom_signers(fallback_phantoms, 0),
        bk_set,
        bk_set_pubkeys,
        sorted_bk_set_indices,
        is_real_flags,
        actual_bk_set_size,
        max_signers,
        single_signer: Some(SingleSigner {
            index: native_signer_index,
            pubkey: native_signer_pubkey,
            outside_committed_set: false,
        }),
    }
}

/// Isolate the second C001 root cause without phantom signer indices. All eight
/// committed BK keys sign, but sentinel padding slots use x=0 and is_real=1.
/// The honest commitment is unchanged while n_real is inflated from 8 to 10.
pub(crate) fn noncanonical_padding_fixture() -> C001Fixture {
    let mut fixture = honest_fixture();
    for slot in fixture.actual_bk_set_size..fixture.max_signers {
        fixture.bk_set_pubkeys[slot] = zero_x_g1();
        fixture.is_real_flags[slot] = Fr::ONE;
    }
    fixture
}
