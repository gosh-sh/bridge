#!/usr/bin/env bash
# A copy of the deposit relayer's state file where the runner can read it: the dispatcher's `get`
# serves the files directly in /out, and the daemon keeps its state in a directory of its own
# there. The daemon replaces the file by a rename, so the copy is a whole state. It holds no key.
# Writes deposit-relayer-state.json.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
cp "$OUT/deposit-relayer-state/deposit-relayer-state.json" "$OUT/deposit-relayer-state.json.new"
mv "$OUT/deposit-relayer-state.json.new" "$OUT/deposit-relayer-state.json"
