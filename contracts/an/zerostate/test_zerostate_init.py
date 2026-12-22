#!/usr/bin/env python3
"""Tests for zerostate_init.py.

    python3 contracts/an/zerostate/test_zerostate_init.py
"""

import json
import os
import pathlib
import re
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))
import zerostate_init  # noqa: E402

OK = "TVM terminated with exit code 0"
CELL = "te6ccgEBAQEAAgAAAA=="

# Stands in for the placed encoder .tvc. `initialize()` must copy whatever
# `artefact(ENCODER_TVC)` returns before running the debugger on it (the
# debugger rewrites the persistent-data cell of any image it is given, and
# the placed file is a tracked artefact checked against a sha256 manifest),
# so the fake has to be a real file, not just a string.
ENCODER_TVC_CONTENT = b"pretend-encoder-bytes"


class FakeRun:
    def __init__(self):
        self.commands = []

    def __call__(self, cmd):
        self.commands.append(cmd)
        if "getBridgeData" in cmd:
            return f'{OK}\n{{"value0":"{CELL}"}}\n'
        return OK


def image_argument(cmd):
    """The path following `-i` in a debugger command line."""
    parts = cmd.split()
    return parts[parts.index("-i") + 1]


def params_argument(cmd):
    """The `-p '<json>'` payload of a debugger command line, parsed back."""
    start = cmd.index("-p '") + len("-p '")
    end = cmd.index("' -i", start)
    return json.loads(cmd[start:end])


def make_artefact(encoder_tvc_path):
    def artefact(src):
        if src == zerostate_init.ENCODER_TVC:
            return encoder_tvc_path
        return f"/placed/{src}"
    return artefact


def context(run, encoder_tvc_path):
    return {
        "version": zerostate_init.CONTEXT_VERSION,
        "tvm_debugger": "/tools/tvm-debugger",
        "zerostate_helper": "/tools/zerostate-helper",
        "zerostate_path": "./config/zerostate",
        "account_tvc": "/tmp/stub.tvc",
        "update_zero_abi": "./contracts/0.79.3_compiled/updatezerocontract/UpdateZeroContract.abi.json",
        "root_keys": "./config/BlockKeeperContractRoot.keys.json",
        "address": "0:" + "1a" * 32,
        "keys": "./config/USDCBridge.keys.json",
        "usdc_wallet": "0:" + "ab" * 32,
        "balance": 1_000_000_000_000,
        "dapp_id": "0x" + "00" * 32,
        "abi_header": "'{\"expire\":1}'",
        "run": run,
        "format_params": lambda params: "'" + json.dumps(params) + "'",
        "get_code": lambda path: f"code-of:{path}",
        "read_public_key": lambda path: "aa" * 32,
        "artefact": make_artefact(encoder_tvc_path),
    }


class InitializeTest(unittest.TestCase):
    def setUp(self):
        configured = patch.object(zerostate_init, "L1_BRIDGE", "0x" + "42" * 20)
        configured.start()
        self.addCleanup(configured.stop)
        settings = patch.dict(os.environ)
        settings.start()
        self.addCleanup(settings.stop)
        for name in ("INITIAL_USDC_BACKING", "USDC_TOKEN", "USDC_DAILY_LIMIT"):
            os.environ.pop(f"BRIDGE_ZS_{name}", None)
        fd, self.encoder_tvc = tempfile.mkstemp(suffix=".tvc")
        with os.fdopen(fd, "wb") as f:
            f.write(ENCODER_TVC_CONTENT)
        self.addCleanup(self._remove_if_present, self.encoder_tvc)

    @staticmethod
    def _remove_if_present(path):
        if os.path.exists(path):
            os.remove(path)

    def context(self, run):
        return context(run, self.encoder_tvc)

    def run_initialize(self):
        run = FakeRun()
        zerostate_init.initialize(self.context(run))
        return run.commands

    def test_missing_or_invalid_l1_address_fails_before_writing_state(self):
        for value in (None, "", "0x" + "00" * 20, "not-an-address"):
            run = FakeRun()
            with patch.object(zerostate_init, "L1_BRIDGE", value):
                with self.assertRaisesRegex(SystemExit, "BRIDGE_ZS_L1_BRIDGE"):
                    zerostate_init.initialize(self.context(run))
            self.assertEqual(run.commands, [])

    def test_commands_run_in_order(self):
        commands = self.run_initialize()
        self.assertEqual(len(commands), 7)
        self.assertIn("-m getBridgeData", commands[0])
        self.assertIn("-m updateCode", commands[1])
        self.assertIn("-m setTrustedL1Bridge", commands[2])
        self.assertIn("-m setEvmBridge", commands[3])
        self.assertIn("-m setLightClientCode", commands[4])
        self.assertIn("-m setL2VerifierCode", commands[5])
        self.assertIn("add contract", commands[6])

    def test_encoder_runs_with_the_placed_abi_and_decodes_output(self):
        encoder = self.run_initialize()[0]
        self.assertIn("/placed/contracts/an/zerostate/BridgeZerostateData.abi.json", encoder)
        self.assertIn("--decode-out-messages", encoder)

    def test_encoder_runs_on_a_copy_of_the_placed_tvc_not_the_original(self):
        # `tvm-debugger run -i` rewrites the persistent-data cell of
        # whatever image it is given, and the placed encoder .tvc is a
        # tracked file checked against a sha256 manifest, so the debugger
        # must run on a throwaway copy of it.
        seen = {}

        class RecordingRun(FakeRun):
            def __call__(self, cmd):
                output = super().__call__(cmd)
                if "getBridgeData" in cmd:
                    image = image_argument(cmd)
                    seen["image"] = image
                    seen["existed_during_run"] = os.path.exists(image)
                    with open(image, "rb") as f:
                        seen["content"] = f.read()
                return output

        run = RecordingRun()
        zerostate_init.initialize(self.context(run))

        self.assertNotEqual(seen["image"], self.encoder_tvc)
        self.assertTrue(seen["existed_during_run"])
        self.assertEqual(seen["content"], ENCODER_TVC_CONTENT)
        # Nothing left behind: neither the copy nor its containing temp dir.
        self.assertFalse(os.path.exists(seen["image"]))
        self.assertFalse(os.path.isdir(os.path.dirname(seen["image"])))

    def test_abi_header_is_carried_on_every_debugger_call(self):
        run = FakeRun()
        ctx = self.context(run)
        header = ctx["abi_header"]
        zerostate_init.initialize(ctx)
        # getBridgeData, updateCode, setTrustedL1Bridge, setEvmBridge,
        # setLightClientCode, setL2VerifierCode: every call that goes through
        # `_debugger` must carry the caller's expire header; `add contract`
        # (commands[6]) does not go through `_debugger` and carries none.
        for cmd in run.commands[:6]:
            self.assertIn(f"--abi-header {header}", cmd)

    def test_encoder_params_match_getBridgeData(self):
        run = FakeRun()
        ctx = self.context(run)
        zerostate_init.initialize(ctx)
        params = params_argument(run.commands[0])
        self.assertEqual(params["pubkey"], "0x" + ctx["read_public_key"](ctx["keys"]))
        self.assertEqual(params["usdcWallet"], ctx["usdc_wallet"])
        self.assertEqual(params["totalMinted"], "0")
        self.assertEqual(params["mintNonce"], "0")
        self.assertEqual(params["mintAccumulatorNonce"], "0")
        self.assertEqual(params["mintedKeys"], [])
        self.assertEqual(params["mintedValues"], [])
        self.assertEqual(params["burnedKeys"], [])
        self.assertEqual(params["burnedValues"], [])
        abi = json.loads(pathlib.Path(__file__).with_name("BridgeZerostateData.abi.json").read_text())
        encoder = next(func for func in abi["functions"] if func["name"] == "getBridgeData")
        self.assertEqual(set(params), {arg["name"] for arg in encoder["inputs"]})
        # Specifically the voucher's code, not the bridge's and not the
        # light client's — a swap here silently ships a bridge that cannot
        # deploy vouchers.
        self.assertEqual(
            params["depositVoucherCode"],
            ctx["get_code"](ctx["artefact"](zerostate_init.VOUCHER_TVC)),
        )

    def test_compiled_encoder_abi_lists_every_public_function_in_its_source(self):
        here = pathlib.Path(__file__).resolve().parent
        source = (here / "BridgeZerostateData.sol").read_text()
        abi = json.loads((here / "BridgeZerostateData.abi.json").read_text())
        functions = re.findall(r"^\s*function (\w+)\([^;{}]*?\)\s+(public|external|private|internal)\b",
                               source, re.M | re.S)
        self.assertEqual(len(functions), len(re.findall(r"^\s*function \w+\(", source, re.M)))
        exported = {name for name, visibility in functions if visibility in ("public", "external")}
        hidden = {name for name, visibility in functions if visibility in ("private", "internal")}
        actual = {f["name"] for f in abi["functions"]}
        self.assertEqual(sorted(exported), sorted(actual))
        self.assertFalse(hidden & actual)

    def test_update_code_carries_the_encoded_cell_and_the_bridge_code(self):
        update = self.run_initialize()[1]
        self.assertIn(CELL, update)
        self.assertIn("code-of:/placed/contracts/an/0.80.1_compiled/exchange/eccBridge.tvc", update)
        self.assertIn("--sign ./config/BlockKeeperContractRoot.keys.json", update)

    def test_initial_usdc_backing_seeds_the_paired_withdrawal_lane(self):
        os.environ.update(BRIDGE_ZS_INITIAL_USDC_BACKING="1250001",
                          BRIDGE_ZS_USDC_TOKEN="0x" + "fd" * 20,
                          BRIDGE_ZS_USDC_DAILY_LIMIT="2000000")
        with patch.object(zerostate_init, "L1_CHAIN_ID", "42161"):
            commands = self.run_initialize()
        params = params_argument(commands[0])
        self.assertEqual(params["mintedKeys"], ["3"])
        self.assertEqual(params["mintedValues"], ["1250001"])
        self.assertEqual(params["burnedKeys"], [])
        self.assertEqual(params["burnedValues"], [])
        self.assertEqual(params["usdcChainId"], "42161")
        registrations = [cmd for cmd in commands if "-m setBridgeToken" in cmd]
        self.assertEqual(len(registrations), 1)
        self.assertEqual(params_argument(registrations[0]), {
            "chainId": "42161", "evmToken": "0x" + "fd" * 20, "tokenId": "3",
            "maxTvl": "0", "dailyLimit": "2000000", "depositsEnabled": False,
        })
        self.assertIn("--sign ./config/USDCBridge.keys.json", registrations[0])
        self.assertIn("add contract", commands[-1])

    def test_invalid_funded_zerostate_parameters_fail_before_mutation(self):
        valid = {"BRIDGE_ZS_INITIAL_USDC_BACKING": str(2**127 - 1),
                 "BRIDGE_ZS_USDC_TOKEN": "0x" + "fd" * 20,
                 "BRIDGE_ZS_USDC_DAILY_LIMIT": str(2**128 - 1)}
        with patch.dict(os.environ, valid):
            params = params_argument(self.run_initialize()[0])
            self.assertEqual(params["mintedValues"], [str(2**127 - 1)])
            for name, value in (
                ("BRIDGE_ZS_INITIAL_USDC_BACKING", "-1"),
                ("BRIDGE_ZS_INITIAL_USDC_BACKING", str(2**127)),
                ("BRIDGE_ZS_USDC_TOKEN", ""),
                ("BRIDGE_ZS_USDC_TOKEN", "0x" + "00" * 20),
                ("BRIDGE_ZS_USDC_DAILY_LIMIT", "0"),
                ("BRIDGE_ZS_USDC_DAILY_LIMIT", str(2**128)),
            ):
                with self.subTest(name=name, value=value), patch.dict(os.environ, {name: value}):
                    run = FakeRun()
                    with self.assertRaisesRegex(SystemExit, name):
                        zerostate_init.initialize(self.context(run))
                    self.assertEqual(run.commands, [])
            run = FakeRun()
            with patch.object(zerostate_init, "L1_CHAIN_ID", "0"):
                with self.assertRaisesRegex(SystemExit, "BRIDGE_ZS_L1_CHAIN_ID"):
                    zerostate_init.initialize(self.context(run))
            self.assertEqual(run.commands, [])

    def test_empty_zerostate_keeps_the_node_placeholder_context(self):
        with patch.object(zerostate_init, "L1_CHAIN_ID", "0"):
            commands = self.run_initialize()
        self.assertEqual(len(commands), 7)
        params = params_argument(commands[0])
        self.assertEqual(params["usdcChainId"], "0")
        self.assertEqual(params["mintedValues"], [])

    def test_owner_calls_are_signed_with_the_bridge_key(self):
        commands = self.run_initialize()
        for cmd in commands[2:6]:
            self.assertIn("--sign ./config/USDCBridge.keys.json", cmd)
            self.assertIn("/placed/contracts/an/0.80.1_compiled/exchange/eccBridge.abi.json", cmd)

    def test_light_client_code_comes_from_the_placed_artefact(self):
        self.assertIn(
            "code-of:/placed/contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient.tvc",
            self.run_initialize()[4],
        )

    def test_l2_verifier_code_comes_from_the_placed_artefact(self):
        self.assertIn(
            "code-of:/placed/contracts/an/0.81.1_compiled/exchange/ArbitrumBlockVerifier.tvc",
            self.run_initialize()[5],
        )

    def test_account_is_added_with_balance_and_dapp_id(self):
        add = self.run_initialize()[6]
        self.assertIn("/tmp/stub.tvc 1000000000000 0:" + "1a" * 32, add)
        self.assertIn("0x" + "00" * 32, add)

    def test_chain_defaults_to_sepolia_and_address_is_explicit(self):
        commands = self.run_initialize()
        params = params_argument(commands[2])
        self.assertEqual(params["chainId"], "11155111")
        self.assertEqual(params["l1Bridge"], "0x" + "42" * 20)
        # Withdrawals to that chain are bound to the same bridge.
        params = params_argument(commands[3])
        self.assertEqual(params["dstChainId"], "11155111")
        self.assertEqual(params["evmBridge"], "0x" + "42" * 20)

    def test_l1_parameters_come_from_the_environment(self):
        os.environ["BRIDGE_ZS_L1_CHAIN_ID"] = "1"
        os.environ["BRIDGE_ZS_L1_BRIDGE"] = "0x" + "fe" * 20
        try:
            reloaded = __import__("importlib").reload(zerostate_init)
            run = FakeRun()
            reloaded.initialize(self.context(run))
            self.assertIn("0x" + "fe" * 20, run.commands[2])
            self.assertIn("0x" + "fe" * 20, run.commands[3])
        finally:
            del os.environ["BRIDGE_ZS_L1_CHAIN_ID"], os.environ["BRIDGE_ZS_L1_BRIDGE"]
            __import__("importlib").reload(zerostate_init)

    def test_unknown_context_version_is_refused(self):
        ctx = self.context(FakeRun())
        ctx["version"] = zerostate_init.CONTEXT_VERSION + 1
        with self.assertRaises(SystemExit) as err:
            zerostate_init.initialize(ctx)
        self.assertIn(str(zerostate_init.CONTEXT_VERSION), str(err.exception))

    def test_missing_context_key_is_named(self):
        ctx = self.context(FakeRun())
        del ctx["usdc_wallet"]
        with self.assertRaises(SystemExit) as err:
            zerostate_init.initialize(ctx)
        self.assertIn("usdc_wallet", str(err.exception))

    def test_a_failed_debugger_call_stops_the_run(self):
        class Failing(FakeRun):
            def __call__(self, cmd):
                output = super().__call__(cmd)
                if "setTrustedL1Bridge" in cmd:
                    return "TVM terminated with exit code 42"
                return output

        run = Failing()
        with self.assertRaises(SystemExit):
            zerostate_init.initialize(self.context(run))
        self.assertEqual(len(run.commands), 3)


if __name__ == "__main__":
    unittest.main()
