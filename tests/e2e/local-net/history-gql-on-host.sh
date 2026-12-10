#!/usr/bin/env bash
# Starts a second GraphQL server ON the local-network host, next to the network's own
# q_server0: q_server_history serves the block manager's history proofs store
# (bm-history-proofs.db) and nothing else. Its main database is an empty copy of the schema,
# with no archive beside it, so a block it returns can only have come from the store. That
# is the state a real network is in once the block manager's archive has rotated away.
# The withdrawal proof of the Arbitrum e2e reads its witness blocks from it.
#
# The service joins the network's own compose project (dexdo_e2e), so the teardown the
# pipeline already runs (acki-nacki's tests/dexdo/down.sh: `down -v --remove-orphans`)
# removes it with the rest. It listens on 127.0.0.1:3001 of this host.
#
# Piped over ssh (`bash -s`); prints HISTORY_GQL_IMAGE=<image> and HISTORY_GQL=started.
set -euo pipefail
ACKI_DIR=${ACKI_DIR:?ACKI_DIR is required}
COMPOSE=docker/dexdo-e2e.compose.yaml
cd "$ACKI_DIR"

# The image the network's GraphQL server runs, by what its container was created from: the
# two servers must be one build.
container=$(docker compose -f "$COMPOSE" ps -q q_server0)
[ -n "$container" ] || { echo "FATAL: q_server0 is not running in $ACKI_DIR" >&2; exit 66; }
image=$(docker inspect "$container" --format '{{.Config.Image}}')

overlay=$(mktemp --suffix=.compose.yaml)
trap 'rm -f "$overlay"' EXIT
# After docker/test-history-proofs.override.compose.yaml of acki-nacki. Three details carry
# it: `entrypoint: []` (the image's own entrypoint is gql-server, which would take the shell
# command as its arguments), the ./data paths (the image works in /workdir and the block
# manager's volume is at /workdir/data), and `-l 0.0.0.0:3000` (gql-server listens on
# 127.0.0.1 by default, where the published port does not reach it).
cat >"$overlay" <<EOF
services:
  q_server_history:
    image: $image
    entrypoint: []
    init: true
    restart: unless-stopped
    environment:
      BM_API_SOCKET: block_manager:8600
    command:
      - /bin/bash
      - -c
      - >
        until [ -f ./data/bm-history-proofs.db ]; do sleep 1; done;
        cp -n ./data/bm-schema.db ./data/gql-history-only.db;
        exec gql-server -d ./data/gql-history-only.db -l 0.0.0.0:3000 > /logs/qserver.log 2>&1
    ports:
      - 127.0.0.1:3001:3000/tcp
    volumes:
      - BM0DB:/workdir/data
      - source: ../logs/q_server_history
        target: /logs
        type: bind
        bind:
          create_host_path: true
    networks:
      - dexdo-e2e-net
    depends_on:
      - block_manager
EOF

# --no-deps: the running block_manager and the rest of the network stay as they are.
docker compose -f "$COMPOSE" -f "$overlay" up -d --no-deps q_server_history >&2
echo "HISTORY_GQL_IMAGE=$image"
echo "HISTORY_GQL=started"
