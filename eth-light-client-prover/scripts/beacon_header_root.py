#!/usr/bin/env python3
"""Compute the SSZ hash-tree-root of the finalized BeaconBlockHeader."""
import hashlib
import json
import sys


def beacon_header_root(header):
    leaves = []
    for field in ["slot", "proposer_index"]:
        value = int(header[field])
        if not 0 <= value < 1 << 64:
            raise ValueError(f"{field} must fit uint64")
        leaves.append(value.to_bytes(8, "little") + bytes(24))
    for field in ["parent_root", "state_root", "body_root"]:
        value = bytes.fromhex(header[field].removeprefix("0x"))
        if len(value) != 32:
            raise ValueError(f"{field} must contain 32 bytes")
        leaves.append(value)
    leaves.extend([bytes(32)] * 3)
    while len(leaves) > 1:
        leaves = [hashlib.sha256(leaves[i] + leaves[i + 1]).digest()
                  for i in range(0, len(leaves), 2)]
    return "0x" + leaves[0].hex()


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: beacon_header_root.py <finality_update.json>")
    with open(sys.argv[1]) as stream:
        header = json.load(stream)["data"]["finalized_header"]["beacon"]
    print(beacon_header_root(header))
