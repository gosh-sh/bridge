#!/usr/bin/env python3
"""Read-only ABI permission regressions; no node or signing is used."""
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import check_lc_relayer_abis as check


class SenderGetterTests(unittest.TestCase):
    def test_compiled_version_getter_is_allowed(self):
        self.assertEqual(check.check_sender_function("eccBridge", "getVersion"), [])

    def test_only_external_read_only_getters_without_signer_checks_are_allowed(self):
        cases = [
            ("external view returns (string)", 'return "fixture";', True),
            ("external pure returns (string)", 'return "fixture";', True),
            ("external returns (string)", 'return "fixture";', False),
            ("public pure returns (string)", 'return "fixture";', False),
            ("external pure onlyOwnerPubkey returns (string)", 'return "fixture";', False),
            ("external view returns (string)", 'require(msg.pubkey() == 1); return "fixture";', False),
        ]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with patch.object(check, "EXCHANGE", root):
                for modifiers, body, allowed in cases:
                    with self.subTest(modifiers=modifiers, body=body):
                        (root / "eccBridge.sol").write_text(
                            'contract Fixture {\n    function getVersion() ' + modifiers
                            + ' {\n        ' + body + '\n    }\n}\n'
                        )
                        self.assertEqual(not check.check_sender_function("eccBridge", "getVersion"), allowed)


if __name__ == "__main__":
    unittest.main()
