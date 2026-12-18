//! Permanent autonomous regression tests for bridge-audit issue C001.
//!
//! Honest controls must be satisfied. Every `c001_*` test instead requires the
//! malicious raw witness to violate the actual Circuit 1A/1B constraints.
//! Consequently those tests fail on the vulnerable circuits and pass after a
//! correct circuit-level fix. No Acki Nacki node, EVM, or real KZG proof is
//! used.

use std::cell::RefCell;

use bridge_poseidon::{LIMB_BITS, NUM_LIMBS};
use gosh_bls_verification::helpers::{
    compute_msg_hash, deserialize_g2_signature, verify_bls_native,
};
use halo2_base::{
    gates::circuit::{builder::BaseCircuitBuilder, BaseCircuitParams},
    halo2_proofs::{
        circuit::{Layouter, SimpleFloorPlanner},
        dev::MockProver,
        halo2curves::{bn256::Fr, group::ff::Field},
        plonk::{Circuit, ConstraintSystem, Error},
    },
    AssignedValue,
};

use crate::{
    attestation_data_parser::{parse_attestation_data_bytes, parse_signature_bytes},
    c001_fixtures::{
        hidden_attacker_fixture, honest_fixture, noncanonical_padding_fixture, one_bk_fixture,
        C001Fixture,
    },
    fallback_circuit::build_fallback_constraints_raw,
    primary_circuit::build_primary_constraints_raw,
    test_instances::expected_public_instances,
    AttestationBlsCheckerCircuitParams, AttestationBlsCheckerConfig, K, NUM_UNUSABLE_ROWS,
};

#[derive(Clone, Copy, Debug)]
enum CircuitKind {
    Primary,
    Fallback,
}

fn constrain_fixture(
    builder: &mut BaseCircuitBuilder<Fr>,
    fixture: &C001Fixture,
    kind: CircuitKind,
    last_seen_block_seqno: u32,
) -> (
    AssignedValue<Fr>,
    AssignedValue<Fr>,
    AssignedValue<Fr>,
    AssignedValue<Fr>,
) {
    match kind {
        CircuitKind::Primary => build_primary_constraints_raw(
            builder,
            &fixture.attestation_primary,
            fixture.signature_primary,
            &fixture.signer_entries_primary,
            &fixture.bk_set_pubkeys,
            &fixture.sorted_bk_set_indices,
            fixture.max_signers,
            LIMB_BITS,
            NUM_LIMBS,
            last_seen_block_seqno,
            &fixture.is_real_flags,
        ),
        CircuitKind::Fallback => build_fallback_constraints_raw(
            builder,
            &fixture.attestation_primary,
            fixture.signature_primary,
            &fixture.signer_entries_primary,
            &fixture.attestation_fallback,
            fixture.signature_fallback,
            &fixture.signer_entries_fallback,
            &fixture.bk_set_pubkeys,
            &fixture.sorted_bk_set_indices,
            fixture.max_signers,
            LIMB_BITS,
            NUM_LIMBS,
            last_seen_block_seqno,
            &fixture.is_real_flags,
        ),
    }
}

struct RawC001Circuit {
    fixture: C001Fixture,
    kind: CircuitKind,
    last_seen_block_seqno: u32,
    params: AttestationBlsCheckerCircuitParams,
    base_circuit_builder: RefCell<BaseCircuitBuilder<Fr>>,
}

impl RawC001Circuit {
    fn new(fixture: C001Fixture, kind: CircuitKind, last_seen_block_seqno: u32) -> Self {
        let k = K as usize;
        let mut calculation_builder = BaseCircuitBuilder::<Fr>::new(false);
        calculation_builder.set_params(BaseCircuitParams {
            k,
            num_instance_columns: 1,
            lookup_bits: Some(k - 1),
            ..Default::default()
        });
        constrain_fixture(
            &mut calculation_builder,
            &fixture,
            kind,
            last_seen_block_seqno,
        );
        let base_circuit_params = calculation_builder.calculate_params(Some(NUM_UNUSABLE_ROWS));
        calculation_builder.clear();

        let params = AttestationBlsCheckerCircuitParams {
            k,
            num_unusable_rows: NUM_UNUSABLE_ROWS,
            base_circuit_params: base_circuit_params.clone(),
            limb_bits: LIMB_BITS,
            num_limbs: NUM_LIMBS,
            max_signers: fixture.max_signers,
        };
        let mut base_circuit_builder = BaseCircuitBuilder::new(false);
        base_circuit_builder.set_params(base_circuit_params);
        Self {
            fixture,
            kind,
            last_seen_block_seqno,
            params,
            base_circuit_builder: RefCell::new(base_circuit_builder),
        }
    }

    fn generate_witnesses(&self) {
        let mut builder = self.base_circuit_builder.borrow_mut();
        while builder.assigned_instances.len()
            < self.params.base_circuit_params.num_instance_columns
        {
            builder.assigned_instances.push(vec![]);
        }
        let (block_id, commitment, block_seq_no, last_seen) = constrain_fixture(
            &mut builder,
            &self.fixture,
            self.kind,
            self.last_seen_block_seqno,
        );
        builder.assigned_instances[0].push(block_id);
        builder.assigned_instances[0].push(commitment);
        builder.assigned_instances[0].push(block_seq_no);
        builder.assigned_instances[0].push(last_seen);
    }
}

impl Circuit<Fr> for RawC001Circuit {
    type Config = AttestationBlsCheckerConfig<Fr>;
    type FloorPlanner = SimpleFloorPlanner;
    type Params = AttestationBlsCheckerCircuitParams;

    fn params(&self) -> Self::Params {
        self.params.clone()
    }

    fn without_witnesses(&self) -> Self {
        unimplemented!()
    }

    fn configure_with_params(
        meta: &mut ConstraintSystem<Fr>,
        params: Self::Params,
    ) -> Self::Config {
        AttestationBlsCheckerConfig::configure_with_params(meta, params.base_circuit_params)
    }

    fn configure(_: &mut ConstraintSystem<Fr>) -> Self::Config {
        unreachable!("Use configure_with_params")
    }

    fn synthesize(&self, config: Self::Config, layouter: impl Layouter<Fr>) -> Result<(), Error> {
        self.generate_witnesses();
        self.base_circuit_builder
            .borrow()
            .synthesize(config.base_config, layouter)?;
        self.base_circuit_builder.borrow_mut().clear();
        Ok(())
    }
}

fn check_fixture(fixture: C001Fixture, kind: CircuitKind, label: &str, expect_accepted: bool) {
    assert_eq!(fixture.bk_set.len(), fixture.actual_bk_set_size);
    assert_eq!(fixture.bk_set_pubkeys.len(), fixture.max_signers);
    assert_eq!(fixture.sorted_bk_set_indices.len(), fixture.max_signers);
    assert_eq!(fixture.is_real_flags.len(), fixture.max_signers);

    // A single-signer attack must still have a cryptographically valid native
    // BLS signature. Otherwise a failure could come from broken test data.
    if let Some(signer) = &fixture.single_signer {
        assert_eq!(
            fixture.bk_set.contains_key(&signer.index),
            !signer.outside_committed_set
        );
        for attestation in [&fixture.attestation_primary, &fixture.attestation_fallback] {
            let signature = deserialize_g2_signature(parse_signature_bytes(attestation));
            let msg_hash = compute_msg_hash(parse_attestation_data_bytes(attestation));
            assert!(
                verify_bls_native(&signature, &signer.pubkey, &msg_hash),
                "invalid native BLS signature in {label}"
            );
        }
    }

    // Public inputs, including the commitment, are derived exclusively from
    // the honest BK set rather than from the malicious raw witnesses.
    let (last_seen, instances) = expected_public_instances(
        &fixture.attestation_primary,
        &fixture.bk_set,
        fixture.max_signers,
    );
    let n_real = fixture
        .is_real_flags
        .iter()
        .filter(|&&flag| flag == Fr::ONE)
        .count();
    let signer_slots = match kind {
        CircuitKind::Primary => fixture.signer_entries_primary.len(),
        CircuitKind::Fallback => fixture.signer_entries_fallback.len(),
    };
    println!(
        "C001 regression {label}: kind={kind:?}, honest_BK={}, max={}, n_real={n_real}, \
         signer_slots={signer_slots}",
        fixture.actual_bk_set_size, fixture.max_signers
    );

    let circuit = RawC001Circuit::new(fixture, kind, last_seen);
    let prover = MockProver::run(K, &circuit, vec![instances])
        .unwrap_or_else(|error| panic!("MockProver::run failed for {label}: {error:?}"));

    match (expect_accepted, prover.verify()) {
        (true, Ok(())) => println!("Honest control accepted: {label}"),
        (true, Err(failures)) => {
            panic!("Honest control rejected for {label}: {failures:#?}")
        },
        (false, Ok(())) => {
            panic!("C001 REGRESSION: vulnerable constraints ACCEPTED malicious witness for {label}")
        },
        (false, Err(failures)) => println!(
            "C001 malicious witness correctly rejected for {label}: {} failure(s)",
            failures.len()
        ),
    }
}

#[test]
fn honest_primary_raw_witness_is_accepted() {
    check_fixture(
        honest_fixture(),
        CircuitKind::Primary,
        "honest primary N=8",
        true,
    );
}

#[test]
fn honest_fallback_raw_witness_is_accepted() {
    check_fixture(
        honest_fixture(),
        CircuitKind::Fallback,
        "honest fallback N=8",
        true,
    );
}

#[test]
fn c001_primary_small_without_bk_keys_is_rejected() {
    check_fixture(
        hidden_attacker_fixture(8, 10, 5, 4),
        CircuitKind::Primary,
        "primary combined C001 smoke N=8",
        false,
    );
}

#[test]
fn c001_fallback_small_without_bk_keys_is_rejected() {
    check_fixture(
        hidden_attacker_fixture(8, 10, 5, 4),
        CircuitKind::Fallback,
        "fallback combined C001 smoke N=8",
        false,
    );
}

#[test]
fn c001_primary_small_phantom_indices_are_rejected() {
    check_fixture(
        one_bk_fixture(8, 10, 5, 4),
        CircuitKind::Primary,
        "primary isolated phantom indices N=8",
        false,
    );
}

#[test]
fn c001_fallback_small_phantom_indices_are_rejected() {
    check_fixture(
        one_bk_fixture(8, 10, 5, 4),
        CircuitKind::Fallback,
        "fallback isolated phantom indices N=8",
        false,
    );
}

#[test]
fn c001_primary_noncanonical_is_real_is_rejected() {
    check_fixture(
        noncanonical_padding_fixture(),
        CircuitKind::Primary,
        "primary isolated is_real manipulation N=8",
        false,
    );
}

#[test]
fn c001_fallback_noncanonical_is_real_is_rejected() {
    check_fixture(
        noncanonical_padding_fixture(),
        CircuitKind::Fallback,
        "fallback isolated is_real manipulation N=8",
        false,
    );
}

#[test]
fn c001_primary_298_without_bk_keys_is_rejected() {
    check_fixture(
        hidden_attacker_fixture(298, 300, 199, 149),
        CircuitKind::Primary,
        "primary production N=298",
        false,
    );
}

#[test]
fn c001_fallback_298_without_bk_keys_is_rejected() {
    check_fixture(
        hidden_attacker_fixture(298, 300, 199, 149),
        CircuitKind::Fallback,
        "fallback production N=298",
        false,
    );
}

#[test]
#[ignore]
fn c001_primary_299_with_one_bk_is_rejected() {
    check_fixture(
        one_bk_fixture(299, 300, 199, 149),
        CircuitKind::Primary,
        "primary production N=299, one BK",
        false,
    );
}

#[test]
#[ignore]
fn c001_fallback_299_with_one_bk_is_rejected() {
    check_fixture(
        one_bk_fixture(299, 300, 199, 149),
        CircuitKind::Fallback,
        "fallback production N=299, one BK",
        false,
    );
}

#[test]
#[ignore]
fn c001_primary_300_with_one_bk_is_rejected() {
    check_fixture(
        one_bk_fixture(300, 300, 199, 150),
        CircuitKind::Primary,
        "primary production N=300, one BK",
        false,
    );
}

#[test]
#[ignore]
fn c001_fallback_300_with_one_bk_is_rejected() {
    check_fixture(
        one_bk_fixture(300, 300, 199, 150),
        CircuitKind::Fallback,
        "fallback production N=300, one BK",
        false,
    );
}
