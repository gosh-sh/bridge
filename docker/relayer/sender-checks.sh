#!/usr/bin/env bash
# Sourced by preflight.sh. Both roles share only the public bundle sender pin.
check_sender_address() {
  local role=$1 sender=$2 bundles=$3
  [[ "$bundles" =~ ^0x[0-9a-fA-F]{40}$ ]] || die "bad BUNDLE_SENDER_ADDRESS"
  [[ "$sender" =~ ^0x[0-9a-fA-F]{40}$ ]] || die "bad $role sender address"
  case "$role" in
    bundles)
      [[ "${sender,,}" == "${bundles,,}" ]] || die "RELAYER_ADDRESS differs from BUNDLE_SENDER_ADDRESS" ;;
    withdrawals)
      [[ "${sender,,}" != "${bundles,,}" ]] || die "WITHDRAW_ADDRESS and BUNDLE_SENDER_ADDRESS must differ" ;;
    *) die "unknown role $role" ;;
  esac
}

check_bridge_owners() {
  local bridge=$1 sender=$2 prefix=$3 getter address head
  # Read both fields on the same side of any acceptOwnership transaction.
  head=$(cast block-number --rpc-url "$check_rpc") || die "cannot read block number"
  [[ "$head" =~ ^[0-9]+$ ]] || die "invalid block number"
  for getter in owner pendingOwner; do
    address=$(call_word "$bridge" "$getter()(address)" --block "$head") || die "cannot read $getter()"
    [[ "$address" =~ ^0x[0-9a-fA-F]{40}$ ]] || die "invalid $getter() response"
    [[ "${address,,}" != "${sender,,}" ]] || die "${prefix}_ADDRESS matches $getter(); use a dedicated EOA"
  done
}
