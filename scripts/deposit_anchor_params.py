#!/usr/bin/env python3
"""Check against an RPC that a deposit's block is final, and print the
`eccBridge.setAcceptedBlockHash` arguments that admit it.

`finalizeDeposit` proves the deposit's receipt against a block header, but
nothing in the receipt shows that block is on the canonical chain — a privately
mined block with a fabricated event proves equally well. So the AN bridge gates
`finalizeDeposit` on an anchor set that someone populates from outside the
deposit (audit finding BC-D01).

Whoever holds that key is asserting canonicality, which means two obligations
that no contract can enforce: read the hash from a source independent of the
party that built the receipt proof, and wait until the block is final. This
script exists so that discharging them is one command rather than a judgement
call:

    scripts/deposit_anchor_params.py <witness.json>...
    scripts/deposit_anchor_params.py --chain-id 421614 --block-hash 0x...

A `witness.json` is the `finalizeDeposit` input the deposit relayer's
`prove-one` and the CLI's work directory hold; its header must hash to its
`blockHash`. The script resolves the hash over JSON-RPC and prints the arguments
only if the node is on the anchor's chain (`eth_chainId` equals its `chainId`),
the block is no higher than the node's `finalized` block, and the node has the
same hash at that height. The rule is the same for every chain: on an L2 a block
is `finalized` once the batch that carries it is published on the L1 and final
there. How far a block is behind the head says nothing about that, so a node
that does not serve `finalized` cannot answer and the anchor is refused.

Point `--rpc` at a node you trust and that the relayer does not control;
verifying against the same endpoint that produced the witness proves nothing.
Chains without a default node need `--rpc`; `RPC_URL` is not read, since on a
relayer's host it is the relayer's own node.

`--no-verify` prints the arguments, marked `UNCHECKED`, without asking any node.
`--verify` is the default and stays for scripts that pass it.

The arguments printed are for the owner's `setAcceptedBlockHash`, the one anchor
writer a person calls; `eccBridge` has no attester path. `--call` stays for
scripts that pass it and takes only `setAcceptedBlockHash`. Run this yourself
rather than copying a peer's output.
"""

import argparse
import http.client
import json
import pathlib
import sys
import urllib.request

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent / "l2-block-proof-bench"))
from keccak import keccak256  # noqa: E402

USER_AGENT = "curl/8"

# Public RPC per chain id, used only when --rpc is not given. Deliberately
# third-party: the point of the check is independence from our own pipeline.
# A chain that is not here needs --rpc.
DEFAULT_RPC = {
    1: "https://ethereum-rpc.publicnode.com",
    10: "https://optimism-rpc.publicnode.com",
    8453: "https://base-rpc.publicnode.com",
    42161: "https://arbitrum-one-rpc.publicnode.com",
    421614: "https://arbitrum-sepolia-rpc.publicnode.com",
    11155111: "https://ethereum-sepolia-rpc.publicnode.com",
}


class RpcError(Exception):
    """A JSON-RPC call got no result."""


def anchor_of(path: pathlib.Path) -> tuple[int, int]:
    """(chainId, blockHash) of a witness.json, after checking its header hashes to it."""
    w = json.loads(path.read_text())
    try:
        chain_id = int(w["chainId"])
        block_hash = int(w["blockHash"], 16)
        header = bytes.fromhex(w["header"].removeprefix("0x"))
    except (KeyError, ValueError) as exc:
        raise SystemExit(f"{path}: not a deposit witness ({exc})") from exc
    if int.from_bytes(keccak256(header), "big") != block_hash:
        raise SystemExit(f"{path}: the header does not hash to blockHash")
    return chain_id, block_hash


def rpc(url: str, method: str, params: list, parse):
    """The call's result as `parse` reads it; `RpcError` if the node gives none it can read."""
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    req = urllib.request.Request(
        url,
        data=body.encode(),
        # Public providers sit behind WAFs that 403 the default Python-urllib
        # agent, which reads as an unrelated network failure.
        headers={"content-type": "application/json", "user-agent": USER_AGENT},
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            payload = json.load(resp)
    except (OSError, http.client.HTTPException, ValueError) as exc:
        raise RpcError(f"{url}: {method} failed: {exc}") from exc
    if not isinstance(payload, dict) or payload.get("error") or "result" not in payload:
        raise RpcError(f"{url}: {method} returned {payload}")
    try:
        return parse(payload["result"])
    except (KeyError, TypeError, ValueError) as exc:
        raise RpcError(f"{url}: {method}: an answer that cannot be read ({exc!r})") from exc


def block_of(result):
    """(number, hash) of the block a node returned; None where it has no such block."""
    if result is None:
        return None
    return int(result["number"], 16), int(result["hash"], 16)


def verify_final(url: str, chain_id: int, block_hash: int) -> list[str]:
    """Return a list of reasons the anchor must not be admitted (empty = admit)."""
    hash_hex = f"0x{block_hash:064x}"
    # The anchor binds the block to `chain_id` and nothing else does: a node of
    # another chain must not vouch for it.
    node_chain = rpc(url, "eth_chainId", [], lambda result: int(result, 16))
    if node_chain != chain_id:
        return [f"the node is on chain {node_chain}, the anchor is for chain {chain_id}"]

    # `finalized` first, the block at the anchor's height after it. The other way
    # round the chain could replace that block and finalize the replacement
    # between the two reads, and the replaced one would pass.
    try:
        final = rpc(url, "eth_getBlockByNumber", ["finalized", False], block_of)
        if final is None:
            raise RpcError(f"{url}: no `finalized` block")
    except RpcError as exc:
        return [
            f"the node does not say which block is final ({exc}); "
            "pass --rpc with a node that serves the `finalized` tag"
        ]
    finalized, _ = final

    block = rpc(url, "eth_getBlockByHash", [hash_hex, False], block_of)
    if block is None:
        return [
            "node does not know this block hash — it is not canonical there "
            "(a privately mined or reorged-out block looks exactly like this)"
        ]

    number, _ = block
    at_number = rpc(url, "eth_getBlockByNumber", [hex(number), False], block_of)
    if at_number is None:
        return [
            f"the node has no block at height {number}, though it knows the hash; "
            "run again, or use another node"
        ]
    if at_number[1] != block_hash:
        return [
            f"block {number} is canonically 0x{at_number[1]:064x}, not {hash_hex} — "
            "this header was reorged out"
        ]

    print(f"    number={number} finalized={finalized}")
    if number > finalized:
        return [
            f"block {number} is not final yet: the chain is finalized up to {finalized}; "
            "admitting now risks anchoring a block that still reorgs out"
        ]
    return []


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("inputs", nargs="*", type=pathlib.Path, help="witness.json files")
    ap.add_argument("--chain-id", type=int, help="with --block-hash, instead of a witness")
    ap.add_argument("--block-hash", help="with --chain-id, instead of a witness")
    check = ap.add_mutually_exclusive_group()
    check.add_argument(
        "--verify",
        action="store_true",
        default=True,
        help="check over RPC that the block is canonical and final (the default)",
    )
    check.add_argument(
        "--no-verify",
        dest="verify",
        action="store_false",
        help="print the arguments without checking the block",
    )
    ap.add_argument(
        "--call",
        choices=("setAcceptedBlockHash",),
        default="setAcceptedBlockHash",
        help="the call to print arguments for; only the owner path exists",
    )
    ap.add_argument(
        "--rpc",
        help="JSON-RPC endpoint the relayer does not control; required for a chain without a "
        f"default public node (there is one for {', '.join(map(str, sorted(DEFAULT_RPC)))})",
    )
    args = ap.parse_args()

    if (args.chain_id is None) != (args.block_hash is None):
        ap.error("--chain-id and --block-hash go together")
    if not args.inputs and args.chain_id is None:
        ap.error("give witness.json files or --chain-id with --block-hash")
    anchors: dict[tuple[int, int], list[str]] = {}
    for path in args.inputs:
        anchors.setdefault(anchor_of(path), []).append(str(path))
    if args.chain_id is not None:
        anchors.setdefault((args.chain_id, int(args.block_hash, 16)), []).append("the command line")

    rejected = 0
    for (chain_id, block_hash), sources in sorted(anchors.items()):
        print(f"chainId={chain_id} blockHash=0x{block_hash:064x}")
        for src in sources:
            print(f"    from {src}")

        problems: list[str] = []
        if args.verify:
            url = args.rpc or DEFAULT_RPC.get(chain_id)
            if not url:
                problems.append(
                    f"no default RPC for chain {chain_id}; "
                    "pass --rpc with a node the relayer does not control"
                )
            else:
                try:
                    problems = verify_final(url, chain_id, block_hash)
                except RpcError as exc:
                    problems.append(str(exc))

        if problems:
            rejected += 1
            for problem in problems:
                print(f"    REJECT: {problem}")
            continue

        call_args: dict[str, object] = {
            "chainId": str(chain_id),
            "blockHash": f"0x{block_hash:064x}",
            "accepted": True,
        }
        mark = "" if args.verify else "UNCHECKED "
        print(f"    {mark}{args.call} " + json.dumps(call_args))

    if not args.verify:
        print(
            f"\nWARNING: {len(anchors)} anchor(s) printed WITHOUT checking that the block is "
            "canonical and final; run without --no-verify before admitting them",
            file=sys.stderr,
        )
    if rejected:
        print(f"\n{rejected} anchor(s) must NOT be admitted", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
