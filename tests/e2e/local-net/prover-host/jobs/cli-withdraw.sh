#!/usr/bin/env bash
# ackinacki-bridge withdraw proof, at once for every burn in BURNS ("<token>:<AN tx>+..."): each
# captures the burn, waits for the bundle that covers it, builds its Circuit 4 proof and sends
# withdrawByProof. The runner starts this job once daemon-withdraw-live has paid every one of them out,
# so each send finds its burn paid and the run ends in success, submit.status already_paid.
# Each run logs to /logs/cli-withdraw-<token>.log. The name is the one the host's ci-entry
# gives a prover's limits.
# HISTORY ("<token>+...", empty by default) names the burns whose witness blocks come from the
# history-only GraphQL server (--proof-gql-endpoint, $GQL_HISTORY) instead of the network's
# own; the burn itself is still captured from the network's own.
# Every proof a run built is left for the runner as /out/withdraw-proof-<token>.json: the
# calldata and its twelve public inputs, which the runner hands to the bridge's verifier.
# Input: the deployer's private key. The CLI signs with a key derived from it, which holds no
# gas: a burn paid out is never sent again.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
load evm.env
export BURNER_PRIVATE_KEY; BURNER_PRIVATE_KEY=$(derive_key "$(tr -d '[:space:]' </run/input)" withdraw-burner)
mkdir -p "$WORK/aggregator/target/release" && ln -sf /bin-ci/aggregate-proof "$WORK/aggregator/target/release/aggregate-proof"
export RPC_URL=$ARB_RPC BRIDGE_GQL_ENDPOINT=$GQL BRIDGE_ANCHOR_LAYER=2 BRIDGE_I_KNOW_THE_WAIT=true
export USDC_BRIDGE_ACCOUNT_ID=1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a
export BRIDGE_PARAMS_DIR=/params BRIDGE_PK_CACHE_DIR=/params/pk_cache BRIDGE_VERIFIERS_DIR=/src/contracts/ethereum/verifiers
export BRIDGE_AGGREGATOR_DIR=$WORK/aggregator
IFS=+ read -r -a burns <<<"$BURNS"
IFS=+ read -r -a history <<<"${HISTORY:-}"
# A token HISTORY names and BURNS does not would be proven from nowhere: the run would end
# well with every proof read from the network's own server.
for h in "${history[@]}"; do
  named=false
  for burn in "${burns[@]}"; do [ "${burn%%:*}" = "$h" ] && named=true; done
  $named || { log "HISTORY names $h, which BURNS does not"; exit 64; }
done
from_history() { local h; for h in "${history[@]}"; do [ "$h" = "$1" ] && return 0; done; return 1; }
pids=() tokens=()
for burn in "${burns[@]}"; do
  token=${burn%%:*} tx=${burn#*:}
  # One proof per snark directory: each burn has its own.
  dir=$WORK/withdraw-proof-$token
  mkdir -p "$dir/snark" "$dir/out"
  rm -f "$dir"/out/proof_event_*.json "$OUT/withdraw-proof-$token.json"
  endpoint=()
  if from_history "$token"; then
    endpoint=(BRIDGE_PROOF_GQL_ENDPOINT="$GQL_HISTORY")
    log "withdraw proof --tx-hash $tx --token $token, witness blocks from $GQL_HISTORY"
  else
    log "withdraw proof --tx-hash $tx --token $token"
  fi
  env "${endpoint[@]}" BRIDGE_WORK_DIR="$dir" BRIDGE_SNARK_DIR="$dir/snark" \
    ackinacki-bridge --json --yes --non-interactive withdraw proof --tx-hash "$tx" --token "$token" \
    --prover-out-dir "$dir/out" \
    >>"/logs/cli-withdraw-$token.log" 2>&1 &
  pids+=("$!") tokens+=("$token")
done
status=0
for i in "${!pids[@]}"; do
  token=${tokens[$i]}
  rc=0; wait "${pids[$i]}" || rc=$?
  if [ "$rc" -ne 0 ]; then
    log "the withdraw proof of $token exited $rc"; status=1; continue
  fi
  # The proof this run built, and no other: exactly one file in a directory emptied above.
  proofs=("$WORK/withdraw-proof-$token"/out/proof_event_*.json)
  if [ "${#proofs[@]}" -ne 1 ] || [ ! -f "${proofs[0]}" ]; then
    log "$token: expected one proof_event_*.json in $WORK/withdraw-proof-$token/out, found $(find "$WORK/withdraw-proof-$token/out" -name 'proof_event_*.json' | wc -l)"
    status=1; continue
  fi
  cp "${proofs[0]}" "$OUT/withdraw-proof-$token.json"
  log "$token: proof left as withdraw-proof-$token.json"
done
exit "$status"
