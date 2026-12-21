#!/usr/bin/env bash
# Read-only trust check before deployments and deposits. No owner key is supplied.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
BEACON_URL="$BEACON_URL" python3 -I -B - <<'PY'
import json
import os
from pathlib import Path
import sys
import time

sys.path.insert(0, "/src/crates/eth-light-client-relayer/src/bin")
from verify_beacon_anchor import fields, preflight_anchor, provider_host, remote

try:
    trust = json.loads(Path("/run/lc-beacon-trust.json").read_text())
    fields(trust, "anchor", "independentBeaconUrl")
    beacon, independent = os.environ["BEACON_URL"], trust["independentBeaconUrl"]
    if trust["anchor"]["chainId"] != 11155111 or provider_host(beacon) == provider_host(independent):
        raise ValueError()
    period = preflight_anchor(trust["anchor"], [remote(beacon), remote(independent)], int(time.time()))
except Exception:
    sys.exit("beacon trust preflight failed: provision a current independently authenticated public pin")
print(f"Independent beacon pin is valid for current period {period}")
PY
