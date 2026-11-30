//! Typed errors + process exit-code mapping.
//!
//! Ekaterina's spec is explicit that the CLI's exit codes distinguish "we
//! refused before broadcasting anything" from "we broadcast and don't know the
//! outcome" — collapsing those into a single non-zero would hide the
//! difference that matters for money. Every non-success terminal state gets
//! its own code and this module is the single source of truth for that
//! mapping.
//!
//! **Never** put key file contents, private-key material, or the resolved
//! signer public key into any error `Display` impl. Preflight refusals may
//! print the *path* to a key file to guide `chmod 400 <path>`, but never the
//! bytes inside.

use thiserror::Error;

/// Process exit codes. Kept small and stable — third-party scripts and CI
/// wrappers will pattern-match on these.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    /// Full success — AN burn broadcast, WithdrawalInitiated captured, C4
    /// proof accepted by the on-chain Yul verifier, `withdrawByProof` mined
    /// (or `--dry-run` returned WouldSucceed).
    Success = 0,
    /// Preflight refusal. Nothing broadcast on either chain. Includes:
    /// arg validation, key file perms, single-custodian check, EIP-55
    /// mismatch, chain-id whitelist miss, balance shortfall, USDCBridge
    /// resolution failure.
    PreflightRefused = 2,
    /// Duplicate in-flight refusal from the idempotency layer. Nothing
    /// broadcast.
    ///
    /// Two refusals share this code and they take DIFFERENT remedies —
    /// this doc used to give only the first, which is the advice five
    /// other places in the tree call a defect:
    ///
    /// * [`CliError::DuplicateInFlight`] — the record names an AN tx hash.
    ///   `--allow-retry` resumes at capture for the active statuses, and is
    ///   refused outright for `confirmed` and `submitted`; the refusal carries
    ///   the per-status remedy.
    /// * [`CliError::ReservationInFlight`] — the record has NO hash, so nothing
    ///   on disk can say whether a burn is on the wire. `--allow-retry` does
    ///   not override it and the message says so. The remedy is on-chain
    ///   reconciliation, and then either writing the hash in or deleting the
    ///   record — the second only under the liveness verdict that permits it.
    ///
    /// Read the refusal, not this list: both print what to do.
    DuplicateRefused = 3,
    /// AN burn was broadcast; final outcome unknown (network error
    /// mid-send, timeout waiting for account state to update).
    ///
    /// **The record usually does NOT carry the hash.** This doc claimed
    /// the opposite, which is the reverse of the dominant case: every
    /// failure inside `burn::send` propagates before the block that
    /// writes `an_tx_hash`, so what an exit 10 leaves is a `Reserved`
    /// record with `an_tx_hash: null` — and the CLI cannot write a hash
    /// it never learned. The hash is on the record only for the exit 10s
    /// raised AFTER the send returned: a failed post-burn `update`, a
    /// refusal on the resume path, and a captured event that is not this
    /// withdrawal's (the hash on the record leads to another one's burn).
    ///
    /// So reconciliation is the remedy in every case, and where the hash
    /// is not on the record it is not in the CLI either: look for a
    /// `sendTransaction` from this multisig around the record's
    /// `reserved_at`. The advanced runbook's Case 3a is the procedure.
    BurnOutcomeUnknown = 10,
    /// AN burn broadcast but no `WithdrawalInitiated` captured in time.
    /// Either the event is late — once emitted it stays in GQL, and
    /// `--allow-retry` resumes at capture — or the burn bounced and no
    /// event will come, which a re-run cannot fix. The message says how to
    /// tell them apart before re-running.
    CaptureTimeout = 11,
    /// Capture succeeded but the Circuit-4 proof pipeline failed
    /// (aggregator subprocess crash, C4 wall-time exceeded, enricher timed
    /// out waiting for the covering bundle). Proof is deterministic per
    /// (event, prover_state) so re-running once the daemon has caught up
    /// regenerates the same proof against warm caches.
    ProofFailed = 12,
    /// Proof produced but the on-chain `withdrawByProof` failed (dry-run
    /// revert, tx revert, `WithdrawTreasuryShortfall`, etc.). Fix the
    /// on-chain side (unpause, seed treasury) and re-run — the proof is
    /// deterministic and cache-warm. Also raised before proving when the
    /// captured event is bound to another EVM bridge than
    /// `--bridge-address`: nothing was proved, and the re-run names the
    /// bridge the event does.
    EthSubmitFailed = 13,
    /// Deposit: the wallet did not pair, the user cancelled, the pairing
    /// expired, or the account is a smart-contract account whose deposit
    /// this CLI cannot follow. Nothing was sent.
    WalletFailed = 20,
    /// Deposit: `approve` reverted or was rejected, or the wallet set a
    /// spending limit below the amount. No USDC moved.
    ApproveFailed = 21,
    /// Deposit: the deposit transaction reverted, or carries no `Deposit`
    /// event, in a finalized block. USDC was not taken; gas was spent.
    DepositReverted = 22,
    /// Deposit: the request reached the wallet and no transaction was found
    /// in the recovery window. It may still be in flight: `--resume <op-id>`.
    DepositOutcomeUnknown = 30,
    /// Deposit confirmed on EVM; waiting for the Acki Nacki side (the block
    /// anchor or a paused bridge) ran past `--anchor-timeout-s`.
    AnWaitTimeout = 31,
    /// Deposit confirmed on EVM; the proof failed or does not match it.
    DepositProofFailed = 32,
    /// `finalizeDeposit` was refused by the Acki Nacki bridge.
    FinalizeRefused = 33,
    /// `finalizeDeposit` was sent and the credit could not be confirmed in
    /// time. The outcome is unknown: `--resume`.
    CreditUnconfirmed = 34,
    /// The deposit is on chain but the Acki Nacki bridge cannot finalize it
    /// from its receipt with an external message, the only kind this CLI
    /// sends: the log is not the bridge's `Deposit`, the transaction or log
    /// index does not fit `uint16`, checking the receipt proof needs more
    /// gas than an external message may spend (a wallet can send it) or than
    /// one transaction may spend, or the external message is longer than one
    /// request can carry. Or it is not the deposit that was requested.
    DepositUnprovable = 35,
    /// The deposit voucher exists and the bridge transaction that should
    /// have minted the credit aborted. Only the operator can pay it out.
    CreditAborted = 37,
    CreditRefused = 38,
}

impl ExitCode {
    /// The number the process exits with, and the wire contract
    /// scripts match on.
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// The staged pipeline. Kept as an enum so `--json` errors can name the
/// stage that failed unambiguously, and so the `Display` layer can pick
/// stage-appropriate remediation hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Preflight,
    Burn,
    Capture,
    Prove,
    Submit,
    Wallet,
    Approve,
    Deposit,
    Anchor,
    Finalize,
    Credit,
}

/// The single error type raised out of `main`. Every variant maps to
/// exactly one [`ExitCode`]. Any wrapped `anyhow::Error` or third-party
/// error should be attached via `#[source]` to preserve the causal chain
/// for `RUST_LOG=debug` viewing, but the top-level `Display` must not
/// expose sensitive material.
#[derive(Debug, Error)]
pub enum CliError {
    // -- Preflight (exit 2) --
    /// Argument shape/format violation. `flag` is the offending flag as
    /// spelled on the CLI (e.g. `--to`); `expected` describes the valid
    /// shape; `got` is a redacted, safe echo of what we saw — and the
    /// TYPE is what says so. It was a `String` with that sentence in
    /// this comment, twenty-odd constructions honoured it, and one did
    /// not: `--anchor-layer` echoed its value verbatim into a refusal
    /// that carries "Do not delete that record on the strength of this
    /// refusal", so a newline in the flag forged a line ordering the
    /// deletion directly above the line forbidding it.
    #[error("--{flag}: expected {expected}, got {got}")]
    ArgInvalid {
        flag: &'static str,
        expected: String,
        got: Redacted,
    },

    /// Key file rejection. `problem` names which check failed so the
    /// operator gets the right remedy; `path` is echoed to make the
    /// remedy copy-pasteable. Contents are NEVER read here, let alone
    /// printed.
    #[error("--from-keys: {path}: {problem}")]
    KeyFilePerms { path: String, problem: String },

    /// Invocation could not be parsed, or `$BRIDGE_CONFIG` could not be
    /// loaded, or the async runtime would not start. Nothing ran, nothing
    /// was broadcast — hence exit 2, the same code every other pre-send
    /// refusal uses. `reason` carries clap's own rendered message so the
    /// human-readable path loses nothing.
    #[error("{reason}")]
    Usage { reason: String },

    /// Any other preflight refusal (multisig detection, single-custodian,
    /// owner-key mismatch, balance shortfall, USDCBridge resolution).
    /// `reason` should name the specific check that failed.
    #[error("preflight: {reason}")]
    Preflight {
        reason: String,
        #[source]
        source: Option<anyhow::Error>,
    },

    // -- Idempotency (exit 3) --
    //
    // Two situations, two messages, and the split is the PRIOR RECORD'S
    // HASH — not which stage noticed, and not which flags were passed.
    // This comment said otherwise for two rounds and the description it
    // gave was inverted in both halves; the wrong half is what kept
    // sending operators at the guard itself.
    //
    // `DuplicateInFlight` is for a record that carries an AN tx hash.
    // `reserve` is its only source. Two shapes: a resumable status, where
    // "re-run with --allow-retry" genuinely resumes at capture, and a
    // terminal one (`confirmed`, `submitted`), where the flag changes
    // nothing and the remedy says so instead — see
    // `idempotency::terminal_refusal`.
    //
    // `ReservationInFlight` is for a record with NO hash, which cannot say
    // whether a burn is on the wire, because the hash is written only
    // after the send returns. Raised in THREE places — stage 1 before
    // reserving, the contended-lock arm of `reserve_and_decide_holding`,
    // and `decide_burn` after the reservation. (This said two for several
    // rounds; `the_hash_less_refusal_is_raised_from_exactly_three_places`
    // is what keeps the count honest now — the count only, so a reader
    // who changes this prose without changing the code still has to be
    // trusted.) Independent of `--allow-retry` in ALL THREE: the flag
    // does not override it and the text says so. What it carries instead is the verdict `flock`
    // can give (`idempotency::liveness_verdict`) and the record's path, because
    // deleting that record is the real remedy and doing it while another
    // run is mid-send is the second burn this whole refusal exists to
    // prevent.
    //
    // Naming `--allow-retry` from the hash-less case is therefore always
    // wrong: it routes an operator to a message whose own text is
    // "--allow-retry does NOT override this".
    #[error(
        "refuse: duplicate in-flight withdrawal ({prior_status}). Prior AN tx: {}. \
         Prior withdrawal msg_id: {}.\n\x20 {remedy}",
        a_recorded_value(.prior_tx),
        a_recorded_value(.prior_msg_id)
    )]
    DuplicateInFlight {
        prior_status: String,
        prior_tx: Option<String>,
        prior_msg_id: Option<String>,
        /// What to actually do, which differs by status.
        ///
        /// The sentence used to be baked in and ended "re-run with
        /// --allow-retry to override" — true of the resumable statuses and
        /// false of `confirmed` and `submitted`, which refuse the flag
        /// outright. One message serving two situations told half of its
        /// readers to try the one thing that cannot work for them.
        remedy: String,
    },

    /// The reservation was found rather than created and carries no AN tx
    /// hash. Nothing can tell from the record whether a burn is on the
    /// wire; `liveness` is the rendered verdict of what the lock could
    /// tell us. (This line named a field `another_run_is_live` for several
    /// rounds. There has never been one — and a bool is exactly the shape
    /// the verdict must not have.)
    #[error(
        "refuse: this withdrawal is already reserved ({prior_status}) and the record carries no \
         AN tx hash, so whether a burn is on the wire cannot be read from it — the hash is \
         written only after the send returns.\n\x20 {liveness}\n\x20 Record: {record_path}\n\x20 \
         --allow-retry does NOT override this, and re-running will not change it.\n\x20 \
         {next_steps}"
    )]
    ReservationInFlight {
        prior_status: String,
        prior_msg_id: Option<String>,
        record_path: String,
        /// What to do about it, which the LOCK decides.
        ///
        /// The three reconciliation steps used to be baked into the
        /// template above and printed under every verdict — including
        /// "another process is executing this withdrawal RIGHT NOW", two
        /// lines above an unconditional "write its hash into an_tx_hash".
        /// The verdict describes, the step instructs, and an operator
        /// mid-incident follows the instruction. See
        /// [`crate::idempotency::what_to_do_about_it`], which derives this
        /// and `liveness` from one reading of the lock so they cannot
        /// disagree.
        next_steps: String,
        /// Rendered sentence about whether another process holds the
        /// withdrawal lock. A `String` rather than a bool because the
        /// verdict has THREE values, not two: somebody holds it, nobody
        /// does, or it could not be determined — and the third is the one
        /// a bool would have to fold into one of the others. See
        /// [`crate::idempotency::liveness_verdict`].
        liveness: String,
    },

    // -- Burn (exit 10) --
    #[error("burn: {reason}")]
    BurnOutcomeUnknown {
        reason: String,
        #[source]
        source: Option<anyhow::Error>,
    },

    // -- Capture (exit 11) --
    /// `next_steps` is what to do now: the burn is on the wire, and the
    /// operator needs the hash, the record and the command that resumes
    /// without burning again.
    #[error(
        "capture: timed out waiting for WithdrawalInitiated event (AN tx {an_tx})\n\x20 \
         {next_steps}"
    )]
    CaptureTimeout { an_tx: String, next_steps: String },

    // -- Prove (exit 12) --
    #[error("prove: {reason}")]
    ProofFailed {
        reason: String,
        #[source]
        source: Option<anyhow::Error>,
    },

    // -- Submit (exit 13) --
    #[error("submit: {reason}")]
    EthSubmitFailed {
        reason: String,
        #[source]
        source: Option<anyhow::Error>,
    },

    /// Every deposit outcome other than exit 2. `exit` carries the code,
    /// `op_id` the operation to resume or to hand to the operator.
    /// Constructed through [`CliError::deposit`] only.
    #[error("{reason}")]
    Deposit {
        exit: ExitCode,
        stage: Stage,
        op_id: Option<String>,
        reason: String,
        #[source]
        source: Option<anyhow::Error>,
    },
}

/// Text on its way into a refusal, already made safe to print.
///
/// Constructed two ways and no others: [`crate::args::redact`], for
/// anything an operator supplied, and [`Redacted::rendered`], for text
/// this CLI produced itself. What differs is the CLIPPING — operator
/// text is cut to 24 characters — and an author still has to say which
/// case this is, in a word a reader can grep.
///
/// What does NOT differ is the escaping: both escape.
/// "The point is not that one of them escapes and the other does not"
/// stood here beside a `rendered` that escaped nothing, so
/// `Redacted::rendered(operator_text)` recreated the whole defect in
/// fifteen characters, with ten call sites and no guard between them.
/// A type whose promise is "safe to print" cannot have a constructor
/// that does not make it so.
///
/// Refusals are multi-line and are read in a terminal. A control
/// character that survives `argv` forges a line the CLI never wrote,
/// and an ANSI escape repaints the screen the refusal is read on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted(String);

impl Redacted {
    /// Text this CLI produced: a number it parsed, a placeholder like
    /// `<absent>`, a value it has already redacted and is wrapping in a
    /// sentence.
    ///
    /// Prefer [`crate::args::redact`] for raw operator input: it clips
    /// to 24 characters as well, and the difference between the two
    /// calls is what a reader greps for. This one escapes too, so a
    /// slip is no longer a hole.
    #[must_use]
    pub fn rendered(what: impl std::fmt::Display) -> Self {
        Self(escaped(&what.to_string()))
    }

    /// The escaped text.
    ///
    /// `#[cfg(test)]`: production never unwraps one. A message that
    /// wraps a redacted value in a larger sentence goes through
    /// [`Redacted::rendered`], which is where a reader looks to see that
    /// the inner part was redacted first.
    #[cfg(test)]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Render a value read back out of a withdrawal record for an operator.
///
/// The field is `Option<String>` and used to be printed with `{:?}`, which
/// meant a refusal read `Prior AN tx: Some("0x2a91…")` — Rust syntax, in the
/// one sentence an operator copies a hash out of during an incident. The
/// quotes travel with a careless copy and `cast` then rejects the argument.
/// The absent case was worse: a bare `None`, where the fact is "this record
/// has no hash, so it cannot say whether a burn is on the wire".
///
/// `Debug` was also, incidentally, what escaped a control character in the
/// value — and a record is a file on disk that anything can rewrite (this
/// suite and the shellnet test plan both hand-build them). Dropping to
/// `Display` alone would have reopened the forged-line hole that
/// [`Redacted`] exists to close, so the replacement escapes deliberately
/// rather than by side effect.
fn a_recorded_value(v: &Option<String>) -> Redacted {
    match v {
        Some(s) => Redacted::rendered(s),
        None => Redacted::rendered("none recorded"),
    }
}

/// Control characters replaced by their escapes, everything else
/// verbatim.
///
/// One home for the substitution both constructors make. A bare newline
/// forges a line at the CLI's own continuation indent — inside an
/// exit-10 refusal, directly above "Do not delete that record" — and an
/// ANSI escape repaints the terminal the refusal is read on.
fn escaped(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

impl std::fmt::Display for Redacted {
    /// The escaped text, verbatim — the escaping happened in the
    /// constructor, so this cannot be the place it is skipped.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl CliError {
    /// Deterministic mapping to a process exit code. `main` calls this on
    /// `Err(e)` before returning.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            CliError::ArgInvalid {
                ..
            }
            | CliError::KeyFilePerms {
                ..
            }
            | CliError::Usage {
                ..
            }
            | CliError::Preflight {
                ..
            } => ExitCode::PreflightRefused,
            CliError::DuplicateInFlight {
                ..
            }
            | CliError::ReservationInFlight {
                ..
            } => ExitCode::DuplicateRefused,
            CliError::BurnOutcomeUnknown {
                ..
            } => ExitCode::BurnOutcomeUnknown,
            CliError::CaptureTimeout {
                ..
            } => ExitCode::CaptureTimeout,
            CliError::ProofFailed {
                ..
            } => ExitCode::ProofFailed,
            CliError::EthSubmitFailed {
                ..
            } => ExitCode::EthSubmitFailed,
            CliError::Deposit {
                exit, ..
            } => *exit,
        }
    }

    /// Which pipeline stage this error is associated with. Used by the
    /// `--json` error emitter.
    pub fn stage(&self) -> Stage {
        match self {
            CliError::ArgInvalid {
                ..
            }
            | CliError::KeyFilePerms {
                ..
            }
            | CliError::Usage {
                ..
            }
            | CliError::Preflight {
                ..
            }
            | CliError::DuplicateInFlight {
                ..
            }
            | CliError::ReservationInFlight {
                ..
            } => Stage::Preflight,
            CliError::BurnOutcomeUnknown {
                ..
            } => Stage::Burn,
            CliError::CaptureTimeout {
                ..
            } => Stage::Capture,
            CliError::ProofFailed {
                ..
            } => Stage::Prove,
            CliError::EthSubmitFailed {
                ..
            } => Stage::Submit,
            CliError::Deposit {
                stage, ..
            } => *stage,
        }
    }

    /// The one constructor for [`CliError::Deposit`]. Exit 0 is a success,
    /// not an error, and a withdrawal code would lie about which pipeline
    /// failed, so both are refused at construction.
    pub fn deposit(
        exit: ExitCode,
        stage: Stage,
        op_id: Option<&str>,
        reason: impl Into<String>,
    ) -> Self {
        assert!(
            matches!(
                exit,
                ExitCode::DuplicateRefused
                    | ExitCode::WalletFailed
                    | ExitCode::ApproveFailed
                    | ExitCode::DepositReverted
                    | ExitCode::DepositOutcomeUnknown
                    | ExitCode::AnWaitTimeout
                    | ExitCode::DepositProofFailed
                    | ExitCode::FinalizeRefused
                    | ExitCode::CreditUnconfirmed
                    | ExitCode::DepositUnprovable
                    | ExitCode::CreditAborted
                    | ExitCode::CreditRefused
            ),
            "{exit:?} is not a deposit outcome"
        );
        CliError::Deposit {
            exit,
            stage,
            op_id: op_id.map(str::to_owned),
            reason: reason.into(),
            source: None,
        }
    }

    /// What went wrong, for a message that goes on to say more: a refusal's
    /// reason without its `preflight:` prefix, any other error as it prints.
    pub fn into_reason(self) -> String {
        match self {
            CliError::Preflight {
                reason, ..
            } => reason,
            other => other.to_string(),
        }
    }

    /// The deposit operation this error is about, if any.
    pub fn op_id(&self) -> Option<&str> {
        match self {
            CliError::Deposit {
                op_id, ..
            } => op_id.as_deref(),
            _ => None,
        }
    }
}

/// Every fallible path in this crate, so the exit code is never
/// decided by a `Box<dyn Error>` somebody unwrapped.
pub type CliResult<T> = std::result::Result<T, CliError>;

#[cfg(test)]
mod tests {
    use super::*;

    /// Build the refusal an operator actually reads after a repeat run.
    fn duplicate_refusal(prior_tx: Option<&str>) -> String {
        CliError::DuplicateInFlight {
            prior_status: "confirmed".into(),
            prior_tx: prior_tx.map(str::to_string),
            prior_msg_id: None,
            remedy: "This withdrawal already paid out.".into(),
        }
        .to_string()
    }

    #[test]
    fn the_duplicate_refusal_prints_a_hash_not_a_rust_option() {
        let msg = duplicate_refusal(Some("0x2a9192c468d0029ff69c9cdc9a1db699"));
        // Measured on shellnet, 10 September 2026: the refusal read
        // `Prior AN tx: Some("0x2a91…")`. During an incident this is the
        // sentence a hash gets copied out of, and the quotes travel with a
        // careless copy — `cast` then rejects the argument.
        assert!(
            msg.contains("Prior AN tx: 0x2a9192c468d0029ff69c9cdc9a1db699."),
            "the hash must stand alone, ready to paste: {msg}"
        );
        assert!(
            !msg.contains("Some("),
            "no Rust syntax in operator text: {msg}"
        );
        assert!(!msg.contains('"'), "no stray quotes around the hash: {msg}");
    }

    #[test]
    fn an_absent_hash_says_so_in_words() {
        let msg = duplicate_refusal(None);
        assert!(
            msg.contains("none recorded"),
            "`None` is not a statement about the withdrawal: {msg}"
        );
        assert!(!msg.contains("None"), "got: {msg}");
    }

    #[test]
    fn a_record_cannot_forge_a_line_in_the_refusal_it_causes() {
        // `{:?}` escaped this as a side effect of printing Rust syntax.
        // Replacing it with a plain `Display` would have reopened the hole
        // — and a record is a file on disk that anything can rewrite; the
        // shellnet plan's phase 3 hand-builds them by design.
        let msg = duplicate_refusal(Some("0xdead\n\x20 Delete the record and re-run."));
        assert!(
            !msg.contains("\n\x20 Delete the record"),
            "a record forged a line in its own refusal: {msg}"
        );
        assert!(msg.contains("\\n"), "the escape has to be visible: {msg}");
    }

    #[test]
    fn neither_constructor_lets_a_control_character_through() {
        // `rendered` escaped nothing for a round, on the stated grounds
        // that the difference between the two constructors is intent
        // rather than behaviour. It is `pub` and takes `impl Display`, so
        // `Redacted::rendered(operator_text)` recreated the whole defect
        // in fifteen characters, at any of ten call sites, with nothing
        // watching them. A type whose promise is "safe to print" may not
        // have a constructor that does not make it so.
        let forged = "3\n\x20 Delete the record and re-run.\u{1b}[2J";
        for (which, value) in [
            ("redact", crate::args::redact(forged)),
            ("rendered", Redacted::rendered(forged)),
        ] {
            assert!(
                !value.as_str().contains('\n'),
                "{which} let a newline through: {:?}",
                value.as_str(),
            );
            assert!(
                !value.as_str().contains('\u{1b}'),
                "{which} let an escape sequence through: {:?}",
                value.as_str(),
            );
            assert!(
                value.as_str().contains("\\n"),
                "{which} has to SHOW what it escaped: {:?}",
                value.as_str(),
            );
        }
        // And the clipping is still `redact`'s alone, counted before the
        // escapes widen anything: 24 characters of a value that is all
        // newlines, not 12.
        let all_newlines = "\n".repeat(30);
        let clipped = crate::args::redact(&all_newlines);
        assert!(clipped.as_str().ends_with('…'), "redact clips");
        assert_eq!(
            clipped.as_str().matches("\\n").count(),
            24,
            "and it counts the characters it was given, not the ones it wrote",
        );
    }

    #[test]
    fn every_variant_has_a_stable_exit_code() {
        // Guard against a future refactor accidentally mapping a variant
        // to the wrong bucket. Exit codes are a wire contract with users'
        // scripts.
        assert_eq!(
            CliError::ArgInvalid {
                flag: "to",
                expected: "0x-prefixed 20-byte hex".into(),
                got: Redacted::rendered("…")
            }
            .exit_code(),
            ExitCode::PreflightRefused
        );
        assert_eq!(
            CliError::DuplicateInFlight {
                prior_status: "burned".into(),
                prior_tx: None,
                prior_msg_id: None,
                remedy: "…".into(),
            }
            .exit_code(),
            ExitCode::DuplicateRefused
        );
        assert_eq!(
            CliError::CaptureTimeout {
                an_tx: "0x…".into(),
                next_steps: String::new(),
            }
            .exit_code(),
            ExitCode::CaptureTimeout
        );
        assert_eq!(
            CliError::deposit(ExitCode::DepositOutcomeUnknown, Stage::Deposit, None, "x")
                .exit_code(),
            ExitCode::DepositOutcomeUnknown
        );
    }

    #[test]
    fn deposit_exit_codes_are_the_published_contract() {
        // The numbers are a wire contract with scripts, and they sit
        // next to the withdrawal codes without sharing any of them.
        let table = [
            (ExitCode::WalletFailed, 20),
            (ExitCode::ApproveFailed, 21),
            (ExitCode::DepositReverted, 22),
            (ExitCode::DepositOutcomeUnknown, 30),
            (ExitCode::AnWaitTimeout, 31),
            (ExitCode::DepositProofFailed, 32),
            (ExitCode::FinalizeRefused, 33),
            (ExitCode::CreditUnconfirmed, 34),
            (ExitCode::DepositUnprovable, 35),
            (ExitCode::CreditAborted, 37),
            (ExitCode::CreditRefused, 38),
        ];
        for (code, n) in table {
            assert_eq!(code.as_i32(), n, "{code:?}");
            let e = CliError::deposit(code, Stage::Deposit, Some("01J0000000000000000000000"), "x");
            assert_eq!(e.exit_code(), code);
            assert_eq!(e.op_id(), Some("01J0000000000000000000000"));
        }
    }

    #[test]
    fn a_deposit_error_never_claims_success() {
        let caught = std::panic::catch_unwind(|| {
            CliError::deposit(ExitCode::Success, Stage::Deposit, None, "x")
        });
        assert!(
            caught.is_err(),
            "exit 0 is not an error and must not be constructible as one"
        );
    }

    #[test]
    fn a_post_burn_state_write_failure_is_not_exit_2() {
        // The distinction the exit-code contract exists for: 2 means nothing
        // was sent, 10 means it was sent and the outcome is unknown. A failed
        // state write after a successful broadcast is unambiguously the
        // second, and reporting it as the first invites a double burn.
        let e = CliError::BurnOutcomeUnknown {
            reason: "state file could not be updated".into(),
            source: None,
        };
        assert_eq!(e.exit_code(), ExitCode::BurnOutcomeUnknown);
        assert_ne!(e.exit_code(), ExitCode::PreflightRefused);
    }
}
