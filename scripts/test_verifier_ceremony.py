#!/usr/bin/env python3
"""Exercise the verifier source gate offline, using a stub for compilation."""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
GATE = ROOT / "scripts/check_verifier_sources.sh"
VERIFIERS = ROOT / "contracts/ethereum/verifiers"
WITHDRAWAL = "BridgeWithdrawalAggregatorVerifier"
NUMBER = r"0x[0-9a-f]+"


class VerifierCeremonyTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.solc = self.root / "solc"
        self.solc.write_text("#!/bin/sh\ncase $1 in\n--version) echo 'Version: 0.8.19';;\n"
                             "--bin) cat >/dev/null; echo ab;;\n*) exit 2;;\nesac\n")
        self.solc.chmod(0o700)
        for source in VERIFIERS.glob("*AggregatorVerifier.sol"):
            (self.root / source.name).write_bytes(source.read_bytes())
            (self.root / source.with_suffix(".bin").name).write_bytes(b"\xab")
        self.source = self.root / f"{WITHDRAWAL}.sol"
        self.original = self.source.read_text()

    def check(self):
        return subprocess.run(
            ["sh", GATE, self.root], env={**os.environ, "SOLC": str(self.solc)},
            cwd=ROOT, text=True, capture_output=True, check=False,
        )

    def reject(self, source):
        self.source.write_text(source)
        result = self.check()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(WITHDRAWAL, result.stdout + result.stderr)

    def test_current_four_verifiers_pass(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.count("compiles to"), 4)

    def test_each_g1_coordinate_is_checked_at_ecmul(self):
        for coordinate in (1, 2):
            with self.subTest(coordinate=coordinate):
                literal = f"0x{coordinate:064x}"
                changed, count = re.subn(rf"(mstore\({NUMBER}, ){literal}\)", r"\g<1>0x0)", self.original)
                self.assertEqual(count, 1)
                self.reject(changed)

    def test_each_pairing_coordinate_is_checked_at_its_input_offset(self):
        pairing = re.search(rf"staticcall\(gas\(\), 0x8, ({NUMBER}), 0x180,", self.original)
        self.assertIsNotNone(pairing)
        base = int(pairing[1], 16)
        for word in (2, 3, 4, 5, 8, 9, 10, 11):
            with self.subTest(word=word):
                slot = hex(base + 32 * word)
                changed, count = re.subn(rf"(mstore\({slot}, ){NUMBER}\)", r"\g<1>0x0)", self.original)
                self.assertEqual(count, 1)
                self.reject(changed)

    def test_missing_point_comment_and_unsupported_call_fail(self):
        line = next(line for line in self.original.splitlines() if "0x198e9393" in line)
        self.reject(self.original.replace(line, "// " + line, 1))
        self.reject(self.original.replace("0x180, 0x8560, 0x20), 1)", "0xc0, 0x8560, 0x20), 1)", 1))

    def test_pairing_input_overwrite_and_detached_g1_result_fail(self):
        pairing = "success := and(eq(staticcall(gas(), 0x8,"
        self.reject(self.original.replace(pairing, "mstore(0x85a0, 0)\n" + pairing, 1))
        self.reject(self.original.replace("mstore(0x64c0, mload(0x6460))", "mstore(0x64c0, 0)", 1))

    def test_required_pair_cannot_be_removed(self):
        self.source.unlink()
        self.source.with_suffix(".bin").unlink()
        result = self.check()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(WITHDRAWAL, result.stdout + result.stderr)

    def test_bytecode_drift_still_fails(self):
        self.source.with_suffix(".bin").write_bytes(b"\x00")
        result = self.check()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("does not compile to", result.stdout + result.stderr)

    def test_failed_compiler_cannot_pass_even_when_stdout_matches(self):
        self.solc.write_text("#!/bin/sh\ncase $1 in\n--version) echo 'Version: 0.8.19';;\n"
                             "--bin) cat >/dev/null; echo ab; exit 1;;\n*) exit 2;;\nesac\n")
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("compilation failed", result.stdout + result.stderr)

    def test_empty_committed_bytecode_is_refused(self):
        self.source.with_suffix(".bin").write_bytes(b"")
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("empty bytecode", result.stdout + result.stderr)

    def test_successful_compiler_with_no_bytecode_is_refused(self):
        self.solc.write_text("#!/bin/sh\ncase $1 in\n--version) echo 'Version: 0.8.19';;\n"
                             "--bin) cat >/dev/null;;\n*) exit 2;;\nesac\n")
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no valid bytecode", result.stdout + result.stderr)

    def test_failed_version_probe_is_refused(self):
        self.solc.write_text("#!/bin/sh\necho 'Version: 0.8.19'\nexit 1\n")
        self.assertNotEqual(self.check().returncode, 0)


if __name__ == "__main__":
    unittest.main()
