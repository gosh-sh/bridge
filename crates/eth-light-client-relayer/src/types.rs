//! Beacon `LightClientFinalityUpdate` parse + step public-input packing.
//!
//! Layout matches `eth-light-client-prover/src/step.rs` (`STEP_INSTANCE_LEN =
//! 14`) and `EthBeaconLightClient._parsePublicInputs`.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::RelayerError;

/// 32 slots/epoch × 256 epochs/period.
pub const SLOTS_PER_SYNC_PERIOD: u64 = 32 * 256;
/// Step circuit public inputs.
pub const STEP_INSTANCE_LEN: usize = 14;
pub const PUBLIC_INPUT_BYTES: usize = STEP_INSTANCE_LEN * 32;
/// Index of `gloas_fork_slot` in the step public inputs.
pub const STEP_GLOAS_FORK_SLOT_INDEX: usize = 10;
/// Indices of the signing domain in the step public inputs: the two halves
/// of `genesis_validators_root` and the fork version.
pub const STEP_GENESIS_VALIDATORS_ROOT_HI_INDEX: usize = 11;
pub const STEP_GENESIS_VALIDATORS_ROOT_LO_INDEX: usize = 12;
pub const STEP_FORK_VERSION_INDEX: usize = 13;
/// Rotate PI: 12 accumulator limbs +
/// current/next/period/gloas_fork_slot/attested_slot, then the two halves of
/// `genesis_validators_root` and the fork version.
pub const ROTATE_ACCUMULATOR_LIMBS: usize = 12;
pub const ROTATE_INSTANCE_LEN: usize = ROTATE_ACCUMULATOR_LIMBS + 8;
/// Index of `period` in the rotate public inputs.
pub const ROTATE_PERIOD_INDEX: usize = ROTATE_ACCUMULATOR_LIMBS + 2;
/// Index of `gloas_fork_slot` in the rotate public inputs.
pub const ROTATE_GLOAS_FORK_SLOT_INDEX: usize = ROTATE_ACCUMULATOR_LIMBS + 3;
/// Index of `attested_slot` in the rotate public inputs.
pub const ROTATE_ATTESTED_SLOT_INDEX: usize = ROTATE_ACCUMULATOR_LIMBS + 4;
/// Indices of the signing domain in the rotate public inputs.
pub const ROTATE_GENESIS_VALIDATORS_ROOT_HI_INDEX: usize = ROTATE_ACCUMULATOR_LIMBS + 5;
pub const ROTATE_GENESIS_VALIDATORS_ROOT_LO_INDEX: usize = ROTATE_ACCUMULATOR_LIMBS + 6;
pub const ROTATE_FORK_VERSION_INDEX: usize = ROTATE_ACCUMULATOR_LIMBS + 7;
/// `gloas_fork_slot` of a network that has not scheduled Gloas.
pub const GLOAS_NOT_SCHEDULED: u64 = u64::MAX;

/// The contract holds a real Gloas slot, not "not scheduled" / unset.
pub fn gloas_is_scheduled(slot: u64, is_set: bool) -> bool {
    is_set && slot != GLOAS_NOT_SCHEDULED
}

/// Signing-domain inputs the beacon source resolved for one update: the
/// `fork_version` active in the slot before `signature_slot`, which is the one
/// the committee signs with (fork schedule from `/eth/v1/config/spec`) and the
/// network `genesis_validators_root` (`/eth/v1/beacon/genesis`).
///
/// Handed to the prover subprocess as `BEACON_FORK_VERSION` /
/// `BEACON_GENESIS_VALIDATORS_ROOT`. Both are public inputs of the proof: the
/// contract takes the root of its own network and the version its
/// `getForkSchedule` gives for the attested slot. `None` leaves the prover on
/// its own environment, whose default is mainnet Fulu.
///
/// `gloas_fork_slot` goes out as `BEACON_GLOAS_FORK_SLOT`. The daemon
/// overwrites the beacon-spec value with `getGloasForkSlot()` before prove:
/// the contract requires `pi.gloasForkSlot == _gloasForkSlot`. The beacon
/// value is kept only to refuse a prove whose gindices would disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeaconChainParams {
    pub fork_version: [u8; 4],
    pub genesis_validators_root: [u8; 32],
    pub gloas_fork_slot: u64,
}

impl BeaconChainParams {
    pub const ENV_FORK_VERSION: &'static str = "BEACON_FORK_VERSION";
    pub const ENV_GENESIS_VALIDATORS_ROOT: &'static str = "BEACON_GENESIS_VALIDATORS_ROOT";
    pub const ENV_GLOAS_FORK_SLOT: &'static str = "BEACON_GLOAS_FORK_SLOT";

    pub fn fork_version_hex(&self) -> String {
        format!("0x{}", hex::encode(self.fork_version))
    }

    pub fn genesis_validators_root_hex(&self) -> String {
        format!("0x{}", hex::encode(self.genesis_validators_root))
    }
}

/// `getForkSchedule`: the first slot of each fork and its version.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForkSchedule(pub BTreeMap<u64, [u8; 4]>);

impl ForkSchedule {
    /// The version the contract expects of a header attested at `slot`.
    pub fn version_at(&self, slot: u64) -> Option<[u8; 4]> {
        self.0.range(..=slot).next_back().map(|(_, v)| *v)
    }

    /// Why the contract would refuse a proof signed under `fork_version` for
    /// a header attested at `slot`, `None` when it would not.
    pub fn refusal(&self, fork_version: [u8; 4], slot: u64) -> Option<String> {
        if self.0.is_empty() {
            return Some(
                "getForkSchedule is empty (exit 263); run bridge-owner set-fork-schedule".into(),
            );
        }
        let expected = self.version_at(slot);
        if expected == Some(fork_version) {
            return None;
        }
        Some(format!(
            "the update is signed under fork version 0x{}, the contract expects {} at attested \
             slot {slot} (exit 265); if Ethereum has forked, run bridge-owner set-fork-schedule",
            hex::encode(fork_version),
            expected.map_or("none".into(), |v| format!("0x{}", hex::encode(v)))
        ))
    }
}

/// Parsed Altair light-client finality update (beacon REST shape).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinalityUpdate {
    pub attested_slot: u64,
    pub finalized_slot: u64,
    /// Slot the sync aggregate was signed in (`signature_slot`); the fork
    /// version of the signing domain is the one active in the slot before it.
    /// Falls back to `attested_slot + 1` when the JSON omits it.
    pub signature_slot: u64,
    pub attested_state_root: [u8; 32],
    pub finalized_beacon_root: [u8; 32],
    pub execution_block_hash: [u8; 32],
    pub participation: u64,
    /// Original JSON, written to disk for the subprocess prover.
    pub raw_json: String,
    /// Bootstrap or `updates?start_period=P-1` JSON (512 pubkeys). Empty in
    /// unit tests.
    pub committee_json: String,
    /// Signing domain for the prover; filled by [`crate::HttpBeaconSource`].
    pub chain: Option<BeaconChainParams>,
    /// A fork activated between the attested header and the signature: the
    /// contract reads the version at the attested slot and refuses it.
    pub crosses_fork: bool,
}

impl FinalityUpdate {
    pub fn period(&self) -> u64 {
        self.finalized_slot / SLOTS_PER_SYNC_PERIOD
    }

    /// Period of the committee that signed the attested header (the one whose
    /// commitment the step proof exposes as public input 5): the period of
    /// the signature slot, the next one for the last header of a period.
    pub fn signing_period(&self) -> u64 {
        self.signature_slot / SLOTS_PER_SYNC_PERIOD
    }

    /// The period whose `/updates` answer carries the signing committee as
    /// its `next_sync_committee`.
    pub fn committee_update_period(&self) -> u64 {
        self.signing_period().saturating_sub(1)
    }
}

/// Opcode operands for `submitUpdate` (step circuit).
#[derive(Clone, Debug)]
pub struct StepProofBundle {
    pub parsed: StepPublicInputs,
    pub public_inputs: Vec<u8>,
    pub proof: Vec<u8>,
}

impl StepProofBundle {
    /// Load a prove-one / export_step_vk_blob output directory.
    pub fn from_dir(dir: &std::path::Path) -> Result<Self, RelayerError> {
        let public_inputs = std::fs::read(dir.join("step_public_inputs.bin"))
            .or_else(|_| std::fs::read(dir.join("public_inputs.bin")))
            .map_err(|e| RelayerError::other(format!("read public_inputs: {e}")))?;
        let proof = std::fs::read(dir.join("step_proof_blake2b.bin"))
            .or_else(|_| std::fs::read(dir.join("proof.bin")))
            .map_err(|e| RelayerError::other(format!("read proof: {e}")))?;
        if public_inputs.len() != PUBLIC_INPUT_BYTES {
            return Err(RelayerError::other(format!(
                "public_inputs len {} != {PUBLIC_INPUT_BYTES}",
                public_inputs.len()
            )));
        }
        let finalized_slot = u64::from_le_bytes(public_inputs[32..40].try_into().unwrap());
        let attested_slot = u64::from_le_bytes(public_inputs[0..8].try_into().unwrap());
        Ok(Self {
            parsed: StepPublicInputs {
                attested_slot,
                finalized_slot,
                finalized_beacon_root: [0u8; 32],
                participation: 0,
                committee_commitment: {
                    let mut c = [0u8; 32];
                    c.copy_from_slice(&public_inputs[5 * 32..6 * 32]);
                    c
                },
                execution_block_hash: [0u8; 32],
                attested_state_root: [0u8; 32],
                gloas_fork_slot: u64::from_le_bytes(
                    public_inputs
                        [STEP_GLOAS_FORK_SLOT_INDEX * 32..STEP_GLOAS_FORK_SLOT_INDEX * 32 + 8]
                        .try_into()
                        .unwrap(),
                ),
                genesis_validators_root: hi_lo_root(
                    &public_inputs,
                    STEP_GENESIS_VALIDATORS_ROOT_HI_INDEX,
                ),
                fork_version: fork_version_word(&public_inputs, STEP_FORK_VERSION_INDEX),
            },
            public_inputs,
            proof,
        })
    }
}

/// Decoded step PI (same order as the 14 LE Fr words).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepPublicInputs {
    pub attested_slot: u64,
    pub finalized_slot: u64,
    pub finalized_beacon_root: [u8; 32],
    pub participation: u64,
    pub committee_commitment: [u8; 32],
    pub execution_block_hash: [u8; 32],
    pub attested_state_root: [u8; 32],
    pub gloas_fork_slot: u64,
    pub genesis_validators_root: [u8; 32],
    pub fork_version: [u8; 4],
}

/// Opcode operands for `submitRotate`.
#[derive(Clone, Debug)]
pub struct RotateProofBundle {
    pub public_inputs: Vec<u8>,
    pub proof: Vec<u8>,
    pub period: u64,
    pub attested_slot: u64,
}

impl RotateProofBundle {
    pub fn from_dir(dir: &std::path::Path) -> Result<Self, RelayerError> {
        let public_inputs = std::fs::read(dir.join("rotate_public_inputs.bin"))
            .map_err(|e| RelayerError::other(format!("read rotate_public_inputs.bin: {e}")))?;
        let proof = std::fs::read(dir.join("rotate_proof_blake2b.bin"))
            .map_err(|e| RelayerError::other(format!("read rotate_proof_blake2b.bin: {e}")))?;
        let want = ROTATE_INSTANCE_LEN * 32;
        if public_inputs.len() < want {
            return Err(RelayerError::other(format!(
                "rotate PI len {} < {want}",
                public_inputs.len()
            )));
        }
        let off = ROTATE_PERIOD_INDEX * 32;
        let period = u64::from_le_bytes(public_inputs[off..off + 8].try_into().unwrap());
        let attested_off = ROTATE_ATTESTED_SLOT_INDEX * 32;
        let attested_slot = u64::from_le_bytes(
            public_inputs[attested_off..attested_off + 8]
                .try_into()
                .unwrap(),
        );
        Ok(Self {
            public_inputs,
            proof,
            period,
            attested_slot,
        })
    }
}

pub fn parse_finality_update(json: &str) -> Result<FinalityUpdate, RelayerError> {
    let v: Value = serde_json::from_str(json)
        .map_err(|e| RelayerError::beacon(format!("finality_update JSON: {e}")))?;
    let data = if v.get("data").is_some() {
        &v["data"]
    } else {
        &v
    };
    let attested = beacon_header(data, "attested_header")?;
    let finalized = beacon_header(data, "finalized_header")?;
    // Gloas headers carry `execution_block_hash` (the payload bid's parent
    // block hash); Deneb..Fulu ones the full `execution` payload header.
    let fh = &data["finalized_header"];
    let exec_hash = hex32(
        fh["execution_block_hash"]
            .as_str()
            .or_else(|| fh["execution"]["block_hash"].as_str())
            .ok_or_else(|| {
                RelayerError::beacon(
                    "missing finalized_header.execution_block_hash / execution.block_hash",
                )
            })?,
    )?;
    let bits = data["sync_aggregate"]["sync_committee_bits"]
        .as_str()
        .ok_or_else(|| RelayerError::beacon("missing sync_committee_bits"))?;
    let signature_slot = if data.get("signature_slot").is_some() {
        parse_u64_field(&data["signature_slot"], "signature_slot")?
    } else {
        attested.0 + 1
    };
    Ok(FinalityUpdate {
        attested_slot: attested.0,
        finalized_slot: finalized.0,
        signature_slot,
        attested_state_root: attested.1,
        finalized_beacon_root: finalized.1,
        execution_block_hash: exec_hash,
        participation: popcount_bits(bits)?,
        raw_json: json.to_string(),
        committee_json: String::new(),
        chain: None,
        crosses_fork: false,
    })
}

fn beacon_header(data: &Value, which: &str) -> Result<(u64, [u8; 32]), RelayerError> {
    let h = &data[which]["beacon"];
    let slot = parse_u64_field(&h["slot"], &format!("{which}.beacon.slot"))?;
    let root = hex32(
        h["state_root"]
            .as_str()
            .ok_or_else(|| RelayerError::beacon(format!("missing {which}.beacon.state_root")))?,
    )?;
    Ok((slot, root))
}

fn parse_u64_field(v: &Value, name: &str) -> Result<u64, RelayerError> {
    if let Some(n) = v.as_u64() {
        return Ok(n);
    }
    let s = v
        .as_str()
        .ok_or_else(|| RelayerError::beacon(format!("missing {name}")))?;
    s.parse::<u64>()
        .map_err(|e| RelayerError::beacon(format!("{name}={s}: {e}")))
}

fn hex32(s: &str) -> Result<[u8; 32], RelayerError> {
    let raw = hex::decode(s.trim_start_matches("0x"))
        .map_err(|e| RelayerError::beacon(format!("hex {s}: {e}")))?;
    raw.try_into()
        .map_err(|_| RelayerError::beacon(format!("expected 32 bytes, got {s}")))
}

fn popcount_bits(hex_bits: &str) -> Result<u64, RelayerError> {
    let raw = hex::decode(hex_bits.trim_start_matches("0x"))
        .map_err(|e| RelayerError::beacon(format!("sync_committee_bits: {e}")))?;
    Ok(raw.iter().map(|b| u64::from(b.count_ones())).sum())
}

/// Pack 14 LE-Fr words. 32-byte roots are split `hi = root[0..16] ‖ 0`,
/// `lo = root[16..32] ‖ 0` (circuit `node_hi_lo` / contract `(hi<<128)|lo`).
pub fn pack_step_public_inputs(
    update: &FinalityUpdate,
    committee_commitment: [u8; 32],
) -> (Vec<u8>, StepPublicInputs) {
    let parsed = StepPublicInputs {
        attested_slot: update.attested_slot,
        finalized_slot: update.finalized_slot,
        finalized_beacon_root: update.finalized_beacon_root,
        participation: update.participation,
        committee_commitment,
        execution_block_hash: update.execution_block_hash,
        attested_state_root: update.attested_state_root,
        gloas_fork_slot: update
            .chain
            .map_or(GLOAS_NOT_SCHEDULED, |c| c.gloas_fork_slot),
        genesis_validators_root: update.chain.map_or([0; 32], |c| c.genesis_validators_root),
        fork_version: update.chain.map_or([0; 4], |c| c.fork_version),
    };
    let mut out = Vec::with_capacity(PUBLIC_INPUT_BYTES);
    out.extend_from_slice(&u64_le_fr(parsed.attested_slot));
    out.extend_from_slice(&u64_le_fr(parsed.finalized_slot));
    let (bh, bl) = root_hi_lo(&parsed.finalized_beacon_root);
    out.extend_from_slice(&bh);
    out.extend_from_slice(&bl);
    out.extend_from_slice(&u64_le_fr(parsed.participation));
    out.extend_from_slice(&parsed.committee_commitment);
    let (eh, el) = root_hi_lo(&parsed.execution_block_hash);
    out.extend_from_slice(&eh);
    out.extend_from_slice(&el);
    let (sh, sl) = root_hi_lo(&parsed.attested_state_root);
    out.extend_from_slice(&sh);
    out.extend_from_slice(&sl);
    out.extend_from_slice(&u64_le_fr(parsed.gloas_fork_slot));
    let (gh, gl) = root_hi_lo(&parsed.genesis_validators_root);
    out.extend_from_slice(&gh);
    out.extend_from_slice(&gl);
    out.extend_from_slice(&u64_le_fr(u64::from(u32::from_be_bytes(
        parsed.fork_version,
    ))));
    (out, parsed)
}

pub fn u64_le_fr(n: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..8].copy_from_slice(&n.to_le_bytes());
    out
}

fn root_hi_lo(root: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let mut hi = [0u8; 32];
    let mut lo = [0u8; 32];
    hi[..16].copy_from_slice(&root[..16]);
    lo[..16].copy_from_slice(&root[16..]);
    (hi, lo)
}

/// The 32-byte root whose halves are the words `hi_index` and the one after.
pub(crate) fn hi_lo_root(public_inputs: &[u8], hi_index: usize) -> [u8; 32] {
    let mut root = [0u8; 32];
    root[..16].copy_from_slice(&public_inputs[hi_index * 32..hi_index * 32 + 16]);
    root[16..].copy_from_slice(&public_inputs[(hi_index + 1) * 32..(hi_index + 1) * 32 + 16]);
    root
}

/// A fork version, which the circuits expose as a big-endian number.
pub(crate) fn fork_version_word(public_inputs: &[u8], index: usize) -> [u8; 4] {
    let mut version: [u8; 4] = public_inputs[index * 32..index * 32 + 4]
        .try_into()
        .expect("4 bytes");
    version.reverse();
    version
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_json(attested: u64, finalized: u64) -> String {
        let root = format!("0x{}", "11".repeat(32));
        let hash = format!("0x{}", "22".repeat(32));
        // 64 zero bytes → participation 0, plus one 0xff byte would be more;
        // use a single 0x01 at the end of 64 bytes.
        let bits = format!("0x{}01", "00".repeat(63));
        format!(
            r#"{{"data":{{
              "attested_header":{{"beacon":{{"slot":"{attested}","state_root":"{root}"}}}},
              "finalized_header":{{
                "beacon":{{"slot":"{finalized}","state_root":"{root}"}},
                "execution":{{"block_hash":"{hash}"}}
              }},
              "sync_aggregate":{{"sync_committee_bits":"{bits}"}}
            }}}}"#
        )
    }

    #[test]
    fn parses_slots_and_period() {
        let u = parse_finality_update(&sample_json(8192, 8190)).unwrap();
        assert_eq!(u.attested_slot, 8192);
        assert_eq!(u.finalized_slot, 8190);
        assert_eq!(u.period(), 0);
        assert_eq!(u.participation, 1);
        assert_eq!(u.execution_block_hash[0], 0x22);
    }

    #[test]
    fn period_boundary() {
        let u = parse_finality_update(&sample_json(16384, 16384)).unwrap();
        assert_eq!(u.period(), 2);
    }

    #[test]
    fn packed_pi_is_14_words() {
        let mut u = parse_finality_update(&sample_json(5, 4)).unwrap();
        let (bytes, parsed) = pack_step_public_inputs(&u, [0xAB; 32]);
        assert_eq!(bytes.len(), PUBLIC_INPUT_BYTES);
        assert_eq!(parsed.finalized_slot, 4);
        assert_eq!(&bytes[..8], &5u64.to_le_bytes());
        assert_eq!(
            &bytes[STEP_GLOAS_FORK_SLOT_INDEX * 32..STEP_GLOAS_FORK_SLOT_INDEX * 32 + 8],
            &u64::MAX.to_le_bytes()
        );
        u.chain = Some(BeaconChainParams {
            fork_version: [0x90, 0, 0, 0x76],
            genesis_validators_root: [0xd8; 32],
            gloas_fork_slot: 11_296_768,
        });
        let (bytes, parsed) = pack_step_public_inputs(&u, [0xAB; 32]);
        assert_eq!(parsed.gloas_fork_slot, 11_296_768);
        assert_eq!(
            &bytes[STEP_GLOAS_FORK_SLOT_INDEX * 32..STEP_GLOAS_FORK_SLOT_INDEX * 32 + 8],
            &11_296_768u64.to_le_bytes()
        );
        assert_eq!(bytes.len(), 14 * 32);
        assert_eq!(&bytes[13 * 32..13 * 32 + 4], &0x9000_0076u32.to_le_bytes());

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("step_public_inputs.bin"), &bytes).unwrap();
        std::fs::write(dir.path().join("step_proof_blake2b.bin"), [1]).unwrap();
        let read = StepProofBundle::from_dir(dir.path()).unwrap().parsed;
        assert_eq!(read.genesis_validators_root, [0xd8; 32]);
        assert_eq!(read.fork_version, [0x90, 0, 0, 0x76]);
    }

    #[test]
    fn the_two_halves_of_the_genesis_root_keep_their_order() {
        let root: [u8; 32] = std::array::from_fn(|i| i as u8);
        let (hi, lo) = root_hi_lo(&root);
        assert_eq!(hi_lo_root(&[hi, lo].concat(), 0), root);
    }

    #[test]
    fn the_fork_schedule_is_read_at_the_attested_slot() {
        let (fulu, gloas) = ([0x90, 0, 0, 0x75], [0x90, 0, 0, 0x76]);
        let schedule = ForkSchedule([(100, fulu), (200, gloas)].into());
        assert_eq!(schedule.version_at(99), None);
        assert_eq!(schedule.refusal(fulu, 100), None);
        assert_eq!(schedule.refusal(fulu, 199), None);
        assert_eq!(schedule.refusal(gloas, 200), None);
        let why = schedule.refusal(fulu, 200).unwrap();
        assert!(
            why.contains("0x90000075") && why.contains("0x90000076"),
            "{why}"
        );
        assert!(schedule.refusal(fulu, 99).unwrap().contains("none"));
        let unset = ForkSchedule::default().refusal(fulu, 100).unwrap();
        assert!(unset.contains("263"), "{unset}");
    }

    #[test]
    fn parses_gloas_execution_block_hash() {
        let mut v: serde_json::Value = serde_json::from_str(&sample_json(5, 4)).unwrap();
        let fh = v["data"]["finalized_header"].as_object_mut().unwrap();
        let hash = fh.remove("execution").unwrap()["block_hash"].clone();
        fh.insert("execution_block_hash".into(), hash);
        let u = parse_finality_update(&v.to_string()).unwrap();
        assert_eq!(u.execution_block_hash, [0x22; 32]);
    }

    #[test]
    fn parse_leaves_committee_json_empty() {
        let u = parse_finality_update(&sample_json(1, 1)).unwrap();
        assert!(u.committee_json.is_empty());
        assert!(u.chain.is_none());
    }

    #[test]
    fn signature_slot_defaults_to_attested_plus_one() {
        let u = parse_finality_update(&sample_json(8, 7)).unwrap();
        assert_eq!(u.signature_slot, 9);
        let with = sample_json(8, 7).replacen(
            "\"sync_aggregate\"",
            "\"signature_slot\":\"11\",\"sync_aggregate\"",
            1,
        );
        let u = parse_finality_update(&with).unwrap();
        assert_eq!(u.signature_slot, 11);
        assert_eq!(u.signing_period(), 0);
    }

    /// The last header of a period is signed in the next one, by that
    /// period's committee.
    #[test]
    fn the_signing_period_is_the_signature_slots() {
        let p = SLOTS_PER_SYNC_PERIOD;
        let at_the_edge = sample_json(p - 1, p - 64).replacen(
            "\"sync_aggregate\"",
            &format!("\"signature_slot\":\"{p}\",\"sync_aggregate\""),
            1,
        );
        let u = parse_finality_update(&at_the_edge).unwrap();
        assert_eq!(u.attested_slot / p, 0);
        assert_eq!(u.signing_period(), 1);
    }

    /// The first slot of a period has no block: the checkpoint stays on the
    /// last slot of the old period, and the new committee signs it.
    #[test]
    fn a_checkpoint_on_the_period_edge_takes_the_signers_committee() {
        let p = SLOTS_PER_SYNC_PERIOD;
        let u = parse_finality_update(&sample_json(2 * p + 64, 2 * p - 1)).unwrap();
        assert_eq!(u.period(), 1);
        assert_eq!(u.signing_period(), 2);
        assert_eq!(u.committee_update_period(), 1);
    }

    #[test]
    fn chain_params_hex_round_trip() {
        let c = BeaconChainParams {
            fork_version: [0x90, 0, 0, 0x75],
            genesis_validators_root: [0xd8; 32],
            gloas_fork_slot: GLOAS_NOT_SCHEDULED,
        };
        assert_eq!(c.fork_version_hex(), "0x90000075");
        assert_eq!(
            c.genesis_validators_root_hex(),
            format!("0x{}", "d8".repeat(32))
        );
    }

    #[test]
    fn step_bundle_from_dir_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut pi = vec![0u8; PUBLIC_INPUT_BYTES];
        pi[..8].copy_from_slice(&7u64.to_le_bytes());
        pi[32..40].copy_from_slice(&6u64.to_le_bytes());
        pi[5 * 32..6 * 32].copy_from_slice(&[0xC0; 32]);
        std::fs::write(dir.path().join("step_public_inputs.bin"), &pi).unwrap();
        std::fs::write(dir.path().join("step_proof_blake2b.bin"), [0xABu8; 8]).unwrap();
        let b = StepProofBundle::from_dir(dir.path()).unwrap();
        assert_eq!(b.parsed.attested_slot, 7);
        assert_eq!(b.parsed.finalized_slot, 6);
        assert_eq!(b.parsed.committee_commitment, [0xC0; 32]);
        assert_eq!(b.proof, vec![0xAB; 8]);
    }

    #[test]
    fn rotate_bundle_from_dir_reads_period_word() {
        let dir = tempfile::tempdir().unwrap();
        let mut pi = vec![0u8; ROTATE_INSTANCE_LEN * 32];
        let off = ROTATE_PERIOD_INDEX * 32;
        pi[off..off + 8].copy_from_slice(&42u64.to_le_bytes());
        let attested_off = ROTATE_ATTESTED_SLOT_INDEX * 32;
        pi[attested_off..attested_off + 8].copy_from_slice(&16383u64.to_le_bytes());
        std::fs::write(dir.path().join("rotate_public_inputs.bin"), &pi).unwrap();
        std::fs::write(dir.path().join("rotate_proof_blake2b.bin"), [0xCDu8; 4]).unwrap();
        let b = RotateProofBundle::from_dir(dir.path()).unwrap();
        assert_eq!(b.period, 42);
        assert_eq!(b.attested_slot, 16383);
        assert_eq!(b.proof, vec![0xCD; 4]);
    }

    #[test]
    fn rotate_bundle_rejects_short_pi() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("rotate_public_inputs.bin"), [0u8; 8]).unwrap();
        std::fs::write(dir.path().join("rotate_proof_blake2b.bin"), [0u8; 1]).unwrap();
        assert!(RotateProofBundle::from_dir(dir.path()).is_err());
    }

    #[test]
    fn gloas_is_scheduled_only_when_set_to_a_real_slot() {
        assert!(gloas_is_scheduled(11_296_768, true));
        assert!(!gloas_is_scheduled(GLOAS_NOT_SCHEDULED, true));
        assert!(!gloas_is_scheduled(0, false));
        assert!(!gloas_is_scheduled(11_296_768, false));
    }
}
