#!/usr/bin/env python3
"""Read the live shellnet deployment for README.md, "The current deployment".

Read-only. Needs `tvm-cli` and Foundry's `cast` on PATH (or in ~/.foundry/bin), and a
checkout with tags fetched. The previous deployment comes from README.md at the newest tag that
lists one. Exits 1 with NOT READY while the rollout from this checkout is unfinished.
"""
import json
import os
import re
import subprocess
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

GQL = "shellnet.ackinacki.org"
RPC = "https://arbitrum-sepolia-rpc.publicnode.com"
L2, L1 = 421614, 11155111
WINDOW = 49_000  # the public RPC refuses eth_getLogs over 50,000 blocks
ECC = "1a" * 32
ROOT = Path(__file__).resolve().parents[3]
ENV = {**os.environ, "PATH": f"{os.environ['PATH']}:{Path.home()}/.foundry/bin"}


def sh(*cmd):
    p = subprocess.run(cmd, cwd=ROOT, env=ENV, capture_output=True, text=True, timeout=90)
    if p.returncode:
        raise RuntimeError(f"{' '.join(cmd[:4])}…: {(p.stderr or p.stdout).strip()[:300]}")
    return p.stdout.strip()


def tvm(account, contract, method, params):
    abi = max((ROOT / "contracts/an").glob(f"*_compiled/exchange/{contract}.abi.json"))
    out = json.loads(sh("tvm-cli", "-j", "-u", GQL, "run", f"{'0' * 64}::{account}", method,
                        json.dumps(params), "--abi", str(abi)))
    if "Error" in out:
        raise RuntimeError(f"{contract}.{method}: {out['Error']}")
    return out


def call(to, sig, *args):
    return sh("cast", "call", "--rpc-url", RPC, to, sig, *map(str, args)).split("\n")


def rpc(method, *params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(
        RPC, body, {"content-type": "application/json", "User-Agent": "curl/8"})
    answer = json.load(urllib.request.urlopen(req, timeout=30))
    if "error" in answer:
        raise RuntimeError(f"{method}: {answer['error']}")
    return answer["result"]


def creation_block(bridge, start):
    """The constructor emits events, so the first log is in the creation transaction."""
    head = int(rpc("eth_blockNumber"), 16)

    def logs(lo):
        return rpc("eth_getLogs", {"address": bridge, "fromBlock": hex(lo),
                                   "toBlock": hex(min(lo + WINDOW - 1, head))})

    with ThreadPoolExecutor(4) as pool:
        for found in pool.map(logs, range(start, head + 1, WINDOW)):
            if found:
                receipt = rpc("eth_getTransactionReceipt", found[0]["transactionHash"])
                if (receipt["contractAddress"] or "").lower() != bridge.lower():
                    raise RuntimeError(f"first log is not the creation: {receipt['transactionHash']}")
                pool.shutdown(cancel_futures=True)
                return int(receipt["blockNumber"], 16)
    raise RuntimeError(f"no log of {bridge} from block {start}")


def stale(contract, deployed):
    source = re.search(r'string constant version = "([\d.]+)"',
                       (ROOT / f"contracts/an/exchange/{contract}.sol").read_text())[1]
    return [] if deployed == source else [f"{contract} is {deployed or 'missing'}, not {source}"]


def previous_deployment():
    for tag in sh("git", "tag", "--merged", "origin/main", "--sort=-v:refname", "v*").split():
        readme = sh("git", "show", f"{tag}:README.md")
        address = re.search(r"^BRIDGE_ADDRESS=(0x\w{40})", readme, re.M)
        block = re.search(r"^BRIDGE_DEPLOY_BLOCK=(\d+)", readme, re.M)
        if address and block:
            return tag, address[1], int(block[1])
    raise RuntimeError("no tag's README.md lists a deployment")


def main():
    tag, old, old_block = previous_deployment()

    ecc = lambda method, params: tvm(ECC, "eccBridge", method, params)
    account = json.loads(sh("tvm-cli", "-j", "-u", GQL, "account", f"{'0' * 64}::{ECC}"))
    code_hash = re.search(r'"code_hash": "(\w+)"', json.dumps(account))
    version = ecc("getVersion", {})["value0"]
    missing = stale("eccBridge", version)
    print(f"eccBridge            {version}, "
          f"code hash {code_hash[1] if code_hash else account}")
    trusted = [f"0x{int(a, 16):040x}" for a, on in
               ecc("getTrustedL1Bridges", {"chainId": L2})["value0"].items() if on]
    print(f"trusts for {L2}    {', '.join(trusted) or 'no EVM bridge'}")
    verifier = ecc("getL2Verifier", {"l2ChainId": L2})
    client = ecc("getLightClient", {"l1ChainId": L1})["value0"]
    for name, contract, address in (
            ("block verifier      ", "ArbitrumBlockVerifier", verifier["verifier"]),
            ("light client        ", "EthBeaconLightClient", client)):
        deployed = address and tvm(address.split(":")[1], contract, "getVersion", {})["value0"]
        print(f"{name} {address or 'not deployed'} {deployed}")
        missing += stale(contract, deployed)

    print(f"\nprevious bridge      {old} ({tag}): paused {call(old, 'paused()(bool)')[0]}, "
          f"treasury {call(old, 'treasuryBalance()(uint256)')[0]}")
    evm = int(ecc("getEvmBridge", {"dstChainId": L2})["value0"])
    if not evm:
        sys.exit("NOT READY: getEvmBridge is not set on eccBridge")
    bridge = sh("cast", "to-check-sum-address", f"0x{evm:040x}")
    if bridge.lower() == old.lower():
        print(f"AckiNackiBridge      {bridge}, unchanged, block {old_block}")
        if sh("git", "diff", "--name-only", tag, "HEAD", "--",
              "contracts/ethereum/src", "contracts/ethereum/verifiers/*.bin"):
            missing.append(f"the EVM contracts changed since {tag}, the EVM bridge did not")
    else:
        print(f"AckiNackiBridge      {bridge}, block {creation_block(bridge, old_block)}, "
              f"predecessor {call(bridge, 'predecessor()(address)')[0]}")
    for sig in ("usdc()(address)", "aavePool()(address)", "aUSDC()(address)", "paused()(bool)"):
        print(f"{sig.split('(')[0]:<20} {call(bridge, sig)[0]}")
    nackl = call(bridge, "tokenInfo(uint32)(address,uint8,bool,uint256,uint256,uint256)", 1)[0]
    print(f"NACKL                {nackl}, owner {call(nackl, 'owner()(address)')[0]}")
    if bridge.lower() not in trusted:
        missing.append("eccBridge does not trust this bridge")
    if missing:
        sys.exit(f"NOT READY: {'; '.join(missing)}")


if __name__ == "__main__":
    main()
