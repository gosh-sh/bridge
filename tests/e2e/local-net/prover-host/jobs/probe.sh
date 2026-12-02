#!/usr/bin/env bash
# What the jobs see of the local network through the proxies: GraphQL behind nginx0 and the
# REST port of every node. Writes probe.env: GRAPHQL_OK, NODE0_8600 ... NODE4_8600.
# And what they see behind qhistory, which has to be the history-only GraphQL server and not
# the network's own: three raw GraphQL answers the runner reads back and judges
# (probe-history-128.json, probe-history-blocks.json, probe-nginx0-blocks.json). A request
# that fails leaves an empty file; this job does not fail on it.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
answer=$(curl -s -m 20 -H 'content-type: application/json' -d '{"query":"{ info { version } }"}' "$GQL" || true)
log "GraphQL: $answer"
case "$answer" in *'"data"'*) emit probe.env GRAPHQL_OK=true ;; *) emit probe.env GRAPHQL_OK=false ;; esac
for n in 0 1 2 3 4; do
  if timeout 5 bash -c "exec 3<>/dev/tcp/node$n/8600" 2>/dev/null; then emit probe.env "NODE${n}_8600=open"; else emit probe.env "NODE${n}_8600=closed"; fi
done
cat "$OUT/probe.env"
# Thread 0, as the prover names it (DEFAULT_THREAD_ID_HEX): 68 zeros.
thread0=$(printf '0%.0s' $(seq 68))
block_128="{ blockchain { blockByHeight(thread_id: \\\"$thread0\\\", height: 128) { height history_proofs { layer root_hash } } } }"
last_block='{ blockchain { blocks(last: 1) { edges { node { seq_no } } } } }'
ask() { # <endpoint> <query> <file in /out>
  curl -s -m 20 -H 'content-type: application/json' -d "{\"query\":\"$2\"}" "$1" >"$OUT/$3" || true
  log "$3: $(head -c 400 "$OUT/$3")"
}
ask "$GQL_HISTORY" "$block_128" probe-history-128.json
ask "$GQL_HISTORY" "$last_block" probe-history-blocks.json
ask "$GQL" "$last_block" probe-nginx0-blocks.json
