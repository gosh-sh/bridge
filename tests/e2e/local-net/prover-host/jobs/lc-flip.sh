#!/usr/bin/env bash
# The runner has verified the committee on chain. Disable owner anchors for
# Sepolia and owner rotation on LC. Input: LC and bridge keys, one JSON per line.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
umask 077
sed -n 1p /run/input >/tmp/lc-owner.keys.json
sed -n 2p /run/input >/tmp/bridge-owner.keys.json
bridge-owner flip-owner --an-graphql-url "$GQL" --an-light-client "$LC" --an-sender "$LC" \
  --an-keys-path /tmp/lc-owner.keys.json --an-bridge-keys-path /tmp/bridge-owner.keys.json \
  --an-usdc-bridge "$AN_BRIDGE"
