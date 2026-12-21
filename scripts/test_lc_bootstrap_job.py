#!/usr/bin/env python3
"""Check the actual bootstrap job's owner arguments without a network or signing key."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from test_lc_trust_refresh import TrustedBeaconTLS


ROOT = Path(__file__).resolve().parents[1]
JOB = ROOT / "tests/e2e/local-net/prover-host/jobs/lc-bootstrap.sh"
ANCHOR = {"chainId": 11155111, "genesisValidatorsRoot": "0x" + "11" * 32,
          "committee": {"beaconRoot": "0x" + "22" * 32, "fork": "gloas"}}


class BootstrapJobTests(unittest.TestCase):
    def run_job(self, trust, owner_exit=0, beacon="https://primary.invalid", prover="./chosen-prover",
                attested=20 * 8192 + 64, signature=None):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            bundle = work / "out/lc-bootstrap"
            bundle.mkdir(parents=True)
            (bundle / "step_public_inputs.bin").write_bytes(attested.to_bytes(32, "little"))
            (bundle / "finality_update.json").write_text(json.dumps({"data": {
                "attested_header": {"beacon": {"slot": str(attested)}},
                "signature_slot": str(signature if signature is not None else attested + 1)}}))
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
            owner.write_text("#!" + sys.executable + "\n" + '''
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
record = {"args": args}
if "--trusted-beacon-anchor" in args:
    record["anchor"] = json.loads(Path(args[args.index("--trusted-beacon-anchor") + 1]).read_text())
with open(os.environ["TEST_LOG"], "a") as output:
    output.write(json.dumps(record) + "\\n")
sys.exit(int(os.environ["TEST_OWNER_EXIT"]))
''')
            owner.chmod(0o700)
            log = work / "calls.jsonl"
            env = {**os.environ, "PATH": str(work) + os.pathsep + os.environ["PATH"],
                   "TEST_WORK": str(work), "TEST_LOG": str(log), "TEST_OWNER_EXIT": str(owner_exit),
                   "TEST_BEACON": beacon,
                   "LC": "0::client", "LIGHT_CLIENT_STEP_PROVER_BIN": prover}
            result = subprocess.run(["bash", str(job)], env=env, text=True, capture_output=True, check=False)
            records = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
            return result, records

    def test_operator_anchor_and_both_providers_reach_the_owner_gate(self):
        anchor = ANCHOR
        result, calls = self.run_job({"anchor": anchor, "independentBeaconUrl": "https://independent.invalid"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 1)
        args = calls[0]["args"]
        self.assertEqual(args[0], "set-committee")
        for flag, value in [("--beacon-url", "https://primary.invalid"),
                            ("--independent-beacon-url", "https://independent.invalid"),
                            ("--step-prover-bin", "./chosen-prover"), ("--an-keys-path", "/run/input"),
                            ("--gloas-fork-slot", "11296768")]:
            self.assertEqual(args[args.index(flag) + 1], value)
        self.assertEqual(calls[0]["anchor"], anchor)

    def test_last_epoch_bundles_pass_the_actual_signing_period_to_the_owner(self):
        attested = 21 * 8192 - 2
        for signature in (attested + 1, 21 * 8192):
            result, calls = self.run_job({"anchor": ANCHOR,
                "independentBeaconUrl": "https://independent.invalid"},
                attested=attested, signature=signature)
            self.assertEqual(result.returncode, 0, result.stderr)
            args = calls[0]["args"]
            self.assertEqual(args[args.index("--period") + 1], str(signature // 8192))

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
        args = calls[0]["args"]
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
            (binaries / "refresh-lc-trust.py").write_text((ROOT / "tests/e2e/local-net/prover-host/refresh-lc-trust.py").read_text())
            sha = "a" * 40
            built = work / "build" / sha / "out"
            built.mkdir(parents=True)
            (built / ".complete").touch()
            trust = work / "trust/lc-beacon-trust.json"
            trust.parent.mkdir()
            source = TrustedBeaconTLS()
            self.addCleanup(source.close)
            inputs = work / "runs/arbitrum-e2e-i0-20260101T000000Z/out/lc-bootstrap/step_public_inputs.bin"
            inputs.parent.mkdir(parents=True)
            slot = int(source.data["/eth/v1/beacon/headers/finalized"]["data"]["header"]["message"]["slot"])
            inputs.write_bytes(slot.to_bytes(32, "little"))
            inputs.with_name("finality_update.json").write_text(json.dumps({"data": {
                "attested_header": {"beacon": {"slot": str(slot)}}, "signature_slot": str(slot + 1)}}))
            trust.write_text(json.dumps(source.profile()))
            log = work / "docker.jsonl"
            docker = binaries / "docker"
            docker.write_text("#!" + sys.executable + "\n" + '''
import json, os, sys
with open(os.environ["TEST_DOCKER_LOG"], "a") as output:
    output.write(json.dumps(sys.argv[1:]) + "\\n")
''')
            docker.chmod(0o700)
            env = {**os.environ, "PATH": str(binaries) + os.pathsep + os.environ["PATH"],
                   "TEST_DOCKER_LOG": str(log), "SSL_CERT_FILE": str(source.cert), "NO_PROXY": "localhost,127.0.0.1"}
            env.pop("SSH_ORIGINAL_COMMAND", None)
            for job in ("lc-bootstrap", "lc-prove"):
                result = subprocess.run(["bash", str(dispatcher), "job", "arbitrum-e2e-i0-20260101T000000Z",
                                         sha, job], input="{}", text=True, capture_output=True, env=env, check=False)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = [json.loads(line) for line in log.read_text().splitlines()]
                run = next(call for call in calls if call[0] == "run")
                mounts = [run[i + 1] for i, arg in enumerate(run[:-1]) if arg == "-v"]
                snapshot = work / "runs/arbitrum-e2e-i0-20260101T000000Z/lc-public-trust.json"
                expected = str(snapshot) + ":/run/lc-beacon-trust.json:ro"
                self.assertEqual(expected in mounts, job == "lc-bootstrap")
                self.assertFalse(any(str(trust) in mount for mount in mounts))
                self.assertEqual(json.loads(snapshot.read_text())["anchor"]["committee"]["beaconRoot"], source.root_word)
                self.assertNotIn("trustedBeaconUrl", json.loads(snapshot.read_text()))
                log.unlink()
            trust.write_text(json.dumps({**source.profile(), "independentBeaconUrl": "https://operator:private-value@beacon.invalid"}))
            result = subprocess.run(["bash", str(dispatcher), "job", "arbitrum-e2e-i0-20260101T000000Z",
                                     sha, "lc-bootstrap"], input="{}", text=True, capture_output=True, env=env, check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("private-value", result.stdout + result.stderr)
            self.assertFalse(log.exists(), "private profile fields must not reach a candidate container")
            trust.unlink()
            result = subprocess.run(["bash", str(dispatcher), "job", "arbitrum-e2e-i0-20260101T000000Z",
                                     sha, "lc-bootstrap"], input="{}", text=True, capture_output=True, env=env, check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(log.exists(), "missing operator trust input must not start a container")


if __name__ == "__main__":
    unittest.main()
