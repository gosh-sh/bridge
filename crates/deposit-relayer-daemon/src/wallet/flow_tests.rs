use alloy::primitives::{Address, Bytes, B256};
use deposit_receipt::MAX_MESSAGE_BASE64;

use super::*;
use crate::wallet::{
    fake::{identity_arg, witness_arg, FakeWalletIo, FakeWalletRead},
    Absence, BridgeTx, Callback, CallbackOutcome, LocalRun, Refusal, NACKL_ECC_ID, USDC_ECC_ID,
};

const WALLET_A: &str = "0:aa::bb";
const WALLET_B: &str = "0:cc::dd";
const WALLET_TX: TxHash = [0x11; 32];
const BRIDGE_TX: TxHash = [0x22; 32];
const CHAIN_ID: u64 = 11_155_111;
const DEPOSIT_ID: u64 = 7;

fn evm_bridge() -> Address {
    Address::repeat_byte(0x32)
}

fn id() -> DepositIdentity {
    DepositIdentity {
        deposit_id: U256::from(DEPOSIT_ID),
        contract_addr: U256::from_be_slice(evm_bridge().as_slice()),
        chain_id: U256::from(CHAIN_ID),
    }
}

/// Over the gas credit, within a transaction: a wallet-path deposit.
fn witness() -> DepositWitness {
    let w = DepositWitness {
        chain_id: CHAIN_ID,
        block_number: 1,
        block_hash: B256::repeat_byte(0xcd),
        header: Bytes::from(vec![0xf9; 600]),
        tx_index: 0,
        receipt_proof: vec![Bytes::from(vec![0xf8; 100])],
        log_index: 300,
    };
    assert!(w.needs_wallet());
    w
}

/// What the voucher's callback carried: none of it is in the witness.
fn usdc_details() -> RecoveryDetails {
    RecoveryDetails {
        chain_id: CHAIN_ID,
        evm_bridge: evm_bridge(),
        deposit_id: DEPOSIT_ID,
        recipient: format!("0:{}", "77".repeat(32)),
        amount: 1_000_000,
        evm_token: Address::repeat_byte(0x1c),
        token_id: Some(USDC_ECC_ID),
        callback_tx: Some("cc".repeat(32)),
        // ERR_TVL_CAP: a recovery mint checks it too.
        callback_exit_code: Some(235),
    }
}

fn nackl_details() -> RecoveryDetails {
    RecoveryDetails {
        token_id: Some(NACKL_ECC_ID),
        evm_token: Address::repeat_byte(0x5e),
        ..usdc_details()
    }
}

/// The voucher's callback succeeded and released the voucher.
fn released() -> Callback {
    Callback {
        outcome: CallbackOutcome::Released,
        details: usdc_details(),
    }
}

fn callback(success: bool) -> Callback {
    Callback {
        outcome: if success {
            CallbackOutcome::Paid
        } else {
            CallbackOutcome::Failed
        },
        details: usdc_details(),
    }
}

fn signed() -> SignedSend {
    SignedSend {
        boc_base64: "A".repeat(1_000),
        message_id: "ab".repeat(32),
        expire_unix: 2_000_000,
        value: witness().wallet_value(),
        time_ms: 1_700_000_000_000,
    }
}

fn attempt(wallet: &str) -> WalletAttempt {
    WalletAttempt {
        deposit_id: DEPOSIT_ID,
        message_id: signed().message_id,
        expire_unix: 2_000_000,
        wallet: wallet.to_owned(),
        reserved_unix: 1_999_000,
        sent: true,
        time_ms: 0,
    }
}

fn bridge_tx(aborted: bool, exit_code: Option<i32>) -> BridgeTx {
    BridgeTx {
        hash: BRIDGE_TX,
        aborted,
        exit_code,
    }
}

fn refused(exit_code: i32) -> LocalRun {
    LocalRun {
        ok: false,
        exit_code: Some(exit_code),
        refusal: None,
    }
}

/// A run the account could not pay for, with this code.
fn unpaid(exit_code: i32) -> LocalRun {
    LocalRun {
        refusal: Some(Refusal::NoFunds),
        ..refused(exit_code)
    }
}

fn accepted() -> SendAnswer {
    SendAnswer::Accepted {
        tx_hash: "ee".repeat(32),
    }
}

/// Scripts a wallet whose message the node took, whose transaction showed
/// and whose bridge transaction exited 0.
fn sent_and_taken(io: &FakeWalletIo) {
    io.answer_await_sent(Ok(Some(WALLET_TX)))
        .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))));
}

async fn run_prepare(
    script: fn(&FakeWalletIo),
) -> (Result<Prepared, RelayerError>, Vec<&'static str>) {
    let io = FakeWalletIo::new(WALLET_A);
    script(&io);
    let result = prepare(&io, &id(), &witness()).await;
    (result, io.calls())
}

#[tokio::test]
async fn prepare_runs_its_five_checks_in_order_and_stops_at_the_first_refusal() {
    let io = FakeWalletIo::new(WALLET_A);
    let w = witness();
    let Prepared::Ready(msg) = prepare(&io, &id(), &w).await.unwrap() else {
        panic!("every check passes");
    };
    assert_eq!(io.calls(), [
        "voucher_active",
        "dry_run_bridge",
        "sign",
        "dry_run_wallet"
    ]);
    let value = format!("{} {}", w.wallet_value(), witness_arg(&w));
    assert_eq!(io.args("voucher_active"), [identity_arg(&id())]);
    assert_eq!(io.args("dry_run_bridge"), [value.as_str()]);
    assert_eq!(io.args("sign"), [value.as_str()]);
    assert_eq!(io.args("dry_run_wallet"), [msg.message_id.as_str()]);
    assert!(io.sent_message_ids().is_empty());

    let (got, calls) = run_prepare(|io| {
        io.answer_voucher_active(Ok(true))
            .answer_voucher_callback(Ok(Some(callback(true))));
    })
    .await;
    assert_eq!(
        got.unwrap(),
        Prepared::VoucherExists(VoucherOutcome::Credited)
    );
    assert_eq!(calls, ["voucher_active", "voucher_callback"]);

    let (got, calls) = run_prepare(|io| {
        io.answer_dry_run_bridge(Ok(refused(231)));
    })
    .await;
    assert!(matches!(got.unwrap(), Prepared::BridgeRefused { .. }));
    assert_eq!(calls, ["voucher_active", "dry_run_bridge"]);

    let (got, calls) = run_prepare(|io| {
        io.answer_sign(Ok(SignedSend {
            boc_base64: "A".repeat(MAX_MESSAGE_BASE64 + 1),
            ..signed()
        }));
    })
    .await;
    assert!(matches!(got.unwrap(), Prepared::TooLarge { .. }));
    assert_eq!(calls, ["voucher_active", "dry_run_bridge", "sign"]);

    let (got, calls) = run_prepare(|io| {
        io.answer_dry_run_wallet(Ok(unpaid(37)));
    })
    .await;
    assert!(matches!(got.unwrap(), Prepared::WalletShort { .. }));
    assert_eq!(calls, [
        "voucher_active",
        "dry_run_bridge",
        "sign",
        "dry_run_wallet"
    ]);
}

#[tokio::test]
async fn an_unreadable_voucher_stops_prepare_with_an_error() {
    let (got, calls) = run_prepare(|io| {
        io.answer_voucher_active(Err("the voucher account could not be read"));
    })
    .await;
    assert!(got.is_err());
    assert_eq!(calls, ["voucher_active"]);

    // A voucher that is there but whose callback cannot be read stops it
    // too: neither dry run follows.
    let (got, calls) = run_prepare(|io| {
        io.answer_voucher_active(Ok(true))
            .answer_voucher_callback(Err("the voucher's history could not be read"));
    })
    .await;
    assert!(got.is_err());
    assert_eq!(calls, ["voucher_active", "voucher_callback"]);
}

#[tokio::test]
async fn a_bridge_dry_run_refusal_signs_nothing() {
    let (got, calls) = run_prepare(|io| {
        io.answer_dry_run_bridge(Ok(refused(231)));
    })
    .await;
    assert_eq!(got.unwrap(), Prepared::BridgeRefused {
        exit_code: Some(231)
    });
    assert_eq!(calls, ["voucher_active", "dry_run_bridge"]);

    let (got, calls) = run_prepare(|io| {
        io.answer_dry_run_bridge(Err("the bridge account could not be read"));
    })
    .await;
    assert!(got.is_err());
    assert_eq!(calls, ["voucher_active", "dry_run_bridge"]);
}

/// The bridge's local run says what stopped it apart from the bridge's own
/// code: a call over the executor's cell limit, which no message carries,
/// or a bridge that runs nothing, which is the owner's and not the deposit's.
#[tokio::test]
async fn a_bridge_dry_run_refusal_keeps_what_stopped_it() {
    let (got, calls) = run_prepare(|io| {
        io.answer_dry_run_bridge(Ok(LocalRun {
            ok: false,
            exit_code: None,
            refusal: Some(Refusal::TooLarge),
        }));
    })
    .await;
    match got.unwrap() {
        Prepared::TooLarge {
            reason,
        } => assert!(reason.contains("on the bridge"), "{reason}"),
        other => panic!("expected TooLarge, got {other:?}"),
    }
    assert_eq!(calls, ["voucher_active", "dry_run_bridge"]);

    let (got, calls) = run_prepare(|io| {
        io.answer_dry_run_bridge(Ok(LocalRun {
            ok: false,
            exit_code: None,
            refusal: Some(Refusal::AccountState("is frozen or deleted")),
        }));
    })
    .await;
    match got.unwrap() {
        Prepared::BridgeUnusable {
            reason,
        } => assert!(reason.contains("is frozen or deleted"), "{reason}"),
        other => panic!("expected BridgeUnusable, got {other:?}"),
    }
    assert_eq!(calls, ["voucher_active", "dry_run_bridge"]);
}

#[tokio::test]
async fn a_message_over_the_limit_is_too_large() {
    let (got, calls) = run_prepare(|io| {
        io.answer_sign(Ok(SignedSend {
            boc_base64: "A".repeat(MAX_MESSAGE_BASE64 + 1),
            ..signed()
        }));
    })
    .await;
    let Prepared::TooLarge {
        reason,
    } = got.unwrap()
    else {
        panic!("one character over the limit is over it");
    };
    assert!(
        reason.contains(&(MAX_MESSAGE_BASE64 + 1).to_string()),
        "{reason}"
    );
    assert_eq!(calls, ["voucher_active", "dry_run_bridge", "sign"]);

    let (got, calls) = run_prepare(|io| {
        io.answer_sign(Ok(SignedSend {
            boc_base64: "A".repeat(MAX_MESSAGE_BASE64),
            ..signed()
        }));
    })
    .await;
    assert!(matches!(got.unwrap(), Prepared::Ready(_)));
    assert_eq!(calls.last(), Some(&"dry_run_wallet"));

    let (got, calls) = run_prepare(|io| {
        io.answer_sign(Err("the key could not sign"));
    })
    .await;
    assert!(got.is_err());
    assert_eq!(calls, ["voucher_active", "dry_run_bridge", "sign"]);
}

/// The wallet's local run says what stopped it: a cell tree over the
/// executor's limit, which no wallet can carry; an account that cannot run
/// anything, or the wallet's own code refusing the call, which a top-up does
/// not fix; or a wallet too short for the value and the fees.
#[tokio::test]
async fn a_wallet_dry_run_refusal_says_what_stopped_it() {
    let (got, _) = run_prepare(|io| {
        io.answer_dry_run_wallet(Ok(LocalRun {
            ok: false,
            exit_code: None,
            refusal: Some(Refusal::TooLarge),
        }));
    })
    .await;
    assert!(matches!(got.unwrap(), Prepared::TooLarge { .. }));

    let (got, _) = run_prepare(|io| {
        io.answer_dry_run_wallet(Ok(LocalRun {
            ok: false,
            exit_code: None,
            refusal: Some(Refusal::AccountState("is suspended")),
        }));
    })
    .await;
    match got.unwrap() {
        Prepared::WalletUnusable {
            reason,
        } => assert!(
            reason.contains("is suspended") && !reason.contains("balance"),
            "{reason}"
        ),
        other => panic!("expected WalletUnusable, got {other:?}"),
    }

    let (got, _) = run_prepare(|io| {
        io.answer_dry_run_wallet(Ok(refused(100)));
    })
    .await;
    match got.unwrap() {
        Prepared::WalletUnusable {
            reason,
        } => assert!(
            reason.contains("exit_code=Some(100)") && reason.contains("custodian"),
            "{reason}"
        ),
        other => panic!("expected WalletUnusable, got {other:?}"),
    }

    let (got, _) = run_prepare(|io| {
        io.answer_dry_run_wallet(Ok(unpaid(37)));
    })
    .await;
    match got.unwrap() {
        Prepared::WalletShort {
            reason,
        } => assert!(reason.contains("balance"), "{reason}"),
        other => panic!("expected WalletShort, got {other:?}"),
    }
}

#[tokio::test]
async fn a_wallet_that_cannot_pay_is_wallet_short() {
    let (got, _) = run_prepare(|io| {
        io.answer_dry_run_wallet(Ok(unpaid(37)));
    })
    .await;
    let Prepared::WalletShort {
        reason,
    } = got.unwrap()
    else {
        panic!("the wallet could not pay");
    };
    assert!(reason.contains("37"), "{reason}");

    let (got, calls) = run_prepare(|io| {
        io.answer_dry_run_wallet(Err("the wallet account could not be read"));
    })
    .await;
    assert!(got.is_err());
    assert_eq!(calls.last(), Some(&"dry_run_wallet"));
}

#[tokio::test]
async fn an_aborted_answer_ends_the_attempt_without_waiting_for_a_transaction() {
    let io = FakeWalletIo::new(WALLET_A);
    sent_and_taken(&io);
    let answer = SendAnswer::WalletRefused {
        reason: "aborted = true".to_owned(),
    };
    let fate = after_send(&io, &id(), &signed(), answer).await.unwrap();
    assert_eq!(fate, AttemptFate::WalletRefused {
        reason: "aborted = true".to_owned()
    });
    assert!(io.calls().is_empty(), "{:?}", io.calls());
}

#[tokio::test]
async fn a_duplicate_message_answer_leaves_the_attempt_in_doubt() {
    for code in ["DUPLICATE_MESSAGE", "MESSAGE_EXPIRED"] {
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        let answer = SendAnswer::InDoubt {
            reason: code.to_owned(),
        };
        let fate = after_send(&io, &id(), &signed(), answer).await.unwrap();
        assert_eq!(fate, AttemptFate::InDoubt {
            reason: code.to_owned()
        });
        assert!(io.calls().is_empty(), "{:?}", io.calls());
    }
}

#[tokio::test]
async fn a_queue_overflow_answer_is_not_taken() {
    let io = FakeWalletIo::new(WALLET_A);
    sent_and_taken(&io);
    let answer = SendAnswer::NotTaken {
        reason: "QUEUE_OVERFLOW".to_owned(),
    };
    let fate = after_send(&io, &id(), &signed(), answer).await.unwrap();
    assert_eq!(fate, AttemptFate::NotTaken {
        reason: "QUEUE_OVERFLOW".to_owned()
    });
    assert!(io.calls().is_empty(), "{:?}", io.calls());
}

#[tokio::test]
async fn a_refused_bridge_transaction_is_not_settled() {
    // Paused after the dry run: aborted with the bridge's code. A non-zero
    // exit code is a refusal even where the transaction is not marked
    // aborted, and an aborted one is a refusal whatever its exit code.
    for tx in [
        bridge_tx(true, Some(231)),
        bridge_tx(false, Some(231)),
        bridge_tx(true, None),
        bridge_tx(true, Some(0)),
    ] {
        let io = FakeWalletIo::new(WALLET_A);
        io.answer_await_sent(Ok(Some(WALLET_TX)))
            .answer_bridge_tx(Ok(Some(tx.clone())))
            .answer_settle(Ok(Some(Settled::Credited)));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert!(
            matches!(&fate, AttemptFate::BridgeRefused { exit_code, .. }
                if *exit_code == tx.exit_code),
            "{tx:?}: {fate:?}"
        );
        assert_eq!(io.calls(), ["await_sent", "bridge_tx"], "{tx:?}");
    }
}

#[tokio::test]
async fn a_credited_send_is_credited() {
    let io = FakeWalletIo::new(WALLET_A);
    sent_and_taken(&io);
    io.answer_settle(Ok(Some(Settled::Credited)));
    let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
    assert_eq!(fate, AttemptFate::Credited {
        bridge_tx: BRIDGE_TX
    });
    assert_eq!(io.args("bridge_tx"), [hex::encode(WALLET_TX)]);
    assert_eq!(io.args("settle"), [hex::encode(BRIDGE_TX)]);

    let io = FakeWalletIo::new(WALLET_A);
    sent_and_taken(&io);
    io.answer_settle(Ok(Some(Settled::VoucherNotDeployed {
        reason: "cell underflow".to_owned(),
    })));
    let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
    assert_eq!(fate, AttemptFate::VoucherNotDeployed {
        reason: "cell underflow".to_owned()
    });
}

#[tokio::test]
async fn an_accepted_send_waits_for_the_wallet_transaction_before_the_bridges() {
    let io = FakeWalletIo::new(WALLET_A);
    sent_and_taken(&io);
    io.answer_send(accepted())
        .answer_settle(Ok(Some(Settled::Credited)));
    let msg = signed();
    let answer = io.send(&msg).await;
    let fate = after_send(&io, &id(), &msg, answer).await.unwrap();
    assert!(matches!(fate, AttemptFate::Credited { .. }), "{fate:?}");
    assert_eq!(io.calls(), ["send", "await_sent", "bridge_tx", "settle"]);
    assert_eq!(io.args("await_sent"), [format!(
        "{} {}",
        msg.message_id,
        "ee".repeat(32)
    )]);
    assert_eq!(io.sent_message_ids(), [msg.message_id]);
}

#[tokio::test]
async fn an_accepted_send_whose_transaction_never_shows_is_in_doubt() {
    let io = FakeWalletIo::new(WALLET_A);
    io.answer_await_sent(Ok(None));
    let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
    assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
    assert_eq!(io.calls(), ["await_sent"]);

    // The wallet's transaction shows, the bridge's does not yet.
    let io = FakeWalletIo::new(WALLET_A);
    io.answer_await_sent(Ok(Some(WALLET_TX)))
        .answer_bridge_tx(Ok(None));
    let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
    assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
    assert_eq!(io.calls(), ["await_sent", "bridge_tx"]);

    // The bridge exited 0, the voucher's verdict is not visible yet.
    let io = FakeWalletIo::new(WALLET_A);
    sent_and_taken(&io);
    io.answer_settle(Ok(None));
    let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
    assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
    assert_eq!(io.calls(), ["await_sent", "bridge_tx", "settle"]);

    // Each read after the send that fails is an error, never a verdict.
    for script in [
        (|io: &FakeWalletIo| {
            io.answer_await_sent(Err("waiting failed"));
        }) as fn(&FakeWalletIo),
        |io| {
            io.answer_await_sent(Ok(Some(WALLET_TX)))
                .answer_bridge_tx(Err("no index"));
        },
        |io| {
            sent_and_taken(io);
            io.answer_settle(Err("no index"));
        },
    ] {
        let io = FakeWalletIo::new(WALLET_A);
        script(&io);
        assert!(after_send(&io, &id(), &signed(), accepted()).await.is_err());
    }
}

#[tokio::test]
async fn resolve_needs_only_a_reader() {
    let read = FakeWalletRead::new();
    read.answer_wallet_tx(Ok(Some(WALLET_TX)))
        .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))))
        .answer_settle(Ok(Some(Settled::Credited)));
    let fate = resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap();
    assert_eq!(fate, AttemptFate::Credited {
        bridge_tx: BRIDGE_TX
    });
    assert_eq!(read.calls(), ["wallet_tx", "bridge_tx", "settle"]);
}

#[tokio::test]
async fn a_failed_callback_after_our_send_carries_the_callbacks_details() {
    let io = FakeWalletIo::new(WALLET_A);
    sent_and_taken(&io);
    io.answer_settle(Ok(Some(Settled::CallbackFailed)))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(false))));
    let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
    assert_eq!(
        fate,
        AttemptFate::Voucher(VoucherOutcome::CallbackFailed(usdc_details()))
    );
    assert_eq!(io.calls(), [
        "await_sent",
        "bridge_tx",
        "settle",
        "voucher_active",
        "voucher_callback"
    ]);
}

#[tokio::test]
async fn a_failed_callback_that_the_voucher_contradicts_decides_nothing() {
    // `settle` saw the callback fail; the voucher's own reads then say
    // something else. Two reads that disagree report no credit.
    fn in_doubt(fate: &AttemptFate) -> bool {
        matches!(fate, AttemptFate::InDoubt { .. })
    }
    for (active, found, judge) in [
        (
            Ok(true),
            Ok(Some(callback(true))),
            in_doubt as fn(&AttemptFate) -> bool,
        ),
        (Ok(false), Ok(None), in_doubt),
        (Ok(true), Ok(None), |fate| {
            *fate == AttemptFate::Voucher(VoucherOutcome::Unconfirmed)
        }),
        (Ok(true), Ok(Some(callback(false))), |fate| {
            *fate == AttemptFate::Voucher(VoucherOutcome::CallbackFailed(usdc_details()))
        }),
    ] {
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        io.answer_settle(Ok(Some(Settled::CallbackFailed)))
            .answer_voucher_active(active)
            .answer_voucher_callback(found.clone());
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert!(judge(&fate), "{active:?} {found:?}: {fate:?}");
    }
}

#[tokio::test]
async fn exit_51_is_judged_by_the_vouchers_own_callback() {
    for (found, want) in [
        (
            Some(callback(true)),
            AttemptFate::Voucher(VoucherOutcome::Credited),
        ),
        (
            Some(callback(false)),
            AttemptFate::Voucher(VoucherOutcome::CallbackFailed(usdc_details())),
        ),
        (None, AttemptFate::Voucher(VoucherOutcome::Unconfirmed)),
    ] {
        let io = FakeWalletIo::new(WALLET_A);
        sent_and_taken(&io);
        io.answer_settle(Ok(Some(Settled::VoucherExisted)))
            .answer_voucher_active(Ok(true))
            .answer_voucher_callback(Ok(found));
        let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
        assert_eq!(fate, want);
        assert_eq!(io.args("voucher_callback"), [identity_arg(&id())]);
    }

    // Exit 51 and no voucher now: only a release deletes a voucher, so the
    // one the send met released the deposit and is gone. The send is over,
    // and the deposit may be sent again.
    let io = FakeWalletIo::new(WALLET_A);
    sent_and_taken(&io);
    io.answer_settle(Ok(Some(Settled::VoucherExisted)))
        .answer_voucher_active(Ok(false));
    let fate = after_send(&io, &id(), &signed(), accepted()).await.unwrap();
    assert_eq!(fate, AttemptFate::Voucher(VoucherOutcome::Released));
    assert!(io.args("voucher_callback").is_empty());
}

/// A reconciliation that finds the send met a voucher deployed before which
/// is gone by now ends on its release, every time it is asked: it never stays
/// in doubt. A send whose own callback failed and whose voucher is not there
/// is two reads that disagree: in doubt.
#[tokio::test]
async fn a_send_that_met_a_voucher_gone_since_ends_on_its_release() {
    for (settled, ends) in [
        (Settled::VoucherExisted, true),
        (Settled::CallbackFailed, false),
    ] {
        let read = FakeWalletRead::new();
        read.answer_wallet_tx(Ok(Some(WALLET_TX)))
            .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))))
            .answer_settle(Ok(Some(settled.clone())))
            .answer_voucher_active(Ok(false));
        for _ in 0..2 {
            let fate = resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap();
            if ends {
                assert_eq!(
                    fate,
                    AttemptFate::Voucher(VoucherOutcome::Released),
                    "{settled:?}"
                );
            } else {
                assert!(
                    matches!(fate, AttemptFate::InDoubt { .. }),
                    "{settled:?}: {fate:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn resolve_finds_a_transaction_that_was_indexed_after_expire() {
    let read = FakeWalletRead::new();
    read.answer_wallet_tx(Ok(None))
        .answer_wallet_tx(Ok(Some(WALLET_TX)))
        .answer_absence(Ok(Absence::NotYet))
        .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))))
        .answer_settle(Ok(Some(Settled::Credited)));
    let expired = attempt(WALLET_A);

    let first = resolve(&read, &id(), &expired).await.unwrap();
    assert!(matches!(first, AttemptFate::InDoubt { .. }), "{first:?}");
    let second = resolve(&read, &id(), &expired).await.unwrap();
    assert_eq!(second, AttemptFate::Credited {
        bridge_tx: BRIDGE_TX
    });
    assert_eq!(read.calls(), [
        "wallet_tx",
        "absence",
        "voucher_active",
        "wallet_tx",
        "bridge_tx",
        "settle"
    ]);
}

#[tokio::test]
async fn resolve_without_a_transaction_is_in_doubt_until_absence_is_confirmed() {
    let read = FakeWalletRead::new();
    read.answer_absence(Ok(Absence::NotYet))
        .answer_absence(Ok(Absence::Confirmed));
    let saved = attempt(WALLET_A);
    let fate = resolve(&read, &id(), &saved).await.unwrap();
    assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
    assert_eq!(
        resolve(&read, &id(), &saved).await.unwrap(),
        AttemptFate::AbsenceConfirmed
    );
    assert_eq!(read.calls(), [
        "wallet_tx",
        "absence",
        "voucher_active",
        "wallet_tx",
        "absence"
    ]);

    let read = FakeWalletRead::new();
    read.answer_absence(Err("the history could not be read"));
    assert!(resolve(&read, &id(), &saved).await.is_err());

    let read = FakeWalletRead::new();
    read.answer_wallet_tx(Err("the history could not be read"))
        .answer_absence(Ok(Absence::Confirmed));
    assert!(resolve(&read, &id(), &saved).await.is_err());
    assert_eq!(read.calls(), ["wallet_tx"]);
}

/// A wallet transaction found aborted sent the bridge nothing: the send ends
/// as one the wallet refused, and nothing past the wallet is read.
#[tokio::test]
async fn resolve_ends_an_aborted_wallet_transaction_as_a_wallet_refusal() {
    let read = FakeWalletRead::new();
    read.answer_aborted_wallet_tx(WALLET_TX);
    match resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap() {
        AttemptFate::WalletRefused {
            reason,
        } => assert!(
            reason.contains("aborted") && reason.contains(&hex::encode(WALLET_TX)),
            "{reason}"
        ),
        other => panic!("expected WalletRefused, got {other:?}"),
    }
    assert_eq!(read.calls(), ["wallet_tx"]);
}

/// Past running, a message whose transaction the index does not show and that
/// the wallet's state cannot rule out is closed as spent, unless the voucher's
/// own callback decides first. The voucher is read for that: a read that
/// fails decides nothing, and the attempt stays open.
#[tokio::test]
async fn resolve_closes_an_attempt_the_wallet_cannot_rule_out_as_spent() {
    let read = FakeWalletRead::new();
    read.answer_absence(Ok(Absence::Unknown("no time was recorded with the send")));
    match resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap() {
        AttemptFate::Unresolved {
            reason,
        } => assert!(
            reason.contains("cannot tell whether it ran (no time was recorded with the send)"),
            "{reason}"
        ),
        other => panic!("expected Unresolved, got {other:?}"),
    }
    assert_eq!(read.calls(), ["wallet_tx", "absence", "voucher_active"]);

    let read = FakeWalletRead::new();
    read.answer_absence(Ok(Absence::Unknown("no time was recorded with the send")))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(true))));
    assert_eq!(
        resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap(),
        AttemptFate::Voucher(VoucherOutcome::Credited)
    );

    for unread in [
        |r: &FakeWalletRead| {
            r.answer_voucher_active(Err("the voucher could not be read"));
        },
        |r: &FakeWalletRead| {
            r.answer_voucher_active(Ok(true))
                .answer_voucher_callback(Err("the callback could not be read"));
        },
    ] {
        let read = FakeWalletRead::new();
        read.answer_absence(Ok(Absence::Unknown("no time was recorded with the send")));
        unread(&read);
        let got = resolve(&read, &id(), &attempt(WALLET_A)).await;
        assert!(
            matches!(&got, Err(e) if e.to_string().contains("could not be read")),
            "{got:?}"
        );
    }
}

/// An attempt that stays in doubt because the index does not show the
/// wallet's transaction, the bridge's, or the voucher's deploy and callback,
/// looks at the voucher last. Only the voucher's own callback, found, closes
/// it: as a credit when it succeeded, and with the details for the bridge
/// owner when it failed, since no later send can mint for a voucher that is
/// spent. A callback not found, no voucher, and a read that fails leave the
/// attempt in doubt.
#[tokio::test]
async fn resolve_in_doubt_closes_only_on_the_voucher_s_own_callback() {
    type Script = fn(&FakeWalletRead);
    let unseen: [(&str, Script, &[&str]); 3] = [
        ("wallet transaction", |_| {}, &["wallet_tx", "absence"]),
        (
            "bridge transaction",
            |r| {
                r.answer_wallet_tx(Ok(Some(WALLET_TX)))
                    .answer_bridge_tx(Ok(None));
            },
            &["wallet_tx", "bridge_tx"],
        ),
        (
            "voucher deploy",
            |r| {
                r.answer_wallet_tx(Ok(Some(WALLET_TX)))
                    .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))))
                    .answer_settle(Ok(None));
            },
            &["wallet_tx", "bridge_tx", "settle"],
        ),
    ];
    // The third field: what the voucher's own callback says, when it is found.
    let vouchers: [(&str, Script, Option<bool>); 7] = [
        (
            "credited",
            |r| {
                r.answer_voucher_active(Ok(true))
                    .answer_voucher_callback(Ok(Some(callback(true))));
            },
            Some(true),
        ),
        (
            "callback failed",
            |r| {
                r.answer_voucher_active(Ok(true))
                    .answer_voucher_callback(Ok(Some(callback(false))));
            },
            Some(false),
        ),
        (
            "callback not found",
            |r| {
                r.answer_voucher_active(Ok(true))
                    .answer_voucher_callback(Ok(None));
            },
            None,
        ),
        // The voucher deletes itself and a later send may mint: whether this
        // attempt's message ran is still open.
        (
            "callback released",
            |r| {
                r.answer_voucher_active(Ok(true))
                    .answer_voucher_callback(Ok(Some(released())));
            },
            None,
        ),
        ("no voucher", |_| {}, None),
        (
            "voucher unreadable",
            |r| {
                r.answer_voucher_active(Err("unreadable"));
            },
            None,
        ),
        (
            "callback unreadable",
            |r| {
                r.answer_voucher_active(Ok(true))
                    .answer_voucher_callback(Err("unreadable"));
            },
            None,
        ),
    ];
    for (missing, script, before) in unseen {
        // Today's answer, with no voucher to look at.
        let read = FakeWalletRead::new();
        script(&read);
        let today = resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap();
        assert!(matches!(today, AttemptFate::InDoubt { .. }), "{missing}");
        for (voucher, answer, callback_says) in vouchers {
            let read = FakeWalletRead::new();
            script(&read);
            answer(&read);
            let fate = resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap();
            match callback_says {
                Some(true) => assert_eq!(
                    fate,
                    AttemptFate::Voucher(VoucherOutcome::Credited),
                    "{missing}, {voucher}"
                ),
                Some(false) => assert_eq!(
                    fate,
                    AttemptFate::Voucher(VoucherOutcome::CallbackFailed(callback(false).details)),
                    "{missing}, {voucher}"
                ),
                None => assert_eq!(fate, today, "{missing}, {voucher}"),
            }
            // The voucher is read last, once the rest has left the attempt in
            // doubt.
            let calls = read.calls();
            assert_eq!(&calls[..before.len()], before, "{missing}, {voucher}");
            assert_eq!(
                calls[before.len()],
                "voucher_active",
                "{missing}, {voucher}"
            );
        }
    }
}

/// Two reads that disagree decide nothing: an attempt whose transactions show
/// a failed callback while the voucher reads as credited stays in doubt, and
/// the voucher is not read a second time.
#[tokio::test]
async fn resolve_leaves_a_contradiction_in_doubt() {
    let read = FakeWalletRead::new();
    read.answer_wallet_tx(Ok(Some(WALLET_TX)))
        .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))))
        .answer_settle(Ok(Some(Settled::CallbackFailed)))
        .answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(callback(true))));
    let fate = resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap();
    assert!(matches!(fate, AttemptFate::InDoubt { .. }), "{fate:?}");
    assert_eq!(read.calls(), [
        "wallet_tx",
        "bridge_tx",
        "settle",
        "voucher_active",
        "voucher_callback"
    ]);
}

#[tokio::test]
async fn resolve_asks_the_history_of_the_wallet_saved_with_the_attempt() {
    let io = FakeWalletIo::new(WALLET_B);
    assert_eq!(io.wallet(), WALLET_B);
    let saved = attempt(WALLET_A);
    resolve(&io, &id(), &saved).await.unwrap();
    let asked = format!("{WALLET_A} {}", saved.message_id);
    assert_eq!(io.args("wallet_tx"), [asked.as_str()]);
    assert_eq!(io.args("absence"), [format!(
        "{asked} deposit {DEPOSIT_ID}"
    )]);
}

#[tokio::test]
async fn two_deposits_of_one_receipt_are_told_apart_in_the_calls() {
    let io = FakeWalletIo::new(WALLET_A);
    let first = witness();
    let second = DepositWitness {
        log_index: first.log_index + 1,
        ..first.clone()
    };
    let second_id = DepositIdentity {
        deposit_id: U256::from(DEPOSIT_ID + 1),
        ..id()
    };
    prepare(&io, &id(), &first).await.unwrap();
    prepare(&io, &second_id, &second).await.unwrap();
    for name in ["voucher_active", "dry_run_bridge", "sign"] {
        let args = io.args(name);
        assert_eq!(args.len(), 2, "{name}: {args:?}");
        assert_ne!(args[0], args[1], "{name}");
    }
}

/// The message cannot have run before its send was recorded: the wallet's
/// history is read back to an hour before that, not from its first
/// transaction, so a wallet with a long past does not hold the daemon up.
#[tokio::test]
async fn resolve_reads_the_wallets_history_back_to_an_hour_before_the_send_was_recorded() {
    let read = FakeWalletRead::new();
    resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap();
    assert_eq!(read.wallet_tx_since(), [1_999_000 - 3_600]);
    assert_eq!(history_since(&attempt(WALLET_A)), 1_999_000 - 3_600);
}

#[tokio::test]
async fn resolve_refuses_an_attempt_of_another_deposit() {
    let read = FakeWalletRead::new();
    read.answer_wallet_tx(Ok(Some(WALLET_TX)));
    let other = WalletAttempt {
        deposit_id: DEPOSIT_ID + 1,
        ..attempt(WALLET_A)
    };
    assert!(resolve(&read, &id(), &other).await.is_err());
    assert!(read.calls().is_empty());
}

#[tokio::test]
async fn an_existing_voucher_is_credited_failed_or_unconfirmed() {
    let read = FakeWalletRead::new();
    assert_eq!(
        voucher_outcome(&read, &id()).await.unwrap(),
        VoucherOutcome::Absent
    );
    assert_eq!(read.calls(), ["voucher_active"]);

    for (found, want) in [
        (Some(callback(true)), VoucherOutcome::Credited),
        (
            Some(callback(false)),
            VoucherOutcome::CallbackFailed(usdc_details()),
        ),
        (None, VoucherOutcome::Unconfirmed),
    ] {
        let read = FakeWalletRead::new();
        read.answer_voucher_active(Ok(true))
            .answer_voucher_callback(Ok(found));
        assert_eq!(voucher_outcome(&read, &id()).await.unwrap(), want);
        assert_eq!(read.calls(), ["voucher_active", "voucher_callback"]);
    }

    let read = FakeWalletRead::new();
    read.answer_voucher_active(Err("unreadable"));
    assert!(voucher_outcome(&read, &id()).await.is_err());
    let read = FakeWalletRead::new();
    read.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Err("unreadable"));
    assert!(voucher_outcome(&read, &id()).await.is_err());
}

/// A voucher whose callback released it minted nothing: it reads as
/// released, never as a credit or a failed callback.
#[tokio::test]
async fn a_voucher_whose_callback_released_it_reads_as_released() {
    let read = FakeWalletRead::new();
    read.answer_voucher_active(Ok(true))
        .answer_voucher_callback(Ok(Some(released())));
    assert_eq!(
        voucher_outcome(&read, &id()).await.unwrap(),
        VoucherOutcome::Released
    );
}

/// A send that met a voucher deployed before (exit 51) whose callback
/// released it is over: the voucher decides, and it says released. A send
/// whose own callback failed while the voucher reads as released is two
/// reads that disagree: in doubt.
#[tokio::test]
async fn a_send_that_met_a_released_voucher_ends_on_it_unless_its_callback_failed() {
    for (settled, released_ends_it) in [
        (Settled::VoucherExisted, true),
        (Settled::CallbackFailed, false),
    ] {
        let read = FakeWalletRead::new();
        read.answer_wallet_tx(Ok(Some(WALLET_TX)))
            .answer_bridge_tx(Ok(Some(bridge_tx(false, Some(0)))))
            .answer_settle(Ok(Some(settled.clone())))
            .answer_voucher_active(Ok(true))
            .answer_voucher_callback(Ok(Some(released())));
        let fate = resolve(&read, &id(), &attempt(WALLET_A)).await.unwrap();
        if released_ends_it {
            assert_eq!(
                fate,
                AttemptFate::Voucher(VoucherOutcome::Released),
                "{settled:?}"
            );
        } else {
            assert!(
                matches!(fate, AttemptFate::InDoubt { .. }),
                "{settled:?}: {fate:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_callback_that_names_another_deposit_is_an_error() {
    let others = [
        RecoveryDetails {
            deposit_id: DEPOSIT_ID + 1,
            ..usdc_details()
        },
        RecoveryDetails {
            chain_id: 1,
            ..usdc_details()
        },
        RecoveryDetails {
            evm_bridge: Address::repeat_byte(0x33),
            ..usdc_details()
        },
    ];
    for details in others {
        for outcome in [
            CallbackOutcome::Paid,
            CallbackOutcome::Released,
            CallbackOutcome::Failed,
        ] {
            let read = FakeWalletRead::new();
            read.answer_voucher_active(Ok(true))
                .answer_voucher_callback(Ok(Some(Callback {
                    outcome,
                    details: details.clone(),
                })));
            assert!(voucher_outcome(&read, &id()).await.is_err());
        }
    }
}

#[tokio::test]
async fn the_flow_futures_are_send() {
    fn send<F: std::future::Future + Send>(f: F) -> F {
        f
    }
    let io = FakeWalletIo::new(WALLET_A);
    let w = witness();
    send(prepare(&io, &id(), &w)).await.unwrap();
    send(sign_checked(&io, &w, w.wallet_value())).await.unwrap();
    send(after_send(&io, &id(), &signed(), accepted()))
        .await
        .unwrap();
    send(resolve(&io, &id(), &attempt(WALLET_A))).await.unwrap();
    send(voucher_outcome(&io, &id())).await.unwrap();
}

#[test]
fn the_recovery_message_names_the_function_by_token_and_asks_for_the_operators_record() {
    let m = recovery_message(&usdc_details());
    assert!(m.starts_with(
        "The voucher's callback failed. Before minting, check the record of recovery mints for an \
         earlier manual payout of this deposit."
    ));
    assert!(m.contains("mintAndSendBridged") && m.contains("record of recovery mints"));
    // One procedure for the owner: the cause first, the nonce on record before the
    // call.
    assert!(m.contains("fix the cause first") && m.contains("An aborted confirmation"));
    assert!(m.contains("write the nonce into it under the same three before the call is sent"));
    assert!(!m.contains("UsdcMinted") && !m.to_lowercase().contains("event"));
    assert!(m.contains("depositId") && m.contains("0x"));

    let d = usdc_details();
    for printed in [
        CHAIN_ID.to_string(),
        d.evm_bridge.to_string(),
        d.recipient.clone(),
        d.amount.to_string(),
    ] {
        assert!(m.contains(&printed), "{printed} is missing from: {m}");
    }
    assert!(m.contains(&format!("depositId {DEPOSIT_ID}")), "{m}");
    assert!(!m.contains("mintAndSendTokenBridged"), "{m}");
    assert!(
        m.contains("in that record by network, EVM bridge address and depositId")
            && m.contains("the transaction after it"),
        "{m}"
    );
    // Why the callback failed: its transaction failed (aborted, or a non-zero
    // exit code), with its exit code
    // when that is not zero, and the transaction when it is known.
    assert!(
        m.contains(&format!(
            "The callback's transaction {} failed with exit code 235.",
            "cc".repeat(32)
        )),
        "{m}"
    );
    let code_only = recovery_message(&RecoveryDetails {
        callback_tx: None,
        ..usdc_details()
    });
    assert!(
        code_only.contains("The callback's transaction failed with exit code 235.")
            && !code_only.contains("cc".repeat(32).as_str()),
        "{code_only}"
    );
    let tx_only = recovery_message(&RecoveryDetails {
        callback_exit_code: None,
        ..usdc_details()
    });
    assert!(
        tx_only.contains(&format!(
            "The callback's transaction {} failed.",
            "cc".repeat(32)
        )) && !tx_only.contains("exit code"),
        "{tx_only}"
    );
    // Aborted with exit code zero: not reported as an exit code beside
    // "failed".
    let aborted_at_zero = recovery_message(&RecoveryDetails {
        callback_exit_code: Some(0),
        ..usdc_details()
    });
    assert!(
        aborted_at_zero.contains(&format!(
            "The callback's transaction {} failed.",
            "cc".repeat(32)
        )) && !aborted_at_zero.contains("exit code"),
        "{aborted_at_zero}"
    );
    let bare = recovery_message(&RecoveryDetails {
        callback_tx: None,
        callback_exit_code: None,
        ..usdc_details()
    });
    assert!(
        bare.contains("The callback's transaction failed.") && !bare.contains("exit code"),
        "{bare}"
    );
    for text in [&code_only, &tx_only, &aborted_at_zero, &bare] {
        assert!(text.starts_with(
            "The voucher's callback failed. Before minting, check the record of recovery mints \
             for an earlier manual payout of this deposit."
        ));
        assert!(!text.to_lowercase().contains("event"), "{text}");
    }
    assert_eq!(mint_function(&usdc_details()), Some("mintAndSendBridged"));
}

/// NACKL is unlocked on Acki Nacki from what the bridge holds locked for the
/// chain, never minted, and `mintAndSendTokenBridged` refuses it: a failed
/// NACKL callback names no recovery mint. Nor does one whose EVM token the
/// bridge no longer registers.
#[test]
fn a_failed_callback_names_no_recovery_mint_for_nackl_or_an_unregistered_token() {
    let d = nackl_details();
    let m = recovery_message(&d);
    assert!(m.starts_with("The voucher's callback failed."), "{m}");
    assert!(
        m.contains(&format!("NACKL (EVM token {})", d.evm_token)),
        "{m}"
    );
    assert!(
        m.contains("No recovery mint") && m.contains("mintAndSendTokenBridged refuses NACKL"),
        "{m}"
    );
    assert!(
        !m.contains("Before minting") && !m.contains("Recovery function"),
        "{m}"
    );
    for printed in [
        CHAIN_ID.to_string(),
        d.evm_bridge.to_string(),
        d.recipient.clone(),
        d.amount.to_string(),
        format!("depositId {DEPOSIT_ID}"),
    ] {
        assert!(m.contains(&printed), "{printed} is missing from: {m}");
    }
    let unlisted = RecoveryDetails {
        token_id: None,
        ..nackl_details()
    };
    let u = recovery_message(&unlisted);
    assert!(
        u.contains(&format!(
            "EVM token {}, which the bridge does not register for chain {CHAIN_ID} now",
            d.evm_token
        )) && u.contains("no recovery function is named"),
        "{u}"
    );
    assert!(!u.contains("Recovery function"), "{u}");
    for text in [&m, &u] {
        assert!(!text.to_lowercase().contains("event"), "{text}");
    }
    assert_eq!(mint_function(&d), None);
    assert_eq!(mint_function(&unlisted), None);
}
