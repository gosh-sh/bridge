//! [`AnSubmitter`] — abstraction over "how do we deliver the deposit to Acki
//! Nacki and finalise it?".
//!
//! The AN-side entry point is `eccBridge.finalizeDeposit(uint256 chainId,
//! bytes header, uint16 txIndex, bytes[] receiptProof, uint16 logIndex)`. The
//! bridge requires `keccak256(header)` to be an accepted block of `chainId`
//! (exit 224 otherwise, before it accepts the message), proves the receipt of
//! transaction `txIndex` against the header's `receiptsRoot`, reads log
//! `logIndex` of that receipt as the bridge's `Deposit` event, and deploys a
//! per-deposit `DepositVoucher`, whose `confirmDeposit` call back into the
//! bridge mints. Every deposit field comes from the proven receipt; the
//! relayer cannot change any of them.
//!
//! Two implementations:
//!
//! - [`MockAnSubmitter`] — an in-memory mirror of the voucher semantics, used
//!   by the unit tests to drive the relayer through many deposits without a
//!   live AN node.
//! - [`AnInterfaceSubmitter`] — wraps any [`acki_nacki_interface::IAckiNacki`]
//!   client: it ABI-encodes the `finalizeDeposit` call into an
//!   [`acki_nacki_interface::AckiNackiTransaction`] and sends it. The live
//!   client is [`acki_nacki_interface::TvmAckiNacki`]. A second
//!   `finalizeDeposit` for the same deposit fails in the voucher constructor
//!   (exit 51), so re-submission is rejected rather than double-crediting.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use acki_nacki_interface::{
    types::TxHash, AckiNackiError, ChildOutcome, ChildTransaction, ContractCallRequest,
    ExtendedAddress, IAckiNacki, TransactionStatus,
};
use alloy::primitives::{B256, U256};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::OnceCell;
use tracing::{debug, warn};
use tvm_client::{
    abi::{decode_message_body, Abi, ParamsOfDecodeMessageBody},
    ClientContext,
};

use crate::{
    error::RelayerError,
    types::DepositEvent,
    voucher::{self, DepositIdentity},
    witness::{check_gas_credit, check_witness_matches, DepositWitness},
};

/// Outcome of an [`AnSubmitter::submit`] call.
#[derive(Clone, Debug)]
pub enum SubmitOutcome {
    /// `finalizeDeposit` succeeded; the deposit's nullifier is now set.
    Finalized {
        /// `Some` for the live client (the AN tx hash), `None` for the mock.
        tx_hash: Option<[u8; 32]>,
    },
    /// The `depositId` nullifier was already consumed (someone else
    /// finalised it, or we retried after a successful submit we didn't
    /// observe). Treated as success for progress purposes.
    AlreadyFinalized,
    /// AN rejected the submission (receipt proof refused, malformed call).
    /// The relayer logs and records an attempt. `exit_code` is the code the
    /// node reported `finalizeDeposit` refused with; `None` when it reported
    /// none, or when the failure came after it (the voucher, its callback).
    Rejected {
        reason: String,
        exit_code: Option<i32>,
    },
    /// The tx was broadcast but confirmation timed out while still pending.
    /// Distinct from [`Rejected`] — the relayer retries without counting it
    /// as a failed attempt.
    Pending { reason: String },
}

#[async_trait]
pub trait AnSubmitter: Send + Sync {
    /// Read the AN bridge's canonical-chain gate before building the receipt
    /// proof. Errors must propagate: an unreadable gate is not permission to
    /// submit.
    async fn is_block_accepted(&self, event: &DepositEvent) -> Result<bool, RelayerError>;

    /// Cheap pre-check: has this deposit already been finalised on AN? Used
    /// to skip building and sending on replays. A backend that
    /// can't tell returns `Ok(false)` (the submit path is still safe — AN
    /// rejects double-finalisation).
    async fn is_finalized(&self, event: &DepositEvent) -> Result<bool, RelayerError>;

    /// The length, in base64 characters, of the external `finalizeDeposit`
    /// message for `witness`: what [`deposit_receipt::check_message_size`]
    /// judges before the message is sent. The message is encoded the way a
    /// send encodes it and then dropped; nothing is sent, and its id is not
    /// the id of any message sent later.
    async fn finalize_message_len(&self, witness: &DepositWitness) -> Result<usize, RelayerError>;

    /// Send `finalizeDeposit` with `witness` and finalise the deposit.
    async fn submit(
        &self,
        event: &DepositEvent,
        witness: &DepositWitness,
    ) -> Result<SubmitOutcome, RelayerError>;
}

// ─────────────────────────────────────────────────────────────────────
// MockAnSubmitter — in-memory nullifier mirror
// ─────────────────────────────────────────────────────────────────────

/// Verifier decision callback — returns `true` if the AN bridge would accept
/// the receipt proof. Tests inject `false` to drive the rejection path.
pub type VerifierDecision = Arc<dyn Fn(&DepositWitness) -> bool + Send + Sync>;

/// In-memory mirror of the AN `finalizeDeposit` voucher semantics.
pub struct MockAnSubmitter {
    inner: Mutex<MockInner>,
    verifier: VerifierDecision,
}

struct MockInner {
    nullifiers: HashSet<u64>,
    finalized_log: Vec<u64>,
    calls: Vec<&'static str>,
    message_len: Option<usize>,
}

impl MockAnSubmitter {
    /// Every receipt proof accepted (the common happy path).
    pub fn accepting() -> Self {
        Self::with_verifier(Arc::new(|_| true))
    }

    pub fn with_verifier(verifier: VerifierDecision) -> Self {
        Self {
            inner: Mutex::new(MockInner {
                nullifiers: HashSet::new(),
                finalized_log: Vec::new(),
                calls: Vec::new(),
                message_len: None,
            }),
            verifier,
        }
    }

    /// Answer [`AnSubmitter::finalize_message_len`] with `len` from now on.
    /// Until this is called the mock answers the base64 length of the
    /// witness's header and proof plus 512 bytes for the rest of a message.
    pub fn set_message_len(&self, len: usize) {
        self.inner.lock().expect("poisoned lock").message_len = Some(len);
    }

    /// Names of the [`AnSubmitter`] methods called, in order.
    pub fn calls(&self) -> Vec<&'static str> {
        self.inner.lock().expect("poisoned lock").calls.clone()
    }

    fn record(&self, name: &'static str) {
        self.inner.lock().expect("poisoned lock").calls.push(name);
    }

    /// Pre-seed a finalised deposit (simulate another relayer having already
    /// processed it).
    pub fn seed_finalized(&self, deposit_id: u64) {
        let mut inner = self.inner.lock().expect("poisoned lock");
        inner.nullifiers.insert(deposit_id);
    }

    pub fn finalized_count(&self) -> usize {
        self.inner
            .lock()
            .expect("poisoned lock")
            .finalized_log
            .len()
    }

    pub fn finalized_log(&self) -> Vec<u64> {
        self.inner
            .lock()
            .expect("poisoned lock")
            .finalized_log
            .clone()
    }
}

#[async_trait]
impl AnSubmitter for MockAnSubmitter {
    async fn is_block_accepted(&self, _: &DepositEvent) -> Result<bool, RelayerError> {
        self.record("is_block_accepted");
        Ok(true)
    }

    async fn is_finalized(&self, event: &DepositEvent) -> Result<bool, RelayerError> {
        self.record("is_finalized");
        Ok(self
            .inner
            .lock()
            .expect("poisoned lock")
            .nullifiers
            .contains(&event.deposit_id))
    }

    async fn finalize_message_len(&self, witness: &DepositWitness) -> Result<usize, RelayerError> {
        self.record("finalize_message_len");
        let scripted = self.inner.lock().expect("poisoned lock").message_len;
        Ok(scripted.unwrap_or_else(|| (witness.payload_len() + 512).div_ceil(3) * 4))
    }

    async fn submit(
        &self,
        event: &DepositEvent,
        witness: &DepositWitness,
    ) -> Result<SubmitOutcome, RelayerError> {
        self.record("submit");
        check_witness_matches(event, witness)?;
        check_gas_credit(witness)?;

        let mut inner = self.inner.lock().expect("poisoned lock");
        if inner.nullifiers.contains(&event.deposit_id) {
            return Ok(SubmitOutcome::AlreadyFinalized);
        }
        if !(self.verifier)(witness) {
            return Ok(SubmitOutcome::Rejected {
                reason: "the mock bridge refused the receipt proof".to_string(),
                exit_code: None,
            });
        }
        inner.nullifiers.insert(event.deposit_id);
        inner.finalized_log.push(event.deposit_id);
        Ok(SubmitOutcome::Finalized {
            tx_hash: None,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────
// AnInterfaceSubmitter — live delivery over IAckiNacki
// ─────────────────────────────────────────────────────────────────────

/// Static configuration for the live submitter. `finalizeDeposit` carries
/// no caller-supplied gas: the bridge pays its own after `tvm.accept()`.
#[derive(Clone, Debug)]
pub struct AnSubmitConfig {
    /// Relayer signer in SDK 3.0 `dapp_id::account_id` form.
    pub from: String,
    /// Bridge contract in SDK 3.0 `dapp_id::account_id` form.
    pub token_bridge: String,
    /// Seconds to wait for the finalize tx to confirm.
    pub confirm_timeout_secs: u64,
}

/// Live AN submitter. Encodes `finalizeDeposit` and sends it through an
/// [`IAckiNacki`] client.
///
/// With [`Self::with_voucher_check`], `is_finalized` looks for the deposit's
/// `DepositVoucher` on AN (see [`crate::voucher`]); without it, or when the
/// lookup fails, it returns `Ok(false)` and the deposit is submitted. That is
/// safe: a duplicate `finalizeDeposit` still exits 0, but its voucher deploy
/// fails with exit 51, which [`settle_finalize`] reports as
/// [`SubmitOutcome::AlreadyFinalized`]. A duplicate NACKL one above the NACKL
/// now locked for its chain is refused with 236 instead; with the voucher
/// check, a refusal whose voucher exists reads as
/// [`SubmitOutcome::AlreadyFinalized`], otherwise as
/// [`SubmitOutcome::Pending`]. A deposit the bridge cannot pay yet is released:
/// the bridge tells its voucher to delete itself, and it reads as
/// [`SubmitOutcome::Pending`].
pub struct AnInterfaceSubmitter<C: IAckiNacki> {
    client: Arc<C>,
    config: AnSubmitConfig,
    voucher_check: Option<VoucherCheck>,
}

/// What the voucher pre-check needs beyond the client.
struct VoucherCheck {
    ctx: Arc<ClientContext>,
    bridge_abi: Abi,
    /// `_depositVoucherCode`, read from the bridge once per process.
    code: OnceCell<String>,
}

impl<C: IAckiNacki> AnInterfaceSubmitter<C> {
    pub fn new(client: Arc<C>, config: AnSubmitConfig) -> Self {
        Self {
            client,
            config,
            voucher_check: None,
        }
    }

    /// Answer `is_finalized` by looking for the deposit's `DepositVoucher`.
    /// `bridge_abi` is the deployed bridge's ABI; its storage fields are what
    /// locates `_depositVoucherCode`.
    pub fn with_voucher_check(mut self, bridge_abi: Abi) -> Result<Self, RelayerError> {
        self.voucher_check = Some(VoucherCheck {
            ctx: voucher::offline_context()?,
            bridge_abi,
            code: OnceCell::new(),
        });
        Ok(self)
    }

    #[cfg(test)]
    fn with_voucher_code(mut self, code: &str) -> Self {
        self.voucher_check = Some(VoucherCheck {
            ctx: voucher::offline_context().unwrap(),
            bridge_abi: crate::an_config::bridge_abi(),
            code: OnceCell::new_with(Some(code.to_string())),
        });
        self
    }

    async fn require_bridge_storage_version(&self) -> Result<(), RelayerError> {
        if self.voucher_check.is_some() {
            let bridge = ExtendedAddress::parse(&self.config.token_bridge)?;
            voucher::require_bridge_storage_version(self.client.as_ref(), &bridge).await?;
        }
        Ok(())
    }

    async fn voucher_code(&self, check: &VoucherCheck) -> Result<String, RelayerError> {
        check
            .code
            .get_or_try_init(|| async {
                let bridge = ExtendedAddress::parse(&self.config.token_bridge)
                    .map_err(RelayerError::from)?;
                voucher::require_bridge_storage_version(self.client.as_ref(), &bridge).await?;
                let data = self
                    .client
                    .get_account_info(&bridge)
                    .await
                    .map_err(RelayerError::from)?
                    .and_then(|info| info.data)
                    .ok_or_else(|| RelayerError::other("bridge account has no data"))?;
                voucher::voucher_code_from_bridge_data(&check.ctx, &check.bridge_abi, &data)
            })
            .await
            .cloned()
    }

    async fn voucher_active(
        &self,
        check: &VoucherCheck,
        event: &DepositEvent,
    ) -> Result<bool, RelayerError> {
        let code = self.voucher_code(check).await?;
        let id = DepositIdentity {
            deposit_id: U256::from(event.deposit_id),
            contract_addr: U256::from_be_slice(event.source_contract.as_slice()),
            chain_id: U256::from(event.source_chain_id),
        };
        let account = voucher::voucher_account_id(&check.ctx, &code, &id)?;
        // A voucher is the root of its own dapp.
        let address =
            ExtendedAddress::parse(&format!("{account}::{account}")).map_err(RelayerError::from)?;
        let info = self
            .client
            .get_account_info(&address)
            .await
            .map_err(RelayerError::from)?;
        debug!(deposit_id = event.deposit_id, voucher = %account, ?info, "voucher pre-check");
        if !info.is_some_and(|i| i.active) {
            return Ok(false);
        }
        let verdict = voucher_verdict(self.client.as_ref(), &account.to_string())
            .await
            .map_err(RelayerError::from)?;
        Ok(match verdict {
            Verdict::Paid => true,
            Verdict::Unknown => {
                finalized_by_event(
                    self.client.as_ref(),
                    check,
                    &self.config.token_bridge,
                    event,
                )
                .await?
            },
            _ => false,
        })
    }

    /// Submit a witness directly, without a [`DepositEvent`] to compare it
    /// with: the bridge reads every deposit field from the proven receipt, so
    /// this is the path of the `finalize-one` operator command, where the
    /// Ethereum event is not fetched again. A witness the bridge could not
    /// check within its gas credit is refused before anything is sent.
    pub async fn submit_witness(
        &self,
        witness: &DepositWitness,
    ) -> Result<SubmitOutcome, RelayerError> {
        check_gas_credit(witness)?;
        self.require_bridge_storage_version().await?;
        let call = self.finalize_call(witness)?;

        let sent = match self.client.call_contract(call).await {
            Ok(hash) => hash,
            // Neither a local expiry nor a missing confirmation is evidence
            // of a refusal. Leave the retry budget intact and check the voucher.
            Err(
                e @ (AckiNackiError::ExpiredBeforeSend | AckiNackiError::TransactionNotFound(_)),
            ) => {
                return Ok(SubmitOutcome::Pending {
                    reason: e.to_string(),
                });
            },
            Err(e) => return Ok(classify_call_error(&e)),
        };
        let receipt = self
            .client
            .wait_for_confirmation(&sent, self.config.confirm_timeout_secs)
            .await?;

        match receipt.status {
            TransactionStatus::Confirmed | TransactionStatus::Included => self.settle(&sent).await,
            TransactionStatus::Reverted | TransactionStatus::Failed => Ok(classify_reverted(
                receipt.exit_code,
                &format!("{:?}", receipt.status),
            )),
            TransactionStatus::Pending => Ok(SubmitOutcome::Pending {
                reason: "finalizeDeposit tx still pending after timeout".to_string(),
            }),
        }
    }

    /// The bridge's `isAcceptedBlockHash(chainId, blockHash)`: whether block
    /// `block_hash` of `chain_id` is in its canonical-chain anchor set. A read
    /// that fails, or an answer that is not a boolean, is an `Err`.
    pub async fn is_accepted_block_hash(
        &self,
        chain_id: u64,
        block_hash: B256,
    ) -> Result<bool, RelayerError> {
        accepted_block_hash(
            self.client.as_ref(),
            &self.config.token_bridge,
            chain_id,
            block_hash,
        )
        .await
    }

    /// The `finalizeDeposit` call for `witness`: what [`Self::submit_witness`]
    /// sends and what [`AnSubmitter::finalize_message_len`] measures.
    fn finalize_call(&self, witness: &DepositWitness) -> Result<ContractCallRequest, RelayerError> {
        Ok(finalize_call(
            ExtendedAddress::parse(&self.config.from).map_err(RelayerError::from)?,
            ExtendedAddress::parse(&self.config.token_bridge).map_err(RelayerError::from)?,
            witness,
        ))
    }

    /// Waits up to `confirm_timeout_secs` for [`settle_finalize`] to reach a
    /// verdict.
    async fn settle(&self, root: &TxHash) -> Result<SubmitOutcome, RelayerError> {
        let deadline = Instant::now() + settle_timeout(self.config.confirm_timeout_secs);
        let mut last_error = None;
        loop {
            match settle_finalize(self.client.as_ref(), root).await {
                Ok(Some(outcome)) => return Ok(outcome),
                Ok(None) => {},
                Err(AckiNackiError::NotImplemented) => {
                    warn!(
                        tx = %hex::encode(root),
                        "AN client cannot read child transactions; finalizeDeposit counted as \
                         finalized without checking the voucher"
                    );
                    return Ok(SubmitOutcome::Finalized {
                        tx_hash: Some(*root),
                    });
                },
                Err(e) => last_error = Some(e.to_string()),
            }
            if Instant::now() >= deadline {
                let why = last_error.map(|e| format!(": {e}")).unwrap_or_default();
                return Ok(SubmitOutcome::Pending {
                    reason: format!(
                        "finalizeDeposit {} exited 0 but its voucher deploy and confirmDeposit \
                         are not both visible yet{why}",
                        hex::encode(root)
                    ),
                });
            }
            tokio::time::sleep(SETTLE_POLL).await;
        }
    }
}

/// TVM: the constructor of an already deployed contract was called again — a
/// `DepositVoucher` for this deposit exists, so it was finalized before.
pub(crate) const EXIT_CONSTRUCTOR_ALREADY_CALLED: i32 = 51;
/// TVM: cell underflow. From a voucher constructor, the signature of a bridge
/// whose `_depositVoucherCode` predates the voucher's constructor ABI.
pub(crate) const EXIT_CELL_UNDERFLOW: i32 = 9;

// eccBridge `modifiers/errors.sol`.
pub(crate) const EXIT_ZERO_AMOUNT: i32 = 204;
pub(crate) const EXIT_INVALID_SENDER: i32 = 207;
pub(crate) const EXIT_OVERFLOW: i32 = 214;
pub(crate) const EXIT_HASH_MISMATCH: i32 = 219;
pub(crate) const EXIT_UNSUPPORTED_SRC_CHAIN: i32 = 222;
pub(crate) const EXIT_UNKNOWN_BLOCK: i32 = 224;
pub(crate) const EXIT_ZERO_RECIPIENT: i32 = 230;
pub(crate) const EXIT_PAUSED: i32 = 231;
pub(crate) const EXIT_TVL_CAP: i32 = 235;
pub(crate) const EXIT_CHAIN_BALANCE_EXCEEDED: i32 = 236;
pub(crate) const EXIT_TOKEN_UNREGISTERED: i32 = 241;
pub(crate) const EXIT_TOKEN_DEPOSITS_DISABLED: i32 = 243;
pub(crate) const EXIT_NOT_DEPOSIT_LOG: i32 = 244;

// eccBridge `EthTrie.sol`: the receipt proof.
pub(crate) const EXIT_TRIE_SHORT: i32 = 300;
pub(crate) const EXIT_TRIE_RLP: i32 = 301;
pub(crate) const EXIT_TRIE_NODE_HASH: i32 = 302;
pub(crate) const EXIT_TRIE_PATH: i32 = 303;
pub(crate) const EXIT_TRIE_INLINE: i32 = 304;
pub(crate) const EXIT_TRIE_ABSENT: i32 = 305;
pub(crate) const EXIT_NO_LOG: i32 = 307;
pub(crate) const EXIT_RECEIPT_STATUS: i32 = 308;

/// What 300–305 share: the proof does not lead from the header's
/// `receiptsRoot` to the receipt.
const RECEIPT_PROOF_HINT: &str = "the receipt proof does not match the header's receiptsRoot; the \
                                  relayer builds a fresh one on the next attempt. If it keeps \
                                  failing, the source RPC serves receipts that are not the \
                                  block's: point --rpc-url at another node";

/// Names the `finalizeDeposit` revert and, where the cause is bridge
/// configuration rather than a bad deposit, says which call fixes it. The
/// fail-closed settings must be re-set by hand after every deploy or code
/// upgrade (they are not threaded through `onCodeUpgrade`), so without this the
/// first deposit after a redeploy reads as a broken bridge.
pub(crate) fn describe_exit_code(code: i32) -> Option<&'static str> {
    match code {
        EXIT_ZERO_AMOUNT => Some("ERR_ZERO_AMOUNT — the proven deposit amount is zero"),
        EXIT_OVERFLOW => Some("ERR_OVERFLOW — the proven deposit amount does not fit a uint64"),
        EXIT_NOT_DEPOSIT_LOG => Some(
            "ERR_NOT_DEPOSIT_LOG — the log at logIndex of the proven receipt is not a Deposit \
             event in the shape the bridge reads (three topics, four data words); the EVM bridge \
             emitting it is not the one this AN bridge was built for",
        ),
        EXIT_TRIE_SHORT => Some("ERR_SHORT — a receipt proof item ends early"),
        EXIT_TRIE_RLP => Some("ERR_RLP — a receipt proof item is malformed"),
        EXIT_TRIE_NODE_HASH => {
            Some("ERR_NODE_HASH — a receipt proof node does not hash to its parent")
        },
        EXIT_TRIE_PATH => Some("ERR_PATH — the receipt proof does not follow txIndex"),
        EXIT_TRIE_INLINE => Some(
            "ERR_INLINE — the receipt trie of this block has a node under 32 bytes, which the \
             bridge cannot walk; the deposit needs the EVM bridge operator",
        ),
        EXIT_TRIE_ABSENT => Some("ERR_ABSENT — no receipt at txIndex in this block"),
        EXIT_NO_LOG => Some(
            "ERR_NO_LOG — the proven receipt has no log at logIndex; logIndex counts within the \
             receipt, not the block",
        ),
        EXIT_RECEIPT_STATUS => Some(
            "ERR_RECEIPT_STATUS — the deposit transaction failed on the source chain, so there is \
             no deposit to finalize",
        ),
        EXIT_UNSUPPORTED_SRC_CHAIN => Some(
            "ERR_UNSUPPORTED_SRC_CHAIN — the proven (chainId, source contract) pair is not \
             allowlisted; owner must call setTrustedL1Bridge(chainId, l1Bridge, true). If that \
             exits with 228, l1Bridge is trusted under another chain (getTrustedL1BridgeChain): \
             when that trust is right, the deposit came from a contract at the same address on \
             another chain; see the operator runbook",
        ),
        EXIT_UNKNOWN_BLOCK => Some(
            "ERR_UNKNOWN_BLOCK — the deposit's block is not in the canonical-chain anchor set; \
             confirm canonicality with `scripts/deposit_anchor_params.py --verify`, then the \
             chain's anchor writer must admit it — the owner's setAcceptedBlockHash(chainId, \
             blockHash, true) while owner anchors are enabled for that chain, the light client \
             for Ethereum, the Arbitrum block verifier (`eth-lc-relayer arbitrum-anchors`) for \
             Arbitrum",
        ),
        EXIT_ZERO_RECIPIENT => Some("ERR_ZERO_RECIPIENT — the proven AN recipient is zero"),
        _ => None,
    }
}

/// Explains a failed `DepositVoucher` constructor. It runs in its own
/// transaction after `finalizeDeposit` has already exited 0, so nothing was
/// minted and nothing upstream reports it.
fn describe_voucher_exit(code: Option<i32>) -> &'static str {
    match code {
        Some(EXIT_CELL_UNDERFLOW) => {
            "cell underflow in the voucher constructor — the bridge's _depositVoucherCode does not \
             match the DepositVoucher constructor it calls; compare getDepositVoucherCodeHash() \
             with the compiled DepositVoucher and redeploy the pair"
        },
        Some(EXIT_INVALID_SENDER) => {
            "ERR_INVALID_SENDER — the voucher's USDC_BRIDGE_ADDRESS is not this bridge"
        },
        Some(EXIT_HASH_MISMATCH) => {
            "ERR_HASH_MISMATCH — the voucher's deposit hash disagrees with the bridge's"
        },
        _ => "DepositVoucher deploy failed",
    }
}

fn rejected(code: i32, context: &str, detail: &str) -> SubmitOutcome {
    let reason = match (describe_exit_code(code), code) {
        (
            Some(hint),
            EXIT_TRIE_SHORT | EXIT_TRIE_RLP | EXIT_TRIE_NODE_HASH | EXIT_TRIE_PATH
            | EXIT_TRIE_ABSENT,
        ) => format!("{hint}; {RECEIPT_PROOF_HINT} (exit_code={code}): {detail}"),
        (Some(hint), _) => format!("{hint} (exit_code={code}): {detail}"),
        (None, _) => format!("{context} (exit_code={code}): {detail}"),
    };
    SubmitOutcome::Rejected {
        reason,
        exit_code: Some(code),
    }
}

pub(crate) fn classify_exit(code: i32, context: &str, detail: &str) -> SubmitOutcome {
    match code {
        EXIT_CONSTRUCTOR_ALREADY_CALLED => SubmitOutcome::AlreadyFinalized,
        // A paused lane rejects every deposit; counting that against the
        // deposit would park healthy deposits for the length of the pause.
        EXIT_PAUSED => SubmitOutcome::Pending {
            reason: format!(
                "ERR_PAUSED — the bridge lane is paused (setPaused); retrying until it resumes \
                 (exit_code={code}): {detail}"
            ),
        },
        EXIT_TVL_CAP => SubmitOutcome::Pending {
            reason: format!(
                "ERR_TVL_CAP — source-chain deposit capacity is full; waiting for withdrawals \
                 (exit_code={code}): {detail}"
            ),
        },
        EXIT_CHAIN_BALANCE_EXCEEDED => SubmitOutcome::Pending {
            reason: format!(
                "ERR_CHAIN_BALANCE_EXCEEDED — the bridge holds less NACKL locked for the source \
                 chain than this deposit; waiting for withdrawals to lock more \
                 (exit_code={code}): {detail}"
            ),
        },
        EXIT_TOKEN_UNREGISTERED => SubmitOutcome::Pending {
            reason: format!(
                "ERR_TOKEN_UNREGISTERED — this token is not registered for the source chain; \
                 retrying until the owner calls setBridgeToken (exit_code={code}): {detail}"
            ),
        },
        EXIT_TOKEN_DEPOSITS_DISABLED => SubmitOutcome::Pending {
            reason: format!(
                "ERR_TOKEN_DEPOSITS_DISABLED — deposits of this token are closed on AN; retrying \
                 until setBridgeToken reopens them (exit_code={code}): {detail}"
            ),
        },
        400 | 402 => SubmitOutcome::Pending {
            reason: format!(
                "external message already seen or expired; observe the voucher before retrying \
                 (exit_code={code}): {detail}"
            ),
        },
        401 => rejected(
            code,
            "external message expiry exceeds the five-minute window",
            detail,
        ),
        code => rejected(code, context, detail),
    }
}

fn classify_reverted(exit_code: Option<i32>, detail: &str) -> SubmitOutcome {
    match exit_code {
        Some(code) => classify_exit(code, "finalizeDeposit reverted", detail),
        None => SubmitOutcome::Rejected {
            reason: format!("finalizeDeposit tx status = {detail}"),
            exit_code: None,
        },
    }
}

/// A failed `finalizeDeposit` call by the exit code the node or the SDK
/// reported with it; the text is never read for one.
fn classify_call_error(error: &AckiNackiError) -> SubmitOutcome {
    let msg = error.to_string();
    match error.exit_code() {
        Some(code) => classify_exit(code, "finalizeDeposit failed", &msg),
        None => SubmitOutcome::Rejected {
            reason: format!("finalizeDeposit call failed: {msg}"),
            exit_code: None,
        },
    }
}

/// What the two transactions a `finalizeDeposit` that exited 0 sets off
/// show: the `DepositVoucher` deploy, then the voucher's callback into the
/// bridge, which is where the mint happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FinalizeVerdict {
    /// The voucher was deployed, its callback's transaction succeeded (not
    /// aborted, and an exit code of zero or none reported) and paid the
    /// deposit rather than release the voucher. `callback` is that
    /// transaction.
    Credited { callback: ChildOutcome },
    /// The voucher's constructor had run before (exit 51). `voucher` is its
    /// address; what its own callback led to is read from it.
    VoucherExisted { voucher: String },
    /// The voucher deploy failed otherwise; nothing was minted.
    VoucherNotDeployed { reason: String },
    /// The voucher was deployed and its callback's transaction failed.
    CallbackFailed { reason: String },
    /// The voucher was deployed and its callback succeeded, but the bridge
    /// could not pay the deposit and told the voucher to delete itself
    /// (`release`): nothing was credited and the deposit can be finalized
    /// again.
    Released { reason: String },
}

/// How [`finalize_verdict`] reads child transactions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChildReads {
    /// [`IAckiNacki::get_internal_children`], as the external path always has.
    Lenient,
    /// [`IAckiNacki::get_internal_children_strict`]: an answer that cannot be
    /// read is an error.
    Strict,
}

async fn children_of<C: IAckiNacki + ?Sized>(
    client: &C,
    tx: &TxHash,
    reads: ChildReads,
) -> Result<Vec<ChildTransaction>, AckiNackiError> {
    match reads {
        ChildReads::Lenient => client.get_internal_children(tx).await,
        ChildReads::Strict => client.get_internal_children_strict(tx).await,
    }
}

/// The [`FinalizeVerdict`] on the `finalizeDeposit` transaction `root`;
/// `None` while the voucher deploy or the callback is not yet visible.
pub(crate) async fn finalize_verdict<C: IAckiNacki + ?Sized>(
    client: &C,
    root: &TxHash,
    reads: ChildReads,
) -> Result<Option<FinalizeVerdict>, AckiNackiError> {
    let children = children_of(client, root, reads).await?;
    let Some(voucher) = children.first() else {
        // Empty is also "transaction not indexed yet": GraphQL returns
        // `transaction: null` and `parse_internal_children` yields `[]`.
        // Rejecting here parked successful deposits after a laggy index.
        return Ok(None);
    };
    let Some(deploy) = &voucher.outcome else {
        return Ok(None);
    };
    if deploy.exit_code == Some(EXIT_CONSTRUCTOR_ALREADY_CALLED) {
        return Ok(Some(FinalizeVerdict::VoucherExisted {
            voucher: voucher.dst.clone(),
        }));
    }
    if !deploy.is_success() {
        return Ok(Some(FinalizeVerdict::VoucherNotDeployed {
            reason: format!(
                "{} (voucher {}, exit_code={:?}, aborted={}); nothing was minted",
                describe_voucher_exit(deploy.exit_code),
                voucher.dst,
                deploy.exit_code,
                deploy.aborted,
            ),
        }));
    }

    let confirms = children_of(client, &deploy.tx_hash, reads).await?;
    let Some(confirm) = confirms.first() else {
        return Ok(None);
    };
    match &confirm.outcome {
        None => Ok(None),
        Some(c) if c.is_success() => match payout(client, &c.tx_hash, reads).await? {
            Verdict::Paid => Ok(Some(FinalizeVerdict::Credited {
                callback: c.clone(),
            })),
            Verdict::Released => Ok(Some(FinalizeVerdict::Released {
                reason: format!(
                    "the bridge cannot pay this deposit now (NACKL lock or token registration) \
                     and released voucher {}; nothing was credited, and finalizeDeposit can be \
                     sent again",
                    voucher.dst
                ),
            })),
            Verdict::Aborted(_) | Verdict::Unknown => Ok(None),
        },
        Some(c) => Ok(Some(FinalizeVerdict::CallbackFailed {
            reason: aborted_reason(c, &voucher.dst),
        })),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Paid,
    Released,
    Aborted(ChildOutcome),
    Unknown,
}

/// What the successful callback transaction `confirm` did, by the event the
/// bridge emitted in it ([`callback_event`]). No event seen (the transaction
/// is not indexed yet) is [`Verdict::Unknown`]. A client that reads child
/// transactions but not events is an error, never `NotImplemented`: that one
/// tells [`AnInterfaceSubmitter::settle`] the client reads no child
/// transactions at all, and it would count a callback that released the
/// voucher as finalized.
async fn payout<C: IAckiNacki + ?Sized>(
    client: &C,
    confirm: &TxHash,
    reads: ChildReads,
) -> Result<Verdict, AckiNackiError> {
    let events = match reads {
        ChildReads::Lenient => client.get_events(confirm).await,
        ChildReads::Strict => client.get_events_strict(confirm).await,
    }
    .map_err(|e| match e {
        AckiNackiError::NotImplemented => AckiNackiError::Unsupported(format!(
            "it reads child transactions but not their events, so the callback {} cannot be told \
             a payout from a release",
            hex::encode(confirm)
        )),
        e => e,
    })?;
    Ok(match callback_event(&events) {
        Some(CallbackEvent::Finalized) => Verdict::Paid,
        Some(CallbackEvent::Refused) => Verdict::Released,
        None => Verdict::Unknown,
    })
}

/// What a successful voucher callback did, as the bridge says it in the same
/// transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallbackEvent {
    /// `DepositFinalized`: the deposit was paid.
    Finalized,
    /// `DepositRefused`: the bridge could not pay it and released the voucher.
    Refused,
}

/// The event among `events` (the destinations of a callback transaction's
/// external messages) that says what the callback did; `None` for neither,
/// or for both. The messages the callback sent cannot tell: a deposit may
/// name its own voucher's address as its recipient, and then the payout goes
/// where a release goes.
pub(crate) fn callback_event(events: &[String]) -> Option<CallbackEvent> {
    let finalized = events.iter().any(|e| e == DEPOSIT_FINALIZED_DST);
    let refused = events.iter().any(|e| e == DEPOSIT_REFUSED_DST);
    match (finalized, refused) {
        (true, false) => Some(CallbackEvent::Finalized),
        (false, true) => Some(CallbackEvent::Refused),
        _ => None,
    }
}

async fn voucher_verdict<C: IAckiNacki>(
    client: &C,
    voucher: &str,
) -> Result<Verdict, AckiNackiError> {
    let id = voucher.rsplit(':').next().unwrap_or_default();
    let address = ExtendedAddress::parse(&format!("{id}::{id}"))?;
    let Some(deploy) = client.get_last_deploy(&address).await? else {
        return Ok(Verdict::Unknown);
    };
    let confirms = client.get_internal_children(&deploy).await?;
    match confirms.first().and_then(|c| c.outcome.clone()) {
        None => Ok(Verdict::Unknown),
        Some(c) if c.is_success() => payout(client, &c.tx_hash, ChildReads::Lenient).await,
        Some(c) => Ok(Verdict::Aborted(c)),
    }
}

/// Where the bridge emits `DepositFinalized` (`DepositFinalizedEmit`, 619)
/// and `DepositRefused` (`DepositRefusedEmit`, 621), as the index writes an
/// external address.
pub(crate) const DEPOSIT_FINALIZED_DST: &str =
    ":000000000000000000000000000000000000000000000000000000000000026b";
pub(crate) const DEPOSIT_REFUSED_DST: &str =
    ":000000000000000000000000000000000000000000000000000000000000026d";
const EVENT_PAGES: usize = 40;

fn event_u256(v: &serde_json::Value) -> Option<U256> {
    let s = v.as_str()?;
    match s.strip_prefix("0x") {
        Some(hex) => U256::from_str_radix(hex, 16).ok(),
        None => U256::from_str_radix(s, 10).ok(),
    }
}

async fn finalized_by_event<C: IAckiNacki>(
    client: &C,
    check: &VoucherCheck,
    bridge: &str,
    event: &DepositEvent,
) -> Result<bool, RelayerError> {
    let address = ExtendedAddress::parse(bridge).map_err(RelayerError::from)?;
    let mut before = None;
    for _ in 0..EVENT_PAGES {
        let page = client
            .get_ext_out_page(&address, before.clone())
            .await
            .map_err(RelayerError::from)?;
        for m in page
            .messages
            .iter()
            .filter(|m| m.dst == DEPOSIT_FINALIZED_DST)
        {
            let Some(body) = &m.body else { continue };
            let Ok(decoded) = decode_message_body(check.ctx.clone(), ParamsOfDecodeMessageBody {
                abi: check.bridge_abi.clone(),
                body: body.clone(),
                is_internal: false,
                allow_partial: false,
                function_name: None,
                data_layout: None,
            }) else {
                continue;
            };
            let Some(v) = decoded.value.filter(|_| decoded.name == "DepositFinalized") else {
                continue;
            };
            if event_u256(&v["depositId"]) == Some(U256::from(event.deposit_id))
                && event_u256(&v["contractAddr"])
                    == Some(U256::from_be_slice(event.source_contract.as_slice()))
                && event_u256(&v["chainId"]) == Some(U256::from(event.source_chain_id))
            {
                return Ok(true);
            }
        }
        let deposited = u64::try_from(event.timestamp).unwrap_or(0);
        if page
            .messages
            .last()
            .is_some_and(|m| m.created_at != 0 && m.created_at < deposited)
        {
            break;
        }
        match page.older {
            Some(cursor) if before.as_ref() != Some(&cursor) => before = Some(cursor),
            _ => break,
        }
    }
    Ok(false)
}

fn aborted_reason(c: &ChildOutcome, voucher: &str) -> String {
    format!(
        "confirmDeposit failed (exit_code={:?}, aborted={}) after voucher {voucher} was deployed; \
         nothing was minted and the voucher stays spent. A bridge in working order pays a \
         confirmation or refuses it, so the bridge or the network is misconfigured: \
         contracts/an/README.md, \"An aborted confirmation\"",
        c.exit_code, c.aborted,
    )
}

fn aborted_confirm(c: ChildOutcome, voucher: &str) -> SubmitOutcome {
    SubmitOutcome::Rejected {
        reason: aborted_reason(&c, voucher),
        exit_code: None,
    }
}

/// Verdict on a `finalizeDeposit` that exited 0, for the external path: a
/// failed voucher deploy and a failed callback are both rejections, a
/// released voucher leaves the deposit pending, and an existing voucher is
/// judged by what its own callback led to. `None` while either transaction is
/// not yet visible.
async fn settle_finalize<C: IAckiNacki>(
    client: &C,
    root: &TxHash,
) -> Result<Option<SubmitOutcome>, AckiNackiError> {
    let Some(verdict) = finalize_verdict(client, root, ChildReads::Lenient).await? else {
        return Ok(None);
    };
    Ok(Some(match verdict {
        FinalizeVerdict::Credited {
            ..
        } => SubmitOutcome::Finalized {
            tx_hash: Some(*root),
        },
        FinalizeVerdict::VoucherExisted {
            voucher,
        } => match voucher_verdict(client, &voucher).await? {
            Verdict::Paid => SubmitOutcome::AlreadyFinalized,
            Verdict::Aborted(c) => aborted_confirm(c, &voucher),
            Verdict::Released | Verdict::Unknown => SubmitOutcome::Pending {
                reason: format!(
                    "voucher {voucher} exists and no payout behind it is visible yet; this \
                     deposit is looked at again on a later attempt"
                ),
            },
        },
        FinalizeVerdict::Released {
            reason,
        } => SubmitOutcome::Pending {
            reason,
        },
        FinalizeVerdict::VoucherNotDeployed {
            reason,
        }
        | FinalizeVerdict::CallbackFailed {
            reason,
        } => SubmitOutcome::Rejected {
            reason,
            exit_code: None,
        },
    }))
}

/// Interval between looks at the voucher and `confirmDeposit` transactions.
pub(crate) const SETTLE_POLL: Duration = Duration::from_secs(2);

/// How long the outcome of a sent `finalizeDeposit` is looked for:
/// `confirm_timeout_secs` ([`AnSubmitConfig::confirm_timeout_secs`]), and at
/// least a second.
pub(crate) fn settle_timeout(confirm_timeout_secs: u64) -> Duration {
    Duration::from_secs(confirm_timeout_secs.max(1))
}

/// The external `finalizeDeposit` call of `witness` from `from` to the bridge
/// `to`: what a signer sends and what is measured before it does.
pub(crate) fn finalize_call(
    from: ExtendedAddress,
    to: ExtendedAddress,
    witness: &DepositWitness,
) -> ContractCallRequest {
    ContractCallRequest {
        from,
        to,
        function: "finalizeDeposit".to_string(),
        params: witness.finalize_params(),
    }
}

/// The bridge `bridge`'s `isAcceptedBlockHash(chainId, blockHash)`, read
/// through `client`. A read that fails, or an answer that is not a boolean,
/// is an `Err`.
pub(crate) async fn accepted_block_hash<C: IAckiNacki + ?Sized>(
    client: &C,
    bridge: &str,
    chain_id: u64,
    block_hash: B256,
) -> Result<bool, RelayerError> {
    let output = client
        .run_getter(
            bridge,
            "isAcceptedBlockHash",
            accepted_block_hash_params(chain_id, block_hash),
        )
        .await?;
    output
        .get("value0")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| RelayerError::other("isAcceptedBlockHash: expected a boolean value0"))
}

fn accepted_block_hash_params(chain_id: u64, block_hash: B256) -> serde_json::Value {
    json!({
        "chainId": chain_id.to_string(),
        "blockHash": format!("{block_hash:#x}"),
    })
}

#[async_trait]
impl<C: IAckiNacki> AnSubmitter for AnInterfaceSubmitter<C> {
    async fn is_block_accepted(&self, event: &DepositEvent) -> Result<bool, RelayerError> {
        self.is_accepted_block_hash(event.source_chain_id, event.block_hash)
            .await
    }

    async fn is_finalized(&self, event: &DepositEvent) -> Result<bool, RelayerError> {
        let Some(check) = &self.voucher_check else {
            return Ok(false);
        };
        // A failed compatibility read must not become permission to send.
        // Keep it outside the optional voucher lookup's retry fallback.
        self.require_bridge_storage_version().await?;
        match self.voucher_active(check, event).await {
            Ok(active) => Ok(active),
            Err(e) if e.stops_daemon() => Err(e),
            Err(e) => {
                warn!(
                    deposit_id = event.deposit_id,
                    error = %e,
                    "voucher pre-check failed; submitting the deposit anyway",
                );
                Ok(false)
            },
        }
    }

    async fn finalize_message_len(&self, witness: &DepositWitness) -> Result<usize, RelayerError> {
        let call = self.finalize_call(witness)?;
        Ok(self.client.encode_call(&call).await?.len())
    }

    async fn submit(
        &self,
        event: &DepositEvent,
        witness: &DepositWitness,
    ) -> Result<SubmitOutcome, RelayerError> {
        check_witness_matches(event, witness)?;
        let outcome = self.submit_witness(witness).await?;
        if matches!(outcome, SubmitOutcome::Pending { .. }) && self.is_finalized(event).await? {
            return Ok(SubmitOutcome::AlreadyFinalized);
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use acki_nacki_interface::{ChildOutcome, ChildTransaction};
    use alloy::primitives::{Address, B256};

    use super::*;
    use crate::{types::DepositEvent, witness::MockWitnessBuilder};

    #[test]
    fn anchor_getter_params_use_decimal_chain_and_ethereum_order_hex_hash() {
        let mut deposit = event(0);
        deposit.source_chain_id = 11_155_111;
        deposit.block_hash = "0x000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
            .parse()
            .unwrap();
        assert_eq!(
            accepted_block_hash_params(deposit.source_chain_id, deposit.block_hash),
            json!({
                "chainId": "11155111",
                "blockHash": "0x000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
            })
        );
    }

    #[tokio::test]
    async fn anchor_getter_requires_a_boolean_and_propagates_read_errors() {
        use acki_nacki_interface::MockAckiNacki;
        let client = Arc::new(MockAckiNacki::new());
        let sub = AnInterfaceSubmitter::new(client.clone(), AnSubmitConfig {
            from: "unused".into(),
            token_bridge: "unused".into(),
            confirm_timeout_secs: 1,
        });
        assert!(sub.is_block_accepted(&event(0)).await.is_err());
        for value in [false, true] {
            client.set_getter_response(json!({"value0": value}));
            assert_eq!(sub.is_block_accepted(&event(0)).await.unwrap(), value);
        }
        for output in [json!({}), json!({"value0": "false"}), json!({"value0": 1})] {
            client.set_getter_response(output);
            assert!(sub.is_block_accepted(&event(0)).await.is_err());
        }
        assert_eq!(client.transaction_count(), 0);
    }

    fn event(id: u64) -> DepositEvent {
        DepositEvent {
            deposit_id: id,
            token: Address::repeat_byte(0x7c),
            sender: Address::repeat_byte(0x11),
            amount: U256::from(42u64),
            an_account: B256::repeat_byte(0x77),
            timestamp: U256::ZERO,
            tx_hash: B256::repeat_byte(0xaa),
            log_index: 0,
            block_number: 1,
            block_hash: B256::repeat_byte(0xcd),
            source_contract: Address::repeat_byte(0x22),
            source_chain_id: 1,
        }
    }

    fn witness(ev: &DepositEvent) -> DepositWitness {
        MockWitnessBuilder::new().witness_for(ev)
    }

    #[tokio::test]
    async fn mock_finalizes_then_replay_is_already_finalized() {
        let sub = MockAnSubmitter::accepting();
        let ev = event(1);
        let b = witness(&ev);

        assert!(!sub.is_finalized(&ev).await.unwrap());
        assert!(matches!(
            sub.submit(&ev, &b).await.unwrap(),
            SubmitOutcome::Finalized { .. }
        ));
        assert!(sub.is_finalized(&ev).await.unwrap());
        assert!(matches!(
            sub.submit(&ev, &b).await.unwrap(),
            SubmitOutcome::AlreadyFinalized
        ));
        assert_eq!(sub.finalized_count(), 1);
    }

    #[tokio::test]
    async fn mock_rejects_when_verifier_says_no() {
        let sub = MockAnSubmitter::with_verifier(Arc::new(|_| false));
        let ev = event(2);
        let b = witness(&ev);
        match sub.submit(&ev, &b).await.unwrap() {
            SubmitOutcome::Rejected {
                reason, ..
            } => assert!(reason.contains("refused the receipt proof")),
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    /// Over the gas credit an external message cannot carry the deposit, but a
    /// wallet can: the refusal says so and is not final. Over a transaction's
    /// limit nothing can carry it. Neither sends anything.
    #[tokio::test]
    async fn a_witness_over_the_gas_credit_is_refused_before_an_external_send_as_needing_a_wallet()
    {
        use acki_nacki_interface::MockAckiNacki;

        let client = Arc::new(MockAckiNacki::new());
        let sub = AnInterfaceSubmitter::new(client.clone(), AnSubmitConfig {
            from: "unused".into(),
            token_bridge: "unused".into(),
            confirm_timeout_secs: 1,
        });
        let over_credit = DepositEvent {
            log_index: 250,
            ..event(4)
        };
        let w = witness(&over_credit);
        assert!(w.needs_wallet());
        assert!(matches!(
            sub.submit(&over_credit, &w).await,
            Err(RelayerError::NeedsWallet(_))
        ));
        let over_limit = DepositEvent {
            log_index: 6_000,
            ..event(4)
        };
        assert!(matches!(
            sub.submit(&over_limit, &witness(&over_limit)).await,
            Err(RelayerError::Unprovable(_))
        ));
        assert_eq!(client.transaction_count(), 0);
    }

    /// A client that encodes a call into a message as long as its
    /// parameters, and remembers what it encoded.
    struct EncodingClient {
        inner: acki_nacki_interface::MockAckiNacki,
        encoded: Mutex<Vec<ContractCallRequest>>,
    }

    #[async_trait]
    impl IAckiNacki for EncodingClient {
        async fn send_transaction(
            &self,
            tx: acki_nacki_interface::AckiNackiTransaction,
        ) -> acki_nacki_interface::Result<TxHash> {
            self.inner.send_transaction(tx).await
        }

        async fn call_contract(
            &self,
            call: ContractCallRequest,
        ) -> acki_nacki_interface::Result<TxHash> {
            self.inner.call_contract(call).await
        }

        async fn get_transaction_status(
            &self,
            tx_hash: &TxHash,
        ) -> acki_nacki_interface::Result<TransactionStatus> {
            self.inner.get_transaction_status(tx_hash).await
        }

        async fn get_transaction_receipt(
            &self,
            tx_hash: &TxHash,
        ) -> acki_nacki_interface::Result<acki_nacki_interface::TransactionReceipt> {
            self.inner.get_transaction_receipt(tx_hash).await
        }

        async fn wait_for_confirmation(
            &self,
            tx_hash: &TxHash,
            timeout_secs: u64,
        ) -> acki_nacki_interface::Result<acki_nacki_interface::TransactionReceipt> {
            self.inner
                .wait_for_confirmation(tx_hash, timeout_secs)
                .await
        }

        async fn get_block_number(&self) -> acki_nacki_interface::Result<u64> {
            self.inner.get_block_number().await
        }

        async fn get_balance(&self, address: &str) -> acki_nacki_interface::Result<u64> {
            self.inner.get_balance(address).await
        }

        async fn run_getter(
            &self,
            address: &str,
            function: &str,
            params: serde_json::Value,
        ) -> acki_nacki_interface::Result<serde_json::Value> {
            self.inner.run_getter(address, function, params).await
        }

        async fn encode_call(
            &self,
            call: &ContractCallRequest,
        ) -> acki_nacki_interface::Result<String> {
            self.encoded.lock().unwrap().push(call.clone());
            Ok("A".repeat(call.params.to_string().len()))
        }
    }

    #[tokio::test]
    async fn expiry_and_unknown_confirmation_leave_the_deposit_pending() {
        for error in [
            AckiNackiError::ExpiredBeforeSend,
            AckiNackiError::TransactionNotFound("confirmation timeout (outcome unknown)".into()),
        ] {
            let reason = error.to_string();
            let client = Arc::new(acki_nacki_interface::MockAckiNacki::new());
            client.fail_next_call(error);
            let dapp = "1a".repeat(32);
            let sub = AnInterfaceSubmitter::new(client, AnSubmitConfig {
                from: format!("{dapp}::{}", "ff".repeat(32)),
                token_bridge: format!("{dapp}::{dapp}"),
                confirm_timeout_secs: 1,
            });
            let outcome = sub.submit_witness(&witness(&event(5))).await.unwrap();
            assert!(
                matches!(outcome, SubmitOutcome::Pending { reason: actual } if actual == reason)
            );
        }
    }

    #[tokio::test]
    async fn the_external_message_is_measured_on_the_finalize_call_a_send_makes_and_not_sent() {
        let client = Arc::new(EncodingClient {
            inner: acki_nacki_interface::MockAckiNacki::new(),
            encoded: Mutex::new(Vec::new()),
        });
        let dapp = "1c".repeat(32);
        let sub = AnInterfaceSubmitter::new(client.clone(), AnSubmitConfig {
            from: format!("{dapp}::{}", "ff".repeat(32)),
            token_bridge: format!("{dapp}::{dapp}"),
            confirm_timeout_secs: 1,
        });
        let w = witness(&event(5));
        let len = sub.finalize_message_len(&w).await.unwrap();
        assert_eq!(len, w.finalize_params().to_string().len());
        let encoded = client.encoded.lock().unwrap().clone();
        assert_eq!(encoded.len(), 1);
        assert_eq!(encoded[0].function, "finalizeDeposit");
        assert_eq!(encoded[0].params, w.finalize_params());
        assert_eq!(encoded[0].to.to_string(), format!("{dapp}::{dapp}"));
        assert_eq!(client.inner.transaction_count(), 0);
    }

    /// The length judged before an external send is that of the message the
    /// live client encodes: a signed `finalizeDeposit` carrying the witness's
    /// arguments. The interface crate cannot build its `tvm-sdk` client in the
    /// root workspace; this crate can.
    #[tokio::test]
    async fn the_live_client_measures_the_finalize_deposit_it_encodes() {
        use acki_nacki_interface::{TvmAckiNacki, TvmClientConfig};
        use tvm_client::abi::{decode_message, ParamsOfDecodeMessage};

        let ctx = voucher::offline_context().unwrap();
        let client = Arc::new(
            TvmAckiNacki::connect(TvmClientConfig {
                graphql_endpoints: vec!["http://127.0.0.1:1/graphql".to_owned()],
                keys: tvm_client::crypto::generate_random_sign_keys(ctx.clone()).unwrap(),
                bridge_abi: crate::an_config::bridge_abi(),
                watch: Default::default(),
            })
            .unwrap(),
        );
        let dapp = "1c".repeat(32);
        let sub = AnInterfaceSubmitter::new(client.clone(), AnSubmitConfig {
            from: format!("{dapp}::{}", "ff".repeat(32)),
            token_bridge: format!("{dapp}::{dapp}"),
            confirm_timeout_secs: 1,
        });
        let w = witness(&DepositEvent {
            log_index: 7,
            ..event(5)
        });
        let len = sub.finalize_message_len(&w).await.unwrap();
        let message = client
            .encode_call(&sub.finalize_call(&w).unwrap())
            .await
            .unwrap();
        assert_eq!(message.len(), len);
        deposit_receipt::check_message_size(len).unwrap();
        let decoded = decode_message(ctx, ParamsOfDecodeMessage {
            abi: crate::an_config::bridge_abi(),
            message,
            allow_partial: false,
            function_name: None,
            data_layout: None,
        })
        .unwrap();
        assert_eq!(decoded.name, "finalizeDeposit");
        let input = decoded.value.unwrap();
        assert_eq!(input["header"], hex::encode(&w.header));
        assert_eq!(
            input["receiptProof"],
            json!(w.receipt_proof.iter().map(hex::encode).collect::<Vec<_>>())
        );
        assert_eq!(input["txIndex"], w.tx_index.to_string());
        assert_eq!(input["logIndex"], "7");
        assert_eq!(
            input["chainId"].as_str().unwrap().parse::<U256>().unwrap(),
            U256::from(w.chain_id)
        );
        assert!(decoded.header.unwrap().expire.is_some());
    }

    const VOUCHER_TX: TxHash = [0x11; 32];
    const CONFIRM_TX: TxHash = [0x22; 32];

    fn child(dst: &str, outcome: Option<(TxHash, i32)>) -> ChildTransaction {
        ChildTransaction {
            message_id: format!("msg-to-{dst}"),
            dst: dst.to_string(),
            outcome: outcome.map(|(tx_hash, code)| ChildOutcome {
                tx_hash,
                exit_code: Some(code),
                aborted: code != 0,
            }),
        }
    }

    /// `finalizeDeposit` confirmed on a mock chain whose voucher deploy ends
    /// with `voucher` and, when that succeeds, whose `confirmDeposit` ends
    /// with `confirm` (`None` = not executed yet).
    const VOUCHER: &str = "0:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const BRIDGE_AT: &str = "0:1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c";
    const RECIPIENT: &str = "0:4343434343434343434343434343434343434343434343434343434343434343";
    const EARLIER_DEPLOY: TxHash = [0x33; 32];
    const EARLIER_CONFIRM: TxHash = [0x44; 32];

    /// The bridge's events, as the index writes their external addresses.
    const FINALIZED: &str = DEPOSIT_FINALIZED_DST;
    const REFUSED: &str = DEPOSIT_REFUSED_DST;

    /// A callback transaction `confirm` that emitted `events`, and sent what
    /// a callback sends with each: the payout to the recipient, or the
    /// voucher's release.
    fn callback_emits(
        client: &acki_nacki_interface::MockAckiNacki,
        confirm: TxHash,
        events: &[&str],
    ) {
        let sent = events
            .iter()
            .map(|e| child(if *e == REFUSED { VOUCHER } else { RECIPIENT }, None))
            .collect();
        client.set_children(confirm, sent);
        client.set_events(confirm, events.iter().map(|e| e.to_string()).collect());
    }

    fn earlier_attempt(client: &acki_nacki_interface::MockAckiNacki, event: &str) {
        client.set_deploy(&VOUCHER[2..], EARLIER_DEPLOY);
        client.set_children(EARLIER_DEPLOY, vec![child(
            BRIDGE_AT,
            Some((EARLIER_CONFIRM, 0)),
        )]);
        callback_emits(client, EARLIER_CONFIRM, &[event]);
    }

    async fn submit_with_chain(voucher: Option<i32>, confirm: Option<i32>) -> SubmitOutcome {
        submit_with(voucher, confirm, &[FINALIZED], None).await
    }

    async fn submit_with(
        voucher: Option<i32>,
        confirm: Option<i32>,
        events: &[&str],
        earlier: Option<&str>,
    ) -> SubmitOutcome {
        use acki_nacki_interface::MockAckiNacki;

        let client = Arc::new(MockAckiNacki::new());
        client.set_children(MockAckiNacki::CALL_TX_HASH, vec![child(
            VOUCHER,
            voucher.map(|c| (VOUCHER_TX, c)),
        )]);
        client.set_children(VOUCHER_TX, vec![child(
            BRIDGE_AT,
            confirm.map(|c| (CONFIRM_TX, c)),
        )]);
        callback_emits(&client, CONFIRM_TX, events);
        if let Some(e) = earlier {
            earlier_attempt(&client, e);
        }
        let dapp = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let cfg = AnSubmitConfig {
            from: format!(
                "{dapp}::ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
            ),
            token_bridge: format!("{dapp}::{dapp}"),
            confirm_timeout_secs: 1,
        };
        let sub = AnInterfaceSubmitter::new(client, cfg);
        let ev = event(3);
        sub.submit(&ev, &witness(&ev)).await.unwrap()
    }

    /// A client that reads child transactions but not their events:
    /// `get_events` keeps the trait's default.
    struct NoEventsClient(acki_nacki_interface::MockAckiNacki);

    #[async_trait]
    impl IAckiNacki for NoEventsClient {
        async fn send_transaction(
            &self,
            tx: acki_nacki_interface::AckiNackiTransaction,
        ) -> acki_nacki_interface::Result<TxHash> {
            self.0.send_transaction(tx).await
        }

        async fn call_contract(
            &self,
            call: ContractCallRequest,
        ) -> acki_nacki_interface::Result<TxHash> {
            self.0.call_contract(call).await
        }

        async fn get_transaction_status(
            &self,
            tx_hash: &TxHash,
        ) -> acki_nacki_interface::Result<TransactionStatus> {
            self.0.get_transaction_status(tx_hash).await
        }

        async fn get_transaction_receipt(
            &self,
            tx_hash: &TxHash,
        ) -> acki_nacki_interface::Result<acki_nacki_interface::TransactionReceipt> {
            self.0.get_transaction_receipt(tx_hash).await
        }

        async fn wait_for_confirmation(
            &self,
            tx_hash: &TxHash,
            timeout_secs: u64,
        ) -> acki_nacki_interface::Result<acki_nacki_interface::TransactionReceipt> {
            self.0.wait_for_confirmation(tx_hash, timeout_secs).await
        }

        async fn get_block_number(&self) -> acki_nacki_interface::Result<u64> {
            self.0.get_block_number().await
        }

        async fn get_balance(&self, address: &str) -> acki_nacki_interface::Result<u64> {
            self.0.get_balance(address).await
        }

        async fn run_getter(
            &self,
            address: &str,
            function: &str,
            params: serde_json::Value,
        ) -> acki_nacki_interface::Result<serde_json::Value> {
            self.0.run_getter(address, function, params).await
        }

        async fn get_internal_children(
            &self,
            tx_hash: &TxHash,
        ) -> acki_nacki_interface::Result<Vec<ChildTransaction>> {
            self.0.get_internal_children(tx_hash).await
        }
    }

    /// A successful callback is judged by the bridge's event in it. A client
    /// that cannot read events judges nothing: the deposit stays pending and
    /// is tried again, never counted as finalized, whether the callback paid
    /// it or released its voucher.
    #[tokio::test]
    async fn a_client_that_cannot_read_events_leaves_a_settled_callback_pending() {
        use acki_nacki_interface::MockAckiNacki;

        for events in [[FINALIZED], [REFUSED]] {
            let mock = MockAckiNacki::new();
            mock.set_children(MockAckiNacki::CALL_TX_HASH, vec![child(
                VOUCHER,
                Some((VOUCHER_TX, 0)),
            )]);
            mock.set_children(VOUCHER_TX, vec![child(BRIDGE_AT, Some((CONFIRM_TX, 0)))]);
            callback_emits(&mock, CONFIRM_TX, &events);
            let dapp = "1c".repeat(32);
            let sub = AnInterfaceSubmitter::new(Arc::new(NoEventsClient(mock)), AnSubmitConfig {
                from: format!("{dapp}::{}", "ff".repeat(32)),
                token_bridge: format!("{dapp}::{dapp}"),
                confirm_timeout_secs: 1,
            });
            match sub.submit_witness(&witness(&event(3))).await.unwrap() {
                SubmitOutcome::Pending {
                    reason,
                } => assert!(reason.contains("events"), "{events:?}: {reason}"),
                other => panic!("{events:?}: expected Pending, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn finalized_only_once_confirm_deposit_succeeds() {
        match submit_with_chain(Some(0), Some(0)).await {
            SubmitOutcome::Finalized {
                tx_hash,
            } => assert!(tx_hash.is_some()),
            other => panic!("expected Finalized, got {other:?}"),
        }
    }

    /// A duplicate `finalizeDeposit` exits 0 itself; only the voucher deploy
    /// it sends fails, with 51.
    #[tokio::test]
    async fn duplicate_is_read_from_the_voucher_deploy() {
        assert!(matches!(
            submit_with(Some(51), None, &[], Some(FINALIZED)).await,
            SubmitOutcome::AlreadyFinalized
        ));
        for earlier in [Some(REFUSED), None] {
            match submit_with(Some(51), None, &[], earlier).await {
                SubmitOutcome::Pending {
                    reason,
                } => assert!(reason.contains("no payout behind it"), "{reason}"),
                other => panic!("expected Pending for {earlier:?}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_confirmation_whose_messages_are_not_visible_is_not_finalized() {
        match submit_with(Some(0), Some(0), &[], None).await {
            SubmitOutcome::Pending {
                reason,
            } => assert!(reason.contains("not both visible"), "{reason}"),
            other => panic!("expected Pending, got {other:?}"),
        }
    }

    /// The 2026-07-02 outage: the bridge exited 0, the voucher constructor hit
    /// a cell underflow and nothing was minted.
    #[tokio::test]
    async fn failed_voucher_deploy_is_rejected_not_finalized() {
        match submit_with_chain(Some(9), None).await {
            SubmitOutcome::Rejected {
                reason, ..
            } => {
                assert!(reason.contains("_depositVoucherCode"), "{reason}");
                assert!(reason.contains("nothing was minted"), "{reason}");
            },
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn failed_confirm_deposit_is_rejected_not_finalized() {
        match submit_with_chain(Some(0), Some(214)).await {
            SubmitOutcome::Rejected {
                reason, ..
            } => {
                assert!(reason.contains("confirmDeposit failed"), "{reason}");
                // Not a state the bridge reaches by itself, and no owner mint is named.
                assert!(reason.contains("misconfigured"), "{reason}");
                assert!(reason.contains("An aborted confirmation"), "{reason}");
                assert!(!reason.contains("needs the bridge owner"), "{reason}");
            },
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    /// The external path reports a failed voucher deploy and a failed
    /// callback as the same kind of rejection, each with its own text, and an
    /// existing voucher whose payout shows as a finalized deposit.
    #[tokio::test]
    async fn the_external_path_keeps_its_outcomes_and_texts() {
        let reason = |outcome: SubmitOutcome| match outcome {
            SubmitOutcome::Rejected {
                reason, ..
            } => reason,
            other => panic!("expected Rejected, got {other:?}"),
        };
        assert_eq!(
            reason(submit_with_chain(Some(9), None).await),
            format!(
                "cell underflow in the voucher constructor — the bridge's _depositVoucherCode \
                 does not match the DepositVoucher constructor it calls; compare \
                 getDepositVoucherCodeHash() with the compiled DepositVoucher and redeploy the \
                 pair (voucher {VOUCHER}, exit_code=Some(9), aborted=true); nothing was minted"
            )
        );
        assert_eq!(
            reason(submit_with_chain(Some(0), Some(214)).await),
            format!(
                "confirmDeposit failed (exit_code=Some(214), aborted=true) after voucher \
                 {VOUCHER} was deployed; nothing was minted and the voucher stays spent. A bridge \
                 in working order pays a confirmation or refuses it, so the bridge or the network \
                 is misconfigured: contracts/an/README.md, \"An aborted confirmation\""
            )
        );
        assert!(matches!(
            submit_with(Some(51), None, &[], Some(FINALIZED)).await,
            SubmitOutcome::AlreadyFinalized
        ));
        assert!(matches!(
            submit_with_chain(Some(0), Some(0)).await,
            SubmitOutcome::Finalized {
                tx_hash: Some(hash),
            } if hash == acki_nacki_interface::MockAckiNacki::CALL_TX_HASH
        ));
    }

    #[tokio::test]
    async fn a_released_voucher_leaves_the_deposit_pending() {
        match submit_with(Some(0), Some(0), &[REFUSED], None).await {
            SubmitOutcome::Pending {
                reason,
            } => assert!(reason.contains("released voucher"), "{reason}"),
            other => panic!("expected Pending, got {other:?}"),
        }
    }

    /// A deposit may name its own voucher's address as its recipient: the
    /// payout then goes where a release goes. The bridge's event in the
    /// callback tells them apart, and the payout is a credit; a callback whose
    /// event is not seen is not judged.
    #[tokio::test]
    async fn a_payout_to_the_vouchers_own_address_is_a_credit_by_the_bridges_event() {
        use acki_nacki_interface::MockAckiNacki;

        for (events, finalized) in [(vec![FINALIZED.to_owned()], true), (vec![], false)] {
            let client = Arc::new(MockAckiNacki::new());
            client.set_children(MockAckiNacki::CALL_TX_HASH, vec![child(
                VOUCHER,
                Some((VOUCHER_TX, 0)),
            )]);
            client.set_children(VOUCHER_TX, vec![child(BRIDGE_AT, Some((CONFIRM_TX, 0)))]);
            client.set_children(CONFIRM_TX, vec![child(VOUCHER, None)]);
            client.set_events(CONFIRM_TX, events);
            let got = verdict(&client).await;
            assert_eq!(
                matches!(got, Some(FinalizeVerdict::Credited { .. })),
                finalized,
                "{got:?}"
            );
            if !finalized {
                assert_eq!(got, None);
            }
        }
    }

    async fn verdict(client: &acki_nacki_interface::MockAckiNacki) -> Option<FinalizeVerdict> {
        finalize_verdict(
            client,
            &acki_nacki_interface::MockAckiNacki::CALL_TX_HASH,
            ChildReads::Strict,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn unexecuted_children_leave_the_deposit_pending() {
        for (voucher, confirm) in [(None, None), (Some(0), None)] {
            match submit_with_chain(voucher, confirm).await {
                SubmitOutcome::Pending {
                    reason,
                } => assert!(reason.contains("not both visible"), "{reason}"),
                other => panic!("expected Pending for {voucher:?}/{confirm:?}, got {other:?}"),
            }
        }
    }

    /// GraphQL `transaction: null` parses as no children. That is lag, not
    /// a missing voucher — keep polling until the confirm timeout.
    #[tokio::test]
    async fn unindexed_root_leaves_the_deposit_pending() {
        use acki_nacki_interface::MockAckiNacki;

        let client = Arc::new(MockAckiNacki::new());
        client.set_children(MockAckiNacki::CALL_TX_HASH, vec![]);
        let dapp = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let cfg = AnSubmitConfig {
            from: format!(
                "{dapp}::ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
            ),
            token_bridge: format!("{dapp}::{dapp}"),
            confirm_timeout_secs: 1,
        };
        let sub = AnInterfaceSubmitter::new(client, cfg);
        let ev = event(3);
        match sub.submit(&ev, &witness(&ev)).await.unwrap() {
            SubmitOutcome::Pending {
                reason,
            } => {
                assert!(reason.contains("not both visible"), "{reason}");
            },
            other => panic!("expected Pending, got {other:?}"),
        }
    }

    /// A refusal as `call_contract` reports it, with its exit code.
    fn aborted(code: i32) -> AckiNackiError {
        AckiNackiError::TransactionFailed {
            message: format!("contract call aborted (exit_code=Some({code}))"),
            exit_code: Some(code),
        }
    }

    /// Only the code the node or the SDK reported counts: one quoted in a
    /// message is not the bridge's answer.
    #[test]
    fn an_exit_code_only_in_the_text_is_not_read() {
        for error in [
            AckiNackiError::TransactionFailed {
                message: "contract call aborted (exit_code=Some(51))".to_owned(),
                exit_code: None,
            },
            AckiNackiError::NetworkError("exit_code=231 local_exit_code=51".to_owned()),
        ] {
            assert!(matches!(
                classify_call_error(&error),
                SubmitOutcome::Rejected { exit_code: None, reason }
                    if reason.starts_with("finalizeDeposit call failed")
            ));
        }
        assert!(matches!(
            classify_call_error(&aborted(224)),
            SubmitOutcome::Rejected {
                exit_code: Some(224),
                ..
            }
        ));
    }

    #[test]
    fn paused_bridge_is_pending_not_rejected() {
        for outcome in [
            classify_call_error(&aborted(231)),
            classify_reverted(Some(231), "Reverted"),
        ] {
            match outcome {
                SubmitOutcome::Pending {
                    reason,
                } => assert!(reason.contains("ERR_PAUSED"), "{reason}"),
                other => panic!("expected Pending, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_nackl_deposit_above_the_lock_waits() {
        assert!(matches!(
            classify_reverted(Some(236), "Reverted"),
            SubmitOutcome::Pending { .. }
        ));
    }

    #[test]
    fn classify_exit_51_as_already_finalized() {
        assert!(matches!(
            classify_call_error(&aborted(51)),
            SubmitOutcome::AlreadyFinalized
        ));
        assert!(matches!(
            classify_reverted(Some(51), "Reverted"),
            SubmitOutcome::AlreadyFinalized
        ));
    }

    #[test]
    fn receipt_proof_reverts_are_rejected_with_a_hint() {
        for (code, name) in [
            (244, "ERR_NOT_DEPOSIT_LOG"),
            (300, "ERR_SHORT"),
            (301, "ERR_RLP"),
            (302, "ERR_NODE_HASH"),
            (303, "ERR_PATH"),
            (304, "ERR_INLINE"),
            (305, "ERR_ABSENT"),
            (307, "ERR_NO_LOG"),
            (308, "ERR_RECEIPT_STATUS"),
        ] {
            for outcome in [
                classify_call_error(&aborted(code)),
                classify_reverted(Some(code), "Reverted"),
            ] {
                match outcome {
                    SubmitOutcome::Rejected {
                        reason, ..
                    } => {
                        assert!(reason.contains(name), "{code}: {reason}");
                        assert!(reason.contains(&format!("exit_code={code}")), "{reason}");
                        let rebuilt = reason.contains("builds a fresh one");
                        assert_eq!(
                            rebuilt,
                            (300..=305).contains(&code) && code != 304,
                            "{reason}"
                        );
                    },
                    other => panic!("expected Rejected for {code}, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn capacity_and_message_retries_do_not_park_a_deposit() {
        for code in [235, 241, 243, 400, 402] {
            for result in [
                classify_reverted(Some(code), "Reverted"),
                classify_call_error(&aborted(code)),
            ] {
                assert!(
                    matches!(result, SubmitOutcome::Pending { .. }),
                    "{code}: {result:?}"
                );
            }
        }
        assert!(matches!(
            classify_reverted(Some(214), "Reverted"),
            SubmitOutcome::Rejected { .. }
        ));
    }

    /// The fail-closed config reverts must name the call that fixes them — an
    /// operator seeing a bare `exit_code=224` after a redeploy has no way to
    /// tell an unconfigured bridge from a rejected deposit.
    #[test]
    fn config_reverts_name_the_setter_that_fixes_them() {
        for (code, err_name, setter) in [
            (222, "ERR_UNSUPPORTED_SRC_CHAIN", "setTrustedL1Bridge"),
            (224, "ERR_UNKNOWN_BLOCK", "setAcceptedBlockHash"),
        ] {
            for outcome in [
                classify_call_error(&aborted(code)),
                classify_reverted(Some(code), "Reverted"),
            ] {
                match outcome {
                    SubmitOutcome::Rejected {
                        reason, ..
                    } => {
                        assert!(reason.contains(err_name), "{code}: {reason}");
                        assert!(reason.contains(setter), "{code}: {reason}");
                        assert!(reason.contains(&code.to_string()), "{code}: {reason}");
                    },
                    other => panic!("expected Rejected for {code}, got {other:?}"),
                }
            }
        }
    }

    /// The deposit used by the current payout voucher address fixture.
    fn payout_deposit() -> DepositEvent {
        DepositEvent {
            deposit_id: 1,
            token: Address::repeat_byte(0x7c),
            source_contract: "0x32b9e87acaa1ad7d61a81f93dd9d525f64ff4f38"
                .parse()
                .unwrap(),
            source_chain_id: 11_155_111,
            ..event(1)
        }
    }

    fn voucher_submitter(
        client: Arc<acki_nacki_interface::MockAckiNacki>,
        with_code: bool,
    ) -> AnInterfaceSubmitter<acki_nacki_interface::MockAckiNacki> {
        let dapp = "1c".repeat(32);
        client.set_getter(
            &format!("{dapp}::{dapp}"),
            "getVersion",
            json!({}),
            json!({"value0": voucher::BRIDGE_STORAGE_VERSION, "value1": "eccBridge"}),
        );
        let sub = AnInterfaceSubmitter::new(client, AnSubmitConfig {
            from: format!("{dapp}::{}", "ff".repeat(32)),
            token_bridge: format!("{dapp}::{dapp}"),
            confirm_timeout_secs: 1,
        });
        if with_code {
            sub.with_voucher_code(
                include_str!("../tests/fixtures/deposit_voucher_payout_code.b64").trim(),
            )
        } else {
            sub.with_voucher_check(Abi::Json("{}".to_string())).unwrap()
        }
    }

    #[tokio::test]
    async fn voucher_storage_version_refusal_is_not_a_submit_fallback() {
        use acki_nacki_interface::MockAckiNacki;
        for answer in [json!({"value0":"1.23.0"}), serde_json::Value::Null] {
            let client = Arc::new(MockAckiNacki::new());
            let sub = voucher_submitter(client.clone(), false);
            client.set_getter(&sub.config.token_bridge, "getVersion", json!({}), answer);
            assert!(
                sub.is_finalized(&event(1)).await.is_err(),
                "unknown storage version must not become permission to submit"
            );
        }
    }

    #[tokio::test]
    async fn voucher_storage_version_refuses_old_bridge_before_decoding() {
        use acki_nacki_interface::MockAckiNacki;
        let client = Arc::new(MockAckiNacki::new());
        let sub = voucher_submitter(client.clone(), false);
        client.set_getter(
            &sub.config.token_bridge,
            "getVersion",
            json!({}),
            json!({"value0": "1.23.0"}),
        );
        let error = sub
            .voucher_code(sub.voucher_check.as_ref().unwrap())
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("requires eccBridge 1.24.0 storage"));
    }

    #[tokio::test]
    async fn incompatible_storage_never_falls_back_to_an_external_send() {
        let client = Arc::new(acki_nacki_interface::MockAckiNacki::new());
        // The cached code must not bypass a later layout check.
        let sub = voucher_submitter(client.clone(), true);
        client.set_getter(
            &sub.config.token_bridge,
            "getVersion",
            json!({}),
            json!({"value0": "1.23.0", "value1": "eccBridge"}),
        );
        let ev = shellnet_deposit();
        assert!(matches!(
            sub.is_finalized(&ev).await,
            Err(RelayerError::BridgeStorageVersion(_))
        ));
        assert!(matches!(
            sub.submit_witness(&witness(&ev)).await,
            Err(RelayerError::BridgeStorageVersion(_))
        ));
        assert_eq!(client.transaction_count(), 0);
    }

    #[tokio::test]
    async fn a_pending_submit_whose_voucher_was_paid_reads_as_already_finalized() {
        use acki_nacki_interface::{AccountInfo, MockAckiNacki};

        let voucher = "4b29cd10d70e244399a50da9e4e64a9c1c30a96fdc45c122d689d01c4677e642";
        let ev = payout_deposit();
        let client = Arc::new(MockAckiNacki::new());
        client.set_children(MockAckiNacki::CALL_TX_HASH, vec![]);
        let sub = voucher_submitter(client.clone(), true);
        assert!(matches!(
            sub.submit(&ev, &witness(&ev)).await.unwrap(),
            SubmitOutcome::Pending { .. }
        ));
        client.set_account(voucher, AccountInfo {
            active: true,
            code_hash: None,
            data: None,
        });
        let deploy: TxHash = [0x55; 32];
        let confirm: TxHash = [0x66; 32];
        client.set_deploy(voucher, deploy);
        client.set_children(deploy, vec![child(BRIDGE_AT, Some((confirm, 0)))]);
        callback_emits(&client, confirm, &[FINALIZED]);
        assert!(matches!(
            sub.submit(&ev, &witness(&ev)).await.unwrap(),
            SubmitOutcome::AlreadyFinalized
        ));
    }

    // Emitted by Solidity with the current seven-field event signature.
    const PAYOUT_DEPOSIT_FINALIZED: &str = "te6ccgEBAwEA3gAByC3sRdYAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABIwAAAAAAAAAAAAAAAK9BO8S/61W13THdSNetdexHohreAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAaAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAZu7gAAAAAAAAAAAAAAAAAAA+hHXa3iL8jI4MkSObOJ5FESxJE/eClWuG0DV9resg4JcwIAQ4ACIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIjA=";

    #[test]
    fn payout_event_fixture_decodes_all_seven_fields() {
        let decoded = decode_message_body(
            voucher::offline_context().unwrap(),
            ParamsOfDecodeMessageBody {
                abi: crate::an_config::bridge_abi(),
                body: PAYOUT_DEPOSIT_FINALIZED.to_owned(),
                is_internal: false,
                allow_partial: false,
                function_name: None,
                data_layout: None,
            },
        )
        .unwrap();
        assert_eq!(decoded.name, "DepositFinalized");
        let fields = decoded.value.unwrap();
        assert_eq!(fields.as_object().unwrap().len(), 7);
        assert_eq!(event_u256(&fields["depositId"]), Some(U256::from(0x123u64)));
        assert_eq!(
            event_u256(&fields["contractAddr"]),
            Some(U256::from_str_radix("af413bc4bfeb55b5dd31dd48d7ad75ec47a21ade", 16).unwrap())
        );
        assert_eq!(event_u256(&fields["dappId"]), Some(U256::ZERO));
        assert_eq!(event_u256(&fields["chainId"]), Some(U256::from(0x66eeeu64)));
        assert_eq!(event_u256(&fields["amount"]), Some(U256::from(1000u64)));
        assert_eq!(
            event_u256(&fields["anAccount"]),
            Some(
                U256::from_str_radix(
                    "475dade22fc8c8e0c91239b389e45112c4913f782956b86d0357dadeb20e0973",
                    16
                )
                .unwrap()
            )
        );
        assert_eq!(
            fields["voucher"],
            serde_json::json!(format!("0:{}", "11".repeat(32)))
        );
    }

    #[tokio::test]
    async fn a_voucher_whose_payout_left_the_index_is_finalized_by_the_bridge_event() {
        use acki_nacki_interface::{AccountInfo, MockAckiNacki};

        let finalized = DepositEvent {
            deposit_id: 0x123,
            source_contract: "0xaf413bc4bfeb55b5dd31dd48d7ad75ec47a21ade"
                .parse()
                .unwrap(),
            source_chain_id: 0x66eee,
            an_account: "0x475dade22fc8c8e0c91239b389e45112c4913f782956b86d0357dadeb20e0973"
                .parse()
                .unwrap(),
            ..event(0x123)
        };
        let other = DepositEvent {
            deposit_id: 0x124,
            ..finalized.clone()
        };
        let from_the_witness = DepositEvent {
            an_account: B256::ZERO,
            ..finalized.clone()
        };
        let client = Arc::new(MockAckiNacki::new());
        let sub = voucher_submitter(client.clone(), true);
        for ev in [&finalized, &other] {
            let check = sub.voucher_check.as_ref().unwrap();
            let code = sub.voucher_code(check).await.unwrap();
            let id = DepositIdentity {
                deposit_id: U256::from(ev.deposit_id),
                contract_addr: U256::from_be_slice(ev.source_contract.as_slice()),
                chain_id: U256::from(ev.source_chain_id),
            };
            let voucher = voucher::voucher_account_id(&check.ctx, &code, &id).unwrap();
            client.set_account(&voucher.to_string(), AccountInfo {
                active: true,
                code_hash: None,
                data: None,
            });
        }
        assert!(
            !sub.is_finalized(&finalized).await.unwrap(),
            "no payout and no event"
        );
        client.push_ext_out(
            &"1c".repeat(32),
            DEPOSIT_FINALIZED_DST,
            PAYOUT_DEPOSIT_FINALIZED,
        );
        assert!(
            sub.is_finalized(&finalized).await.unwrap(),
            "its DepositFinalized"
        );
        assert!(
            !sub.is_finalized(&other).await.unwrap(),
            "another deposit's event"
        );
        assert!(
            sub.is_finalized(&from_the_witness).await.unwrap(),
            "finalize-one, which has no recipient from the log"
        );
    }

    #[tokio::test]
    async fn voucher_precheck_reads_the_voucher_account() {
        use acki_nacki_interface::{AccountInfo, MockAckiNacki};

        let voucher = "4b29cd10d70e244399a50da9e4e64a9c1c30a96fdc45c122d689d01c4677e642";
        let ev = payout_deposit();
        let client = Arc::new(MockAckiNacki::new());
        let sub = voucher_submitter(client.clone(), true);
        assert!(!sub.is_finalized(&ev).await.unwrap(), "no voucher yet");

        let info = |active| AccountInfo {
            active,
            code_hash: None,
            data: None,
        };
        client.set_account(voucher, info(false));
        assert!(
            !sub.is_finalized(&ev).await.unwrap(),
            "a failed deploy leaves no active voucher"
        );
        client.set_account(voucher, info(true));
        assert!(
            !sub.is_finalized(&ev).await.unwrap(),
            "an active voucher with no payout seen is not finalized"
        );
        let deploy: TxHash = [0x55; 32];
        let confirm: TxHash = [0x66; 32];
        client.set_deploy(voucher, deploy);
        client.set_children(deploy, vec![child(BRIDGE_AT, Some((confirm, 0)))]);
        client.set_children(confirm, vec![child(&format!("0:{voucher}"), None)]);
        client.set_events(confirm, vec![REFUSED.to_owned()]);
        assert!(
            !sub.is_finalized(&ev).await.unwrap(),
            "a voucher the bridge released is not finalized"
        );
        // Paid to the voucher's own address: the event, not the message's
        // destination, says it was paid.
        client.set_events(confirm, vec![FINALIZED.to_owned()]);
        assert!(sub.is_finalized(&ev).await.unwrap());
        client.set_children(confirm, vec![child(RECIPIENT, None)]);
        assert!(sub.is_finalized(&ev).await.unwrap());
        let other = DepositEvent {
            source_chain_id: 1,
            ..payout_deposit()
        };
        assert!(
            !sub.is_finalized(&other).await.unwrap(),
            "same depositId on another chain is a different deposit"
        );
    }

    /// A pre-check that cannot run must not block the deposit.
    #[tokio::test]
    async fn voucher_precheck_failure_falls_back_to_proving() {
        let client = Arc::new(acki_nacki_interface::MockAckiNacki::new());
        let sub = voucher_submitter(client, false);
        assert!(!sub.is_finalized(&payout_deposit()).await.unwrap());
    }
}
