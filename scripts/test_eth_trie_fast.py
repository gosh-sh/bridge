#!/usr/bin/env python3
"""Check that `EthTrieFast` gives the answers and the refusals of `EthTrie`.

Both libraries walk the same inputs on the TVM harness of `scripts/test_an_bridge_limits.py`
(the bridge built with two extra test hooks), and every answer, whole, must match: the exit code
and a digest of the complete result. Any mismatch fails the run with a non-zero exit code.

Set SOLD_0_80_1, SOLD_0_81 and TVM_DEBUGGER as for test_an_bridge_limits.py
(scripts/fetch_an_toolchain.sh fetches them).
"""
import json
import random
import sys
import time
import types
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO / "scripts/l2-block-proof-bench"))
sys.path.insert(0, str(REPO / "scripts/deposit-receipt"))
from keccak import keccak256  # noqa: E402
from make_synthetic import Trie, hex_prefix, ib, nibbles, rlp  # noqa: E402
import vectors  # noqa: E402

# Both hooks answer with a digest of everything the walk selected: the whole value of a proof, the
# whole log of a receipt (header included). A log the receipt does not hold whole is refused with
# CUT_LOG, a code of its own that neither library uses, so that it cannot pass for a refusal of the
# walk, and a walk that returns a position past the end of the data cannot hide behind it.
CUT_LOG = 777
HOOKS = """
    function _remaining(TvmSlice s) private pure returns (uint total) {
        while (true) {
            total += s.bits() / 8;
            if (s.refs() == 0) return total;
            s = s.loadRef().toSlice();
        }
    }
    function _digest(TvmSlice s, uint n) private pure returns (uint256 h) {
        while (n > 0) {
            uint m = math.min(n, 32);
            uint256 v;
            (v, s) = EthTrie._uint(s, m);
            h = tvm.hash(abi.encode(h, v, m));
            n -= m;
        }
    }
    function testProve(bool fast, uint256 root, uint256 key, uint nibbles, bytes[] proof)
        public pure returns (uint256 digest, uint len)
    {
        TvmSlice s;
        if (fast) {
            (s, len) = EthTrieFast.prove(root, key, nibbles, proof);
        } else {
            (s, len) = EthTrie.prove(root, key, nibbles, proof);
        }
        digest = _digest(s, len);
    }
    function testLog(bool fast, bytes receipt, uint len, uint index)
        public pure returns (uint256 digest, uint size)
    {
        TvmSlice r = TvmSlice(receipt);
        if (fast) {
            r = EthTrieFast.receiptLog(r, len, index);
        } else {
            r = EthTrie.receiptLog(r, len, index);
        }
        uint8 kind;
        uint n;
        uint hdr;
        TvmSlice rest;
        (kind, n, hdr, rest) = EthTrie._hdr(r);
        size = hdr + n;
        require(size <= _remaining(r), 777);
        digest = _digest(r, size);
    }
"""


def harness():
    """test_an_bridge_limits.py as a module, with the hooks above in the bridge."""
    path = REPO / "scripts/test_an_bridge_limits.py"
    src = path.read_text()
    anchor = "    function testSeed(TvmCell voucherCode"
    assert src.count(anchor) == 1
    src = src.replace(anchor, HOOKS + anchor)
    read = "        source = bridge.read_text()\n"
    assert src.count(read) == 1
    src = src.replace(read, read + (
        "        assert source.count('import \"./EthTrie.sol\";') == 1\n"
        "        source = source.replace('import \"./EthTrie.sol\";', "
        "'import \"./EthTrie.sol\";\\nimport \"./EthTrieFast.sol\";')\n"))
    mod = types.ModuleType("limits_with_hooks")
    mod.__file__ = str(path)
    exec(compile(src, str(path), "exec"), mod.__dict__)
    return mod


limits = harness()


def key_int(ns):
    v = 0
    for x in ns:
        v = v * 16 + x
    return v


class InlineTrie(Trie):
    """`Trie`, with nodes under 32 bytes kept inline in their parent as Ethereum does."""

    def _struct(self, n):
        if n[0] == "leaf":
            return [hex_prefix(n[1], True), n[2]]
        if n[0] == "ext":
            return [hex_prefix(n[1], False), self._ref(n[2])]
        return [self._ref(c) if c else b"" for c in n[1]] + [b""]

    def _enc(self, n):
        return rlp(self._struct(n))

    def _ref(self, n):
        e = self._enc(n)
        return self._struct(n) if len(e) < 32 else keccak256(e)

    def proof(self, key):
        """Root first; stops where the next node is inline, as eth_getProof does."""
        out, n, d = [], self.root, 0
        while True:
            e = self._enc(n)
            if out and len(e) < 32:
                return keccak256(self._enc(self.root)), out
            out.append(e)
            if n[0] == "leaf":
                return keccak256(self._enc(self.root)), out
            if n[0] == "ext":
                d += len(n[1])
                n = n[2]
            else:
                n = n[1][key[d]]
                d += 1
                if n is None:
                    return keccak256(self._enc(self.root)), out


def synthetic_cases(rng):
    """(name, root, key nibbles, proof, keys of the trie) over tries of several shapes."""
    cases = []
    # receipt-like: keys rlp(index), values of 40 to 600 bytes
    for txs in (1, 2, 3, 16, 17, 40, 127, 128, 129, 300, 2000):
        items = [(nibbles(rlp(ib(i))), rng.randbytes(rng.randint(40, 600))) for i in range(txs)]
        trie = InlineTrie(items)
        for i in sorted({0, min(1, txs - 1), txs // 2, txs - 1, min(txs - 1, 127), min(txs - 1, 128)}):
            root, proof = trie.proof(items[i][0])
            cases.append((f"receipts/{txs}/{i}", root, items[i][0], proof, [k for k, _ in items]))
    # state-like: hashed 64-nibble keys, values of 33 to 110 bytes
    for count in (1, 2, 20, 400, 5000):
        items = sorted((nibbles(keccak256(i.to_bytes(4, "big"))), rng.randbytes(rng.randint(33, 110)))
                       for i in range(count))
        trie = InlineTrie(items)
        for i in sorted({0, count // 3, count - 1}):
            root, proof = trie.proof(items[i][0])
            cases.append((f"state/{count}/{i}", root, items[i][0], proof, [k for k, _ in items]))
    # 64-nibble keys with long shared prefixes: extensions of every length, odd and even
    for shared in (1, 2, 7, 30, 31, 61, 62, 63):
        base = nibbles(keccak256(bytes([shared])))
        items = []
        for tail in range(3):
            k = base[:shared] + [(base[shared] + 1 + tail) % 16] + nibbles(keccak256(bytes([tail])))
            items.append((k[:64], rng.randbytes(40)))
        items.sort()
        trie = InlineTrie(items)
        for k, _ in items:
            root, proof = trie.proof(k)
            cases.append((f"extension/{shared}", root, k, proof, [x for x, _ in items]))
    # short keys and tiny values: inline nodes, on the path and beside it
    for width, count, size in ((4, 30, 1), (4, 200, 2), (6, 600, 3), (8, 3000, 1), (6, 300, 40)):
        keys = sorted({tuple(rng.randrange(16) for _ in range(width)) for _ in range(count)})
        items = [(list(k), bytes([0x80 + rng.randrange(0x40)]) + rng.randbytes(size - 1)) for k in keys]
        trie = InlineTrie(items)
        for i in sorted({0, len(items) // 4, len(items) // 2, len(items) - 1}):
            root, proof = trie.proof(items[i][0])
            cases.append((f"inline/{width}/{count}/{size}/{i}", root, items[i][0], proof,
                          [k for k, _ in items]))
    # a trie whose extension leads to an inline branch, and nodes that are not canonical
    for shared in (1, 2, 3, 4, 5):
        base = nibbles(keccak256(bytes([shared, 9])))[:shared]
        items = [(base + [a], bytes([5 + a])) for a in (0, 1)]
        trie = InlineTrie(items)
        for k, _ in items:
            root, proof = trie.proof(k)
            cases.append((f"extension to inline/{shared}", root, k, proof, [x for x, _ in items]))
    for width in (4, 64):
        key = nibbles(keccak256(bytes([width])))[:width]
        node = rlp([hex_prefix(key, True), [rng.randbytes(40)]])
        cases.append((f"leaf with a list value/{width}", keccak256(node), key, [node], [key]))
    return cases


def variants(rng, name, root, key, proof, others):
    """The proof as given, then the same proof asked for other keys and in other shapes."""
    yield name, root, key, len(key), proof
    for d in sorted({0, len(key) // 2, len(key) - 1}):
        other = list(key)
        other[d] = (other[d] + 1 + rng.randrange(15)) % 16
        yield f"{name} nibble {d} changed", root, other, len(other), proof
    for other in rng.sample(others, min(2, len(others))):
        if other != key:
            yield f"{name} another key of the trie", root, other, len(other), proof
    yield f"{name} without its last node", root, key, len(key), proof[:-1]
    yield f"{name} last node twice", root, key, len(key), proof + proof[-1:]
    yield f"{name} one nibble short", root, key[:-1], len(key) - 1, proof
    yield f"{name} one nibble long", root, key + [0], len(key) + 1, proof
    yield f"{name} wrong root", keccak256(root), key, len(key), proof


def log_cases(rng):
    """(receipt, length, index): receipts whose logs take every RLP header form, asked for every
    index and past the end, and receipts that are cut or mis-sized."""
    def log(topics, data):
        return (rng.randbytes(20), [rng.randbytes(32) for _ in range(topics)], rng.randbytes(data))

    shapes = [[], [log(0, 0)], [log(0, 1)], [log(1, 0), log(4, 31), log(3, 32)],
              [log(2, 55), log(2, 56), log(0, 200), log(4, 300)], [log(3, 30_000), log(1, 5), log(3, 128)],
              [log(3, 32)] * 3 + [log(0, 0)] * 40 + [log(4, 1000)] * 3]
    for logs in shapes:
        for tx_type in (0, 2):
            for status in (1, 0):
                value = vectors.receipt(logs, tx_type=tx_type, status=status)
                for index in sorted(set(range(min(len(logs), 6) + 2)) | {len(logs) - 1, len(logs), len(logs) + 1}):
                    if index >= 0:
                        yield value, len(value), index, None
                yield value, len(value) - 1, 0, None
                yield value, len(value) + 1, 0, None
                yield value[:-3], len(value), max(len(logs) - 1, 0), None
                if logs and status == 1:
                    # Cut inside the last log, asked at the index past the last: the walk steps
                    # over the cut log and must refuse it itself.
                    yield value[:-3], len(value), len(logs), 300
                if len(logs) > 1 and status == 1:
                    # Cut inside the first log, asked at each later index.
                    first = len(rlp(list(logs[0])))
                    start = len(value) - sum(len(rlp(list(x))) for x in logs)
                    cut = value[:start + max(first // 2, 1)]
                    for index in (1, 2, len(logs) - 1, len(logs)):
                        yield cut, len(value), index, 300


class EthTrieFastMatchesEthTrie(limits.BridgeLimits):
    def hook(self, function, args):
        """(exit code, response) of a hook of the bridge, for the reference walk and the fast one."""
        answers = []
        for fast in (False, True):
            result = json.loads(limits.command([
                limits.DEBUGGER, "run", "-i", str(self.tvc), "-a", str(self.abi), "--address", limits.BRIDGE,
                "--json", "--decode-out-messages", "-m", function, "-p", json.dumps(dict(args, fast=fast)),
                "--abi-header", json.dumps({"expire": int(time.time()) + 240})]))
            answers.append((result["exit_code"], result.get("response")))
        return answers

    def compare(self, function, inputs):
        """Run every (name, args[, exit code the walk itself must refuse with]) through both walks;
        the exit codes of the reference walk, counted, and the inputs on which the two differ or on
        which the reference does not refuse as required."""
        outcomes, mismatches = {}, []
        for name, args, *required in inputs:
            reference, fast = self.hook(function, args)
            outcomes[reference[0]] = outcomes.get(reference[0], 0) + 1
            if reference != fast:
                mismatches.append((name, reference, fast))
            elif required and required[0] is not None and reference[0] != required[0]:
                mismatches.append((name, "required", required[0], reference))
        print(f"\n{function}: {sum(outcomes.values())} inputs, EthTrie exit codes {dict(sorted(outcomes.items()))}")
        return outcomes, mismatches

    def test_prove_gives_the_same_answer_and_refusal(self):
        rng = random.Random(20260)
        inputs = []
        for case in synthetic_cases(rng):
            for name, root, key, count, proof in variants(rng, *case):
                if 0 < count <= 64:
                    inputs.append((name, {"root": "0x" + root.hex(), "key": str(key_int(key)),
                                          "nibbles": str(count), "proof": [p.hex() for p in proof]}))
        outcomes, mismatches = self.compare("testProve", inputs)
        self.assertEqual(mismatches, [])
        self.assertGreater(outcomes.get(0, 0), 0)
        for code in (301, 302, 303, 304, 305):
            self.assertGreater(outcomes.get(code, 0), 0, f"no input refused with {code}")

    def test_receipt_log_gives_the_same_answer_and_refusal(self):
        inputs = [(f"receipt of {len(value)} bytes, length {length}, log {index}",
                   {"receipt": value.hex(), "len": str(length), "index": str(index)}, required)
                  for value, length, index, required in log_cases(random.Random(20260))]
        outcomes, mismatches = self.compare("testLog", inputs)
        self.assertEqual(mismatches, [])
        for code in (0, 300, 301, 307, 308, CUT_LOG):
            self.assertGreater(outcomes.get(code, 0), 0, f"no input ended with {code}")

    def test_two_logs_of_one_length_from_one_emitter_are_told_apart(self):
        rng = random.Random(7)
        emitter, topics = rng.randbytes(20), [rng.randbytes(32) for _ in range(3)]
        logs = [(emitter, topics, rng.randbytes(64)), (emitter, topics, rng.randbytes(64))]
        value = vectors.receipt(logs)
        digests = {}
        for index in (0, 1):
            reference, fast = self.hook("testLog", {"receipt": value.hex(), "len": str(len(value)),
                                                    "index": str(index)})
            self.assertEqual(reference[0], 0)
            self.assertEqual(fast, reference)
            digests[index] = reference[1]["digest"]
        self.assertNotEqual(digests[0], digests[1])


# The bridge tests of the base class are test_an_bridge_limits.py's own.
for _name in unittest.TestLoader().getTestCaseNames(limits.BridgeLimits):
    setattr(EthTrieFastMatchesEthTrie, _name, None)

if __name__ == "__main__":
    unittest.main()
