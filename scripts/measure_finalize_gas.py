#!/usr/bin/env python3
"""Measure the gas `eccBridge.finalizeDeposit` spends up to `tvm.accept()`.

Runs the bridge of `scripts/test_an_bridge_limits.py` on tvm-debugger with the accept point reached
(`testStopAtAccept`), for a set of receipt shapes, and prints one line per shape in the form of the
`MEASURED` table of `crates/deposit-receipt/src/tests.rs`:

    (proof nodes, bytes of header and proof nodes, logIndex, gas),

preceded by a comment naming the shape. Paste the lines into the table when the bridge's receipt
check changes, and refit `DepositWitness::estimated_gas` to them. It then prints what a bridge with
many accepted block hashes adds to one shape (not a table row).

The stand compiles `contracts/an/exchange/eccBridge.sol` with sold 0.80.1 and adds test hooks (state
fields, extra functions, a `require` at the accept point); it does not run the committed `.tvc` byte
for byte. The hooks can only add gas, so the figures are not low for the committed contract.

The cost of a log steps with the alignment of its cells, not smoothly with its size, so the table
carries logs of 123 to 139 bytes (the band where a linear estimate is tightest) beside the transfers.

Set SOLD_0_80_1, SOLD_0_81 and TVM_DEBUGGER as for test_an_bridge_limits.py
(scripts/fetch_an_toolchain.sh fetches them).

    python3 scripts/measure_finalize_gas.py
"""
import unittest

import test_an_bridge_limits as limits
import vectors

SMALL_BLOCK = 40
LARGE_BLOCK = 3000
DEEP_TRANSACTION = LARGE_BLOCK - 1
# A transfer is an ERC-20 Transfer log of 157 bytes.
TRANSFER_COUNTS = (20, 60, 100, 150, 250)
DEEP_TRANSFER_COUNTS = (0, 60, 100, 150, 250)
DATA_LOG_COUNTS = (10, 25, 40)
# One topic and `size - 59` bytes of data make a log of `size` bytes once encoded.
TIGHT_LOG_SIZES = (123, 127, 131, 135, 139)
# The estimate is near 495,000 gas at these counts: 20 + 32 + data bytes, plus encoding.
BOUNDARY_GAS = 495_000
SMALL_BASE_GAS = 99_375
DEEP_BASE_GAS = 156_530
GAS_PER_LOG = 1_875
GAS_PER_BYTE = 5
ACCEPTED_BLOCKS = 1000

EMITTER = b"\x66" * 20
TOPIC = b"\x55" * 32


def deposit_log(deposit_id):
    return vectors.deposit_log(42, deposit_id, 1, 43, limits.USDC_TOKEN)


def data_log(size):
    """A log of another contract with one topic and `size` bytes of data."""
    return (EMITTER, [TOPIC], bytes(size))


def encoded_len(log):
    return len(vectors.rlp(list(log)))


def count_near_boundary(log, base_gas):
    return (BOUNDARY_GAS - base_gas) // (GAS_PER_LOG + GAS_PER_BYTE * encoded_len(log))


def shapes():
    """(description, logs before the deposit, transactions in the block, index of the deposit's
    transaction). A transaction index above 127 is a two-byte trie key: the proof gets deeper."""
    for txs in (SMALL_BLOCK, LARGE_BLOCK):
        yield "deposit alone", [], txs, 17
        for n in TRANSFER_COUNTS:
            yield f"{n} transfers", [limits.TRANSFER_LOG] * n, txs, 17
    big = data_log(30_000)
    yield f"one log of {encoded_len(big)} B", [big], SMALL_BLOCK, 17
    for n in DATA_LOG_COUNTS:
        log = data_log(1000)
        yield f"{n} logs of {encoded_len(log)} B", [log] * n, SMALL_BLOCK, 17
    for n in DEEP_TRANSFER_COUNTS:
        what = f"{n} transfers" if n else "deposit alone"
        yield what, [limits.TRANSFER_LOG] * n, LARGE_BLOCK, DEEP_TRANSACTION
    for size in TIGHT_LOG_SIZES:
        log = data_log(size - 59)
        assert encoded_len(log) == size
        n = count_near_boundary(log, SMALL_BASE_GAS)
        yield f"{n} logs of {size} B", [log] * n, SMALL_BLOCK, 17
    for size in TIGHT_LOG_SIZES:
        log = data_log(size - 59)
        n = count_near_boundary(log, DEEP_BASE_GAS)
        yield f"{n} logs of {size} B", [log] * n, LARGE_BLOCK, DEEP_TRANSACTION
    for what, log, n in (("no topic, no data", (EMITTER, [], b""), 200),
                         ("one topic, no data", (EMITTER, [TOPIC], b""), 150),
                         ("four topics, no data", (EMITTER, [TOPIC] * 4, b""), 150)):
        yield f"{n} logs of {encoded_len(log)} B ({what})", [log] * n, SMALL_BLOCK, 17


class Measure(limits.BridgeLimits):
    def measure(self, deposit_id, before, txs, tx_index):
        """(proof nodes, header and proof bytes, gas up to accept) of the deposit behind `before`."""
        v = vectors.synthetic(vectors.receipt(before + [deposit_log(deposit_id)]), txs=txs, tx_index=tx_index)
        self.anchor(v)
        result = self.submit(v, log_index=len(before), expect=limits.ACCEPT_REACHED)
        nodes = v["receiptProof"]
        size = len(bytes.fromhex(v["header"])) + sum(len(bytes.fromhex(p)) for p in nodes)
        return len(nodes), size, result["gas_used"]

    def test_measure(self):
        self.call("testStopAtAccept")
        print()
        print("# (proof nodes, header and proof bytes, logIndex, gas up to accept)")
        for deposit_id, (what, before, txs, tx_index) in enumerate(shapes(), 1):
            nodes, size, gas = self.measure(deposit_id, before, txs, tx_index)
            print(f"    ({nodes}, {size}, {len(before)}, {gas}), // {what}, block {txs}, transaction {tx_index}")

    def test_many_accepted_blocks(self):
        """The same shape on a bridge with few accepted block hashes and with many."""
        self.call("testStopAtAccept")
        before = [limits.TRANSFER_LOG] * 150
        few = self.measure(500_001, before, SMALL_BLOCK, 17)[2]
        for i in range(ACCEPTED_BLOCKS):
            self.call("testAnchor", {"chainId": "1", "blockHash": str(2**200 + i * 7919)})
        many = self.measure(500_002, before, SMALL_BLOCK, 17)[2]
        print(f"\n# 150 transfers: {few} gas with a few accepted blocks, {many} with {ACCEPTED_BLOCKS} more "
              f"({many - few:+d})")


# The bridge tests of the base class are test_an_bridge_limits.py's own.
for _name in unittest.TestLoader().getTestCaseNames(limits.BridgeLimits):
    setattr(Measure, _name, None)

if __name__ == "__main__":
    unittest.main()
