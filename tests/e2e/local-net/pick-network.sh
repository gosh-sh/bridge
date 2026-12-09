#!/usr/bin/env bash
# Which local network a run takes: the pipeline's first step, on the runner.
#
# A pull request names it with ONE label: `local-network-i0` … `local-network-i5` are networks
# i0 … i5, a host each; i5 is the host dexdo's e2e shares, and its hardware is unstable (the VPS
# is reset from the provider's side now and then). The plain `local-network` is deprecated: it
# was the one network before they were numbered, and still means i5. A run
# started by hand names it with the variable LOCAL_NETWORK (i0 … i5, or a label's name; i5 when
# unset). Writes .local-net/env for the later steps: the network, its host and CI user (the
# Woodpecker secrets LOCAL_NET_HOST_I0 … _I4, LOCAL_NET_HOST for i5, LOCAL_NET_CI_USER, so the
# log masks them), the inventory group the playbooks target (bridge_e2e_<network>), and the
# host lease's id (host-lease.sh): bridge-pr<pull request>-<pipeline>, or
# bridge-manual-<pipeline>. Prints the network and the lease, never the host.
set -euo pipefail

case "${CI_PIPELINE_EVENT:-}" in
  pull_request)
    nets=() deprecated=0
    IFS=',' read -r -a labels <<<"${CI_COMMIT_PULL_REQUEST_LABELS:-}"
    for label in "${labels[@]}"; do
      case "$label" in
        local-network) nets+=(i5); deprecated=1 ;;
        local-network-i[0-5]) nets+=("${label#local-network-}") ;;
      esac
    done
    if [ "${#nets[@]}" -ne 1 ]; then
      echo "FATAL: the pull request carries ${#nets[@]} local-network labels (${CI_COMMIT_PULL_REQUEST_LABELS:-none}):"
      echo "exactly one of local-network-i0 … local-network-i5 picks the network"
      exit 1
    fi
    net=${nets[0]}
    lease="bridge-pr${CI_COMMIT_PULL_REQUEST:?}-${CI_PIPELINE_NUMBER:?}"
    if [ "$deprecated" = 1 ]; then
      echo "note: the label local-network is deprecated; it runs on network i5, whose host is unstable"
    fi
    if [ "$net" = i5 ]; then
      echo "note: network i5's host is reset by its provider now and then, which ends a run on it;"
      echo "local-network-i0 … local-network-i4 pick a steady one"
    fi
    ;;
  *)
    net=${LOCAL_NETWORK:-i5}
    case "$net" in
      local-network) net=i5 ;;
      local-network-*) net=${net#local-network-} ;;
    esac
    if ! [[ $net =~ ^i[0-5]$ ]]; then
      echo "FATAL: LOCAL_NETWORK is '$net', not one of i0 … i5"
      exit 1
    fi
    lease="bridge-manual-${CI_PIPELINE_NUMBER:?}"
    ;;
esac

case "$net" in
  i0) host=${LOCAL_NET_HOST_I0:-} ;;
  i1) host=${LOCAL_NET_HOST_I1:-} ;;
  i2) host=${LOCAL_NET_HOST_I2:-} ;;
  i3) host=${LOCAL_NET_HOST_I3:-} ;;
  i4) host=${LOCAL_NET_HOST_I4:-} ;;
  i5) host=${LOCAL_NET_HOST:-} ;;
esac
if [ -z "$host" ]; then
  echo "FATAL: network $net has no host: its Woodpecker secret is empty"
  exit 1
fi

mkdir -p .local-net
{
  printf 'export LOCAL_NET=%q\n' "$net"
  printf 'export E2E_HOST=%q\n' "$host"
  printf 'export E2E_CI_USER=%q\n' "${LOCAL_NET_CI_USER:?the secret LOCAL_NET_CI_USER is empty}"
  printf 'export TARGET=%q\n' "bridge_e2e_$net"
  printf 'export LEASE_ID=%q\n' "$lease"
} >.local-net/env
echo "local network $net (inventory group bridge_e2e_$net), lease $lease"
