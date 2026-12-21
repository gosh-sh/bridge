#!/usr/bin/env bash
# The Sepolia light client's one trusted input, proven: eth-lc-relayer prove-one proves the
# latest finality update from the beacon chain. Its public inputs carry the commitment of the
# sync committee that signed it; lc-bootstrap sets that commitment once. Writes the bundle to
# /out/lc-bootstrap/ and LC_COMMITMENT, LC_PERIOD and LC_ATTESTED_SLOT to /out/lc.env.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
mkdir -p "$WORK/lc-prover" "$WORK/lc-prove-work" /logs/lc-prove
export STEP_KEY_DIR=$LC_STEP_KEY_DIR   # the prover inherits it: proves with lc-keygen's key
# Preserve the actual public witness selected by the relayer, including its
# signature slot. A second beacon fetch could select a different update.
mkdir -p "$OUT/lc-bootstrap"
export LC_REAL_STEP_PROVER="${LIGHT_CLIENT_STEP_PROVER_BIN:-/bin-ci/export_step_vk_blob}"
cat >"$WORK/lc-prove-selected.sh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
cp "$FINALITY_UPDATE_PATH" /out/lc-bootstrap/finality_update.json
cp "$COMMITTEE_JSON_PATH" /out/lc-bootstrap/committee.json
exec "$LC_REAL_STEP_PROVER" "$@"
SH
chmod 0700 "$WORK/lc-prove-selected.sh"
log "prove-one from $BEACON_URL"
eth-lc-relayer prove-one --beacon-url "$BEACON_URL" \
  --step-prover-bin "$WORK/lc-prove-selected.sh" \
  --prover-dir "$WORK/lc-prover" --srs-path /params/kzg_bn254_19.srs --out-dir "$OUT/lc-bootstrap" \
  --work-dir "$WORK/lc-prove-work" --log-dir /logs/lc-prove
pi=$OUT/lc-bootstrap/step_public_inputs.bin
# Little-endian words of 32 bytes: word 0 opens with the attested slot, word 5 is the
# committee commitment, which the contract takes as a big-endian uint256.
attested=$(od -An -t u8 -j 0 -N 8 --endian=little "$pi" | tr -d ' ')
commitment=0x$(od -An -t x1 -v -j 160 -N 32 "$pi" | tr -s ' \n' '\n' | grep . | tac | tr -d '\n')
signature=$(jq -er '.data.signature_slot // .signature_slot' "$OUT/lc-bootstrap/finality_update.json")
[[ $signature =~ ^[0-9]+$ ]] || { log "invalid signature slot"; exit 1; }
emit lc.env "LC_ATTESTED_SLOT=$attested" "LC_PERIOD=$((signature / 8192))" "LC_COMMITMENT=$commitment"
log "committee of signing period $((signature / 8192)): $commitment"
