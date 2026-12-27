//! AN `EthBeaconLightClient` submit (`submitUpdate` / `submitRotate` /
//! `submitAncestry`).

use std::{collections::HashSet, sync::Mutex};

use acki_nacki_interface::{
    account_watch::AccountWatch, AckiNackiError, ContractCallRequest, ExtendedAddress, IAckiNacki,
    TransactionStatus,
};
use async_trait::async_trait;
use serde_json::json;

use crate::{
    error::RelayerError,
    rotate::CommitteeState,
    types::{ForkSchedule, RotateProofBundle, StepProofBundle},
};

#[derive(Clone, Debug)]
pub enum SubmitOutcome {
    Accepted {
        tx_hash: Option<[u8; 32]>,
    },
    AlreadyOnHead,
    /// Acki Nacki did not take the call. `exit_code` is the compute-phase
    /// exit code it reported, `None` when it reported none; only that code,
    /// never `reason`, tells what the contract refused.
    Rejected {
        reason: String,
        exit_code: Option<i32>,
    },
    Pending {
        reason: String,
    },
    /// Transport failure. The call may already have reached the chain,
    /// so ancestry submissions count it against the paid budget.
    NotSent {
        reason: String,
    },
}

#[derive(Clone, Debug)]
pub struct TrustState {
    pub ethereum_period: u64,
    pub committee_period: u64,
    pub reanchors_applied: u64,
    pub active: bool,
    pub checkpoint_ready: bool,
    pub finalized_slot: u64,
    pub execution_block_hash: [u8; 32],
}

#[async_trait]
pub trait AnSubmitter: Send + Sync {
    async fn get_trust_state(&self) -> Result<Option<TrustState>, RelayerError> {
        Ok(None)
    }

    async fn get_finalized_head(&self) -> Result<Option<(u64, [u8; 32])>, RelayerError> {
        Ok(self
            .get_trust_state()
            .await?
            .map(|state| (state.finalized_slot, state.execution_block_hash)))
    }

    async fn submit_update(&self, bundle: &StepProofBundle) -> Result<SubmitOutcome, RelayerError>;

    async fn submit_rotate(
        &self,
        bundle: &RotateProofBundle,
    ) -> Result<SubmitOutcome, RelayerError>;

    async fn submit_ancestry(&self, header_rlps: &[Vec<u8>])
        -> Result<SubmitOutcome, RelayerError>;

    /// Re-send an already-proven hash to `USDCBridge` (`rePushAnchor`).
    /// `block_hash` is Ethereum byte order, as the relayer carries hashes;
    /// [`anchor_key_hex`] re-packs it into the stored key at the ABI boundary.
    async fn next_recovery_hash(
        &self,
        _after: u64,
    ) -> Result<Option<(u64, [u8; 32])>, RelayerError> {
        Ok(None)
    }

    async fn checkpoint_at_sink(&self, _hash: [u8; 32]) -> Result<Option<bool>, RelayerError> {
        Ok(None)
    }

    async fn re_push_anchor(&self, block_hash: [u8; 32]) -> Result<SubmitOutcome, RelayerError>;

    /// `(gloasForkSlot, isSet)` from `getGloasForkSlot`. The daemon proves
    /// against this value, not the beacon spec's `GLOAS_FORK_EPOCH`.
    async fn get_gloas_fork_slot(&self) -> Result<(u64, bool), RelayerError>;

    /// `getForkSchedule`: the fork version a proof has to be signed under.
    async fn get_fork_schedule(&self) -> Result<ForkSchedule, RelayerError>;

    /// `currentCommittee` and `committeePeriod` from `getCommitteeState`:
    /// what a rotate proof is checked against before it is sent.
    async fn get_committee_state(&self) -> Result<CommitteeState, RelayerError>;

    /// `getHead().finalizedSlot`.
    async fn get_head_finalized_slot(&self) -> Result<u64, RelayerError>;

    /// `isProvenExecutionBlockHash`: the hash is in the light client's live
    /// proven set. `block_hash` is Ethereum byte order, re-packed with
    /// [`anchor_key_hex`] like `rePushAnchor`.
    async fn is_proven_execution_block_hash(
        &self,
        block_hash: [u8; 32],
    ) -> Result<bool, RelayerError>;

    /// Where the clients record the account reads they make.
    fn account_watch(&self) -> Option<&AccountWatch> {
        None
    }

    /// The sender check, which reads every account a send needs. It signs
    /// nothing.
    async fn check_accounts(&self) -> Result<(), RelayerError> {
        Ok(())
    }
}

/// Step PI word (32-byte little-endian BN254 scalar) → `uint256` argument
/// (`0x`-prefixed big-endian hex), the encoding tvm ABI accepts.
pub fn le_word_to_uint256_hex(word: &[u8; 32]) -> String {
    let mut be = *word;
    be.reverse();
    format!("0x{}", hex::encode(be))
}

/// Ethereum-order block hash → the anchor key `EthBeaconLightClient` stores.
///
/// The step circuit splits a 32-byte hash with `node_hi_lo`, which reads each
/// 16-byte half little-endian, and the contract keeps `(hi << 128) | lo`. So a
/// hash an explorer prints as `0xaf0919eb…` is keyed as `0xa3e073c2…`, and
/// `rePushAnchor` (like every `_provenEthSlot` lookup) speaks that word. This
/// is `EthBeaconLightClient._piForm` on the contract side.
pub fn anchor_key_hex(block_hash: &[u8; 32]) -> String {
    let mut key = *block_hash;
    key[..16].reverse();
    key[16..].reverse();
    format!("0x{}", hex::encode(key))
}

pub struct MockAnSubmitter {
    inner: Mutex<MockInner>,
}

struct MockInner {
    head_slot: Option<u64>,
    head_hash: Option<[u8; 32]>,
    trust_state: Option<TrustState>,
    proven: HashSet<[u8; 32]>,
    period: Option<u64>,
    current_committee: [u8; 32],
    reject: bool,
    reject_ancestry: bool,
    not_send_ancestry: bool,
    error_ancestry: bool,
    /// What every send returns instead of reaching the chain.
    send_error: Option<fn() -> RelayerError>,
    ancestry_attempts: u32,
    re_push_count: u32,
    ancestry_count: u32,
    /// A state file to read when `re_push_anchor` is called, and what it held.
    /// The one observable that tells apart "the span was persisted with the
    /// head" from "the span was persisted after this call": a tick dropped at
    /// this await must already have the span on disk.
    watch_state: Option<std::path::PathBuf>,
    state_at_re_push: Option<String>,
    /// Answers for the next `submit_rotate` calls, oldest first. Empty means
    /// the default behaviour.
    rotate_script: std::collections::VecDeque<SubmitOutcome>,
    rotate_submits: u32,
    gloas_fork_slot: u64,
    gloas_fork_slot_set: bool,
    fork_schedule: ForkSchedule,
    gloas_gets: u32,
    gloas_get_fails_from: Option<u32>,
    committee_period_read_fails: bool,
    refuse_signed_before: Option<(u64, i32)>,
    previous_dropped: bool,
    /// What every `submitUpdate` call fails with: the error's message and
    /// the exit code reported with it.
    update_error: Option<(&'static str, Option<i32>)>,
    /// Answer every `submitUpdate` the way a node did whose answer got lost:
    /// an update that lands comes back as "Unknown error", and a resend the
    /// contract refuses as stale comes back with no exit code.
    lose_update_answers: bool,
    update_submits: u32,
    /// `--dry-run`: the first accepted step bootstraps the committee period,
    /// and every accepted step sets the current committee to its own, as
    /// the contract's would be.
    follow_steps: bool,
}

impl MockInner {
    fn check_send(&self) -> Result<(), RelayerError> {
        self.send_error.map_or(Ok(()), |error| Err(error()))
    }
}

impl MockAnSubmitter {
    pub fn set_trust_state(&self, state: TrustState) {
        self.inner.lock().expect("poisoned").trust_state = Some(state);
    }

    pub fn accepting() -> Self {
        Self {
            inner: Mutex::new(MockInner {
                head_slot: None,
                head_hash: None,
                trust_state: None,
                proven: HashSet::new(),
                period: None,
                current_committee: [0xC0; 32],
                reject: false,
                reject_ancestry: false,
                not_send_ancestry: false,
                error_ancestry: false,
                send_error: None,
                ancestry_attempts: 0,
                re_push_count: 0,
                ancestry_count: 0,
                watch_state: None,
                state_at_re_push: None,
                rotate_script: std::collections::VecDeque::new(),
                rotate_submits: 0,
                gloas_fork_slot: crate::types::GLOAS_NOT_SCHEDULED,
                gloas_fork_slot_set: true,
                fork_schedule: ForkSchedule([(0, [0x90, 0, 0, 0x75])].into()),
                gloas_gets: 0,
                gloas_get_fails_from: None,
                committee_period_read_fails: false,
                refuse_signed_before: None,
                previous_dropped: false,
                update_error: None,
                lose_update_answers: false,
                update_submits: 0,
                follow_steps: false,
            }),
        }
    }

    /// The submitter of `--dry-run`: a contract bootstrapped by the first
    /// step it accepts, whose committee follows the steps.
    pub fn dry_run() -> Self {
        let mock = Self::accepting();
        mock.inner.lock().expect("poisoned").follow_steps = true;
        mock
    }

    /// What `getGloasForkSlot` returns. Default is set / `GLOAS_NOT_SCHEDULED`.
    pub fn set_gloas_fork(&self, slot: u64, is_set: bool) {
        let mut inner = self.inner.lock().expect("poisoned");
        inner.gloas_fork_slot = slot;
        inner.gloas_fork_slot_set = is_set;
    }

    /// What `getForkSchedule` returns. Default is Sepolia Fulu from slot 0.
    pub fn set_fork_schedule(&self, schedule: ForkSchedule) {
        self.inner.lock().expect("poisoned").fork_schedule = schedule;
    }

    /// What `getCommitteeState.committeePeriod` returns. Used to pretend a
    /// manual `submit-rotate` already landed.
    pub fn set_committee_period(&self, period: u64) {
        self.inner.lock().expect("poisoned").period = Some(period);
    }

    /// What `getCommitteeState.currentCommittee` returns, as a public-input
    /// word. Default `[0xC0; 32]`, the mock prover's step commitment.
    pub fn set_current_committee(&self, commitment: [u8; 32]) {
        self.inner.lock().expect("poisoned").current_committee = commitment;
    }

    pub fn current_committee(&self) -> [u8; 32] {
        self.inner.lock().expect("poisoned").current_committee
    }

    /// `submitRotate` calls so far, refused ones included.
    pub fn rotate_submits(&self) -> u32 {
        self.inner.lock().expect("poisoned").rotate_submits
    }

    /// `getGloasForkSlot` errors from the `n`-th call on (1-based). A tick
    /// reads it before proving.
    pub fn fail_gloas_gets_from(&self, n: u32) {
        self.inner.lock().expect("poisoned").gloas_get_fails_from = Some(n);
    }

    /// Refuse a step attested before `period` with `ERR_WRONG_COMMITTEE`.
    pub fn refuse_signed_before(&self, period: u64) {
        self.inner.lock().expect("poisoned").refuse_signed_before = Some((period, 242));
    }

    /// Refuse a step attested before `period` with `ERR_COMMITTEE_TOO_OLD`.
    pub fn refuse_aged_out_before(&self, period: u64) {
        self.inner.lock().expect("poisoned").refuse_signed_before = Some((period, 259));
    }

    /// Hold only the committee in force, as after an upgrade or an owner
    /// reset.
    pub fn drop_previous_committee(&self) {
        self.inner.lock().expect("poisoned").previous_dropped = true;
    }

    /// `get_committee_state` errors, as a node that does not answer.
    pub fn fail_committee_period_reads(&self) {
        self.inner
            .lock()
            .expect("poisoned")
            .committee_period_read_fails = true;
    }

    pub fn gloas_gets(&self) -> u32 {
        self.inner.lock().expect("poisoned").gloas_gets
    }

    /// Refuse every `submitUpdate` from now on, or stop refusing.
    pub fn set_reject(&self, on: bool) {
        self.inner.lock().expect("poisoned").reject = on;
    }

    /// Answer every `submitUpdate` as a gateway that fails before the chain
    /// runs the call: an HTTP 500 with no exit code.
    pub fn set_gateway_error(&self, on: bool) {
        self.set_update_error(on.then_some(("HTTP status 500 Internal Server Error", None)));
    }

    pub(crate) fn set_update_error(&self, error: Option<(&'static str, Option<i32>)>) {
        self.inner.lock().expect("poisoned").update_error = error;
    }

    /// See `MockInner::lose_update_answers`.
    pub fn lose_update_answers(&self) {
        self.inner.lock().expect("poisoned").lose_update_answers = true;
    }

    /// Every `submitUpdate` reaching the mock, refused ones included.
    pub fn update_submits(&self) -> u32 {
        self.inner.lock().expect("poisoned").update_submits
    }

    /// Answer the next `submit_rotate` calls with these outcomes, in order.
    /// Lets a test play the one sequence that matters: the first attempt times
    /// out, the chain ran it anyway, and the retry is refused against the
    /// committee that is already current.
    pub fn script_rotate(&self, outcomes: Vec<SubmitOutcome>) {
        self.inner.lock().expect("poisoned").rotate_script = outcomes.into();
    }

    /// Read this state file when `re_push_anchor` is called and keep what it
    /// said, so a test can see what was already durable at that moment.
    pub fn watch_state_file(&self, path: std::path::PathBuf) {
        self.inner.lock().expect("poisoned").watch_state = Some(path);
    }

    pub fn state_at_re_push(&self) -> Option<String> {
        self.inner
            .lock()
            .expect("poisoned")
            .state_at_re_push
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn fail_sends(&self, error: Option<fn() -> RelayerError>) {
        self.inner.lock().expect("poisoned").send_error = error;
    }

    /// Fail the `submitAncestry` call itself, the way a transport error does
    /// after the message has already gone out.
    pub fn error_ancestry(&self) {
        self.inner.lock().expect("poisoned").error_ancestry = true;
    }

    /// Answer `submitAncestry` the way a wait timeout does: the chain may or
    /// may not have run it.
    pub fn not_send_ancestry(&self) {
        self.inner.lock().expect("poisoned").not_send_ancestry = true;
    }

    pub fn reject_ancestry(&self) {
        self.inner.lock().expect("poisoned").reject_ancestry = true;
    }

    /// Every `submitAncestry` reaching the mock, refused ones included.
    pub fn ancestry_attempts(&self) -> u32 {
        self.inner.lock().expect("poisoned").ancestry_attempts
    }

    /// Pretend an earlier submission already moved the head to `slot`, the
    /// way a landed message whose confirmation was lost looks to the daemon.
    pub fn set_head_slot(&self, slot: u64) {
        self.inner.lock().expect("poisoned").head_slot = Some(slot);
    }

    /// Stop refusing `submitAncestry`.
    pub fn accept_ancestry(&self) {
        self.inner.lock().expect("poisoned").reject_ancestry = false;
    }

    pub fn rejecting() -> Self {
        let s = Self::accepting();
        s.inner.lock().unwrap().reject = true;
        s
    }

    pub fn head_slot(&self) -> Option<u64> {
        self.inner.lock().unwrap().head_slot
    }

    pub fn proven_count(&self) -> usize {
        self.inner.lock().unwrap().proven.len()
    }

    pub fn mark_proven(&self, h: [u8; 32]) {
        self.inner.lock().unwrap().proven.insert(h);
    }

    pub fn is_proven(&self, h: &[u8; 32]) -> bool {
        self.inner.lock().unwrap().proven.contains(h)
    }

    pub fn re_push_count(&self) -> u32 {
        self.inner.lock().unwrap().re_push_count
    }

    pub fn ancestry_count(&self) -> u32 {
        self.inner.lock().unwrap().ancestry_count
    }
}

#[async_trait]
impl AnSubmitter for MockAnSubmitter {
    async fn get_trust_state(&self) -> Result<Option<TrustState>, RelayerError> {
        Ok(self.inner.lock().expect("poisoned").trust_state.clone())
    }

    async fn next_recovery_hash(
        &self,
        after: u64,
    ) -> Result<Option<(u64, [u8; 32])>, RelayerError> {
        let inner = self.inner.lock().expect("poisoned");
        Ok(inner
            .trust_state
            .as_ref()
            .filter(|s| s.checkpoint_ready && s.reanchors_applied > after)
            .map(|s| (s.reanchors_applied, s.execution_block_hash)))
    }

    async fn get_finalized_head(&self) -> Result<Option<(u64, [u8; 32])>, RelayerError> {
        let inner = self.inner.lock().expect("poisoned");
        Ok(inner
            .trust_state
            .as_ref()
            .map(|state| (state.finalized_slot, state.execution_block_hash))
            .or_else(|| inner.head_slot.zip(inner.head_hash)))
    }

    async fn submit_update(&self, bundle: &StepProofBundle) -> Result<SubmitOutcome, RelayerError> {
        let mut inner = self.inner.lock().expect("poisoned");
        inner.check_send()?;
        inner.update_submits += 1;
        if let Some((message, exit_code)) = inner.update_error {
            return Ok(classify_call_error(
                "submitUpdate",
                &AckiNackiError::TransactionFailed {
                    message: message.to_owned(),
                    exit_code,
                },
            ));
        }
        let refused_without_code = SubmitOutcome::Rejected {
            reason: "submitUpdate failed: Transaction failed: Failed to execute the message. \
                     Error occurred during the compute phase."
                .into(),
            exit_code: None,
        };
        if inner.reject {
            return Ok(SubmitOutcome::Rejected {
                reason: "submitUpdate failed: ZKHALO2VERIFYWITHVK rejected the step proof, \
                         exit_code=220"
                    .into(),
                exit_code: Some(220),
            });
        }
        if let Some((p, code)) = inner.refuse_signed_before {
            if bundle.parsed.attested_slot / crate::types::SLOTS_PER_SYNC_PERIOD < p {
                return Ok(SubmitOutcome::Rejected {
                    reason: format!("submitUpdate failed: tvm error (exit_code={code})"),
                    exit_code: Some(code),
                });
            }
        }
        let slot = bundle.parsed.finalized_slot;
        let hash = bundle.parsed.execution_block_hash;
        let advance = inner.head_slot.map(|h| slot > h).unwrap_or(true);
        if inner.head_slot == Some(slot) {
            if inner.lose_update_answers {
                return Ok(refused_without_code);
            }
            return Ok(SubmitOutcome::AlreadyOnHead);
        }
        if !advance {
            if inner.lose_update_answers {
                return Ok(refused_without_code);
            }
            return Ok(SubmitOutcome::Rejected {
                reason: format!("ERR_STALE_UPDATE exit_code=244 slot={slot}"),
                exit_code: Some(244),
            });
        }
        inner.proven.insert(hash);
        if advance {
            inner.head_slot = Some(slot);
            inner.head_hash = Some(hash);
        }
        if inner.follow_steps {
            if inner.period.is_none() {
                inner.period = Some(slot / crate::types::SLOTS_PER_SYNC_PERIOD);
            }
            inner.current_committee = bundle.parsed.committee_commitment;
        }
        if inner.lose_update_answers {
            return Ok(SubmitOutcome::Rejected {
                reason: "submitUpdate failed: Transaction failed: Unknown error".into(),
                exit_code: None,
            });
        }
        Ok(SubmitOutcome::Accepted {
            tx_hash: None,
        })
    }

    async fn submit_rotate(
        &self,
        bundle: &RotateProofBundle,
    ) -> Result<SubmitOutcome, RelayerError> {
        let mut inner = self.inner.lock().expect("poisoned");
        inner.check_send()?;
        inner.rotate_submits += 1;
        if let Some(scripted) = inner.rotate_script.pop_front() {
            return Ok(scripted);
        }
        if inner.reject {
            return Ok(SubmitOutcome::Rejected {
                reason: "ZKHALO2VERIFYWITHVK rejected the rotate proof".into(),
                exit_code: None,
            });
        }
        if inner.period.map(|p| bundle.period <= p).unwrap_or(false) {
            return Ok(SubmitOutcome::Rejected {
                reason: format!("ERR_STALE_PERIOD period={}", bundle.period),
                exit_code: None,
            });
        }
        inner.period = Some(bundle.period);
        let next = crate::rotate::ROTATE_NEXT_COMMIT_INDEX * 32;
        if bundle.public_inputs.len() >= next + 32 {
            inner
                .current_committee
                .copy_from_slice(&bundle.public_inputs[next..next + 32]);
        }
        Ok(SubmitOutcome::Accepted {
            tx_hash: None,
        })
    }

    async fn submit_ancestry(
        &self,
        header_rlps: &[Vec<u8>],
    ) -> Result<SubmitOutcome, RelayerError> {
        let (_, newer) = crate::header_rlp::link_headers(header_rlps)?;
        let mut inner = self.inner.lock().expect("poisoned");
        inner.check_send()?;
        inner.ancestry_attempts += 1;
        if inner.error_ancestry {
            return Err(RelayerError::other(
                "submitAncestry: connection reset by peer",
            ));
        }
        if inner.not_send_ancestry {
            return Ok(SubmitOutcome::NotSent {
                reason: "wait timed out".into(),
            });
        }
        if inner.reject || inner.reject_ancestry {
            return Ok(SubmitOutcome::Rejected {
                reason: "submitAncestry rejected".into(),
                exit_code: None,
            });
        }
        // As the contract: the newest end proven, every header behind it
        // admitted, the oldest included.
        if !inner.proven.contains(&newer) {
            return Ok(SubmitOutcome::Rejected {
                reason: "ERR_UNKNOWN_CHECKPOINT".into(),
                exit_code: None,
            });
        }
        let last = header_rlps.len() - 1;
        for rlp in &header_rlps[..last] {
            inner.proven.insert(crate::header_rlp::keccak256(rlp));
        }
        inner.ancestry_count += 1;
        Ok(SubmitOutcome::Accepted {
            tx_hash: None,
        })
    }

    async fn re_push_anchor(&self, block_hash: [u8; 32]) -> Result<SubmitOutcome, RelayerError> {
        let mut inner = self.inner.lock().expect("poisoned");
        inner.check_send()?;
        if let Some(path) = inner.watch_state.clone() {
            inner.state_at_re_push = std::fs::read_to_string(&path).ok();
        }
        if inner.reject {
            return Ok(SubmitOutcome::Rejected {
                reason: "rePushAnchor rejected".into(),
                exit_code: None,
            });
        }
        if !inner.proven.contains(&block_hash) {
            return Ok(SubmitOutcome::Rejected {
                reason: "ERR_NOT_PROVEN".into(),
                exit_code: None,
            });
        }
        inner.re_push_count += 1;
        Ok(SubmitOutcome::Accepted {
            tx_hash: None,
        })
    }

    async fn get_gloas_fork_slot(&self) -> Result<(u64, bool), RelayerError> {
        let mut inner = self.inner.lock().expect("poisoned");
        inner.gloas_gets += 1;
        if inner
            .gloas_get_fails_from
            .is_some_and(|n| inner.gloas_gets >= n)
        {
            return Err(RelayerError::AckiNacki(
                "getGloasForkSlot: transport error".into(),
            ));
        }
        Ok((inner.gloas_fork_slot, inner.gloas_fork_slot_set))
    }

    async fn get_fork_schedule(&self) -> Result<ForkSchedule, RelayerError> {
        Ok(self.inner.lock().expect("poisoned").fork_schedule.clone())
    }

    async fn get_committee_state(&self) -> Result<CommitteeState, RelayerError> {
        let inner = self.inner.lock().expect("poisoned");
        if inner.committee_period_read_fails {
            return Err(RelayerError::AckiNacki(
                "getCommitteeState: transport error".into(),
            ));
        }
        let period = inner.period.unwrap_or(0);
        Ok(CommitteeState {
            current_committee: inner.current_committee,
            period,
            holds_previous: period > 0 && !inner.previous_dropped,
            owner_rotation_enabled: Some(false),
        })
    }

    async fn get_head_finalized_slot(&self) -> Result<u64, RelayerError> {
        Ok(self.inner.lock().expect("poisoned").head_slot.unwrap_or(0))
    }

    async fn is_proven_execution_block_hash(
        &self,
        block_hash: [u8; 32],
    ) -> Result<bool, RelayerError> {
        Ok(self.is_proven(&block_hash))
    }
}

#[cfg(test)]
mod set_committee_tests {
    use std::sync::Arc;

    use acki_nacki_interface::MockAckiNacki;

    use super::*;

    fn mock_submitter(output: serde_json::Value) -> AnInterfaceSubmitter<MockAckiNacki> {
        let watch = Arc::<AccountWatch>::default();
        let client = MockAckiNacki::new().recording_in(watch.clone());
        client.set_getter_response(output);
        AnInterfaceSubmitter {
            client: Arc::new(client),
            sender: [3; 32],
            bridge: Arc::new(MockAckiNacki::new().recording_in(watch)),
            bridge_address: String::new(),
            config: AnSubmitConfig {
                from: format!("{0}::{0}", "33".repeat(32)),
                light_client: format!("{0}::{0}", "22".repeat(32)),
                confirm_timeout_secs: 1,
            },
        }
    }

    #[tokio::test]
    async fn call_on_distinguishes_local_expiry_from_a_missing_confirmation() {
        use acki_nacki_interface::AckiNackiError;

        let submitter = mock_submitter(json!({}));
        let config = &submitter.config;
        let client = submitter.client.as_ref();
        let call = || config.call_on(client, &config.light_client, "submitRotate", json!({}));
        client.fail_next_call(AckiNackiError::ExpiredBeforeSend);
        assert!(matches!(call().await, Err(RelayerError::ExpiredBeforeSend)));
        client.fail_next_call(AckiNackiError::TransactionNotFound("lost reply".into()));
        assert!(matches!(
            call().await.unwrap(),
            SubmitOutcome::Pending { reason } if reason.contains("submitRotate") && reason.contains("lost reply")
        ));
    }

    #[tokio::test]
    async fn missing_owner_rotation_flag_is_unknown() {
        let output = json!({"committeePeriod":"1", "currentCommittee":"2","prevCommittee":"0"});
        assert_eq!(
            mock_submitter(output)
                .get_committee_state()
                .await
                .unwrap()
                .owner_rotation_enabled,
            None
        );
    }

    #[tokio::test]
    async fn daemon_rejects_either_owner_before_sending() {
        let mut client = mock_submitter(
            json!({"usdcBridge":format!("0:{}", "1a".repeat(32)), "ownerPubkey":"1"}),
        );
        let bridge = format!("{}::{}", "22".repeat(32), "1a".repeat(32));
        client
            .bridge
            .set_getter(&bridge, "getOwnerPubkey", json!({}), json!({"value0":"2"}));
        client.sender = [0; 32];
        for id in ["1", "11155111", "560048"] {
            client.bridge.set_getter(
                &bridge,
                "getLightClient",
                json!({"l1ChainId":id}),
                json!({"value0":""}),
            );
        }
        for (sender, allowed) in [(1, false), (2, false), (3, true)] {
            client.sender[31] = sender;
            assert_eq!(client.check_sender().await.is_ok(), allowed);
        }
        let other = "44".repeat(32);
        client.bridge.set_getter(
            &bridge,
            "getLightClient",
            json!({"l1ChainId":"560048"}),
            json!({"value0":format!("0:{other}")}),
        );
        client.client.set_getter(
            &format!("{}::{other}", "22".repeat(32)),
            "getConfig",
            json!({}),
            json!({"ownerPubkey":"3"}),
        );
        assert!(matches!(
            client.re_push_anchor([0; 32]).await,
            Err(RelayerError::OwnerKey(name)) if name.contains(&format!("chain 560048 ({}::{other})", "22".repeat(32)))
        ));
        client
            .bridge
            .set_getter(&bridge, "getOwnerPubkey", json!({}), json!({"value0":"3"}));
        assert!(matches!(
            client.re_push_anchor([0; 32]).await,
            Err(RelayerError::OwnerKey(name)) if name.starts_with("eccBridge owner")
        ));
        assert_eq!(client.client.transaction_count(), 0);
        let mut shadow = mock_submitter(
            json!({"usdcBridge":format!("0:{}", "00".repeat(32)), "ownerPubkey":"1"}),
        );
        assert!(shadow.check_sender().await.unwrap().is_none());
        shadow.bridge_address = bridge;
        assert!(shadow.check_sender().await.is_err());
        assert!(matches!(
            shadow
                .submit_ancestry(&crate::header_rlp::dummy_linked_chain(4))
                .await,
            Err(RelayerError::SenderCheck(_))
        ));
        assert_eq!(shadow.client.transaction_count(), 0);
    }

    /// A submitter whose sender check passes: the light client at `22::22`
    /// names the bridge at `22::1a`, which registers the light client at
    /// `22::44` for chain 560048; the owners' keys are 1, 2 and 3, the
    /// sender's 9.
    fn checked_submitter() -> (AnInterfaceSubmitter<MockAckiNacki>, String, String) {
        let mut submitter = mock_submitter(
            json!({"usdcBridge":format!("0:{}", "1a".repeat(32)), "ownerPubkey":"1"}),
        );
        let bridge = format!("{}::{}", "22".repeat(32), "1a".repeat(32));
        let other = format!("{}::{}", "22".repeat(32), "44".repeat(32));
        submitter
            .bridge
            .set_getter(&bridge, "getOwnerPubkey", json!({}), json!({"value0":"2"}));
        for id in ["1", "11155111", "560048"] {
            let registered = if id == "560048" {
                format!("0:{}", "44".repeat(32))
            } else {
                String::new()
            };
            submitter.bridge.set_getter(
                &bridge,
                "getLightClient",
                json!({"l1ChainId":id}),
                json!({"value0":registered}),
            );
        }
        submitter
            .client
            .set_getter(&other, "getConfig", json!({}), json!({"ownerPubkey":"3"}));
        submitter.sender = [0; 32];
        submitter.sender[31] = 9;
        (submitter, bridge, other)
    }

    fn missing_at(height: u64) -> Option<acki_nacki_interface::MockAccountError> {
        Some(acki_nacki_interface::MockAccountError::missing_at(height))
    }

    /// A missing account fails the sender check before every send, which
    /// names the chain, the address, the thread and the height, and signs
    /// nothing; the client records it.
    #[tokio::test]
    async fn a_missing_account_fails_the_check_and_is_recorded() {
        let (submitter, bridge, other) = checked_submitter();
        let own = submitter.config.light_client.clone();
        for (client, address, name) in [
            (&submitter.client, &own, format!("light client at {own}")),
            (&submitter.bridge, &bridge, format!("eccBridge at {bridge}")),
            (
                &submitter.client,
                &other,
                format!("light client for chain 560048 ({other})"),
            ),
        ] {
            client.set_account_error(address, missing_at(100));
            let retried = submitter.re_push_anchor([0; 32]).await;
            assert!(
                matches!(&retried, Err(e @ RelayerError::SenderCheck(why))
                    if !e.stops_daemon()
                        && why.contains(&format!("{name} does not exist in thread 00ab at height 100"))),
                "{retried:?}"
            );
            assert!(unreadable(&submitter));
            client.set_account_error(address, None);
        }
        assert_eq!(submitter.client.transaction_count(), 0);
        assert!(matches!(
            submitter.re_push_anchor([0; 32]).await,
            Ok(SubmitOutcome::Accepted { .. })
        ));
        assert!(!unreadable(&submitter));
    }

    /// A failed read is on record.
    fn unreadable(submitter: &AnInterfaceSubmitter<MockAckiNacki>) -> bool {
        let watch = submitter.account_watch().unwrap();
        watch.unreadable_since().is_some()
    }

    /// A daemon over `submitter` with nothing to prove or send, whose state
    /// file is in `dir`.
    fn idle_relayer(
        submitter: std::sync::Arc<AnInterfaceSubmitter<MockAckiNacki>>,
        dir: &std::path::Path,
    ) -> crate::Relayer<
        crate::InMemoryBeaconSource,
        crate::MockProofGenerator,
        AnInterfaceSubmitter<MockAckiNacki>,
    > {
        let mut cfg = crate::RelayerConfig::new(dir.join("state.json"));
        cfg.enable_rotate = false;
        crate::Relayer::new(
            cfg,
            std::sync::Arc::new(crate::InMemoryBeaconSource::new(vec![])),
            std::sync::Arc::new(crate::MockProofGenerator::new()),
            submitter,
        )
        .unwrap()
    }

    /// A light client the bridge registers was missing at one check and is
    /// there now. Nothing reads it again before the next send, so the round
    /// after the failure checks once more and forgets the failure: no alarm,
    /// and no stop when a send an hour later meets a single miss. While it
    /// stays missing after that, the rounds' checks find it so, and the
    /// daemon stops.
    #[tokio::test(start_paused = true)]
    async fn an_idle_daemon_rechecks_an_account_it_failed_to_read() {
        use std::sync::Arc;

        use acki_nacki_interface::account_watch::{ABSENT_AT_LEAST, ABSENT_FOR_BLOCKS};

        let (submitter, _, other) = checked_submitter();
        let client = submitter.client.clone();
        let submitter = Arc::new(submitter);
        let dir = tempfile::tempdir().unwrap();
        let mut relayer = idle_relayer(submitter.clone(), dir.path());
        client.set_account_error(&other, missing_at(100));
        assert!(submitter.re_push_anchor([0; 32]).await.is_err());
        client.set_account_error(&other, None);
        let _ = relayer.work().await;
        assert!(!unreadable(&submitter));
        tokio::time::advance(ABSENT_AT_LEAST * 12).await;
        let mut height = 100 + 10 * ABSENT_FOR_BLOCKS;
        client.set_account_error(&other, missing_at(height));
        assert!(submitter.re_push_anchor([0; 32]).await.is_err());
        assert!(
            !relayer.work().await.is_err_and(|e| e.stops_daemon()),
            "a miss an hour old was kept"
        );
        let stopped = loop {
            height += ABSENT_FOR_BLOCKS / 2;
            tokio::time::advance(ABSENT_AT_LEAST / 2).await;
            client.set_account_error(&other, missing_at(height));
            match relayer.work().await {
                Err(e) if e.stops_daemon() => break e,
                _ => assert!(
                    height < 100 + 14 * ABSENT_FOR_BLOCKS,
                    "never taken for gone"
                ),
            }
        };
        assert!(
            matches!(&stopped, RelayerError::AccountGone(why) if why.contains(&other)),
            "{stopped}"
        );
        assert_eq!(client.transaction_count(), 0);
    }

    /// The daemon stops on its own light client missing from its thread's
    /// finalized state once the thread has moved on without it for a while,
    /// though every round fails on the light client's getters before any
    /// sender check; until then each round is retried.
    #[tokio::test(start_paused = true)]
    async fn the_daemon_stops_once_its_light_client_stays_missing() {
        use std::sync::Arc;

        use acki_nacki_interface::account_watch::{ABSENT_AT_LEAST, ABSENT_FOR_BLOCKS};

        let (submitter, _, _) = checked_submitter();
        let own = submitter.config.light_client.clone();
        let client = submitter.client.clone();
        let dir = tempfile::tempdir().unwrap();
        let mut relayer = idle_relayer(Arc::new(submitter), dir.path());
        let mut height = 100;
        for _ in 0..3 {
            client.set_account_error(&own, missing_at(height));
            let error = relayer.work().await.unwrap_err();
            assert!(!error.stops_daemon(), "{error}");
            height += ABSENT_FOR_BLOCKS;
            tokio::time::advance(ABSENT_AT_LEAST / 4).await;
        }
        tokio::time::advance(ABSENT_AT_LEAST).await;
        client.set_account_error(&own, missing_at(height));
        let stopped = relayer.work().await.unwrap_err();
        assert!(
            matches!(&stopped, e @ RelayerError::AccountGone(why)
                if e.stops_daemon() && why.contains(&own) && why.contains("moved from height 100")),
            "{stopped}"
        );
    }

    /// A state the node cannot read now, or a read that tells nothing about
    /// the account (a BK of an earlier release answers every failure with a
    /// bare 404), fails the sender check for as long as it lasts, and never
    /// takes the account for gone.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_state_is_retried_without_end() {
        use acki_nacki_interface::{account_watch::ABSENT_FOR, MockAccountError};

        for (unread, error) in [
            ("bridge", MockAccountError::Unavailable),
            ("registered light client", MockAccountError::Unknown),
            ("own light client", MockAccountError::Unknown),
        ] {
            let (submitter, bridge, other) = checked_submitter();
            let (client, address) = match unread {
                "bridge" => (&submitter.bridge, &bridge),
                "own light client" => (&submitter.client, &submitter.config.light_client),
                _ => (&submitter.client, &other),
            };
            client.set_account_error(address, Some(error));
            for _ in 0..30 {
                assert!(matches!(
                    submitter.re_push_anchor([0; 32]).await,
                    Err(RelayerError::SenderCheck(_))
                ));
                tokio::time::advance(ABSENT_FOR).await;
            }
            assert_eq!(submitter.account_watch().unwrap().gone(), None);
            assert!(unreadable(&submitter));
            assert_eq!(submitter.client.transaction_count(), 0);
            client.set_account_error(address, None);
            assert!(matches!(
                submitter.re_push_anchor([0; 32]).await,
                Ok(SubmitOutcome::Accepted { .. })
            ));
            assert!(!unreadable(&submitter));
        }
    }

    #[tokio::test]
    async fn trust_getter_preserves_ethereum_hash_byte_order_and_rejects_partial_output() {
        let hash: [u8; 32] = std::array::from_fn(|i| i as u8);
        let output = json!({
            "ethereumPeriod": "1500", "committeePeriod": "1499", "reAnchorsApplied": "1",
            "active": "true", "checkpointReady": true,
            "finalizedSlot": "12288000", "executionBlockHash": format!("0x{}", hex::encode(hash)),
        });
        let s = mock_submitter(output.clone());
        let state = s.get_trust_state().await.unwrap().unwrap();
        assert_eq!(state.execution_block_hash, hash);
        assert_eq!(state.ethereum_period, 1500);
        assert!(state.active && state.checkpoint_ready);
        let mut partial = output;
        partial.as_object_mut().unwrap().remove("active");
        let s = mock_submitter(partial);
        assert!(s.get_trust_state().await.is_err());
    }

    #[test]
    fn same_tvm_account_accepts_workchain_and_extended_forms() {
        let acc = "aa".repeat(32);
        assert!(same_tvm_account(&format!("0:{acc}"), &acc));
        assert!(same_tvm_account(&format!("0x{acc}"), &acc));
        assert!(same_tvm_account(&format!("{acc}::{acc}"), &acc));
        assert!(!same_tvm_account(&format!("0:{}", "bb".repeat(32)), &acc));
        // The account half of `dapp::account` is compared, not the dapp.
        let dapp = "cc".repeat(32);
        assert!(same_tvm_account(&format!("{dapp}::{acc}"), &acc));
        assert!(!same_tvm_account(&format!("{acc}::{dapp}"), &acc));
        assert!(!same_tvm_account(&format!("-1:{acc}"), &acc));
        assert!(!same_tvm_account("", &acc));
    }

    #[test]
    fn a_uint256_getter_output_reads_back_as_its_public_input_word() {
        let mut word = [0u8; 32];
        word[0] = 0x01;
        word[31] = 0x80;
        let hex_form = serde_json::Value::String(le_word_to_uint256_hex(&word));
        assert_eq!(json_uint256_le_word(Some(&hex_form)), Some(word));
        let decimal = serde_json::Value::String("258".into());
        let mut expected = [0u8; 32];
        expected[0] = 2;
        expected[1] = 1;
        assert_eq!(json_uint256_le_word(Some(&decimal)), Some(expected));
        assert_eq!(json_uint256_le_word(Some(&serde_json::Value::Null)), None);
    }

    #[test]
    fn le_word_becomes_big_endian_uint256() {
        let mut w = [0u8; 32];
        w[0] = 0x2a; // 42 as LE field element
        assert_eq!(
            le_word_to_uint256_hex(&w),
            format!("0x{}2a", "00".repeat(31))
        );
    }

    /// `rePushAnchor` must speak the same word `submitUpdate` stored, so the
    /// key is rebuilt here from the step public inputs the contract decodes:
    /// words 6 and 7 are the hi/lo halves, recombined as `(hi << 128) | lo`.
    #[test]
    fn anchor_key_matches_step_public_inputs() {
        let mut hash = [0u8; 32];
        for (i, b) in hash.iter_mut().enumerate() {
            *b = (i as u8) + 1;
        }
        let root = format!("0x{}", "11".repeat(32));
        let json = format!(
            r#"{{"data":{{
              "attested_header":{{"beacon":{{"slot":"9","state_root":"{root}"}}}},
              "finalized_header":{{
                "beacon":{{"slot":"8","state_root":"{root}"}},
                "execution":{{"block_hash":"0x{}"}}
              }},
              "sync_aggregate":{{"sync_committee_bits":"0x{}01"}}
            }}}}"#,
            hex::encode(hash),
            "00".repeat(63)
        );
        let update = crate::types::parse_finality_update(&json).unwrap();
        let (blob, _) = crate::types::pack_step_public_inputs(&update, [0u8; 32]);
        let word = |i: usize| -> [u8; 32] { blob[i * 32..(i + 1) * 32].try_into().unwrap() };
        // Each half occupies the low 16 bytes of its uint256 — the last 32 hex
        // characters — and hi sits above lo in the key.
        let hi = le_word_to_uint256_hex(&word(6));
        let lo = le_word_to_uint256_hex(&word(7));
        assert_eq!(
            anchor_key_hex(&hash),
            format!("0x{}{}", &hi[34..], &lo[34..])
        );
        assert_ne!(anchor_key_hex(&hash), format!("0x{}", hex::encode(hash)));
    }
}

#[cfg(test)]
mod ancestry_submit_tests {
    use super::*;
    use crate::header_rlp::keccak256;

    #[tokio::test]
    async fn mock_submit_ancestry_admits_the_blocks_between_the_anchors() {
        let chain = crate::header_rlp::dummy_linked_chain(4);
        let mock = MockAnSubmitter::accepting();
        mock.mark_proven(keccak256(&chain[0]));
        mock.mark_proven(keccak256(&chain[3]));
        match mock.submit_ancestry(&chain).await.unwrap() {
            SubmitOutcome::Accepted {
                ..
            } => {},
            other => panic!("{other:?}"),
        }
        assert!(mock.is_proven(&keccak256(&chain[1])));
        assert!(mock.is_proven(&keccak256(&chain[2])));
    }

    #[tokio::test]
    async fn mock_submit_ancestry_unknown_checkpoint() {
        let chain = crate::header_rlp::dummy_linked_chain(4);
        let mock = MockAnSubmitter::accepting();
        mock.mark_proven(keccak256(&chain[0]));
        let out = mock.submit_ancestry(&chain).await.unwrap();
        match out {
            SubmitOutcome::Rejected {
                reason, ..
            } => {
                assert!(reason.contains("UNKNOWN_CHECKPOINT"), "{reason}");
            },
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn mock_re_push_requires_proven_hash() {
        let mock = MockAnSubmitter::accepting();
        let h = [0x11; 32];
        match mock.re_push_anchor(h).await.unwrap() {
            SubmitOutcome::Rejected {
                reason, ..
            } => {
                assert!(reason.contains("NOT_PROVEN"), "{reason}");
            },
            other => panic!("{other:?}"),
        }
        mock.mark_proven(h);
        match mock.re_push_anchor(h).await.unwrap() {
            SubmitOutcome::Accepted {
                ..
            } => {},
            other => panic!("{other:?}"),
        }
        assert_eq!(mock.re_push_count(), 1);
    }

    #[test]
    fn a_fork_schedule_getter_answer_is_read_whatever_base_its_keys_are_in() {
        let want = ForkSchedule([(0, [0x90, 0, 0, 0x69]), (8_724_480, [0x90, 0, 0, 0x75])].into());
        for answer in [
            json!({"0": "2415919209", "8724480": "2415919221"}),
            json!({"0x0": 2415919209u32, "0x852000": 2415919221u32}),
        ] {
            assert_eq!(json_fork_schedule(Some(&answer)), Some(want.clone()));
        }
        assert_eq!(
            json_fork_schedule(Some(&json!({}))),
            Some(ForkSchedule::default())
        );
        for bad in [json!({"x": "1"}), json!({"1": "4294967296"}), json!([])] {
            assert_eq!(json_fork_schedule(Some(&bad)), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn mock_late_register_is_refused_and_keeps_head() {
        let mock = MockAnSubmitter::accepting();
        let first = crate::types::StepProofBundle {
            parsed: crate::types::StepPublicInputs {
                attested_slot: 200,
                finalized_slot: 192,
                finalized_beacon_root: [0; 32],
                participation: 400,
                committee_commitment: [0xC0; 32],
                execution_block_hash: [0xAA; 32],
                attested_state_root: [0; 32],
                gloas_fork_slot: crate::types::GLOAS_NOT_SCHEDULED,
                genesis_validators_root: [0; 32],
                fork_version: [0; 4],
            },
            public_inputs: vec![0u8; crate::types::PUBLIC_INPUT_BYTES],
            proof: vec![0xAB; 8],
        };
        mock.submit_update(&first).await.unwrap();
        let late = crate::types::StepProofBundle {
            parsed: crate::types::StepPublicInputs {
                attested_slot: 100,
                finalized_slot: 96,
                finalized_beacon_root: [0; 32],
                participation: 400,
                committee_commitment: [0xC0; 32],
                execution_block_hash: [0xBB; 32],
                attested_state_root: [0; 32],
                gloas_fork_slot: crate::types::GLOAS_NOT_SCHEDULED,
                genesis_validators_root: [0; 32],
                fork_version: [0; 4],
            },
            public_inputs: vec![0u8; crate::types::PUBLIC_INPUT_BYTES],
            proof: vec![0xAB; 8],
        };
        match mock.submit_update(&late).await.unwrap() {
            SubmitOutcome::Rejected {
                reason,
                exit_code,
            } => {
                assert!(reason.contains("exit_code=244"));
                assert_eq!(exit_code, Some(244));
            },
            other => panic!("{other:?}"),
        }
        assert_eq!(mock.head_slot(), Some(192));
        assert!(mock.is_proven(&[0xAA; 32]));
        assert!(!mock.is_proven(&[0xBB; 32]));
        match mock.submit_update(&late).await.unwrap() {
            SubmitOutcome::Rejected {
                reason, ..
            } => {
                assert!(reason.contains("STALE_UPDATE"), "{reason}");
            },
            other => panic!("{other:?}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AnSubmitConfig {
    pub from: String,
    pub light_client: String,
    pub confirm_timeout_secs: u64,
}

pub fn build_submit_params(proof: &[u8], public_inputs: &[u8]) -> serde_json::Value {
    json!({
        "proof": hex::encode(proof),
        "publicInputs": hex::encode(public_inputs),
    })
}

pub struct AnInterfaceSubmitter<C: IAckiNacki> {
    client: std::sync::Arc<C>,
    bridge: std::sync::Arc<C>,
    bridge_address: String,
    sender: [u8; 32],
    config: AnSubmitConfig,
}

impl<C: IAckiNacki> AnInterfaceSubmitter<C> {
    #[cfg(feature = "live-submit")]
    pub async fn connect(
        an: &crate::AnConfig,
        keys: tvm_client::crypto::KeyPair,
        start: acki_nacki_interface::account_watch::StartCheck,
        connect: impl Fn(acki_nacki_interface::TvmClientConfig) -> acki_nacki_interface::Result<C>,
    ) -> anyhow::Result<Self> {
        use std::sync::Arc;

        use acki_nacki_interface::TvmClientConfig;

        use crate::abi::{bridge_abi, light_client_abi};
        let public_key = keys
            .decode()
            .map_err(|_| anyhow::anyhow!("invalid AN_KEYS_PATH key pair"))?
            .verifying_key()
            .to_bytes();
        let watch = Arc::<AccountWatch>::default();
        let client = |abi| {
            connect(TvmClientConfig {
                graphql_endpoints: vec![an.graphql_url.clone()],
                keys: keys.clone(),
                bridge_abi: abi,
                watch: watch.clone(),
            })
            .map(Arc::new)
        };
        let submitter = Self {
            client: client(light_client_abi())?,
            config: an.to_submit_config(),
            bridge: client(bridge_abi())?,
            bridge_address: an.usdc_bridge.clone(),
            sender: public_key,
        };
        match submitter.check_sender().await {
            Ok(Some(_)) => {},
            Ok(None) => tracing::warn!(
                "shadow light client with no usdcBridge, only the light-client owner was checked"
            ),
            Err(RelayerError::An(error)) => start.accept(error).map_err(RelayerError::from)?,
            Err(e) => return Err(e.into()),
        }
        Ok(submitter)
    }

    fn sink_address(
        &self,
        config: &serde_json::Value,
    ) -> Result<Option<ExtendedAddress>, RelayerError> {
        let address = config
            .get("usdcBridge")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| RelayerError::other("getConfig: missing usdcBridge"))?;
        if is_zero_tvm_account(address) {
            return Ok(None);
        }
        let configured = ExtendedAddress::parse(&self.bridge_address).ok();
        let light_client = ExtendedAddress::parse(&self.config.light_client)?;
        let dapp = configured
            .as_ref()
            .filter(|configured| same_tvm_account(address, configured.account_id()))
            .map_or_else(|| light_client.dapp_id(), ExtendedAddress::dapp_id);
        let address = ExtendedAddress::from_legacy(address, Some(dapp))?;
        Ok(Some(address))
    }

    /// Check the signing key against both on-chain owners before starting
    /// any prover. Resolve the bridge from the light client, even when the
    /// daemon has no explicit AN_USDC_BRIDGE.
    async fn check_sender(&self) -> Result<Option<ExtendedAddress>, RelayerError> {
        let config = check_light_client_sender(
            self.client.as_ref(),
            &self.config.light_client,
            None,
            self.sender,
        )
        .await?;
        let sink = self.sink_address(&config)?;
        if let Some(address) = &sink {
            check_bridge_sender(self.bridge.as_ref(), address, self.sender).await?;
            for (chain, other) in acki_nacki_interface::bridge::registered_light_clients(
                self.bridge.as_ref(),
                address,
                None,
            )
            .await?
            {
                let other = other.to_string();
                if other != self.config.light_client {
                    check_light_client_sender(
                        self.client.as_ref(),
                        &other,
                        Some(chain),
                        self.sender,
                    )
                    .await?;
                }
            }
        } else if !self.bridge_address.is_empty() {
            return Err(RelayerError::other(
                "getConfig returned a zero usdcBridge despite AN_USDC_BRIDGE",
            ));
        }
        Ok(sink)
    }

    async fn call(
        &self,
        function: &str,
        params: serde_json::Value,
    ) -> Result<SubmitOutcome, RelayerError> {
        self.check_sender()
            .await
            .map_err(RelayerError::sender_check)?;
        self.config
            .call_on(
                self.client.as_ref(),
                &self.config.light_client,
                function,
                params,
            )
            .await
    }
}

#[cfg(feature = "live-submit")]
pub enum OwnerFunction {
    ReAnchorCheckpoint,
    ReAnchorCommittee,
    SetGloasForkSlot,
    SetForkSchedule,
    SetCommitteeCommitment,
    DisableOwnerAnchorsOn,
    DisableOwnerRotation,
}

impl AnSubmitConfig {
    #[cfg(feature = "live-submit")]
    pub async fn call_owner<C: IAckiNacki>(
        &self,
        client: &C,
        to: &str,
        operation: OwnerFunction,
        params: serde_json::Value,
    ) -> Result<SubmitOutcome, RelayerError> {
        let function = match operation {
            OwnerFunction::ReAnchorCheckpoint => "reAnchorCheckpoint",
            OwnerFunction::ReAnchorCommittee => "reAnchorCommittee",
            OwnerFunction::SetGloasForkSlot => "setGloasForkSlot",
            OwnerFunction::SetForkSchedule => "setForkSchedule",
            OwnerFunction::SetCommitteeCommitment => "setCommitteeCommitment",
            OwnerFunction::DisableOwnerAnchorsOn => "disableOwnerAnchorsOn",
            OwnerFunction::DisableOwnerRotation => "disableOwnerRotation",
        };
        self.call_on(client, to, function, params).await
    }

    async fn call_on<C: IAckiNacki>(
        &self,
        client: &C,
        to: &str,
        function: &str,
        params: serde_json::Value,
    ) -> Result<SubmitOutcome, RelayerError> {
        let from = ExtendedAddress::parse(&self.from).map_err(RelayerError::from)?;
        let to = ExtendedAddress::parse(to).map_err(RelayerError::from)?;
        let call = ContractCallRequest {
            from,
            to,
            function: function.to_string(),
            params,
        };
        let sent = match client.call_contract(call).await {
            Ok(hash) => hash,
            Err(e @ acki_nacki_interface::AckiNackiError::ExpiredBeforeSend) => {
                return Err(e.into())
            },
            Err(e @ acki_nacki_interface::AckiNackiError::TransactionNotFound(_)) => {
                return Ok(SubmitOutcome::Pending {
                    reason: format!("{function}: {e}"),
                })
            },
            Err(e) => return Ok(classify_call_error(function, &e)),
        };
        let receipt = client
            .wait_for_confirmation(&sent, self.confirm_timeout_secs)
            .await
            .map_err(|e| {
                RelayerError::AckiNacki(format!(
                    "{function} tx {} confirmation failed: {e}",
                    hex::encode(sent)
                ))
            })?;
        match receipt.status {
            TransactionStatus::Confirmed | TransactionStatus::Included => {
                Ok(SubmitOutcome::Accepted {
                    tx_hash: Some(sent),
                })
            },
            TransactionStatus::Reverted | TransactionStatus::Failed => {
                Ok(SubmitOutcome::Rejected {
                    reason: format!(
                        "{function} tx {} status={:?} exit_code={:?}",
                        hex::encode(sent),
                        receipt.status,
                        receipt.exit_code
                    ),
                    exit_code: receipt.exit_code,
                })
            },
            TransactionStatus::Pending => Ok(SubmitOutcome::Pending {
                reason: format!(
                    "{function} tx {} still pending after timeout",
                    hex::encode(sent)
                ),
            }),
        }
    }
}

#[async_trait]
impl<C: IAckiNacki> AnSubmitter for AnInterfaceSubmitter<C> {
    async fn get_trust_state(&self) -> Result<Option<TrustState>, RelayerError> {
        let v = self
            .client
            .run_getter(&self.config.light_client, "getTrustState", json!({}))
            .await
            .map_err(RelayerError::from)?;
        let missing = || RelayerError::other("getTrustState: missing or malformed field");
        let hash: alloy::primitives::U256 = v
            .get("executionBlockHash")
            .and_then(|v| v.as_str())
            .ok_or_else(missing)?
            .parse()
            .map_err(|_| missing())?;
        Ok(Some(TrustState {
            ethereum_period: json_u64(v.get("ethereumPeriod")).ok_or_else(missing)?,
            committee_period: json_u64(v.get("committeePeriod")).ok_or_else(missing)?,
            reanchors_applied: json_u64(v.get("reAnchorsApplied")).ok_or_else(missing)?,
            active: json_bool(v.get("active")).ok_or_else(missing)?,
            checkpoint_ready: json_bool(v.get("checkpointReady")).ok_or_else(missing)?,
            finalized_slot: json_u64(v.get("finalizedSlot")).ok_or_else(missing)?,
            execution_block_hash: hash.to_be_bytes::<32>(),
        }))
    }

    async fn submit_update(&self, bundle: &StepProofBundle) -> Result<SubmitOutcome, RelayerError> {
        self.call(
            "submitUpdate",
            build_submit_params(&bundle.proof, &bundle.public_inputs),
        )
        .await
    }

    async fn submit_rotate(
        &self,
        bundle: &RotateProofBundle,
    ) -> Result<SubmitOutcome, RelayerError> {
        self.call(
            "submitRotate",
            build_submit_params(&bundle.proof, &bundle.public_inputs),
        )
        .await
    }

    async fn submit_ancestry(
        &self,
        header_rlps: &[Vec<u8>],
    ) -> Result<SubmitOutcome, RelayerError> {
        crate::header_rlp::link_headers(header_rlps)?;
        let header_rlps: Vec<String> = header_rlps.iter().map(hex::encode).collect();
        self.call("submitAncestry", json!({ "headerRlps": header_rlps }))
            .await
    }

    async fn next_recovery_hash(
        &self,
        after: u64,
    ) -> Result<Option<(u64, [u8; 32])>, RelayerError> {
        let output = self
            .client
            .run_getter(
                &self.config.light_client,
                "nextRecoveryHash",
                json!({ "afterGeneration": after }),
            )
            .await?;
        let generation = json_u64(output.get("generation"))
            .ok_or_else(|| RelayerError::other("nextRecoveryHash: missing generation"))?;
        if generation == 0 {
            return Ok(None);
        }
        let hash: alloy::primitives::U256 = output
            .get("executionBlockHash")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| RelayerError::other("nextRecoveryHash: missing execution hash"))?;
        if generation <= after {
            return Err(RelayerError::other(
                "nextRecoveryHash: generation did not advance",
            ));
        }
        Ok(Some((generation, hash.to_be_bytes::<32>())))
    }

    async fn checkpoint_at_sink(&self, hash: [u8; 32]) -> Result<Option<bool>, RelayerError> {
        let config = self
            .client
            .run_getter(&self.config.light_client, "getConfig", json!({}))
            .await?;
        let chain = config
            .get("l1ChainId")
            .ok_or_else(|| RelayerError::other("getConfig: missing l1ChainId"))?;
        let Some(address) = self.sink_address(&config)? else {
            return Ok(Some(true));
        };
        let output = self
            .bridge
            .run_getter(
                &address.to_string(),
                "isAcceptedBlockHash",
                json!({ "chainId": chain, "blockHash": format!("0x{}", hex::encode(hash)) }),
            )
            .await?;
        json_bool(output.get("value0"))
            .map(Some)
            .ok_or_else(|| RelayerError::other("isAcceptedBlockHash: missing result"))
    }

    async fn re_push_anchor(&self, block_hash: [u8; 32]) -> Result<SubmitOutcome, RelayerError> {
        self.call(
            "rePushAnchor",
            json!({ "blockHash": anchor_key_hex(&block_hash) }),
        )
        .await
    }

    async fn get_gloas_fork_slot(&self) -> Result<(u64, bool), RelayerError> {
        let v = self
            .client
            .run_getter(&self.config.light_client, "getGloasForkSlot", json!({}))
            .await
            .map_err(RelayerError::from)?;
        let slot = json_u64(v.get("gloasForkSlot"))
            .ok_or_else(|| RelayerError::other("getGloasForkSlot: missing gloasForkSlot"))?;
        let is_set = json_bool(v.get("isSet"))
            .ok_or_else(|| RelayerError::other("getGloasForkSlot: missing isSet"))?;
        Ok((slot, is_set))
    }

    async fn get_fork_schedule(&self) -> Result<ForkSchedule, RelayerError> {
        let v = self
            .client
            .run_getter(&self.config.light_client, "getForkSchedule", json!({}))
            .await
            .map_err(RelayerError::from)?;
        json_fork_schedule(v.get("forkSchedule"))
            .ok_or_else(|| RelayerError::other(format!("getForkSchedule answered {v}")))
    }

    async fn get_committee_state(&self) -> Result<CommitteeState, RelayerError> {
        let v = self
            .client
            .run_getter(&self.config.light_client, "getCommitteeState", json!({}))
            .await
            .map_err(RelayerError::from)?;
        let period = json_u64(v.get("committeePeriod"))
            .ok_or_else(|| RelayerError::other("getCommitteeState: missing committeePeriod"))?;
        let current_committee = json_uint256_le_word(v.get("currentCommittee"))
            .ok_or_else(|| RelayerError::other("getCommitteeState: missing currentCommittee"))?;
        let prev_committee = json_uint256_le_word(v.get("prevCommittee"))
            .ok_or_else(|| RelayerError::other("getCommitteeState: missing prevCommittee"))?;
        Ok(CommitteeState {
            current_committee,
            period,
            holds_previous: prev_committee != [0; 32],
            owner_rotation_enabled: json_bool(v.get("ownerRotationEnabled")),
        })
    }

    async fn get_head_finalized_slot(&self) -> Result<u64, RelayerError> {
        let v = self
            .client
            .run_getter(&self.config.light_client, "getHead", json!({}))
            .await
            .map_err(RelayerError::from)?;
        json_u64(v.get("finalizedSlot"))
            .ok_or_else(|| RelayerError::other("getHead: missing finalizedSlot"))
    }

    async fn is_proven_execution_block_hash(
        &self,
        block_hash: [u8; 32],
    ) -> Result<bool, RelayerError> {
        let v = self
            .client
            .run_getter(
                &self.config.light_client,
                "isProvenExecutionBlockHash",
                json!({ "blockHash": anchor_key_hex(&block_hash) }),
            )
            .await
            .map_err(RelayerError::from)?;
        json_bool(v.get("value0"))
            .ok_or_else(|| RelayerError::other("isProvenExecutionBlockHash: missing value0"))
    }

    /// Both clients record in one watch.
    fn account_watch(&self) -> Option<&AccountWatch> {
        self.client.account_watch()
    }

    async fn check_accounts(&self) -> Result<(), RelayerError> {
        self.check_sender().await.map(|_| ())
    }
}

pub(crate) async fn check_light_client_sender<C: IAckiNacki>(
    client: &C,
    address: &str,
    chain: Option<u64>,
    sender: [u8; 32],
) -> Result<serde_json::Value, RelayerError> {
    let owner = acki_nacki_interface::bridge::light_client_owner(client, address, chain).await?;
    if sender == owner.key {
        return Err(RelayerError::OwnerKey(format!(
            "EthBeaconLightClient owner key {}",
            owner.location
        )));
    }
    Ok(owner.config)
}

pub(crate) async fn check_bridge_sender<C: IAckiNacki>(
    bridge: &C,
    address: &ExtendedAddress,
    sender: [u8; 32],
) -> Result<(), RelayerError> {
    if sender == acki_nacki_interface::bridge::bridge_owner(bridge, address).await? {
        return Err(RelayerError::OwnerKey(format!(
            "eccBridge owner key at {address}"
        )));
    }
    Ok(())
}

fn json_u64(v: Option<&serde_json::Value>) -> Option<u64> {
    let v = v?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// The `mapping(uint64 => uint32)` of `getForkSchedule`: an object whose keys
/// are slots.
fn json_fork_schedule(v: Option<&serde_json::Value>) -> Option<ForkSchedule> {
    v?.as_object()?
        .iter()
        .map(|(slot, version)| {
            let slot = match slot.strip_prefix("0x") {
                Some(hex) => u64::from_str_radix(hex, 16).ok()?,
                None => slot.parse().ok()?,
            };
            let version = u32::try_from(json_u64(Some(version))?).ok()?;
            Some((slot, version.to_be_bytes()))
        })
        .collect::<Option<_>>()
        .map(ForkSchedule)
}

/// A `uint256` getter output (decimal or `0x` hex) as the 32-byte
/// little-endian word of the public inputs; the inverse of
/// [`le_word_to_uint256_hex`].
fn json_uint256_le_word(v: Option<&serde_json::Value>) -> Option<[u8; 32]> {
    let s = v?.as_str()?;
    let n: alloy::primitives::U256 = s.parse().ok()?;
    Some(n.to_le_bytes::<32>())
}

fn json_bool(v: Option<&serde_json::Value>) -> Option<bool> {
    let v = v?;
    v.as_bool()
        .or_else(|| match v.as_str() {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        })
        .or_else(|| match v.as_u64() {
            Some(0) => Some(false),
            Some(_) => Some(true),
            None => None,
        })
}

/// Compare a TVM `address` getter (`0:<hex>` / `0x<hex>` / `dapp::account`)
/// with the 64-hex account id from `AN_LIGHT_CLIENT`.
pub fn same_tvm_account(on_chain: &str, expected_account_id: &str) -> bool {
    let got = tvm_account_hex(on_chain);
    let exp = tvm_account_hex(expected_account_id);
    match (got, exp) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
        _ => false,
    }
}

/// `getAnchorConfig` returns the zero address until `setLightClientCode` runs.
pub fn is_zero_tvm_account(on_chain: &str) -> bool {
    tvm_account_hex(on_chain).is_some_and(|h| h.bytes().all(|b| b == b'0'))
}

fn tvm_account_hex(s: &str) -> Option<String> {
    if let Ok(ext) = ExtendedAddress::parse(s) {
        return Some(ext.account_id().to_ascii_lowercase());
    }
    let bare = s
        .trim()
        .strip_prefix("0:")
        .or_else(|| s.trim().strip_prefix("0x"))
        .unwrap_or(s.trim());
    if bare.len() == 64 && bare.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(bare.to_ascii_lowercase())
    } else {
        None
    }
}

fn classify_call_error(function: &str, error: &AckiNackiError) -> SubmitOutcome {
    // A reported abort is a failed attempt even with compute exit zero. Only
    // the code the node or the SDK reported counts: the text quotes account
    // addresses and timestamps, and a `244` in one could otherwise mark a
    // checkpoint as already on chain.
    let msg = error.to_string();
    let exit_code = error.exit_code();
    // Transport failures can arrive after broadcast. Keep step and rotate
    // proofs for retry, but charge ancestry attempts unless the SDK explicitly
    // refused to send. Match on words to avoid numbers inside addresses.
    let not_sent = [
        "Connection",
        "connect",
        "timed out",
        "timeout",
        "dns",
        "DNS",
        "unreachable",
        "reset by peer",
        "sending request",
        "Bad Gateway",
        "Service Unavailable",
        "Gateway Timeout",
        "was not executed",
        "Message expired",
    ];
    if exit_code.is_none() && not_sent.iter().any(|m| msg.contains(m)) {
        return SubmitOutcome::NotSent {
            reason: format!("{function}: {msg}"),
        };
    }
    SubmitOutcome::Rejected {
        reason: format!("{function} failed: {msg}"),
        exit_code,
    }
}

#[cfg(test)]
mod classify_tests {
    use super::*;

    fn failed(message: &str, exit_code: Option<i32>) -> AckiNackiError {
        AckiNackiError::TransactionFailed {
            message: message.to_owned(),
            exit_code,
        }
    }

    /// The error text carries the account address and timestamps. A 64-hex
    /// address holding `244` must not turn a refusal into "already on head":
    /// the daemon would record a head the chain refused, never resubmit that
    /// slot, and pay out the span behind it against an unproven anchor.
    #[test]
    fn digits_inside_the_address_are_not_read_as_a_refusal_code() {
        let msg = "Contract execution was terminated with error \
                   (account=244be1a9c3d05507f0e1b2449f3cc8a7d4e5f60718293a4b5c6d7e8f90a1b2c3) \
                   data={\"exit_code\":220}";
        let out = classify_call_error("submitUpdate", &failed(msg, Some(220)));
        assert!(
            matches!(out, SubmitOutcome::Rejected {
                exit_code: Some(220),
                ..
            }),
            "a 244 in the address must not be read as ERR_STALE_UPDATE: {out:?}"
        );
    }

    #[test]
    fn code_244_requires_an_independent_head_and_hash_check() {
        let msg = "tvm error (account=0abc) (exit_code=244)";
        assert!(matches!(
            classify_call_error("submitUpdate", &failed(msg, Some(244))),
            SubmitOutcome::Rejected {
                exit_code: Some(244),
                ..
            }
        ));
    }

    #[test]
    fn another_exit_code_is_a_refusal_not_a_transport_failure() {
        // The address holds 503; without the exit code this used to be read as
        // an unreachable endpoint and retried for free, forever.
        let msg = "tvm error (account=503f1a2b) (exit_code=249)";
        assert!(matches!(
            classify_call_error("submitAncestry", &failed(msg, Some(249))),
            SubmitOutcome::Rejected {
                exit_code: Some(249),
                ..
            }
        ));
    }

    /// An exit code in the text is not one the node reported: a node's or a
    /// proxy's words quoted in an error are not the contract's answer.
    #[test]
    fn an_exit_code_only_in_the_text_is_not_a_refusal_code() {
        for msg in [
            "queue full: exit_code=244 STALE_UPDATE",
            "local run: \"exit_code\":262 (local_exit_code=259)",
        ] {
            for error in [failed(msg, None), AckiNackiError::NetworkError(msg.into())] {
                assert!(matches!(
                    classify_call_error("submitUpdate", &error),
                    SubmitOutcome::Rejected {
                        exit_code: None,
                        ..
                    }
                ));
            }
        }
    }

    /// Legacy text without a receipt. Ancestry still charges an attempt.
    #[test]
    fn legacy_expiry_text_allows_a_retry() {
        let msg = "Message expired. Contract was not executed on chain.";
        assert!(matches!(
            classify_call_error("submitAncestry", &failed(msg, None)),
            SubmitOutcome::NotSent { .. }
        ));
    }

    #[test]
    fn a_refusal_with_no_exit_code_and_no_transport_word_is_a_refusal() {
        let msg = "unexpected failure (account=502aa1)";
        assert!(matches!(
            classify_call_error("submitAncestry", &failed(msg, None)),
            SubmitOutcome::Rejected {
                exit_code: None,
                ..
            }
        ));
    }
}
