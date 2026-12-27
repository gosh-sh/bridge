#!/usr/bin/env python3
"""Check the actual bootstrap job's owner arguments without a network or signing key."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
JOB = ROOT / "tests/e2e/local-net/prover-host/jobs/lc-bootstrap.sh"


class BootstrapJobTests(unittest.TestCase):
    def run_job(self, owner_exit=0, beacon="https://primary.invalid", prover="./chosen-prover"):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            common = work / "common.sh"
            common.write_text('set -euo pipefail\nOUT="$TEST_WORK/out"\nGQL=http://node/graphql\n'
                              'BEACON_URL="$TEST_BEACON"\nSEPOLIA_GLOAS_FORK_SLOT=11296768\n')
            job = work / "job.sh"
            job.write_text(JOB.read_text()
                           .replace('/src/tests/e2e/local-net/prover-host/jobs/common.sh', str(common)))
            owner = work / "bridge-owner"
            owner.write_text("#!" + sys.executable + " -I\n" + '''
import json, os, sys
args = sys.argv[1:]
record = {"args": args}
record["beacon"] = os.environ.get("BEACON_URL")
record["independent"] = os.environ.get("INDEPENDENT_BEACON_URL")
with open(os.environ["TEST_LOG"], "a") as output:
    output.write(json.dumps(record) + "\\n")
sys.exit(int(os.environ["TEST_OWNER_EXIT"]))
''')
            owner.chmod(0o700)
            startup = work / "startup"
            startup.mkdir()
            marker = work / "startup-ran"
            (startup / "sitecustomize.py").write_text(
                "from pathlib import Path\nPath(" + repr(str(marker)) + ").touch()\n")
            log = work / "calls.jsonl"
            env = {**os.environ, "PATH": str(work) + os.pathsep + os.environ["PATH"],
                   "TEST_WORK": str(work), "TEST_LOG": str(log), "TEST_OWNER_EXIT": str(owner_exit),
                   "TEST_BEACON": beacon,
                   "LC": "0::client", "LIGHT_CLIENT_STEP_PROVER_BIN": prover}
            env["PYTHONPATH"] = str(startup)
            result = subprocess.run(["bash", str(job)], env=env, text=True, capture_output=True, check=False)
            self.assertFalse(marker.exists(), "job-writable Python startup must not run")
            records = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
            return result, records

    def test_both_operators_reach_the_owner_gate_without_server_profile(self):
        result, calls = self.run_job()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([call["args"][0] for call in calls],
                         ["set-gloas-fork-slot", "set-fork-schedule", "set-committee"])
        args = calls[2]["args"]
        for flag, value in [("--step-prover-bin", "./chosen-prover"), ("--an-keys-path", "/run/input")]:
            self.assertEqual(args[args.index(flag) + 1], value)
        for call in calls[1:]:
            self.assertEqual(call["beacon"], "https://primary.invalid")
            self.assertEqual(call["independent"], "https://ethereum-sepolia-beacon-api.publicnode.com")
            self.assertFalse(any("https://" in arg for arg in call["args"]))

    def test_empty_prover_override_uses_the_same_default_as_lc_prove(self):
        result, calls = self.run_job(prover="")
        self.assertEqual(result.returncode, 0, result.stderr)
        args = calls[2]["args"]
        self.assertEqual(args[args.index("--step-prover-bin") + 1], "/bin-ci/export_step_vk_blob")

    def test_failed_owner_command_does_not_continue_or_echo_its_arguments(self):
        result, calls = self.run_job(7)
        self.assertEqual(result.returncode, 7)
        self.assertEqual(len(calls), 1)
        self.assertNotIn("Traceback", result.stderr)


if __name__ == "__main__":
    unittest.main()
