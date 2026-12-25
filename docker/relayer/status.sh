#!/usr/bin/env bash
set -Eeuo pipefail
set +x

die() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
kit_dir=${1:-$(cd -- "$script_dir/.." && pwd)}
env_file=${2:-}
[[ -f "$kit_dir/compose.yaml" && -f "$kit_dir/.env" ]] ||
  die "usage: $0 [COMPOSE_DIR] [DAEMON_LIVE_ENV]  (COMPOSE_DIR holds compose.yaml and .env)"
# Non-secret Compose settings: the two roots, the metrics address.
# shellcheck disable=SC1090
source "$kit_dir/.env"
: "${BRIDGE_OPT:?BRIDGE_OPT is not set in $kit_dir/.env}"
: "${BRIDGE_DATA:?BRIDGE_DATA is not set in $kit_dir/.env}"
env_file=${env_file:-$BRIDGE_OPT/env/daemon-live.env}
[[ -r "$env_file" ]] || die "cannot read $env_file"
# shellcheck disable=SC1090
source "$env_file"
unset RELAYER_PRIVATE_KEY

for command_name in cast curl docker jq; do
  command -v "$command_name" >/dev/null || die "$command_name is not installed"
done

cd "$kit_dir"
printf '=== Compose ===\n'
docker compose ps --all
container_id=$(docker compose ps -q daemon-live)
if [[ -n "$container_id" ]]; then
  docker inspect "$container_id" --format \
    'container={{.Name}} status={{.State.Status}} exit={{.State.ExitCode}} oom={{.State.OOMKilled}} restarts={{.RestartCount}} image={{.Image}} started={{.State.StartedAt}}'
  docker top "$container_id" -eo pid,ppid,user,etime,pcpu,pmem,args
else
  printf 'No relayer container exists.\n'
fi

chain_id=$(ETH_RPC_URL="$RPC_URL" cast chain-id)
printf '\n=== EVM chain %s ===\n' "$chain_id"
cursor=$(ETH_RPC_URL="$RPC_URL" cast call "$BRIDGE_ADDRESS" \
  'storedLastSeenBlockSeqNo()(uint64)' | awk '{print $1}')
nonce_latest=$(ETH_RPC_URL="$RPC_URL" cast nonce "$RELAYER_ADDRESS" --block latest)
nonce_pending=$(ETH_RPC_URL="$RPC_URL" cast nonce "$RELAYER_ADDRESS" --block pending)
balance=$(ETH_RPC_URL="$RPC_URL" cast balance "$RELAYER_ADDRESS")
printf 'chain_id=%s bridge=%s cursor=%s EOA=%s nonce=%s/%s balance_wei=%s\n' \
  "$chain_id" "$BRIDGE_ADDRESS" "$cursor" "$RELAYER_ADDRESS" \
  "$nonce_latest" "$nonce_pending" "$balance"

printf '\n=== Shellnet ===\n'
payload='{"query":"{ blockchain { blocks(last: 1) { edges { node { seq_no thread_id } } } } }"}'
# Same order the daemon uses: primary first, then the failover list.
IFS=',' read -r -a gql_endpoints <<<"${BRIDGE_GQL_ENDPOINT},${BRIDGE_GQL_FAILOVER_ENDPOINTS:-}"
response=''
for endpoint in "${gql_endpoints[@]}"; do
  endpoint=${endpoint//[[:space:]]/}
  [[ -n "$endpoint" ]] || continue
  if response=$(curl --fail-with-body --silent --show-error --max-time 20 \
    -H 'content-type: application/json' --data-binary "$payload" "$endpoint" 2>&1) &&
    jq -e '.data.blockchain.blocks.edges | length > 0' >/dev/null <<<"$response"; then
    printf 'answered_by=%s\n' "$endpoint"
    break
  fi
  printf 'endpoint %s unavailable: %s\n' "$endpoint" "$(head -c 200 <<<"$response")"
  response=''
done
if [[ -n "$response" ]]; then
  head=$(jq -er '.data.blockchain.blocks.edges[-1].node.seq_no' <<<"$response")
  thread=$(jq -er '.data.blockchain.blocks.edges[-1].node.thread_id' <<<"$response")
  # The boundary daemon-live goes for: the first multiple past the cursor.
  next=$(((cursor / 16384 + 1) * 16384))
  remaining=$((next - head))
  if (( remaining < 0 )); then
    remaining=0
  fi
  printf 'head=%s thread=%s next_l2_boundary=%s blocks_remaining=%s\n' \
    "$head" "$thread" "$next" "$remaining"
else
  printf 'shellnet GQL unavailable on every configured endpoint\n'
fi

printf '\n=== Persistent state ===\n'
relayer_state=$BRIDGE_OPT/daemon-live/state/relayer-state.json
prover_state=$BRIDGE_OPT/daemon-live/state/prover_state.json
if [[ -s "$relayer_state" ]]; then
  printf '%s\n' "$relayer_state"
  jq '{
    last_processed_seqno,
    last_attempt_seqno,
    attempts_since_progress,
    last_bk_update_processed_seqno,
    bk_update_attempts_since_progress,
    last_observed_on_chain
  }' "$relayer_state"
else
  printf '%s: not created yet\n' "$relayer_state"
fi
if [[ -s "$prover_state" ]]; then
  printf '%s\n' "$prover_state"
  jq '{
    window_size,
    initialized,
    anchor_level,
    stored_last_seen_block_seq_no,
    stored_last_seen_block_height,
    stored_last_bk_set_update_seq_no,
    populated_layers: [
      .layer_windows
      | to_entries[]
      | select(.value.data_len > 0)
      | {
          layer: (.key + 1),
          data_len: .value.data_len,
          write_cursor: .value.write_cursor,
          last_height: .value.last_height
        }
    ]
  }' "$prover_state"
else
  printf '%s: not created yet\n' "$prover_state"
fi
du -sh \
  "$BRIDGE_DATA/params/relayer/pk_cache" \
  "$BRIDGE_DATA/daemon-live/logs" \
  "$BRIDGE_DATA/daemon-live/work"

printf '\n=== GraphQL metrics ===\n'
metrics_listen=${METRICS_LISTEN_ADDR:-127.0.0.1}:${DAEMON_LIVE_METRICS_PORT:-9464}
if metrics=$(curl --silent --show-error --max-time 5 "http://$metrics_listen/metrics" 2>&1); then
  grep -E '^relayer_gql_(requests|errors|failovers|full_rounds)_total' <<<"$metrics" ||
    printf 'no relayer_gql_* samples yet\n'
else
  printf 'metrics endpoint http://%s/metrics unavailable: %s\n' "$metrics_listen" "$metrics"
fi

printf '\n=== Recent significant logs ===\n'
docker compose logs --no-color --since 6h daemon-live 2>&1 |
  grep -E 'Starting shellnet|startup:|bootstrap seed applied|layers=|aggregate-proof|verified|verifyBlock|transaction|hard aborting|bridge reverted|tick failed|ERROR' |
  sed -E $'s/\033\\[[0-9;]*[mK]//g' |
  tail -80 || true
