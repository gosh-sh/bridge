#!/usr/bin/env bash
# Install the Gloas fork slot, the fork schedule and the committee proven by lc-prove.
# Candidate job: no server-side trust profile or dispatcher update is required.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
an=(--an-graphql-url "$GQL" --an-keys-path /run/input --an-light-client "$LC" --an-sender "$LC")
bridge-owner set-gloas-fork-slot --slot "$SEPOLIA_GLOAS_FORK_SLOT" "${an[@]}"
# ChainSafe and PublicNode are separate operators. Keep provider credentials out
# of child process arguments by using the owner CLI's protected environment inputs.
export BEACON_URL
export INDEPENDENT_BEACON_URL=https://ethereum-sepolia-beacon-api.publicnode.com
bridge-owner set-fork-schedule "${an[@]}"
bridge-owner set-committee --bundle-dir "$OUT/lc-bootstrap" \
  --step-prover-bin "${LIGHT_CLIENT_STEP_PROVER_BIN:-/bin-ci/export_step_vk_blob}" "${an[@]}"
