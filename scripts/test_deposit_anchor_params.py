#!/usr/bin/env python3
"""Runs `deposit_anchor_params.py` against a fake JSON-RPC node on 127.0.0.1."""

import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

SCRIPT = Path(__file__).resolve().with_name("deposit_anchor_params.py")
sys.path.insert(0, str(SCRIPT.parent / "l2-block-proof-bench"))
from keccak import keccak256  # noqa: E402

BASE = 8453
WORLD_CHAIN = 480
HEAD = 10_000
FINALIZED = 9_000


def hash_at(number: int, fork: int = 0) -> str:
    return "0x" + keccak256(f"{fork}/{number}".encode()).hex()


class Node:
    """A node whose head is HEAD and whose `finalized` block is FINALIZED."""

    def __init__(self, chain_id=BASE):
        self.chain_id = chain_id
        self.finalized = FINALIZED
        self.chain = {}  # height -> hash, where it is not hash_at(height)
        self.known = {}  # hash -> height, for blocks off the chain
        self.answers = {}  # (method, first parameter) -> a whole JSON-RPC answer
        self.after = {}  # (method, first parameter) -> what happens once it is answered
        self.calls = []

    def at(self, number):
        return {"number": hex(number), "hash": self.chain.get(number, hash_at(number))}

    def result(self, method, params):
        if method == "eth_chainId":
            return hex(self.chain_id)
        if method == "eth_blockNumber":
            return hex(HEAD)
        if method == "eth_getBlockByNumber":
            tags = {"latest": HEAD, "finalized": self.finalized}
            number = tags[params[0]] if params[0] in tags else int(params[0], 16)
            return self.at(number) if number <= HEAD else None
        if method == "eth_getBlockByHash":
            known = self.known | {self.at(n)["hash"]: n for n in range(FINALIZED - 9, FINALIZED + 9)}
            number = known.get(params[0])
            return None if number is None else {"number": hex(number), "hash": params[0]}
        raise AssertionError(method)

    def serve(self, test) -> str:
        node = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                call = json.loads(self.rfile.read(int(self.headers["content-length"])))
                key = (call["method"], (call["params"] or [None])[0])
                node.calls.append(key)
                answer = node.answers.get(key) or {"result": node.result(*key[:1], call["params"])}
                node.after.get(key, lambda: None)()
                body = json.dumps({"jsonrpc": "2.0", "id": call["id"], **answer}).encode()
                self.send_response(200)
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True).start()
        test.addCleanup(server.server_close)
        test.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_port}"


class DepositAnchorParams(unittest.TestCase):
    def run_script(self, *args, **env):
        return subprocess.run(
            [sys.executable, str(SCRIPT), *map(str, args)],
            env=os.environ | env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def check(self, node, block_hash, *args):
        """Runs the script for one block, with nothing but the node's address by default."""
        return self.run_script(
            "--chain-id", BASE, "--block-hash", block_hash, "--rpc", node.serve(self), *args
        )

    def assert_admitted(self, run, block_hash):
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        call = {"chainId": str(BASE), "blockHash": block_hash, "accepted": True}
        self.assertIn(f"    setAcceptedBlockHash {json.dumps(call)}", run.stdout)

    def assert_rejected(self, run, reason):
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertRegex(run.stdout, f"REJECT: .*{reason}")
        self.assertNotIn("setAcceptedBlockHash", run.stdout)

    def test_the_last_final_block_is_admitted_without_any_flag(self):
        run = self.check(Node(), hash_at(FINALIZED))
        self.assert_admitted(run, hash_at(FINALIZED))
        self.assertEqual(run.stderr, "")

    def test_verify_is_still_accepted(self):
        self.assert_admitted(self.check(Node(), hash_at(FINALIZED), "--verify"), hash_at(FINALIZED))

    def test_a_block_above_finalized_is_rejected_however_deep_it_is(self):
        self.assertGreater(HEAD - (FINALIZED + 1), 64)
        self.assert_rejected(self.check(Node(), hash_at(FINALIZED + 1)), "not final yet")

    def test_a_replaced_block_is_rejected(self):
        node = Node()
        replaced = hash_at(FINALIZED - 5, fork=1)
        node.known[replaced] = FINALIZED - 5
        self.assert_rejected(self.check(node, replaced), "reorged out")

    def test_a_height_the_node_has_no_block_at_is_not_called_a_reorg(self):
        node = Node()
        node.answers["eth_getBlockByNumber", hex(FINALIZED)] = {"result": None}
        run = self.check(node, hash_at(FINALIZED))
        self.assert_rejected(run, f"no block at height {FINALIZED}.*run again")

    def test_an_unreadable_answer_is_a_rejection_not_a_traceback(self):
        answers = {
            ("eth_chainId", None): None,
            ("eth_getBlockByNumber", "finalized"): {"hash": hash_at(FINALIZED)},
            ("eth_getBlockByNumber", hex(FINALIZED)): {"number": hex(FINALIZED)},
        }
        for call, result in answers.items():
            with self.subTest(call=call):
                node = Node()
                node.answers[call] = {"result": result}
                run = self.check(node, hash_at(FINALIZED))
                self.assert_rejected(run, "an answer that cannot be read")
                self.assertNotIn("Traceback", run.stderr)

    def test_an_unknown_hash_is_rejected(self):
        self.assert_rejected(self.check(Node(), hash_at(1, fork=1)), "does not know this block hash")

    def test_a_block_replaced_and_finalized_during_the_check_is_rejected(self):
        """The chain finalizes a replacement right after the block at that height was read."""
        node = Node()
        number = FINALIZED + 1
        node.known[hash_at(number)] = number

        def replace_and_finalize():
            node.chain[number] = hash_at(number, fork=1)
            node.finalized = number

        node.after["eth_getBlockByNumber", hex(number)] = replace_and_finalize
        self.assert_rejected(self.check(node, hash_at(number)), "not final yet")

    def test_a_node_without_finalized_is_refused(self):
        unsupported = {"error": {"code": -32602, "message": "invalid block tag"}}
        for answer in ({"result": None}, unsupported):
            with self.subTest(answer=answer):
                node = Node()
                node.answers["eth_getBlockByNumber", "finalized"] = answer
                run = self.check(node, hash_at(FINALIZED - 500))
                self.assert_rejected(run, "does not say which block is final.*--rpc")

    def test_a_node_of_another_chain_is_refused(self):
        run = self.check(Node(chain_id=10), hash_at(FINALIZED))
        self.assert_rejected(run, "the node is on chain 10, the anchor is for chain 8453")

    def test_a_node_that_does_not_answer_is_refused(self):
        run = self.run_script(
            "--chain-id", BASE, "--block-hash", hash_at(1), "--rpc", "http://127.0.0.1:1"
        )
        self.assert_rejected(run, "eth_chainId failed")

    def test_a_chain_without_a_default_node_needs_rpc(self):
        node = Node(chain_id=WORLD_CHAIN)
        run = self.run_script(
            "--chain-id", WORLD_CHAIN, "--block-hash", hash_at(FINALIZED), RPC_URL=node.serve(self)
        )
        self.assert_rejected(run, "no default RPC for chain 480; pass --rpc")
        self.assertEqual(node.calls, [], "RPC_URL was used")

    def test_no_verify_prints_the_arguments_with_a_warning(self):
        node = Node()
        run = self.check(node, hash_at(HEAD), "--no-verify")
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertRegex(run.stdout, f'(?m)^    UNCHECKED setAcceptedBlockHash .*"{hash_at(HEAD)}"')
        self.assertIn("WARNING: 1 anchor(s) printed WITHOUT checking", run.stderr)
        self.assertEqual(node.calls, [])

    def test_verify_and_no_verify_exclude_each_other(self):
        run = self.check(Node(), hash_at(FINALIZED), "--verify", "--no-verify")
        self.assertEqual(run.returncode, 2, run.stdout)
        self.assertIn("not allowed with", run.stderr)

    def test_the_confirmation_count_is_gone(self):
        run = self.check(Node(), hash_at(FINALIZED), "--min-confirmations", "64")
        self.assertEqual(run.returncode, 2, run.stdout)
        self.assertIn("--min-confirmations", run.stderr)

    def test_witnesses_are_judged_one_by_one(self):
        """One block is not final, the node fails on another: the final one is still printed."""
        node = Node()
        headers = [f"header {n}".encode() for n in range(3)]
        # The script goes through the anchors by hash: the final one comes last.
        blocks = sorted(("0x" + keccak256(header).hex(), header) for header in headers)
        failing, fresh, final = (block_hash for block_hash, _ in blocks)
        node.chain = {FINALIZED - 1: failing, FINALIZED: final, FINALIZED + 1: fresh}
        node.answers["eth_getBlockByHash", failing] = {"error": {"code": -32000, "message": "busy"}}
        with tempfile.TemporaryDirectory() as tmp:
            paths = []
            for block_hash, header in blocks:
                witness = {
                    "chainId": str(BASE), "blockHash": block_hash, "header": "0x" + header.hex()
                }
                paths.append(Path(tmp, f"{block_hash}.json"))
                paths[-1].write_text(json.dumps(witness))
            run = self.run_script(*paths, "--rpc", node.serve(self))
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertRegex(run.stdout, "REJECT: .*busy")
        self.assertRegex(run.stdout, "REJECT: .*not final yet")
        self.assertEqual(run.stdout.count("setAcceptedBlockHash "), 1)
        self.assertIn(f'"blockHash": "{final}"', run.stdout)
        self.assertIn("2 anchor(s) must NOT be admitted", run.stderr)


if __name__ == "__main__":
    unittest.main()
