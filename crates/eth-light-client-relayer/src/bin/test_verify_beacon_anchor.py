#!/usr/bin/env python3
"""Exercise the owner-write preflight with independent offline beacon fixtures."""

import copy
import base64
import contextlib
import hashlib
from http.client import InvalidURL
import io
import json
import os
import unittest
from unittest.mock import patch
import subprocess
import sys
import tempfile
from pathlib import Path

import verify_beacon_anchor as anchor_cli
from verify_beacon_anchor import fork_schedule, provider_host, verify


GENESIS = 1655733600
PERIOD_SLOTS = 8192
PERIOD = 20
CHAIN = 11155111
GENESIS_ROOT = anchor_cli.GENESIS_VALIDATORS_ROOT[CHAIN]
EXECUTION = "0x" + "22" * 32


def hash_pair(left, right):
    return hashlib.sha256(left + right).digest()


def tree(chunks):
    if len(chunks) == 1:
        return chunks[0]
    half = len(chunks) // 2
    return hash_pair(tree(chunks[:half]), tree(chunks[half:]))


def hexword(data):
    return "0x" + data.hex()


def key(index):
    return hashlib.sha512(index.to_bytes(4, "big")).digest()[:48]


MATERIAL = b"".join(key(i) for i in range(513))


def fixture(slot, fork, index):
    # Build the whole tree and read sibling nodes from it. The verifier
    # reconstructs a path using only the serialized committee and those siblings.
    key_nodes = [hashlib.sha256(key(i) + bytes(16)).digest() for i in range(513)]
    committee_root = hash_pair(tree(key_nodes[:512]), key_nodes[512])
    depth = index.bit_length() - 1
    nodes = [bytes(32)] * (1 << depth)
    nodes[index - len(nodes)] = committee_root
    nodes[0] = bytes([85]) * 32
    branch = []
    position = index - len(nodes)
    while len(nodes) > 1:
        branch.append(hexword(nodes[position ^ 1]))
        nodes = [hash_pair(*nodes[i:i + 2]) for i in range(0, len(nodes), 2)]
        position //= 2
    proposer = 9
    parent, body = bytes([3]) * 32, bytes([4]) * 32
    beacon_root = hexword(tree([slot.to_bytes(32, "little"), proposer.to_bytes(32, "little"),
                                parent, nodes[0], body, bytes(32), bytes(32), bytes(32)]))
    beacon = {"slot": str(slot), "proposer_index": str(proposer), "parent_root": hexword(parent),
              "state_root": hexword(nodes[0]), "body_root": hexword(body)}
    execution = ({"execution_block_hash": EXECUTION} if fork == "gloas"
                 else {"execution": {"block_hash": EXECUTION}})
    bootstrap = {"version": fork, "data": {"header": {"beacon": beacon, **execution},
                 "current_sync_committee": {"pubkeys": [hexword(key(i)) for i in range(512)],
                                            "aggregate_pubkey": hexword(key(512))},
                 "current_sync_committee_branch": branch}}
    finalized = {"finalized": True, "execution_optimistic": False,
                 "data": {"canonical": True, "root": beacon_root, "header": {"message": beacon}}}
    return beacon_root, bootstrap, finalized


class AnchorTests(unittest.TestCase):
    def setUp(self):
        self.slot = PERIOD * PERIOD_SLOTS + 90
        self.now = GENESIS + (self.slot + 96) * 12
        self.root, self.bootstrap, self.finalized = fixture(self.slot, "gloas", 2945)
        # Poseidon is supplied by the production step prover. Use a separate
        # deterministic oracle here and assert exactly which bytes it receives.
        self.proposal = {"period": PERIOD, "attestedSlot": self.slot, "commitment": hexword(self.digest(MATERIAL))}
        self.first = self.endpoints(self.root, self.bootstrap, self.finalized)
        self.second = copy.deepcopy(self.first)

    @staticmethod
    def endpoints(root, bootstrap, finalized):
        return {"/eth/v1/beacon/genesis": {"data": {"genesis_validators_root": GENESIS_ROOT,
                                                   "genesis_time": str(GENESIS)}},
                "/eth/v1/config/spec": {"data": {"DEPOSIT_CHAIN_ID": str(CHAIN)}},
                "/eth/v1/beacon/light_client/bootstrap/" + root: bootstrap,
                "/eth/v1/beacon/headers/" + root: finalized,
                "/eth/v1/beacon/headers/finalized": finalized}

    @staticmethod
    def digest(material):
        return hashlib.sha256(material).digest()

    def calculate(self, material):
        self.assertEqual(material, MATERIAL)
        return self.digest(material)

    def verify(self):
        return verify(self.proposal, [self.first.__getitem__, self.second.__getitem__],
                      self.calculate, self.now)

    def recovery(self, slot, fork, index):
        root, bootstrap, finalized = fixture(slot, fork, index)
        replies = self.endpoints(root, bootstrap, finalized)
        replies.pop("/eth/v1/beacon/headers/finalized")
        self.first.update(replies)
        self.second = copy.deepcopy(self.first)
        self.proposal["checkpoint"] = {"finalizedBeaconRoot": root, "finalizedSlot": slot,
                                       "executionBlockHash": EXECUTION}
        return root

    def test_selected_finalized_block_and_commitment_are_checked(self):
        self.assertEqual(self.verify(), CHAIN)
        self.proposal["commitment"] = "0x" + "6f" * 32
        with self.assertRaisesRegex(ValueError, "commitment differs"):
            self.verify()

    def forks(self, **changes):
        # Sepolia's schedule; two forks at one epoch are the shape Hoodi has.
        spec = {"SLOTS_PER_EPOCH": "32", "GENESIS_FORK_VERSION": "0x90000069",
                "ALTAIR_FORK_VERSION": "0x90000070", "ALTAIR_FORK_EPOCH": "0",
                "FULU_FORK_VERSION": "0x90000075", "FULU_FORK_EPOCH": "272640",
                "GLOAS_FORK_VERSION": "0x90000076", "GLOAS_FORK_EPOCH": "353024",
                "HEZE_FORK_VERSION": "0x90000077", "HEZE_FORK_EPOCH": str(2**64 - 1),
                "EIP7928_FORK_VERSION": "0x90000078"}
        spec.update(changes)
        return spec

    def fork_schedule(self):
        return fork_schedule([self.first.__getitem__, self.second.__getitem__])

    def test_fork_schedule_lists_what_both_providers_scheduled(self):
        for peer in (self.first, self.second):
            peer["/eth/v1/config/spec"]["data"].update(self.forks())
        self.assertEqual(self.fork_schedule(), {
            "chainId": CHAIN, "forkSlots": [0, 8724480, 11296768],
            "forkVersions": [0x90000070, 0x90000075, 0x90000076]})

    def test_fork_schedule_refuses_disagreement_wrong_network_and_disorder(self):
        first, second = (peer["/eth/v1/config/spec"]["data"] for peer in (self.first, self.second))
        first.update(self.forks())
        second.update(self.forks(GLOAS_FORK_EPOCH="353025"))
        with self.assertRaisesRegex(ValueError, "disagree"):
            self.fork_schedule()
        second.update(self.forks(DEPOSIT_CHAIN_ID="1"))
        with self.assertRaisesRegex(ValueError, "wrong network"):
            self.fork_schedule()
        for peer in (first, second):
            peer.update(self.forks(GLOAS_FORK_VERSION="0x90000074", DEPOSIT_CHAIN_ID=str(CHAIN)))
        with self.assertRaisesRegex(ValueError, "do not grow"):
            self.fork_schedule()

    def test_bootstrap_must_match_the_selected_block(self):
        _, different, _ = fixture(self.slot + 1, "gloas", 2945)
        for peer in (self.first, self.second):
            peer["/eth/v1/beacon/light_client/bootstrap/" + self.root] = different
        with self.assertRaisesRegex(ValueError, "selected beacon root"):
            self.verify()

    def test_committee_branch_and_fork_are_checked(self):
        path = "/eth/v1/beacon/light_client/bootstrap/" + self.root
        self.second[path]["data"]["current_sync_committee"]["pubkeys"][0] = hexword(key(600))
        with self.assertRaisesRegex(ValueError, "state root"):
            self.verify()
        self.second[path] = copy.deepcopy(self.bootstrap)
        self.second[path]["version"] = "electra"
        with self.assertRaisesRegex(ValueError, "fork mismatch"):
            self.verify()

    def test_bootstrap_rejects_mismatched_network_and_missing_secondary(self):
        self.second["/eth/v1/config/spec"]["data"]["DEPOSIT_CHAIN_ID"] = "1"
        with self.assertRaisesRegex(ValueError, "wrong network"):
            self.verify()
        self.second.clear()
        with self.assertRaises(KeyError):
            self.verify()
        with self.assertRaisesRegex(ValueError, "two independent"):
            verify(self.proposal, [self.first.__getitem__], self.calculate, self.now)

    def test_period_boundary_uses_current_committee_and_exact_old_checkpoint(self):
        self.proposal["attestedSlot"] = PERIOD * PERIOD_SLOTS - 1
        self.assertEqual(self.verify(), CHAIN)
        self.recovery(PERIOD * PERIOD_SLOTS - 1, "electra", 86)
        self.assertEqual(self.verify(), CHAIN)

    def test_electra_committee_is_valid_until_end_of_previous_period_grace(self):
        root, bootstrap, finalized = fixture(self.slot, "electra", 86)
        self.first = self.endpoints(root, bootstrap, finalized)
        self.second = copy.deepcopy(self.first)
        self.first["/eth/v1/beacon/headers/" + str((PERIOD + 1) * PERIOD_SLOTS - 1)] = finalized
        next_period = (PERIOD + 1) * PERIOD_SLOTS
        self.now = GENESIS + (next_period + 599) * 12
        self.assertEqual(self.verify(), CHAIN)
        self.now += 12
        with self.assertRaisesRegex(ValueError, "stale or in the future"):
            self.verify()

    def test_previous_period_block_is_selected_once_and_confirmed_on_both_nodes(self):
        slot = (PERIOD + 1) * PERIOD_SLOTS - 1
        block_root, bootstrap, finalized = fixture(slot, "gloas", 2945)
        self.first = self.endpoints(block_root, bootstrap, finalized)
        self.second = copy.deepcopy(self.first)
        _, _, next_finalized = fixture(slot + 32, "gloas", 2945)
        self.first["/eth/v1/beacon/headers/finalized"] = next_finalized
        self.first["/eth/v1/beacon/headers/" + str(slot)] = finalized
        self.now = GENESIS + (slot + 100) * 12
        self.assertEqual(self.verify(), CHAIN)
        del self.second["/eth/v1/beacon/headers/" + block_root]
        with self.assertRaises(KeyError):
            self.verify()

    def test_checkpoint_freshness_and_candidate_hash(self):
        self.recovery(self.slot, "gloas", 2945)
        self.assertEqual(self.verify(), CHAIN)
        self.proposal["checkpoint"]["executionBlockHash"] = "0x1234"
        with self.assertRaisesRegex(ValueError, "execution hash mismatch"):
            self.verify()
        self.proposal["checkpoint"]["executionBlockHash"] = EXECUTION
        self.now = GENESIS + (self.slot + 601) * 12
        with self.assertRaisesRegex(ValueError, "recovery window"):
            self.verify()

    def test_checkpoint_requires_both_finalized_execution_validated_responses(self):
        root = self.recovery(PERIOD * PERIOD_SLOTS - 1, "electra", 86)
        path = "/eth/v1/beacon/headers/" + root
        for field in ("finalized", "execution_optimistic"):
            with self.subTest(field=field):
                value = self.second[path][field]
                self.second[path][field] = not value
                with self.assertRaisesRegex(ValueError, "finalized and execution-validated"):
                    self.verify()
                self.second[path][field] = value
        self.second["/eth/v1/beacon/light_client/bootstrap/" + root]["data"]["header"]["execution"]["block_hash"] = "0x" + "23" * 32
        with self.assertRaisesRegex(ValueError, "execution hash mismatch"):
            self.verify()

    def test_both_matching_wrong_genesis_roots_are_refused(self):
        for peer in (self.first, self.second):
            peer["/eth/v1/beacon/genesis"]["data"]["genesis_validators_root"] = "0x" + "11" * 32
        with self.assertRaisesRegex(ValueError, "wrong network"):
            self.verify()

    def test_second_provider_must_finalize_the_first_providers_exact_block(self):
        self.second["/eth/v1/beacon/headers/" + self.root]["finalized"] = False
        with self.assertRaisesRegex(ValueError, "finalized"):
            self.verify()

    def test_checkpoint_slot_is_confirmed_by_both_providers(self):
        self.recovery(self.slot, "gloas", 2945)
        self.proposal["checkpoint"]["finalizedSlot"] = self.slot + 1
        with self.assertRaisesRegex(ValueError, "checkpoint slot"):
            self.verify()

    def test_hosts_normalize_and_urls_require_http(self):
        self.assertEqual(provider_host("https://Beacon.example.:8000/beacon"), "beacon.example")
        self.assertEqual(provider_host("https://%62eacon.example"), "beacon.example")
        self.assertEqual(provider_host("https://[2001:db8::1]"),
                         provider_host("https://[2001:0db8:0:0:0:0:0:1]"))
        self.assertEqual(provider_host("https://[::ffff:192.0.2.1]"), provider_host("https://192.0.2.1"))
        with self.assertRaisesRegex(ValueError, "HTTP"):
            provider_host("file:///tmp/beacon")

    def test_isolated_cli_rejects_same_host_before_provider_access(self):
        code = Path(__file__).with_name("verify_beacon_anchor.py").read_text()
        result = subprocess.run([
            sys.executable, "-I", "-c", code,
            "--beacon-url", "https://beacon.invalid",
            "--independent-beacon-url", "https://BEACON.invalid.",
            "--step-prover-bin", "./unused-prover",
        ], input="{}", capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("distinct hosts", result.stderr)
        self.assertNotIn("beacon.invalid", result.stderr)

    def run_cli(self, prover="./prover"):
        argv = ["verify", "--beacon-url", "https://a.invalid",
                "--independent-beacon-url", "https://b.invalid", "--step-prover-bin", prover]
        output, errors = io.StringIO(), io.StringIO()
        with patch.object(sys, "argv", argv), patch.object(sys, "stdin", io.StringIO("{}")), \
                contextlib.redirect_stdout(output), contextlib.redirect_stderr(errors):
            code = anchor_cli.main()
        return code, output.getvalue(), errors.getvalue()

    def test_explicit_relative_prover_is_not_replaced_by_path_lookup(self):
        with tempfile.TemporaryDirectory() as work, contextlib.chdir(work):
            other = Path(work) / "other"
            other.mkdir()
            for path, byte in [(Path(work) / "prover", "01"), (other / "prover", "02")]:
                path.write_text("#!/bin/sh\nprintf '%s\\n' '0x" + byte * 32 + "'\n")
                path.chmod(0o700)
            def use_commitment(expected, peers, commitment, now):
                return commitment(b"committee")[0]
            with patch.dict(os.environ, {"PATH": str(other)}), patch.object(anchor_cli, "verify", use_commitment):
                code, output, errors = self.run_cli()
            self.assertEqual((code, output, errors), (0, "1\n", ""))

    def test_basic_auth_is_a_header_not_part_of_the_request_url(self):
        with patch.object(anchor_cli, "build_opener") as build:
            response = build.return_value.open.return_value.__enter__.return_value
            response.read.return_value = b'{}'
            anchor_cli.remote("https://operator:sample%3Avalue@beacon.invalid/base")("/eth/v1/beacon/genesis")
            request = build.return_value.open.call_args.args[0]
        self.assertEqual(request.full_url, "https://beacon.invalid/base/eth/v1/beacon/genesis")
        self.assertEqual(request.get_header("Authorization"),
                         "Basic " + base64.b64encode(b"operator:sample:value").decode())

    def test_http_errors_are_reported_without_configuration_or_tracebacks(self):
        with tempfile.TemporaryDirectory() as work:
            with patch.object(anchor_cli, "verify", side_effect=InvalidURL("private-configuration")):
                code, output, errors = self.run_cli()
        self.assertEqual(code, 1)
        self.assertEqual(output, "")
        self.assertIn("could not read provider or prover", errors)
        self.assertNotIn("private-configuration", errors)
        self.assertNotIn("Traceback", errors)

    def test_malformed_provider_url_has_a_configuration_free_error(self):
        with self.assertRaisesRegex(ValueError, "^expected a beacon HTTP\\(S\\) base URL$"):
            provider_host("https://operator:sample@beacon.invalid:invalid-port")

    def test_credentials_require_https_before_a_transport_is_created(self):
        with patch.object(anchor_cli, "build_opener") as build:
            with self.assertRaisesRegex(ValueError, "require HTTPS"):
                anchor_cli.remote("http://operator:sample@beacon.invalid")
            build.assert_not_called()

    def test_unescaped_provider_urls_are_refused_before_transport_setup(self):
        for endpoint in ["https://beacon.invalid/bad path", "\nhttps://beacon.invalid",
                         "https://beacon.invalid/\u00e9"]:
            with self.subTest(endpoint=endpoint), patch.object(anchor_cli, "build_opener") as build:
                with self.assertRaisesRegex(ValueError, "percent-encoded"):
                    anchor_cli.remote(endpoint)
                build.assert_not_called()

    def test_transport_configuration_errors_do_not_escape_to_cli_output(self):
        with tempfile.TemporaryDirectory() as work:
            for failure in ("setup", "request"):
                with self.subTest(failure=failure), patch.object(anchor_cli, "build_opener") as build:
                    if failure == "setup":
                        build.side_effect = ValueError("private-proxy-configuration")
                    else:
                        build.return_value.open.side_effect = ValueError("private-proxy-configuration")
                    if failure == "request":
                        def fetch(expected, peers, commitment, now):
                            return peers[0]("/eth/v1/beacon/genesis")
                    else:
                        fetch = None
                    with patch.object(anchor_cli, "verify", fetch):
                        code, output, errors = self.run_cli()
                    self.assertEqual(code, 1)
                    self.assertEqual(output, "")
                    self.assertIn("could not read provider or prover", errors)
                    self.assertNotIn("private-proxy-configuration", errors)
                    self.assertNotIn("Traceback", errors)


    def test_owner_request_reads_private_urls_from_stdin(self):
        proposal = {"period": PERIOD, "commitment": "0x1234"}
        request = {"proposal": proposal, "beaconUrl": "https://operator:primary-value@a.invalid",
                   "independentBeaconUrl": "https://operator:secondary-value@b.invalid"}
        with tempfile.TemporaryDirectory() as work:
            argv = ["verify", "--request-stdin", "--step-prover-bin", "./unused"]
            output, errors = io.StringIO(), io.StringIO()
            with patch.object(sys, "argv", argv), patch.object(sys, "stdin", io.StringIO(json.dumps(request))), \
                    patch.object(anchor_cli, "remote") as remote, patch.object(anchor_cli, "verify", return_value=CHAIN) as verify_call, \
                    contextlib.redirect_stdout(output), contextlib.redirect_stderr(errors):
                result = anchor_cli.main()
            self.assertEqual(result, 0)
            self.assertEqual(verify_call.call_args.args[0], proposal)
            self.assertEqual([call.args[0] for call in remote.call_args_list],
                             [request["beaconUrl"], request["independentBeaconUrl"]])
            self.assertEqual(output.getvalue(), str(CHAIN) + "\n")
            self.assertEqual(errors.getvalue(), "")
            self.assertFalse(any("primary-value" in arg or "secondary-value" in arg for arg in argv))


if __name__ == "__main__":
    unittest.main()
