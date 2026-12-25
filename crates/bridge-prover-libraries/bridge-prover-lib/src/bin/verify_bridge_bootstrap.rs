//! Owner deployment gate: bind an independently approved checkpoint to two
//! public GraphQL observations and verify attestations with the pinned library.
//! No proving, key generation, signing, or deployment is performed here.
use std::{collections::HashMap, io::Write, path::Path};

use anyhow::{ensure, Context, Result};
use attestation_bls_checker_circuit::attestation_data_parser as parser;
use bridge_gql_fetcher::{
    attestation_fetcher::{fetch_attestation_evidence, AttestationEvidence, ParsedAttestation},
    gql_client::{create_client, GqlProofBlock, DEFAULT_THREAD_ID_HEX},
};
use bridge_prover_lib::{
    bk_set_history::{genesis_bk_for_seed, BuildPolicy},
    block_id_tree::{build_layer_hashes_preimage, BlockIdMerkleTree},
    bootstrap::expected_seed_bk_commitment,
    prover_bk_set::ProverBkSet,
    AnchorMode,
};
use gosh_bls_verification::helpers;
use halo2_base::halo2_proofs::halo2curves::{bn256::Fr, ff::PrimeField};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signer {
    index: u16,
    public_key: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    schema_version: u32,
    approval_id: String,
    an_network: String,
    evm_chain_id: u64,
    thread_id: String,
    // The existing GraphQL consumer is the default single-thread height/seqno profile.
    seed_seqno: u64,
    anchor_level: u8,
    last_bk_set_update_seqno: u64,
    bk_set_commitment: String,
    prev_max_level_layer_hash: String,
    // For seed zero, pin and attest block 1 instead; the deploy anchor stays zero.
    attested_block_id: String,
    trusted_signers: Vec<Signer>,
}

fn hash32(value: &str) -> Result<[u8; 32]> {
    hex::decode(value.strip_prefix("0x").unwrap_or(value))?
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected a 32-byte hexadecimal value"))
}

fn scalar_le(value: &str) -> Result<[u8; 32]> {
    let mut bytes = hash32(value)?;
    bytes.reverse();
    ensure!(
        bool::from(Fr::from_repr(bytes).is_some()),
        "noncanonical field value"
    );
    Ok(bytes)
}

fn library_call<T>(f: impl FnOnce() -> T + std::panic::UnwindSafe) -> Result<T> {
    std::panic::catch_unwind(f)
        .map_err(|_| anyhow::anyhow!("pinned library rejected input encoding"))
}

fn load_checkpoint(path: &Path, pin: &str) -> Result<Checkpoint> {
    let approved_digest = hash32(pin).context("checkpoint SHA-256")?;
    let bytes = std::fs::read(path).context("read approved checkpoint")?;
    ensure!(
        Sha256::digest(&bytes)[..] == approved_digest,
        "checkpoint digest mismatch"
    );
    serde_json::from_slice(&bytes).context("decode approved checkpoint")
}

impl Checkpoint {
    fn mode(&self) -> Result<AnchorMode> {
        AnchorMode::from_level(self.anchor_level).map_err(anyhow::Error::msg)
    }

    fn witness_height(&self) -> u64 {
        self.seed_seqno.max(1)
    }

    fn validate(&self, evm_chain_id: u64) -> Result<HashMap<u16, Vec<u8>>> {
        ensure!(self.schema_version == 1, "unsupported checkpoint schema");
        ensure!(
            !self.approval_id.trim().is_empty() && !self.an_network.trim().is_empty(),
            "checkpoint requires owner approval and AN network identity"
        );
        ensure!(
            self.evm_chain_id == evm_chain_id,
            "checkpoint EVM chain mismatch"
        );
        ensure!(
            self.thread_id == DEFAULT_THREAD_ID_HEX,
            "unsupported thread profile"
        );
        let mode = self.mode()?;
        ensure!(
            self.seed_seqno.is_multiple_of(mode.stride()),
            "seed is not a bundle boundary"
        );
        ensure!(
            self.witness_height() <= u32::MAX as u64,
            "attestation sequence exceeds wire format"
        );
        ensure!(
            self.last_bk_set_update_seqno <= self.seed_seqno,
            "rotation cursor exceeds seed"
        );
        ensure!(
            scalar_le(&self.bk_set_commitment)? != [0; 32],
            "zero BK commitment"
        );
        let anchor = scalar_le(&self.prev_max_level_layer_hash)?;
        if self.seed_seqno == 0 {
            ensure!(
                anchor == [0; 32] && self.last_bk_set_update_seqno == 0,
                "genesis requires zero anchor and cursor"
            );
        } else {
            ensure!(anchor != [0; 32], "non-genesis requires nonzero anchor");
        }
        ensure!(
            hash32(&self.attested_block_id)? != [0; 32],
            "missing pinned attested block ID"
        );
        ensure!(
            !self.trusted_signers.is_empty()
                && self.trusted_signers.len() <= bridge_prover_lib::prover::MAX_BK_SET_SIZE,
            "trusted BK set is empty or exceeds registered capacity"
        );
        let mut keys = HashMap::new();
        for signer in &self.trusted_signers {
            ensure!(
                signer.index != bridge_poseidon::PADDING_SIGNER_INDEX,
                "reserved signer index"
            );
            let key = hex::decode(&signer.public_key).context("trusted public key hex")?;
            ensure!(key.len() == 48, "trusted public key must have 48 bytes");
            library_call(|| helpers::deserialize_g1_pubkey(&key))?;
            ensure!(
                keys.insert(signer.index, key).is_none(),
                "duplicate trusted signer index"
            );
        }
        Ok(keys)
    }

    // Foundry ffi interprets this hexadecimal output as five ABI uint256 words.
    fn abi_words(&self) -> Result<[u8; 160]> {
        let mut words = [0; 160];
        words[..32].copy_from_slice(&hash32(&self.bk_set_commitment)?);
        words[32..64].copy_from_slice(&hash32(&self.prev_max_level_layer_hash)?);
        for (index, value) in [
            self.seed_seqno,
            self.mode()?.stride(),
            self.last_bk_set_update_seqno,
        ]
        .into_iter()
        .enumerate()
        {
            words[(index + 2) * 32 + 24..(index + 3) * 32].copy_from_slice(&value.to_be_bytes());
        }
        Ok(words)
    }
}

fn verify_attestation(
    att: &ParsedAttestation,
    block: &GqlProofBlock,
    keys: &HashMap<u16, Vec<u8>>,
    threshold: usize,
    target: u32,
) -> Result<()> {
    ensure!(
        att.block_id == block.block_id && att.envelope_hash == block.envelope_hash,
        "attestation is not for the pinned block/envelope"
    );
    ensure!(
        att.block_seq_no as u64 == block.height && att.target_type == target,
        "attestation sequence or target mismatch"
    );
    let count = att.signature_occurrences.len();
    ensure!(
        count >= threshold && count <= keys.len(),
        "insufficient distinct trusted signers"
    );
    ensure!(
        att.signature_occurrences
            .iter()
            .all(|(index, n)| *n > 0 && keys.contains_key(index)),
        "unknown signer or zero occurrence count"
    );
    ensure!(
        att.raw_bytes.len() == 208 + count * 4 + 120,
        "unexpected canonical attestation envelope length"
    );
    ensure!(
        u64::from_le_bytes(att.raw_bytes[..8].try_into()?) == 192,
        "unexpected signature length prefix"
    );
    ensure!(
        parser::parse_num_signers(&att.raw_bytes) == count,
        "signer count mismatch"
    );
    let entries = parser::parse_signer_entries(&att.raw_bytes);
    ensure!(
        entries
            .iter()
            .all(|(i, n)| att.signature_occurrences.get(i) == Some(n))
            && entries
                .iter()
                .map(|(i, _)| i)
                .collect::<std::collections::HashSet<_>>()
                .len()
                == count,
        "canonical signer entries mismatch"
    );
    let data = parser::parse_attestation_data_bytes(&att.raw_bytes);
    ensure!(
        data[48..80] == block.block_id
            && data[84..116] == block.envelope_hash
            && u32::from_le_bytes(data[80..84].try_into()?) == att.block_seq_no
            && u32::from_le_bytes(data[116..120].try_into()?) == target,
        "canonical signed data mismatch"
    );
    let valid = library_call(|| {
        let signature =
            helpers::deserialize_g2_signature(parser::parse_signature_bytes(&att.raw_bytes));
        let public_keys = helpers::resolve_pubkeys(&entries, keys);
        let aggregate = helpers::compute_agg_pubkey(&public_keys);
        helpers::verify_bls_native(&signature, &aggregate, &helpers::compute_msg_hash(data))
    })?;
    ensure!(valid, "pinned library refused the attestation signature");
    Ok(())
}

fn verify_evidence(
    evidence: &AttestationEvidence,
    block: &GqlProofBlock,
    keys: &HashMap<u16, Vec<u8>>,
) -> Result<()> {
    match evidence {
        AttestationEvidence::Primary(att) => {
            verify_attestation(att, block, keys, (2 * keys.len()).div_ceil(3), 0)
        },
        AttestationEvidence::Fallback {
            primary,
            fallback,
        } => {
            let threshold = keys.len() / 2 + 1;
            verify_attestation(primary, block, keys, threshold, 0)?;
            verify_attestation(fallback, block, keys, threshold, 1)
        },
    }
}

fn validate_block(
    checkpoint: &Checkpoint,
    block: &GqlProofBlock,
    keys: &HashMap<u16, Vec<u8>>,
) -> Result<()> {
    ensure!(
        block.height == checkpoint.witness_height()
            && hex::encode(block.thread_id.as_bytes()) == checkpoint.thread_id,
        "block position or thread mismatch"
    );
    ensure!(
        block.block_id == hash32(&checkpoint.attested_block_id)?,
        "pinned block ID mismatch"
    );
    let leaves = block
        .block_merkle_tree_leaves
        .context("block has no canonical ID leaves")?;
    ensure!(
        BlockIdMerkleTree::from_leaves(leaves).root == block.block_id,
        "block ID tree does not match pinned block"
    );
    let trusted_commitment = library_call(|| ProverBkSet::from_pubkeys(keys, 0).commitment)?;
    ensure!(
        leaves[2] == trusted_commitment,
        "outgoing BK set differs from trusted checkpoint"
    );
    if checkpoint.seed_seqno != 0 {
        let count = block.history_proofs.len();
        ensure!(
            (1..=10).contains(&count) && block.history_proofs.keys().copied().eq(1..=count as u8),
            "seed history must contain consecutive layers 1 through at most 10"
        );
        let roots: Vec<_> = block.history_proofs.values().copied().collect();
        let preimage = build_layer_hashes_preimage(count, &roots);
        ensure!(
            bridge_poseidon::poseidon_hash_bytes(&preimage) == leaves[0],
            "seed history does not match block ID leaf"
        );
        let anchor = block
            .history_proofs
            .get(&checkpoint.anchor_level)
            .context("missing seed layer root")?;
        ensure!(
            *anchor == scalar_le(&checkpoint.prev_max_level_layer_hash)?,
            "seed layer root mismatch"
        );
    }
    let active = if checkpoint.seed_seqno == 0 {
        leaves[2]
    } else {
        expected_seed_bk_commitment(
            &leaves,
            checkpoint.seed_seqno,
            checkpoint.last_bk_set_update_seqno,
        )
    };
    ensure!(
        active == scalar_le(&checkpoint.bk_set_commitment)?,
        "deployment BK commitment mismatch"
    );
    Ok(())
}

fn endpoints(primary: &str, independent: &str) -> Result<()> {
    let a = reqwest::Url::parse(primary)?;
    let b = reqwest::Url::parse(independent)?;
    for url in [&a, &b] {
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
            "invalid public endpoint"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "use public endpoints without credentials"
        );
    }
    ensure!(
        a.origin() != b.origin(),
        "independent endpoint must have a different origin"
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ensure!(
        args.len() == 10,
        "usage: --checkpoint FILE --sha256 PIN --endpoint URL --independent-endpoint URL \
         --evm-chain-id ID"
    );
    let mut options = HashMap::new();
    for pair in args.chunks_exact(2) {
        ensure!(
            options.insert(pair[0].as_str(), pair[1].as_str()).is_none(),
            "duplicate option"
        );
    }
    for key in options.keys() {
        ensure!(
            [
                "--checkpoint",
                "--sha256",
                "--endpoint",
                "--independent-endpoint",
                "--evm-chain-id"
            ]
            .contains(key),
            "unknown option"
        );
    }
    let checkpoint = load_checkpoint(Path::new(options["--checkpoint"]), options["--sha256"])?;
    let keys = checkpoint.validate(options["--evm-chain-id"].parse()?)?;
    endpoints(options["--endpoint"], options["--independent-endpoint"])?;
    for endpoint in [options["--endpoint"], options["--independent-endpoint"]] {
        let client = create_client(endpoint).context("create public checkpoint client")?;
        let block = client
            .query_proof_block_by_seqno(checkpoint.witness_height())
            .await
            .context("fetch pinned checkpoint block")?;
        validate_block(&checkpoint, &block, &keys)?;
        let evidence = fetch_attestation_evidence(&client, checkpoint.witness_height() as u32)
            .await
            .context("fetch pinned checkpoint attestations")?;
        verify_evidence(&evidence, &block, &keys)?;
        let active = genesis_bk_for_seed(&client, checkpoint.seed_seqno, &BuildPolicy::default())
            .await
            .context("cross-check active BK set and rotation cursor")?;
        ensure!(
            active.last_bk_set_update_seq_no == checkpoint.last_bk_set_update_seqno,
            "rotation cursor differs from independently approved checkpoint"
        );
        ensure!(
            active.set.commitment == scalar_le(&checkpoint.bk_set_commitment)?,
            "active BK set differs from independently approved checkpoint"
        );
    }
    eprintln!(
        "Bootstrap approved: {} (AN {}, EVM {})",
        checkpoint.approval_id, checkpoint.an_network, checkpoint.evm_chain_id
    );
    std::io::stdout()
        .write_all(format!("0x{}", hex::encode(checkpoint.abi_words()?)).as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bridge_gql_fetcher::types::ThreadIdentifier;
    use bridge_test_data_gen::{
        bls,
        types::{
            AckiNackiEnvelopeHash, AttestationData, AttestationTargetType, BlockIdentifier,
            BlockSeqNo, Envelope,
        },
    };

    use super::*;

    fn history_leaf(roots: &[[u8; 32]]) -> [u8; 32] {
        // Independent encoding of the registered preimage for these unit fixtures.
        let mut preimage = [0; 331];
        preimage[0] = roots.len() as u8;
        for level in 1..=10 {
            let offset = 1 + (level - 1) * 33;
            preimage[offset] = level as u8;
            if let Some(root) = roots.get(level - 1) {
                preimage[offset + 1..offset + 33].copy_from_slice(root);
            }
        }
        bridge_poseidon::poseidon_hash_bytes(&preimage)
    }

    fn fixture(
        seed: u64,
        rotation: bool,
    ) -> (
        Checkpoint,
        GqlProofBlock,
        HashMap<u16, Vec<u8>>,
        Vec<bls::Secret>,
    ) {
        let pairs: Vec<_> = (0..5).map(|_| bls::gen_keypair()).collect();
        let keys: HashMap<_, _> = pairs
            .iter()
            .enumerate()
            .map(|(i, (_, public))| (i as u16, public.to_bytes().to_vec()))
            .collect();
        let outgoing = ProverBkSet::from_pubkeys(&keys, 0).commitment;
        let mut leaves = [[0; 32]; 16];
        leaves[2] = outgoing;
        // A distinct canonical incoming-set value tests L3 selection independently
        // of the set that actually signs this rotation block.
        leaves[3][0] = 9;
        let mut anchor = [0; 32];
        if seed != 0 {
            anchor[0] = 4;
        }
        leaves[0] = history_leaf(&[anchor]);
        let root = BlockIdMerkleTree::from_leaves(leaves).root;
        let big = |mut x: [u8; 32]| {
            x.reverse();
            hex::encode(x)
        };
        let checkpoint = Checkpoint {
            schema_version: 1,
            approval_id: "synthetic-owner-checkpoint".into(),
            an_network: "synthetic-unit-network".into(),
            evm_chain_id: 421614,
            thread_id: DEFAULT_THREAD_ID_HEX.into(),
            seed_seqno: seed,
            anchor_level: 1,
            last_bk_set_update_seqno: if rotation { seed } else { 0 },
            bk_set_commitment: big(if rotation { leaves[3] } else { outgoing }),
            prev_max_level_layer_hash: big(anchor),
            attested_block_id: hex::encode(root),
            trusted_signers: keys
                .iter()
                .map(|(index, key)| Signer {
                    index: *index,
                    public_key: hex::encode(key),
                })
                .collect(),
        };
        let block = GqlProofBlock {
            id: hex::encode(root),
            block_id: root,
            thread_id: ThreadIdentifier::default(),
            height: seed.max(1),
            envelope_hash: [7; 32],
            tracked_ext_out_messages_root: [0; 32],
            tracked_ext_out_messages: BTreeMap::new(),
            history_proofs: BTreeMap::from([(1, anchor)]),
            block_merkle_tree_leaves: Some(leaves),
        };
        (
            checkpoint,
            block,
            keys,
            pairs.into_iter().map(|(secret, _)| secret).collect(),
        )
    }

    fn attestation(
        block: &GqlProofBlock,
        secrets: &[bls::Secret],
        n: usize,
        target: AttestationTargetType,
    ) -> ParsedAttestation {
        let data = AttestationData {
            parent_block_id: BlockIdentifier([8; 32]),
            block_id: BlockIdentifier(block.block_id),
            block_seq_no: BlockSeqNo(block.height as u32),
            envelope_hash: AckiNackiEnvelopeHash(block.envelope_hash),
            target_type: target,
        };
        let signatures: Vec<_> = secrets
            .iter()
            .take(n)
            .map(|secret| bls::sign(secret, &data).unwrap())
            .collect();
        let signature = signatures
            .iter()
            .skip(1)
            .fold(signatures[0].clone(), |aggregate, signature| {
                bls::merge(&aggregate, signature).unwrap()
            });
        let occurrences: HashMap<_, _> = (0..n as u16).map(|index| (index, 1)).collect();
        let raw_bytes = bincode::serialize(&Envelope {
            aggregated_signature: signature,
            signature_occurrences: occurrences.clone(),
            data,
        })
        .unwrap();
        ParsedAttestation {
            raw_bytes,
            parent_block_id: [8; 32],
            block_id: block.block_id,
            block_seq_no: block.height as u32,
            envelope_hash: block.envelope_hash,
            target_type: if target == AttestationTargetType::Primary {
                0
            } else {
                1
            },
            signature_occurrences: occurrences,
        }
    }

    #[test]
    fn ordinary_seed_checks_native_attestation_and_approved_position() {
        let (checkpoint, block, keys, secrets) = fixture(1024, false);
        checkpoint.validate(421614).unwrap();
        validate_block(&checkpoint, &block, &keys).unwrap();
        verify_evidence(
            &AttestationEvidence::Primary(attestation(
                &block,
                &secrets,
                4,
                AttestationTargetType::Primary,
            )),
            &block,
            &keys,
        )
        .unwrap();
        assert!(checkpoint.validate(1).is_err());
        let mut wrong = checkpoint.clone();
        wrong.attested_block_id = "00".repeat(32);
        assert!(validate_block(&wrong, &block, &keys).is_err());
        let mut wrong = checkpoint.clone();
        wrong.prev_max_level_layer_hash = format!("{:064x}", 5);
        assert!(validate_block(&wrong, &block, &keys).is_err());
        let mut wrong = block.clone();
        wrong.block_merkle_tree_leaves.as_mut().unwrap()[4][0] = 1;
        assert!(validate_block(&checkpoint, &wrong, &keys).is_err());
    }

    #[test]
    fn seed_history_must_match_the_block_id_leaf() {
        let (mut checkpoint, mut block, keys, _) = fixture(1024, false);
        let leaves = block.block_merkle_tree_leaves.as_mut().unwrap();
        leaves[0] = [0; 32];
        block.block_id = BlockIdMerkleTree::from_leaves(*leaves).root;
        block.id = hex::encode(block.block_id);
        checkpoint.attested_block_id = block.id.clone();
        let error = validate_block(&checkpoint, &block, &keys).unwrap_err();
        assert!(error
            .to_string()
            .contains("history does not match block ID leaf"));
    }

    #[test]
    fn consecutive_history_supports_both_anchor_levels_and_ten_layers() {
        for (count, level) in [(1, 1), (2, 2), (10, 2)] {
            let (mut checkpoint, mut block, keys, _) = fixture(16384, false);
            let roots: Vec<[u8; 32]> = (1..=count)
                .map(|index| {
                    let mut root = [0; 32];
                    root[0] = index;
                    root
                })
                .collect();
            block.history_proofs = (1..=count).zip(roots.iter().copied()).collect();
            let leaves = block.block_merkle_tree_leaves.as_mut().unwrap();
            leaves[0] = history_leaf(&roots);
            block.block_id = BlockIdMerkleTree::from_leaves(*leaves).root;
            block.id = hex::encode(block.block_id);
            checkpoint.attested_block_id = block.id.clone();
            checkpoint.anchor_level = level;
            let mut anchor = roots[level as usize - 1];
            anchor.reverse();
            checkpoint.prev_max_level_layer_hash = hex::encode(anchor);
            checkpoint.validate(421614).unwrap();
            validate_block(&checkpoint, &block, &keys).unwrap();
        }
    }

    #[test]
    fn malformed_history_shape_is_refused_without_panicking() {
        let (checkpoint, block, keys, _) = fixture(1024, false);
        for levels in [vec![], vec![0], vec![1, 3], (1..=11).collect()] {
            let mut invalid = block.clone();
            invalid.history_proofs = levels.into_iter().map(|level| (level, [0; 32])).collect();
            let error = validate_block(&checkpoint, &invalid, &keys).unwrap_err();
            assert!(error.to_string().contains("consecutive layers"));
        }
    }

    #[test]
    fn fallback_requires_both_rounds_with_distinct_signer_majorities() {
        let (_, block, keys, secrets) = fixture(1024, false);
        let primary = attestation(&block, &secrets, 3, AttestationTargetType::Primary);
        assert!(verify_evidence(
            &AttestationEvidence::Primary(primary.clone()),
            &block,
            &keys
        )
        .is_err());
        let fallback = attestation(&block, &secrets, 3, AttestationTargetType::Fallback);
        verify_evidence(
            &AttestationEvidence::Fallback {
                primary: primary.clone(),
                fallback,
            },
            &block,
            &keys,
        )
        .unwrap();
        let short = attestation(&block, &secrets, 2, AttestationTargetType::Fallback);
        assert!(verify_evidence(
            &AttestationEvidence::Fallback {
                primary,
                fallback: short
            },
            &block,
            &keys
        )
        .is_err());
    }

    #[test]
    fn rotation_uses_outgoing_signers_but_deploys_the_incoming_commitment() {
        let (checkpoint, block, keys, secrets) = fixture(1024, true);
        validate_block(&checkpoint, &block, &keys).unwrap();
        verify_evidence(
            &AttestationEvidence::Primary(attestation(
                &block,
                &secrets,
                4,
                AttestationTargetType::Primary,
            )),
            &block,
            &keys,
        )
        .unwrap();
        let mut wrong = checkpoint.clone();
        wrong.last_bk_set_update_seqno = 0;
        assert!(validate_block(&wrong, &block, &keys).is_err());
        assert_eq!(
            &checkpoint.abi_words().unwrap()[24..32],
            &9u64.to_be_bytes()
        );
    }

    #[test]
    fn genesis_requires_pinned_block_one_and_keeps_zero_anchor_and_cursor() {
        let (checkpoint, block, keys, secrets) = fixture(0, false);
        checkpoint.validate(421614).unwrap();
        validate_block(&checkpoint, &block, &keys).unwrap();
        verify_evidence(
            &AttestationEvidence::Primary(attestation(
                &block,
                &secrets,
                4,
                AttestationTargetType::Primary,
            )),
            &block,
            &keys,
        )
        .unwrap();
        let words = checkpoint.abi_words().unwrap();
        assert_eq!(&words[32..96], &[0; 64]);
        assert_eq!(&words[120..128], &1024u64.to_be_bytes());
        assert_eq!(&words[128..160], &[0; 32]);
        let mut wrong = checkpoint.clone();
        wrong.last_bk_set_update_seqno = 1;
        assert!(wrong.validate(421614).is_err());
    }

    #[test]
    fn checkpoint_pin_and_distinct_origins_are_required() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("checkpoint.json");
        std::fs::write(&path, b"{}").unwrap();
        assert!(load_checkpoint(&path, &"00".repeat(32)).is_err());
        assert!(endpoints("https://one.example/graphql", "https://one.example/alias").is_err());
        assert!(endpoints("https://one.example/graphql", "https://two.example/graphql").is_ok());
        assert!(endpoints("https://user:password@one.example", "https://two.example").is_err());
    }
}
