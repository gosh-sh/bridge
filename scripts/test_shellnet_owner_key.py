"""Exercise the shellnet launchers without a node, real keys or a real relayer."""

import json
import os
from pathlib import Path
import shutil
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

CRATES = Path(__file__).resolve().parents[1] / "crates"
PROVER = CRATES / "bridge-prover-libraries"
MINT = CRATES / "ackinacki-bridge/scripts/deploy_msig_and_mint.sh"
FIXTURE = PROVER / "python/contracts/USDCBridge.shellnet.keys.json"


class ShellnetOwnerKey(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for directory in ("scripts", "python", "logs", "target/release", "L1_config", "L2_config"):
            (self.root / directory).mkdir(parents=True)
        for directory in ("helper", "contracts"):
            (self.root / "python" / directory).symlink_to(PROVER / "python" / directory)
        for path in (PROVER / "scripts").glob("*withdraw*.sh"):
            shutil.copy(path, self.root / "scripts")
        self.launchers = list((self.root / "scripts").glob("launch_withdraw_e2e*.sh"))
        self.assertEqual(len(self.launchers), 3)
        for level in (1, 2):
            (self.root / f"L{level}_config/env").write_text(f"BRIDGE_ANCHOR_LEVEL={level}\n")
        self.env = dict(PATH=f"{self.root}:{os.environ['PATH']}", BRIDGE_GQL_ENDPOINT="fake",
                        RPC_URL="fake", BRIDGE_ADDRESS="fake", RELAYER_PRIVATE_KEY="fake",
                        BRIDGE_AGGREGATOR_DIR=".", BRIDGE_VERIFIERS_DIR=".", BRIDGE_PARAMS_DIR=".")
        self.executable("target/release/relayer", """
            test -z "${USDC_BRIDGE_KEY_PATH+x}" || exit 1
            echo 'waiting for WithdrawalInitiated'
            echo $$ > running
            exec /bin/sleep 10
        """)
        # The launcher reads the log as soon as `running` has a PID, so a fake
        # relayer logs before it writes `running`.
        self.executable("sleep", """
            for _ in {1..100}; do
                if test -s running; then exit 0; fi
                /bin/sleep 0.02
            done
            exit 1
        """)
        self.driver = self.root / "python/test_deploy_and_withdraw_only.py"
        self.driver.write_text("raise SystemExit(78)")

    def executable(self, name, body):
        path = self.root / name
        path.write_text("#!/usr/bin/env bash\n" + body)
        path.chmod(0o700)

    def invoke(self, script):
        return subprocess.run(["bash", str(script)], cwd=self.root, env=self.env, timeout=5,
                              text=True, capture_output=True)

    def test_missing_and_public_keys_fail_before_launch_or_mint(self):
        copy = self.root / "copied.keys.json"
        shutil.copy(FIXTURE, copy)
        for key in ("", str(FIXTURE), str(copy), str(self.root / "missing")):
            if key:
                self.env["USDC_BRIDGE_KEY_PATH"] = key
            for script in [*self.launchers, MINT]:
                with self.subTest(script=script, key=key):
                    result = self.invoke(script)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("USDC_BRIDGE_KEY_PATH", result.stderr)
                    self.assertFalse((self.root / "running").exists())

    def test_published_keys_stay_blocked_when_devnet_replaces_the_fixtures(self):
        with patch.object(sys, "path", [str(PROVER / "python"), *sys.path]):
            from helper import bridge_e2e as bridge
        replaced = self.root / "replacement.json"
        replaced.write_text(json.dumps({"public": "ab" * 32}))
        with patch.object(bridge, "USDC_BRIDGE_KEYS", replaced), \
                patch.object(bridge, "USDC_BRIDGE_KEYS_SHELLNET", replaced):
            for public in (
                "6d035eea4793ef1ea3892114b768c6c5fed21f8727610ac9933c876ead9dd256",
                "3deb27eeaaad4d49e466009c417936fcbfd8f9f969eac3386260edd123a20042",
            ):
                copy = self.root / "copied.json"
                copy.write_text(json.dumps({"public": public.upper(), "secret": "cd" * 32}))
                with self.assertRaisesRegex(SystemExit, "public local-network fixture"):
                    bridge.bridge_key_path(True, copy)

    def test_real_launcher_requires_payout_configuration(self):
        key = self.root / "private.keys.json"
        key.write_text(json.dumps({"public": "ab" * 32, "secret": "cd" * 32}))
        self.env["USDC_BRIDGE_KEY_PATH"] = str(key)
        for field in ("RPC_URL", "BRIDGE_ADDRESS", "RELAYER_PRIVATE_KEY"):
            with self.subTest(field=field), patch.dict(self.env, {field: ""}):
                result = self.invoke(self.root / "scripts/launch_withdraw_e2e_real.sh")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(field, result.stderr)
                self.assertFalse((self.root / "running").exists())

    def test_preparation_failure_stops_the_child_and_preserves_exit_code(self):
        key = self.root / "private.keys.json"
        key.write_text(json.dumps({"public": "ab" * 32, "secret": "cd" * 32}))
        self.env["USDC_BRIDGE_KEY_PATH"] = str(key)
        for script in self.launchers:
            with self.subTest(script=script):
                running = self.root / "running"
                running.write_text("")
                result = self.invoke(script)
                self.assertEqual(result.returncode, 78, result.stderr)
                with self.assertRaises(ProcessLookupError):
                    os.kill(int(running.read_text()), 0)

    def test_relayer_startup_refusal_prevents_the_burn(self):
        key = self.root / "private.keys.json"
        key.write_text(json.dumps({"public": "ab" * 32, "secret": "cd" * 32}))
        self.env["USDC_BRIDGE_KEY_PATH"] = str(key)
        self.executable("target/release/relayer", """
            echo 'signer is the bridge owner' >&2
            echo $$ > running
            exit 1
        """)
        self.driver.write_text("from pathlib import Path\nPath('burn-started').touch()\n")
        for script in self.launchers:
            with self.subTest(script=script):
                (self.root / "running").write_text("")
                result = self.invoke(script)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("signer is the bridge owner", result.stdout)
                self.assertFalse((self.root / "burn-started").exists())

    def test_local_drivers_never_replace_an_explicit_owner_key(self):
        key = self.root / "private.keys.json"
        key.write_text("operator key")
        (self.root / "config").mkdir()
        (self.root / "config/USDCBridge.keys.json").write_text("devnet key")
        for driver, entry in [
            ("test_deploy_and_withdraw_only.py", "prepare_withdrawal"),
            ("generate_withdrawals_with_live_event_proving.py", "main"),
        ]:
            with self.subTest(driver=driver), patch.object(sys, "path", list(sys.path)), \
                    patch.dict(os.environ, MODE="local", USDC_BRIDGE_KEY_PATH=str(key),
                               ACKI_NACKI_ROOT=str(self.root), WORK_DIR=str(self.root)):
                run = runpy.run_path(str(PROVER / "python" / driver))[entry]
                # Stop at validation, just after the real local key copy would run.
                validate = Mock(side_effect=RuntimeError("reached validation"))
                with patch.dict(run.__globals__, common=Mock(), time=Mock(), be=Mock(),
                                validate_usdc_bridge_key=validate), \
                        self.assertRaisesRegex(RuntimeError, "reached validation"):
                    run()
                self.assertEqual(validate.call_args.args[1], str(key))
                self.assertEqual(key.read_text(), "operator key")

    def test_unknown_burn_outcome_leaves_the_relayer_running(self):
        key = self.root / "private.keys.json"
        key.write_text(json.dumps({"public": "ab" * 32, "secret": "cd" * 32}))
        self.env["USDC_BRIDGE_KEY_PATH"] = str(key)
        self.driver.write_text("raise SystemExit(1)")
        result = self.invoke(self.launchers[0])
        self.assertEqual(result.returncode, 1)
        self.assertIn("outcome unknown", result.stderr)
        pid = int((self.root / "running").read_text())
        os.kill(pid, 0)
        os.kill(pid, 15)

    def test_only_preparation_failures_return_78(self):
        key = self.root / "private.keys.json"
        key.write_text(json.dumps({"public": "ab" * 32, "secret": "cd" * 32}))
        driver = PROVER / "python/test_deploy_and_withdraw_only.py"
        with patch.dict(os.environ, MODE="shellnet", USDC_BRIDGE_KEY_PATH=str(key)), \
                patch.object(sys, "path", list(sys.path)):
            main = runpy.run_path(str(driver))["main"]
        with patch.dict(os.environ, BRIDGE_READY_TIMEOUT_SECS="invalid"), \
                self.assertRaises(SystemExit) as failure:
            main()
        self.assertEqual(failure.exception.code, 78)
        with patch.dict(main.__globals__, prepare_withdrawal=lambda: sys.exit("key mismatch")), \
                self.assertRaises(SystemExit) as failure:
            main()
        self.assertEqual(failure.exception.code, 78)
        bridge = main.__globals__["be"]
        with patch.dict(main.__globals__, prepare_withdrawal=lambda: ("msig", "abi", set()),
                        tracer=unittest.mock.Mock()), \
                patch.object(bridge, "require_bridged_headroom") as limits, \
                patch.dict(os.environ, BRIDGE_ADDRESS="0x" + "aB" * 20), \
                patch.object(bridge, "require_evm_bridge", return_value=int("ab" * 20, 16)) as destination, \
                patch.object(bridge, "encode_initiate_withdrawal_body") as encode, \
                patch.object(bridge.common, "call_contract", side_effect=SystemExit(1)) as send:
            for check in (limits, destination, encode):
                check.side_effect = RuntimeError("before send")
                with self.assertRaises(SystemExit) as failure:
                    main()
                self.assertEqual(failure.exception.code, 78)
                send.assert_not_called()
                check.side_effect = None
            with patch.dict(os.environ, BRIDGE_ADDRESS="0x" + "ff" * 20), \
                    self.assertRaises(SystemExit) as failure:
                main()
            self.assertEqual(failure.exception.code, 78)
            send.assert_not_called()
            with self.assertRaises(SystemExit) as failure:
                main()
            self.assertEqual(failure.exception.code, 1)
            send.assert_called_once()

    def test_only_a_hex_dapp_id_can_reach_the_cli(self):
        with patch.object(sys, "path", [str(PROVER / "python"), *sys.path]):
            from helper.bridge_e2e import GqlClient
        client = GqlClient("node")
        for value in ("ab" * 32, "bad value", "1" * 65, 123):
            response = {"data": {"blockchain": {"account": {"info": {"dapp_id": value}}}}}
            with patch.object(client, "_gql", return_value=response):
                if value == "ab" * 32:
                    self.assertEqual(client.fetch_account_dapp_id("a", "b"), value)
                else:
                    with self.assertRaisesRegex(RuntimeError, "dapp_id"):
                        client.fetch_account_dapp_id("a", "b")


if __name__ == "__main__":
    unittest.main()
