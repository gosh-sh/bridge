#!/usr/bin/env python3
"""Offline synthetic release records; no network, signing or node processes."""
import copy
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import production_an_evidence as gate

REPO = Path(__file__).resolve().parents[1]


def fixture(sha):
    address = "0:" + "35" * 32
    dapp = "0" * 64
    receipt = "snapshot"
    return {
        "network": {"zerostate_id": "1" * 64, "global_id": 42},
        "cut": [{"thread": "main", "block_id": "2" * 64, "height": 4, "seqno": 3}],
        "accounts": [{"address": address, "dapp_id": dapp, "code_hash": "3" * 64,
                      "owner_public_key": "4" * 64, "kind": "accumulator",
                      "provenance_receipt": receipt}],
        "inventory": {"special_accounts": [{"address": address, "dapp_id": dapp}],
                      "premine_accounts": [], "upgradeable_accounts": [],
                      "roles": [{"role": "synthetic-owner", "public_identifier": "4" * 64,
                                 "custody_receipt": receipt}],
                      "legacy_tip3": None, "coverage_receipt": receipt},
        "supply": {"total_ecc3": 0, "accumulator_ecc3": 0,
                   "exchange_cumulative_minted": 123,
                   "inherited_supply_approval": None, "receipt": receipt},
        "protocol": {"version": "synthetic-protocol", "blockchain_config_hash": "5" * 64,
                     "block_gas_limit": 100000000, "tracked_ext_out_account_routings": [],
                     "receipt": receipt},
        "block_keepers": [{"public_key": "6" * 64, "version": "v0.19.7",
                           "binary_sha256": "7" * 64, "build_recipe": "docker/all-bin.dockerfile",
                           "features": [], "config_sha256": "8" * 64, "receipt": receipt}],
        "receipts": {receipt: sha},
    }


class EvidenceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        data = b"synthetic reviewed source, not a production attestation\n"
        (self.root / "snapshot.txt").write_bytes(data)
        state = fixture(hashlib.sha256(data).hexdigest())
        self.approval = {"schema_version": 1, "approval_id": "synthetic-owner-decision",
                         "known_public_identifiers": ["f" * 64], "state": state}
        self.evidence = {"schema_version": 1, "review_id": "synthetic-independent-review",
                         "state": copy.deepcopy(state), "files": {"snapshot": "snapshot.txt"}}

    def write(self):
        pins = []
        for name, value in (("approval", self.approval), ("evidence", self.evidence)):
            data = json.dumps(value).encode()
            path = self.root / (name + ".json")
            path.write_bytes(data)
            pins.extend((str(path), hashlib.sha256(data).hexdigest()))
        return pins

    def validate(self):
        return gate.validate(*self.write())

    def test_matching_reviewed_records_and_receipts(self):
        self.assertEqual(self.validate(), ("synthetic-owner-decision", "synthetic-independent-review"))

    def test_changed_approval_or_review_requires_new_independent_pin(self):
        args = self.write()
        for position in (0, 2):
            path = Path(args[position]); old = path.read_bytes(); path.write_bytes(old + b" ")
            with self.assertRaisesRegex(gate.InvalidEvidence, "digest differs"):
                gate.validate(*args)
            path.write_bytes(old)

    def test_different_network_cut_supply_or_inventory_fails(self):
        mutations = [lambda s: s["network"].update(global_id=43),
                     lambda s: s["cut"][0].update(seqno=5),
                     lambda s: s["accounts"][0].update(dapp_id="9" * 64),
                     lambda s: s["accounts"][0].update(code_hash="9" * 64),
                     lambda s: s["block_keepers"][0].update(binary_sha256="9" * 64),
                     lambda s: s["supply"].update(exchange_cumulative_minted=0)]
        original = copy.deepcopy(self.evidence)
        for mutate, diagnostic in zip(mutations, ("differs", "differs", "missing from snapshot",
                                                     "differs", "differs", "differs")):
            with self.subTest(mutate=mutate):
                self.evidence = copy.deepcopy(original); mutate(self.evidence["state"])
                with self.assertRaisesRegex(gate.InvalidEvidence, diagnostic):
                    self.validate()

    def test_required_inventory_cut_and_bk_coverage(self):
        original = copy.deepcopy(self.evidence)
        for field in ("cut", "accounts", "block_keepers", "receipts"):
            with self.subTest(field=field):
                self.evidence = copy.deepcopy(original); self.evidence["state"][field] = []
                with self.assertRaises(gate.InvalidEvidence): self.validate()
        self.evidence = copy.deepcopy(original)
        self.evidence["state"]["inventory"]["special_accounts"][0]["dapp_id"] = "1" * 64
        with self.assertRaisesRegex(gate.InvalidEvidence, "missing from snapshot"): self.validate()

    def test_published_keys_zero_owner_giver_old_bk_and_extra_features_fail_even_if_approved(self):
        mutations = [lambda s: s["accounts"][0].update(owner_public_key="f" * 64),
                     lambda s: s["inventory"]["roles"][0].update(public_identifier="0x" + "f" * 64),
                     lambda s: s["accounts"][0].update(owner_public_key="0" * 64),
                     lambda s: s["accounts"][0].update(kind="giver"),
                     lambda s: s["block_keepers"][0].update(version="v0.19.5"),
                     lambda s: s["block_keepers"][0].update(features=["allow-dappid-thread-split"])]
        original = copy.deepcopy(self.approval["state"])
        for mutate in mutations:
            with self.subTest(mutate=mutate):
                state = copy.deepcopy(original); mutate(state)
                self.approval["state"] = state; self.evidence["state"] = copy.deepcopy(state)
                with self.assertRaises(gate.InvalidEvidence): self.validate()

    def test_published_bk_key_is_refused_even_when_state_matches_approval(self):
        for state in (self.approval["state"], self.evidence["state"]):
            state["block_keepers"][0]["public_key"] = "f" * 64
        with self.assertRaisesRegex(gate.InvalidEvidence, "published fixture BK key"):
            self.validate()

    def test_legacy_tip3_zero_addresses_in_short_and_full_forms_are_refused(self):
        valid = {"wallet_address": "0:" + "a" * 64, "root_address": "0:" + "b" * 64,
                 "subscriber": "0:" + "c" * 64, "mint_disabled": True,
                 "circulating": 0, "receipt": "snapshot"}
        for field in ("wallet_address", "root_address", "subscriber"):
            for zero in ("0:0", "0:" + "0" * 64):
                with self.subTest(field=field, zero=zero):
                    for state in (self.approval["state"], self.evidence["state"]):
                        state["inventory"]["legacy_tip3"] = dict(valid, **{field: zero})
                    with self.assertRaisesRegex(gate.InvalidEvidence, "invalid or zero legacy TIP-3 address"):
                        self.validate()
        for state in (self.approval["state"], self.evidence["state"]):
            state["inventory"]["legacy_tip3"] = valid.copy()
        self.validate()

    def test_supply_is_not_exchange_cumulative_mint_and_requires_inherited_approval(self):
        self.validate()  # zero network supply can coexist with a nonzero historical mint counter
        for state in (self.approval["state"], self.evidence["state"]): state["supply"]["total_ecc3"] = 1
        with self.assertRaisesRegex(gate.InvalidEvidence, "missing source receipt"): self.validate()
        for state in (self.approval["state"], self.evidence["state"]):
            state["supply"]["inherited_supply_approval"] = "snapshot"
        self.validate()

    def test_missing_or_changed_receipt_fails(self):
        args = self.write(); path = self.root / "snapshot.txt"
        path.write_text("changed")
        with self.assertRaisesRegex(gate.InvalidEvidence, "missing or changed"): gate.validate(*args)
        path.unlink()
        with self.assertRaisesRegex(gate.InvalidEvidence, "missing or changed"): gate.validate(*args)

    def test_duplicate_keys_and_invalid_numbers_rejected(self):
        path = self.root / "duplicate.json"; data = b'{"schema_version":1,"schema_version":2}'
        path.write_bytes(data)
        with self.assertRaisesRegex(gate.InvalidEvidence, "duplicate key"):
            gate.load_pinned(path, hashlib.sha256(data).hexdigest())
        for state in (self.approval["state"], self.evidence["state"]): state["cut"][0]["height"] = True
        with self.assertRaises(gate.InvalidEvidence): self.validate()

    def test_shell_entry_rejects_missing_or_wrong_pins_before_downstream_work(self):
        env = dict(os.environ)
        for key in list(env):
            if key.startswith("AN_RELEASE_"): del env[key]
        shell = ["bash", str(REPO / "scripts/production_preflight.sh")]
        result = subprocess.run(shell, env=env, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("AN_RELEASE_APPROVAL", result.stderr)
        a, ap, e, ep = self.write()
        env.update(AN_RELEASE_APPROVAL=a, AN_RELEASE_APPROVAL_SHA256=ap,
                   AN_RELEASE_EVIDENCE=e, AN_RELEASE_EVIDENCE_SHA256=ep)
        result = subprocess.run(shell + ["--an-evidence-only"], env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("offline records only", result.stdout)
        env["AN_RELEASE_EVIDENCE_SHA256"] = "0" * 64
        result = subprocess.run(shell, env=env, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("EIP-170", result.stdout)


if __name__ == "__main__":
    unittest.main()
