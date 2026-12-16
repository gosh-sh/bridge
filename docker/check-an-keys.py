"""Check the service host's public keys against all owners on one AN bridge."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
BRIDGE_ABI = ROOT / "crates/ackinacki-bridge/abi/USDCBridge.abi.json"
CLIENT_ABI = ROOT / "contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient.abi.json"
BEACON_CHAINS = {1, 11155111, 560048}
# L2s in crates/deposit-chain-ids. Include a parent even if it is not a beacon chain above.
DEPOSIT_L2S = (10, 480, 5000, 8453, 42161, 81457, 421614)


def getter(url, abi, address, method, **params):
    cmd = ["tvm-cli", "-j", "-u", url, "runx", "--abi", str(abi), "--addr", address, "-m", method]
    if params:
        cmd.append(json.dumps(params))
    return json.loads(subprocess.check_output(cmd))


def owner(value, contract):
    key = int(value, 0)
    if not 0 < key < 2**256:
        sys.exit(f"{contract} has a zero or invalid owner key")
    return key


def read_owners(url, bridge, configured):
    def read(method, **params):
        return getter(url, BRIDGE_ABI, bridge, method, **params)

    owners = {"eccBridge": owner(read("getOwnerPubkey")["value0"], "eccBridge")}
    chains = BEACON_CHAINS.copy()
    for l2 in DEPOSIT_L2S:
        reply = read("getL2Verifier", l2ChainId=str(l2))
        parent = int(reply["parentChainId"], 0)
        if not parent and reply["verifier"] == "":
            continue
        if not 0 < parent < 2**64 or not re.fullmatch("0:[0-9a-fA-F]{64}", reply["verifier"]):
            sys.exit(f"Invalid getL2Verifier({l2}) response")
        chains.add(parent)

    clients = {configured: f"configured client ({configured})"}
    dapp, _ = bridge.split("::")
    for chain in sorted(chains):
        account = read("getLightClient", l1ChainId=str(chain))["value0"]
        if account in ("", "0:" + "0" * 64):
            continue
        if not re.fullmatch("0:[0-9a-fA-F]{64}", account):
            sys.exit(f"Invalid getLightClient({chain}) response")
        address = f"{dapp}::{account[2:]}"
        clients[address] = f"light client for chain {chain} ({address})"
    for address, name in clients.items():
        print(f"Checking {name}", flush=True)
        config = getter(url, CLIENT_ABI, address, "getConfig")
        owners[name] = owner(config["ownerPubkey"], name)
    return owners


def key_files(directory, *, optional=False):
    # Path.glob suppresses scan errors, including permission denied.
    try:
        directory.lstat()
    except FileNotFoundError:
        if optional:
            return []
        raise
    return sorted(path for path in directory.iterdir() if path.name.endswith(".keys.json"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("url")
    parser.add_argument("bridge")
    parser.add_argument("light_client")
    args = parser.parse_args()
    owners = read_owners(args.url, args.bridge, args.light_client)
    try:
        files = key_files(args.root / "keys")
        if not files:
            sys.exit("No service key files found")
        files.extend(key_files(args.root / "cli/keys", optional=True))
    except OSError as error:
        sys.exit(f"Cannot list key files: {error}")
    found = False
    for path in files:
        public = json.loads(path.read_text())["public"]
        if not re.fullmatch("[0-9a-fA-F]{64}", public):
            sys.exit(f"Invalid public key in {path}")
        matches = [name for name, key in owners.items() if int(public, 16) == key]
        if matches:
            print(path, "OWNER", ", ".join(matches))
            found = True
        else:
            print(path, "matches no owner")
    return int(found)


if __name__ == "__main__":
    sys.exit(main())
