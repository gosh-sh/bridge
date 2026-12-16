"""Offline checks for the operator's AN key audit."""

from contextlib import redirect_stdout
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("keys", Path(__file__).with_name("check-an-keys.py"))
keys = importlib.util.module_from_spec(spec)
spec.loader.exec_module(keys)

DAPP = "a" * 64
BRIDGE = DAPP + "::" + "b" * 64
CLIENT = DAPP + "::" + "c" * 64
PARENT = DAPP + "::" + "d" * 64


class KeyAudit(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.write_key("keys", 5)

    def write_key(self, directory, public):
        path = self.root / directory / "sender.keys.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({"public": f"{public:064x}"}))

    def getter(self, url, abi, address, method, **params):
        self.assertEqual(url, "node")
        if method == "getConfig":
            self.assertEqual(abi, keys.CLIENT_ABI)
            return {"ownerPubkey": {CLIENT: "2", PARENT: "0x03"}[address]}
        self.assertEqual((abi, address), (keys.BRIDGE_ABI, BRIDGE))
        if method == "getOwnerPubkey":
            return {"value0": "1"}
        if method == "getL2Verifier":
            if params["l2ChainId"] == "421614":
                return {"parentChainId": "99", "verifier": "0:" + "e" * 64}
            return {"parentChainId": "0", "verifier": ""}
        self.assertEqual(method, "getLightClient")
        return {"value0": {"1": "", "11155111": "0:" + "0" * 64,
                           "560048": "0:" + "c" * 64, "99": "0:" + "d" * 64}[params["l1ChainId"]]}

    def audit(self):
        with patch.object(keys, "getter", self.getter), redirect_stdout(io.StringIO()), \
                patch("sys.argv", ["check-an-keys", str(self.root), "node", BRIDGE, CLIENT]):
            return keys.main()

    def test_absent_cli_directory_and_non_owner_are_allowed(self):
        self.assertEqual(self.audit(), 0)

    def test_bridge_and_all_light_client_owners_are_rejected_in_both_directories(self):
        for directory in ("keys", "cli/keys"):
            for public in (1, 2, 3):
                with self.subTest(directory=directory, public=public):
                    self.write_key(directory, public)
                    self.assertEqual(self.audit(), 1)
            self.write_key(directory, 5)

    def test_unreadable_cli_directory_fails_even_as_root(self):
        self.write_key("cli/keys", 3)
        scan = Path.iterdir

        def deny_cli(directory):
            if directory == self.root / "cli/keys":
                raise PermissionError("cli/keys")
            return scan(directory)

        with patch.object(Path, "iterdir", deny_cli), self.assertRaisesRegex(SystemExit, "cli/keys"):
            self.audit()

    def test_zero_owner_stops_audit(self):
        with self.assertRaisesRegex(SystemExit, "zero"):
            keys.owner("0", "bridge")

    def test_missing_service_keys_fail_even_with_cli_keys(self):
        self.write_key("cli/keys", 5)
        (self.root / "keys").rename(self.root / "other")
        with self.assertRaises(SystemExit):
            self.audit()


if __name__ == "__main__":
    unittest.main()
