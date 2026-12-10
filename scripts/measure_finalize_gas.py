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
import random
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
# Targets for picking how many logs to put before the deposit so that a shape lands just under the
# 500,000-gas credit: a rough cost of the empty deposit receipt (3 nodes, 7 nodes), and of a log and a
# byte. They only choose the counts and need not track the formula `estimated_gas` is fitted to.
TARGET_GAS = 495_000
TARGET_BASE_GAS_SMALL = 99_375
TARGET_BASE_GAS_DEEP = 156_530
TARGET_GAS_PER_LOG = 1_875
TARGET_GAS_PER_BYTE = 5
# Sizes of the set of accepted block hashes the effect of its size is measured at.
ACCEPTED_BLOCK_SIZES = (1000, 3000, 7000)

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
    return (TARGET_GAS - base_gas) // (TARGET_GAS_PER_LOG + TARGET_GAS_PER_BYTE * encoded_len(log))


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
        n = count_near_boundary(log, TARGET_BASE_GAS_SMALL)
        yield f"{n} logs of {size} B", [log] * n, SMALL_BLOCK, 17
    for size in TIGHT_LOG_SIZES:
        log = data_log(size - 59)
        n = count_near_boundary(log, TARGET_BASE_GAS_DEEP)
        yield f"{n} logs of {size} B", [log] * n, LARGE_BLOCK, DEEP_TRANSACTION
    for what, log, n in (("no topic, no data", (EMITTER, [], b""), 200),
                         ("one topic, no data", (EMITTER, [TOPIC], b""), 150),
                         ("four topics, no data", (EMITTER, [TOPIC] * 4, b""), 150)):
        yield f"{n} logs of {encoded_len(log)} B ({what})", [log] * n, SMALL_BLOCK, 17
    # Cheap logs under the credit that the estimate still sends to a wallet.
    log = (EMITTER, [], b"")
    yield f"230 logs of {encoded_len(log)} B (no topic, no data)", [log] * 230, SMALL_BLOCK, 17
    yield f"190 logs of {encoded_len(log)} B (no topic, no data)", [log] * 190, LARGE_BLOCK, DEEP_TRANSACTION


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
        """One vector, submitted again after the set of accepted block hashes has grown. The keys
        are spread over all 256 bits, as the hashes of real blocks are."""
        self.call("testStopAtAccept")
        v = vectors.synthetic(vectors.receipt([limits.TRANSFER_LOG] * 150 + [deposit_log(500_001)]))
        self.anchor(v)

        def gas():
            return self.submit(v, log_index=150, expect=limits.ACCEPT_REACHED)["gas_used"]

        few = gas()
        print(f"\n# 150 transfers, one vector: {gas()} again; {few} gas with a few accepted blocks")
        rng = random.Random(1)
        total = 0
        for size in ACCEPTED_BLOCK_SIZES:
            while total < size:
                self.call("testAnchor", {"chainId": "1", "blockHash": str(rng.getrandbits(256))})
                total += 1
            now = gas()
            print(f"# {total} accepted blocks more: {now} gas ({now - few:+d})", flush=True)


# The bridge tests of the base class are test_an_bridge_limits.py's own.
for _name in unittest.TestLoader().getTestCaseNames(limits.BridgeLimits):
    setattr(Measure, _name, None)

if __name__ == "__main__":
    unittest.main()
