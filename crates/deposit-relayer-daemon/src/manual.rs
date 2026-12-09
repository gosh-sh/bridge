//! The two manual commands. `prove-one` writes a deposit's `finalizeDeposit`
//! arguments to a portable file; `finalize-one` sends that file.
//!
//! `finalizeDeposit` needs no permission, so anyone can finalize anyone's
//! deposit with these: from an external message, or from their own wallet
//! when the bridge's check of the receipt takes more gas than an external
//! message may spend. The file is the only input of `finalize-one` and
//! nothing in it is trusted. The witness is checked first, before anything is
//! read from Acki Nacki; the deposit's voucher is looked at before anything is
//! sent; and the command reports a credit only for a voucher callback found
//! and successful.

use std::{
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::Duration,
};

use acki_nacki_interface::{types::TxHash, IAckiNacki};
use alloy::primitives::{B256, U256};
use async_trait::async_trait;
use deposit_receipt::{check_message_size, GasPath, WitnessIdentity, AN_GAS_CREDIT};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::{
    dirs::prepare_dir,
    error::RelayerError,
    relayer::NOT_SENT_NO_PAYOUT,
    submitter::{
        classify_exit, settle_timeout, AnInterfaceSubmitter, AnSubmitter, SubmitOutcome,
        SETTLE_POLL,
    },
    supported_chains::supported_deposit_chain_name,
    types::DepositEvent,
    voucher::DepositIdentity,
    wallet::{
        flow, AttemptFate, Prepared, SignedSend, VoucherOutcome, WalletIo, WalletRead,
        PAST_EXPIRY_SECS,
    },
    witness::{DepositWitness, WitnessBuilder},
};

/// What `prove-one` writes into its `--out-dir` and `finalize-one` reads from
/// its `--bundle-dir`: the serialised [`DepositWitness`].
pub const WITNESS_FILE_NAME: &str = "witness.json";

/// Said of a deposit no message can carry when its voucher could not be read:
/// [`NOT_SENT_NO_PAYOUT`] without the claim that the voucher is unspent.
const NOT_SENT_VOUCHER_UNREAD: &str = "nothing was sent, and its voucher could not be read: do \
                                       not pay it out by hand, since a later delivery would \
                                       credit it a second time";

/// Said after every end of `finalize-one` that a later run may change.
const RUN_AGAIN: &str = "it reads the deposit's voucher before it sends anything";

/// Said where a later run may end otherwise: the text it follows may be one
/// the daemon also prints, and the daemon retries.
const NO_RETRY: &str = "finalize-one does not retry by itself; run it again later";

// ─────────────────────────────────────────────────────────────────────
// prove-one
// ─────────────────────────────────────────────────────────────────────

/// What `prove-one` wrote.
#[derive(Clone, Debug)]
pub struct ProvedWitness {
    /// The file written: [`WITNESS_FILE_NAME`] in the output directory.
    pub path: PathBuf,
    pub witness: DepositWitness,
}

impl ProvedWitness {
    /// For a deposit an external message cannot carry, what sending it
    /// takes; `None` for one an external message carries.
    pub fn wallet_hint(&self) -> Option<String> {
        let w = &self.witness;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        w.needs_wallet().then(|| {
            format!(
                "the deposit needs a send from a wallet: its receipt check takes up to {} gas, \
                 over the {AN_GAS_CREDIT} an external message may spend. Send this file with \
                 finalize-one --bundle-dir {} --an-graphql-url <endpoint> --an-token-bridge \
                 <dapp_id::account_id> --an-wallet <dapp_id::account_id> --an-wallet-keys \
                 <keys.json>, which needs no --an-keys-path or --an-sender: the wallet attaches \
                 {} nano-shell to pay for the check and pays the fees on top. Whether the \
                 wallet's message fits one request to a node is checked by whoever sends it",
                w.estimated_gas(),
                dir.display(),
                w.wallet_value(),
            )
        })
    }
}

/// `prove-one`: the witness of `event`, written to `out_dir` as
/// [`WITNESS_FILE_NAME`]. It is judged by gas alone, and refused only when
/// the bridge could not check it within a transaction's gas. A deposit an
/// external message cannot carry is written too: whether a message that
/// carries it fits one request is for whoever builds that message, which this
/// command does not.
pub async fn prove_one(
    builder: &dyn WitnessBuilder,
    event: &DepositEvent,
    out_dir: &Path,
) -> Result<ProvedWitness, RelayerError> {
    let witness = builder.build(event).await?;
    witness
        .check_wallet()
        .map_err(|reason| RelayerError::Unprovable(format!("{reason}; no witness was written")))?;
    prepare_dir("out", out_dir)?;
    let path = out_dir.join(WITNESS_FILE_NAME);
    let json = serde_json::to_vec_pretty(&witness)
        .map_err(|e| RelayerError::other(format!("encode the witness: {e}")))?;
    std::fs::write(&path, json)
        .map_err(|e| RelayerError::other(format!("write {}: {e}", path.display())))?;
    Ok(ProvedWitness {
        path,
        witness,
    })
}

/// The witness `prove-one` wrote into `dir`, read as it is: nothing in it is
/// checked yet.
pub fn read_witness(dir: &Path) -> Result<DepositWitness, RelayerError> {
    let path = dir.join(WITNESS_FILE_NAME);
    let raw = std::fs::read(&path)
        .map_err(|e| RelayerError::other(format!("read {}: {e}", path.display())))?;
    serde_json::from_slice(&raw)
        .map_err(|e| RelayerError::other(format!("parse {}: {e}", path.display())))
}

// ─────────────────────────────────────────────────────────────────────
// finalize-one
// ─────────────────────────────────────────────────────────────────────

/// The deposit `witness` proves, once it is checked as the bridge will check
/// it, all but the anchor. A witness that fails is an error that says nothing
/// was read or sent.
pub fn witness_identity(witness: &DepositWitness) -> Result<WitnessIdentity, RelayerError> {
    witness.verify().map_err(|reason| {
        RelayerError::other(format!(
            "the witness does not prove a deposit: {reason}. Nothing was read from Acki Nacki and \
             nothing was sent; make the witness again with prove-one"
        ))
    })
}

/// What `finalize-one` reads of the bridge and measures, sending nothing:
/// what both of its paths need.
#[async_trait]
pub trait BridgeChecks: Send + Sync {
    /// The length, in base64 characters, of the external `finalizeDeposit`
    /// message for `witness`, encoded as a send encodes it. Nothing is sent.
    async fn encoded_len(&self, witness: &DepositWitness) -> Result<usize, RelayerError>;

    /// The bridge's `isAcceptedBlockHash(chainId, blockHash)`. A read that
    /// fails is an `Err`, never `false`.
    async fn is_block_accepted(
        &self,
        chain_id: u64,
        block_hash: B256,
    ) -> Result<bool, RelayerError>;
}

/// `finalize-one`'s external message: the checks, and the send as the
/// daemon's external path makes it.
#[async_trait]
pub trait ExternalFinalize: BridgeChecks {
    /// Sends `finalizeDeposit` with `witness` as an external message and
    /// follows it to the voucher's callback.
    async fn submit(&self, witness: &DepositWitness) -> Result<SubmitOutcome, RelayerError>;
}

#[async_trait]
impl<C: IAckiNacki> BridgeChecks for AnInterfaceSubmitter<C> {
    async fn encoded_len(&self, witness: &DepositWitness) -> Result<usize, RelayerError> {
        AnSubmitter::finalize_message_len(self, witness).await
    }

    async fn is_block_accepted(
        &self,
        chain_id: u64,
        block_hash: B256,
    ) -> Result<bool, RelayerError> {
        self.is_accepted_block_hash(chain_id, block_hash).await
    }
}

#[async_trait]
impl<C: IAckiNacki> ExternalFinalize for AnInterfaceSubmitter<C> {
    async fn submit(&self, witness: &DepositWitness) -> Result<SubmitOutcome, RelayerError> {
        self.submit_witness(witness).await
    }
}

/// How `finalize-one` reaches the bridge other than from the wallet.
#[derive(Clone, Copy)]
pub enum External<'a> {
    /// With a signer of the command's own (`--an-keys-path`): an external
    /// message can be sent.
    Sender(&'a dyn ExternalFinalize),
    /// Without one: the bridge is read and the external message measured, and
    /// there is nothing to send it with.
    ChecksOnly(&'a dyn BridgeChecks),
}

impl<'a> External<'a> {
    fn checks(self) -> &'a dyn BridgeChecks {
        match self {
            Self::Sender(sender) => sender,
            Self::ChecksOnly(checks) => checks,
        }
    }
}

/// How `finalize-one` ended well. Every other end is an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinalizeOneOutcome {
    /// This run's message was followed to the voucher's callback, which
    /// succeeded. `tx`: the bridge transaction that took the message, when
    /// it was reported.
    Credited { tx: Option<[u8; 32]> },
    /// The deposit's voucher exists, its callback was found and succeeded,
    /// and the bridge accepts the witness's block.
    AlreadyCredited,
}

impl FinalizeOneOutcome {
    /// What the command prints for this outcome of the deposit `found`.
    pub fn report(&self, found: &WitnessIdentity) -> String {
        let deposit = deposit_name(found);
        match self {
            Self::Credited {
                tx: Some(tx),
            } => format!(
                "{deposit} is credited: finalizeDeposit ran in bridge transaction {}, and the \
                 voucher's callback succeeded",
                hex::encode(tx)
            ),
            Self::Credited {
                tx: None,
            } => format!(
                "{deposit} is credited: finalizeDeposit ran (its transaction was not reported), \
                 and the voucher's callback succeeded"
            ),
            Self::AlreadyCredited => format!(
                "{deposit} is credited: its voucher exists, the voucher's callback succeeded, and \
                 the bridge accepts the witness's block"
            ),
        }
    }
}

/// `depositId … of EVM bridge … on chain …`, as the texts name a deposit.
fn deposit_name(found: &WitnessIdentity) -> String {
    let chain = match supported_deposit_chain_name(found.chain_id) {
        Some(name) => format!("{} ({name})", found.chain_id),
        None => found.chain_id.to_string(),
    };
    format!(
        "depositId {} of EVM bridge {} on chain {chain}",
        found.deposit_id, found.emitter
    )
}

/// `finalize-one`: sends the deposit `witness` proves, from an external
/// message or, when an external message cannot carry it, from `wallet`.
///
/// `read` is required: the check of the voucher and the outcome by it are
/// needed on both paths. `wallet` only when `--an-wallet` and
/// `--an-wallet-keys` are given; `None` for the external path. `external`
/// sends only when the command has a signer of its own. `now`: the clock, in
/// unix seconds. `confirm_timeout_secs`: how long the outcome of a send from
/// the wallet is looked for once the wallet's transaction shows, as
/// [`AnSubmitConfig::confirm_timeout_secs`] is for the external path's send.
/// Nothing here keeps state: there is no attempt record and no cap.
///
/// In this order:
///
/// 1. The witness is verified ([`witness_identity`]); a witness that fails ends
///    the command before anything is read.
/// 2. The deposit's voucher. One that exists decides, and nothing is sent: a
///    credit only for a callback found and successful on a block the bridge
///    accepts, the owner's text for a failed callback, otherwise a credit not
///    confirmed. A voucher that cannot be read ends the command, except on the
///    external path, where the bridge refuses a repeat for free.
/// 3. The gas of the bridge's check: over a transaction's gas is refused; an
///    external message is measured, then sent; a deposit only a wallet can send
///    has its external message measured first (the wallet's is longer still),
///    and is sent from `wallet` after the daemon's checks ([`flow::prepare`]),
///    without a cap. A message too long by its header and proof alone is
///    refused before anything is encoded.
///
/// After a send, an existing voucher (exit 51) is judged as in step 2, and a
/// credit by the external send is confirmed by the voucher's strict reads.
///
/// [`AnSubmitConfig::confirm_timeout_secs`]: crate::submitter::AnSubmitConfig::confirm_timeout_secs
pub async fn finalize_one(
    witness: &DepositWitness,
    read: &dyn WalletRead,
    wallet: Option<&dyn WalletIo>,
    external: External<'_>,
    now: fn() -> u64,
    confirm_timeout_secs: u64,
) -> Result<FinalizeOneOutcome, RelayerError> {
    let deposit = Deposit::of(witness)?;
    let checks = external.checks();
    let path = witness.gas_path();
    let voucher_read = match flow::voucher_outcome(read, &deposit.id).await {
        Ok(VoucherOutcome::Absent) => true,
        Ok(outcome) => return deposit.by_voucher(outcome, Sent::Nothing, checks).await,
        Err(e) if path == GasPath::External => {
            warn!(
                deposit = %deposit.name(),
                error = %e,
                "the deposit's voucher could not be read; that does not hold back an external \
                 message: the bridge refuses a repeat for free, and what a send meets is judged \
                 by the voucher",
            );
            false
        },
        Err(e) => {
            return Err(RelayerError::other(format!(
                "{}: its voucher could not be read: {e}. Nothing was sent. Run finalize-one again \
                 once Acki Nacki answers",
                deposit.name()
            )))
        },
    };
    match path {
        GasPath::TooMuch => {
            let reason = witness.check_wallet().err().unwrap_or_else(|| {
                "its receipt check takes more gas than a transaction may spend".to_owned()
            });
            Err(RelayerError::Unprovable(format!(
                "{reason}; {NOT_SENT_NO_PAYOUT}"
            )))
        },
        GasPath::External => {
            if let Some(io) = wallet {
                info!(
                    wallet = %io.wallet(),
                    "an external message carries this deposit; nothing is sent from the wallet",
                );
            }
            deposit.measure(checks, voucher_read).await?;
            let External::Sender(sender) = external else {
                return Err(RelayerError::other(format!(
                    "{}: an external message carries this deposit, and finalize-one was given no \
                     signer for one. Run it again with --an-keys-path <keys.json> --an-sender \
                     <dapp_id::account_id>: any key pair signs it, since the bridge takes the \
                     message from anyone and pays for its check. Nothing was sent",
                    deposit.name()
                )));
            };
            deposit.send_external(read, sender).await
        },
        GasPath::Wallet => {
            // The wallet's message carries the external one's arguments and
            // more: one whose external message does not fit a request cannot
            // be sent at all. Settled before anything is run or signed.
            deposit.measure(checks, voucher_read).await?;
            let Some(io) = wallet else {
                let reason = witness.check_gas().err().unwrap_or_default();
                return Err(RelayerError::NeedsWallet(format!(
                    "{reason}. Run finalize-one again with --an-wallet <dapp_id::account_id> \
                     --an-wallet-keys <keys.json>: the wallet attaches {} nano-shell to pay for \
                     the check and pays the fees on top. Nothing was sent",
                    witness.wallet_value()
                )));
            };
            deposit
                .send_from_wallet(io, checks, now, settle_timeout(confirm_timeout_secs))
                .await
        },
    }
}

/// Whether the run had sent anything when it met the voucher.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sent {
    Nothing,
    Message,
}

/// The deposit a verified witness proves: what the texts name and what its
/// voucher's address is derived from.
struct Deposit<'a> {
    witness: &'a DepositWitness,
    found: WitnessIdentity,
    id: DepositIdentity,
}

impl<'a> Deposit<'a> {
    fn of(witness: &'a DepositWitness) -> Result<Self, RelayerError> {
        let found = witness_identity(witness)?;
        let id = DepositIdentity {
            deposit_id: found.deposit_id,
            contract_addr: U256::from_be_slice(found.emitter.as_slice()),
            chain_id: U256::from(found.chain_id),
        };
        Ok(Self {
            witness,
            found,
            id,
        })
    }

    fn name(&self) -> String {
        deposit_name(&self.found)
    }

    /// Refuses a deposit whose external message is longer than a node takes:
    /// no message can carry it. Its header and proof alone decide first,
    /// before anything is encoded; then the encoded message. `voucher_read`:
    /// the voucher was read and found absent before.
    async fn measure(
        &self,
        checks: &dyn BridgeChecks,
        voucher_read: bool,
    ) -> Result<(), RelayerError> {
        let too_long = |reason: String| {
            let no_payout = if voucher_read {
                NOT_SENT_NO_PAYOUT
            } else {
                NOT_SENT_VOUCHER_UNREAD
            };
            RelayerError::Unprovable(format!("{reason}; {no_payout}"))
        };
        self.witness.check_payload_size().map_err(too_long)?;
        let len = checks.encoded_len(self.witness).await.map_err(|e| {
            RelayerError::other(format!(
                "the external finalizeDeposit message could not be encoded: {e}. Nothing was sent"
            ))
        })?;
        check_message_size(len).map_err(too_long)
    }

    /// What an existing voucher means: a credit only for a callback found and
    /// successful, on a block the bridge accepts. A failed callback is the
    /// owner's text, built from the callback; a callback not found is a credit
    /// not confirmed.
    async fn by_voucher(
        &self,
        outcome: VoucherOutcome,
        sent: Sent,
        checks: &dyn BridgeChecks,
    ) -> Result<FinalizeOneOutcome, RelayerError> {
        let deposit = self.name();
        let sent = match sent {
            Sent::Nothing => "Nothing was sent",
            Sent::Message => "This run sent its message",
        };
        match outcome {
            VoucherOutcome::Credited => {},
            VoucherOutcome::CallbackFailed(details) => {
                return Err(RelayerError::NeedsOwner(flow::recovery_message(&details)))
            },
            VoucherOutcome::Unconfirmed => {
                return Err(RelayerError::other(format!(
                    "{deposit}: its voucher exists, but the voucher's callback is not found yet, \
                     so the credit is not confirmed. {sent}; a new finalizeDeposit cannot mint \
                     for this deposit. Run finalize-one again in a few minutes: {RUN_AGAIN}"
                )))
            },
            VoucherOutcome::Absent => {
                return Err(RelayerError::other(format!(
                    "{deposit}: one read of its voucher found it and another did not, so the \
                     credit is not confirmed. {sent}. Run finalize-one again later: {RUN_AGAIN}"
                )))
            },
            VoucherOutcome::Released => {
                return Err(RelayerError::other(format!(
                    "{deposit}: the bridge could not pay it (an unregistered token, 241, or less \
                     NACKL locked for its chain than the deposit, 236) and released its voucher. \
                     Nothing was credited, and there is nothing for the bridge owner to pay by \
                     hand. {sent}. Once the voucher is gone and the bridge can pay the deposit, \
                     run finalize-one again: {RUN_AGAIN}"
                )))
            },
        }
        let (chain_id, block_hash) = (self.witness.chain_id, self.witness.block_hash);
        match checks.is_block_accepted(chain_id, block_hash).await {
            Ok(true) => Ok(FinalizeOneOutcome::AlreadyCredited),
            Ok(false) => Err(RelayerError::other(format!(
                "{deposit}: its voucher exists and the voucher's callback succeeded, but the \
                 bridge does not accept the witness's block {block_hash} of chain {chain_id}, so \
                 this file does not show that the credited deposit is the one it holds. {sent}. \
                 The bridge may no longer accept the block of an old deposit: then a witness made \
                 again ends here as well, this command cannot confirm the credit from a file, and \
                 the voucher's callback, which succeeded, is what shows it. For a recent deposit, \
                 make the witness again with prove-one from the deposit's transaction"
            ))),
            Err(e) => Err(RelayerError::other(format!(
                "{deposit}: its voucher exists and the voucher's callback succeeded, but whether \
                 the bridge accepts the witness's block {block_hash} of chain {chain_id} could \
                 not be read: {e}. The credit is not confirmed for this file. {sent}. Run \
                 finalize-one again later: {RUN_AGAIN}"
            ))),
        }
    }

    /// The external message, sent once. Its settling is a credit only once the
    /// voucher's strict reads confirm it. Exit 51 is never a credit by
    /// itself: another sender may have deployed the voucher between the
    /// check and the run, and the check may not have read at all.
    async fn send_external(
        &self,
        read: &dyn WalletRead,
        sender: &dyn ExternalFinalize,
    ) -> Result<FinalizeOneOutcome, RelayerError> {
        let deposit = self.name();
        let outcome = sender.submit(self.witness).await.map_err(|e| {
            RelayerError::other(format!(
                "{deposit}: sending finalizeDeposit failed, or what it led to is not known: {e}. \
                 The credit is not confirmed. Run finalize-one again later: {RUN_AGAIN}"
            ))
        })?;
        match outcome {
            SubmitOutcome::Finalized {
                tx_hash,
            } => {
                // The external path's settling reads leniently: a missing abort
                // flag as "not aborted", a missing exit code as success. The
                // credit is confirmed by the voucher's strict reads.
                let why = match flow::voucher_outcome(read, &self.id).await {
                    Ok(VoucherOutcome::Credited) => {
                        return Ok(FinalizeOneOutcome::Credited {
                            tx: tx_hash,
                        })
                    },
                    Ok(VoucherOutcome::Absent) => "the voucher reads as absent".to_owned(),
                    Ok(VoucherOutcome::Unconfirmed) => {
                        "the voucher's callback is not found yet".to_owned()
                    },
                    Ok(VoucherOutcome::CallbackFailed(_)) => {
                        "the voucher's callback reads as failed".to_owned()
                    },
                    Ok(VoucherOutcome::Released) => {
                        "the voucher's callback reads as having released it".to_owned()
                    },
                    Err(e) => format!("the voucher could not be read: {e}"),
                };
                Err(RelayerError::other(format!(
                    "{deposit}: the message this run sent was followed to a successful callback, \
                     but the deposit's voucher does not confirm it: {why}. The credit is not \
                     confirmed. Run finalize-one again later: {RUN_AGAIN}"
                )))
            },
            SubmitOutcome::AlreadyFinalized => match flow::voucher_outcome(read, &self.id).await {
                Ok(VoucherOutcome::Absent) => Err(RelayerError::other(format!(
                    "{deposit}: the message this run sent met an existing voucher (exit 51), but \
                     the voucher reads as absent, so the credit is not confirmed. Run \
                     finalize-one again later: {RUN_AGAIN}"
                ))),
                Ok(outcome) => self.by_voucher(outcome, Sent::Message, sender).await,
                Err(e) => Err(RelayerError::other(format!(
                    "{deposit}: the message this run sent met an existing voucher (exit 51), and \
                     the voucher could not be read: {e}. The credit is not confirmed. Run \
                     finalize-one again later: {RUN_AGAIN}"
                ))),
            },
            SubmitOutcome::Rejected {
                reason,
            } => match flow::voucher_outcome(read, &self.id).await {
                // A refusal carries no payout. When the deposit's voucher
                // shows its callback failed, the owner needs what that
                // callback carried, whoever's message deployed the voucher.
                Ok(VoucherOutcome::CallbackFailed(details)) => {
                    warn!(
                        deposit = %deposit,
                        reason = %reason,
                        "finalizeDeposit was refused, and the deposit's voucher shows its \
                         callback failed: the text for the bridge owner takes the refusal's place",
                    );
                    Err(RelayerError::NeedsOwner(flow::recovery_message(&details)))
                },
                Ok(_) => Err(RelayerError::AnRejected(reason)),
                Err(e) => Err(RelayerError::AnRejected(format!(
                    "{reason}. The deposit's voucher could not be read after the refusal ({e}): a \
                     next run of finalize-one reads it first and, if its callback failed, prints \
                     what the bridge owner needs"
                ))),
            },
            SubmitOutcome::Pending {
                reason,
            } => Err(RelayerError::other(format!(
                "{deposit}: the credit is not confirmed: {reason}. {NO_RETRY}: {RUN_AGAIN}"
            ))),
        }
    }

    /// What the wallet's transaction `wallet_tx` led to. While that is in
    /// doubt it is looked at again every [`SETTLE_POLL`] until `settle` is
    /// over, as the external path waits for the outcome of its own send; then
    /// the last answer stands. Neither a read nor the pause before the next
    /// runs past `settle`: a read cut short changes nothing. A read that fails
    /// ends the looking.
    async fn follow_wallet_tx(
        &self,
        read: &dyn WalletRead,
        wallet_tx: &TxHash,
        settle: Duration,
    ) -> Result<AttemptFate, RelayerError> {
        let deadline = Instant::now() + settle;
        let mut last = None;
        loop {
            let look = flow::after_wallet_tx(read, &self.id, wallet_tx);
            let Ok(fate) = tokio::time::timeout_at(deadline, look).await else {
                break;
            };
            let fate = fate?;
            if !matches!(fate, AttemptFate::InDoubt { .. }) {
                return Ok(fate);
            }
            last = Some(fate);
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep_until((now + SETTLE_POLL).min(deadline)).await;
        }
        Ok(last.unwrap_or_else(|| AttemptFate::InDoubt {
            reason: format!(
                "what wallet transaction {} led to could not be read within {} seconds",
                hex::encode(wallet_tx),
                settle.as_secs()
            ),
        }))
    }

    /// The daemon's checks before a send from the wallet, the send, and what
    /// it led to. No attempt is recorded and no cap applies, and nothing is
    /// sent twice. Once the wallet's transaction shows, what it led to is
    /// waited for up to `settle` ([`Self::follow_wallet_tx`]). A message the
    /// node may still run is not followed by another: the error says when a
    /// next run may send.
    async fn send_from_wallet(
        &self,
        io: &dyn WalletIo,
        checks: &dyn BridgeChecks,
        now: fn() -> u64,
        settle: Duration,
    ) -> Result<FinalizeOneOutcome, RelayerError> {
        let msg = match flow::prepare(io, &self.id, self.witness).await {
            Ok(Prepared::Ready(msg)) => msg,
            Ok(Prepared::VoucherExists(outcome)) => {
                return self.by_voucher(outcome, Sent::Nothing, checks).await
            },
            Ok(Prepared::BridgeRefused {
                exit_code,
            }) => {
                return Err(RelayerError::AnRejected(bridge_refusal(
                    exit_code,
                    "the bridge refuses the call in its local run; nothing was sent from the \
                     wallet",
                )))
            },
            Ok(Prepared::TooLarge {
                reason,
            }) => {
                return Err(RelayerError::Unprovable(format!(
                    "{reason}; {NOT_SENT_NO_PAYOUT}"
                )))
            },
            Ok(Prepared::WalletShort {
                reason,
            })
            | Ok(Prepared::WalletUnusable {
                reason,
            })
            | Ok(Prepared::BridgeUnusable {
                reason,
            }) => return Err(RelayerError::other(format!("{reason}. Nothing was sent"))),
            Err(e) => {
                return Err(RelayerError::other(format!(
                    "the checks before a send from the wallet {} could not run: {e}. Nothing was \
                     sent",
                    io.wallet()
                )))
            },
        };
        let answer = io.send(&msg).await;
        info!(
            message_id = %msg.message_id,
            wallet = %io.wallet(),
            value = msg.value,
            answer = ?answer,
            "handed finalizeDeposit from the wallet to the node",
        );
        let unread = |e: RelayerError| {
            may_still_run(
                io,
                &msg,
                now,
                format!("what the wallet's message led to could not be read: {e}"),
            )
        };
        let (fate, wallet_tx) = match flow::wallet_tx_of_send(io, &msg, answer).await {
            Ok(ControlFlow::Break(fate)) => (fate, None),
            Ok(ControlFlow::Continue(wallet_tx)) => {
                match self.follow_wallet_tx(io, &wallet_tx, settle).await {
                    Ok(fate) => (fate, Some(wallet_tx)),
                    // The wallet's transaction showed: the message ran, and
                    // there is no expiry to wait for.
                    Err(e) => {
                        return Err(RelayerError::other(format!(
                            "{}: the wallet sent message {} in its transaction {}, and reading \
                             what it led to failed: {e}. The credit is not confirmed. Run \
                             finalize-one again later: {RUN_AGAIN}",
                            self.name(),
                            msg.message_id,
                            hex::encode(wallet_tx),
                        )))
                    },
                }
            },
            Err(e) => return Err(unread(e)),
        };
        match fate {
            AttemptFate::Credited {
                bridge_tx,
            } => Ok(FinalizeOneOutcome::Credited {
                tx: Some(bridge_tx),
            }),
            AttemptFate::Voucher(outcome) => self.by_voucher(outcome, Sent::Message, checks).await,
            AttemptFate::BridgeRefused {
                exit_code,
                reason,
            } => Err(RelayerError::AnRejected(bridge_refusal(exit_code, &reason))),
            AttemptFate::VoucherNotDeployed {
                reason,
            } => Err(RelayerError::other(format!(
                "{}: finalizeDeposit ran, but its voucher was not deployed: {reason}. Nothing was \
                 credited",
                self.name()
            ))),
            AttemptFate::Released {
                reason,
            } => Err(RelayerError::other(format!(
                "{}: finalizeDeposit ran, but {reason}. Run finalize-one again once the bridge \
                 can pay it",
                self.name()
            ))),
            AttemptFate::WalletRefused {
                reason,
            } => Err(may_still_run(
                io,
                &msg,
                now,
                format!("the wallet refused its call: {reason}"),
            )),
            AttemptFate::NotTaken {
                reason,
            } => Err(may_still_run(
                io,
                &msg,
                now,
                format!("the node did not take the wallet's message: {reason}"),
            )),
            AttemptFate::InDoubt {
                reason,
            } => Err(match wallet_tx {
                // The message ran in the wallet, and what it led to stayed in
                // doubt for the whole settle time: out of sight, or two reads
                // that disagree, as the reason says.
                Some(wallet_tx) => RelayerError::other(format!(
                    "{}: the wallet sent message {} in its transaction {}, and what it led to is \
                     not settled, {} seconds on: {reason}. The credit is not confirmed. Run \
                     finalize-one again later: {RUN_AGAIN}",
                    self.name(),
                    msg.message_id,
                    hex::encode(wallet_tx),
                    settle.as_secs(),
                )),
                None => may_still_run(
                    io,
                    &msg,
                    now,
                    format!("what the wallet's message led to is not known: {reason}"),
                ),
            }),
            AttemptFate::AbsenceConfirmed => Err(RelayerError::other(format!(
                "message {} of wallet {} was confirmed never to have run; nothing was credited. \
                 Run finalize-one again: {RUN_AGAIN}",
                msg.message_id,
                io.wallet()
            ))),
            AttemptFate::Unresolved {
                reason,
            } => Err(RelayerError::other(format!(
                "{reason}. Whether it credited the deposit is the voucher's to say: run \
                 finalize-one again, which reads the voucher first and sends nothing while it \
                 exists: {RUN_AGAIN}"
            ))),
        }
    }
}

/// A message the node may still run: the node answers a send before the
/// message's fate is final, and may run a message it refused, or one
/// delivered twice, until it expires. The command keeps no record, so it
/// says when a next run may send, by unix time and from `now`.
fn may_still_run(
    io: &dyn WalletIo,
    msg: &SignedSend,
    now: fn() -> u64,
    what: String,
) -> RelayerError {
    let now = now();
    let expires = msg.expire_unix;
    let next = expires.saturating_add(PAST_EXPIRY_SECS);
    RelayerError::other(format!(
        "{what}. The node may still run message {} of wallet {} until it expires at unix time \
         {expires}, in about {} seconds: do not run finalize-one for this deposit again before \
         unix time {next}, in about {} seconds. The next run reads the deposit's voucher before \
         it sends anything",
        msg.message_id,
        io.wallet(),
        expires.saturating_sub(now),
        next.saturating_sub(now),
    ))
}

/// A refusal of `finalizeDeposit` by its exit code, as the external path
/// names it. A code that path reads as an existing voucher (51) does not come
/// from the bridge's own transaction; here it is a plain refusal. One the
/// daemon waits out (a paused lane, a full capacity) says that this command
/// does not.
fn bridge_refusal(exit_code: Option<i32>, detail: &str) -> String {
    match exit_code.map(|code| classify_exit(code, "finalizeDeposit refused", detail)) {
        Some(SubmitOutcome::Rejected {
            reason,
        }) => reason,
        Some(SubmitOutcome::Pending {
            reason,
        }) => format!("{reason}. {NO_RETRY}"),
        _ => format!("finalizeDeposit refused (exit_code={exit_code:?}): {detail}"),
    }
}

#[cfg(test)]
#[path = "manual_tests.rs"]
mod tests;
