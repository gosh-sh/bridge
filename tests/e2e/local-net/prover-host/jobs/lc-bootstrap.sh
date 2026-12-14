#!/usr/bin/env bash
# Install the Gloas fork slot and the committee proven by lc-prove.
# Input: light-client owner key. LC is the light client's address.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
an=(--an-graphql-url "$GQL" --an-keys-path /run/input --an-light-client "$LC" --an-sender "$LC")
bridge-owner set-gloas-fork-slot --slot "$SEPOLIA_GLOAS_FORK_SLOT" "${an[@]}"
bridge-owner set-committee --bundle-dir "$OUT/lc-bootstrap" "${an[@]}"
