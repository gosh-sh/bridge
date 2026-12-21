//! Exercise the real CLI and RPC selectors before any prover or submission.
use std::{sync::Arc, time::Duration};

use alloy::{primitives::Address, signers::local::PrivateKeySigner};
use serde_json::json;
use tokio::{process::Command, time::timeout};

#[path = "../src/test_endpoint.rs"]
mod test_endpoint;

#[tokio::test]
async fn signing_commands_refuse_the_current_and_pending_owner() {
    let signer = PrivateKeySigner::random();
    let sender = signer.address();
    let bridge = Address::repeat_byte(3);
    for pending in [false, true] {
        let (url, _) = test_endpoint::endpoint(Arc::new(move |request| {
            let tx = &request["params"][0];
            let result = match request["method"].as_str() {
                Some("eth_chainId") => json!("0x1"),
                Some("eth_blockNumber") => json!("0xabc"),
                Some("eth_call") if tx["to"] == json!(bridge) => {
                    assert_eq!(request["params"][1], "0xabc");
                    let is_pending = match tx["input"].as_str().or_else(|| tx["data"].as_str()) {
                        Some("0x8da5cb5b") => false, // owner()
                        Some("0xe30c3978") => true,  // pendingOwner()
                        _ => panic!("unexpected call {request}"),
                    };
                    json!(if is_pending == pending {
                        sender
                    } else {
                        Address::ZERO
                    }
                    .into_word())
                },
                _ => panic!("unexpected RPC request {request}"),
            };
            Some((200, json!({"jsonrpc":"2.0", "result":result})))
        }))
        .await;
        for mode in [
            "smoke-fixture",
            "daemon",
            "daemon-bridge",
            "daemon-withdraw",
            "daemon-live",
            "daemon-withdraw-live",
            "withdraw-e2e",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let exe = env!("CARGO_BIN_EXE_relayer");
            let mut cmd = Command::new(exe);
            cmd.kill_on_drop(true)
                .env_clear()
                .current_dir(dir.path())
                .args([
                    "--state-dir",
                    "./state",
                    mode,
                    "--rpc-url",
                    url.as_str(),
                    "--bridge-address",
                    &bridge.to_string(),
                    "--private-key",
                    &signer.to_bytes().to_string(),
                ]);
            match mode {
                "daemon" | "smoke-fixture" => {
                    cmd.args(["--fixtures-dir", "."]);
                },
                "daemon-bridge" | "daemon-withdraw" => {
                    cmd.args(["--proofs-dir", "."]);
                },
                "withdraw-e2e" => {
                    // A request to capture an event would hit an unavailable
                    // GraphQL endpoint instead of returning the owner error.
                    cmd.args([
                        "--gql-endpoint",
                        "http://127.0.0.1:1/graphql",
                        "--prover-state-path",
                        "state.json",
                        "--bridge-account-id",
                        &"1a".repeat(32),
                        "--bridge-dapp-id",
                        &"00".repeat(32),
                        "--work-dir",
                        "work",
                        "--aggregate-proof-bin",
                        exe,
                    ]);
                },
                _ => {
                    cmd.args([
                        "--gql-endpoint",
                        "http://127.0.0.1:1/graphql",
                        "--work-dir",
                        "work",
                        "--log-dir",
                        "logs",
                        "--aggregate-proof-bin",
                        exe,
                        "--verifiers-dir",
                        ".",
                    ]);
                },
            }
            let out = timeout(Duration::from_secs(15), cmd.output())
                .await
                .unwrap()
                .unwrap();
            let error = String::from_utf8_lossy(&out.stderr);
            let expected = if pending {
                "is the pending bridge owner"
            } else {
                "is the bridge owner"
            };
            assert!(
                !out.status.success() && error.contains(expected),
                "{mode}: {error}"
            );
        }
    }
}
