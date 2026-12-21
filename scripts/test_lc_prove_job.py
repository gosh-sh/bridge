#!/usr/bin/env python3
"""Check that the actual proving job preserves the selected witness and signing period."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


class ProveJobTests(unittest.TestCase):
    def test_last_epoch_signatures_keep_the_witness_used_by_the_real_prover_command(self):
        for signature in (21 * 8192 - 1, 21 * 8192):
            with self.subTest(signature=signature), tempfile.TemporaryDirectory() as directory:
                work = Path(directory)
                out = work / "out"
                out.mkdir()
                common = work / "common.sh"
                common.write_text('set -euo pipefail\nOUT="$TEST_WORK/out"\nWORK="$TEST_WORK"\n'
                                  'LC_STEP_KEY_DIR="$TEST_WORK/key"\nBEACON_URL=https://primary.invalid\n'
                                  'log() { :; }\nemit() { local f=$1; shift; printf "%s\\n" "$@" >>"$OUT/$f"; }\n')
                job = work / "job.sh"
                job.write_text((ROOT / "tests/e2e/local-net/prover-host/jobs/lc-prove.sh").read_text()
                               .replace('/src/tests/e2e/local-net/prover-host/jobs/common.sh', str(common))
                               .replace('/out/lc-bootstrap', str(out / 'lc-bootstrap'))
                               .replace('/logs/lc-prove', str(work / 'logs')))
                # The fake relayer supplies one selected witness to the actual wrapper.
                # The fake native prover checks that exact input before emitting a bundle.
                relayer = work / "eth-lc-relayer"
                relayer.write_text("#!" + sys.executable + "\n" + '''
import json, os, subprocess, sys
from pathlib import Path
w = Path(os.environ["TEST_WORK"])
update = w / "selected.json"
update.write_text(json.dumps({"data": {"attested_header": {"beacon": {"slot": str(21*8192-2)}},
                                      "signature_slot": os.environ["TEST_SIGNATURE"]}}))
committee = w / "selected-committee.json"
committee.write_text('{"selected":true}')
args = sys.argv[1:]
subprocess.run([args[args.index("--step-prover-bin")+1]], check=True,
               env={**os.environ, "FINALITY_UPDATE_PATH": str(update), "COMMITTEE_JSON_PATH": str(committee)})
''')
                prover = work / "native-prover"
                prover.write_text("#!" + sys.executable + "\n" + '''
import os
from pathlib import Path
w = Path(os.environ["TEST_WORK"])
out = w / "out/lc-bootstrap"
assert (out / "finality_update.json").read_bytes() == Path(os.environ["FINALITY_UPDATE_PATH"]).read_bytes()
assert (out / "committee.json").read_bytes() == Path(os.environ["COMMITTEE_JSON_PATH"]).read_bytes()
(out / "step_public_inputs.bin").write_bytes((21*8192-2).to_bytes(32,"little") + bytes(128) + bytes([1])*32)
''')
                relayer.chmod(0o700)
                prover.chmod(0o700)
                result = subprocess.run(["bash", str(job)], capture_output=True, text=True, check=False,
                    env={**os.environ, "PATH": str(work) + os.pathsep + os.environ["PATH"],
                         "TEST_WORK": str(work), "TEST_SIGNATURE": str(signature),
                         "LIGHT_CLIENT_STEP_PROVER_BIN": str(prover)})
                self.assertEqual(result.returncode, 0, result.stderr)
                values = dict(line.split("=", 1) for line in (out / "lc.env").read_text().splitlines())
                self.assertEqual(values["LC_PERIOD"], str(signature // 8192))
                self.assertEqual(values["LC_ATTESTED_SLOT"], str(21 * 8192 - 2))


if __name__ == "__main__":
    unittest.main()
