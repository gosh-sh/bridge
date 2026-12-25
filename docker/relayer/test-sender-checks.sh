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

# Exercise the real call_word and both owner selectors through preflight.sh.
# Use a fake host release, sparse SRS fixtures and a local cast stub.
host=$(mktemp -d)
trap 'rm -f -- "$fixture"; rm -rf -- "$host"' EXIT
cat >"$host/cast" <<'STUB'
#!/usr/bin/env bash
set -eu
case "$*" in
  "wallet address --private-key "*) echo "$TEST_SENDER" ;;
  "chain-id --rpc-timeout 20 --rpc-url https://mock") echo 421614 ;;
  "code $BRIDGE_ADDRESS --rpc-url https://mock") printf '0x%0120d\n' 0 ;;
  "block-number --rpc-url https://mock") echo 123 ;;
  "call $BRIDGE_ADDRESS owner()(address) --block 123 --rpc-url https://mock") echo "$TEST_OWNER" ;;
  "call $BRIDGE_ADDRESS pendingOwner()(address) --block 123 --rpc-url https://mock") echo "$TEST_PENDING" ;;
  "call $BRIDGE_ADDRESS usdc()(address) --rpc-url https://mock") echo "$EXPECTED_USDC_ADDRESS" ;;
  "call $BRIDGE_ADDRESS storedLastSeenBlockSeqNo()(uint64) --rpc-url https://mock") echo "$TEST_CURSOR" ;;
  "call $BRIDGE_ADDRESS storedBkSetCommitment()(uint256) --rpc-url https://mock") echo 1 ;;
  "call $BRIDGE_ADDRESS storedPrevBkSetCommitment()(uint256) --rpc-url https://mock") echo 1 ;;
  "call $BRIDGE_ADDRESS storedLastBkSetUpdateSeqNo()(uint64) --rpc-url https://mock") echo 0 ;;
  "to-dec "*) echo 2 ;;
  *) exit 1 ;;
esac
STUB
printf '#!/bin/sh\necho --allow-source-drift\n' >"$host/binary"
printf '#!/bin/sh\ncase "$*" in *rev-parse*) echo fixture ;; esac\n' >"$host/git"
chmod +x "$host"/{binary,cast,git}
for k in 17 19 20 21 22; do
  file="$host/kzg_bn254_${k}.srs"
  size=$(((128 << k) + 260))
  truncate -s "$size" "$file"
  printf '\x92\x8f\xaf\xb3\xd0\xcc' | dd of="$file" bs=1 seek=$((size - 128)) conv=notrunc 2>/dev/null
done
for service in daemon-live withdraw-live; do
  prefix=RELAYER sender=$bundle
  if [[ $service == withdraw-live ]]; then prefix=WITHDRAW sender=$payer; fi
  sed 's/CHANGEME/TEST/g' "$dir/../env/$service.env.example" >"$fixture"
  for name in BRIDGE_REPO_DIR BRIDGE_PARAMS_DIR BRIDGE_STATE_DIR BRIDGE_WORK_DIR BRIDGE_LOG_DIR \
    BRIDGE_VERIFIERS_DIR BRIDGE_PK_CACHE_DIR BRIDGE_DUMP_SUBMISSIONS_DIR; do
    echo "$name=$host" >>"$fixture"
  done
  cat >>"$fixture" <<ENV
EXPECTED_BRIDGE_COMMIT=fixture
RELAYER_BINARY=$host/binary
BRIDGE_AGGREGATE_PROOF_BIN=$host/binary
BRIDGE_BOOTSTRAP_SEQNO=16384
EXPECTED_GENESIS_PREV_ANCHOR=0x$(printf '%064d' 1)
RPC_URL=https://mock
BRIDGE_ADDRESS=$other
EXPECTED_WITHDRAW_DAPP_FR=1
EXPECTED_WITHDRAW_ACC_FR=2
${prefix}_ADDRESS=$sender
${prefix}_PRIVATE_KEY=$(printf '%064d' 1)
ENV
  for getter in owner pendingOwner; do
    owner=$other pending=$zero
    if [[ $getter == owner ]]; then owner=$sender; else pending=$sender; fi
    if output=$(env -i PATH="$host:$PATH" BUNDLE_SENDER_ADDRESS="$bundle" \
      TEST_OWNER="$owner" TEST_PENDING="$pending" TEST_SENDER="$sender" \
      bash "$dir/preflight.sh" "$fixture" 2>&1); then
      die "$service passed preflight with the $getter key"
    fi
    [[ "$output" == *"${prefix}_ADDRESS matches $getter()"* ]] || die "$service ($getter): $output"
  done
  [[ $service == daemon-live ]] || continue
  # The bridge takes a boundary by its layer count, so its cursor need not be a
  # multiple of 16384: preflight goes on to the BK set, which the stub fails.
  for check in "16389:on-chain BK commitment mismatch" "16383:is behind bootstrap"; do
    if output=$(env -i PATH="$host:$PATH" BUNDLE_SENDER_ADDRESS="$bundle" \
      TEST_OWNER="$other" TEST_PENDING="$zero" TEST_SENDER="$sender" TEST_CURSOR="${check%%:*}" \
      bash "$dir/preflight.sh" "$fixture" 2>&1); then
      die "$service passed preflight at cursor ${check%%:*}"
    fi
    [[ "$output" == *"${check#*:}"* ]] || die "$service (cursor ${check%%:*}): $output"
  done
done
