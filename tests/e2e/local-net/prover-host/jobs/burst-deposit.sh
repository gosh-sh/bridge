#!/usr/bin/env bash
# Two deposits whose Deposit log sits behind a burst of other logs in its receipt. EventBurst
# (contracts/ethereum/test/helpers/EventBurst.sol) emits EVENTS_EXTERNAL logs before the first
# and EVENTS_WALLET before the second, then deposits AMOUNT base units of USDC through the run's
# bridge to the Acki Nacki account TO_ACCOUNT (64 hex digits). The first is few enough logs for
# finalizeDeposit by an external message; the second needs the operator's wallet.
# Sent from the deployer's key, so the runner starts this job only once the CLI's own deposit is
# mined: the two never share a nonce.
# Input: the deployer's private key. Writes burst.env: BURST_ADDRESS, BURST_TX_EXTERNAL,
# BURST_TX_WALLET.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
load evm.env
pk=$(tr -d '[:space:]' </run/input)
[[ ${TO_ACCOUNT:-} =~ ^[0-9a-fA-F]{64}$ ]] || { echo "TO_ACCOUNT must be 64 hex digits" >&2; exit 1; }
: "${AMOUNT:?}" "${EVENTS_EXTERNAL:?}" "${EVENTS_WALLET:?}"
rm -f "$OUT/burst.env"
rm -rf "$WORK/burst-evm" && cp -r /bin-ci/evm "$WORK/burst-evm" && cd "$WORK/burst-evm"

# One field of the JSON object on stdin.
field() { python3 -c 'import json, sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"; }
# Sends a transaction and prints its hash; `cast send --json` prints the receipt, and a mined
# revert has status 0x0.
sent() { # <what> <cast send arguments…>
  local what=$1 receipt
  shift
  receipt=$(cast send --rpc-url "$ARB_RPC" --private-key "$pk" --json "$@") || {
    echo "$what was not sent" >&2
    exit 1
  }
  [ "$(field status <<<"$receipt")" = 0x1 ] || {
    echo "$what reverted: $(field transactionHash <<<"$receipt")" >&2
    exit 1
  }
  field transactionHash <<<"$receipt"
}

burst=$(forge create test/helpers/EventBurst.sol:EventBurst --rpc-url "$ARB_RPC" --private-key "$pk" \
  --broadcast --json | field deployedTo)
log "EventBurst at $burst"
emit burst.env "BURST_ADDRESS=$burst"
approval=$(sent "the USDC approval" "$ARB_USDC" "approve(address,uint256)" "$burst" "$((2 * AMOUNT))")
log "approved $((2 * AMOUNT)) base units of USDC: $approval"
for kind in EXTERNAL WALLET; do
  events=EVENTS_$kind
  tx=$(sent "the deposit behind ${!events} events" "$burst" \
    "depositAfter(uint256,address,address,uint256,bytes32)" \
    "${!events}" "$BRIDGE_ADDRESS" "$ARB_USDC" "$AMOUNT" "0x$TO_ACCOUNT")
  log "deposit of $AMOUNT behind ${!events} events: $tx"
  emit burst.env "BURST_TX_$kind=$tx"
done
cat "$OUT/burst.env"
