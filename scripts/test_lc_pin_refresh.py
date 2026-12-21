#!/usr/bin/env python3
"""Exercise automatic CI pins against offline beacon API fixtures."""

import copy
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "crates/eth-light-client-relayer/src/bin"))
from test_verify_beacon_anchor import CHAIN, GENESIS, GENESIS_ROOT, PERIOD, PERIOD_SLOTS, fixture

spec = importlib.util.spec_from_file_location("refresh_lc_trust",
    ROOT / "tests/e2e/local-net/prover-host/refresh-lc-trust.py")
refresher = importlib.util.module_from_spec(spec)
spec.loader.exec_module(refresher)

PROFILE = {"chainId": CHAIN, "genesisValidatorsRoot": GENESIS_ROOT,
           "trustedBeaconUrl": "https://authority.invalid", "independentBeaconUrl": "https://peer.invalid"}


def replies(period):
    slot = period * PERIOD_SLOTS + 90
    block_root, bootstrap, finalized = fixture(slot, "gloas", 2945)
    return block_root, {
        "/eth/v1/beacon/genesis": {"data": {"genesis_validators_root": GENESIS_ROOT,
                                          "genesis_time": str(GENESIS)}},
        "/eth/v1/config/spec": {"data": {"DEPOSIT_CHAIN_ID": str(CHAIN)}},
        "/eth/v1/beacon/headers/finalized": finalized,
        "/eth/v1/beacon/headers/" + block_root: finalized,
        "/eth/v1/beacon/light_client/bootstrap/" + block_root: bootstrap,
    }


class RefreshTests(unittest.TestCase):
    def run_refresh(self, authority, peer=None, period=PERIOD, profile=None):
        peers = {PROFILE["trustedBeaconUrl"]: authority,
                 PROFILE["independentBeaconUrl"]: peer if peer is not None else copy.deepcopy(authority)}
        def transport(endpoint):
            return peers[endpoint].__getitem__
        return refresher.refresh(PROFILE if profile is None else profile,
            GENESIS + (period * PERIOD_SLOTS + 200) * 12, transport)

    def test_one_operator_profile_refreshes_across_periods_without_a_bundle(self):
        pins = []
        for period in (PERIOD, PERIOD + 1):
            block_root, endpoints = replies(period)
            pin, got = self.run_refresh(endpoints, period=period)
            self.assertEqual(got, period)
            self.assertEqual(pin, {"anchor": {"chainId": CHAIN, "genesisValidatorsRoot": GENESIS_ROOT,
                "committee": {"beaconRoot": block_root, "fork": "gloas"}},
                "independentBeaconUrl": PROFILE["independentBeaconUrl"]})
            pins.append(pin)
        self.assertNotEqual(pins[0]["anchor"]["committee"], pins[1]["anchor"]["committee"])

    def test_wrong_network_nonfinalized_and_invalid_branch_are_rejected(self):
        block_root, endpoints = replies(PERIOD)
        for problem in ("network", "genesis", "finality", "optimistic", "branch", "unavailable"):
            with self.subTest(problem=problem):
                peer = copy.deepcopy(endpoints)
                if problem == "network":
                    peer["/eth/v1/config/spec"]["data"]["DEPOSIT_CHAIN_ID"] = "1"
                elif problem == "genesis":
                    peer["/eth/v1/beacon/genesis"]["data"]["genesis_validators_root"] = "0x" + "22" * 32
                elif problem == "finality":
                    peer["/eth/v1/beacon/headers/" + block_root]["finalized"] = False
                elif problem == "optimistic":
                    peer["/eth/v1/beacon/headers/" + block_root]["execution_optimistic"] = True
                elif problem == "branch":
                    peer["/eth/v1/beacon/light_client/bootstrap/" + block_root]["data"]["current_sync_committee_branch"][0] = "0x" + "aa" * 32
                else:
                    del peer["/eth/v1/beacon/light_client/bootstrap/" + block_root]
                with self.assertRaises((ValueError, KeyError)):
                    self.run_refresh(endpoints, peer)

    def test_previous_period_or_future_finalized_root_is_rejected(self):
        for period in (PERIOD - 1, PERIOD + 1):
            with self.subTest(period=period):
                _, endpoints = replies(period)
                with self.assertRaises(ValueError):
                    self.run_refresh(endpoints)

    def test_source_authority_must_be_explicit_and_independent(self):
        _, endpoints = replies(PERIOD)
        profiles = [{key: value for key, value in PROFILE.items() if key != "trustedBeaconUrl"}]
        for value in ("http://authority.invalid", "https://operator:secret@authority.invalid",
                      "https://authority.invalid/path", PROFILE["independentBeaconUrl"],
                      "https://PEER.invalid."):
            profiles.append({**PROFILE, "trustedBeaconUrl": value})
        for profile in profiles:
            with self.subTest(profile=profile), self.assertRaises(ValueError):
                self.run_refresh(endpoints, profile=profile)

    def test_cli_publishes_only_a_successful_atomic_public_snapshot(self):
        _, endpoints = replies(PERIOD)
        pin, period = self.run_refresh(endpoints)
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            profile, snapshot = work / "operator.json", work / "pin.json"
            profile.write_text(json.dumps(PROFILE))
            snapshot.write_text("previous snapshot")
            with patch.object(refresher, "refresh", return_value=(pin, period)):
                refresher.main([str(profile), str(snapshot)])
            self.assertEqual(json.loads(snapshot.read_text()), pin)
            self.assertEqual(snapshot.stat().st_mode & 0o777, 0o600)
            with patch.object(refresher, "refresh", side_effect=OSError("private provider detail")):
                with self.assertRaises(SystemExit) as failure:
                    refresher.main([str(profile), str(snapshot)])
            self.assertNotIn("private provider detail", str(failure.exception))
            self.assertEqual(json.loads(snapshot.read_text()), pin)
            self.assertEqual(sorted(p.name for p in work.iterdir()), ["operator.json", "pin.json"])


if __name__ == "__main__":
    unittest.main()
