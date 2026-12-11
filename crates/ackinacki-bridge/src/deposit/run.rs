//! The deposit driver: one operation from preflight to credit, each state
//! written before the step that could make it wrong. `drive` continues an
//! operation from whatever state it is in; `--resume` uses it too, and
//! `--abandon` releases an operation whose outcome is unknown.
//!
//! Once the wallet may have been asked for the deposit, no error of this
//! driver is exit 2: a failure that has no code of its own takes the one
//! the operation's stage on disk calls for, the code an interrupt at that
//! point would give ([`signals::exit_for`]). The one exception is a resume
//! or an abandon under a command line that contradicts the operation's
//! record: that is refused with exit 2 before anything is done.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::Duration,
};

use alloy_primitives::{Address, B256, U256};
use anyhow::{anyhow, Context as _};
use serde_json::json;
use tokio::time::Instant;

use crate::{
    args::UsdcAmount,
    deposit::{
        an::{AccStatus, AnRead},
        anchor_wait::{self, WaitCtx, WaitExit},
        args::{an_network_id, AnTarget, DepositParams, DepositPart, Network, OpRef, RunMode},
        binding::{check_explicit, claims_of_others, decide, Binding, Candidate},
        credit::{self, Credit, FinalizedCheck, Identity, Look, OwnSend},
        evm::{
            deposit_calldata, parse_deposit_log, read_balance, BlockTag, ReceiptLite, WitnessError,
            DEPOSIT_CALLDATA_LEN,
        },
        evm_confirm::{self, Expect, Negative, Outcome},
        evm_steps::{
            build_deposit_request, ensure_allowance, request_deposit, ApproveOutcome,
            RequestOutcome,
        },
        finalize::{self, FinCtx, FinalizeExit},
        identity::{offline_context, voucher_account_id, DepositIdentity, BRIDGE_ABI},
        lc_readiness::AnchorPlan,
        limits,
        locks::{DirLock, OpLock},
        preflight::{self, Deps},
        recovery::{self, SearchOutcome},
        retry::{once, once_reported, transient, until, ONE_READ},
        signals,
        store::{
            blocking_by_sender, DepositInfo, FailReason, FinalizeInfo, OpRecord, OpStage,
            RequestInfo, Store, TxClaim,
        },
        ui::{self, StepId, StepState, Ui},
        wallet::{account_check, Wallet},
        witness, DepositSuccess,
    },
    errors::{CliError, CliResult, ExitCode, Stage},
};

/// What the driver needs besides the operation's record: learned by the
/// preflight of a new deposit, or by the checks of a resume.
pub struct RunCx {
    /// Who is expected to anchor the deposit's block.
    pub plan: AnchorPlan,
    /// The Acki Nacki bridge account.
    pub bridge_acc: [u8; 32],
    /// The dapp the Acki Nacki bridge lives in.
    pub bridge_dapp: [u8; 32],
    /// The bridge's light client, if it names one.
    pub light_client: Option<[u8; 32]>,
    /// The ERC-20 this deposit moves.
    pub token: Address,
}

/// A new deposit that did not succeed: its error, and whether that error
/// is the wallet failing to pair. Then the wallet was asked for nothing,
/// and `--qr-mode both` may offer the EIP-681 codes instead; after the
/// pairing, a failure is the run's answer.
#[derive(Debug)]
pub struct FreshError {
    /// What the run ends with; boxed, as it travels in a `Result` beside a
    /// summary.
    pub error: Box<CliError>,
    /// The wallet never paired.
    pub pairing_failed: bool,
}

impl From<CliError> for FreshError {
    fn from(error: CliError) -> Self {
        FreshError {
            error: Box::new(error),
            pairing_failed: false,
        }
    }
}

/// A deposit outcome other than exit 2, about operation `op`.
fn err(exit: ExitCode, stage: Stage, op: &str, msg: impl Into<String>) -> CliError {
    CliError::deposit(exit, stage, Some(op), msg)
}

/// A record that could not be written before the wallet was asked for the
/// deposit: exit 2.
fn nothing_sent(e: std::io::Error) -> CliError {
    CliError::Preflight {
        reason: format!("cannot write the deposit operation: {e} (nothing was sent)"),
        source: None,
    }
}

/// The stage of the pipeline an error names for an operation at `s`.
fn stage_of(s: OpStage) -> Stage {
    match s {
        OpStage::Reserved => Stage::Preflight,
        OpStage::Requested | OpStage::Signed | OpStage::Abandoned => Stage::Deposit,
        OpStage::Confirmed => Stage::Anchor,
        OpStage::Anchored => Stage::Prove,
        OpStage::Proved | OpStage::Finalizing => Stage::Finalize,
        OpStage::Credited | OpStage::Failed => Stage::Credit,
    }
}

/// `what` went wrong once the wallet may have been asked for the deposit.
/// The exit is the one the operation's stage on disk calls for; exit 2
/// only when the record says the wallet was never asked. A record that
/// cannot be read leaves the stage unknown, and that is exit 34.
fn by_stage_on_disk(store: &Store, op: &str, what: &str) -> CliError {
    match store.load(op) {
        Ok(r) => match signals::exit_for(Some(r.stage)) {
            ExitCode::PreflightRefused => CliError::Preflight {
                reason: format!("{what} (nothing was sent)"),
                source: None,
            },
            exit => err(
                exit,
                stage_of(r.stage),
                op,
                format!("{what}; continue with --resume {op}"),
            ),
        },
        Err(_) => err(
            ExitCode::CreditUnconfirmed,
            Stage::Deposit,
            op,
            format!(
                "{what}; the operation's record cannot be read either, so how far it got is \
                 unknown; continue with --resume {op}"
            ),
        ),
    }
}

/// `e`, raised after the wallet may have been asked for the deposit, as
/// [`by_stage_on_disk`] words it. An error that carries a deposit exit of
/// its own keeps it.
fn after_request(store: &Store, op: &str, e: CliError) -> CliError {
    match e {
        CliError::Deposit {
            ..
        } => e,
        other => by_stage_on_disk(store, op, &other.into_reason()),
    }
}

/// Writes the record. A write that fails is never exit 2 once the wallet
/// may have been asked: its exit follows the stage still on disk.
fn persist(store: &Store, rec: &mut OpRecord) -> CliResult<()> {
    let op = rec.op_id.clone();
    store.write(rec).map_err(|e| {
        by_stage_on_disk(
            store,
            &op,
            &format!("the state of deposit operation {op} could not be written: {e}"),
        )
    })
}

/// Ends the operation as failed at its current stage. The reason is
/// cleaned of secrets like everything the run prints, since a later run
/// prints it again. Whether the record reached the disk.
fn close(store: &Store, rec: &mut OpRecord, reason: FailReason, exit: ExitCode, why: &str) -> bool {
    let at = rec.stage;
    rec.fail(at, reason, exit, ui::redact(why));
    store.write(rec).is_ok()
}

/// A refusal before the deposit was requested: the operation is closed,
/// no tokens moved, and `e` is the answer. An interrupt from here on answers
/// with the closed record, as `e` does.
fn closed_before_request(
    d: &Deps,
    store: &Store,
    rec: &mut OpRecord,
    reason: FailReason,
    e: CliError,
) -> CliError {
    if !close(store, rec, reason, e.exit_code(), &e.to_string()) {
        d.ui.warn(&format!(
            "operation {} could not be closed on disk; the next deposit run closes it",
            rec.op_id
        ));
    }
    e
}

/// The exits other than 2 that a closed operation can have recorded.
const RECORDED_EXITS: [ExitCode; 11] = [
    ExitCode::DuplicateRefused,
    ExitCode::WalletFailed,
    ExitCode::ApproveFailed,
    ExitCode::DepositReverted,
    ExitCode::DepositOutcomeUnknown,
    ExitCode::AnWaitTimeout,
    ExitCode::DepositProofFailed,
    ExitCode::FinalizeRefused,
    ExitCode::CreditUnconfirmed,
    ExitCode::DepositUnprovable,
    ExitCode::CreditAborted,
];

/// What a run of an operation closed as failed answers: the message and
/// the exit code of the run that closed it (20 for a rejection in the
/// wallet, 21 for a failed approve, 22 for a revert, 35 for a deposit
/// other than the one requested, and so on), never a generic refusal. An
/// interrupt after the operation was closed answers with it too.
pub(crate) fn terminal(rec: &OpRecord) -> CliError {
    let op = &rec.op_id;
    let Some(f) = &rec.failure else {
        return CliError::Preflight {
            reason: format!("operation {op} failed without a recorded reason; nothing to continue"),
            source: None,
        };
    };
    let stage = match f.reason {
        FailReason::Interrupted => Stage::Preflight,
        FailReason::Refused => Stage::Wallet,
        FailReason::ApproveFailed => Stage::Approve,
        FailReason::CreditAborted => Stage::Credit,
        FailReason::Rejected
        | FailReason::NonceConsumed
        | FailReason::Reverted
        | FailReason::Mismatch
        | FailReason::Unprovable => Stage::Deposit,
    };
    let said = format!("operation {op} has ended: {}", f.detail);
    match RECORDED_EXITS.into_iter().find(|c| c.as_i32() == f.exit) {
        Some(code) => err(code, stage, op, said),
        None => CliError::Preflight {
            reason: said,
            source: None,
        },
    }
}

/// `e`, a record of operation `op` that exists and cannot be read: how far
/// the operation got is unknown, which is exit 34, never "nothing was
/// sent".
fn unreadable(op: &str, e: CliError) -> CliError {
    let why = e.into_reason();
    err(
        ExitCode::CreditUnconfirmed,
        Stage::Deposit,
        op,
        format!(
            "{why}; how far the operation got is unknown. Restore its record, then run --resume \
             {op} again"
        ),
    )
}

/// Where the receipt proof of `rec` is kept: the work directory its record
/// names, or `<--work-dir>/<op-id>` for a record that names none; `None` when
/// neither is known.
pub(crate) fn work_dir_of(p: &DepositParams, rec: &OpRecord) -> Option<std::path::PathBuf> {
    rec.work_dir
        .clone()
        .or_else(|| p.work_dir.as_ref().map(|w| w.join(&rec.op_id)))
}

/// A 32-byte id stored in a record as 64 hex digits; `None` for a
/// damaged record.
fn hex32(s: &str) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(s.trim_start_matches("0x"), &mut out).ok()?;
    Some(out)
}

/// A record the driver cannot go on with.
fn damaged(store: &Store, op: &str, what: &str) -> CliError {
    by_stage_on_disk(
        store,
        op,
        &format!("the record of operation {op} is damaged: {what}"),
    )
}

/// The step board as the driver walks it. It remembers the step that is
/// running, so that a run ending in an error marks that step failed.
struct Board<'a> {
    /// Where the steps are shown.
    ui: &'a dyn Ui,
    /// The step started last and not finished yet.
    running: Mutex<Option<StepId>>,
}

impl<'a> Board<'a> {
    /// A board with no step running.
    fn new(ui: &'a dyn Ui) -> Self {
        Board {
            ui,
            running: Mutex::new(None),
        }
    }

    /// The running step, even after a panic elsewhere.
    fn running(&self) -> MutexGuard<'_, Option<StepId>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `s` starts.
    fn start(&self, s: StepId, detail: &str) {
        *self.running() = Some(s);
        self.ui.step(s, StepState::Running, detail);
    }

    /// `s` ended in `state`.
    fn end(&self, s: StepId, state: StepState, detail: &str) {
        {
            let mut r = self.running();
            if *r == Some(s) {
                *r = None;
            }
        }
        self.ui.step(s, state, detail);
    }

    /// `s` is done.
    fn done(&self, s: StepId, detail: &str) {
        self.end(s, StepState::Done, detail);
    }

    /// `s` is not needed on this run.
    fn skip(&self, s: StepId, detail: &str) {
        self.end(s, StepState::Skipped, detail);
    }

    /// `s` has to be done again later.
    fn again(&self, s: StepId, detail: &str) {
        self.end(s, StepState::Pending, detail);
    }

    /// The run ends with `e`: the running step failed.
    fn failed(&self, e: &CliError) {
        let running = self.running().take();
        if let Some(s) = running {
            self.ui.step(
                s,
                StepState::Failed,
                &format!("exit {}", e.exit_code().as_i32()),
            );
        }
    }

    /// `r`, after marking the running step failed if it is an error.
    fn answer<T>(&self, r: CliResult<T>) -> CliResult<T> {
        if let Err(e) = &r {
            self.failed(e);
        }
        r
    }
}

/// A new deposit, or a dry run, through `wallet`. See [`run_fresh`].
pub async fn run_with(
    p: &DepositParams,
    d: &Deps,
    wallet: &mut dyn Wallet,
) -> CliResult<DepositSuccess> {
    run_fresh(p, d, wallet).await.map_err(|f| *f.error)
}

/// Steps 1 to 4 of a new deposit, then [`drive`]. The directory lock is
/// held from before the preflight's last check until the deposit is
/// confirmed on chain or the operation is closed; the operation is
/// created, and its own lock taken, before the wallet is asked for
/// anything. A refusal before the deposit is requested closes the
/// operation as refused.
pub async fn run_fresh(
    p: &DepositParams,
    d: &Deps,
    wallet: &mut dyn Wallet,
) -> Result<DepositSuccess, FreshError> {
    let ui = d.ui.as_ref();
    let board = Board::new(ui);
    let (Some(net), Some(_), Some(to), Some(bridge_acc), Some(_), Some(work_dir)) = (
        p.network,
        p.amount.as_ref(),
        p.to,
        p.usdc_bridge_account,
        p.rpc_url.as_ref(),
        p.work_dir.as_ref(),
    ) else {
        return Err(CliError::Usage {
            reason: "deposit: a new deposit needs --network, --amount, --to, --rpc-url, \
                     --usdc-bridge-account and --work-dir"
                .into(),
        }
        .into());
    };
    let store = Store::open(&p.state_dir)?;
    let Some(dir_lock) = DirLock::try_take(&p.state_dir)? else {
        let busy = store.list().ok().and_then(|recs| {
            recs.into_iter()
                .rev()
                .find(|r| r.is_unresolved() || r.stage == OpStage::Reserved)
                .map(|r| r.op_id)
        });
        return Err(CliError::deposit(
            ExitCode::DuplicateRefused,
            Stage::Preflight,
            busy.as_deref(),
            format!(
                "another deposit run on this machine holds {}{}: one run at a time may be between \
                 its preflight and the on-chain confirmation of its deposit. Wait for it to get \
                 past that point (nothing was sent)",
                p.state_dir.display(),
                busy.as_deref()
                    .map(|b| format!(" (operation {b})"))
                    .unwrap_or_default()
            ),
        )
        .into());
    };

    // Step 1.
    board.start(StepId::Preflight, "");
    let checked = board.answer(preflight::check(p, d, &store, p.from_address).await)?;
    let writer = match checked.plan {
        AnchorPlan::LightClient => "the light client",
        AnchorPlan::Owner {
            ..
        } => "the bridge owner",
    };
    board.done(
        StepId::Preflight,
        &format!("bridge {}, anchored by {writer}", checked.an.version),
    );
    if p.mode == RunMode::DryRun {
        return Ok(preflight::dry_run_summary(p, &checked));
    }

    // The operation, before the wallet is asked for anything.
    let mut rec = OpRecord::new(
        Store::new_op_id(),
        checked.params.clone(),
        hex::encode(checked.an.voucher_code_hash),
    );
    rec.token_id = checked.token_id;
    rec.token_decimals = Some(checked.evm.decimals);
    let op = rec.op_id.clone();
    let Some(op_lock) = OpLock::try_take(&p.state_dir, &op)? else {
        return Err(CliError::Preflight {
            reason: format!("operation {op} is locked by another process (nothing was sent)"),
            source: None,
        }
        .into());
    };
    rec.work_dir = Some(work_dir.join(&op));
    rec.an_bridge_dapp = Some(hex::encode(checked.an.bridge_dapp));
    store.write(&mut rec).map_err(nothing_sent)?;
    ui.op_id(&op);
    // Only now: an interrupt reports on an operation that is on disk.
    *d.current_op.lock().unwrap_or_else(PoisonError::into_inner) = Some(op.clone());
    let cx = RunCx {
        plan: checked.plan,
        bridge_acc,
        bridge_dapp: checked.an.bridge_dapp,
        light_client: checked.an.light_client,
        token: checked.evm.token,
    };

    // Step 2.
    board.start(StepId::Pair, "scan the QR code with your wallet");
    let from = match wallet.connect(ui).await {
        Ok(a) => a,
        Err(e) => {
            let e = closed_before_request(
                d,
                &store,
                &mut rec,
                FailReason::Refused,
                err(
                    ExitCode::WalletFailed,
                    Stage::Wallet,
                    &op,
                    format!("the wallet did not pair: {e} (nothing was sent)"),
                ),
            );
            board.failed(&e);
            return Err(FreshError {
                error: Box::new(e),
                pairing_failed: true,
            });
        },
    };
    let ask = Ask {
        net,
        to: &to,
        from,
    };
    if let Err(e) = request(p, d, &board, &store, &mut rec, &cx, wallet, ask).await {
        wallet.close().await;
        board.failed(&e);
        return Err(e.into());
    }
    drive(
        p,
        d,
        &store,
        &mut rec,
        &cx,
        Some(wallet),
        Some(dir_lock),
        op_lock,
    )
    .await
    .map_err(FreshError::from)
}

/// What a new deposit asks the wallet for, and from whom.
struct Ask<'a> {
    /// The network.
    net: Network,
    /// The recipient.
    to: &'a AnTarget,
    /// The paired account.
    from: Address,
}

/// Steps 2 to 4 after the pairing: the sender's checks, the allowance and
/// the deposit request, until the wallet's transaction is bound to the
/// operation. A refusal before the request closes the operation; the
/// caller ends the wallet session on any error.
#[allow(clippy::too_many_arguments)]
async fn request(
    p: &DepositParams,
    d: &Deps,
    board: &Board<'_>,
    store: &Store,
    rec: &mut OpRecord,
    cx: &RunCx,
    wallet: &mut dyn Wallet,
    ask: Ask<'_>,
) -> CliResult<()> {
    let ui = d.ui.as_ref();
    let evm = d.evm.as_ref();
    let op = rec.op_id.clone();
    let (from, bridge, units) = (ask.from, rec.params.bridge, rec.params.amount_units);
    // Under the directory lock, like the creation of the operation: no
    // other run can ask the wallet between this check and this request.
    let recs = store.list()?;
    if let Some(b) = blocking_by_sender(store, &recs, rec.params.chain_id, bridge, from, &op)? {
        let e = CliError::deposit(
            ExitCode::DuplicateRefused,
            Stage::Wallet,
            Some(&b.op_id),
            b.to_string(),
        );
        return Err(closed_before_request(d, store, rec, FailReason::Refused, e));
    }
    rec.from = Some(from);
    store.write(rec).map_err(nothing_sent)?;
    let bal = transient(ui, "reading the deposited token's balance", || {
        read_balance(evm, cx.token, from)
    })
    .await;
    if bal < U256::from(units) {
        let e = CliError::Preflight {
            reason: format!(
                "{from} holds {bal} base units of {} and the deposit needs {units} (nothing was \
                 sent)",
                cx.token
            ),
            source: None,
        };
        return Err(closed_before_request(d, store, rec, FailReason::Refused, e));
    }
    let signed_amount = format!(
        "{} {}",
        UsdcAmount(u128::from(units)).display_with_decimals(rec.token_decimals.unwrap_or(6)),
        match rec.token_id {
            1 => "NACKL".to_string(),
            3 => "USDC".to_string(),
            id => format!("ECC[{id}]"),
        }
    );
    if let Err(e) =
        account_check::check(evm, wallet, ui, from, &op, bridge, &signed_amount, ask.net).await
    {
        return Err(closed_before_request(d, store, rec, FailReason::Refused, e));
    }
    board.done(StepId::Pair, &format!("{from}"));

    // Step 3.
    board.start(StepId::Approve, "");
    let approved_at = match ensure_allowance(
        evm,
        wallet,
        ui,
        cx.token,
        bridge,
        from,
        units,
        &op,
        p.pair_timeout,
        d.polls.wallet,
    )
    .await
    {
        Ok(ApproveOutcome::Skipped) => {
            board.skip(StepId::Approve, "the allowance already covers the amount");
            None
        },
        Ok(ApproveOutcome::Approved {
            tx,
            block,
        }) => {
            board.done(
                StepId::Approve,
                &tx.map(|h| format!("{h:#x}")).unwrap_or_default(),
            );
            Some(block)
        },
        Err(e) => {
            return Err(closed_before_request(
                d,
                store,
                rec,
                FailReason::ApproveFailed,
                e,
            ))
        },
    };

    // Step 4. A deposit the node says would revert, or a bridge paused
    // since the preflight, is refused before the request and closes the
    // operation (evm_steps). After an approve of this run, the estimate and
    // the nonce are read at the approve's block: a node behind it would
    // answer as if there were no approve.
    board.start(StepId::Deposit, "confirm the deposit in your wallet");
    let tx = build_deposit_request(
        evm,
        ui,
        store,
        rec,
        from,
        bridge,
        units,
        ask.to.account_b256(),
        approved_at.map_or(BlockTag::Latest, BlockTag::Number),
    )
    .await?;
    let requested = request_deposit(
        evm,
        wallet,
        ui,
        store,
        rec,
        &tx,
        p.recovery_window,
        approved_at,
    );
    let claim = match requested.await? {
        RequestOutcome::Signed(c) => c,
        RequestOutcome::Search {
            window,
        } => bind_by_search(d, store, rec, Some(window), false).await?,
    };
    board.done(StepId::Deposit, &format!("{:#x}", claim.tx_hash));
    Ok(())
}

/// Looks for the operation's transaction on chain for at most `window`
/// (`None`: until there is an answer; see `recovery`), and binds what it
/// finds: the record becomes `Signed` with the claim the search itself
/// read. With `relock` the directory lock is taken for the check of the
/// claims and the write; a caller that holds it passes `false`.
pub async fn bind_by_search(
    d: &Deps,
    store: &Store,
    rec: &mut OpRecord,
    window: Option<Duration>,
    relock: bool,
) -> CliResult<TxClaim> {
    let ui = d.ui.as_ref();
    let op = rec.op_id.clone();
    let (chain_id, bridge) = (rec.params.chain_id, rec.params.bridge);
    let listed = || store.list().map_err(|e| after_request(store, &op, e));
    let others = claims_of_others(&listed()?, &op, chain_id, bridge);
    let found = recovery::search(
        d.evm.as_ref(),
        rec,
        &others,
        bridge,
        window,
        ui,
        d.polls.evm,
    )
    .await
    .map_err(|e| {
        err(
            ExitCode::DepositOutcomeUnknown,
            Stage::Deposit,
            &op,
            format!("{e:#}; continue with --resume {op}"),
        )
    })?;
    match found {
        SearchOutcome::Bound {
            tx_hash,
            nonce,
        } => {
            // Claims are read and written under the directory lock.
            let _held = if relock {
                let lock = DirLock::wait(store.dir()).await;
                Some(lock.map_err(|e| after_request(store, &op, e))?)
            } else {
                None
            };
            if claims_of_others(&listed()?, &op, chain_id, bridge)
                .tx_hashes
                .contains(&tx_hash)
            {
                return Err(err(
                    ExitCode::DepositOutcomeUnknown,
                    Stage::Deposit,
                    &op,
                    format!(
                        "{tx_hash:#x} was just claimed by another operation; continue with \
                         --resume {op}"
                    ),
                ));
            }
            // The nonce is the one the search read: reading the
            // transaction again here would wait past the window if it left
            // the mempool meanwhile.
            let claim = TxClaim {
                tx_hash,
                tx_nonce: nonce,
            };
            rec.stage = OpStage::Signed;
            rec.tx = Some(claim);
            persist(store, rec)?;
            Ok(claim)
        },
        SearchOutcome::Ambiguous {
            hashes,
            why,
        } => Err(err(
            ExitCode::DepositOutcomeUnknown,
            Stage::Deposit,
            &op,
            format!(
                "{why}. Candidates: {}. Check them in the wallet and continue with `--resume {op} \
                 --tx-hash <hash>`",
                hashes
                    .iter()
                    .map(|h| format!("{h:#x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
        SearchOutcome::NotFound => Err(err(
            ExitCode::DepositOutcomeUnknown,
            Stage::Deposit,
            &op,
            format!(
                "the deposit was requested and its transaction is not on chain yet; it may still \
                 be in flight. Continue with --resume {op}"
            ),
        )),
        SearchOutcome::NonceConsumed => {
            let why = "the wallet replaced this deposit's transaction (for example, cancelled it) \
                       in a finalized block; nothing was deposited";
            let at = rec.stage;
            rec.fail(
                at,
                FailReason::NonceConsumed,
                ExitCode::WalletFailed,
                ui::redact(why),
            );
            persist(store, rec)?;
            Err(err(ExitCode::WalletFailed, Stage::Deposit, &op, why))
        },
    }
}

/// The deposit as the bridge's `confirmDeposit` and `DepositFinalized`
/// name it: the proven inputs, the EVM bridge as a number.
fn credit_identity(rec: &OpRecord, dep: &DepositInfo, to: &AnTarget) -> Identity {
    Identity {
        deposit_id: dep.deposit_id,
        contract: U256::from_be_slice(rec.params.bridge.as_slice()),
        chain_id: rec.params.chain_id,
        amount: u128::from(rec.params.amount_units),
        token_id: rec.token_id,
        account: to.account_id,
    }
}

/// The Acki Nacki bridge's `isPaused()`. An answer that is not a boolean
/// is a failed read.
async fn bridge_paused(an: &dyn AnRead, bridge: [u8; 32]) -> anyhow::Result<bool> {
    let v = an
        .run_getter(bridge, BRIDGE_ABI, "isPaused", json!({}))
        .await
        .context("could not read isPaused")?;
    v["value0"]
        .as_bool()
        .ok_or_else(|| anyhow!("isPaused answered {v}"))
}

/// The deposit block's time in seconds, which no DepositFinalized of this
/// deposit predates: one read within `deadline`, kept once known for that
/// block. Unknown is 0, and an event search then pages further back.
async fn block_time(
    d: &Deps,
    dep: &DepositInfo,
    deadline: Option<Instant>,
    known: &mut Option<(B256, u64)>,
) -> u64 {
    if let Some((h, t)) = *known {
        if h == dep.block_hash {
            return t;
        }
    }
    let t = once(deadline, d.evm.header_by_hash(dep.block_hash))
        .await
        .flatten()
        .map(|h| h.timestamp);
    *known = t.map(|t| (dep.block_hash, t));
    t.unwrap_or(0)
}

/// What shows that somebody finalized the deposit `dep` of `rec` already:
/// its voucher at `voucher` under the recorded code, or its events.
fn finalized_check(
    rec: &OpRecord,
    dep: &DepositInfo,
    to: &AnTarget,
    voucher: [u8; 32],
    not_before: u64,
) -> FinalizedCheck {
    FinalizedCheck {
        stored_code: rec.voucher_code_hash.clone(),
        voucher,
        identity: credit_identity(rec, dep, to),
        not_before,
    }
}

/// What the board says of a step a deposit finalized already does not need.
const FINALIZED_ALREADY: &str = "the deposit is finalized already";

/// Why step 8 sends nothing yet: the voucher's history shows a refused
/// confirmation that step 9 puts on record first — one no run recorded, or
/// the outcome of the accepted sends that reached that voucher.
const REFUSED_BEFORE: &str = "the bridge refused this deposit's confirmation before";

/// What the transaction deposited, as the bridge's `Deposit` events in its
/// receipt say: every depositId with its amount and recipient. The
/// operator acts on these, not on the request.
fn deposited(receipt: Option<&ReceiptLite>, bridge: Address) -> String {
    let Some(r) = receipt else {
        return "deposited: unknown, the receipt could not be read".into();
    };
    let each: Vec<String> = r
        .logs
        .iter()
        .filter(|l| l.address == bridge)
        .filter_map(parse_deposit_log)
        .map(|e| {
            format!(
                "depositId {}, {} base units to account {:#x}",
                e.deposit_id, e.amount, e.an_account
            )
        })
        .collect();
    if each.is_empty() {
        "deposited: nothing".into()
    } else {
        format!("deposited: {}", each.join("; "))
    }
}

/// Step 5's negative verdict, in a finalized block: the operation is
/// closed, and the error says what to give the bridge operator.
async fn negative(d: &Deps, store: &Store, rec: &mut OpRecord, n: Negative) -> CliError {
    let op = rec.op_id.clone();
    let bridge = rec.params.bridge;
    let tx = rec.tx.map(|t| t.tx_hash);
    // Facts for the message only: one bounded read, after the verdict.
    let receipt = match tx {
        Some(h) => once(None, d.evm.receipt(h)).await.flatten(),
        None => None,
    };
    let facts = format!(
        "tx {}, {}, bridge {bridge:#x}, operation {op}",
        tx.map(|h| format!("{h:#x}"))
            .unwrap_or_else(|| "none".into()),
        deposited(receipt.as_ref(), bridge),
    );
    let (reason, exit, what) = match &n {
        Negative::Reverted => {
            let why = match (rec.from, &receipt) {
                (Some(from), Some(r)) => {
                    let call = rec
                        .request
                        .as_ref()
                        .map(|q| q.calldata.clone())
                        .or_else(|| {
                            AnTarget::parse(&rec.params.to).ok().map(|t| {
                                deposit_calldata(
                                    rec.params.token,
                                    rec.params.amount_units,
                                    t.account_b256(),
                                )
                            })
                        });
                    match call {
                        Some(c) => once(None, d.evm.revert_reason(from, bridge, c, r.block_number))
                            .await
                            .flatten(),
                        None => None,
                    }
                },
                _ => None,
            };
            (
                FailReason::Reverted,
                ExitCode::DepositReverted,
                format!(
                    "the deposit transaction reverted on the EVM side{}: no tokens were taken, \
                     only gas was spent. Likely causes: InvalidAmount, DepositTooLarge, \
                     InvalidAnAccount, the allowance or the balance changed after the preflight, \
                     TransferAmountMismatch, BridgePaused (the owner paused the bridge after the \
                     check before the request)",
                    why.map(|w| format!(" ({w})")).unwrap_or_default()
                ),
            )
        },
        Negative::NoDeposit => (
            FailReason::Reverted,
            ExitCode::DepositReverted,
            "the transaction succeeded without a Deposit event of the bridge: nothing was \
             deposited and no tokens were taken, only gas was spent. The wallet signed something \
             other than the requested deposit"
                .to_string(),
        ),
        Negative::Mismatch(m) => (
            FailReason::Mismatch,
            ExitCode::DepositUnprovable,
            format!(
                "{m}. The CLI does not finalize a deposit other than the one requested; the \
                 deposit is in the EVM bridge, and the bridge's relayer finalizes it"
            ),
        ),
        Negative::Unprovable(v) => (
            FailReason::Unprovable,
            ExitCode::DepositUnprovable,
            format!(
                "the deposit is on chain but the Acki Nacki bridge cannot finalize it from its \
                 receipt: {v}. The deposit is in the EVM bridge"
            ),
        ),
    };
    let said = format!("{what}.\n  Give the bridge operator: {facts}");
    let recorded = close(store, rec, reason, exit, &said);
    err(
        exit,
        Stage::Deposit,
        &op,
        if recorded {
            said
        } else {
            format!("{said}\n  (the operation record could not be updated)")
        },
    )
}

/// Whether a `finalizeDeposit` of this operation may have executed without
/// any run having seen what it came to: one the record does not count as
/// settled, or an accepted one.
///
/// The record's `finalize` block says so whatever the stage: a run that went
/// back to the deposit's confirmation after a 224 leaves the stage behind
/// Finalizing and the sends on record.
pub(crate) fn may_have_executed(rec: &OpRecord) -> bool {
    match rec.finalize.as_ref() {
        Some(f) => f.accepted || f.settled_sends != f.sends,
        None => rec.stage == OpStage::Finalizing,
    }
}

/// `e` from the anchor wait or the proof, where a 224 brought the run back
/// after a send. The 224 itself is an answer — that send ran nothing — but
/// while another send of the operation may have executed, a timeout or a
/// failed proof is exit 34.
fn in_doubt(rec: &OpRecord, e: CliError) -> CliError {
    match e.exit_code() {
        ExitCode::AnWaitTimeout | ExitCode::DepositProofFailed if may_have_executed(rec) => err(
            ExitCode::CreditUnconfirmed,
            e.stage(),
            &rec.op_id,
            format!(
                "{e}. A finalizeDeposit of this operation was sent before and its outcome is not \
                 known: it may have executed"
            ),
        ),
        _ => e,
    }
}

/// Where [`drive`] is. The record's stage says where the operation stands
/// on disk; the phase is where this run is. The two differ once step 8
/// has sent: after a 224 the run waits for the anchor again while the
/// record stays in Finalizing, so a resume knows the send may have
/// executed.
enum Phase {
    /// Step 5.
    Confirm,
    /// Step 6, entered at `since`, until `deadline` (`--anchor-timeout-s`).
    Anchor {
        /// When this wait began.
        since: Instant,
        /// When it ends with exit 31; `None` waits without end.
        deadline: Option<Instant>,
    },
    /// Step 7. `finalized` is `Some` when the anchor wait already found
    /// the deposit finalized by somebody else (by the bridge's events when
    /// `true`): the proof is built all the same, and nothing is sent.
    Prove { finalized: Option<bool> },
    /// Step 8, after a look at whether someone finalized the deposit.
    Finalize,
    /// Step 9.
    Credit {
        /// Only the bridge's events can confirm it: the stored voucher
        /// address is stale.
        via_events: bool,
    },
}

impl Phase {
    /// Step 6 from now, with a fresh `--anchor-timeout-s`.
    fn anchor(p: &DepositParams) -> Phase {
        let since = Instant::now();
        Phase::Anchor {
            since,
            deadline: p.anchor_timeout.and_then(|t| since.checked_add(t)),
        }
    }
}

/// How far before a `deposit proof` deposit's block a search for it after a
/// reorg starts.
const REORG_MARGIN_BLOCKS: u64 = 64;

/// `deposit proof --tx-hash`: a deposit already on the EVM bridge, made by
/// any wallet, proven and finalized by a new operation. The deposit is read
/// from the transaction's receipt — its sender, amount, token and Acki
/// Nacki recipient — and the operation starts at its confirmation (step 5),
/// so it waits for the depth and the anchor like any other. The receipt
/// proof is built whether or not somebody finalized the deposit meanwhile;
/// the send finds that out, and a deposit finalized already ends in
/// success, `finalize: already_finalized`.
pub async fn run_proof(p: &DepositParams, d: &Deps, tx_hash: B256) -> CliResult<DepositSuccess> {
    let ui = d.ui.as_ref();
    let board = Board::new(ui);
    let (Some(bridge), Some(bridge_acc), Some(work_dir)) =
        (p.bridge, p.usdc_bridge_account, p.work_dir.as_ref())
    else {
        return Err(CliError::Usage {
            reason: "deposit proof needs --bridge-address, --usdc-bridge-account and --work-dir"
                .into(),
        });
    };
    let store = Store::open(&p.state_dir)?;

    // Step 1: the deposit, as its receipt says, and the checks it still needs.
    board.start(StepId::Preflight, "");
    let refused = |why: String| CliError::Preflight {
        reason: format!("--tx-hash {tx_hash:#x}: {why} (nothing was sent)"),
        source: None,
    };
    let receipt = transient(ui, "reading the deposit's receipt", || {
        d.evm.receipt(tx_hash)
    })
    .await
    .ok_or_else(|| refused("the RPC has no receipt for it".into()))?;
    let tx = transient(ui, "reading the deposit's transaction", || {
        d.evm.transaction(tx_hash)
    })
    .await
    .ok_or_else(|| refused("the RPC does not know the transaction".into()))?;
    if !receipt.status {
        return Err(refused("the transaction reverted".into()));
    }
    // The bridge finalizes a transaction with one Deposit of its own; a
    // batch of several (a Safe multiSend, an ERC-4337 bundle) is the deposit
    // relayer's (`finalize-one`), not this run's.
    let ours: Vec<_> = receipt
        .logs
        .iter()
        .filter(|l| l.address == bridge)
        .filter_map(|l| {
            crate::deposit::evm::parse_deposit_log(l).zip(crate::deposit::evm::deposit_log_token(l))
        })
        .collect();
    let [(ev, token)] = ours.as_slice() else {
        return Err(refused(format!(
            "it emitted {} Deposit events of bridge {bridge}; this CLI proves a transaction with \
             one, and `deposit-relayer finalize-one` finalizes the others",
            ours.len()
        )));
    };
    let (ev, token) = (ev.clone(), *token);
    let amount = u64::try_from(ev.amount)
        .map_err(|_| refused(format!("its amount {} does not fit 64 bits", ev.amount)))?;
    let seen = preflight::DepositSeen {
        from: ev.sender,
        nonce: tx.nonce,
        amount,
        token,
        an_account: ev.an_account.0,
    };
    let checked = board.answer(preflight::check_proof(p, d, &seen).await)?;
    board.done(
        StepId::Preflight,
        &format!("bridge {}, deposit {}", checked.an.version, ev.deposit_id),
    );

    // One operation per deposit, checked and created under the directory
    // lock: a second would prove and send it again. A hash a wallet answered
    // to another operation, not bound to it yet, counts too.
    let Some(dir_lock) = DirLock::try_take(&p.state_dir)? else {
        return Err(CliError::deposit(
            ExitCode::DuplicateRefused,
            Stage::Preflight,
            None,
            format!(
                "another deposit run on this machine holds {}: retry once it is past the \
                 confirmation of its deposit (nothing was sent)",
                p.state_dir.display()
            ),
        ));
    };
    // An operation of the same wallet whose outcome is unknown binds any
    // deposit in its nonce slot by its own rules, as `--resume --tx-hash`
    // also refuses.
    let in_its_slot = |r: &OpRecord| {
        seen.from == tx.from
            && r.params.chain_id == checked.params.chain_id
            && r.params.bridge == bridge
            && r.is_unresolved()
            && r.from == Some(tx.from)
            && r.tx.is_none()
            && !r.abandoned_ever
            && r.request
                .as_ref()
                .is_some_and(|q| q.nonce_before == tx.nonce)
    };
    let holds = |r: &OpRecord| {
        r.tx.is_some_and(|t| t.tx_hash == tx_hash)
            || r.request.as_ref().and_then(|q| q.wallet_hash) == Some(tx_hash)
    };
    if let Some(r) = store
        .list()?
        .into_iter()
        .find(|r| r.stage != OpStage::Failed && (holds(r) || in_its_slot(r)))
    {
        // The deposit `deposit send` made, say: its operation goes on.
        if holds(&r) {
            drop(dir_lock);
            ui.warn(&format!(
                "operation {} already holds the deposit {tx_hash:#x}; continuing it",
                r.op_id
            ));
            return resume(p, d, &OpRef::Op(r.op_id.clone()), None).await;
        }
        return Err(CliError::deposit(
            ExitCode::DuplicateRefused,
            Stage::Preflight,
            Some(&r.op_id),
            format!(
                "operation {} in {} may hold the deposit {tx_hash:#x}, in its nonce slot: \
                 continue it with `deposit --resume {} --tx-hash {tx_hash:#x}` (nothing was sent)",
                r.op_id,
                p.state_dir.display(),
                r.op_id
            ),
        ));
    }

    // The operation that finishes it.
    let mut rec = OpRecord::new(
        Store::new_op_id(),
        checked.params.clone(),
        hex::encode(checked.an.voucher_code_hash),
    );
    rec.token_id = checked.token_id;
    rec.token_decimals = Some(checked.evm.decimals);
    rec.from = Some(seen.from);
    rec.found_by_tx = true;
    // What a request of this CLI would have recorded, read off the
    // transaction: a resume after a reorg searches the sender's deposits
    // from a few blocks before it.
    rec.request = Some(RequestInfo {
        nonce_before: seen.nonce,
        from_block: receipt.block_number.saturating_sub(REORG_MARGIN_BLOCKS),
        calldata: tx.input.clone(),
        wallet_hash: Some(tx_hash),
    });
    rec.tx = Some(TxClaim {
        tx_hash,
        tx_nonce: seen.nonce,
    });
    rec.stage = OpStage::Signed;
    let op = rec.op_id.clone();
    let Some(op_lock) = OpLock::try_take(&p.state_dir, &op)? else {
        return Err(CliError::Preflight {
            reason: format!("operation {op} is locked by another process (nothing was sent)"),
            source: None,
        });
    };
    rec.work_dir = Some(work_dir.join(&op));
    rec.an_bridge_dapp = Some(hex::encode(checked.an.bridge_dapp));
    store.write(&mut rec).map_err(nothing_sent)?;
    // The operation is on disk and holds the transaction: the next run's
    // check finds it.
    drop(dir_lock);
    ui.op_id(&op);
    *d.current_op.lock().unwrap_or_else(PoisonError::into_inner) = Some(op.clone());
    let cx = RunCx {
        plan: checked.plan,
        bridge_acc,
        bridge_dapp: checked.an.bridge_dapp,
        light_client: checked.an.light_client,
        token: checked.evm.token,
    };
    drive(p, d, &store, &mut rec, &cx, None, None, op_lock).await
}

/// Continues the operation from its recorded stage to the credit. The
/// wallet, when there is one, is asked for nothing more: its session is
/// closed once the deposit is confirmed, or when the run ends before that.
/// The directory lock, when held, is let go at the confirmation; the
/// operation's lock is released when this returns.
#[allow(clippy::too_many_arguments)]
pub async fn drive(
    p: &DepositParams,
    d: &Deps,
    store: &Store,
    rec: &mut OpRecord,
    cx: &RunCx,
    mut wallet: Option<&mut dyn Wallet>,
    dir_lock: Option<DirLock>,
    op_lock: OpLock,
) -> CliResult<DepositSuccess> {
    let board = Board::new(d.ui.as_ref());
    let r = walk(p, d, &board, store, rec, cx, &mut wallet, dir_lock).await;
    if let Some(w) = wallet.take() {
        w.close().await;
    }
    drop(op_lock);
    board.answer(r)
}

/// How many times one run sends `finalizeDeposit` again after the bridge
/// refused the confirmation and released the voucher. Every send counts,
/// whatever the bridge answers: the deposit that took the room usually
/// leaves the lock short, the bridge then refuses the next send before
/// accept, and step 8 on its own would send for as long as it has no
/// deadline.
const REFINALIZATIONS_PER_RUN: u32 = 2;

/// The time the last look at a released voucher has before the deadline:
/// the wait between looks stops this much short of it.
const LAST_VOUCHER_READ: Duration = Duration::from_secs(1);

/// What the wait for a released voucher ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Released {
    /// The voucher is gone: the deposit can be finalized again.
    Gone,
    /// A voucher stands and the bridge emitted this deposit's
    /// `DepositFinalized`: somebody else finalized it meanwhile.
    Finalized,
    /// The voucher was not seen gone by the deadline. Whether the deposit
    /// has been paid since is not known: the voucher that stands may be the
    /// refused one, whose release has not arrived, or one deployed again
    /// since whose confirmation has not run — the node shows an account
    /// before its index shows the account's transactions.
    Stands,
}

/// Waits until `deadline` for the voucher at `voucher` to go: the bridge
/// told it to delete itself, and until it has, a new `finalizeDeposit` ends
/// at the old voucher. A voucher that stands may also be a new one — the
/// operator's relayer finalized the deposit after the release — so every
/// look that does not find it gone reads the bridge's `DepositFinalized`
/// too, the look whose voucher read failed included. A read that fails says
/// nothing either way, and is reported. The wait between two looks is cut to
/// what the deadline leaves, less the time of one more look: a deadline
/// shorter than `poll` still gets its second read.
#[allow(clippy::too_many_arguments)]
async fn voucher_released(
    an: &dyn AnRead,
    ui: &dyn Ui,
    bridge: [u8; 32],
    voucher: [u8; 32],
    id: &Identity,
    not_before: u64,
    deadline: Option<Instant>,
    poll: Duration,
) -> Released {
    let mut failures = 0u32;
    loop {
        let account = once_reported(
            ui,
            "looking for the released deposit voucher",
            &mut failures,
            deadline,
            an.account(voucher),
        )
        .await;
        if account.is_some_and(|account| !account.is_some_and(|a| a.status == AccStatus::Active)) {
            return Released::Gone;
        }
        let event = once_reported(
            ui,
            "reading the bridge's DepositFinalized events",
            &mut failures,
            deadline,
            credit::finalized_event(an, bridge, id, not_before),
        )
        .await;
        if event.flatten().is_some() {
            return Released::Finalized;
        }
        let wait = match deadline {
            None => poll,
            Some(end) => {
                let left = end.saturating_duration_since(Instant::now());
                if left <= LAST_VOUCHER_READ {
                    return Released::Stands;
                }
                poll.min(left - LAST_VOUCHER_READ)
            },
        };
        tokio::time::sleep(wait).await;
    }
}

/// The steps of [`drive`], one [`Phase`] at a time.
#[allow(clippy::too_many_arguments)]
async fn walk(
    p: &DepositParams,
    d: &Deps,
    board: &Board<'_>,
    store: &Store,
    rec: &mut OpRecord,
    cx: &RunCx,
    wallet: &mut Option<&mut dyn Wallet>,
    mut dir_lock: Option<DirLock>,
) -> CliResult<DepositSuccess> {
    let ui = d.ui.as_ref();
    let op = rec.op_id.clone();
    // The most sends the record may count once the bridge has refused this
    // deposit's confirmation: set by the first refusal this run sees, and
    // from the start when an earlier run recorded one. Every run sends that
    // many times at most.
    let mut send_limit: Option<u32> = rec
        .finalize
        .as_ref()
        .filter(|f| !f.refused_txs.is_empty())
        .map(|f| f.sends.saturating_add(REFINALIZATIONS_PER_RUN));
    // Whether a send of this operation got no answer and may still execute:
    // one of this run, or one of an earlier run that the record counts
    // neither as settled nor among the accepted. An accepted send did
    // execute; what it came to is step 9's question, and step 8 asks the
    // record about it.
    let doubt = Arc::new(AtomicBool::new(match rec.finalize.as_ref() {
        Some(f) => f.has_unanswered(),
        None => rec.stage == OpStage::Finalizing,
    }));
    // The refusals acted on, by this run and by the ones before it.
    let mut refused = rec
        .finalize
        .as_ref()
        .map(|f| f.refused_txs.clone())
        .unwrap_or_default();
    // A refused confirmation step 8 found in the voucher's history between
    // two sends, for the next look before a send to act on.
    let mut noticed: Option<(String, Vec<String>)> = None;
    // Failed reads of the voucher's history and of the way of an accepted
    // send to it, each counted for the person to see.
    let mut history_failures = 0u32;
    let mut trace_failures = 0u32;
    let mut phase = match rec.stage {
        // A finished operation is reported from its record alone.
        OpStage::Credited => return Ok(summary(rec, None, (None, None))),
        // A closed operation answers with what the run that closed it said.
        OpStage::Failed => return Err(terminal(rec)),
        OpStage::Reserved => {
            return Err(CliError::Preflight {
                reason: format!(
                    "operation {op} ended before its deposit was requested (an approve may have \
                     been sent; no tokens moved); there is nothing to continue"
                ),
                source: None,
            })
        },
        OpStage::Requested | OpStage::Signed | OpStage::Abandoned => Phase::Confirm,
        OpStage::Confirmed => Phase::anchor(p),
        // The proof is built whether or not somebody finalized the deposit
        // since: the send finds that out (step 8).
        OpStage::Anchored => Phase::Prove {
            finalized: None,
        },
        OpStage::Proved | OpStage::Finalizing => Phase::Finalize,
    };
    let to = AnTarget::parse(&rec.params.to).map_err(|e| after_request(store, &op, e))?;
    let from = rec.from.ok_or_else(|| damaged(store, &op, "no sender"))?;
    let exp = Expect {
        bridge: rec.params.bridge,
        from,
        calldata: (!rec.found_by_tx).then(|| {
            rec.request
                .as_ref()
                .map(|q| q.calldata.clone())
                .unwrap_or_else(|| {
                    deposit_calldata(rec.params.token, rec.params.amount_units, to.account_b256())
                })
        }),
        amount: rec.params.amount_units,
        account: to.account_b256(),
        confirmations: p.confirmations,
    };
    // Diagnostic only: one bounded read.
    let balance_before = once(None, d.an.account(to.account_id))
        .await
        .flatten()
        .map(|a| {
            a.ecc
                .iter()
                .find(|(c, _)| *c == rec.token_id)
                .map_or(0, |(_, v)| *v)
        });
    let mut anchor_waited = None;
    let mut block_seen = None;
    loop {
        phase = match phase {
            Phase::Confirm => {
                board.start(StepId::EvmConfirm, "");
                if rec.tx.is_none() {
                    bind_by_search(d, store, rec, None, dir_lock.is_none()).await?;
                }
                let Some(claim) = rec.tx else {
                    return Err(damaged(store, &op, "no transaction is bound to it"));
                };
                let outcome =
                    evm_confirm::confirm(d.evm.as_ref(), claim.tx_hash, &exp, ui, d.polls.evm)
                        .await
                        .map_err(|e| {
                            err(
                                ExitCode::DepositOutcomeUnknown,
                                Stage::Deposit,
                                &op,
                                format!("{e:#}; continue with --resume {op}"),
                            )
                        })?;
                match outcome {
                    Outcome::Confirmed(f) => {
                        let id = DepositIdentity {
                            deposit_id: f.deposit_id,
                            contract: rec.params.bridge,
                            chain_id: rec.params.chain_id,
                        };
                        // Computed offline; a failure here comes after the
                        // deposit, so it is never exit 2.
                        let voucher = voucher_account_id(&offline_context(), &id)
                            .map_err(|e| after_request(store, &op, e))?;
                        rec.deposit = Some(DepositInfo {
                            deposit_id: f.deposit_id,
                            block_number: f.block_number,
                            block_hash: f.block_hash,
                            block_log_index: f.block_log_index,
                            receipt_log_index: f.receipt_log_index,
                            voucher_account: hex::encode(voucher),
                        });
                        rec.stage = OpStage::Confirmed;
                        persist(store, rec)?;
                        // From here on the operation's own lock is enough,
                        // and the wallet has nothing more to sign.
                        dir_lock = None;
                        if let Some(w) = wallet.take() {
                            w.close().await;
                        }
                        board.done(StepId::EvmConfirm, &format!("depositId {}", f.deposit_id));
                        if p.part == DepositPart::Send {
                            return Ok(summary(rec, None, (balance_before, None)));
                        }
                        Phase::anchor(p)
                    },
                    Outcome::Final(n) => return Err(negative(d, store, rec, n).await),
                    // `deposit proof` binds the one transaction it was given:
                    // when the node does not show it, that is the answer.
                    Outcome::Lost if rec.found_by_tx => {
                        return Err(err(
                            ExitCode::DepositOutcomeUnknown,
                            Stage::Deposit,
                            &op,
                            format!(
                                "the node does not show the deposit transaction {:#x}",
                                claim.tx_hash
                            ),
                        ));
                    },
                    Outcome::Lost => {
                        ui.warn(
                            "the deposit transaction left the chain (a reorg or a replacement); \
                             searching for it by its nonce",
                        );
                        bind_by_search(d, store, rec, None, dir_lock.is_none()).await?;
                        Phase::Confirm
                    },
                }
            },
            Phase::Anchor {
                since,
                deadline,
            } => {
                let (Some(dep), Some(claim)) = (rec.deposit.clone(), rec.tx) else {
                    return Err(damaged(store, &op, "no confirmed deposit"));
                };
                let voucher = hex32(&dep.voucher_account)
                    .ok_or_else(|| damaged(store, &op, "the voucher address"))?;
                board.start(StepId::Anchor, "");
                // For the events of a deposit finalized already; a read
                // inside --anchor-timeout-s, as the wait's own.
                let not_before = block_time(d, &dep, deadline, &mut block_seen).await;
                let wc = WaitCtx {
                    tx_hash: claim.tx_hash,
                    block_hash: dep.block_hash,
                    block_number: dep.block_number,
                    chain_id: rec.params.chain_id,
                    bridge: cx.bridge_acc,
                    finalized: finalized_check(rec, &dep, &to, voucher, not_before),
                    light_client: cx.light_client,
                    plan: cx.plan,
                    timeout: deadline.map(|t| t.saturating_duration_since(Instant::now())),
                    poll: d.polls.anchor,
                    op_id: op.clone(),
                };
                let waited = anchor_wait::wait(d.evm.as_ref(), d.an.as_ref(), &wc, ui)
                    .await
                    .map_err(|e| in_doubt(rec, e))?;
                match waited {
                    WaitExit::Proceed => {
                        // The wait read the pause before the relayer's grace
                        // period; the owner may have paused the bridge since.
                        // The read gets at least one try past the deadline:
                        // the grace period is not the anchor wait's time.
                        let look = deadline.map(|t| t.max(Instant::now() + ONE_READ));
                        match until(ui, "reading the bridge pause flag", look, || {
                            bridge_paused(d.an.as_ref(), cx.bridge_acc)
                        })
                        .await
                        {
                            None => {
                                return Err(in_doubt(
                                    rec,
                                    err(
                                        ExitCode::AnWaitTimeout,
                                        Stage::Anchor,
                                        &op,
                                        format!(
                                            "the deposit is on the EVM bridge; whether the Acki \
                                             Nacki bridge is paused could not be read before \
                                             --anchor-timeout-s ran out. Continue with --resume \
                                             {op}"
                                        ),
                                    ),
                                ))
                            },
                            Some(true) => {
                                ui.warn(
                                    "the bridge was paused by its owner after the block was \
                                     anchored; waiting for the pause to be lifted before proving",
                                );
                                Phase::Anchor {
                                    since,
                                    deadline,
                                }
                            },
                            Some(false) => {
                                anchor_waited = Some(since.elapsed());
                                rec.anchor_writer = Some(writer_of(cx.plan).into());
                                // After a send the record stays in Finalizing.
                                if rec.stage != OpStage::Finalizing {
                                    rec.stage = OpStage::Anchored;
                                }
                                persist(store, rec)?;
                                board.done(StepId::Anchor, &format!("{:#x}", dep.block_hash));
                                Phase::Prove {
                                    finalized: None,
                                }
                            },
                        }
                    },
                    WaitExit::Finalized {
                        via_events,
                    } => {
                        // Somebody finalized it before this run saw the
                        // anchor; the bridge accepted the block to do so.
                        // The proof is built all the same, and not sent.
                        anchor_waited = Some(since.elapsed());
                        rec.anchor_writer = Some(writer_of(cx.plan).into());
                        if rec.stage != OpStage::Finalizing {
                            rec.stage = OpStage::Anchored;
                        }
                        persist(store, rec)?;
                        board.done(StepId::Anchor, &format!("{:#x}", dep.block_hash));
                        Phase::Prove {
                            finalized: Some(via_events),
                        }
                    },
                    back @ (WaitExit::BackToConfirm | WaitExit::Search) => {
                        ui.warn(if back == WaitExit::BackToConfirm {
                            "the deposit's transaction moved to another block; confirming it again"
                        } else {
                            "the node no longer shows the deposit's receipt; searching for its \
                             transaction"
                        });
                        // Back to an unknown outcome: under the directory
                        // lock, like the first confirmation. `deposit proof`
                        // searches nothing, so it takes none.
                        if dir_lock.is_none() && !rec.found_by_tx {
                            let lock = DirLock::wait(&p.state_dir).await;
                            dir_lock = Some(lock.map_err(|e| after_request(store, &op, e))?);
                        }
                        rec.stage = OpStage::Signed;
                        rec.deposit = None;
                        persist(store, rec)?;
                        board.again(StepId::Anchor, "");
                        Phase::Confirm
                    },
                }
            },
            Phase::Prove {
                finalized,
            } => {
                let (Some(dep), Some(claim)) = (rec.deposit.clone(), rec.tx) else {
                    return Err(damaged(store, &op, "no confirmed deposit"));
                };
                board.start(StepId::Prove, "");
                macro_rules! skip_if_finalized {
                    ($why:expr) => {{
                        let seen = finalized_or_now(
                            finalized,
                            d,
                            cx.bridge_acc,
                            rec,
                            &dep,
                            &to,
                            p.anchor_timeout,
                            &mut block_seen,
                        )
                        .await;
                        if let Some(Some(via_events)) = seen {
                            ui.warn(&format!(
                                "the receipt proof could not be built ({}); the deposit is \
                                 finalized already, so it is not needed",
                                $why
                            ));
                            board.skip(StepId::Prove, FINALIZED_ALREADY);
                            board.skip(StepId::Finalize, FINALIZED_ALREADY);
                            phase = Phase::Credit {
                                via_events,
                            };
                            continue;
                        }
                        seen
                    }};
                }
                let Some(work) = work_dir_of(p, rec) else {
                    // Only a record that names no work directory, resumed
                    // without --work-dir and without HOME, gets here.
                    let _ = skip_if_finalized!("no work directory");
                    let e = err(
                        ExitCode::DepositProofFailed,
                        Stage::Prove,
                        &op,
                        format!(
                            "the receipt proof has to be built, and operation {op} records no \
                             work directory and no --work-dir (BRIDGE_WORK_DIR) was given. The \
                             deposit is on the EVM bridge; retry with --resume {op}"
                        ),
                    );
                    return Err(in_doubt(rec, e));
                };
                // A receipt proof already on disk for this very deposit
                // (after a 224 and a new anchor, or on a resume) is sent
                // again: same block, same log.
                let chain_id = rec.params.chain_id;
                let reusable = witness::load(&work).filter(|w| witness::proves(w, chain_id, &dep));
                let reused = reusable.is_some();
                if !reused {
                    let built = match d
                        .evm
                        .deposit_witness(
                            chain_id,
                            rec.params.bridge,
                            dep.block_hash,
                            claim.tx_hash,
                            dep.receipt_log_index,
                        )
                        .await
                    {
                        Ok(w) if !witness::proves(&w, chain_id, &dep) => {
                            Err(WitnessError::Retry(format!(
                                "the RPC now has the deposit in block {} ({:#x}), it was \
                                 confirmed in block {} ({:#x})",
                                w.block_number, w.block_hash, dep.block_number, dep.block_hash
                            )))
                        },
                        Ok(w) => limits::check_gas(&w)
                            .map(|()| w)
                            .map_err(WitnessError::Final),
                        Err(e) => Err(e),
                    };
                    let seen = match &built {
                        Err(e) => {
                            let why = match e {
                                WitnessError::Retry(why) => why.clone(),
                                WitnessError::Final(v) => v.to_string(),
                            };
                            skip_if_finalized!(why)
                        },
                        Ok(_) => Some(None),
                    };
                    let w = match built {
                        Ok(w) => w,
                        Err(WitnessError::Retry(why)) => {
                            let e = err(
                                ExitCode::DepositProofFailed,
                                Stage::Prove,
                                &op,
                                format!(
                                    "the receipt proof could not be built from --rpc-url: {why}. \
                                     The deposit is on the EVM bridge; retry with --resume {op}"
                                ),
                            );
                            return Err(in_doubt(rec, e));
                        },
                        // The bridge cannot finalize it: close the operation,
                        // as step 5 would have.
                        Err(WitnessError::Final(v)) => {
                            if rec.stage == OpStage::Finalizing || seen.is_none() {
                                let why = if rec.stage == OpStage::Finalizing {
                                    v.to_string()
                                } else {
                                    format!(
                                        "{v}. Whether somebody finalized the deposit already \
                                         could not be read, so the operation stays open: retry \
                                         with --resume {op}"
                                    )
                                };
                                return Err(in_doubt(
                                    rec,
                                    err(ExitCode::DepositProofFailed, Stage::Prove, &op, why),
                                ));
                            }
                            return Err(negative(d, store, rec, Negative::Unprovable(v)).await);
                        },
                    };
                    let saved =
                        std::fs::create_dir_all(&work).and_then(|()| witness::save(&work, &w));
                    if let Err(e) = saved {
                        let why = format!("cannot write it to {}: {e}", work.display());
                        let _ = skip_if_finalized!(why);
                        let e = err(
                            ExitCode::DepositProofFailed,
                            Stage::Prove,
                            &op,
                            format!(
                                "cannot write the receipt proof to {}: {e}. The deposit is on the \
                                 EVM bridge; free the directory and retry with --resume {op}",
                                work.display()
                            ),
                        );
                        return Err(in_doubt(rec, e));
                    }
                }
                if rec.stage != OpStage::Finalizing {
                    rec.stage = OpStage::Proved;
                    persist(store, rec)?;
                }
                board.done(
                    StepId::Prove,
                    if reused {
                        "the receipt proof on disk matches the deposit"
                    } else {
                        ""
                    },
                );
                match finalized {
                    // Step 9 reads it again and answers for it: the credit
                    // (exit 0), an abort (37), a refusal (back to step 8, or
                    // 38), or 34 when it cannot tell in time.
                    Some(via_events) => {
                        board.skip(StepId::Finalize, FINALIZED_ALREADY);
                        Phase::Credit {
                            via_events,
                        }
                    },
                    None => Phase::Finalize,
                }
            },
            Phase::Finalize => {
                let Some(dep) = rec.deposit.clone() else {
                    return Err(damaged(store, &op, "no confirmed deposit"));
                };
                let voucher = hex32(&dep.voucher_account)
                    .ok_or_else(|| damaged(store, &op, "the voucher address"))?;
                let stored_code = hex32(&rec.voucher_code_hash)
                    .ok_or_else(|| damaged(store, &op, "the voucher code hash"))?;
                let found = work_dir_of(p, rec)
                    .and_then(|w| witness::load(&w))
                    .filter(|w| witness::proves(w, rec.params.chain_id, &dep));
                let Some(proof) = found else {
                    // A receipt proof that is gone (a resume on another
                    // machine, a cleaned work directory) is built again.
                    phase = Phase::Prove {
                        finalized: None,
                    };
                    continue;
                };
                // This is step 8, and its deadline starts now: the reads
                // before the send count against it too.
                let look = p.anchor_timeout.and_then(|t| Instant::now().checked_add(t));
                let not_before = block_time(d, &dep, look, &mut block_seen).await;
                let check = finalized_check(rec, &dep, &to, voucher, not_before);
                // Before the send's own checks: a paused bridge must not hold
                // a deposit that is finalized already.
                let already = credit::finalized_already(
                    d.an.as_ref(),
                    ui,
                    cx.bridge_acc,
                    &check,
                    Look::BeforeSend {
                        have_proof: true,
                    },
                    look,
                )
                .await;
                // The refused confirmation the voucher's history ends with
                // is looked for before every send. One no run recorded — the
                // run that sent stopped before the bridge answered, or
                // somebody else's finalization was refused — limits the
                // sends after it. One on record or not is the outcome of the
                // accepted sends that reached that voucher. Step 8 looks
                // again between its sends and hands over what it finds.
                let refused_before = match noticed.take() {
                    _ if already.is_some() => None,
                    Some(found) => Some(found),
                    None => {
                        let read = credit::by_voucher(
                            d.an.as_ref(),
                            voucher,
                            cx.bridge_acc,
                            &check.identity,
                        );
                        let what = "reading the deposit voucher's history";
                        match once_reported(ui, what, &mut history_failures, look, read).await {
                            Some(Credit::Refused {
                                bridge_tx,
                                voucher_txs,
                                ..
                            }) => Some((bridge_tx, voucher_txs)),
                            _ => None,
                        }
                    },
                };
                // Whether a run counted that refusal already. Counted says
                // nothing of whose it is: an accepted send may still be
                // waiting for it as its outcome.
                let counted = refused_before
                    .as_ref()
                    .is_some_and(|(bridge_tx, _)| refused.contains(bridge_tx));
                // Whether every accepted send whose outcome no run has seen is
                // seen at the voucher now; `None` with no such send.
                let pending = rec.finalize.as_ref().filter(|f| f.accepted);
                let followed = match (&refused_before, pending) {
                    (Some(_), Some(f)) if f.has_untraced() => Some((false, f.sends)),
                    (Some((_, voucher_txs)), Some(f)) => {
                        let reached = credit::sends_reached_voucher(
                            d.an.as_ref(),
                            &f.accepted_txs,
                            &voucher,
                            voucher_txs,
                        );
                        let what = "following the accepted finalizeDeposit to the deposit voucher";
                        let seen =
                            once_reported(ui, what, &mut trace_failures, look, reached).await;
                        Some((seen == Some(true), f.sends))
                    },
                    _ => None,
                };
                // Step 9 puts a refusal on record and settles the sends it
                // answers, once every accepted send of the operation is
                // followed to the voucher. Where that cannot be done now —
                // the record names no transaction for a send, or the node
                // does not show a send's message handled at the voucher —
                // step 9 would wait out its time, this run and every one
                // after it, with the deposit never sent again. There the
                // refusal goes on record here, for the limit alone: the
                // deposit is finalized again, and what that send came to
                // stays unknown until a later look does follow it. No
                // voucher was seen standing — that sends the run to step 9
                // above — and step 8 sends nothing while one stands.
                let (settles, unfollowed) = match (refused_before.is_some(), followed) {
                    (false, _) => (false, None),
                    // No accepted send waits for an outcome: a refusal not
                    // counted yet goes on record through step 9, and a
                    // counted one is the index still showing it.
                    (true, None) => (!counted, None),
                    (true, Some((true, _))) => (true, None),
                    (true, Some((false, sends))) => (false, Some(sends)),
                };
                if let (Some((bridge_tx, _)), Some(sends), false) =
                    (&refused_before, unfollowed, counted)
                {
                    refused.push(bridge_tx.clone());
                    if let Some(f) = rec.finalize.as_mut() {
                        f.refused_txs.clone_from(&refused);
                    }
                    persist(store, rec)?;
                    // The limit an earlier refusal set stands.
                    send_limit.get_or_insert(sends.saturating_add(REFINALIZATIONS_PER_RUN));
                }
                match already {
                    // Step 9 reads it again and answers for it: the credit
                    // (exit 0), an abort (37), a refusal (back to step 8, or
                    // 38), or 34 when it cannot tell in time.
                    Some(via_events) => {
                        board.skip(StepId::Finalize, FINALIZED_ALREADY);
                        Phase::Credit {
                            via_events,
                        }
                    },
                    None if settles => {
                        board.skip(StepId::Finalize, REFUSED_BEFORE);
                        Phase::Credit {
                            via_events: false,
                        }
                    },
                    None => {
                        board.start(StepId::Finalize, "");
                        let fc = FinCtx {
                            bridge: cx.bridge_acc,
                            bridge_dapp: cx.bridge_dapp,
                            voucher,
                            stored_code_hash: stored_code,
                            identity: check.identity,
                            not_before,
                            deadline: look,
                            poll: d.polls.anchor,
                            send_limit,
                            refused: refused.clone(),
                            doubt: doubt.clone(),
                        };
                        let an = d.an.as_ref();
                        match finalize::finalize(an, an, store, rec, &fc, &proof, ui).await? {
                            FinalizeExit::ToCredit {
                                via_events,
                            } => {
                                board.done(StepId::Finalize, "");
                                Phase::Credit {
                                    via_events,
                                }
                            },
                            FinalizeExit::TooLarge {
                                reason,
                            } => {
                                let n = Negative::Unprovable(limits::Unfinalizable::TooLarge {
                                    reason,
                                });
                                return Err(negative(d, store, rec, n).await);
                            },
                            FinalizeExit::BackToAnchor => {
                                ui.warn(&format!(
                                    "the bridge no longer accepts the deposit's block (224); \
                                     waiting for the anchor again. Possible causes: {}",
                                    anchor_wait::ANCHOR_LOST_CAUSES
                                ));
                                board.again(StepId::Finalize, "");
                                Phase::anchor(p)
                            },
                            FinalizeExit::RefusedMeanwhile {
                                bridge_tx,
                                voucher_txs,
                            } => {
                                noticed = Some((bridge_tx, voucher_txs));
                                board.again(StepId::Finalize, "");
                                Phase::Finalize
                            },
                        }
                    },
                }
            },
            Phase::Credit {
                via_events,
            } => {
                let Some(dep) = rec.deposit.clone() else {
                    return Err(damaged(store, &op, "no confirmed deposit"));
                };
                let voucher = hex32(&dep.voucher_account)
                    .ok_or_else(|| damaged(store, &op, "the voucher address"))?;
                board.start(StepId::Credit, "");
                let id = credit_identity(rec, &dep, &to);
                // Every read of step 9 is inside --credit-timeout-s, the
                // block time's included.
                let started = Instant::now();
                let not_before = block_time(
                    d,
                    &dep,
                    started.checked_add(p.credit_timeout),
                    &mut block_seen,
                )
                .await;
                let left = p.credit_timeout.saturating_sub(started.elapsed());
                // The accepted sends a refusal has to be traced to before it
                // counts as theirs. One the record names no transaction for
                // cannot be traced, whatever the others came to.
                let accepted = rec
                    .finalize
                    .as_ref()
                    .filter(|f| f.accepted)
                    .map(|f| (f.has_untraced(), f.accepted_txs.clone()));
                let own = match &accepted {
                    None => OwnSend::None,
                    Some((true, _)) => OwnSend::Untraced,
                    Some((false, sent)) => OwnSend::Tx(sent),
                };
                match credit::confirm_after(
                    d.an.as_ref(),
                    cx.bridge_acc,
                    voucher,
                    &id,
                    via_events,
                    not_before,
                    left,
                    d.polls.credit,
                    &op,
                    ui,
                    &mut refused,
                    own,
                )
                .await
                {
                    Ok(c) => {
                        let detail = format!("confirmDeposit {}", c.confirm_tx);
                        rec.credit = Some(c);
                        rec.stage = OpStage::Credited;
                        persist(store, rec)?;
                        board.done(StepId::Credit, &detail);
                        // Diagnostic only: one bounded read.
                        let after =
                            once(None, d.an.account(to.account_id))
                                .await
                                .flatten()
                                .map(|a| {
                                    a.ecc
                                        .iter()
                                        .find(|(c, _)| *c == rec.token_id)
                                        .map_or(0, |(_, v)| *v)
                                });
                        return Ok(summary(rec, anchor_waited, (balance_before, after)));
                    },
                    Err(e) if e.exit_code() == ExitCode::CreditAborted => {
                        // Not resumable: the voucher is spent.
                        if close(
                            store,
                            rec,
                            FailReason::CreditAborted,
                            ExitCode::CreditAborted,
                            &e.to_string(),
                        ) {
                            return Err(e);
                        }
                        return Err(err(
                            ExitCode::CreditAborted,
                            Stage::Credit,
                            &op,
                            format!("{e}\n  (the operation record could not be updated)"),
                        ));
                    },
                    Err(e) => {
                        if e.exit_code() != ExitCode::CreditRefused {
                            return Err(e);
                        }
                        // The refusal is on record before anything is sent
                        // again: the index may show it for a while yet.
                        let forgotten = forget_a_refused_send(rec, &e);
                        // With no send in doubt, the refused one was the last
                        // that could have paid: every send so far is settled.
                        let unanswered = doubt.load(Ordering::SeqCst);
                        let settled = !unanswered;
                        // Somebody else's finalization, refused before this
                        // operation sent anything, is on record like its own:
                        // the next run takes its send limit from it.
                        if rec.finalize.is_none() {
                            rec.finalize = Some(FinalizeInfo {
                                voucher_code_hash: rec.voucher_code_hash.clone(),
                                voucher_account: dep.voucher_account.clone(),
                                sends: 0,
                                accepted: false,
                                refused_txs: vec![],
                                settled_sends: 0,
                                accepted_txs: vec![],
                                accepted_untraced: false,
                            });
                        }
                        let noted = rec.finalize.as_mut().is_some_and(|f| {
                            let new =
                                f.refused_txs != refused || (settled && f.settled_sends != f.sends);
                            f.refused_txs.clone_from(&refused);
                            if settled {
                                f.settled_sends = f.sends;
                            }
                            new
                        });
                        if forgotten || noted {
                            persist(store, rec)?;
                        }
                        // A refused deposit is finalized again, here and
                        // not by the user, once its voucher is gone.
                        let sends = rec.finalize.as_ref().map_or(0, |f| f.sends);
                        let limit = *send_limit
                            .get_or_insert(sends.saturating_add(REFINALIZATIONS_PER_RUN));
                        // "Nothing was paid" holds only while no send may
                        // still execute.
                        let unpaid = |e: CliError| {
                            if unanswered {
                                finalize::refused_in_doubt(&op, Stage::Credit)
                            } else {
                                e
                            }
                        };
                        // The voucher is waited for at the limit too: a voucher
                        // that stands may be one deployed again since, and only
                        // one seen gone leaves "nothing was paid" standing.
                        let released = voucher_released(
                            d.an.as_ref(),
                            ui,
                            cx.bridge_acc,
                            voucher,
                            &id,
                            not_before,
                            started.checked_add(p.credit_timeout),
                            d.polls.credit,
                        )
                        .await;
                        match released {
                            Released::Gone if sends >= limit => return Err(unpaid(e)),
                            Released::Gone => {
                                board.again(StepId::Credit, "");
                                ui.warn(
                                    "the bridge could not pay the deposit when its voucher \
                                     confirmed it and released the voucher; sending \
                                     finalizeDeposit again",
                                );
                                Phase::Finalize
                            },
                            Released::Finalized => {
                                board.again(StepId::Credit, "");
                                ui.status(
                                    "the deposit was finalized by somebody else after the bridge \
                                     released its voucher; confirming the credit",
                                );
                                Phase::Credit {
                                    via_events,
                                }
                            },
                            // A send without an answer is the first thing the
                            // person has to know of.
                            Released::Stands if unanswered => {
                                return Err(finalize::refused_in_doubt(&op, Stage::Credit))
                            },
                            Released::Stands => {
                                return Err(err(
                                    ExitCode::CreditUnconfirmed,
                                    Stage::Credit,
                                    &op,
                                    format!(
                                        "the Acki Nacki bridge refused to pay this deposit when \
                                         its voucher confirmed it and released the voucher, and \
                                         when the time ran out a voucher still stood at the \
                                         deposit's address, or could not be read: the refused \
                                         one, whose release has not arrived, or one deployed \
                                         again since whose confirmation has not run yet. Whether \
                                         somebody has finalized the deposit since is not known. \
                                         Continue with --resume {op}"
                                    ),
                                ))
                            },
                        }
                    },
                }
            },
        };
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalized_or_now(
    finalized: Option<bool>,
    d: &Deps,
    bridge: [u8; 32],
    rec: &OpRecord,
    dep: &DepositInfo,
    to: &AnTarget,
    timeout: Option<std::time::Duration>,
    block_seen: &mut Option<(B256, u64)>,
) -> Option<Option<bool>> {
    if finalized.is_some() {
        return Some(finalized);
    }
    let voucher = hex32(&dep.voucher_account)?;
    let look = Instant::now().checked_add(timeout.map_or(ONE_READ, |t| t.min(ONE_READ)));
    let not_before = block_time(d, dep, look, block_seen).await;
    let check = finalized_check(rec, dep, to, voucher, not_before);
    credit::finalized_once(d.an.as_ref(), bridge, &check, look).await
}

fn forget_a_refused_send(rec: &mut OpRecord, e: &CliError) -> bool {
    match rec.finalize.as_mut() {
        Some(f) if e.exit_code() == ExitCode::CreditRefused && f.accepted => {
            f.forget_accepted();
            true
        },
        _ => false,
    }
}

/// How the summary names who anchored the block.
fn writer_of(plan: AnchorPlan) -> &'static str {
    match plan {
        AnchorPlan::LightClient => "light-client",
        AnchorPlan::Owner {
            ..
        } => "owner",
    }
}

/// The summary of an operation, from its record alone: a finished
/// operation is reported without reaching either chain. `anchor_waited`
/// and `balance` are what this run saw, if anything.
pub fn summary(
    rec: &OpRecord,
    anchor_waited: Option<Duration>,
    balance: (Option<u128>, Option<u128>),
) -> DepositSuccess {
    let net = Network::from_chain_id(rec.params.chain_id);
    DepositSuccess {
        op_id: Some(rec.op_id.clone()),
        dry_run: false,
        network: net.map(Network::arg).unwrap_or_default(),
        chain_id: rec.params.chain_id,
        amount: UsdcAmount(u128::from(rec.params.amount_units))
            .display_with_decimals(rec.token_decimals.unwrap_or(6)),
        to: rec.params.to.clone(),
        deposit: rec.deposit.as_ref().map(|d| {
            json!({
                "tx_hash": rec.tx.map(|t| format!("{:#x}", t.tx_hash)),
                "deposit_id": d.deposit_id.to_string(),
                "block_number": d.block_number,
                "block_hash": format!("{:#x}", d.block_hash),
                "block_log_index": d.block_log_index,
                "receipt_log_index": d.receipt_log_index,
            })
        }),
        anchor: Some(json!({
            "writer": rec.anchor_writer,
            "waited_ms": anchor_waited.map(|w| u64::try_from(w.as_millis()).unwrap_or(u64::MAX)),
        })),
        tx: Some(json!({
            "token_id": rec.token_id,
            "type": 2,
            "calldata_len": DEPOSIT_CALLDATA_LEN,
        })),
        confirmation: rec.credit.as_ref().zip(rec.deposit.as_ref()).map(|(c, d)| {
            json!({
                "voucher": format!(
                    "{}::{}",
                    rec.an_bridge_dapp.as_deref().unwrap_or("-"),
                    d.voucher_account
                ),
                "voucher_code_hash": format!("0x{}", rec.voucher_code_hash),
                "confirm_tx": c.confirm_tx,
                "delivery_tx": c.delivery_tx,
                "event": "DepositFinalized",
                "via_events": c.via_events,
            })
        }),
        balance: Some(json!({
            "before": balance.0.map(|b| b.to_string()),
            "after": balance.1.map(|b| b.to_string()),
        })),
        abandoned: false,
        finalize: rec.credit.as_ref().map(|_| match &rec.finalize {
            Some(f) if f.accepted => "sent",
            _ => "already_finalized",
        }),
    }
}

// ---- --resume, --tx-hash, --abandon ----

/// Refuses a command line that contradicts the operation's record: another
/// EVM network or bridge, another Acki Nacki bridge, or another Acki Nacki
/// network (scheme, host and port of `--gql-endpoint`). Under another
/// profile a resume could send the deposit's `finalizeDeposit` to a second
/// Acki Nacki bridge that trusts the same EVM bridge, and the deposit would
/// be minted twice. Exit 2, before anything is done.
pub fn check_flags_against(p: &DepositParams, rec: &OpRecord) -> CliResult<()> {
    let mut clash = Vec::new();
    if let Some(n) = p.network {
        if n.chain_id() != rec.params.chain_id {
            clash.push(format!(
                "--network is chain {}, the operation is on chain {}",
                n.chain_id(),
                rec.params.chain_id
            ));
        }
    }
    if let Some(b) = p.bridge {
        if b != rec.params.bridge {
            clash.push(format!(
                "--bridge-address is {b}, the operation was made to bridge {}",
                rec.params.bridge
            ));
        }
    }
    if let Some(acc) = p.usdc_bridge_account {
        if !hex::encode(acc).eq_ignore_ascii_case(&rec.params.an_bridge) {
            clash.push(format!(
                "--usdc-bridge-account is {}, the operation was made to Acki Nacki bridge {}",
                hex::encode(acc),
                rec.params.an_bridge
            ));
        }
    }
    if let Some(g) = &p.gql_endpoint {
        let n = an_network_id(g)?;
        if n != rec.params.an_network {
            clash.push(format!(
                "--gql-endpoint is on {n}, the operation was made on Acki Nacki network {}",
                rec.params.an_network
            ));
        }
    }
    if clash.is_empty() {
        return Ok(());
    }
    Err(CliError::Preflight {
        reason: format!(
            "operation {} does not match this command line: {}. Use the profile it was made with \
             (nothing was sent)",
            rec.op_id,
            clash.join("; ")
        ),
        source: None,
    })
}

/// The operation `target` names: an operation id whose record is in the
/// state directory, or the one operation of this bridge (and of
/// `--network`, when given) that recorded the deposit id. Anything else is
/// exit 2: nothing about it is known here.
fn find_op(p: &DepositParams, store: &Store, target: &OpRef) -> CliResult<String> {
    let refuse = |reason: String| CliError::Preflight {
        reason,
        source: None,
    };
    match target {
        OpRef::Op(id) if store.record_path(id).exists() => Ok(id.clone()),
        OpRef::Op(id) => Err(refuse(format!(
            "no deposit operation {id} in {} (nothing was sent)",
            store.dir().display()
        ))),
        OpRef::DepositId(n) => {
            let bridge = p.bridge.ok_or_else(|| CliError::Usage {
                reason: "deposit: --resume <depositId> needs --bridge-address (BRIDGE_ADDRESS)"
                    .into(),
            })?;
            let recs = store.list()?;
            let hits: Vec<&OpRecord> = recs
                .iter()
                .filter(|r| {
                    r.params.bridge == bridge
                        && p.network
                            .is_none_or(|net| net.chain_id() == r.params.chain_id)
                })
                .filter(|r| r.deposit.as_ref().is_some_and(|x| x.deposit_id == *n))
                .collect();
            match hits.as_slice() {
                [one] => Ok(one.op_id.clone()),
                [] => Err(refuse(format!(
                    "no operation in {} recorded depositId {n} of bridge {bridge} (nothing was \
                     sent)",
                    store.dir().display()
                ))),
                many => Err(refuse(format!(
                    "depositId {n} is recorded by operations {}; resume one of them by its id",
                    many.iter()
                        .map(|r| r.op_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))),
            }
        },
    }
}

/// An operation a resume goes on with: locked by this process, its record
/// read and checked against the command line.
struct Opened {
    /// The state directory.
    store: Store,
    /// The operation id.
    op: String,
    /// The operation's own lock, held until the resume ends.
    lock: OpLock,
    /// The record as it stands on disk.
    rec: OpRecord,
}

/// What the record alone says about the operation a resume names. Both
/// are boxed: each is built once, and neither is small.
enum Resumable {
    /// Credited: its summary.
    Finished(Box<DepositSuccess>),
    /// Somewhere between the deposit request and the credit.
    Open(Box<Opened>),
}

/// A state directory a resume cannot open: the record of the operation
/// `target` names cannot be read, so how far it got is unknown — exit 34,
/// as for a record that cannot be read, never "nothing was sent".
fn state_dir_unreadable(target: &OpRef, e: CliError) -> CliError {
    let why = e.into_reason();
    let (op, named, which) = match target {
        OpRef::Op(op) => (Some(op.as_str()), op.clone(), format!("operation {op}")),
        OpRef::DepositId(n) => (
            None,
            n.to_string(),
            format!("the operation of depositId {n}"),
        ),
    };
    CliError::deposit(
        ExitCode::CreditUnconfirmed,
        Stage::Deposit,
        op,
        format!(
            "{why}; the record of {which} cannot be read, so how far the operation got is \
             unknown. Fix the state directory, then run --resume {named} again"
        ),
    )
}

/// What a resume answers when the lock of operation `op` cannot be taken
/// although nobody holds it, with the record read without the lock: exit
/// 2 only for an operation that never asked the wallet, the exit of its
/// stage otherwise. The lock is not taken, so nothing is changed.
fn lock_unusable(op: &str, rec: &OpRecord, why: &str) -> CliError {
    match signals::exit_for(Some(rec.stage)) {
        ExitCode::PreflightRefused => CliError::Preflight {
            reason: format!(
                "{why}; operation {op} ended before its deposit was requested (an approve may \
                 have been sent; no tokens moved)"
            ),
            source: None,
        },
        exit => err(
            exit,
            stage_of(rec.stage),
            op,
            format!("{why}; fix it and continue with --resume {op}"),
        ),
    }
}

/// The part of a resume that asks neither chain: finds and locks the
/// operation, reads its record, checks the command line against it, and
/// answers what the record answers alone. A credited operation answers
/// with its summary, a failed one with its recorded code and message, and
/// a reservation whose run died is closed as interrupted (exit 2: its
/// deposit was never requested). `current_op` names the operation from the
/// lock on, before its record is read, so that an interrupt reports on the
/// record as it stands.
///
/// A state directory that cannot be opened is a record that cannot be
/// read: exit 34. A lock held by another process is exit 3; a lock that
/// cannot be taken for another reason leaves the record to answer, read
/// without the lock, and the operation is not driven.
async fn open_for_resume(
    p: &DepositParams,
    target: &OpRef,
    ui: &dyn Ui,
    current_op: &Mutex<Option<String>>,
) -> CliResult<Resumable> {
    let store = Store::open(&p.state_dir).map_err(|e| state_dir_unreadable(target, e))?;
    let op = find_op(p, &store, target)?;
    let lock = match OpLock::try_take(&p.state_dir, &op) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => {
            return Err(CliError::deposit(
                ExitCode::DuplicateRefused,
                Stage::Preflight,
                Some(&op),
                format!(
                    "operation {op} is being run by another process (nothing was sent by this run)"
                ),
            ))
        },
        Err(e) => Err(e.into_reason()),
    };
    if lock.is_ok() {
        *current_op.lock().unwrap_or_else(PoisonError::into_inner) = Some(op.clone());
    }
    ui.op_id(&op);
    let mut rec = store.load(&op).map_err(|e| match &lock {
        Ok(_) => unreadable(&op, e),
        Err(why) => unreadable(&op, CliError::Preflight {
            reason: format!("{why}; {}", e.into_reason()),
            source: None,
        }),
    })?;
    check_flags_against(p, &rec)?;
    match rec.stage {
        // Neither chain is asked for a finished operation.
        OpStage::Credited => {
            return Ok(Resumable::Finished(Box::new(summary(
                &rec,
                None,
                (None, None),
            ))))
        },
        OpStage::Failed => return Err(terminal(&rec)),
        _ => {},
    }
    let lock = lock.map_err(|why| lock_unusable(&op, &rec, &why))?;
    if rec.stage == OpStage::Reserved {
        // Its lock was free: the run that reserved it is gone, and it
        // never requested the deposit. Closed as a new deposit's preflight
        // closes such an operation, under the directory lock.
        let _dir = DirLock::wait(store.dir()).await?;
        rec.fail(
            OpStage::Reserved,
            FailReason::Interrupted,
            ExitCode::PreflightRefused,
            crate::deposit::store::INTERRUPTED_BEFORE_REQUEST,
        );
        store.write(&mut rec).map_err(nothing_sent)?;
        return Err(CliError::Preflight {
            reason: format!(
                "operation {op} ended before its deposit was requested (an approve may have been \
                 sent; no tokens moved), so there is nothing to continue; it is closed now"
            ),
            source: None,
        });
    }
    Ok(Resumable::Open(Box::new(Opened {
        store,
        op,
        lock,
        rec,
    })))
}

/// The steps a run before this one finished, marked done on a resume's
/// board so that it starts where the operation is.
fn done_earlier(board: &Board<'_>, stage: OpStage) {
    let reached = match stage {
        OpStage::Requested | OpStage::Abandoned => StepId::Deposit,
        OpStage::Signed => StepId::EvmConfirm,
        OpStage::Confirmed => StepId::Anchor,
        OpStage::Anchored => StepId::Prove,
        OpStage::Proved | OpStage::Finalizing => StepId::Finalize,
        OpStage::Reserved | OpStage::Credited | OpStage::Failed => return,
    };
    for s in StepId::ALL
        .into_iter()
        .skip(1)
        .take_while(|s| *s != reached)
    {
        board.done(s, "earlier run");
    }
}

/// The bridge deposits of the operation's sender from the block its
/// request recorded, read until `deadline` (`None`: until they are
/// read); `None` when the time ran out first. A log whose transaction the
/// node does not return right now leaves the list incomplete: it is read
/// again, never judged on.
async fn sender_deposits(
    d: &Deps,
    rec: &OpRecord,
    deadline: Option<Instant>,
) -> Option<Vec<Candidate>> {
    let ui = d.ui.as_ref();
    let head = until(ui, "reading the chain head", deadline, || async {
        d.evm
            .header(BlockTag::Latest)
            .await?
            .map(|b| b.number)
            .ok_or_else(|| anyhow!("no latest block"))
    })
    .await?;
    until(
        ui,
        "reading the deposits of the operation's sender",
        deadline,
        || recovery::candidates(d.evm.as_ref(), rec, rec.params.bridge, head),
    )
    .await
}

/// The answer to a resume of an operation released with `--abandon`
/// before its transaction was known, when no `--tx-hash` names one. No
/// transaction is ever bound to it automatically, so there is nothing to
/// search for: the deposits that look like its request are read once,
/// within `--recovery-window-s`, and listed (possibly none) with the way to
/// name one. Exit 30; the record is left as it was.
async fn released_without_identity(
    p: &DepositParams,
    d: &Deps,
    store: &Store,
    rec: &OpRecord,
) -> CliError {
    let op = &rec.op_id;
    if rec.from.is_none() {
        return damaged(store, op, "no sender");
    }
    let (chain_id, bridge) = (rec.params.chain_id, rec.params.bridge);
    let found = match sender_deposits(d, rec, Instant::now().checked_add(p.recovery_window)).await {
        None => "the chain could not be read for deposits like it".to_string(),
        Some(cands) => {
            let recs = match store.list() {
                Ok(r) => r,
                Err(e) => return after_request(store, op, e),
            };
            // The same rules as the search, claims of other operations
            // included; none of them binds this operation by itself.
            let hashes = match decide(rec, &cands, &claims_of_others(&recs, op, chain_id, bridge)) {
                Binding::Ambiguous {
                    hashes, ..
                } => hashes,
                Binding::Bind(h) => vec![h],
                Binding::NotYet => vec![],
            };
            if hashes.is_empty() {
                "no deposit like it is on chain".to_string()
            } else {
                format!(
                    "deposits like it on chain: {}",
                    hashes
                        .iter()
                        .map(|h| format!("{h:#x}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        },
    };
    err(
        ExitCode::DepositOutcomeUnknown,
        Stage::Deposit,
        op,
        format!(
            "operation {op} was released with --abandon before its transaction was known, so no \
             transaction is bound to it automatically; {found}. Check in the wallet which one is \
             its transaction and continue with `--resume {op} --tx-hash <hash>`"
        ),
    )
}

/// Binds the transaction the user named with `--tx-hash`. It must be a
/// successful bridge deposit from the operation's sender, made from the
/// block its request recorded, that no other operation has claimed and that
/// no other operation whose outcome is unknown could take by its own rules;
/// the nonce rules and the uniqueness rule of the search are skipped. The
/// chain is read first; the claims are checked and the binding written
/// under the directory lock. A refusal leaves the record as it was, with
/// the exit of an outcome still unknown.
async fn bind_explicit(d: &Deps, store: &Store, rec: &mut OpRecord, h: B256) -> CliResult<()> {
    let op = rec.op_id.clone();
    let refused = |why: String| {
        err(
            ExitCode::DepositOutcomeUnknown,
            Stage::Deposit,
            &op,
            format!("--tx-hash {h:#x}: {why}. Operation {op} is left as it was"),
        )
    };
    if !matches!(
        rec.stage,
        OpStage::Requested | OpStage::Signed | OpStage::Abandoned
    ) {
        // Confirmed on chain already: only its own transaction is accepted.
        return match rec.tx {
            Some(t) if t.tx_hash == h => Ok(()),
            _ => Err(after_request(store, &op, CliError::Preflight {
                reason: format!(
                    "--tx-hash {h:#x}: operation {op} is past its confirmation on chain, bound to \
                     {}",
                    rec.tx
                        .map(|t| format!("{:#x}", t.tx_hash))
                        .unwrap_or_else(|| "its transaction".into())
                ),
                source: None,
            })),
        };
    }
    if rec.from.is_none() {
        return Err(damaged(store, &op, "no sender"));
    }
    let view = rec.clone();
    let Some(cands) = sender_deposits(d, &view, None).await else {
        return Err(refused("the chain could not be read".into()));
    };
    let Some(c) = cands.into_iter().find(|c| c.tx_hash == h) else {
        return Err(refused(format!(
            "it is no Deposit to bridge {} from {} made since block {}",
            rec.params.bridge,
            rec.from
                .map(|f| f.to_string())
                .unwrap_or_else(|| "the sender".into()),
            rec.request.as_ref().map(|q| q.from_block).unwrap_or(0)
        )));
    };
    // Claims are read and written under the directory lock.
    let _dir = DirLock::wait(store.dir())
        .await
        .map_err(|e| after_request(store, &op, e))?;
    let recs = store.list().map_err(|e| after_request(store, &op, e))?;
    let (chain_id, bridge) = (rec.params.chain_id, rec.params.bridge);
    let others = claims_of_others(&recs, &op, chain_id, bridge);
    let unresolved: Vec<&OpRecord> = recs
        .iter()
        .filter(|r| r.op_id != op && r.params.chain_id == chain_id && r.params.bridge == bridge)
        .filter(|r| r.is_unresolved())
        .collect();
    check_explicit(rec, &c, &others, &unresolved).map_err(refused)?;
    rec.stage = OpStage::Signed;
    rec.tx = Some(TxClaim {
        tx_hash: h,
        tx_nonce: c.nonce,
    });
    persist(store, rec)
}

/// `--resume`: continues the operation `target` names from its first
/// unfinished step, with the parameters from its record. A credited
/// operation is reported from its record, a failed one answers with its
/// recorded code and message; otherwise the resume checks only what the
/// recorded stage still needs ([`preflight::context_for_resume`]) and
/// drives the operation on. With `tx_hash` the named transaction is bound
/// first ([`bind_explicit`]); without it, an abandoned operation goes back
/// to the unknown outcome it was released in, and the record says so once
/// a transaction is bound.
pub async fn resume(
    p: &DepositParams,
    d: &Deps,
    target: &OpRef,
    tx_hash: Option<B256>,
) -> CliResult<DepositSuccess> {
    let ui = d.ui.as_ref();
    let Opened {
        store,
        op,
        lock,
        mut rec,
    } = match open_for_resume(p, target, ui, &d.current_op).await? {
        Resumable::Finished(s) => return Ok(*s),
        Resumable::Open(o) => *o,
    };
    let board = Board::new(ui);
    board.start(
        StepId::Preflight,
        &format!("resuming operation {op} at {:?}", rec.stage),
    );
    let cx = board.answer(preflight::context_for_resume(p, d, &rec).await)?;
    board.done(StepId::Preflight, "");
    done_earlier(&board, rec.stage);
    let identity = rec.tx.is_some()
        || rec
            .request
            .as_ref()
            .is_some_and(|q| q.wallet_hash.is_some());
    if let Some(h) = tx_hash {
        bind_explicit(d, &store, &mut rec, h).await?;
    } else if rec.stage == OpStage::Abandoned && !identity {
        board.start(StepId::EvmConfirm, "looking for deposits like this one");
        let e = released_without_identity(p, d, &store, &rec).await;
        board.failed(&e);
        return Err(e);
    } else if rec.stage == OpStage::Abandoned {
        // Its transaction, or the hash the wallet answered with, is known:
        // the search binds by them.
        rec.stage = if rec.tx.is_some() {
            OpStage::Signed
        } else {
            OpStage::Requested
        };
    }
    drive(p, d, &store, &mut rec, &cx, None, None, lock).await
}

/// A resume whose chains could not even be set up: `why` is the endpoint
/// that was not given or that its client rejected. What the record answers
/// alone is still answered — a credited operation's summary, a failed
/// one's code. Any other operation may be anywhere between the request and
/// the credit, so `why` takes the exit its stage on disk calls for, never
/// exit 2.
pub async fn resume_without_chains(
    p: &DepositParams,
    target: &OpRef,
    ui: &dyn Ui,
    current_op: &Mutex<Option<String>>,
    why: CliError,
) -> CliResult<DepositSuccess> {
    match open_for_resume(p, target, ui, current_op).await? {
        Resumable::Finished(s) => Ok(*s),
        Resumable::Open(o) => Err(after_request(&o.store, &o.op, why)),
    }
}

/// `--abandon`: releases an operation whose EVM outcome is unknown, after
/// the user checked in the wallet that its transaction does not exist. The
/// operation stops blocking new deposits and becomes `Abandoned`; if its
/// transaction appears after all, `--resume` still picks it up, and it is
/// never again bound by the observed nonce alone. The command line is
/// checked against the record first, and the record changes only after
/// that check.
pub async fn abandon(p: &DepositParams, op: &str, ui: &dyn Ui) -> CliResult<DepositSuccess> {
    let store = Store::open(&p.state_dir)?;
    let op = find_op(p, &store, &OpRef::Op(op.to_string()))?;
    let Some(_lock) = OpLock::try_take(&p.state_dir, &op)? else {
        return Err(CliError::deposit(
            ExitCode::DuplicateRefused,
            Stage::Preflight,
            Some(&op),
            format!(
                "operation {op} is being run by another process; stop it first (nothing was \
                 changed)"
            ),
        ));
    };
    ui.op_id(&op);
    // Read and written under the directory lock, like the claims.
    let _dir = DirLock::wait(&p.state_dir).await?;
    let mut rec = store.load(&op).map_err(|e| unreadable(&op, e))?;
    // Under another profile an abandon would release an operation this
    // command line cannot even see.
    check_flags_against(p, &rec)?;
    match rec.stage {
        OpStage::Requested | OpStage::Signed => {
            rec.stage = OpStage::Abandoned;
            rec.abandoned_ever = true;
            persist(&store, &mut rec)?;
        },
        OpStage::Abandoned => {},
        other => {
            return Err(CliError::Preflight {
                reason: format!(
                    "operation {op} is in stage {other:?}; only an operation whose outcome on the \
                     EVM chain is unknown can be abandoned (nothing was changed)"
                ),
                source: None,
            })
        },
    }
    ui.warn(&format!(
        "operation {op} released. If its transaction appears after all, `ackinacki-bridge deposit \
         --resume {op}` still picks it up"
    ));
    Ok(DepositSuccess {
        op_id: Some(op.clone()),
        dry_run: false,
        network: Network::from_chain_id(rec.params.chain_id)
            .map(Network::arg)
            .unwrap_or_default(),
        chain_id: rec.params.chain_id,
        amount: UsdcAmount(u128::from(rec.params.amount_units))
            .display_with_decimals(rec.token_decimals.unwrap_or(6)),
        to: rec.params.to.clone(),
        deposit: rec.tx.map(|t| {
            json!({
                "tx_hash": format!("{:#x}", t.tx_hash),
                "deposit_id": null,
            })
        }),
        anchor: None,
        tx: Some(json!({ "token_id": rec.token_id })),
        confirmation: None,
        balance: None,
        abandoned: true,
        finalize: None,
    })
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use alloy_primitives::{Address, Bytes, B256};
    use async_trait::async_trait;
    use serde_json::json;
    use tokio::sync::Notify;

    use super::*;
    use crate::{
        deposit::{
            args::{OpRef, RunMode},
            locks::DirLock,
            preflight::Polls,
            store::{FailReason, OpParams, OpRecord, OpStage, RequestInfo, TxClaim},
            testkit::*,
            ui::{RecordingUi, Ui, UiEvent},
            wallet::{TxRequest, Wallet, WalletError, WalletKind},
        },
        errors::ExitCode,
    };

    /// The world's command line and dependencies with polls short enough
    /// for the real clock.
    fn on_the_real_clock(w: &World) -> (DepositParams, Deps) {
        let p = w.params(RunMode::Fresh);
        let mut d = w.deps();
        let fast = Duration::from_millis(10);
        d.polls = Polls {
            evm: fast,
            anchor: fast,
            credit: fast,
            wallet: fast,
        };
        (p, d)
    }

    /// A wallet whose pairing never completes.
    struct NeverPairs;

    #[async_trait]
    impl Wallet for NeverPairs {
        fn kind(&self) -> WalletKind {
            WalletKind::WalletConnect
        }

        async fn connect(&mut self, _: &dyn Ui) -> Result<Address, WalletError> {
            Err(WalletError::Timeout)
        }

        async fn personal_sign(&mut self, _: Address, _: &str) -> Result<Bytes, WalletError> {
            Err(WalletError::Timeout)
        }

        async fn capabilities(&mut self, _: Address) -> Option<serde_json::Value> {
            None
        }

        async fn send_transaction(
            &mut self,
            _: &dyn Ui,
            _: &TxRequest,
        ) -> Result<B256, WalletError> {
            Err(WalletError::Timeout)
        }

        async fn close(&mut self) {}
    }

    /// [`FakeWallet`], counting how often its session is closed.
    struct Counted {
        inner: FakeWallet,
        closed: u32,
        /// Closing the session never finishes, as with a relay that does
        /// not answer.
        hang_on_close: bool,
    }

    #[async_trait]
    impl Wallet for Counted {
        fn kind(&self) -> WalletKind {
            self.inner.kind()
        }

        async fn connect(&mut self, ui: &dyn Ui) -> Result<Address, WalletError> {
            self.inner.connect(ui).await
        }

        async fn personal_sign(&mut self, a: Address, m: &str) -> Result<Bytes, WalletError> {
            self.inner.personal_sign(a, m).await
        }

        async fn capabilities(&mut self, a: Address) -> Option<serde_json::Value> {
            self.inner.capabilities(a).await
        }

        async fn send_transaction(
            &mut self,
            ui: &dyn Ui,
            tx: &TxRequest,
        ) -> Result<B256, WalletError> {
            self.inner.send_transaction(ui, tx).await
        }

        async fn close(&mut self) {
            self.closed += 1;
            if self.hang_on_close {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The world's wallet, taken out of it and counted; the world keeps a
    /// wallet for the same account.
    fn counted(w: &mut World) -> Counted {
        let account = w.wallet.account;
        let inner = std::mem::replace(&mut w.wallet, FakeWallet::eoa());
        w.wallet.account = account;
        Counted {
            inner,
            closed: 0,
            hang_on_close: false,
        }
    }

    /// What the run would answer if SIGINT arrived now.
    fn interrupted_now(p: &DepositParams, d: &Deps) -> CliResult<DepositSuccess> {
        let op = d
            .current_op
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        signals::interrupted(signals::Signal::Int, &p.state_dir, op)
    }

    fn record(store: &Store, stage: OpStage) -> OpRecord {
        let mut rec = OpRecord::new(
            Store::new_op_id(),
            OpParams {
                chain_id: 11_155_111,
                bridge: W_BRIDGE,
                to: World::target().extended(),
                amount_units: W_AMOUNT,
                token: alloy_primitives::Address::repeat_byte(0x7c),
                an_bridge: hex::encode(W_BRIDGE_ACC),
                an_network: "http://gql.invalid:80".into(),
            },
            hex::encode(crate::deposit::identity::EXPECTED_VOUCHER_CODE_HASH),
        );
        rec.from = Some(Address::repeat_byte(0xb5));
        if stage != OpStage::Reserved {
            rec.request = Some(RequestInfo {
                nonce_before: 7,
                from_block: 800,
                calldata: crate::deposit::evm::deposit_calldata(
                    alloy_primitives::Address::repeat_byte(0x7c),
                    W_AMOUNT,
                    B256::from(W_ACC),
                ),
                wallet_hash: None,
            });
            rec.tx = Some(TxClaim {
                tx_hash: B256::repeat_byte(0x55),
                tx_nonce: 7,
            });
        }
        if matches!(
            stage,
            OpStage::Confirmed | OpStage::Anchored | OpStage::Proved
        ) {
            rec.deposit = Some(DepositInfo {
                deposit_id: alloy_primitives::U256::from(6),
                block_number: 900,
                block_hash: B256::repeat_byte(0x90),
                block_log_index: 41,
                receipt_log_index: 1,
                voucher_account: "ab".repeat(32),
            });
        }
        rec.stage = stage;
        store.write(&mut rec).unwrap();
        rec
    }

    #[tokio::test]
    async fn the_happy_path_ends_credited_with_exit_0() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(2);
        w.credit_chain_for_mined_deposit();
        let (p, d) = on_the_real_clock(&w);
        let s = run_with(&p, &d, &mut w.wallet).await.unwrap();
        assert!(s.confirmation.is_some());
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(s.op_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(rec.stage, OpStage::Credited);
        assert_eq!(w.witness_builds(), 1);
        // The world shows DepositFinalized from the start: only the count
        // tells that step 8 really sent.
        assert_eq!(*w.an.sent.lock().unwrap(), 1, "finalizeDeposit was sent");
        assert_eq!(*d.current_op.lock().unwrap(), s.op_id);
        // An interrupt after the credit answers with the summary: exit 0.
        let now = interrupted_now(&p, &d).unwrap();
        assert_eq!(now.op_id, s.op_id);
        assert!(now.confirmation.is_some());
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["network"], "sepolia", "the value --network takes");
        assert_eq!(j["chain_id"], 11_155_111);
        assert_eq!(j["deposit"]["tx_hash"], format!("{h:#x}"));
        assert_eq!(j["anchor"]["writer"], "owner");
        assert_eq!(j["tx"]["type"], 2);
        assert_eq!(j["tx"]["calldata_len"], 100);
        assert_eq!(j["confirmation"]["confirm_tx"], "btx");
        assert_eq!(j["confirmation"]["delivery_tx"], "rtx");
        assert_eq!(j["confirmation"]["via_events"], false);
        assert!(DirLock::try_take(&p.state_dir).unwrap().is_some());
    }

    /// The happy path's world, its approve in block 899, on a node that
    /// lags behind the one that served the approve's receipt as `lag` sets
    /// up; the run's result and the record it left.
    async fn after_an_approve_on_a_lagging_node(
        lag: impl FnOnce(&World),
    ) -> (CliResult<DepositSuccess>, Option<OpRecord>) {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(2);
        w.credit_chain_for_mined_deposit();
        lag(&w);
        let (p, d) = on_the_real_clock(&w);
        let r = run_with(&p, &d, &mut w.wallet).await;
        let op = d.current_op.lock().unwrap().clone();
        let rec = op.and_then(|op| Store::open(&p.state_dir).unwrap().load(&op).ok());
        (r, rec)
    }

    #[tokio::test]
    async fn the_deposit_is_estimated_at_the_block_of_the_approve() {
        // Behind the approve, the node estimates deposit() as a call that
        // would revert for want of an allowance.
        let (r, rec) = after_an_approve_on_a_lagging_node(|w| {
            w.evm
                .stale_estimate_reverts
                .lock()
                .unwrap()
                .insert(W_BRIDGE, "ERC20: insufficient allowance".into());
        })
        .await;
        let s = r.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(rec.unwrap().stage, OpStage::Credited);
    }

    #[tokio::test]
    async fn the_deposit_nonce_counts_the_approve_a_lagging_node_misses() {
        // The approve took nonce 6 in block 899; a node behind it still
        // counts 6 transactions, pending ones included.
        let (r, rec) = after_an_approve_on_a_lagging_node(|w| {
            let from = w.wallet.account;
            w.evm.counts.lock().unwrap().insert((from, "pending"), 6);
            // Counted at the approve's block itself; any other block here
            // counts as the lagging node does.
            w.evm.counts_at.lock().unwrap().insert((from, 899), 7);
        })
        .await;
        r.unwrap();
        assert_eq!(rec.unwrap().request.unwrap().nonce_before, 7);
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_run_while_the_first_holds_the_directory_is_exit_3() {
        let w = World::healthy();
        let p = w.params(RunMode::Fresh);
        let _first = crate::deposit::locks::DirLock::try_take(&p.state_dir)
            .unwrap()
            .unwrap();
        let mut wallet = FakeWallet::eoa();
        let d = w.deps();
        let e = run_with(&p, &d, &mut wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DuplicateRefused);
        assert!(
            wallet.sent.is_empty(),
            "the second run never reached the wallet"
        );
        assert_eq!(
            *d.current_op.lock().unwrap(),
            None,
            "no operation was created"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_killed_after_requested_blocks_the_same_sender() {
        let mut w = World::healthy();
        let from = w.wallet.account;
        w.left_requested_operation_from(from);
        let p = w.params_with_other_amount(RunMode::Fresh);
        let d = w.deps();
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DuplicateRefused);
        assert!(e.to_string().contains("--resume"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_reverted_deposit_is_exit_22_and_frees_the_directory() {
        let mut w = World::healthy();
        let h = w.reverted_deposit_finalized(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        let p = w.params(RunMode::Fresh);
        let d = w.deps();
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositReverted);
        assert!(
            e.to_string().contains("InvalidAmount"),
            "names the likely causes: {e}"
        );
        assert!(
            e.to_string().contains("BridgePaused"),
            "a pause after the last check is one of them: {e}"
        );
        assert!(crate::deposit::locks::DirLock::try_take(&p.state_dir)
            .unwrap()
            .is_some());
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.failure.unwrap().reason, FailReason::Reverted);
        // The operation is closed: an interrupt now answers with the verdict,
        // neither --resume nor "nothing was sent".
        let now = interrupted_now(&p, &d).unwrap_err();
        assert_eq!(now.exit_code(), ExitCode::DepositReverted, "{now}");
        assert!(now.to_string().contains("reverted"), "{now}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_interrupt_while_the_wallet_closes_after_a_verdict_answers_with_the_verdict() {
        // A deposit the bridge cannot finalize is closed as exit 35; then the
        // wallet session takes forever to close, and the run is interrupted
        // meanwhile.
        let mut w = World::healthy();
        let h = w.mined_deposit_out_of_reach(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        let mut wallet = counted(&mut w);
        wallet.hang_on_close = true;
        let p = w.params(RunMode::Fresh);
        let d = w.deps();
        tokio::select! {
            r = run_with(&p, &d, &mut wallet) => panic!("the session never closes: {r:?}"),
            () = tokio::time::sleep(Duration::from_secs(24 * 3600)) => {},
        }
        assert_eq!(wallet.closed, 1, "interrupted while closing the session");
        let now = interrupted_now(&p, &d).unwrap_err();
        assert_eq!(now.exit_code(), ExitCode::DepositUnprovable, "{now}");
        let m = now.to_string();
        assert!(m.contains("Give the bridge operator:"), "{m}");
        assert!(!m.contains("nothing was sent"), "{m}");
        assert!(!m.contains("--resume"), "{m}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_out_of_the_bridges_reach_is_exit_35_with_what_to_give_the_operator() {
        let mut w = World::healthy();
        let h = w.mined_deposit_out_of_reach(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        let p = w.params(RunMode::Fresh);
        let d = w.deps();
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable);
        let msg = e.to_string();
        assert!(
            msg.contains(&format!("{h:#x}"))
                && msg.contains("depositId")
                && msg.contains("operator"),
            "{msg}"
        );
    }

    #[test]
    fn the_operator_line_lists_every_deposit_of_the_transaction() {
        let from = Address::repeat_byte(0xb5);
        let b = header(900, 0x90);
        let one = deposit_log(
            W_BRIDGE,
            U256::from(5),
            from,
            1,
            B256::repeat_byte(1),
            Some(0),
        );
        let elsewhere = deposit_log(
            Address::repeat_byte(9),
            U256::from(9),
            from,
            9,
            B256::ZERO,
            Some(1),
        );
        let two = deposit_log(
            W_BRIDGE,
            U256::from(6),
            from,
            2,
            B256::repeat_byte(2),
            Some(2),
        );
        let r = deposit_receipt(B256::ZERO, &b, true, vec![one, elsewhere, two]);
        assert_eq!(
            deposited(Some(&r), W_BRIDGE),
            format!(
                "deposited: depositId 5, 1 base units to account {:#x}; depositId 6, 2 base units \
                 to account {:#x}",
                B256::repeat_byte(1),
                B256::repeat_byte(2)
            )
        );
        let none = deposit_receipt(B256::ZERO, &b, false, vec![]);
        assert_eq!(deposited(Some(&none), W_BRIDGE), "deposited: nothing");
        assert_eq!(
            deposited(None, W_BRIDGE),
            "deposited: unknown, the receipt could not be read"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_operator_is_given_what_was_deposited_not_what_was_requested() {
        let mut w = World::healthy();
        let h = w.mined_deposit_of_amount(7, W_AMOUNT / 2);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        let p = w.params(RunMode::Fresh);
        let d = w.deps();
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable, "{e}");
        let m = e.to_string();
        let (_, line) = m.split_once("Give the bridge operator: ").expect(&m);
        let deposited = format!(
            "deposited: depositId 6, {} base units to account {:#x}",
            W_AMOUNT / 2,
            B256::from(W_ACC)
        );
        assert!(line.contains(&deposited), "{line}");
        assert!(line.contains(&format!("{h:#x}")), "{line}");
        assert!(
            !line.contains(&W_AMOUNT.to_string()),
            "the requested amount is not what the operator acts on: {line}"
        );
    }

    #[tokio::test]
    async fn a_reorg_during_the_anchor_wait_updates_the_deposit_and_goes_on() {
        let mut w = World::healthy();
        // The directory lock is let go at the confirmation and taken again
        // after the reorg.
        let _relocking = crate::test_forks::relocking();
        let h = w.mined_deposit(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.reorg_after_confirmation(h, 2); // new block, depositId 8; only the
                                          // new block gets anchored
        w.credit_chain_for_mined_deposit();
        let (p, d) = on_the_real_clock(&w);
        let s = run_with(&p, &d, &mut w.wallet).await.unwrap();
        assert_eq!(s.deposit.unwrap()["deposit_id"], "8");
    }

    #[tokio::test(start_paused = true)]
    async fn a_bound_search_does_not_outlive_the_recovery_window() {
        // The search finds the transaction, then the node stops showing it.
        // The claim is written from what the search read; nothing waits for
        // the node again past the window.
        let mut w = World::healthy();
        let op = w.left_requested_operation_from(w.wallet.account);
        w.mined_deposit(7);
        *w.evm.vanish_tx_after.lock().unwrap() = Some(1); // the search's one
                                                          // read, then gone
        let p = w.params(RunMode::Fresh);
        let store = Store::open(&p.state_dir).unwrap();
        let mut rec = store.load(&op).unwrap();
        let t0 = tokio::time::Instant::now();
        let claim = tokio::time::timeout(
            Duration::from_secs(3600),
            bind_by_search(
                &w.deps(),
                &store,
                &mut rec,
                Some(Duration::from_secs(1)),
                false,
            ),
        )
        .await
        .expect("the window must end the search")
        .unwrap();
        assert_eq!(claim.tx_nonce, 7);
        assert!(t0.elapsed() <= Duration::from_secs(1), "{:?}", t0.elapsed());
        assert_eq!(store.load(&op).unwrap().stage, OpStage::Signed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wallet_hash_the_node_never_shows_is_exit_30_within_the_recovery_window() {
        let mut w = World::healthy();
        let from = w.wallet.account;
        w.evm.counts.lock().unwrap().insert((from, "pending"), 7);
        let a = w.approve_hash();
        let h = B256::repeat_byte(0x77); // never on chain
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        let p = w.params(RunMode::Fresh);
        let d = w.deps();
        let t0 = tokio::time::Instant::now();
        let e = tokio::time::timeout(Duration::from_secs(3600), run_with(&p, &d, &mut w.wallet))
            .await
            .expect("--recovery-window-s must end the run")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositOutcomeUnknown, "{e}");
        assert!(
            t0.elapsed() <= p.recovery_window + Duration::from_secs(1),
            "{:?}",
            t0.elapsed()
        );
        let op = e.op_id().unwrap().to_string();
        assert!(e.to_string().contains(&format!("--resume {op}")), "{e}");
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Requested);
        assert_eq!(rec.request.unwrap().wallet_hash, Some(h));
        assert!(
            DirLock::try_take(&p.state_dir).unwrap().is_some(),
            "the directory lock is let go"
        );
    }

    #[test]
    fn nothing_in_the_deposit_driver_aborts() {
        let run = crate::source_guard::production_source("run.rs", include_str!("run.rs"));
        for bad in ["unimplemented!", "todo!", "panic!(", ".unwrap()"] {
            assert!(
                !run.contains(bad),
                "{bad} in the deposit driver: refuse with an exit code instead"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_wallet_that_never_pairs_is_exit_20_and_a_failed_pairing() {
        let w = World::healthy();
        let p = w.params(RunMode::Fresh);
        let d = w.deps();
        let f = run_fresh(&p, &d, &mut NeverPairs).await.unwrap_err();
        assert_eq!(f.error.exit_code(), ExitCode::WalletFailed);
        assert!(f.pairing_failed, "--qr-mode both may offer EIP-681 now");
        let op = f.error.op_id().unwrap().to_string();
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Failed);
        assert_eq!(rec.failure.unwrap().reason, FailReason::Refused);
        // An interrupt now answers as the run does.
        let now = interrupted_now(&p, &d).unwrap_err();
        assert_eq!(now.exit_code(), ExitCode::WalletFailed, "{now}");
        assert!(now.to_string().contains("did not pair"), "{now}");
        assert!(DirLock::try_take(&p.state_dir).unwrap().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_rejected_in_the_wallet_is_not_a_failed_pairing() {
        let mut w = World::healthy();
        w.mined_deposit(7); // the sender's nonce as the node shows it
        let a = w.approve_hash();
        w.wallet
            .send_results
            .extend([Ok(a), Err(WalletError::Rejected)]);
        let p = w.params(RunMode::Fresh);
        let d = w.deps();
        let f = run_fresh(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(f.error.exit_code(), ExitCode::WalletFailed);
        assert!(
            !f.pairing_failed,
            "the wallet paired and said no: EIP-681 must not ask again"
        );
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(f.error.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.failure.unwrap().reason, FailReason::Rejected);
        // Closed as rejected before the wallet session is closed: an
        // interrupt during that close answers as the run does.
        let now = interrupted_now(&p, &d).unwrap_err();
        assert_eq!(now.exit_code(), ExitCode::WalletFailed, "{now}");
        assert!(now.to_string().contains("rejected in the wallet"), "{now}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_wallet_session_is_closed_after_the_confirmation_and_on_every_way_out() {
        // Closed when the deposit leaves step 5, here with a verdict.
        let mut w = World::healthy();
        let h = w.reverted_deposit_finalized(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        let mut wallet = counted(&mut w);
        let p = w.params(RunMode::Fresh);
        run_with(&p, &w.deps(), &mut wallet).await.unwrap_err();
        assert_eq!(wallet.closed, 1);

        // Closed on a refusal after the pairing.
        let mut w = World::healthy();
        w.left_requested_operation_from(w.wallet.account);
        let mut wallet = counted(&mut w);
        let p = w.params_with_other_amount(RunMode::Fresh);
        let e = run_with(&p, &w.deps(), &mut wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DuplicateRefused);
        assert_eq!(wallet.closed, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_bridge_paused_after_the_grace_period_is_waited_for_not_proven() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(0);
        // Preflight, then the anchor wait: not paused. The check before the
        // proof: paused, and it stays so.
        w.an.getter(W_BRIDGE_ACC, "isPaused", vec![
            json!({ "value0": false }),
            json!({ "value0": false }),
            json!({ "value0": true }),
        ]);
        let mut p = w.params(RunMode::Fresh);
        p.anchor_timeout = Some(Duration::from_secs(600));
        let d = w.deps();
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::AnWaitTimeout, "{e}");
        assert_eq!(
            w.witness_builds(),
            0,
            "nothing is proven while the bridge is paused"
        );
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.stage, OpStage::Confirmed);
    }

    #[tokio::test]
    async fn a_proof_that_fails_leaves_the_operation_anchored_for_resume() {
        let mut w = World::healthy();
        // The RPC fails the receipt proof's reads: the run does not close
        // the operation.
        let h = w.mined_deposit(7);
        w.evm
            .witness_errors
            .lock()
            .unwrap()
            .push_back(crate::deposit::evm::WitnessError::Retry(
                "connection refused".into(),
            ));
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(0);
        let (p, d) = on_the_real_clock(&w);
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositProofFailed, "{e}");
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.stage, OpStage::Anchored);
    }

    #[tokio::test]
    async fn a_receipt_proof_over_the_gas_credit_closes_at_exit_35() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        // Thirty proof nodes of a thousand bytes: over the gas credit, and
        // short enough for a wallet's message.
        w.evm
            .witnesses
            .lock()
            .unwrap()
            .get_mut(&h)
            .unwrap()
            .receipt_proof = vec![Bytes::from(vec![0u8; 1000]); 30];
        {
            let witnesses = w.evm.witnesses.lock().unwrap();
            assert_eq!(witnesses[&h].gas_path(), deposit_receipt::GasPath::Wallet);
            assert_eq!(witnesses[&h].check_payload_size(), Ok(()));
        }
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(0);
        let (p, d) = on_the_real_clock(&w);
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable, "{e}");
        let m = e.to_string();
        assert!(m.contains("before the bridge accepts it"), "{m}");
        assert!(m.contains("deposit-relayer prove-one"), "{m}");
        assert!(m.contains("finalize-one --an-wallet"), "{m}");
        assert!(!m.contains("mint"), "{m}");
        assert!(m.contains("Give the bridge operator:"), "{m}");
        assert!(!m.contains("--resume"), "{m}");
        assert_eq!(*w.an.sent.lock().unwrap(), 0, "nothing was finalized");
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.stage, OpStage::Failed);
        // A resume answers from the record and proves nothing again.
        let target = OpRef::Op(e.op_id().unwrap().to_string());
        let (p, d) = resuming_on_the_real_clock(&w, &target);
        let again = resume(&p, &d, &target, None).await.unwrap_err();
        assert_eq!(again.exit_code(), ExitCode::DepositUnprovable, "{again}");
        assert_eq!(w.witness_builds(), 1, "not built again");
    }

    /// A proof of 100 KiB is within a wallet's gas and longer than any message
    /// a node takes: the run closes it as one no message can finalize, and does
    /// not send the user to a wallet that would refuse the same proof.
    #[tokio::test]
    async fn a_receipt_proof_too_long_for_any_message_closes_at_exit_35_without_naming_a_wallet() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        w.evm
            .witnesses
            .lock()
            .unwrap()
            .get_mut(&h)
            .unwrap()
            .receipt_proof = vec![Bytes::from(vec![0u8; 100 * 1024])];
        assert_eq!(
            w.evm.witnesses.lock().unwrap()[&h].gas_path(),
            deposit_receipt::GasPath::Wallet
        );
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(0);
        let (p, d) = on_the_real_clock(&w);
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable, "{e}");
        let m = e.to_string();
        assert!(m.contains("no message can finalize it"), "{m}");
        assert!(m.contains("characters in base64"), "{m}");
        assert!(!m.contains("finalize-one"), "{m}");
        assert!(!m.contains("mint"), "{m}");
        assert_eq!(*w.an.sent.lock().unwrap(), 0, "nothing was finalized");
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.stage, OpStage::Failed);
    }

    #[tokio::test]
    async fn an_external_message_too_long_for_one_request_closes_at_exit_35() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        // Within the gas credit, so the proof is built and sent; the node
        // would refuse the encoded message.
        assert_eq!(
            w.evm.witnesses.lock().unwrap()[&h].gas_path(),
            deposit_receipt::GasPath::External
        );
        w.an.sends
            .lock()
            .unwrap()
            .push_back(crate::deposit::refusals::FinalizeSend::TooLarge {
                reason: "the message is 70000 characters in base64".into(),
            });
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(0);
        let (p, d) = on_the_real_clock(&w);
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable, "{e}");
        let m = e.to_string();
        assert!(m.contains("no message can finalize it"), "{m}");
        assert!(m.contains("in base64"), "{m}");
        assert!(m.contains("Give the bridge operator:"), "{m}");
        assert!(!m.contains("mint"), "{m}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1, "the one attempt");
        // Nothing left the process: the record is closed and counts no send.
        let op = e.op_id().unwrap().to_string();
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Failed);
        assert!(rec.finalize.is_none(), "{:?}", rec.finalize);
        // A later failure of the operation is not a send that may have
        // executed.
        let later = in_doubt(
            &rec,
            err(ExitCode::AnWaitTimeout, Stage::Anchor, &op, "late"),
        );
        assert_eq!(later.exit_code(), ExitCode::AnWaitTimeout, "{later}");
        // A resume answers from the record: nothing built, encoded or sent.
        let target = OpRef::Op(op);
        let (p, d) = resuming_on_the_real_clock(&w, &target);
        let again = resume(&p, &d, &target, None).await.unwrap_err();
        assert_eq!(again.exit_code(), ExitCode::DepositUnprovable, "{again}");
        assert_eq!(w.witness_builds(), 1, "not built again");
        assert_eq!(*w.an.sent.lock().unwrap(), 1, "not sent again");
    }

    #[tokio::test]
    async fn a_receipt_proof_that_failed_is_built_on_resume_and_its_refusal_is_exit_33() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        w.evm
            .witness_errors
            .lock()
            .unwrap()
            .push_back(crate::deposit::evm::WitnessError::Retry(
                "the receipts of block 0x90 do not rebuild its receiptsRoot".into(),
            ));
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(0);
        let (p, d) = on_the_real_clock(&w);
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositProofFailed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 0, "nothing was finalized");
        assert_eq!(w.witness_builds(), 1);
        // The RPC answers now; the resume builds the receipt proof before it
        // sends, and the bridge's answer to that send ends it.
        w.an.sends
            .lock()
            .unwrap()
            .push_back(crate::deposit::refusals::FinalizeSend::Rejected {
                exit_code: Some(302),
                message: "receipt proof rejected".into(),
            });
        let target = OpRef::Op(e.op_id().unwrap().to_string());
        let (p, d) = resuming_on_the_real_clock(&w, &target);
        let e = resume(&p, &d, &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::FinalizeRefused, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        assert_eq!(w.witness_builds(), 2, "the receipt proof sent is a new one");
    }

    #[tokio::test]
    async fn an_anchor_lost_at_the_send_that_does_not_come_back_is_exit_31() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        let block = w.mined.as_ref().unwrap().block.hash;
        // Accepted for the wait, gone for good when the send hits 224.
        w.an.accepted_seq
            .lock()
            .unwrap()
            .insert(block, Script::new([true, false]));
        w.first_finalize_hits_224();
        let (mut p, d) = on_the_real_clock(&w);
        p.anchor_timeout = Some(Duration::from_millis(500));
        let e = run_with(&p, &d, &mut w.wallet).await.unwrap_err();
        // The bridge answered the one send with 224: it ran nothing, and no
        // other send is out.
        assert_eq!(e.exit_code(), ExitCode::AnWaitTimeout, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.stage, OpStage::Finalizing);
        let f = rec.finalize.unwrap();
        assert_eq!((f.sends, f.settled_sends, f.accepted), (1, 1, false));
    }

    #[tokio::test]
    async fn an_anchor_lost_after_a_send_without_an_answer_is_exit_34() {
        let mut w = World::healthy();
        // An earlier run's send got no answer; this run's send hits 224, and
        // the block does not come back.
        let op = w.finalizing_operation();
        let block = w.mined.as_ref().unwrap().block.hash;
        w.an.accepted_seq
            .lock()
            .unwrap()
            .insert(block, Script::new([false]));
        w.first_finalize_hits_224();
        let target = OpRef::Op(op.clone());
        let (mut p, d) = resuming_on_the_real_clock(&w, &target);
        p.anchor_timeout = Some(Duration::from_millis(500));
        let e = resume(&p, &d, &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("may have executed"), "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_timeout_after_a_224_is_exit_34_only_while_a_send_may_have_executed() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        let mut rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        let after = |rec: &OpRecord| {
            let late = err(ExitCode::AnWaitTimeout, Stage::Finalize, &op, "late");
            in_doubt(rec, late).exit_code()
        };
        for (sends, settled_sends, accepted, exit) in [
            (1, 1, false, ExitCode::AnWaitTimeout),
            (3, 3, false, ExitCode::AnWaitTimeout),
            (2, 1, false, ExitCode::CreditUnconfirmed),
            (1, 1, true, ExitCode::CreditUnconfirmed),
        ] {
            let f = rec.finalize.as_mut().unwrap();
            (f.sends, f.settled_sends, f.accepted) = (sends, settled_sends, accepted);
            assert_eq!(after(&rec), exit, "{sends} {settled_sends} {accepted}");
        }
        // A record that says Finalizing and nothing about its sends.
        rec.finalize = None;
        assert_eq!(after(&rec), ExitCode::CreditUnconfirmed);
    }

    // ---- steps 6 to 9 against the scripted Acki Nacki node ----

    /// A deposit that goes all the way — approved, mined, anchored at once,
    /// credited — with `setup` applied to its world, run on the real clock.
    /// The world, the result and what the run showed.
    async fn happy_world(
        setup: impl FnOnce(&mut World),
    ) -> (World, CliResult<DepositSuccess>, Arc<RecordingUi>) {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(h)]);
        w.anchor_after(0);
        w.credit_chain_for_mined_deposit();
        setup(&mut w);
        let ui = Arc::new(RecordingUi::new(true));
        let (p, mut d) = on_the_real_clock(&w);
        d.ui = ui.clone();
        let r = run_with(&p, &d, &mut w.wallet).await;
        (w, r, ui)
    }

    #[tokio::test]
    async fn a_pause_and_a_withdrawn_anchor_during_the_wait_are_waited_out() {
        let (w, r, ui) = happy_world(|w| w.anchor_flapping_while_paused()).await;
        let s = r.unwrap();
        assert!(s.confirmation.is_some());
        // Both are waited out before the proof, in the order they came.
        let events = ui.events();
        let at = |f: &dyn Fn(&UiEvent) -> bool| events.iter().position(f);
        let paused = at(&|e| matches!(e, UiEvent::Status(s) if s.contains("paused")));
        let lost = at(&|e| matches!(e, UiEvent::Warn(s) if s.contains("no longer accepts")));
        let proving = at(&|e| matches!(e, UiEvent::Step(StepId::Prove, StepState::Running, _)));
        assert!(
            matches!((paused, lost, proving), (Some(a), Some(b), Some(c)) if a < b && b < c),
            "{events:#?}"
        );
        assert_eq!(w.witness_builds(), 1);
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_224_at_finalize_goes_back_to_the_anchor_and_reuses_the_proof() {
        let (w, r, ui) = happy_world(|w| w.first_finalize_hits_224()).await;
        r.unwrap();
        let warned = ui
            .warnings()
            .into_iter()
            .find(|s| s.contains("no longer accepts"));
        let Some(warned) = warned else {
            panic!("{:#?}", ui.events())
        };
        // The same causes as an anchor lost during the wait.
        for cause in [
            "(224)",
            "the owner withdrew the anchor",
            "an updateCode of the bridge wiped all anchors",
            "a light-client anchor older than a year expired",
        ] {
            assert!(warned.contains(cause), "{cause}: {warned}");
        }
        assert_eq!(
            w.witness_builds(),
            1,
            "the receipt proof for the same block is reused"
        );
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
    }

    #[test]
    fn the_summary_says_sent_only_for_a_send_of_this_operation_that_was_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut rec = record(&store, OpStage::Proved);
        rec.credit = Some(crate::deposit::store::CreditInfo {
            confirm_tx: "c".into(),
            delivery_tx: "d".into(),
            via_events: false,
        });
        for (accepted, expected) in [(false, "already_finalized"), (true, "sent")] {
            rec.finalize = Some(crate::deposit::store::FinalizeInfo {
                voucher_code_hash: "bd44".into(),
                voucher_account: String::new(),
                sends: 2,
                accepted,
                refused_txs: vec![],
                settled_sends: 0,
                accepted_txs: vec![],
                accepted_untraced: false,
            });
            assert_eq!(summary(&rec, None, (None, None)).finalize, Some(expected));
        }
    }

    #[tokio::test]
    async fn deposit_proof_of_a_finalized_deposit_whose_proof_cannot_be_built_still_succeeds() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        w.anchor_after(0);
        w.credit_chain_for_mined_deposit();
        w.voucher_deployed();
        w.evm
            .witness_errors
            .lock()
            .unwrap()
            .push_back(WitnessError::Retry("the RPC lost the block".into()));
        let (mut p, d) = on_the_real_clock(&w);
        p.mode = RunMode::Proof {
            tx_hash: h,
        };
        let s = run_proof(&p, &d, h).await.unwrap();
        assert_eq!(s.finalize, Some("already_finalized"), "{s:?}");
        assert!(s.confirmation.is_some());
        assert_eq!(w.witness_builds(), 1);
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
    }

    /// `deposit proof --tx-hash` of a deposit the relayer finalized: an
    /// operation is created from the receipt, the proof is built, nothing is
    /// sent, and the run ends in success, `already_finalized`. A second run
    /// for the same transaction continues that operation: it is credited,
    /// and answers from its record.
    #[tokio::test]
    async fn deposit_proof_of_a_finalized_deposit_builds_the_proof_and_sends_none() {
        let mut w = World::healthy();
        let h = w.mined_deposit(7);
        w.anchor_after(0);
        w.credit_chain_for_mined_deposit();
        w.voucher_deployed();
        let (mut p, d) = on_the_real_clock(&w);
        p.mode = RunMode::Proof {
            tx_hash: h,
        };
        let s = run_proof(&p, &d, h).await.unwrap();
        assert_eq!(s.finalize, Some("already_finalized"), "{s:?}");
        assert!(s.confirmation.is_some());
        assert_eq!(w.witness_builds(), 1);
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        let again = run_proof(&p, &d, h).await.unwrap();
        assert_eq!(again.op_id, s.op_id, "the same operation goes on");
        assert_eq!(again.finalize, Some("already_finalized"));
        assert_eq!(w.witness_builds(), 1, "nothing is proven twice");
    }

    #[tokio::test]
    async fn a_voucher_deployed_during_the_anchor_wait_still_builds_the_proof_and_sends_none() {
        // Deployed before the first poll: the look before the anchor finds
        // it. The proof is built all the same; the send is skipped.
        let (w, r, ui) = happy_world(|w| w.voucher_deployed()).await;
        let s = r.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(
            w.witness_builds(),
            1,
            "the proof is built whoever finalizes"
        );
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        assert!(
            ui.events().iter().any(|e| matches!(
                e,
                UiEvent::Step(StepId::Finalize, StepState::Skipped, why)
                    if why.contains("finalized already")
            )),
            "{:#?}",
            ui.events()
        );
    }

    // ---- two runs at once ----

    /// A wallet whose pairing tells `asked` it was reached, then waits for
    /// `gate` and fails. It counts the pairings it was asked for.
    struct AtTheGate {
        asked: Arc<Notify>,
        gate: Arc<Notify>,
        pairings: u32,
    }

    impl AtTheGate {
        /// One whose gate is open: its pairing fails at once.
        fn open() -> AtTheGate {
            let gate = Arc::new(Notify::new());
            gate.notify_one();
            AtTheGate {
                asked: Arc::new(Notify::new()),
                gate,
                pairings: 0,
            }
        }
    }

    #[async_trait]
    impl Wallet for AtTheGate {
        fn kind(&self) -> WalletKind {
            WalletKind::WalletConnect
        }

        async fn connect(&mut self, _: &dyn Ui) -> Result<Address, WalletError> {
            self.pairings += 1;
            self.asked.notify_one();
            self.gate.notified().await;
            Err(WalletError::Timeout)
        }

        async fn personal_sign(&mut self, _: Address, _: &str) -> Result<Bytes, WalletError> {
            Err(WalletError::Timeout)
        }

        async fn capabilities(&mut self, _: Address) -> Option<serde_json::Value> {
            None
        }

        async fn send_transaction(
            &mut self,
            _: &dyn Ui,
            _: &TxRequest,
        ) -> Result<B256, WalletError> {
            Err(WalletError::Timeout)
        }

        async fn close(&mut self) {}
    }

    #[tokio::test(start_paused = true)]
    async fn of_two_runs_at_once_only_one_reaches_the_wallet_and_the_other_is_exit_3() {
        let w = World::healthy();
        let (asked, gate) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let mut first = AtTheGate {
            asked: asked.clone(),
            gate: gate.clone(),
            pairings: 0,
        };
        let (p, d) = (w.params(RunMode::Fresh), w.deps());
        let others = async {
            // The first run is at its wallet, holding the directory.
            asked.notified().await;
            // The same deposit, and another one.
            for p in [
                w.params(RunMode::Fresh),
                w.params_with_other_amount(RunMode::Fresh),
            ] {
                let mut second = AtTheGate::open();
                let e = run_with(&p, &w.deps(), &mut second).await.unwrap_err();
                assert_eq!(e.exit_code(), ExitCode::DuplicateRefused, "{e}");
                assert_eq!(
                    second.pairings, 0,
                    "the second run never reached its wallet"
                );
            }
            gate.notify_one();
        };
        let (r, ()) = tokio::join!(run_with(&p, &d, &mut first), others);
        assert_eq!(first.pairings, 1);
        let e = r.unwrap_err();
        assert_eq!(
            e.exit_code(),
            ExitCode::WalletFailed,
            "the first run went on, here to a pairing that failed: {e}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn of_two_resumes_of_one_operation_at_once_the_second_is_exit_3() {
        let mut w = World::healthy();
        // The first resume lets go of the directory lock at the
        // confirmation; the second may take it.
        let _relocking = crate::test_forks::relocking();
        let op = w.left_signed_operation_from(w.wallet.account, 7);
        // Mined, never anchored: the first resume waits for the anchor.
        w.mined_deposit_for_operation(&op, 7);
        let target = OpRef::Op(op);
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        // Long enough for the second resume to come and go.
        p.anchor_timeout = Some(Duration::from_secs(120));
        let ui = Arc::new(RecordingUi::new(true));
        let mut d = w.deps();
        d.ui = ui.clone();
        let second = async {
            while !ui
                .statuses()
                .iter()
                .any(|s| s.contains("setAcceptedBlockHash"))
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            resume(&p, &w.deps(), &target, None).await
        };
        tokio::select! {
            r = resume(&p, &d, &target, None) => panic!("the first resume ended: {r:?}"),
            r = second => assert_eq!(r.unwrap_err().exit_code(), ExitCode::DuplicateRefused),
        }
    }

    #[test]
    fn a_state_write_that_fails_exits_by_the_stage_still_on_disk() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root writes into a read-only directory anyway
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let read_only = |yes: bool| {
            let mode = if yes { 0o500 } else { 0o700 };
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };

        let mut signed = record(&store, OpStage::Signed);
        signed.fail(
            OpStage::Signed,
            FailReason::NonceConsumed,
            ExitCode::WalletFailed,
            "replaced",
        );
        read_only(true);
        let e = persist(&store, &mut signed).unwrap_err();
        read_only(false);
        assert_eq!(e.exit_code(), ExitCode::DepositOutcomeUnknown, "{e}");
        assert!(e.to_string().contains("--resume"), "{e}");

        let mut anchored = record(&store, OpStage::Anchored);
        anchored.stage = OpStage::Proved;
        read_only(true);
        let e = persist(&store, &mut anchored).unwrap_err();
        read_only(false);
        assert_eq!(e.exit_code(), ExitCode::DepositProofFailed, "{e}");

        let mut reserved = record(&store, OpStage::Reserved);
        reserved.stage = OpStage::Requested;
        read_only(true);
        let e = persist(&store, &mut reserved).unwrap_err();
        read_only(false);
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused, "{e}");
        assert!(e.to_string().contains("nothing was sent"), "{e}");
    }

    // ---- --resume, --tx-hash, --abandon ----

    /// [`on_the_real_clock`] for a resume of `target`.
    fn resuming_on_the_real_clock(w: &World, target: &OpRef) -> (DepositParams, Deps) {
        let (mut p, d) = on_the_real_clock(w);
        p.mode = RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        };
        (p, d)
    }

    #[tokio::test]
    async fn resume_finds_a_transaction_mined_after_the_window() {
        let mut w = World::healthy();
        let from = w.wallet.account;
        let op = w.left_requested_operation_from(from);
        w.mined_deposit_for_operation(&op, 7);
        w.anchor_after(1);
        w.credit_chain_for_mined_deposit();
        let target = OpRef::Op(op);
        let (p, d) = resuming_on_the_real_clock(&w, &target);
        let s = resume(&p, &d, &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
    }

    #[tokio::test]
    async fn abandon_then_resume_still_works_when_the_transaction_appears() {
        let mut w = World::healthy();
        let from = w.wallet.account;
        let op = w.left_signed_operation_from(from, 7);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let p = w.params(RunMode::Abandon(op.clone()));
        let s = abandon(&p, &op, &ui).await.unwrap();
        assert!(s.abandoned);
        assert_eq!(serde_json::to_value(&s).unwrap()["network"], "sepolia");
        assert!(
            ui.warnings().iter().any(|w| w.contains("--resume")),
            "{:?}",
            ui.warnings()
        );
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Abandoned);
        assert!(!rec.is_unresolved(), "a new deposit is no longer blocked");
        w.mined_deposit_for_operation(&op, 7);
        w.anchor_after(1);
        w.credit_chain_for_mined_deposit();
        let target = OpRef::Op(op);
        let (p, d) = resuming_on_the_real_clock(&w, &target);
        assert!(
            resume(&p, &d, &target, None).await.is_ok(),
            "tx_nonce was known before the abandon"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resume_refuses_flags_that_contradict_the_record() {
        let w = World::healthy();
        let op = w.left_signed_operation_from(w.wallet.account, 7);
        let target = OpRef::Op(op);
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.bridge = Some(alloy_primitives::address!(
            "8545129b215b248944a3ae40f711f34cab458644"
        ));
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused);
        assert!(e.to_string().contains("bridge"), "{e}");
    }

    #[tokio::test(start_paused = true)]
    async fn resume_refuses_another_acki_nacki_bridge_or_network() {
        let w = World::healthy();
        let op = w.left_signed_operation_from(w.wallet.account, 7);
        let target = OpRef::Op(op);
        let mut other_bridge = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        other_bridge.usdc_bridge_account = Some([0x20; 32]);
        let mut other_network = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        other_network.gql_endpoint = Some("https://mainnet.ackinacki.org/graphql".into());
        // The same host on another port is another network.
        let mut other_port = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        other_port.gql_endpoint = Some("http://gql.invalid:8700/graphql".into());
        for (p, needle) in [
            (other_bridge, "Acki Nacki bridge"),
            (other_network, "Acki Nacki network"),
            (other_port, "Acki Nacki network"),
        ] {
            let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::PreflightRefused);
            assert!(e.to_string().contains(needle), "{e}");
        }
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn resume_of_a_credited_operation_reads_only_its_record() {
        let mut w = World::healthy();
        let op = w.credited_operation();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let mut d = w.deps();
        // Neither chain answers anything.
        d.evm = std::sync::Arc::new(FakeEvm::default());
        d.an = std::sync::Arc::new(FakeAn::default());
        let s = resume(&p, &d, &target, None).await.unwrap();
        assert_eq!(s.confirmation.unwrap()["confirm_tx"], "btx");
    }

    #[tokio::test(start_paused = true)]
    async fn resume_of_finalizing_on_a_paused_bridge_still_reads_the_credit() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.paused(true);
        w.voucher_deployed();
        w.credit_chain_for_mined_deposit();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(
            w.witness_builds(),
            1,
            "the proof is built whoever finalizes"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_after_its_own_accepted_send_says_sent() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        let store = Store::open(w.state.path()).unwrap();
        let mut rec = store.load(&op).unwrap();
        rec.finalize.as_mut().unwrap().accepted = true;
        store.write(&mut rec).unwrap();
        w.voucher_deployed();
        w.credit_chain_for_mined_deposit();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        assert_eq!(s.finalize, Some("sent"), "{s:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_after_a_refused_send_that_finds_the_deposit_finalized_says_already_finalized()
    {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        let store = Store::open(w.state.path()).unwrap();
        let mut rec = store.load(&op).unwrap();
        rec.finalize.as_mut().unwrap().accepted = true;
        let refused = CliError::deposit(ExitCode::CreditRefused, Stage::Credit, Some(&op), "236");
        assert!(forget_a_refused_send(&mut rec, &refused));
        assert!(!forget_a_refused_send(&mut rec, &refused));
        store.write(&mut rec).unwrap();
        w.voucher_deployed();
        w.credit_chain_for_mined_deposit();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        assert_eq!(s.finalize, Some("already_finalized"), "{s:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_confirmation_is_finalized_again_without_a_resume() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.refused_confirmations_then_credit(1);
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(
            *w.an.sent.lock().unwrap(),
            2,
            "the released deposit was finalized again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_refused_every_time_is_exit_38_after_two_more_finalizations() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.every_confirmation_refused(5);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        // Step 9 ends it, once the last refused voucher is seen gone, and
        // names the refusal.
        assert!(e.to_string().contains("reason 236"), "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 3, "the first send and two more");
        let rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        let f = rec.finalize.unwrap();
        assert!(!f.accepted, "a resume sends finalizeDeposit again");
        assert_eq!((f.sends, f.settled_sends), (3, 3), "every send is over");
    }

    #[tokio::test(start_paused = true)]
    async fn sends_refused_before_accept_count_against_the_sends_after_a_refusal() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.refused_confirmation_then_a_short_lock();
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        // `--anchor-timeout-s 0`, the default: step 8 has no deadline of its own.
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 3, "the first send and two more");
        let rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        assert!(
            !rec.finalize.unwrap().accepted,
            "a resume sends finalizeDeposit again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_without_an_answer_is_not_called_refused_at_the_limit() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.every_confirmation_refused(1);
        w.no_answer_to_the_next_sends(10);
        let target = OpRef::Op(op);
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("may have executed"), "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn sends_refused_before_accept_leave_nothing_in_doubt_for_the_next_run() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.refused_confirmation_then_a_short_lock();
        let target = OpRef::Op(op);
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        for sent in [3, 5] {
            let e =
                tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
                    .await
                    .expect("the run ends without a deadline on step 8")
                    .unwrap_err();
            // Exit 38 both times: a send the bridge refused before accept ran
            // nothing, so the next run has no send to be in doubt about.
            assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
            assert_eq!(*w.an.sent.lock().unwrap(), sent);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_after_a_refusal_sends_twice_at_most_too() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.a_refusal_on_record(&op, false);
        w.every_send_refused_before_accept();
        let target = OpRef::Op(op);
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_while_the_refused_voucher_still_stands_sends_once_it_is_gone() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.a_refusal_on_record(&op, true);
        let voucher = w.voucher_id();
        w.later(
            Duration::from_secs(5),
            Box::new(move |an: &crate::deposit::testkit::FakeAn| {
                an.accounts.lock().unwrap().remove(&voucher);
            }),
        );
        w.next_send_is_paid();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_somebody_else_pays_while_the_voucher_is_waited_for_is_credited() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.refused_confirmation_with_the_voucher_left();
        w.somebody_pays_after(Duration::from_secs(5));
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 1, "nothing was sent again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_the_index_still_shows_is_not_taken_for_a_new_one() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.refused_confirmation_then_a_credit_the_index_shows_late(3);
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 2, "one refusal, one more send");
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_does_not_take_a_refusal_of_an_earlier_run_for_a_new_one() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.every_confirmation_refused(3);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        let rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        assert_eq!(rec.finalize.unwrap().refused_txs, [
            "btx-r0", "btx-r1", "btx-r2"
        ]);
        // The next run's send is paid, and the index shows the last refusal
        // for a while yet.
        w.credit_the_index_shows_late(3);
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(
            *w.an.sent.lock().unwrap(),
            4,
            "three sends of the first run, one of the second"
        );
    }

    fn finalize_record(w: &World, op: &str) -> crate::deposit::store::FinalizeInfo {
        Store::open(w.state.path())
            .unwrap()
            .load(op)
            .unwrap()
            .finalize
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_of_somebody_elses_finalization_is_not_taken_for_a_send_on_its_way() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.a_send_on_its_way_after_somebody_elses_refusal();
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        // The refusal the index shows is the relayer's: this operation's own
        // send has not reached the voucher yet and may be paid.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        let f = finalize_record(&w, &op);
        assert!(f.accepted);
        assert_eq!(
            (
                f.accepted_txs.join(","),
                f.settled_sends,
                f.refused_txs.len()
            ),
            ("fin".to_owned(), 0, 0)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_handled_by_a_voucher_transaction_not_read_yet_is_still_on_its_way() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.a_send_on_its_way_after_somebody_elses_refusal();
        let voucher = w.voucher_id();
        // The message has its transaction, but the voucher's transactions the
        // refusal was read from do not include it: that read is the older one.
        w.later(
            Duration::from_secs(5),
            Box::new(move |an: &crate::deposit::testkit::FakeAn| {
                crate::deposit::testkit::sent_to_voucher(an, "fin", voucher, Some("unseen"));
            }),
        );
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        assert!(finalize_record(&w, &op).accepted);
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_on_its_way_behind_somebody_elses_refusal_is_credited_when_it_is_paid() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.a_send_on_its_way_after_somebody_elses_refusal();
        w.somebody_pays_after(Duration::from_secs(5));
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 1, "nothing was sent again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_that_reached_a_voucher_already_refused_is_over_and_finalized_again() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.a_send_on_its_way_after_somebody_elses_refusal();
        let voucher = w.voucher_id();
        // The message arrives while the relayer's voucher still stands: its
        // transaction there runs nothing and is among the voucher's.
        w.later(
            Duration::from_secs(5),
            Box::new(move |an: &crate::deposit::testkit::FakeAn| {
                an.txs.lock().unwrap().entry(voucher).or_default().push(
                    crate::deposit::an::TxListItem {
                        hash: "ran-nothing".into(),
                        now: 3,
                        orig_status: AccStatus::Active,
                        end_status: AccStatus::Active,
                        aborted: true,
                        out_msgs: vec![],
                    },
                );
                crate::deposit::testkit::sent_to_voucher(an, "fin", voucher, Some("ran-nothing"));
            }),
        );
        w.every_send_refused_before_accept();
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        assert_eq!(
            *w.an.sent.lock().unwrap(),
            3,
            "the one that ran nothing and two more"
        );
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0"]);
        assert_eq!(
            (f.accepted, f.accepted_txs.len(), f.settled_sends),
            (false, 0, 3)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_seen_while_the_accepted_send_has_no_transaction_on_record_is_exit_34() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.accepted_send_on_record(&op, None);
        // The refusal the chain shows may be the relayer's: without its
        // transaction the operation's own send cannot be followed to the
        // voucher, so "nothing was paid" is not known.
        w.somebody_elses_confirmation_was_refused();
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        let f = finalize_record(&w, &op);
        assert!(f.accepted);
        assert!(f.refused_txs.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_without_a_transaction_on_record_is_sent_again_once_the_voucher_is_gone(
    ) {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.accepted_send_on_record(&op, None);
        // Step 9 could never tell this refusal from somebody else's: the way
        // on is the next send, whose transaction is recorded.
        w.a_refusal_nobody_recorded();
        w.next_send_is_paid();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_voucher_that_stands_when_the_sends_are_spent_is_not_called_unpaid() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // The first send is accepted, its confirmation refused and the voucher
        // released; the next two are refused before accept. Right after the
        // third a voucher stands at the address again — somebody else
        // finalized the deposit — and the index shows nothing of it.
        w.refused_confirmation_then_a_short_lock();
        let voucher = w.voucher_id();
        {
            let mut changes = w.an.after_send.lock().unwrap();
            changes.push_back(Box::new(|_: &crate::deposit::testkit::FakeAn| {}));
            changes.push_back(Box::new(move |an: &crate::deposit::testkit::FakeAn| {
                an.accounts
                    .lock()
                    .unwrap()
                    .insert(voucher, crate::deposit::an::AccountInfo {
                        status: AccStatus::Active,
                        dapp_id: Some([0; 32]),
                        ecc3: 0,
                        ecc: vec![(3, 0)],
                    });
            }));
        }
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends")
            .unwrap_err();
        // Its confirmation may pay: not "nothing was paid".
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("deployed"), "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 3);
    }

    /// A run that never ends fails the test instead of hanging it.
    async fn ends_refused(w: &World, op: &str) {
        let target = OpRef::Op(op.to_owned());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_that_came_while_the_cli_was_stopped_limits_the_sends_of_the_resume() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // The earlier run's send was accepted and the run ended; the bridge
        // refused the confirmation and released the voucher after that.
        w.accepted_send_on_record(&op, Some("fin-r0"));
        w.a_refusal_nobody_recorded();
        w.every_send_refused_before_accept();
        ends_refused(&w, &op).await;
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0"]);
        assert_eq!(
            (f.accepted, f.accepted_txs.len(), f.settled_sends),
            (false, 0, 3)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_of_somebody_elses_finalization_whose_voucher_is_gone_limits_the_first_run() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.a_refusal_nobody_recorded();
        w.every_send_refused_before_accept();
        ends_refused(&w, &op).await;
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
        assert_eq!(finalize_record(&w, &op).refused_txs, ["btx-r0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_in_the_vouchers_history_limits_the_sends_after_an_untraced_accepted_send() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.accepted_send_on_record(&op, None);
        w.a_refusal_nobody_recorded();
        w.every_send_refused_before_accept();
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        // Whether the refused confirmation was the accepted send's is not
        // known, so neither is "nothing was paid".
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0"]);
        assert!(f.accepted);
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_refused_before_accept_leaves_no_doubt_once_the_accepted_one_is_refused() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.accepted_send_on_record(&op, Some("fin-r0"));
        w.every_send_refused_before_accept();
        // The accepted send's confirmation is not visible yet: this run
        // sends again, gets 236 until its time is out, and ends with 34.
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = Some(Duration::from_secs(100));
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        let sent = *w.an.sent.lock().unwrap();
        assert!(sent >= 1, "{sent}");
        let f = finalize_record(&w, &op);
        assert_eq!(
            (f.sends, f.settled_sends, f.accepted),
            (sent + 1, sent, true)
        );
        // Now the chain shows that confirmation refused. Every send has its
        // outcome: two more, and "nothing was paid".
        w.a_refusal_nobody_recorded();
        ends_refused(&w, &op).await;
        assert_eq!(*w.an.sent.lock().unwrap(), sent + 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_accepted_send_on_its_way_keeps_the_refusal_of_the_next_one_unsettled() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // The earlier run's send was accepted, and its message has not
        // reached the voucher. This run sees no voucher and sends again; the
        // bridge accepts that one too, and refuses its confirmation.
        w.accepted_send_on_record(&op, Some("fin-first"));
        crate::deposit::testkit::sent_to_voucher(&w.an, "fin-first", w.voucher_id(), None);
        w.every_confirmation_refused(1);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        // The first send may still be paid: "nothing was paid" is not known.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        let f = finalize_record(&w, &op);
        assert!(f.accepted);
        assert_eq!(f.accepted_txs, ["fin-first", "fin-r0"]);
        assert!(f.refused_txs.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_that_comes_between_two_sends_limits_the_sends_after_it() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // The lock is short from the start: step 8 waits and sends, with no
        // end of its own. Then the relayer's finalization is refused when its
        // voucher confirms it, and the voucher is released.
        w.every_send_refused_before_accept();
        w.a_refusal_nobody_recorded_after(Duration::from_secs(10));
        ends_refused(&w, &op).await;
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0"]);
        let sent = *w.an.sent.lock().unwrap();
        // A send a second until the refusal shows, and two after it.
        assert!((3..30).contains(&sent), "{sent}");
        assert_eq!(f.sends, sent);
    }

    /// Rewrites what operation `op` has on record about its sends.
    fn sends_on_record(
        w: &World,
        op: &str,
        change: impl FnOnce(&mut crate::deposit::store::FinalizeInfo),
    ) {
        let store = Store::open(w.state.path()).unwrap();
        let mut rec = store.load(op).unwrap();
        change(rec.finalize.as_mut().unwrap());
        store.write(&mut rec).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_without_a_transaction_stays_unknown_once_another_is_accepted() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // An earlier CLI's send was accepted, and its transaction is not on
        // record. This run sees no voucher and sends again; the bridge
        // accepts that one, refuses its confirmation, and would go on so.
        w.accepted_send_on_record(&op, None);
        w.every_confirmation_refused(3);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        // The refused confirmation is the new send's. What the first send
        // came to is still not known, so neither is "nothing was paid".
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        let f = finalize_record(&w, &op);
        assert!(f.has_untraced());
        assert_eq!(f.accepted_txs, ["fin-r0"]);
        assert!(f.refused_txs.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn two_accepted_sends_both_seen_over_leave_nothing_in_doubt() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // Two sends of earlier runs were accepted. The second deployed the
        // voucher whose confirmation the bridge refused; the first arrived
        // while that voucher stood, and ran nothing.
        sends_on_record(&w, &op, |f| {
            f.sends = 2;
            f.accept("fin-first");
            f.accept("fin-r0");
        });
        w.a_refusal_nobody_recorded();
        w.a_send_ran_nothing_at_the_voucher("fin-first");
        w.every_send_refused_before_accept();
        // Every send has its outcome: two more, and "nothing was paid".
        ends_refused(&w, &op).await;
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
        let f = finalize_record(&w, &op);
        assert_eq!((f.unconfirmed_sends(), f.sends, f.settled_sends), (0, 4, 4));
        assert_eq!(f.refused_txs, ["btx-r0"]);
    }

    /// Operation `op` as an earlier run left it: the first refusal on
    /// record, and the send after it accepted as transaction `fin-r1` with
    /// no outcome seen.
    fn sent_again_after_a_refusal(w: &World, op: &str) {
        w.a_refusal_on_record(op, false);
        sends_on_record(w, op, |f| {
            f.sends = 2;
            f.accept("fin-r1");
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_of_the_send_after_a_refusal_on_record_is_seen_by_the_resume() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // The run stopped before the bridge refused the second confirmation
        // too; the lock is still short.
        sent_again_after_a_refusal(&w, &op);
        w.a_refusal_nobody_recorded_of_send(1);
        w.every_send_refused_before_accept();
        ends_refused(&w, &op).await;
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0", "btx-r1"]);
        assert_eq!((f.unconfirmed_sends(), f.sends, f.settled_sends), (0, 4, 4));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_of_the_accepted_send_that_shows_between_the_last_sends_is_seen() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // The accepted send is on its way when the resume starts, and the
        // bridge refuses its confirmation while the resume waits between its
        // two sends.
        sent_again_after_a_refusal(&w, &op);
        crate::deposit::testkit::sent_to_voucher(&w.an, "fin-r1", w.voucher_id(), None);
        w.a_refusal_nobody_recorded_of_send_after(1, Duration::from_millis(500));
        w.every_send_refused_before_accept();
        ends_refused(&w, &op).await;
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0", "btx-r1"]);
        assert_eq!((f.unconfirmed_sends(), f.sends, f.settled_sends), (0, 4, 4));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_found_beside_an_untraced_send_keeps_the_limit_already_set() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // One refusal is on record, and so is an accepted send without its
        // transaction. A second refusal shows while this run waits between
        // its two sends.
        w.a_refusal_on_record(&op, false);
        w.accepted_send_on_record(&op, None);
        w.a_refusal_nobody_recorded_of_send_after(1, Duration::from_millis(500));
        w.every_send_refused_before_accept();
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        // Whether a refused confirmation was the untraced send's is not known.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(
            *w.an.sent.lock().unwrap(),
            2,
            "the second refusal brings no sends of its own"
        );
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0", "btx-r1"]);
        assert!(f.has_untraced());
    }

    /// An earlier run's send was accepted as `fin-lost`, a transaction the
    /// node does not show; the bridge refused a confirmation of the deposit
    /// and released the voucher.
    fn an_accepted_send_the_node_does_not_show(w: &World, op: &str) {
        w.accepted_send_on_record(op, Some("fin-lost"));
        w.a_refusal_nobody_recorded();
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_the_node_does_not_show_is_sent_again_once_the_voucher_is_gone() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        an_accepted_send_the_node_does_not_show(&w, &op);
        // The bridge has room for the deposit by now.
        w.next_send_is_paid();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_sends_after_an_accepted_send_the_node_does_not_show_are_limited() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        an_accepted_send_the_node_does_not_show(&w, &op);
        w.every_send_refused_before_accept();
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        // What the send nobody can follow came to is not known, so neither
        // is "nothing was paid".
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0"]);
        assert!(f.accepted);
        assert_eq!(f.accepted_txs, ["fin-lost"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_on_record_settles_the_accepted_send_once_the_node_shows_it_at_the_voucher() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        an_accepted_send_the_node_does_not_show(&w, &op);
        w.every_send_refused_before_accept();
        let resumed = |w: &World| {
            let target = OpRef::Op(op.clone());
            let mut p = w.params(RunMode::Resume {
                target: target.clone(),
                tx_hash: None,
            });
            p.anchor_timeout = None;
            let d = w.deps();
            async move {
                tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
                    .await
                    .expect("the run ends without a deadline on step 8")
                    .unwrap_err()
            }
        };
        // The first run puts the refusal on record for the limit; the second
        // finds it there, and the send still cannot be followed.
        for sent in [2, 4] {
            let e = resumed(&w).await;
            assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
            assert_eq!(*w.an.sent.lock().unwrap(), sent);
            let f = finalize_record(&w, &op);
            assert_eq!(f.refused_txs, ["btx-r0"]);
            assert_eq!(f.accepted_txs, ["fin-lost"]);
        }
        // Now the node shows the send's message handled by the voucher whose
        // confirmation was refused: the refusal on record is that send's.
        crate::deposit::testkit::sent_to_voucher(
            &w.an,
            "fin-lost",
            w.voucher_id(),
            Some("deploy-r0"),
        );
        let e = resumed(&w).await;
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 6);
        let f = finalize_record(&w, &op);
        assert_eq!(f.refused_txs, ["btx-r0"], "the refusal is counted once");
        assert_eq!((f.unconfirmed_sends(), f.sends, f.settled_sends), (0, 7, 7));
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_the_node_does_not_show_is_waited_for_while_the_voucher_stands() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.accepted_send_on_record(&op, Some("fin-lost"));
        // The refused confirmation's voucher is not released yet: nothing can
        // be sent, and the refusal may still turn out to be this send's.
        w.somebody_elses_confirmation_was_refused();
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        assert!(finalize_record(&w, &op).refused_txs.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_behind_a_send_without_an_answer_limits_the_sends_after_it() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // The first send gets no answer, and it did execute: the bridge
        // refused its confirmation. No later send gets an answer either, and
        // step 8 has no deadline.
        w.a_send_without_an_answer_whose_confirmation_is_refused();
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends without a deadline on step 8")
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("may have executed"), "{e}");
        assert_eq!(
            *w.an.sent.lock().unwrap(),
            3,
            "the one without an answer and two more"
        );
        assert_eq!(finalize_record(&w, &op).refused_txs, ["btx-r0"]);
    }

    fn some_deposit() -> Identity {
        Identity {
            deposit_id: U256::from(1),
            contract: U256::from(2),
            chain_id: 11_155_111,
            amount: 3,
            token_id: 3,
            account: [4u8; 32],
        }
    }

    fn deployed_voucher(an: &crate::deposit::testkit::FakeAn, voucher: [u8; 32]) {
        an.accounts
            .lock()
            .unwrap()
            .insert(voucher, crate::deposit::an::AccountInfo {
                status: AccStatus::Active,
                dapp_id: Some([0; 32]),
                ecc3: 0,
                ecc: vec![],
            });
    }

    /// The voucher wait with five seconds to go and a poll of ten.
    async fn wait_released(
        an: &crate::deposit::testkit::FakeAn,
        ui: &dyn Ui,
        bridge: [u8; 32],
        voucher: [u8; 32],
    ) -> Released {
        let end = Instant::now() + Duration::from_secs(5);
        voucher_released(
            an,
            ui,
            bridge,
            voucher,
            &some_deposit(),
            0,
            Some(end),
            Duration::from_secs(10),
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_voucher_released_inside_the_last_poll_interval_is_seen() {
        let an = std::sync::Arc::new(crate::deposit::testkit::FakeAn::default());
        let voucher = [7u8; 32];
        deployed_voucher(&an, voucher);
        let chain = an.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            chain.accounts.lock().unwrap().remove(&voucher);
        });
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let gone = wait_released(an.as_ref(), &ui, [1u8; 32], voucher).await;
        assert_eq!(gone, Released::Gone);
    }

    #[tokio::test(start_paused = true)]
    async fn a_voucher_that_stays_is_read_again_before_the_deadline() {
        let an = crate::deposit::testkit::FakeAn::default();
        let voucher = [7u8; 32];
        deployed_voucher(&an, voucher);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let t0 = Instant::now();
        let stands = wait_released(&an, &ui, [1u8; 32], voucher).await;
        assert_eq!(stands, Released::Stands);
        let waited = Instant::now() - t0;
        // The second look comes a second before the deadline, not at it.
        assert_eq!(waited, Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_without_an_answer_on_record_keeps_every_resume_off_exit_38() {
        let mut w = World::healthy();
        // The earlier run sent once and got no answer.
        let op = w.finalizing_operation();
        w.every_confirmation_refused(5);
        for (resume_no, sent) in [(1, 3), (2, 5)] {
            let target = OpRef::Op(op.clone());
            let p = w.params(RunMode::Resume {
                target: target.clone(),
                tx_hash: None,
            });
            let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
            // That send may still execute: "nothing was paid" is not known.
            assert_eq!(
                e.exit_code(),
                ExitCode::CreditUnconfirmed,
                "{resume_no}: {e}"
            );
            assert!(e.to_string().contains("may have executed"), "{e}");
            assert_eq!(*w.an.sent.lock().unwrap(), sent, "{resume_no}");
            let f = finalize_record(&w, &op);
            assert_eq!(
                f.settled_sends, 0,
                "{resume_no}: nothing is settled while it is unknown"
            );
            assert!(f.has_unanswered(), "{resume_no}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_sent_back_before_step_8_keeps_its_send_without_an_answer() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // An earlier step 8 sent once and got no answer; a 224 and a way back
        // to the deposit's confirmation left the record at Proved.
        let voucher = hex::encode(w.voucher_id());
        {
            let store = Store::open(w.state.path()).unwrap();
            let mut rec = store.load(&op).unwrap();
            rec.finalize = Some(crate::deposit::store::FinalizeInfo {
                voucher_code_hash: rec.voucher_code_hash.clone(),
                voucher_account: voucher,
                sends: 1,
                accepted: false,
                refused_txs: vec![],
                settled_sends: 0,
                accepted_txs: vec![],
                accepted_untraced: false,
            });
            store.write(&mut rec).unwrap();
        }
        w.every_confirmation_refused(5);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("may have executed"), "{e}");
        let f = finalize_record(&w, &op);
        assert_eq!(
            (f.sends, f.settled_sends),
            (4, 0),
            "the earlier send is counted"
        );
    }

    #[test]
    fn a_record_sent_back_before_step_8_may_have_executed() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        let mut rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        assert!(!may_have_executed(&rec));
        rec.finalize = Some(crate::deposit::store::FinalizeInfo {
            voucher_code_hash: rec.voucher_code_hash.clone(),
            voucher_account: hex::encode(w.voucher_id()),
            sends: 1,
            accepted: true,
            refused_txs: vec![],
            settled_sends: 0,
            accepted_txs: vec!["tx1".into()],
            accepted_untraced: false,
        });
        assert!(may_have_executed(&rec));
    }

    #[tokio::test(start_paused = true)]
    async fn counts_on_record_that_do_not_add_up_keep_the_run_off_exit_38() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        sends_on_record(&w, &op, |f| f.settled_sends = 5);
        w.every_confirmation_refused(5);
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("may have executed"), "{e}");
    }

    #[test]
    fn counts_that_do_not_add_up_may_have_executed() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        let mut rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        let f = rec.finalize.as_mut().unwrap();
        (f.sends, f.settled_sends) = (1, 1);
        assert!(!may_have_executed(&rec));
        rec.finalize.as_mut().unwrap().settled_sends = 2;
        assert!(may_have_executed(&rec));
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_that_cannot_be_followed_to_the_voucher_is_not_called_unpaid() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // This run's send is accepted as fin-r0 and its confirmation refused;
        // every read of that transaction fails.
        w.every_confirmation_refused(1);
        w.an.failing_transactions
            .lock()
            .unwrap()
            .insert("fin-r0".into());
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let ui = std::sync::Arc::new(crate::deposit::ui::RecordingUi::new(true));
        let mut d = w.deps();
        d.ui = ui.clone();
        let e = resume(&p, &d, &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        assert!(finalize_record(&w, &op).refused_txs.is_empty());
        assert!(
            ui.events().iter().any(|ev| matches!(
                ev,
                crate::deposit::ui::UiEvent::Retry(what, _, _)
                    if what.contains("following the accepted finalizeDeposit")
            )),
            "the failed read is reported"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_whose_trace_read_fails_before_a_send_is_sent_past() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // An earlier run's send was accepted as fin-x; the bridge refused a
        // confirmation and released the voucher, and every read of fin-x
        // fails. The bridge has room for the deposit by now.
        w.accepted_send_on_record(&op, Some("fin-x"));
        crate::deposit::testkit::sent_to_voucher(&w.an, "fin-x", w.voucher_id(), Some("deploy-r0"));
        w.a_refusal_nobody_recorded();
        w.an.failing_transactions
            .lock()
            .unwrap()
            .insert("fin-x".into());
        w.next_send_is_paid();
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        // A send that cannot be followed is not taken for one seen at the
        // voucher: the refusal goes on record for the limit, and the deposit
        // is finalized again.
        let ui = std::sync::Arc::new(crate::deposit::ui::RecordingUi::new(true));
        let mut d = w.deps();
        d.ui = ui.clone();
        let s = resume(&p, &d, &target, None).await.unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        assert!(
            ui.events().iter().any(|ev| matches!(
                ev,
                crate::deposit::ui::UiEvent::Retry(what, _, _)
                    if what.contains("following the accepted finalizeDeposit")
            )),
            "the failed read is reported"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_of_one_accepted_send_leaves_the_other_on_its_way_unsettled() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // Two sends of earlier runs were accepted: fin-r0 deployed the voucher
        // whose confirmation the bridge refused, fin-late is still on its way.
        sends_on_record(&w, &op, |f| {
            f.sends = 2;
            f.accept("fin-r0");
            f.accept("fin-late");
        });
        w.a_refusal_nobody_recorded();
        crate::deposit::testkit::sent_to_voucher(&w.an, "fin-late", w.voucher_id(), None);
        w.every_send_refused_before_accept();
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let e = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends")
            .unwrap_err();
        // fin-late may still be paid.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        let f = finalize_record(&w, &op);
        assert_eq!(f.accepted_txs, ["fin-r0", "fin-late"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_of_somebody_elses_finalization_is_on_record_when_the_run_ends_at_once() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // The relayer's finalization was refused, and its voucher still stands.
        w.somebody_elses_confirmation_was_refused();
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        // The next run takes its send limit from it.
        assert_eq!(finalize_record(&w, &op).refused_txs, ["btx-r0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_whose_trace_read_never_answers_is_not_called_unpaid() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // This run's send is accepted as fin-r0 and its confirmation refused;
        // no read of that transaction answers before step 9's time is out.
        w.every_confirmation_refused(1);
        w.an.hanging_transactions
            .lock()
            .unwrap()
            .insert("fin-r0".into());
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let ui = std::sync::Arc::new(crate::deposit::ui::RecordingUi::new(true));
        let mut d = w.deps();
        d.ui = ui.clone();
        let e = resume(&p, &d, &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        assert!(finalize_record(&w, &op).refused_txs.is_empty());
        assert!(
            ui.events().iter().any(|ev| matches!(
                ev,
                crate::deposit::ui::UiEvent::Retry(what, _, error)
                    if what.contains("following the accepted finalizeDeposit")
                        && error == "no answer in time"
            )),
            "the read cut by the time is reported"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_voucher_seen_gone_and_standing_again_without_history_is_exit_34() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // The bridge refuses the confirmation and releases the voucher, and
        // the wait sees it gone. At the look before the next send a voucher
        // stands again — the relayer finalized the deposit — and the index
        // shows nothing of it: the history still ends with the refusal.
        let voucher = w.voucher_id();
        w.every_confirmation_refused(1);
        w.an.after_send
            .lock()
            .unwrap()
            .front_mut()
            .map(|first| {
                let refuse =
                    std::mem::replace(first, Box::new(|_: &crate::deposit::testkit::FakeAn| {}));
                *first = Box::new(move |an: &crate::deposit::testkit::FakeAn| {
                    refuse(an);
                    an.accounts
                        .lock()
                        .unwrap()
                        .insert(voucher, crate::deposit::an::AccountInfo {
                            status: AccStatus::Active,
                            dapp_id: Some([0; 32]),
                            ecc3: 0,
                            ecc: vec![(3, 0)],
                        });
                    an.accounts_hidden_for.lock().unwrap().insert(voucher, 1);
                });
            })
            .expect("the refusal is scripted");
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let ui = std::sync::Arc::new(crate::deposit::ui::RecordingUi::new(true));
        let mut d = w.deps();
        d.ui = ui.clone();
        let e = resume(&p, &d, &target, None).await.unwrap_err();
        // The voucher that stands may pay: not "nothing was paid", and
        // nothing is sent to it.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("release has not arrived"), "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        assert_eq!(finalize_record(&w, &op).refused_txs, ["btx-r0"]);
        // The wait did see the refused voucher gone first.
        assert!(
            ui.events().iter().any(|ev| matches!(
                ev,
                crate::deposit::ui::UiEvent::Warn(text) if text.contains("sending finalizeDeposit again")
            )),
            "{:?}",
            ui.events()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_somebody_else_pays_while_the_voucher_is_waited_for_at_the_limit_is_credited()
    {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // As in a_voucher_that_stands_when_the_sends_are_spent_is_not_called_unpaid:
        // the sends are spent when a voucher stands
        // again, and this time its confirmation pays while the run waits.
        w.refused_confirmation_then_a_short_lock();
        let voucher = w.voucher_id();
        {
            let mut changes = w.an.after_send.lock().unwrap();
            changes.push_back(Box::new(|_: &crate::deposit::testkit::FakeAn| {}));
            changes.push_back(Box::new(move |an: &crate::deposit::testkit::FakeAn| {
                an.accounts
                    .lock()
                    .unwrap()
                    .insert(voucher, crate::deposit::an::AccountInfo {
                        status: AccStatus::Active,
                        dapp_id: Some([0; 32]),
                        ecc3: 0,
                        ecc: vec![(3, 0)],
                    });
            }));
        }
        w.somebody_pays_after(Duration::from_secs(20));
        let target = OpRef::Op(op);
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        let s = tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
            .await
            .expect("the run ends")
            .unwrap();
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_released_voucher_the_node_lists_without_code_is_gone() {
        for status in [AccStatus::NonExist, AccStatus::Uninit] {
            let mut w = World::healthy();
            let op = w.proved_operation();
            w.refused_confirmation_with_the_voucher_left_as(status);
            w.next_send_is_paid();
            let target = OpRef::Op(op);
            let p = w.params(RunMode::Resume {
                target: target.clone(),
                tx_hash: None,
            });
            let s = resume(&p, &w.deps(), &target, None).await.unwrap();
            assert!(s.confirmation.is_some(), "{status:?}");
            assert_eq!(*w.an.sent.lock().unwrap(), 2, "{status:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_confirmation_whose_voucher_stays_is_exit_34_without_another_send() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.refused_confirmation_with_the_voucher_left();
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        // The voucher that stands may be one deployed again since: not
        // "nothing was paid".
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("release has not arrived"), "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
        assert_eq!(finalize_record(&w, &op).refused_txs, ["btx-r0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_of_somebody_elses_finalization_limits_the_next_run_too() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        // The relayer finalized first: this operation has sent nothing yet.
        w.somebody_elses_confirmation_was_refused();
        let voucher = w.voucher_id();
        w.later(
            Duration::from_secs(5),
            Box::new(move |an: &crate::deposit::testkit::FakeAn| {
                an.accounts.lock().unwrap().remove(&voucher);
            }),
        );
        w.every_send_refused_before_accept();
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = None;
        let d = w.deps();
        for sent in [2, 4] {
            let e =
                tokio::time::timeout(Duration::from_secs(86_400), resume(&p, &d, &target, None))
                    .await
                    .expect("the run ends without a deadline on step 8")
                    .unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
            assert_eq!(*w.an.sent.lock().unwrap(), sent);
            let rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
            assert_eq!(rec.finalize.unwrap().refused_txs, ["btx-r0"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_at_the_limit_with_a_send_without_an_answer_is_exit_34() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.next_send_gets_no_answer();
        w.every_confirmation_refused(5);
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        // The first send may still execute: "nothing was paid" is not known.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("may have executed"), "{e}");
        assert_eq!(
            *w.an.sent.lock().unwrap(),
            4,
            "one without an answer, one refused, two more"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_voucher_that_stays_with_a_send_without_an_answer_is_exit_34() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.next_send_gets_no_answer();
        w.refused_confirmation_with_the_voucher_left();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert!(e.to_string().contains("may have executed"), "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_send_of_an_earlier_run_is_not_a_send_without_an_answer() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        // The earlier run's send was accepted, and that run ended before it
        // saw what the send came to: its message ran nothing at the voucher.
        w.accepted_send_on_record(&op, Some("fin-first"));
        w.a_send_ran_nothing_at_the_voucher("fin-first");
        w.every_confirmation_refused(5);
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditRefused, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_followed_by_reads_that_fail_is_exit_34() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.refused_confirmation_with_the_voucher_left();
        let voucher = w.voucher_id();
        // The refusal is read, and then the node answers nothing more.
        w.later(
            Duration::from_secs(20),
            Box::new(move |an: &crate::deposit::testkit::FakeAn| {
                an.failing_accounts.lock().unwrap().insert(voucher);
                an.fail_ext_out
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        // Whether somebody paid the deposit since is not known.
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        assert_eq!(*w.an.sent.lock().unwrap(), 1);
    }

    /// The bridge's `DepositFinalized` for `id`.
    fn finalized_event_of(an: &crate::deposit::testkit::FakeAn, bridge: [u8; 32], id: &Identity) {
        let mut event = crate::deposit::testkit::msg(
            "ev",
            "ExtOut",
            &format!("0:{}", hex::encode(bridge)),
            credit::DEPOSIT_FINALIZED_DST,
            Some("B-event"),
        );
        event.created_at = u64::MAX / 2;
        an.bodies.lock().unwrap().insert(
            "B-event".into(),
            (
                "DepositFinalized".into(),
                json!({
                    "depositId": id.deposit_id.to_string(), "contractAddr": id.contract.to_string(),
                    "dappId": "0", "chainId": id.chain_id.to_string(), "amount": id.amount.to_string(),
                    "anAccount": format!("0x{}", hex::encode(id.account)),
                }),
            ),
        );
        an.ext_out
            .lock()
            .unwrap()
            .entry(bridge)
            .or_default()
            .push(event);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_finalized_while_the_voucher_cannot_be_read_is_seen() {
        let an = crate::deposit::testkit::FakeAn::default();
        let (bridge, voucher) = ([1u8; 32], [7u8; 32]);
        an.failing_accounts.lock().unwrap().insert(voucher);
        finalized_event_of(&an, bridge, &some_deposit());
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let seen = wait_released(&an, &ui, bridge, voucher).await;
        assert_eq!(seen, Released::Finalized);
    }

    #[tokio::test(start_paused = true)]
    async fn the_reads_of_the_voucher_wait_that_fail_are_reported() {
        for voucher_read_fails in [true, false] {
            let an = crate::deposit::testkit::FakeAn::default();
            let (bridge, voucher) = ([1u8; 32], [7u8; 32]);
            if voucher_read_fails {
                an.failing_accounts.lock().unwrap().insert(voucher);
            } else {
                deployed_voucher(&an, voucher);
            }
            an.fail_ext_out
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let ui = crate::deposit::ui::RecordingUi::new(true);
            let stands = wait_released(&an, &ui, bridge, voucher).await;
            assert_eq!(stands, Released::Stands, "{voucher_read_fails}");
            let said = |what: &str| {
                ui.events().iter().any(|e| {
                    matches!(e, crate::deposit::ui::UiEvent::Retry(w, _, _) if w.contains(what))
                })
            };
            assert!(said("DepositFinalized"), "{voucher_read_fails}");
            assert_eq!(said("released deposit voucher"), voucher_read_fails);
        }
    }

    #[test]
    fn only_a_refused_credit_forgets_the_accepted_send() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        let mut rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        rec.finalize.as_mut().unwrap().accepted = true;
        let unconfirmed = CliError::deposit(
            ExitCode::CreditUnconfirmed,
            Stage::Credit,
            Some(&op),
            "later",
        );
        assert!(!forget_a_refused_send(&mut rec, &unconfirmed));
        assert!(rec.finalize.as_ref().unwrap().accepted);
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_resume_of_one_operation_is_exit_3() {
        let w = World::healthy();
        let op = w.left_signed_operation_from(w.wallet.account, 7);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let _first = crate::deposit::locks::OpLock::try_take(&p.state_dir, &op)
            .unwrap()
            .unwrap();
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DuplicateRefused);
        // Nor can the operation be released while another process runs it.
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = abandon(&p, &op, &ui).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DuplicateRefused);
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Signed);
    }

    /// Puts a directory where operation `op`'s lock file would be: the lock
    /// cannot be opened, though nobody holds it.
    fn break_the_lock(state_dir: &std::path::Path, op: &str) {
        std::fs::create_dir(state_dir.join(format!("{op}.lock"))).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_whose_lock_cannot_be_taken_exits_by_the_stage_on_disk() {
        for (stage, exit) in [
            (OpStage::Confirmed, ExitCode::AnWaitTimeout),
            (OpStage::Anchored, ExitCode::DepositProofFailed),
            (OpStage::Finalizing, ExitCode::CreditUnconfirmed),
        ] {
            let mut w = World::healthy();
            let op = match stage {
                OpStage::Confirmed => w.confirmed_operation(),
                OpStage::Anchored => w.anchored_operation(),
                _ => w.finalizing_operation(),
            };
            break_the_lock(w.state.path(), &op);
            let (p, target) = resuming(&w, &op);
            let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
            assert_eq!(e.exit_code(), exit, "{stage:?}: {e}");
            assert_eq!(e.op_id(), Some(op.as_str()));
            let msg = e.to_string();
            assert!(msg.contains("cannot open the lock"), "{msg}");
            assert!(
                msg.contains(&format!("fix it and continue with --resume {op}")),
                "{msg}"
            );
            let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
            assert_eq!(rec.stage, stage, "the record is left as it was");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_whose_lock_and_record_cannot_be_read_is_exit_34() {
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        break_the_lock(w.state.path(), &op);
        std::fs::write(w.state.path().join(format!("{op}.json")), b"{ torn").unwrap();
        let (p, target) = resuming(&w, &op);
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{e}");
        let msg = e.to_string();
        assert!(msg.contains("cannot open the lock"), "{msg}");
        assert!(msg.contains("is damaged"), "{msg}");
        assert!(
            msg.contains("how far the operation got is unknown"),
            "{msg}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_reservation_whose_lock_cannot_be_taken_is_still_exit_2() {
        let w = World::healthy();
        let store = Store::open(w.state.path()).unwrap();
        let op = record(&store, OpStage::Reserved).op_id;
        break_the_lock(w.state.path(), &op);
        let (p, target) = resuming(&w, &op);
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused, "{e}");
        assert!(e.to_string().contains("cannot open the lock"), "{e}");
        // Its run may have sent an approve before it died.
        assert!(
            e.to_string()
                .contains("(an approve may have been sent; no tokens moved)"),
            "{e}"
        );
        assert!(!e.to_string().contains("nothing was sent"), "{e}");
        // Without its lock the operation is not closed: a later resume with
        // the lock fixed does that.
        assert_eq!(store.load(&op).unwrap().stage, OpStage::Reserved);
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_operation_whose_lock_cannot_be_taken_answers_from_its_record() {
        let mut w = World::healthy();
        let op = w.credited_operation();
        break_the_lock(w.state.path(), &op);
        let (p, target) = resuming(&w, &op);
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert_eq!(s.op_id.as_deref(), Some(op.as_str()));
        assert_eq!(s.confirmation.unwrap()["confirm_tx"], "btx");

        let w = World::healthy();
        let op = w.left_signed_operation_from(w.wallet.account, 7);
        let store = Store::open(w.state.path()).unwrap();
        let mut rec = store.load(&op).unwrap();
        rec.fail(
            OpStage::Signed,
            FailReason::Reverted,
            ExitCode::DepositReverted,
            "the deposit reverted in block 900",
        );
        store.write(&mut rec).unwrap();
        break_the_lock(w.state.path(), &op);
        let (p, target) = resuming(&w, &op);
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositReverted, "{e}");
        assert!(
            e.to_string().contains("the deposit reverted in block 900"),
            "{e}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_state_directory_that_cannot_be_opened_on_resume_is_exit_34_naming_the_target() {
        let w = World::healthy();
        let file = w.state.path().join("a-file");
        std::fs::write(&file, b"").unwrap();
        let op = Store::new_op_id();
        for (target, named) in [
            (OpRef::Op(op.clone()), op.clone()),
            (
                OpRef::DepositId(alloy_primitives::U256::from(6)),
                "6".to_string(),
            ),
        ] {
            let mut p = w.params(RunMode::Resume {
                target: target.clone(),
                tx_hash: None,
            });
            p.state_dir = file.clone();
            let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
            assert_eq!(
                e.exit_code(),
                ExitCode::CreditUnconfirmed,
                "{target:?}: {e}"
            );
            let msg = e.to_string();
            assert!(msg.contains(&format!("--resume {named}")), "{msg}");
            assert!(
                msg.contains("how far the operation got is unknown"),
                "{msg}"
            );
            assert!(!msg.contains("nothing was sent"), "{msg}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_abandoned_operation_without_identity_needs_tx_hash_and_refuses_anothers() {
        let mut w = World::healthy();
        // A: Requested at nonce n, abandoned. B: Requested at nonce n, died
        // before its hash. T: B's transaction.
        let (a, b, t) = w.two_operations_one_slot(7);
        let target = OpRef::Op(a.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositOutcomeUnknown);
        assert!(e.to_string().contains("--tx-hash"));
        let e = resume(&p, &w.deps(), &target, Some(t)).await.unwrap_err();
        assert!(e.to_string().contains(&b), "must point at B: {e}");
        let rec = Store::open(&p.state_dir).unwrap().load(&a).unwrap();
        assert_eq!(rec.stage, OpStage::Abandoned, "A is left as it was");
        assert!(rec.tx.is_none());
        // B binds it by its own nonce_before. Nothing anchors the block, so
        // the run stops in the anchor wait with the deposit confirmed.
        let target = OpRef::Op(b.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = Some(Duration::from_secs(1));
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::AnWaitTimeout, "{e}");
        let rec = Store::open(&p.state_dir).unwrap().load(&b).unwrap();
        assert_eq!(rec.stage, OpStage::Confirmed);
        assert_eq!(rec.tx.map(|c| c.tx_hash), Some(t));
    }

    /// An operation requested at nonce 7 and released with `--abandon`
    /// before its transaction was known.
    async fn released_before_its_hash(w: &World) -> String {
        let op = w.left_requested_operation_from(w.wallet.account);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        abandon(&w.params(RunMode::Abandon(op.clone())), &op, &ui)
            .await
            .unwrap();
        op
    }

    #[tokio::test(start_paused = true)]
    async fn a_released_operation_without_identity_and_nothing_on_chain_is_exit_30_at_once() {
        let mut w = World::healthy();
        let op = released_before_its_hash(&w).await;
        // A deposit of the sender with another calldata is not like it.
        w.mined_deposit_of_amount(9, W_AMOUNT / 2);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = tokio::time::timeout(
            Duration::from_secs(60),
            resume(&p, &w.deps(), &target, None),
        )
        .await
        .expect("nothing can bind it: no search that never ends")
        .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositOutcomeUnknown, "{e}");
        let msg = e.to_string();
        assert!(msg.contains(&format!("--resume {op} --tx-hash")), "{msg}");
        assert!(msg.contains("no deposit like it"), "{msg}");
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Abandoned, "the record is unchanged");
        assert!(rec.tx.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_released_operation_without_identity_lists_the_deposit_like_it() {
        let mut w = World::healthy();
        let op = released_before_its_hash(&w).await;
        let t = w.mined_deposit(7);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = tokio::time::timeout(
            Duration::from_secs(60),
            resume(&p, &w.deps(), &target, None),
        )
        .await
        .expect("nothing can bind it: no search that never ends")
        .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositOutcomeUnknown, "{e}");
        let msg = e.to_string();
        assert!(msg.contains(&format!("{t:#x}")), "{msg}");
        assert!(msg.contains(&format!("--resume {op} --tx-hash")), "{msg}");
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Abandoned, "the record is unchanged");
        assert!(rec.tx.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn an_explicit_hash_binds_an_abandoned_operation_without_identity() {
        let mut w = World::healthy();
        let from = w.wallet.account;
        let op = w.left_requested_operation_from(from);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let p = w.params(RunMode::Abandon(op.clone()));
        abandon(&p, &op, &ui).await.unwrap();
        let t = w.mined_deposit(7);
        let target = OpRef::Op(op.clone());
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: Some(t),
        });
        p.anchor_timeout = Some(Duration::from_secs(1));
        let e = resume(&p, &w.deps(), &target, Some(t)).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::AnWaitTimeout, "{e}");
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Confirmed);
        assert_eq!(
            rec.tx,
            Some(TxClaim {
                tx_hash: t,
                tx_nonce: 7
            })
        );
        assert!(rec.abandoned_ever);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tx_hash_that_is_no_deposit_of_the_operation_changes_nothing() {
        let w = World::healthy();
        let op = w.left_requested_operation_from(w.wallet.account);
        let a = w.approve_hash(); // mined, but no deposit
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: Some(a),
        });
        let e = resume(&p, &w.deps(), &target, Some(a)).await.unwrap_err();
        assert_eq!(
            e.exit_code(),
            ExitCode::DepositOutcomeUnknown,
            "the deposit may be in flight: never exit 2: {e}"
        );
        assert!(e.to_string().contains(&format!("{a:#x}")), "{e}");
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Requested);
        assert!(rec.tx.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_crash_between_the_wallet_hash_and_its_nonce_resumes_to_exit_22() {
        let mut w = World::healthy();
        let h = w.reverted_deposit_finalized(7);
        let from = w.wallet.account;
        let op = w.left_requested_operation_with_wallet_hash(from, h);
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(
            e.exit_code(),
            ExitCode::DepositReverted,
            "not an endless search for a Deposit log"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_that_deposited_another_amount_is_exit_35_not_nothing_deposited() {
        let mut w = World::healthy();
        let from = w.wallet.account;
        let op = w.left_signed_operation_from(from, 7);
        w.mined_deposit_of_amount(7, W_AMOUNT / 2);
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let d = w.deps();
        let e = resume(&p, &d, &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable);
        assert!(e.to_string().contains("differs from the request"), "{e}");
        // Closed for the operator: an interrupt now answers with the verdict
        // and does not offer --resume.
        let now = interrupted_now(&p, &d).unwrap_err();
        assert_eq!(now.exit_code(), ExitCode::DepositUnprovable, "{now}");
        assert!(!now.to_string().contains("--resume"), "{now}");
    }

    #[tokio::test(start_paused = true)]
    async fn abandon_refuses_a_profile_the_operation_was_not_made_with() {
        let w = World::healthy();
        let op = w.left_signed_operation_from(w.wallet.account, 7);
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let mut p = w.params(RunMode::Abandon(op.clone()));
        p.gql_endpoint = Some("https://mainnet.ackinacki.org/graphql".into());
        let e = abandon(&p, &op, &ui).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused);
        assert!(e.to_string().contains("Acki Nacki network"), "{e}");
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Signed, "the record is untouched");
        assert!(!rec.abandoned_ever);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_of_a_failed_operation_repeats_its_exit_code_and_message() {
        let w = World::healthy();
        for (reason, code) in [
            (FailReason::Rejected, ExitCode::WalletFailed),
            (FailReason::NonceConsumed, ExitCode::WalletFailed),
            (FailReason::ApproveFailed, ExitCode::ApproveFailed),
            (FailReason::Refused, ExitCode::WalletFailed),
            (FailReason::Refused, ExitCode::PreflightRefused),
            (FailReason::Refused, ExitCode::DuplicateRefused),
            (FailReason::Interrupted, ExitCode::PreflightRefused),
            (FailReason::Reverted, ExitCode::DepositReverted),
            (FailReason::Mismatch, ExitCode::DepositUnprovable),
            (FailReason::Unprovable, ExitCode::DepositUnprovable),
            (FailReason::CreditAborted, ExitCode::CreditAborted),
        ] {
            let op = w.left_signed_operation_from(w.wallet.account, 7);
            let target = OpRef::Op(op.clone());
            let p = w.params(RunMode::Resume {
                target: target.clone(),
                tx_hash: None,
            });
            let store = Store::open(&p.state_dir).unwrap();
            let mut rec = store.load(&op).unwrap();
            rec.fail(
                OpStage::Signed,
                reason,
                code,
                format!("recorded for {reason:?}"),
            );
            store.write(&mut rec).unwrap();
            let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
            assert_eq!(e.exit_code(), code, "{reason:?}");
            assert!(
                e.to_string().contains(&format!("recorded for {reason:?}")),
                "{e}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_record_given_to_the_driver_answers_with_its_own_code() {
        let w = World::healthy();
        let store = Store::open(w.state.path()).unwrap();
        let mut rec = record(&store, OpStage::Signed);
        rec.fail(
            OpStage::Signed,
            FailReason::Mismatch,
            ExitCode::DepositUnprovable,
            "another amount",
        );
        store.write(&mut rec).unwrap();
        let op_lock = OpLock::try_take(store.dir(), &rec.op_id).unwrap().unwrap();
        let cx = RunCx {
            plan: AnchorPlan::Owner {
                lc_ready: false,
            },
            bridge_acc: W_BRIDGE_ACC,
            bridge_dapp: [0; 32],
            light_client: None,
            token: W_USDC,
        };
        let p = w.params(RunMode::Fresh);
        let e = drive(&p, &w.deps(), &store, &mut rec, &cx, None, None, op_lock)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable, "{e}");
        assert!(e.to_string().contains("another amount"), "{e}");
    }

    #[tokio::test(start_paused = true)]
    async fn only_an_unknown_outcome_can_be_abandoned() {
        let mut w = World::healthy();
        let op = w.credited_operation();
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let p = w.params(RunMode::Abandon(op.clone()));
        assert_eq!(
            abandon(&p, &op, &ui).await.unwrap_err().exit_code(),
            ExitCode::PreflightRefused
        );
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Credited);
    }

    #[tokio::test(start_paused = true)]
    async fn an_operation_that_is_not_there_is_refused_without_a_trace() {
        let w = World::healthy();
        let op = "01J0000000000000000000000A".to_string();
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused, "{e}");
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let e = abandon(&p, &op, &ui).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused, "{e}");
        assert!(
            !p.state_dir.join(format!("{op}.lock")).exists(),
            "no lock file for an operation that does not exist"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resume_by_deposit_id_finds_the_operation_that_made_it() {
        let mut w = World::healthy();
        let op = w.credited_operation();
        let id = Store::open(w.state.path())
            .unwrap()
            .load(&op)
            .unwrap()
            .deposit
            .unwrap()
            .deposit_id;
        let target = OpRef::DepositId(id);
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.network = None; // optional for a lookup by deposit id
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert_eq!(s.op_id.as_deref(), Some(op.as_str()));
        let unknown = OpRef::DepositId(id + alloy_primitives::U256::from(1));
        let e = resume(&p, &w.deps(), &unknown, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused, "{e}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reservation_whose_run_died_is_closed_as_interrupted() {
        let w = World::healthy();
        let store = Store::open(w.state.path()).unwrap();
        let rec = record(&store, OpStage::Reserved);
        let target = OpRef::Op(rec.op_id.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused, "{e}");
        // Its run may have sent an approve before it died.
        assert!(
            e.to_string().contains(
                "before its deposit was requested (an approve may have been sent; no tokens moved)"
            ),
            "{e}"
        );
        let back = store.load(&rec.op_id).unwrap();
        let f = back.failure.unwrap();
        assert_eq!(f.reason, FailReason::Interrupted);
        assert!(
            f.detail.contains("an approve may have been sent"),
            "{}",
            f.detail
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_refuses_a_bridge_below_the_minimum_version_by_the_stage() {
        let w = World::healthy();
        let op = w.left_signed_operation_from(w.wallet.account, 7);
        let target = OpRef::Op(op.clone());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let mut d = w.deps();
        // One above the bridge this build ships, so preflight refuses; equal
        // to it the resume never ends (it waits for a refusal that does not
        // come). Derived from the constant, not written out, so a contract
        // bump cannot turn this into an equality and stop testing anything.
        let newest = crate::deposit::an_preflight::NEWEST_KNOWN_BRIDGE_VERSION;
        let too_new = crate::deposit::an_preflight::BridgeVersion(newest.0, newest.1, newest.2 + 1);
        d.min_bridge = Some(too_new);
        let e = resume(&p, &d, &target, None).await.unwrap_err();
        assert!(e.to_string().contains(&too_new.to_string()), "{e}");
        assert_eq!(
            e.exit_code(),
            ExitCode::DepositOutcomeUnknown,
            "the deposit may be in flight: never exit 2: {e}"
        );
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Signed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_whose_chains_cannot_be_set_up_answers_from_the_record() {
        let mut w = World::healthy();
        let signed = w.left_signed_operation_from(w.wallet.account, 7);
        let credited = w.credited_operation();
        let ui = crate::deposit::ui::RecordingUi::new(true);
        let current = std::sync::Mutex::new(None);
        let why = || CliError::ArgInvalid {
            flag: "rpc-url",
            expected: "an http(s) URL".into(),
            got: crate::args::redact("not a url"),
        };
        let t = OpRef::Op(signed);
        let p = w.params(RunMode::Resume {
            target: t.clone(),
            tx_hash: None,
        });
        let e = resume_without_chains(&p, &t, &ui, &current, why())
            .await
            .unwrap_err();
        assert_eq!(
            e.exit_code(),
            ExitCode::DepositOutcomeUnknown,
            "the wallet was asked: never exit 2: {e}"
        );
        assert!(e.to_string().contains("--rpc-url"), "{e}");
        let t = OpRef::Op(credited);
        let s = resume_without_chains(&p, &t, &ui, &current, why())
            .await
            .unwrap();
        assert!(
            s.confirmation.is_some(),
            "a credited operation needs no chain"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_after_a_voucher_code_change_confirms_by_events() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.voucher_code_moved();
        w.credit_chain_for_mined_deposit();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert_eq!(s.confirmation.unwrap()["via_events"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_without_the_receipt_proof_after_a_voucher_code_change_builds_none() {
        // Finalized through the new voucher code: the stored voucher address
        // stays empty, and only the bridge's events show the deposit is done.
        let mut w = World::healthy();
        let op = w.finalizing_operation();
        w.voucher_code_moved();
        w.credit_chain_for_mined_deposit();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert_eq!(s.confirmation.unwrap()["via_events"], true);
        assert_eq!(
            w.witness_builds(),
            1,
            "the proof is built whoever finalizes"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_reads_before_the_send_count_against_the_anchor_timeout() {
        // The block time for the event search never comes; with a 1 s step 8
        // the run must not wait a whole read cap on it first.
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.paused(true);
        w.evm
            .hang_headers_by_hash
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let target = OpRef::Op(op);
        let mut p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        p.anchor_timeout = Some(Duration::from_secs(1));
        let t0 = tokio::time::Instant::now();
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::AnWaitTimeout);
        assert!(t0.elapsed() <= Duration::from_secs(1), "{:?}", t0.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_proof_on_disk_does_not_hide_a_credit_through_the_new_voucher_code() {
        // Credited through the new voucher code while the bridge is paused:
        // with the proof on disk, step 8 would wait for the pause to lift
        // before anything looked at the events.
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.voucher_code_moved();
        w.paused(true);
        w.credit_chain_for_mined_deposit();
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert_eq!(s.confirmation.unwrap()["via_events"], true);
        assert_eq!(
            *w.an.sent.lock().unwrap(),
            0,
            "nothing to send: the deposit is credited"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_recipient_that_spent_the_funds_before_the_check_is_still_exit_0() {
        // The credit is the delivered transfer, not the balance: the
        // recipient may have spent it all before step 9 looked.
        let mut w = World::healthy();
        let op = w.proved_operation();
        w.credit_chain_for_mined_deposit();
        w.recipient_spends_everything_after_the_send(7_000_000);
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert_eq!(*w.an.sent.lock().unwrap(), 1, "finalizeDeposit was sent");
        assert!(s.confirmation.is_some());
        let b = s.balance.unwrap();
        assert_eq!(b["before"], "7000000");
        assert_eq!(b["after"], "0", "less than before, and still exit 0");
    }

    #[tokio::test(start_paused = true)]
    async fn a_nackl_deposit_reports_its_own_currency_and_decimals() {
        let mut w = World::healthy();
        let op = w.proved_operation();
        let store = crate::deposit::store::Store::open(w.state.path()).unwrap();
        let mut r = store.load(&op).unwrap();
        r.token_id = 1;
        r.token_decimals = Some(9);
        store.write(&mut r).unwrap();
        w.credit_chain_for_mined_deposit();
        for m in w.an.messages.lock().unwrap().values_mut() {
            for c in m.ecc.iter_mut() {
                c.0 = 1;
            }
        }
        for t in w.an.transactions.lock().unwrap().values_mut() {
            for c in t.ecc_delta.iter_mut() {
                c.0 = 1;
            }
            for m in t.out.iter_mut() {
                for c in m.ecc.iter_mut() {
                    c.0 = 1;
                }
            }
        }
        w.recipient_spends_everything_after_the_send(7_000_000);
        w.an.accounts
            .lock()
            .unwrap()
            .get_mut(&W_ACC)
            .unwrap()
            .ecc
            .push((1, 2_000_000_000));
        for (_, a) in w.an.on_send_accounts.lock().unwrap().iter_mut() {
            a.ecc = vec![(1, 5_000_000_000), (3, 7_000_000)];
        }
        let target = OpRef::Op(op);
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        let s = resume(&p, &w.deps(), &target, None).await.unwrap();
        assert_eq!(
            s.amount,
            UsdcAmount(u128::from(r.params.amount_units)).display_with_decimals(9)
        );
        assert_eq!(s.tx.as_ref().unwrap()["token_id"], 1);
        let b = s.balance.unwrap();
        assert_eq!(b["before"], "2000000000");
        assert_eq!(b["after"], "5000000000");
    }

    fn nackl_record(decimals: Option<u8>) -> OpRecord {
        let mut r = OpRecord::new(
            "op".into(),
            OpParams {
                chain_id: 421_614,
                bridge: Address::ZERO,
                to: "to".into(),
                amount_units: 3_000_000_000,
                token: Address::ZERO,
                an_bridge: "bridge".into(),
                an_network: "net".into(),
            },
            "00".into(),
        );
        r.token_id = 1;
        r.token_decimals = decimals;
        r
    }

    #[test]
    fn a_nackl_summary_counts_nine_decimals() {
        let s = summary(
            &nackl_record(Some(9)),
            None,
            (Some(1_000_000_000), Some(4_000_000_000)),
        );
        assert_eq!(s.amount, "3.000000000");
        let b = s.balance.unwrap();
        assert_eq!(
            (b["before"].as_str(), b["after"].as_str()),
            (Some("1000000000"), Some("4000000000"))
        );
    }

    #[test]
    fn a_record_without_decimals_reads_as_usdc() {
        assert_eq!(
            summary(&nackl_record(None), None, (None, None)).amount,
            "3000.000000"
        );
        let old: OpRecord = serde_json::from_value({
            let mut v = serde_json::to_value(nackl_record(Some(9))).unwrap();
            v.as_object_mut().unwrap().remove("token_decimals");
            v
        })
        .unwrap();
        assert_eq!(old.token_decimals, None);
    }

    // ---- a deposit somebody else finalized while this run was stopped ----

    /// A resume of `op` in `w`.
    fn resuming(w: &World, op: &str) -> (DepositParams, OpRef) {
        let target = OpRef::Op(op.to_string());
        let p = w.params(RunMode::Resume {
            target: target.clone(),
            tx_hash: None,
        });
        (p, target)
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_the_relayer_finalized_is_credited_though_the_bridge_is_paused_now() {
        // The run stopped in the anchor wait; the operator's relayer
        // finalized the deposit, then the owner paused the bridge.
        let mut w = World::healthy();
        let op = w.confirmed_operation();
        w.anchor_after(0);
        w.paused(true);
        w.voucher_deployed();
        w.credit_chain_for_mined_deposit();
        let (mut p, target) = resuming(&w, &op);
        p.anchor_timeout = Some(Duration::from_secs(300));
        let s = resume(&p, &w.deps(), &target, None)
            .await
            .unwrap_or_else(|e| panic!("credited, never exit 31: {e}"));
        assert_eq!(s.confirmation.unwrap()["via_events"], false);
        assert_eq!(
            w.witness_builds(),
            1,
            "the proof is built whoever finalizes"
        );
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Credited);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_finalized_through_a_new_voucher_code_during_the_wait_is_credited_by_events()
    {
        // Only the bridge's DepositFinalized shows it: the recorded voucher
        // address is stale.
        let mut w = World::healthy();
        let op = w.confirmed_operation();
        w.anchor_after(0);
        w.paused(true);
        w.voucher_code_moved();
        w.credit_chain_for_mined_deposit();
        let (mut p, target) = resuming(&w, &op);
        p.anchor_timeout = Some(Duration::from_secs(300));
        let s = resume(&p, &w.deps(), &target, None)
            .await
            .unwrap_or_else(|e| panic!("credited, never exit 31: {e}"));
        assert_eq!(s.confirmation.unwrap()["via_events"], true);
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_finalized_before_its_anchor_was_withdrawn_does_not_wait_forever() {
        // The relayer finalized it, then the owner withdrew the anchor: the
        // block is never accepted again, and nothing bounds the wait.
        let mut w = World::healthy();
        let op = w.confirmed_operation();
        let block = w.mined.as_ref().unwrap().block.hash;
        w.an.accepted_seq
            .lock()
            .unwrap()
            .insert(block, Script::new([false]));
        w.voucher_deployed();
        w.credit_chain_for_mined_deposit();
        let (mut p, target) = resuming(&w, &op);
        p.anchor_timeout = None;
        let s = tokio::time::timeout(
            Duration::from_secs(600),
            resume(&p, &w.deps(), &target, None),
        )
        .await
        .expect("the wait ends at the finalized deposit")
        .unwrap();
        assert!(s.confirmation.is_some());
    }

    /// A confirmed operation whose deposit the relayer finalized, on a
    /// paused bridge, with every read of its voucher failing; its resume.
    fn a_voucher_nobody_can_read() -> (World, String, DepositParams, OpRef) {
        let mut w = World::healthy();
        let op = w.confirmed_operation();
        w.anchor_after(0);
        w.paused(true);
        w.voucher_deployed();
        w.credit_chain_for_mined_deposit();
        let rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        let voucher = hex32(&rec.deposit.unwrap().voucher_account).unwrap();
        w.an.failing_accounts.lock().unwrap().insert(voucher);
        let (mut p, target) = resuming(&w, &op);
        p.anchor_timeout = Some(Duration::from_secs(60));
        (w, op, p, target)
    }

    #[tokio::test(start_paused = true)]
    async fn a_voucher_that_cannot_be_read_leaves_the_events_to_show_the_finalized_deposit() {
        let (w, op, p, target) = a_voucher_nobody_can_read();
        let s = resume(&p, &w.deps(), &target, None)
            .await
            .unwrap_or_else(|e| panic!("credited by its event: {e}"));
        assert_eq!(s.confirmation.unwrap()["via_events"], true);
        assert_eq!(
            w.witness_builds(),
            1,
            "the proof is built whoever finalizes"
        );
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Credited);
    }

    #[tokio::test(start_paused = true)]
    async fn a_voucher_and_events_that_cannot_be_read_are_not_taken_for_a_finalized_deposit() {
        // Nothing can be read: that is not known, and the wait goes on.
        let (w, op, p, target) = a_voucher_nobody_can_read();
        w.an.failing_ext.lock().unwrap().insert(W_BRIDGE_ACC);
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::AnWaitTimeout, "{e}");
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Confirmed);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unprovable_deposit_stays_open_while_its_finalization_cannot_be_read() {
        let mut w = World::healthy();
        let op = w.anchored_operation();
        w.evm
            .witness_errors
            .lock()
            .unwrap()
            .push_back(WitnessError::Final(
                crate::deposit::limits::Unfinalizable::Failed,
            ));
        let rec = Store::open(w.state.path()).unwrap().load(&op).unwrap();
        let voucher = hex32(&rec.deposit.unwrap().voucher_account).unwrap();
        w.an.failing_accounts.lock().unwrap().insert(voucher);
        w.an.fail_ext_out
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (mut p, target) = resuming(&w, &op);
        p.anchor_timeout = Some(Duration::from_secs(10 * 24 * 3600));
        let t0 = tokio::time::Instant::now();
        let e = resume(&p, &w.deps(), &target, None).await.unwrap_err();
        assert!(
            t0.elapsed() < Duration::from_secs(600),
            "{:?}",
            t0.elapsed()
        );
        assert_eq!(e.exit_code(), ExitCode::DepositProofFailed, "{e}");
        assert!(e.to_string().contains("could not be read"), "{e}");
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.stage, OpStage::Anchored, "not closed");
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_whose_proof_cannot_be_built_credits_a_deposit_finalized_meanwhile() {
        let mut w = World::healthy();
        let op = w.anchored_operation();
        w.voucher_deployed();
        w.credit_chain_for_mined_deposit();
        w.evm
            .witness_errors
            .lock()
            .unwrap()
            .push_back(WitnessError::Retry("the RPC lost the block".into()));
        let (p, target) = resuming(&w, &op);
        let s = resume(&p, &w.deps(), &target, None)
            .await
            .unwrap_or_else(|e| panic!("credited: {e}"));
        assert_eq!(s.finalize, Some("already_finalized"), "{s:?}");
        assert!(s.confirmation.is_some());
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_anchored_deposit_the_relayer_finalized_is_credited_without_a_proof() {
        // The proof failed and the run stopped; the relayer finalized the
        // deposit meanwhile. A resume must not build a proof for it.
        let mut w = World::healthy();
        let op = w.anchored_operation();
        w.paused(true);
        w.voucher_deployed();
        w.credit_chain_for_mined_deposit();
        let (p, target) = resuming(&w, &op);
        let s = resume(&p, &w.deps(), &target, None)
            .await
            .unwrap_or_else(|e| panic!("credited: {e}"));
        assert!(s.confirmation.is_some());
        assert_eq!(
            w.witness_builds(),
            1,
            "the proof is built whoever finalizes"
        );
        assert_eq!(*w.an.sent.lock().unwrap(), 0);
    }

    // ---- a work directory that cannot hold the receipt proof ----

    /// A regular file in the world's work directory.
    fn a_file_in(w: &World) -> std::path::PathBuf {
        let file = w.work.path().join("not-a-directory");
        std::fs::write(&file, b"").unwrap();
        file
    }

    #[tokio::test(start_paused = true)]
    async fn a_work_directory_that_is_a_file_is_refused_before_the_wallet() {
        for mode in [RunMode::Fresh, RunMode::DryRun] {
            let w = World::healthy();
            let mut p = w.params(mode.clone());
            p.work_dir = Some(a_file_in(&w));
            let e = run_with(&p, &w.deps(), &mut NeverPairs).await.unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::PreflightRefused, "{mode:?}: {e}");
            assert!(
                e.to_string().contains("--work-dir (BRIDGE_WORK_DIR)"),
                "{e}"
            );
            assert!(e.to_string().contains("os error"), "{e}");
            assert!(
                Store::open(&p.state_dir)
                    .unwrap()
                    .list()
                    .unwrap()
                    .is_empty(),
                "no operation: the wallet was asked for nothing"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_work_directory_that_cannot_be_written_is_refused_before_the_wallet() {
        use std::os::unix::fs::PermissionsExt;
        let w = World::healthy();
        let read_only = w.work.path().join("read-only");
        std::fs::create_dir(&read_only).unwrap();
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut p = w.params(RunMode::Fresh);
        p.work_dir = Some(read_only.clone());
        let r = run_with(&p, &w.deps(), &mut NeverPairs).await;
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o700)).unwrap();
        // SAFETY: geteuid(2) only reads this process's effective user id.
        if unsafe { libc::geteuid() } == 0 {
            return; // root writes there all the same
        }
        let e = r.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused, "{e}");
        assert!(
            e.to_string().contains("--work-dir (BRIDGE_WORK_DIR)"),
            "{e}"
        );
        assert!(e.to_string().contains("Permission denied"), "{e}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_work_directory_is_created_and_left_without_a_probe_file() {
        let w = World::healthy();
        let base = w.work.path().join("new").join("work");
        let mut p = w.params(RunMode::DryRun);
        p.work_dir = Some(base.clone());
        run_with(&p, &w.deps(), &mut NeverPairs).await.unwrap();
        assert!(base.is_dir());
        assert_eq!(
            std::fs::read_dir(&base).unwrap().count(),
            0,
            "no probe file is left"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_that_has_to_prove_refuses_a_work_directory_that_cannot_hold_the_proof() {
        // Named before any chain is read, with the exit of the stage.
        for (at, exit) in [
            (OpStage::Confirmed, ExitCode::AnWaitTimeout),
            (OpStage::Anchored, ExitCode::DepositProofFailed),
        ] {
            let mut w = World::healthy();
            let op = if at == OpStage::Confirmed {
                w.confirmed_operation()
            } else {
                w.anchored_operation()
            };
            // The recorded work directory lies under a regular file now.
            let file = a_file_in(&w);
            let store = Store::open(w.state.path()).unwrap();
            let mut rec = store.load(&op).unwrap();
            rec.work_dir = Some(file.join(&op));
            store.write(&mut rec).unwrap();
            w.evm
                .fail_chain_id
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let (p, target) = resuming(&w, &op);
            let e = tokio::time::timeout(
                Duration::from_secs(600),
                resume(&p, &w.deps(), &target, None),
            )
            .await
            .expect("refused without reading the EVM chain")
            .unwrap_err();
            assert_eq!(e.exit_code(), exit, "{at:?}: {e}");
            assert!(e.to_string().contains(&*file.to_string_lossy()), "{e}");
            assert!(e.to_string().contains(&format!("--resume {op}")), "{e}");
            assert_eq!(store.load(&op).unwrap().stage, at, "unchanged");
        }
    }

    // ---- a deposit a reorg put below the head the request was made at ----

    /// Where the world's deposit lands: below its head at the request,
    /// 1000, above its finalized block, 990, as after a reorg onto a
    /// shorter branch.
    const BELOW_THE_HEAD: u64 = 995;

    /// A new deposit in `w` that confirms at one block and then waits one
    /// second for the anchor.
    fn confirmed_at_one_block(w: &World) -> DepositParams {
        let mut p = w.params(RunMode::Fresh);
        p.confirmations = 1;
        p.anchor_timeout = Some(Duration::from_secs(1));
        p
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_below_the_head_seen_at_the_request_is_found_without_its_hash() {
        // The wallet never returns a hash (EIP-681), or its answer is lost.
        for lost in [WalletError::NoHash, WalletError::Timeout] {
            let mut w = World::healthy();
            let h = w.mined_deposit_in_block(7, W_AMOUNT, BELOW_THE_HEAD, 0x95);
            let a = w.approve_hash();
            w.wallet.send_results.extend([Ok(a), Err(lost.clone())]);
            let p = confirmed_at_one_block(&w);
            let e = run_with(&p, &w.deps(), &mut w.wallet).await.unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::AnWaitTimeout, "{lost:?}: {e}");
            let rec = Store::open(&p.state_dir)
                .unwrap()
                .load(e.op_id().unwrap())
                .unwrap();
            assert_eq!(rec.stage, OpStage::Confirmed);
            assert_eq!(rec.tx.map(|t| t.tx_hash), Some(h));
            assert_eq!(rec.request.unwrap().from_block, 990, "the finalized block");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tx_hash_accepts_a_deposit_below_the_head_seen_at_the_request() {
        let mut w = World::healthy();
        let from = w.wallet.account;
        w.evm.counts.lock().unwrap().insert((from, "pending"), 7);
        let a = w.approve_hash();
        w.wallet
            .send_results
            .extend([Ok(a), Err(WalletError::NoHash)]);
        let p = confirmed_at_one_block(&w);
        // Nothing on chain within --recovery-window-s.
        let e = run_with(&p, &w.deps(), &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositOutcomeUnknown, "{e}");
        let op = e.op_id().unwrap().to_string();
        let h = w.mined_deposit_in_block(7, W_AMOUNT, BELOW_THE_HEAD, 0x95);
        let target = OpRef::Op(op.clone());
        let e = resume(&p, &w.deps(), &target, Some(h)).await.unwrap_err();
        assert_eq!(
            e.exit_code(),
            ExitCode::AnWaitTimeout,
            "bound and confirmed, then the anchor: {e}"
        );
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(rec.tx.map(|t| t.tx_hash), Some(h));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_below_the_head_seen_at_the_request_is_bound_not_nonce_consumed() {
        // The wallet returned a hash and then replaced that transaction; the
        // replacement landed below the head seen at the request, and the
        // slot is used in finalized state.
        let mut w = World::healthy();
        let from = w.wallet.account;
        let replacement = w.mined_deposit_in_block(7, W_AMOUNT, BELOW_THE_HEAD, 0x95);
        let original = B256::repeat_byte(0x55);
        let calldata = deposit_calldata(
            alloy_primitives::Address::repeat_byte(0x7c),
            W_AMOUNT,
            B256::from(W_ACC),
        );
        w.evm
            .txs
            .lock()
            .unwrap()
            .insert(original, deposit_tx(original, from, W_BRIDGE, 7, calldata));
        // Shown to the read that records its nonce, then gone.
        w.evm.vanishing_txs.lock().unwrap().insert(original, 1);
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(original)]);
        let p = confirmed_at_one_block(&w);
        let e = run_with(&p, &w.deps(), &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::AnWaitTimeout, "{e}");
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.stage, OpStage::Confirmed);
        assert_eq!(
            rec.tx,
            Some(TxClaim {
                tx_hash: replacement,
                tx_nonce: 7
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_approve_whose_receipt_cannot_be_read_ends_in_time_and_frees_the_directory() {
        // The wallet returned the approve's hash; the RPC then stays down.
        let mut w = World::healthy();
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a)]);
        w.evm
            .fail_receipts
            .store(u32::MAX, std::sync::atomic::Ordering::SeqCst);
        let p = w.params(RunMode::Fresh);
        let t0 = tokio::time::Instant::now();
        let e = tokio::time::timeout(
            Duration::from_secs(3600),
            run_with(&p, &w.deps(), &mut w.wallet),
        )
        .await
        .expect("--pair-timeout-s must end the approve wait")
        .unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::ApproveFailed, "{e}");
        assert!(t0.elapsed() <= p.pair_timeout, "{:?}", t0.elapsed());
        assert!(
            e.to_string().contains("could not be confirmed in time"),
            "{e}"
        );
        assert!(DirLock::try_take(&p.state_dir).unwrap().is_some());
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.failure.unwrap().reason, FailReason::ApproveFailed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_below_the_observed_nonce_is_left_to_tx_hash_without_its_hash() {
        // The CLI's node showed a pending transaction the wallet did not;
        // the deposit went out with nonce 5, below the 7 observed. Without
        // a hash nothing binds it, nor names it; --tx-hash does.
        let mut w = World::healthy();
        let from = w.wallet.account;
        let h = w.mined_deposit_in_block(5, W_AMOUNT, BELOW_THE_HEAD, 0x95);
        w.evm.counts.lock().unwrap().insert((from, "pending"), 7);
        let a = w.approve_hash();
        w.wallet
            .send_results
            .extend([Ok(a), Err(WalletError::NoHash)]);
        let p = confirmed_at_one_block(&w);
        let e = run_with(&p, &w.deps(), &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositOutcomeUnknown, "{e}");
        assert!(
            !e.to_string().contains(&format!("{h:#x}")),
            "not named: {e}"
        );
        let op = e.op_id().unwrap().to_string();
        assert_eq!(
            Store::open(&p.state_dir).unwrap().load(&op).unwrap().stage,
            OpStage::Requested
        );
        let target = OpRef::Op(op.clone());
        let e = resume(&p, &w.deps(), &target, Some(h)).await.unwrap_err();
        assert_eq!(
            e.exit_code(),
            ExitCode::AnWaitTimeout,
            "bound and confirmed, then the anchor: {e}"
        );
        let rec = Store::open(&p.state_dir).unwrap().load(&op).unwrap();
        assert_eq!(
            rec.tx,
            Some(TxClaim {
                tx_hash: h,
                tx_nonce: 5
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_of_another_amount_below_the_head_is_exit_35_not_nonce_consumed() {
        // As above, but the wallet's replacement deposited another amount,
        // and the chain finalizes past it once the deposit is requested.
        let mut w = World::healthy();
        let from = w.wallet.account;
        let replacement = w.mined_deposit_in_block(7, W_AMOUNT / 2, BELOW_THE_HEAD, 0x95);
        let original = B256::repeat_byte(0x55);
        let calldata = deposit_calldata(
            alloy_primitives::Address::repeat_byte(0x7c),
            W_AMOUNT,
            B256::from(W_ACC),
        );
        w.evm
            .txs
            .lock()
            .unwrap()
            .insert(original, deposit_tx(original, from, W_BRIDGE, 7, calldata));
        w.evm.vanishing_txs.lock().unwrap().insert(original, 1);
        let evm = w.evm.clone();
        let sends = std::sync::atomic::AtomicU32::new(0);
        w.wallet.before_send = Some(Box::new(move || {
            // The approve, then the deposit: finality moves past it.
            if sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                evm.finalized.set([Some(header(1000, 0xf2))]);
            }
        }));
        let a = w.approve_hash();
        w.wallet.send_results.extend([Ok(a), Ok(original)]);
        let p = confirmed_at_one_block(&w);
        let e = run_with(&p, &w.deps(), &mut w.wallet).await.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable, "{e}");
        let rec = Store::open(&p.state_dir)
            .unwrap()
            .load(e.op_id().unwrap())
            .unwrap();
        assert_eq!(rec.tx.map(|t| t.tx_hash), Some(replacement));
        assert_eq!(rec.request.unwrap().from_block, 990);
        assert_eq!(rec.failure.unwrap().reason, FailReason::Mismatch);
    }
}
