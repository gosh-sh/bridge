//! SIGINT, SIGTERM and SIGHUP end a deposit run cleanly: the run's future
//! is dropped, which releases every lock, and the operation stays where
//! its record says, ready for `--resume`. SIGKILL cannot be caught; the
//! kernel releases the locks of a killed process.
//!
//! The handlers stay installed for the rest of the process once
//! [`until_signal`] has run: the run is meant to be the last thing the
//! process does.

use std::{future::Future, path::Path};

use tokio::signal::unix::{signal, Signal as Stream, SignalKind};

use crate::{
    deposit::{
        run,
        store::{OpStage, Store},
        DepositSuccess,
    },
    errors::{CliError, CliResult, ExitCode, Stage},
};

/// A signal that ends a deposit run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// SIGINT: Ctrl-C.
    Int,
    /// SIGTERM: `kill <pid>`, a service manager stopping the run.
    Term,
    /// SIGHUP: the terminal went away.
    Hup,
}

impl Signal {
    /// The signal's name as `kill -l` spells it, with the `SIG` prefix.
    pub fn name(self) -> &'static str {
        match self {
            Signal::Int => "SIGINT",
            Signal::Term => "SIGTERM",
            Signal::Hup => "SIGHUP",
        }
    }
}

/// Resolves when `s` delivers a signal; never, when no handler could be
/// installed (the signal's default action stays in force) or the stream
/// has closed (the runtime is shutting down and nothing arrives any more).
async fn recv(s: &mut Option<Stream>) {
    if let Some(s) = s {
        if s.recv().await.is_some() {
            return;
        }
    }
    std::future::pending::<()>().await
}

/// Runs `fut` to completion, or until SIGINT, SIGTERM or SIGHUP arrives.
/// On a signal `fut` is dropped before this returns, so every lock it held
/// is released.
///
/// The handlers are installed before `fut` is first polled. A signal and
/// the end of `fut` noticed in the same wakeup count as the signal.
pub async fn until_signal<F: Future>(fut: F) -> Result<F::Output, Signal> {
    let mut int = signal(SignalKind::interrupt()).ok();
    let mut term = signal(SignalKind::terminate()).ok();
    let mut hup = signal(SignalKind::hangup()).ok();
    tokio::select! {
        biased;
        () = recv(&mut int) => Err(Signal::Int),
        () = recv(&mut term) => Err(Signal::Term),
        () = recv(&mut hup) => Err(Signal::Hup),
        out = fut => Ok(out),
    }
}

/// The exit code of a run that stops with its operation at `stage` (the
/// last one on disk), or with no operation at all: before the wallet was
/// asked 2, while the EVM outcome is open 30, waiting for the Acki Nacki
/// side 31, proving 32, from the proof on 34.
pub fn exit_for(stage: Option<OpStage>) -> ExitCode {
    match stage {
        None | Some(OpStage::Reserved) => ExitCode::PreflightRefused,
        Some(OpStage::Requested | OpStage::Signed | OpStage::Abandoned) => {
            ExitCode::DepositOutcomeUnknown
        },
        Some(OpStage::Confirmed) => ExitCode::AnWaitTimeout,
        Some(OpStage::Anchored) => ExitCode::DepositProofFailed,
        Some(OpStage::Proved | OpStage::Finalizing | OpStage::Credited | OpStage::Failed) => {
            ExitCode::CreditUnconfirmed
        },
    }
}

/// What a run stopped by `sig` answers. `op` is the operation the run was
/// driving, if it had created or resumed one by then. An operation that
/// has ended answers as the run that ended it did: a credited one with its
/// summary, a closed one with its recorded code and message. Otherwise the
/// exit code follows the stage its record in `state_dir` says.
///
/// A record that cannot be read leaves the stage unknown: that is exit 34,
/// the code for an outcome that is not known, and never "nothing was sent".
pub fn interrupted(sig: Signal, state_dir: &Path, op: Option<String>) -> CliResult<DepositSuccess> {
    let Some(op) = op else {
        return Err(CliError::Preflight {
            reason: format!(
                "interrupted by {} before the wallet was asked (nothing was sent)",
                sig.name()
            ),
            source: None,
        });
    };
    let rec = match Store::open(state_dir).and_then(|s| s.load(&op)) {
        Ok(rec) => rec,
        Err(e) => {
            let why = e.into_reason();
            return Err(CliError::deposit(
                ExitCode::CreditUnconfirmed,
                Stage::Deposit,
                Some(&op),
                format!(
                    "interrupted by {}; the record could not be read ({why}), so how far the \
                     operation got is unknown; continue with --resume {op}",
                    sig.name()
                ),
            ));
        },
    };
    let stage = rec.stage;
    match stage {
        OpStage::Credited => return Ok(run::summary(&rec, None, (None, None))),
        OpStage::Failed => return Err(run::terminal(&rec)),
        _ => {},
    }
    // A send of an earlier step 8 may have executed whatever stage a way back
    // to the deposit's confirmation left the record in.
    let exit = match exit_for(Some(stage)) {
        ExitCode::AnWaitTimeout | ExitCode::DepositProofFailed if run::may_have_executed(&rec) => {
            ExitCode::CreditUnconfirmed
        },
        exit => exit,
    };
    Err(match exit {
        ExitCode::PreflightRefused => CliError::Preflight {
            reason: format!(
                "interrupted by {} before the deposit was requested (an approve may have been \
                 sent; no USDC moved)",
                sig.name()
            ),
            source: None,
        },
        exit => CliError::deposit(
            exit,
            Stage::Deposit,
            Some(&op),
            format!(
                "interrupted by {} at stage {stage:?}; the operation is recorded, continue with \
                 --resume {op}",
                sig.name()
            ),
        ),
    })
}

/// Operation records at a chosen stage, for this module's tests.
#[cfg(test)]
pub mod tests_support {
    use std::path::Path;

    use alloy_primitives::{Address, Bytes, B256, U256};

    use crate::deposit::store::{
        CreditInfo, DepositInfo, FailReason, Failure, FinalizeInfo, OpParams, OpRecord, OpStage,
        RequestInfo, Store, TxClaim,
    };

    /// Writes an operation that has reached `stage` into the store at
    /// `state_dir`, with the fields that stage cannot exist without, and
    /// returns its id.
    pub fn record_at(state_dir: &Path, stage: OpStage) -> String {
        let store = Store::open(state_dir).unwrap();
        let mut rec = OpRecord::new(
            Store::new_op_id(),
            OpParams {
                chain_id: 11_155_111,
                bridge: Address::repeat_byte(0xb1),
                to: format!("{}::{}", "00".repeat(32), "a3".repeat(32)),
                amount_units: 12_500_000,
                token: alloy_primitives::Address::repeat_byte(0x7c),
                an_bridge: "1a".repeat(32),
                an_network: "https://shellnet.ackinacki.org:443".into(),
            },
            "bd44".into(),
        );
        rec.stage = stage;
        rec.from = Some(Address::repeat_byte(0x11));
        rec.request = Some(RequestInfo {
            nonce_before: 7,
            from_block: 100,
            calldata: Bytes::from_static(&[0xa4, 0x1d, 0x02, 0x29]),
            wallet_hash: None,
        });
        rec.tx = Some(TxClaim {
            tx_hash: B256::repeat_byte(2),
            tx_nonce: 7,
        });
        rec.deposit = Some(DepositInfo {
            deposit_id: U256::from(5),
            block_number: 101,
            block_hash: B256::repeat_byte(3),
            block_log_index: 0,
            receipt_log_index: 1,
            voucher_account: "ee".repeat(32),
        });
        // A record has sends on it from step 8 on.
        rec.finalize =
            matches!(stage, OpStage::Finalizing | OpStage::Credited).then(|| FinalizeInfo {
                voucher_code_hash: "bd44".into(),
                voucher_account: "ee".repeat(32),
                sends: 1,
                accepted: true,
                refused_txs: vec![],
                settled_sends: 0,
                accepted_txs: vec![],
                accepted_untraced: false,
            });
        rec.credit = Some(CreditInfo {
            confirm_tx: "c1".repeat(32),
            delivery_tx: "d1".repeat(32),
            via_events: false,
        });
        if stage == OpStage::Failed {
            rec.failure = Some(Failure {
                at: OpStage::Anchored,
                reason: FailReason::Unprovable,
                detail: "the deposit cannot be finalized from its receipt".into(),
                exit: 35,
            });
        }
        store.write(&mut rec).unwrap();
        rec.op_id
    }
}

// No test here installs a signal handler: tokio keeps one for the life of
// the process, and a test binary that swallows SIGINT and SIGTERM outlives
// the `timeout` and the Ctrl-C meant to stop it.
#[cfg(test)]
mod tests {
    use super::{tests_support::record_at, *};

    /// Every stage an operation can be in.
    const STAGES: [OpStage; 10] = [
        OpStage::Reserved,
        OpStage::Requested,
        OpStage::Signed,
        OpStage::Confirmed,
        OpStage::Anchored,
        OpStage::Proved,
        OpStage::Finalizing,
        OpStage::Credited,
        OpStage::Failed,
        OpStage::Abandoned,
    ];

    #[test]
    fn the_exit_code_follows_the_last_recorded_stage() {
        let table = [
            (None, 2),
            (Some(OpStage::Reserved), 2),
            (Some(OpStage::Requested), 30),
            (Some(OpStage::Signed), 30),
            (Some(OpStage::Abandoned), 30),
            (Some(OpStage::Confirmed), 31),
            (Some(OpStage::Anchored), 32),
            (Some(OpStage::Proved), 34),
            (Some(OpStage::Finalizing), 34),
            (Some(OpStage::Credited), 34),
            (Some(OpStage::Failed), 34),
        ];
        for (stage, exit) in table {
            assert_eq!(exit_for(stage).as_i32(), exit, "{stage:?}");
        }
        assert_eq!(
            table.len(),
            STAGES.len() + 1,
            "a row per stage and one for none"
        );
    }

    #[test]
    fn signals_are_named_as_the_shell_names_them() {
        assert_eq!(Signal::Int.name(), "SIGINT");
        assert_eq!(Signal::Term.name(), "SIGTERM");
        assert_eq!(Signal::Hup.name(), "SIGHUP");
    }

    #[test]
    fn an_interruption_before_any_operation_sent_nothing() {
        let d = tempfile::tempdir().unwrap();
        let e = interrupted(Signal::Int, d.path(), None).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::PreflightRefused);
        let m = e.to_string();
        assert!(m.contains("SIGINT"), "{m}");
        assert!(m.contains("nothing was sent"), "{m}");
    }

    #[test]
    fn an_interruption_answers_with_the_recorded_stage_and_how_to_resume() {
        // An operation that has ended answers from its record: see below.
        for stage in STAGES
            .into_iter()
            .filter(|s| !matches!(s, OpStage::Credited | OpStage::Failed))
        {
            let d = tempfile::tempdir().unwrap();
            let op = record_at(d.path(), stage);
            let e = interrupted(Signal::Term, d.path(), Some(op.clone())).unwrap_err();
            assert_eq!(e.exit_code(), exit_for(Some(stage)), "{stage:?}");
            let m = e.to_string();
            assert!(m.contains("SIGTERM"), "{m}");
            if stage == OpStage::Reserved {
                // The deposit was not requested, but an approve may have been.
                assert!(
                    m.contains(
                        "before the deposit was requested (an approve may have been sent; no USDC \
                         moved)"
                    ),
                    "{m}"
                );
                assert!(!m.contains("nothing was sent"), "{m}");
                continue;
            }
            assert!(!m.contains("nothing was sent"), "{m}");
            assert!(m.contains(&format!("at stage {stage:?};")), "{m}");
            assert!(m.contains(&format!("--resume {op}")), "{m}");
            assert_eq!(e.op_id(), Some(op.as_str()));
        }
    }

    #[test]
    fn an_interruption_after_a_way_back_from_step_8_counts_the_sends_on_record() {
        // A 224 sent the run back to the deposit's confirmation: the stage is
        // behind Finalizing, and a send of step 8 may have executed.
        for stage in [OpStage::Confirmed, OpStage::Anchored] {
            let d = tempfile::tempdir().unwrap();
            let op = record_at(d.path(), stage);
            let store = Store::open(d.path()).unwrap();
            let mut rec = store.load(&op).unwrap();
            rec.finalize = Some(crate::deposit::store::FinalizeInfo {
                voucher_code_hash: "bd44".into(),
                voucher_account: "ee".repeat(32),
                sends: 1,
                accepted: false,
                refused_txs: vec![],
                settled_sends: 0,
                accepted_txs: vec![],
                accepted_untraced: false,
            });
            store.write(&mut rec).unwrap();
            let e = interrupted(Signal::Term, d.path(), Some(op)).unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed, "{stage:?}: {e}");
        }
    }

    #[test]
    fn an_interruption_after_the_operation_was_closed_answers_with_its_recorded_exit() {
        let d = tempfile::tempdir().unwrap();
        let op = record_at(d.path(), OpStage::Failed); // exit 35, recorded
        let e = interrupted(Signal::Int, d.path(), Some(op.clone())).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::DepositUnprovable);
        let m = e.to_string();
        assert!(
            m.contains("the deposit cannot be finalized from its receipt"),
            "{m}"
        );
        assert!(!m.contains("--resume"), "{m}");
        assert!(!m.contains("nothing was sent"), "{m}");
        assert_eq!(e.op_id(), Some(op.as_str()));
    }

    #[test]
    fn an_interruption_after_the_credit_answers_with_the_summary() {
        let d = tempfile::tempdir().unwrap();
        let op = record_at(d.path(), OpStage::Credited);
        let s = interrupted(Signal::Int, d.path(), Some(op.clone())).unwrap();
        assert_eq!(s.op_id.as_deref(), Some(op.as_str()));
        assert!(!s.dry_run && !s.abandoned);
        let c = s.confirmation.expect("the credit's confirmation");
        assert_eq!(c["confirm_tx"], "c1".repeat(32));
    }

    #[test]
    fn an_operation_whose_record_cannot_be_read_is_not_said_to_have_sent_nothing() {
        let d = tempfile::tempdir().unwrap();
        let op = crate::deposit::store::Store::new_op_id(); // never written
        let e = interrupted(Signal::Hup, d.path(), Some(op.clone())).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::CreditUnconfirmed);
        let m = e.to_string();
        assert!(m.contains("SIGHUP"), "{m}");
        assert!(!m.contains("nothing was sent"), "{m}");
        assert!(m.contains("could not be read (deposit operation"), "{m}");
        assert!(m.contains(&format!("--resume {op}")), "{m}");
    }
}
