#!/usr/bin/env bash
# Two deposits whose Deposit log sits behind a burst of other logs in its receipt. EventBurst
# (contracts/ethereum/test/helpers/EventBurst.sol) emits EVENTS_EXTERNAL logs before the first
# and EVENTS_WALLET before the second, then deposits AMOUNT base units of USDC through the run's
# bridge: the first to the Acki Nacki account TO_EXTERNAL, the second to TO_WALLET (64 hex digits
# each), so that each deposit's credit shows on a recipient of its own. The first is few enough
# logs for finalizeDeposit by an external message; the second needs the operator's wallet.
# Sent from the deployer's key, so the runner starts this job only once the CLI's own deposit is
# mined: the two never share a nonce.
# Input: the deployer's private key. Writes burst.env: BURST_ADDRESS, then BURST_TX_EXTERNAL and
# BURST_TX_WALLET, each only once its deposit is mined and did not revert: the runner checks the
# deposits by them. What the withdrawal takes back it reads from the bridge (its USDC
# liabilities) once this job has ended, so a deposit mined after a failed receipt read counts too.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
load evm.env
pk=$(tr -d '[:space:]' </run/input)
for to in TO_EXTERNAL TO_WALLET; do
  [[ ${!to:-} =~ ^[0-9a-fA-F]{64}$ ]] || { echo "$to must be 64 hex digits" >&2; exit 1; }
done
: "${AMOUNT:?}" "${EVENTS_EXTERNAL:?}" "${EVENTS_WALLET:?}"
rm -f "$OUT/burst.env"
rm -rf "$WORK/burst-evm" && cp -r /bin-ci/evm "$WORK/burst-evm" && cd "$WORK/burst-evm"

# One field of the JSON object on stdin.
field() { python3 -c 'import json, sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"; }
# Sends a transaction and prints its hash; `cast send --json` prints the receipt, and a mined
# revert has status 0x0. Each send waits at most 300 seconds, so the job ends within the bound the
# runner waits for (BURST_JOB_SECS in test_arbitrum_e2e.py).
sent() { # <what> <cast send arguments…>
  local what=$1 receipt
  shift
  receipt=$(cast send --rpc-url "$ARB_RPC" --private-key "$pk" --timeout 300 --json "$@") || {
    echo "$what was not sent" >&2
    exit 1
  }
  [ "$(field status <<<"$receipt")" = 0x1 ] || {
    echo "$what reverted: $(field transactionHash <<<"$receipt")" >&2
    exit 1
  }
  field transactionHash <<<"$receipt"
}

burst=$(timeout 300 forge create test/helpers/EventBurst.sol:EventBurst --rpc-url "$ARB_RPC" \
  --private-key "$pk" --broadcast --json | field deployedTo)
log "EventBurst at $burst"
emit burst.env "BURST_ADDRESS=$burst"
approval=$(sent "the USDC approval" "$ARB_USDC" "approve(address,uint256)" "$burst" "$((2 * AMOUNT))")
log "approved $((2 * AMOUNT)) base units of USDC: $approval"
for kind in EXTERNAL WALLET; do
  events=EVENTS_$kind to=TO_$kind
  tx=$(sent "the deposit behind ${!events} events" "$burst" \
    "depositAfter(uint256,address,address,uint256,bytes32)" \
    "${!events}" "$BRIDGE_ADDRESS" "$ARB_USDC" "$AMOUNT" "0x${!to}")
  log "deposit of $AMOUNT behind ${!events} events to ${!to}: $tx"
  emit burst.env "BURST_TX_$kind=$tx"
done
cat "$OUT/burst.env"
