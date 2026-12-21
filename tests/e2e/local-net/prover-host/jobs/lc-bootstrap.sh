#!/usr/bin/env bash
# Install the Gloas fork slot and the committee proven by lc-prove.
# Input: light-client owner key. LC is the light client's address.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
an=(--an-graphql-url "$GQL" --an-keys-path /run/input --an-light-client "$LC" --an-sender "$LC")
# This operator-supplied input is mounted read-only only in this owner job.
# Never construct the trusted anchor from the bundle being checked.
python3 - "$OUT/lc-bootstrap" "$BEACON_URL" "$SEPOLIA_GLOAS_FORK_SLOT" "${an[@]}" <<'PY'
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, "/src/crates/eth-light-client-relayer/src/bin")
from verify_beacon_anchor import COMMITTEE_INDEX, fields, provider_host, root

try:
    trust = json.loads(Path("/run/lc-beacon-trust.json").read_text())
    fields(trust, "anchor", "independentBeaconUrl")
    anchor = fields(trust["anchor"], "chainId", "genesisValidatorsRoot", "committee")
    if type(anchor["chainId"]) is not int or anchor["chainId"] != 11155111:
        raise ValueError()
    committee = fields(anchor["committee"], "beaconRoot", "fork")
    if committee["fork"] not in COMMITTEE_INDEX or not isinstance(trust["independentBeaconUrl"], str):
        raise ValueError()
    for word in (anchor["genesisValidatorsRoot"], committee["beaconRoot"]):
        root(word)
    if provider_host(sys.argv[2]) == provider_host(trust["independentBeaconUrl"]):
        raise ValueError()
    bundle_path = Path(sys.argv[1])
    selected = json.loads((bundle_path / "finality_update.json").read_text())
    selected = selected.get("data", selected)
    with (bundle_path / "step_public_inputs.bin").open("rb") as inputs:
        slot_word = inputs.read(32)
    if len(slot_word) != 32:
        raise ValueError()
    attested = int.from_bytes(slot_word, "little")
    signature = int(selected["signature_slot"])
    if (attested != int(selected["attested_header"]["beacon"]["slot"])
            or not 0 < attested < signature < 2**64):
        raise ValueError()
    period = signature // 8192
except (OSError, ValueError, TypeError, KeyError):
    sys.exit("lc-bootstrap requires operator-approved /run/lc-beacon-trust.json (anchor and independentBeaconUrl)")

bundle, beacon, slot, *an = sys.argv[1:]
try:
    with tempfile.TemporaryDirectory(prefix="lc-owner-anchor-") as work:
        anchor = Path(work) / "anchor.json"
        anchor.write_text(json.dumps(trust["anchor"]))
        subprocess.run(["bridge-owner", "set-committee", "--bundle-dir", bundle,
                        "--period", str(period),
                        "--gloas-fork-slot", slot,
                        "--trusted-beacon-anchor", str(anchor), "--beacon-url", beacon,
                        "--independent-beacon-url", trust["independentBeaconUrl"],
                        "--step-prover-bin", os.environ.get("LIGHT_CLIENT_STEP_PROVER_BIN") or "/bin-ci/export_step_vk_blob",
                        *an], check=True)
except subprocess.CalledProcessError as error:
    sys.exit(error.returncode)
PY
