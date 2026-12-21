#!/usr/bin/env python3
"""Exercise trusted pin refresh across periods and over an actual local TLS connection."""

import copy
import importlib.util
import json
import os
from pathlib import Path
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "tests/e2e/local-net/prover-host/refresh-lc-trust.py"
spec = importlib.util.spec_from_file_location("ci_trust_refresh", SCRIPT)
refresh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(refresh)
GENESIS_ROOT = "0x" + "11" * 32


def endpoints(slot, block_root):
    return {
        "/eth/v1/beacon/genesis": {"data": {"genesis_validators_root": GENESIS_ROOT,
                                                   "genesis_time": str(refresh.GENESIS)}},
        "/eth/v1/config/spec": {"data": {"DEPOSIT_CHAIN_ID": str(refresh.CHAIN)}},
        "/eth/v1/beacon/headers/finalized": {"finalized": True, "execution_optimistic": False,
            "data": {"canonical": True, "root": block_root, "header": {"message": {"slot": str(slot)}}}},
        "/eth/v1/beacon/light_client/bootstrap/" + block_root:
            {"version": "gloas", "data": {"header": {"beacon": {"slot": str(slot)}}}},
    }


class TrustedBeaconTLS:
    """A test-only operator-approved source, with an ephemeral private CA."""
    def __init__(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.cert, self.key = self.root / "cert.pem", self.root / "key.pem"
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                        "-keyout", str(self.key), "-out", str(self.cert), "-subj", "/CN=localhost",
                        "-addext", "subjectAltName=DNS:localhost"], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        now_slot = int(time.time() - refresh.GENESIS) // 12
        slot = now_slot // refresh.PERIOD_SLOTS * refresh.PERIOD_SLOTS
        self.root_word = "0x" + "22" * 32
        self.data = endpoints(slot, self.root_word)
        self.requests = []
        state = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                state.requests.append(self.path)
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps(state.data.get(self.path, {})).encode())

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(self.cert, self.key)
        self.server.socket = context.wrap_socket(self.server.socket, server_side=True)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.url = "https://localhost:" + str(self.server.server_address[1])

    def profile(self):
        return {"chainId": refresh.CHAIN, "genesisValidatorsRoot": GENESIS_ROOT,
                "trustedBeaconUrl": self.url, "independentBeaconUrl": "https://independent.invalid"}

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()
        self.temp.cleanup()


class RefreshTests(unittest.TestCase):
    def test_selected_witness_signature_period_drives_the_actual_refresh_entrypoint(self):
        source = TrustedBeaconTLS()
        try:
            attested = 21 * refresh.PERIOD_SLOTS - 2
            current_slot = 21 * refresh.PERIOD_SLOTS + 32
            current_root, previous_root = "0x" + "44" * 32, "0x" + "33" * 32
            source.data = endpoints(current_slot, current_root)
            previous = endpoints(attested + 1, previous_root)
            source.data["/eth/v1/beacon/headers/" + str(attested + 1)] = previous["/eth/v1/beacon/headers/finalized"]
            source.data["/eth/v1/beacon/light_client/bootstrap/" + previous_root] = previous["/eth/v1/beacon/light_client/bootstrap/" + previous_root]
            profile_path, output = source.root / "profile.json", source.root / "public.json"
            inputs = source.root / "step_public_inputs.bin"
            profile_path.write_text(json.dumps(source.profile()))
            inputs.write_bytes(attested.to_bytes(32, "little"))
            now = refresh.GENESIS + (21 * refresh.PERIOD_SLOTS + 96) * 12
            with patch.dict(os.environ, {"SSL_CERT_FILE": str(source.cert), "NO_PROXY": "localhost,127.0.0.1"}), patch.object(refresh.time, "time", return_value=now):
                for signature, expected_root in [(attested + 1, previous_root), (21 * refresh.PERIOD_SLOTS, current_root)]:
                    inputs.with_name("finality_update.json").write_text(json.dumps({"data": {
                        "attested_header": {"beacon": {"slot": str(attested)}}, "signature_slot": str(signature)}}))
                    self.assertEqual(refresh.main(profile_path, output, inputs), 0)
                    self.assertEqual(json.loads(output.read_text())["anchor"]["committee"]["beaconRoot"], expected_root)
        finally:
            source.close()

    def test_previous_period_bundle_uses_an_independently_finalized_header_during_grace(self):
        config = {"genesisValidatorsRoot": GENESIS_ROOT, "independentBeaconUrl": "https://independent.invalid"}
        proposal_slot = 21 * refresh.PERIOD_SLOTS - 64
        root = "0x" + "33" * 32
        previous = endpoints(proposal_slot, root)
        current = endpoints(21 * refresh.PERIOD_SLOTS + 32, "0x" + "44" * 32)
        current["/eth/v1/beacon/headers/" + str(proposal_slot)] = previous["/eth/v1/beacon/headers/finalized"]
        current["/eth/v1/beacon/light_client/bootstrap/" + root] = previous["/eth/v1/beacon/light_client/bootstrap/" + root]
        now = refresh.GENESIS + (21 * refresh.PERIOD_SLOTS + 96) * 12
        pin = refresh.refresh(config, current.__getitem__, now, proposal_slot)
        self.assertEqual(pin["anchor"]["committee"]["beaconRoot"], root)
        # A candidate's slot selector cannot authorize an unfinalized header.
        current["/eth/v1/beacon/headers/" + str(proposal_slot)]["finalized"] = False
        with self.assertRaises(ValueError):
            refresh.refresh(config, current.__getitem__, now, proposal_slot)
        for selected in (proposal_slot, 22 * refresh.PERIOD_SLOTS):
            with self.assertRaises(ValueError):
                refresh.refresh(config, current.__getitem__,
                                refresh.GENESIS + (21 * refresh.PERIOD_SLOTS + 600) * 12, selected)

    def test_one_approved_source_refreshes_pins_across_two_periods_without_editing_the_profile(self):
        config = refresh.profile({"chainId": refresh.CHAIN, "genesisValidatorsRoot": GENESIS_ROOT,
                                  "trustedBeaconUrl": "https://trusted.invalid",
                                  "independentBeaconUrl": "https://independent.invalid"})
        for period in (20, 21):
            root = "0x" + f"{period:02x}" * 32
            data = endpoints(period * refresh.PERIOD_SLOTS + 64, root)
            pin = refresh.refresh(config, data.__getitem__, refresh.GENESIS + (period * refresh.PERIOD_SLOTS + 96) * 12)
            self.assertEqual(pin["anchor"]["committee"]["beaconRoot"], root)
            self.assertNotIn("trustedBeaconUrl", pin)

    def test_wrong_network_nonfinalized_and_stale_sources_are_refused(self):
        config = {"genesisValidatorsRoot": GENESIS_ROOT, "independentBeaconUrl": "https://independent.invalid"}
        slot = 20 * refresh.PERIOD_SLOTS + 64
        data = endpoints(slot, "0x" + "22" * 32)
        now = refresh.GENESIS + (slot + 32) * 12
        altered = copy.deepcopy(data)
        altered["/eth/v1/config/spec"]["data"]["DEPOSIT_CHAIN_ID"] = "1"
        with self.assertRaises(ValueError):
            refresh.refresh(config, altered.__getitem__, now)
        data["/eth/v1/beacon/headers/finalized"]["execution_optimistic"] = True
        with self.assertRaises(ValueError):
            refresh.refresh(config, data.__getitem__, now)
        data["/eth/v1/beacon/headers/finalized"]["execution_optimistic"] = False
        with self.assertRaises(refresh.AwaitFinality):
            refresh.refresh(config, data.__getitem__, now + refresh.PERIOD_SLOTS * 12)

    def test_cli_uses_tls_and_exports_only_public_pin_fields(self):
        source = TrustedBeaconTLS()
        try:
            config, output = source.root / "profile.json", source.root / "public.json"
            config.write_text(json.dumps(source.profile()))
            env = {**os.environ, "SSL_CERT_FILE": str(source.cert), "NO_PROXY": "localhost,127.0.0.1"}
            result = subprocess.run([sys.executable, str(SCRIPT), str(config), str(output)],
                                    capture_output=True, text=True, env=env, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            pin = json.loads(output.read_text())
            self.assertEqual(set(pin), {"anchor", "independentBeaconUrl"})
            self.assertEqual(pin["anchor"]["committee"]["beaconRoot"], source.root_word)
            self.assertEqual(output.stat().st_mode & 0o777, 0o600)
            self.assertEqual(len(source.requests), 4)
        finally:
            source.close()

    def test_profiles_with_private_fields_or_credentialed_urls_never_reach_a_candidate(self):
        source = TrustedBeaconTLS()
        try:
            for change in [{"independentBeaconUrl": "https://operator:private-value@beacon.invalid"},
                           {"independentBeaconUrl": "https://operator%3Aprivate-value%40beacon.invalid"},
                           {"independentBeaconUrl": "https://beacon.invalid/private-value"},
                           {"secret": "private-value"}]:
                with self.subTest(change=change):
                    config, output = source.root / "profile.json", source.root / "public.json"
                    config.write_text(json.dumps({**source.profile(), **change}))
                    result = subprocess.run([sys.executable, str(SCRIPT), str(config), str(output)],
                                            capture_output=True, text=True, check=False)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(output.exists())
                    self.assertNotIn("private-value", result.stdout + result.stderr)
                    self.assertEqual(source.requests, [])
        finally:
            source.close()

    def test_untrusted_tls_certificate_cannot_create_a_pin(self):
        source = TrustedBeaconTLS()
        try:
            config, output = source.root / "profile.json", source.root / "public.json"
            config.write_text(json.dumps(source.profile()))
            env = {**os.environ, "NO_PROXY": "localhost,127.0.0.1"}
            env.pop("SSL_CERT_FILE", None)
            env.pop("SSL_CERT_DIR", None)
            result = subprocess.run([sys.executable, str(SCRIPT), str(config), str(output)],
                                    capture_output=True, text=True, env=env, check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(output.exists())
            self.assertEqual(source.requests, [])
        finally:
            source.close()


if __name__ == "__main__":
    unittest.main()
