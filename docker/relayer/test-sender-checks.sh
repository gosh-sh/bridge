#!/usr/bin/env bash
# Exercise both roles and the exact cast signatures without a live bridge.
set -euo pipefail
source "$(dirname "$0")/sender-checks.sh"

die() { echo "$*" >&2; exit 1; }
check_rpc=mock
cast() {
  [[ "$*" == "block-number --rpc-url mock" ]] || return 1
  echo 123
}
call_word() {
  [[ "$3" == --block && "$4" == 123 ]] || return 1
  case "$2" in
    'owner()(address)') echo "$owner" ;;
    'pendingOwner()(address)') echo "$pending" ;;
    *) return 1 ;;
  esac
}
reject() {
  if ("$@") 2>/dev/null; then die "unexpected success: $*"; fi
}

bundle=0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
payer=0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
other=0xcccccccccccccccccccccccccccccccccccccccc
zero=0x0000000000000000000000000000000000000000
check_sender_address bundles "$bundle" "0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
check_sender_address withdrawals "$payer" "$bundle"
reject check_sender_address bundles "$payer" "$bundle"
reject check_sender_address withdrawals "$bundle" "$bundle"
for role in bundles withdrawals; do
  sender=$bundle prefix=RELAYER
  if [[ $role == withdrawals ]]; then sender=$payer prefix=WITHDRAW; fi
  reject check_sender_address "$role" "$sender" ""
  reject check_sender_address "$role" "" "$bundle"
  owner=$other pending=$zero
  check_bridge_owners bridge "$sender" "$prefix"
  upper=${sender:2}
  owner=0x${upper^^} reject check_bridge_owners bridge "$sender" "$prefix"
  pending=0x${upper^^} reject check_bridge_owners bridge "$sender" "$prefix"
  owner="" reject check_bridge_owners bridge "$sender" "$prefix"
  pending=invalid reject check_bridge_owners bridge "$sender" "$prefix"
done

# Check the actual role selection in preflight before any RPC or key use.
# Fill the host-only paths as well so either layout reaches the sender check.
dir=$(cd -- "$(dirname -- "$0")" && pwd)
fixture=$(mktemp)
trap 'rm -f -- "$fixture"' EXIT
for service in daemon-live withdraw-live; do
  sed "s/CHANGEME_DEDICATED_EOA/$payer/g;s/CHANGEME/TEST/g" "$dir/../env/$service.env.example" >"$fixture"
  for name in BRIDGE_REPO_DIR RELAYER_BINARY BRIDGE_PARAMS_DIR BRIDGE_STATE_DIR BRIDGE_WORK_DIR \
    BRIDGE_LOG_DIR BRIDGE_AGGREGATE_PROOF_BIN BRIDGE_VERIFIERS_DIR BRIDGE_PK_CACHE_DIR \
    BRIDGE_DUMP_SUBMISSIONS_DIR; do
    echo "$name=/unused" >>"$fixture"
  done
  pin=$bundle expected="RELAYER_ADDRESS differs"
  if [[ $service == withdraw-live ]]; then pin=$payer expected="WITHDRAW_ADDRESS and BUNDLE_SENDER_ADDRESS must differ"; fi
  for layout in host compose; do
    if output=$(env -i PATH="$PATH" RELAYER_RUNTIME_LAYOUT="$layout" BUNDLE_SENDER_ADDRESS="$pin" \
      bash "$dir/preflight.sh" "$fixture" 2>&1); then
      die "$service passed preflight with a conflicting $layout sender"
    fi
    [[ "$output" == *"$expected"* ]] || die "$service ($layout): $output"
  done
done
