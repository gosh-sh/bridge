#!/usr/bin/env python3
"""Synthetic node replies and an isolated shell driver; no production traffic."""
import base64
import copy
import contextlib
import io
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import production_an_observe as observe
from production_an_evidence import InvalidEvidence
from test_production_an_evidence import fixture
import production_an_evidence as gate

REPO = Path(__file__).resolve().parents[1]


class NetworkObservationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        state = fixture("a" * 64)
        abi = b'{"fields":[]}'
        (self.root / "account.abi.json").write_bytes(abi)
        account = state["accounts"][0]
        self.export = {"network": state["network"], "cut": state["cut"], "balances": []}
        self.approval = {"state": state, "network_reads": {
            "accounts": [{"address": account["address"], "dapp_id": account["dapp_id"],
                          "node_url": "https://node.example", "abi_file": "account.abi.json",
                          "abi_sha256": hashlib.sha256(abi).hexdigest(),
                          "owner_field": "_ownerPubkey", "owner_encoding": "hex"}],
            "block_keepers": [{"public_key": state["block_keepers"][0]["public_key"],
                               "node_url": "https://bk.example"}],
            "supply_export": {"url": "https://export.example/cut.json", "sha256": self.export_hash()},
            "evm": {"chain_id": 11155111},
        }}
        self.account_response = {"account_id": account["address"].split(":")[1],
                                 "dapp_id": account["dapp_id"], "state_timestamp": 123,
                                 "boc": base64.b64encode(b"synthetic account BOC").decode()}
        self.decoded_account = {"address": account["address"], "code_hash": account["code_hash"]}
        self.decoded_owner = {"_ownerPubkey": "0x" + account["owner_public_key"]}
        self.version = {"version": "0.19.7", "git_commit": "synthetic-measured-build"}
        self.requests = []
        self.evm_url = "https://evm.example"
        self.evm_reply = {"jsonrpc": "2.0", "id": 1, "result": "0xaa36a7"}

    def export_hash(self):
        return hashlib.sha256(json.dumps(self.export).encode()).hexdigest()

    def fetch(self, url, payload=None):
        self.requests.append(url)
        if url == self.evm_url:
            self.assertEqual(payload, {"jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": []})
            data = self.evm_reply
        elif "/v2/account?" in url: data = self.account_response
        elif url == "https://bk.example/v2/version": data = self.version
        elif url == "https://export.example/cut.json": data = self.export
        else: raise AssertionError("unexpected public read")
        return data, json.dumps(data).encode()

    def codec(self, executable, arguments, directory):
        self.assertEqual(executable, str(Path("/usr/bin/true").resolve()))
        if arguments[0] == "account":
            self.assertIn("--boc", arguments)
            Path(arguments[-1]).write_bytes(b"synthetic stateinit")
            return self.decoded_account
        self.assertEqual(arguments[:3], ["decode", "account", "data"])
        # The decoder consumes the same verified ABI bytes, not a mutable source path.
        self.assertEqual(Path(arguments[-1]).read_bytes(), (self.root / "account.abi.json").read_bytes())
        return self.decoded_owner

    def check(self):
        with patch.object(observe, "http_json", side_effect=self.fetch), \
             patch.object(observe, "codec_json", side_effect=self.codec), \
             patch.object(observe.shutil, "which", return_value="/usr/bin/true"), \
             patch.dict(os.environ, {"AN_NODE_URL": "https://node.example", "EVM_RPC_URL": self.evm_url}):
            return observe.check_network(self.approval, self.root / "approval.json", output_root=self.root)

    def test_reads_real_node_routes_and_retains_source_responses(self):
        output = self.check()
        route = self.account_response
        self.assertEqual(self.requests, [
            "https://evm.example", "https://node.example/v2/account?account_id=" + route["account_id"] + "&dapp_id=" + route["dapp_id"],
            "https://bk.example/v2/version", "https://export.example/cut.json"])
        self.assertTrue((output / "account-0.json").is_file())
        self.assertEqual(json.loads((output / "observed.json").read_text())["supply"]["total_ecc3"], 0)

    def test_network_code_hash_owner_key_route_and_bk_version_mismatches_refuse(self):
        original = (copy.deepcopy(self.decoded_account), copy.deepcopy(self.decoded_owner),
                    copy.deepcopy(self.account_response), copy.deepcopy(self.version))
        for field in ("code", "owner", "route", "version"):
            with self.subTest(field=field):
                self.decoded_account, self.decoded_owner, self.account_response, self.version = copy.deepcopy(original)
                if field == "code": self.decoded_account["code_hash"] = "b" * 64
                elif field == "owner": self.decoded_owner["_ownerPubkey"] = "0x" + "b" * 64
                elif field == "route": self.account_response["dapp_id"] = "b" * 64
                else: self.version["version"] = "0.19.5"
                with self.assertRaises(InvalidEvidence): self.check()

    def test_approved_raw_balance_export_is_summed_not_a_human_total(self):
        account = self.approval["state"]["accounts"][0]
        self.export["balances"] = [{"address": account["address"], "dapp_id": account["dapp_id"], "ecc3": 10}]
        self.approval["network_reads"]["supply_export"]["sha256"] = self.export_hash()
        with self.assertRaisesRegex(InvalidEvidence, "supply or accumulator"): self.check()
        self.approval["state"]["supply"].update(total_ecc3=10, accumulator_ecc3=10)
        output = self.check()
        self.assertEqual(json.loads((output / "observed.json").read_text())["supply"],
                         {"total_ecc3": 10, "accumulator_ecc3": 10})

    def test_configurable_an_endpoint_and_evm_chain_binding(self):
        self.approval["network_reads"]["accounts"][0]["node_url"] = None
        self.check()
        self.evm_reply["result"] = "0x1"
        with self.assertRaisesRegex(InvalidEvidence, "different chain"): self.check()
        self.evm_reply = {"jsonrpc": "2.0", "id": 1, "error": {"message": "provider error"}}
        with self.assertRaisesRegex(InvalidEvidence, "invalid EVM"): self.check()

    def test_empty_or_false_an_endpoint_does_not_select_environment_default(self):
        for invalid in ("", False):
            with self.subTest(node_url=invalid):
                self.approval["network_reads"]["accounts"][0]["node_url"] = invalid
                with self.assertRaisesRegex(InvalidEvidence, "required text"):
                    self.check()

    def test_credentialed_rpc_url_and_provider_extra_fields_are_not_retained(self):
        marker = "SYNTHETIC_RPC_API_TOKEN"
        self.evm_url = "https://evm.example/v2/" + marker
        self.evm_reply["private_provider_echo"] = marker
        output = self.check()
        for path in output.iterdir():
            if path.is_file(): self.assertNotIn(marker.encode(), path.read_bytes())
        self.evm_reply = {"jsonrpc": "2.0", "id": 1, "error": {"message": marker}}
        errors = io.StringIO()
        with contextlib.redirect_stderr(errors), self.assertRaises(InvalidEvidence): self.check()
        self.assertNotIn(marker, errors.getvalue())

    def test_missing_coverage_changed_abi_and_wrong_export_pin_refuse(self):
        plan = copy.deepcopy(self.approval["network_reads"])
        for field in ("accounts", "block_keepers", "abi", "export"):
            with self.subTest(field=field):
                self.approval["network_reads"] = copy.deepcopy(plan)
                if field in ("accounts", "block_keepers"): self.approval["network_reads"][field] = []
                elif field == "abi": self.approval["network_reads"]["accounts"][0]["abi_sha256"] = "0" * 64
                else: self.approval["network_reads"]["supply_export"]["sha256"] = "0" * 64
                with self.assertRaises(InvalidEvidence): self.check()

    def test_supply_export_cannot_change_cut_or_replace_integer_with_boolean(self):
        self.export["network"] = {**self.export["network"], "global_id": True}
        self.approval["state"]["network"]["global_id"] = 1
        self.approval["network_reads"]["supply_export"]["sha256"] = self.export_hash()
        with self.assertRaisesRegex(InvalidEvidence, "different cut or network"): self.check()

    def test_supplied_http_endpoints_work_but_https_redirect_cannot_downgrade(self):
        self.assertEqual(observe.source_url("http://node.example:8600").scheme, "http")
        self.assertEqual(observe.source_url("https://evm.example").scheme, "https")
        request = observe.urllib.request.Request("https://node.example/v2/version")
        with self.assertRaisesRegex(InvalidEvidence, "downgrade"):
            observe.StateRedirect().redirect_request(request, None, 302, "Found", {}, "http://other.example/version")

    def test_redirect_cannot_replace_the_approved_origin(self):
        sources = [
            ("https://node.example/v2/version", "https://other.example/v2/version"),
            ("https://node.example/v2/version", "https://node.example:444/v2/version"),
            ("http://node.example:8600/v2/version", "http://other.example:8600/v2/version"),
            ("http://node.example:8600/v2/version", "http://node.example:8601/v2/version"),
            ("http://node.example/v2/version", "https://node.example/v2/version"),
        ]
        for status in (301, 302, 303, 307, 308):
            for source, target in sources:
                with self.subTest(status=status, source=source, target=target):
                    request = observe.urllib.request.Request(source)
                    with self.assertRaisesRegex(InvalidEvidence, "approved origin"):
                        observe.StateRedirect().redirect_request(
                            request, None, status, "Redirect", {}, target)

    def test_same_origin_redirects_keep_working_with_normalized_default_ports(self):
        sources = [
            ("https://node.example/v2/version", "https://node.example:443/v2/version/"),
            ("https://node.example:443/v2/version", "https://node.example/v2/version/"),
            ("https://NODE.EXAMPLE/v2/version", "https://node.example/v2/version/"),
            ("http://node.example/v2/version", "http://node.example:80/v2/version/"),
            ("http://node.example:80/v2/version", "http://node.example/v2/version/"),
            ("http://node.example:8600/v2/version", "http://node.example:8600/v2/version/"),
        ]
        for status in (301, 302, 303, 307, 308):
            for source, target in sources:
                with self.subTest(status=status, source=source, target=target):
                    redirected = observe.StateRedirect().redirect_request(
                        observe.urllib.request.Request(source), None, status, "Redirect", {}, target)
                    self.assertEqual(redirected.full_url, target)

    def test_read_only_codec_has_no_signing_command_or_inherited_secrets(self):
        with patch.object(observe.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, b'{}')) as run:
            observe.codec_json("/trusted/tvm-cli", ["account", "--boc", "/public/account.boc"], self.root)
        arguments = run.call_args.args[0]
        self.assertEqual(arguments, ["/trusted/tvm-cli", "-j", "account", "--boc", "/public/account.boc"])
        self.assertEqual(run.call_args.kwargs["env"], {"PATH": os.defpath})


class IndependentReadPlanTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        raw = b'{"network":{},"cut":[],"balances":[]}'
        (self.root / "supply.json").write_bytes(raw)
        state = fixture(hashlib.sha256(raw).hexdigest())
        self.plan = {"accounts": [{"address": state["accounts"][0]["address"], "node_url": None}],
                     "block_keepers": [{"public_key": state["block_keepers"][0]["public_key"], "node_url": "https://bk.example"}],
                     "supply_export": {"url": "https://export.example/cut.json", "sha256": hashlib.sha256(raw).hexdigest()},
                     "evm": {"chain_id": 1}}
        self.approval = {"schema_version": 1, "approval_id": "synthetic-owner",
                         "known_public_identifiers": ["f" * 64], "state": state,
                         "network_reads": copy.deepcopy(self.plan)}
        self.evidence = {"schema_version": 1, "review_id": "synthetic-review",
                         "state": copy.deepcopy(state), "files": {"snapshot": "supply.json"},
                         "network_reads": copy.deepcopy(self.plan)}

    def validate(self):
        args = []
        for name, value in (("approval", self.approval), ("evidence", self.evidence)):
            raw = json.dumps(value).encode()
            path = self.root / (name + ".json")
            path.write_bytes(raw)
            args.extend((str(path), hashlib.sha256(raw).hexdigest()))
        return gate.validate(*args, network=True)

    def test_independently_reviewed_plan_reaches_network_reader(self):
        with patch.object(observe, "check_network", return_value=self.root) as read:
            self.validate()
        read.assert_called_once()

    def test_owner_only_or_changed_read_plan_refuses_before_network(self):
        original = copy.deepcopy(self.evidence)
        for field in ("missing", "account", "bk", "export", "evm"):
            with self.subTest(field=field), patch.object(observe, "check_network") as read:
                self.evidence = copy.deepcopy(original)
                plan = self.evidence["network_reads"]
                if field == "missing": del self.evidence["network_reads"]
                elif field == "account": plan["accounts"][0]["node_url"] = "https://other.example"
                elif field == "bk": plan["block_keepers"][0]["node_url"] = "https://other.example"
                elif field == "export": plan["supply_export"]["sha256"] = "a" * 64
                else: plan["evm"]["chain_id"] = True
                with self.assertRaisesRegex(InvalidEvidence, "independent"):
                    self.validate()
                read.assert_not_called()

    def test_supply_export_must_match_local_independently_reviewed_receipt(self):
        for value in (self.approval, self.evidence):
            value["network_reads"]["supply_export"]["sha256"] = "a" * 64
        with patch.object(observe, "check_network") as read:
            with self.assertRaisesRegex(InvalidEvidence, "reviewed supply receipt"):
                self.validate()
            read.assert_not_called()


class PreflightEntryPointTests(unittest.TestCase):
    def test_acceptance_driver_keeps_artifact_scope_and_owner_entry_requires_records(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp); scripts = root / "scripts"; scripts.mkdir()
            for name in ("production_preflight.sh", "shellnet_e2e.sh"):
                (scripts / name).write_bytes((REPO / "scripts" / name).read_bytes())
            (scripts / "artifact_preflight.sh").write_text('#!/bin/bash\necho ARTIFACT_GATE_REACHED\n')
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith("AN_RELEASE_") and k not in ("SEPOLIA_RPC", "BRIDGE_ADDRESS")}
            def run(name, *args):
                return subprocess.run(["bash", str(scripts / name), *args], env=env, capture_output=True, text=True)
            for args in ((),):
                result = run("production_preflight.sh", *args)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("AN_RELEASE_APPROVAL", result.stderr)
                self.assertNotIn("ARTIFACT_GATE_REACHED", result.stdout)
            result = run("shellnet_e2e.sh")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ARTIFACT_GATE_REACHED", result.stdout)
            for args in (("--unknown",), ("--an-evidence-only", "--unknown")):
                self.assertEqual(run("production_preflight.sh", *args).returncode, 2)


if __name__ == "__main__":
    unittest.main()
