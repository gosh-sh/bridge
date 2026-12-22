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
sys.path.insert(0, str(ROOT / "crates/eth-light-client-relayer/src/bin"))
from test_verify_beacon_anchor import CHAIN, GENESIS, GENESIS_ROOT, PERIOD, PERIOD_SLOTS, fixture

ANCHOR = {"chainId": 11155111, "genesisValidatorsRoot": "0x" + "11" * 32,
          "committee": {"beaconRoot": "0x" + "22" * 32, "fork": "gloas"}}


class BootstrapJobTests(unittest.TestCase):
    def run_job(self, trust, owner_exit=0, beacon="https://primary.invalid", prover="./chosen-prover"):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            config = work / "trust.json"
            if trust is not None:
                config.write_text(json.dumps(trust))
            common = work / "common.sh"
            common.write_text('set -euo pipefail\nOUT="$TEST_WORK/out"\nGQL=http://node/graphql\n'
                              'BEACON_URL="$TEST_BEACON"\nSEPOLIA_GLOAS_FORK_SLOT=11296768\n')
            job = work / "job.sh"
            job.write_text(JOB.read_text()
                           .replace('/src/tests/e2e/local-net/prover-host/jobs/common.sh', str(common))
                           .replace('/src/crates/eth-light-client-relayer/src/bin',
                                    str(ROOT / 'crates/eth-light-client-relayer/src/bin'))
                           .replace('/run/lc-beacon-trust.json', str(config)))
            owner = work / "bridge-owner"
            owner.write_text("#!" + sys.executable + " -I\n" + '''
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
record = {"args": args}
record["beacon"] = os.environ.get("BEACON_URL")
record["independent"] = os.environ.get("INDEPENDENT_BEACON_URL")
if "--trusted-beacon-anchor" in args:
    record["anchor"] = json.loads(Path(args[args.index("--trusted-beacon-anchor") + 1]).read_text())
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

    def test_operator_anchor_and_both_providers_reach_the_owner_gate(self):
        anchor = ANCHOR
        result, calls = self.run_job({"anchor": anchor, "independentBeaconUrl": "https://independent.invalid"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 2)
        args = calls[1]["args"]
        self.assertEqual(args[0], "set-committee")
        for flag, value in [("--step-prover-bin", "./chosen-prover"), ("--an-keys-path", "/run/input")]:
            self.assertEqual(args[args.index(flag) + 1], value)
        self.assertEqual(calls[1]["beacon"], "https://primary.invalid")
        self.assertEqual(calls[1]["independent"], "https://independent.invalid")
        self.assertFalse(any("https://" in arg for arg in args))
        self.assertEqual(calls[1]["anchor"], anchor)

    def test_missing_or_incomplete_trust_input_does_not_send_an_owner_write(self):
        for config in [None, {}, {"anchor": {}}, {"anchor": {}, "independentBeaconUrl": ""},
                       {"anchor": {}, "independentBeaconUrl": "https://independent.invalid"},
                       {"anchor": {**ANCHOR, "genesisValidatorsRoot": "bad"},
                        "independentBeaconUrl": "https://independent.invalid"},
                       {"anchor": ANCHOR, "independentBeaconUrl": "https://PRIMARY.invalid."},
                       {"anchor": ANCHOR, "independentBeaconUrl": "https://%70rimary.invalid"},
                       {"anchor": ANCHOR, "independentBeaconUrl": "invalid-url"},
                       {"anchor": ANCHOR, "independentBeaconUrl": "https://other.invalid/bad path"},
                       {"anchor": ANCHOR, "independentBeaconUrl": "https://other.invalid:bad-port"},
                       {"anchor": {**ANCHOR, "committee": {**ANCHOR["committee"], "fork": " "}},
                        "independentBeaconUrl": "https://independent.invalid"}]:
            with self.subTest(config=config):
                result, calls = self.run_job(config)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(calls, [])
                self.assertNotIn("Traceback", result.stderr)

    def test_equivalent_ip_literals_do_not_send_an_owner_write(self):
        result, calls = self.run_job({"anchor": ANCHOR,
                                    "independentBeaconUrl": "https://[2001:0db8:0:0:0:0:0:1]"},
                                   beacon="https://[2001:db8::1]")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(calls, [])

    def test_empty_prover_override_uses_the_same_default_as_lc_prove(self):
        result, calls = self.run_job({"anchor": ANCHOR, "independentBeaconUrl": "https://independent.invalid"}, prover="")
        self.assertEqual(result.returncode, 0, result.stderr)
        args = calls[1]["args"]
        self.assertEqual(args[args.index("--step-prover-bin") + 1], "/bin-ci/export_step_vk_blob")

    def test_failed_owner_command_does_not_continue_or_echo_its_arguments(self):
        result, calls = self.run_job({"anchor": ANCHOR, "independentBeaconUrl": "https://independent.invalid"}, 7)
        self.assertEqual(result.returncode, 7)
        self.assertEqual(len(calls), 1)
        self.assertNotIn("Traceback", result.stderr)


class DispatcherTrustMountTests(unittest.TestCase):
    def test_only_the_owner_job_gets_a_read_only_pin_outside_shared_parameters(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            binaries = work / "bin"
            binaries.mkdir()
            dispatcher = binaries / "ci-entry"
            dispatcher.write_text((ROOT / "tests/e2e/local-net/prover-host/ci-entry").read_text())
            sha = "a" * 40
            built = work / "build" / sha / "out"
            built.mkdir(parents=True)
            (built / ".complete").touch()
            trust = work / "trust/lc-beacon-trust.json"
            trust.parent.mkdir()
            profile = {"chainId": CHAIN, "genesisValidatorsRoot": GENESIS_ROOT,
                       "trustedBeaconUrl": "https://authority.invalid",
                       "independentBeaconUrl": "https://independent.invalid"}
            trust.write_text(json.dumps(profile))
            block_root, bootstrap, finalized = fixture(PERIOD * PERIOD_SLOTS + 90, "gloas", 2945)
            replies = work / "replies.json"
            replies.write_text(json.dumps({
                "/eth/v1/beacon/genesis": {"data": {"genesis_validators_root": GENESIS_ROOT,
                                                   "genesis_time": str(GENESIS)}},
                "/eth/v1/config/spec": {"data": {"DEPOSIT_CHAIN_ID": str(CHAIN)}},
                "/eth/v1/beacon/headers/finalized": finalized,
                "/eth/v1/beacon/headers/" + block_root: finalized,
                "/eth/v1/beacon/light_client/bootstrap/" + block_root: bootstrap,
            }))
            # Install the real helper and checker; substitute only transport and clock.
            (binaries / "refresh-lc-trust.py").write_text(
                (ROOT / "tests/e2e/local-net/prover-host/refresh-lc-trust.py").read_text())
            (binaries / "verify_beacon_anchor.py").write_text(
                (ROOT / "crates/eth-light-client-relayer/src/bin/verify_beacon_anchor.py").read_text()
                + "\nimport os\ndef remote(endpoint):\n"
                  "    return json.loads(Path(os.environ['TEST_REPLIES']).read_text()).__getitem__\n"
                  "time.time = lambda: int(os.environ['TEST_NOW'])\n")
            expected_pin = {"anchor": {"chainId": CHAIN, "genesisValidatorsRoot": GENESIS_ROOT,
                "committee": {"beaconRoot": block_root, "fork": "gloas"}},
                "independentBeaconUrl": profile["independentBeaconUrl"]}
            log = work / "docker.jsonl"
            docker = binaries / "docker"
            docker.write_text("#!" + sys.executable + "\n" + '''
import json, os, sys
with open(os.environ["TEST_DOCKER_LOG"], "a") as output:
    output.write(json.dumps(sys.argv[1:]) + "\\n")
''')
            docker.chmod(0o700)
            env = {**os.environ, "PATH": str(binaries) + os.pathsep + os.environ["PATH"],
                   "TEST_DOCKER_LOG": str(log), "TEST_REPLIES": str(replies),
                   "TEST_NOW": str(GENESIS + (PERIOD * PERIOD_SLOTS + 200) * 12)}
            env.pop("SSH_ORIGINAL_COMMAND", None)
            (built / ".complete").unlink()
            result = subprocess.run(["bash", str(dispatcher), "beacon-preflight"],
                                    text=True, capture_output=True, env=env, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(log.exists(), "early pin refresh must not need Docker or a build")
            (built / ".complete").touch()
            # Legacy dev branches call bootstrap directly; newer branches preflight first.
            for job in ("lc-bootstrap", "lc-trust-preflight", "lc-bootstrap", "lc-prove"):
                result = subprocess.run(["bash", str(dispatcher), "job", "arbitrum-e2e-i0-20260101T000000Z",
                                         sha, job], input="{}", text=True, capture_output=True, env=env, check=False)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = [json.loads(line) for line in log.read_text().splitlines()]
                run = next(call for call in calls if call[0] == "run")
                mounts = [run[i + 1] for i, arg in enumerate(run[:-1]) if arg == "-v"]
                snapshot = work / "runs/arbitrum-e2e-i0-20260101T000000Z/lc-public-trust.json"
                expected = str(snapshot) + ":/run/lc-beacon-trust.json:ro"
                self.assertEqual(expected in mounts, job != "lc-prove")
                self.assertFalse(any(str(trust) in mount for mount in mounts))
                self.assertEqual(json.loads(snapshot.read_text()), expected_pin)
                log.unlink()
            trust.write_text(json.dumps({**profile,
                "trustedBeaconUrl": "https://operator:private-value@beacon.invalid"}))
            # Bootstrap keeps the exact public snapshot checked before deposits.
            result = subprocess.run(["bash", str(dispatcher), "job", "arbitrum-e2e-i0-20260101T000000Z",
                                     sha, "lc-bootstrap"], input="{}", text=True, capture_output=True, env=env, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(snapshot.read_text())["independentBeaconUrl"], "https://independent.invalid")
            self.assertNotIn("private-value", log.read_text())
            log.unlink()
            result = subprocess.run(["bash", str(dispatcher), "job", "arbitrum-e2e-i0-20260101T000000Z",
                                     sha, "lc-trust-preflight"], input="{}", text=True, capture_output=True, env=env, check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("private-value", result.stdout + result.stderr)
            self.assertFalse(log.exists(), "private operator data must not start a container")
            trust.unlink()
            result = subprocess.run(["bash", str(dispatcher), "job", "arbitrum-e2e-i0-20260101T000000Z",
                                     sha, "lc-trust-preflight"], input="{}", text=True, capture_output=True, env=env, check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(log.exists(), "missing pin must stop before deposits")
            snapshot.unlink()
            result = subprocess.run(["bash", str(dispatcher), "job", "arbitrum-e2e-i0-20260101T000000Z",
                                     sha, "lc-bootstrap"], input="{}", text=True, capture_output=True, env=env, check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(log.exists(), "bootstrap must have a successful pre-deposit snapshot")


if __name__ == "__main__":
    unittest.main()
