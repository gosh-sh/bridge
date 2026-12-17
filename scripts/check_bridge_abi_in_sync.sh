#!/usr/bin/env bash
# Guard: Python, Rust CLI and circuits bundle the compiled AN bridge ABI.
# All four copies must be byte-identical within this release candidate.
# Source callback consistency is checked separately by
# scripts/check_voucher_abi_consistency.py; this is not a claim about a
# particular live network deployment.
set -euo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
PY="$REPO/crates/bridge-prover-libraries/python/contracts/USDCBridge.abi.json"
RUST="$REPO/crates/ackinacki-bridge/abi/USDCBridge.abi.json"
cmp -s "$PY" "$RUST" || {
  echo "USDCBridge.abi.json drift between:"
  echo "  $PY"
  echo "  $RUST"
  diff -u "$PY" "$RUST" || true
  exit 1
}
for copy in "$REPO/crates/bridge-circuits/TokenBridge.abi.json" \
            "$REPO/contracts/an/0.80.1_compiled/exchange/eccBridge.abi.json"; do
  cmp -s "$RUST" "$copy" || {
    echo "eccBridge ABI drift between:"
    echo "  $RUST"
    echo "  $copy"
    diff -u "$RUST" "$copy" || true
    exit 1
  }
done
echo "ok: the python, Rust CLI and bridge-circuits eccBridge ABI copies match the compiled ABI"
