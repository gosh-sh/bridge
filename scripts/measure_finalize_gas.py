#!/usr/bin/env python3
"""Measure the gas `eccBridge.finalizeDeposit` spends up to `tvm.accept()`.

Runs the bridge of `scripts/test_an_bridge_limits.py` on tvm-debugger with the accept point reached
(`testStopAtAccept`), for a set of receipt shapes, and prints one line per shape in the form of the
`MEASURED` table of `crates/deposit-receipt/src/tests.rs`:

    (proof nodes, bytes of header and proof nodes, logIndex, gas),

preceded by a comment naming the shape. Paste the lines into the table when the bridge's receipt
check changes, and refit `DepositWitness::estimated_gas` to them.

Set SOLD_0_80_1, SOLD_0_81 and TVM_DEBUGGER as for test_an_bridge_limits.py
(scripts/fetch_an_toolchain.sh fetches them).

    python3 scripts/measure_finalize_gas.py
"""
import sys
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO / "scripts"))
sys.path.insert(0, str(REPO / "scripts/l2-block-proof-bench"))
sys.path.insert(0, str(REPO / "scripts/deposit-receipt"))
import test_an_bridge_limits as limits  # noqa: E402
import vectors  # noqa: E402

SMALL_BLOCK = 40
LARGE_BLOCK = 3000
# A transfer is an ERC-20 Transfer log of 157 bytes.
TRANSFER_COUNTS = (20, 60, 100, 150, 250)
KIB_LOG_COUNTS = (10, 25, 40)
DEEP_TRANSFER_COUNTS = (0, 60, 100)


def deposit_log(deposit_id):
    return vectors.deposit_log(42, deposit_id, 1, 43, limits.USDC_TOKEN)


def big_log(size):
    """A log of another contract with `size` bytes of data."""
    return (b"\x66" * 20, [b"\x55" * 32], bytes(size))


def shapes():
    """(description, logs before the deposit, transactions in the block, index of the deposit's
    transaction). A transaction index above 127 is a two-byte trie key: the proof gets deeper."""
    for txs in (SMALL_BLOCK, LARGE_BLOCK):
        yield "deposit alone", [], txs, 17
        for n in TRANSFER_COUNTS:
            yield f"{n} transfers", [limits.TRANSFER_LOG] * n, txs, 17
    yield "one 30 KiB log", [big_log(30_000)], SMALL_BLOCK, 17
    for n in KIB_LOG_COUNTS:
        yield f"{n} logs of 1 KiB", [big_log(1000)] * n, SMALL_BLOCK, 17
    for n in DEEP_TRANSFER_COUNTS:
        what = f"{n} transfers" if n else "deposit alone"
        yield what, [limits.TRANSFER_LOG] * n, LARGE_BLOCK, LARGE_BLOCK - 1


class Measure(limits.BridgeLimits):
    def test_measure(self):
        self.call("testStopAtAccept")
        print()
        print("# (proof nodes, header and proof bytes, logIndex, gas up to accept)")
        for deposit_id, (what, before, txs, tx_index) in enumerate(shapes(), 1):
            v = vectors.synthetic(vectors.receipt(before + [deposit_log(deposit_id)]), txs=txs, tx_index=tx_index)
            self.anchor(v)
            result = self.submit(v, log_index=len(before), expect=limits.ACCEPT_REACHED)
            nodes = v["receiptProof"]
            size = len(bytes.fromhex(v["header"])) + sum(len(bytes.fromhex(p)) for p in nodes)
            print(f"    ({len(nodes)}, {size}, {len(before)}, {result['gas_used']}),"
                  f" // {what}, block {txs}, transaction {tx_index}")


# The bridge tests of the base class are test_an_bridge_limits.py's own.
for _name in unittest.TestLoader().getTestCaseNames(limits.BridgeLimits):
    setattr(Measure, _name, None)

if __name__ == "__main__":
    unittest.main()
