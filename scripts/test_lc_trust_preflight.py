#!/usr/bin/env python3
"""Exercise the read-only pin job and the actual pre-deposit E2E gates offline."""

import ast
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "crates/eth-light-client-relayer/src/bin"))
from test_verify_beacon_anchor import CHAIN, GENESIS, GENESIS_ROOT, PERIOD, PERIOD_SLOTS, fixture

JOB = ROOT / "tests/e2e/local-net/prover-host/jobs/lc-trust-preflight.sh"
SCENARIO = ROOT / "tests/e2e/local-net/arbitrum/test_arbitrum_e2e.py"


class PreflightTests(unittest.TestCase):
    def run_job(self, pin_present=True, stale=False):
        slot = PERIOD * PERIOD_SLOTS + 90
        block_root, bootstrap, finalized = fixture(slot, "gloas", 2945)
        endpoints = {
            "/eth/v1/beacon/genesis": {"data": {"genesis_validators_root": GENESIS_ROOT,
                                               "genesis_time": str(GENESIS)}},
            "/eth/v1/config/spec": {"data": {"DEPOSIT_CHAIN_ID": str(CHAIN)}},
            "/eth/v1/beacon/light_client/bootstrap/" + block_root: bootstrap,
            "/eth/v1/beacon/headers/" + block_root: finalized,
        }
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            pin = work / "pin.json"
            if pin_present:
                pin.write_text(json.dumps({"anchor": {"chainId": CHAIN,
                    "genesisValidatorsRoot": GENESIS_ROOT,
                    "committee": {"beaconRoot": block_root, "fork": "gloas"}},
                    "independentBeaconUrl": "https://independent.invalid"}))
            replies = work / "replies.json"
            replies.write_text(json.dumps(endpoints))
            common = work / "common.sh"
            common.write_text("set -euo pipefail\nBEACON_URL=https://primary.invalid\n")
            now = GENESIS + (slot + 96 + (PERIOD_SLOTS if stale else 0)) * 12
            source = JOB.read_text().replace(
                "/src/tests/e2e/local-net/prover-host/jobs/common.sh", str(common)
            ).replace("/src/crates/eth-light-client-relayer/src/bin",
                      str(ROOT / "crates/eth-light-client-relayer/src/bin"))
            source = source.replace("/run/lc-beacon-trust.json", str(pin))
            # Replace only transport and clock. The real pin/finality/SSZ checks run.
            source = source.replace("try:\n", "replies = json.loads(Path(" + repr(str(replies)) + ").read_text())\n"
                "remote = lambda endpoint: replies.__getitem__\n"
                "time.time = lambda: " + str(now) + "\ntry:\n", 1)
            script = work / "job.sh"
            script.write_text(source)
            startup = work / "startup"
            startup.mkdir()
            marker = work / "startup-ran"
            (startup / "sitecustomize.py").write_text(
                "from pathlib import Path\nPath(" + repr(str(marker)) + ").touch()\n")
            result = subprocess.run(["bash", str(script)], text=True, capture_output=True, check=False,
                                    env={**os.environ, "PYTHONPATH": str(startup),
                                         "AN_KEYS_PATH": str(work / "must-not-be-read")})
            self.assertFalse(marker.exists(), "job-writable Python startup must not run")
            return result

    def test_actual_job_accepts_current_pin_without_an_owner_key(self):
        result = self.run_job()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"period {PERIOD}", result.stdout)

    def test_actual_job_rejects_missing_or_previous_period_pin(self):
        for options in ({"pin_present": False}, {"stale": True}):
            with self.subTest(options=options):
                result = self.run_job(**options)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("beacon trust preflight failed", result.stderr)
                self.assertNotIn("Traceback", result.stderr)

    def test_direct_scenario_authenticates_the_source_before_the_build(self):
        tree = ast.parse(SCENARIO.read_text())
        functions = {node.name: node for node in tree.body if isinstance(node, ast.FunctionDef)}
        gate = functions["test_03_beacon_source_is_available_before_the_build"]
        self.assertLess(gate.lineno, functions["test_11_build_on_prover_host"].lineno)
        namespace = {}
        exec(compile(ast.Module(body=[gate], type_ignores=[]), str(SCENARIO), "exec"), namespace)
        calls = []
        def unavailable(*args):
            calls.append(args)
            raise AssertionError("approved source is unavailable")
        with self.assertRaisesRegex(AssertionError, "source is unavailable"):
            namespace[gate.name](unavailable)
        self.assertEqual(calls, [("beacon-preflight",)])


    def test_actual_scenario_gates_abort_before_deposits(self):
        tree = ast.parse(SCENARIO.read_text())
        functions = {node.name: node for node in tree.body if isinstance(node, ast.FunctionDef)}
        gates = ("test_14_no_sepolia_committee_change_for_the_rest_of_the_run",
                 "test_39_beacon_pin_is_current_before_deposits")
        self.assertLess(functions[gates[0]].lineno, functions["test_20_genesis_from_the_network"].lineno)
        self.assertLess(functions[gates[1]].lineno, functions["test_40_deposit_sent"].lineno)
        for gate in gates:
            namespace = {"committee_left": lambda needed: None, "REST_SECS": 6300}
            exec(compile(ast.Module(body=[functions[gate]], type_ignores=[]), str(SCENARIO), "exec"), namespace)
            for valid in (True, False):
                with self.subTest(gate=gate, valid=valid):
                    calls = []
                    class Run:
                        def job(self, name):
                            calls.append(name)
                        def finish(self, name, seconds):
                            if not valid:
                                raise AssertionError("missing or stale beacon pin")
                    if valid:
                        namespace[gate](Run())
                    else:
                        with self.assertRaisesRegex(AssertionError, "missing or stale"):
                            namespace[gate](Run())
                    self.assertEqual(calls, ["lc-trust-preflight"])


if __name__ == "__main__":
    unittest.main()
