#!/usr/bin/env python3
"""Check the ABIs built into `eth-lc-relayer` against the functions it calls.

The relayer reads no ABI file at runtime (bridge-audit#132): it builds in the
compiled ABIs of `EthBeaconLightClient` and `ArbitrumBlockVerifier`
(`contracts/an/0.81.1_compiled/exchange/`) and the full `eccBridge` ABI the
CLI ships (`crates/ackinacki-bridge/abi/USDCBridge.abi.json`, kept in sync with
the deployed contract by `scripts/check_bridge_abi_in_sync.sh`). The TVM
function id is a hash of the name and the input and output types, so a function
the relayer calls that is missing from, or renamed in, the built-in ABI only
fails against a live chain. The flip once called `setLightClient`, which
`eccBridge` 1.5.0 no longer had, and nothing noticed until an operator ran
it.

    scripts/check_lc_relayer_abis.py

For each built-in ABI this requires every function the relayer calls to be
present; for the CLI's `USDCBridge.abi.json`, a copy, it also requires each
such function to be identical (name, inputs, outputs) to the compiled
`eccBridge` ABI, since a changed type changes the function id. The
`include_str!` paths in `crates/eth-light-client-relayer/src/abi.rs` must name
exactly these files. Exits non-zero listing every disagreement.
"""

import json
import pathlib
import re
import sys

REPO = pathlib.Path(__file__).resolve().parents[1]
ABI_RS = REPO / "crates/eth-light-client-relayer/src/abi.rs"
DEPOSIT_RS = REPO / "crates/deposit-relayer-daemon/src/sender.rs"
BRIDGE_RS = REPO / "crates/acki-nacki-interface/src/bridge.rs"
CHAIN_IDS_RS = REPO / "crates/deposit-chain-ids/src/lib.rs"
EXCHANGE = REPO / "contracts/an/exchange"

# (built-in ABI, the compiled ABI it must agree with or None when it is the
# compiled file itself, functions `eth-lc-relayer` calls through it — see
# `crates/eth-light-client-relayer/src/submitter.rs` and `src/arbitrum.rs`)
BUILT_IN = [
    (
        REPO / "contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient.abi.json",
        None,
        [
            "submitUpdate",
            "submitRotate",
            "submitAncestry",
            "rePushAnchor",
            "disableOwnerRotation",
            "setCommitteeCommitment",
            "setGloasForkSlot",
            "getGloasForkSlot",
            "setForkSchedule",
            "getForkSchedule",
            "getCommitteeState",
            "getTrustState",
            "nextRecoveryHash",
            "isAncestryAnchor",
            "isProvenExecutionBlockHash",
            "reAnchorCheckpoint",
            "getConfig",
            "getHead",
        ],
    ),
    (
        REPO / "crates/ackinacki-bridge/abi/USDCBridge.abi.json",
        REPO / "contracts/an/0.80.1_compiled/exchange/eccBridge.abi.json",
        [
            "getVersion",
            "getLightClient",
            "getOwnerPubkey",
            "isOwnerAnchorsEnabled",
            "disableOwnerAnchorsOn",
            "getL2Verifier",
            "isAcceptedBlockHash",
        ],
    ),
    (
        REPO / "contracts/an/0.81.1_compiled/exchange/ArbitrumBlockVerifier.abi.json",
        None,
        ["proveBlock", "getConfig"],
    ),
]


def rel(path: pathlib.Path) -> str:
    return str(path.relative_to(REPO))


def included_files() -> set[pathlib.Path]:
    """The files `abi.rs` builds in, resolved against its own directory."""
    text = ABI_RS.read_text()
    here = ABI_RS.parent
    return {(here / p).resolve() for p in re.findall(r'include_str!\(\s*"([^"]+)"\s*\)', text)}


def check(abi_path: pathlib.Path, compiled_path: pathlib.Path | None, called: list[str]) -> list[str]:
    errors = []
    abi = json.loads(abi_path.read_text())
    fns = {f["name"]: f for f in abi["functions"]}
    compiled = json.loads(compiled_path.read_text())["functions"] if compiled_path else None
    compiled_fns = {f["name"]: f for f in compiled} if compiled is not None else {}
    for name in called:
        fn = fns.get(name)
        if fn is None:
            errors.append(f"{rel(abi_path)}: the relayer calls `{name}`, which the ABI lacks")
            continue
        if compiled is None:
            continue
        other = compiled_fns.get(name)
        if other is None:
            errors.append(f"{rel(compiled_path)}: `{name}` is not in the compiled contract")
        elif fn != other:
            errors.append(
                f"{rel(abi_path)}: `{name}` differs from {rel(compiled_path)}\n"
                f"    built in: {json.dumps(fn, sort_keys=True)}\n"
                f"    compiled: {json.dumps(other, sort_keys=True)}"
            )
    return errors


def source(path: pathlib.Path) -> str:
    return re.sub(r"//[^\n]*|/\*.*?\*/", "", path.read_text(), flags=re.S)


# Every sender function must be a plain getter or one of these public writes.
# Review any new write independently of how the contract spells its owner gate.
PUBLIC_WRITES = {
    "EthBeaconLightClient": {"submitUpdate", "submitRotate", "submitAncestry", "rePushAnchor"},
    "eccBridge": {"finalizeDeposit"},
    "ArbitrumBlockVerifier": {"proveBlock"},
}


def check_sender_function(contract: str, function: str) -> list[str]:
    text = source(EXCHANGE / f"{contract}.sol")
    matches = re.findall(
        rf"\bfunction\s+{function}\s*\([^()]*\)\s*([^{{;}}]*)\{{(.*?)^    \}}",
        text, re.S | re.M,
    )
    if len(matches) != 1:
        return [f"{contract}: cannot identify a unique definition of {function}"]
    modifiers, body = matches[0]
    expected = "public" if function in PUBLIC_WRITES[contract] else r"external\s+(?:view|pure)\s+returns\s*\((?:[^()]|\([^()]*\))*\)"
    if not re.fullmatch(expected, modifiers.strip()) or re.search(r"\bmsg\s*\.\s*pubkey\b", body):
        return [f"{contract}.{function}: unexpected sender modifiers or inline signer check"]
    return []


def check_sender_abis() -> list[str]:
    """Derive privileged entry points from both contracts, including multiline declarations."""
    errors = []
    privileged = set()
    for contract in ["eccBridge", "EthBeaconLightClient"]:
        text = source(EXCHANGE / f"{contract}.sol")
        names = re.findall(r"\bfunction\s+(\w+)\s*\([^;{}]*?\bonlyOwnerPubkey\b", text)
        uses = re.sub(r"\bmodifier\s+onlyOwnerPubkey\b", "", text)
        if not names or len(names) != len(re.findall(r"\bonlyOwnerPubkey\b", uses)):
            errors.append(f"{contract}: cannot identify every onlyOwnerPubkey function")
        privileged.update(names)

    for path, name, contract in [
        (ABI_RS, "light_client_abi", "EthBeaconLightClient"),
        (ABI_RS, "bridge_abi", "eccBridge"),
        (ABI_RS, "arbitrum_verifier_abi", "ArbitrumBlockVerifier"),
        (DEPOSIT_RS, "deposit_client_abi", "eccBridge"),
    ]:
        body = re.search(rf"\bfn {name}\(\).*?\n\}}", source(path), re.S)
        allowed = body and re.search(
            r'\bsender_abi\([^;]*?&\[((?:\s*"\w+"\s*,?)+)\s*\]\s*,?\s*\)\s*\}$',
            body.group(), re.S,
        )
        if not allowed:
            errors.append(f"{rel(path)}: cannot read the sender_abi allowlist in {name}")
            continue
        for function in re.findall(r'"(\w+)"', allowed[1]):
            if function in privileged:
                errors.append(f"{name} permits owner call {function}")
                continue
            # The deposit client adds the light client's getConfig to the bridge ABI.
            origin = "EthBeaconLightClient" if path == DEPOSIT_RS and function == "getConfig" else contract
            errors.extend(check_sender_function(origin, function))
    return errors


def check_beacon_chains() -> list[str]:
    contract = source(EXCHANGE / "EthBeaconLightClient.sol")
    genesis = re.search(r"\bfunction _beaconGenesisTime\(.*?\n    \}", contract, re.S)
    deploy = re.search(r"\bfunction deployLightClient\(.*?\n    \}", source(EXCHANGE / "eccBridge.sol"), re.S)
    guard = deploy and re.search(
        r"require\(\s*((?:l1ChainId\s*==\s*[\d_]+\s*(?:\|\|\s*)?)+),\s*ERR_NOT_LIGHT_CLIENT_CHAIN\s*\)",
        deploy.group(),
    )
    chains = re.search(r"\bBEACON_CHAIN_IDS: [^=]+=\s*\[([\d_,\s]+)\]", source(BRIDGE_RS))
    host = re.search(r"\bBEACON_CHAINS\s*=\s*\{([\d_,\s]+)\}", source(REPO / "docker/check-an-keys.py"))
    if not all((genesis, guard, chains, host)):
        return ["cannot compare beacon chains across the contracts and sender checks"]
    expected = sorted(map(int, re.findall(r"\bchainId\s*==\s*([\d_]+)", genesis.group())))
    for name, ids in [
        ("deployLightClient", re.findall(r"==\s*([\d_]+)", guard[1])),
        ("BEACON_CHAIN_IDS", re.findall(r"[\d_]+", chains[1])),
        ("BEACON_CHAINS", re.findall(r"[\d_]+", host[1])),
    ]:
        actual = sorted(map(int, ids))
        if not expected or actual != expected:
            return [f"{name} {actual} must match _beaconGenesisTime {expected}"]
    return []


def check_deposit_l2s() -> list[str]:
    """The host key audit asks the bridge for the parent of every L2 in deposit-chain-ids."""
    ids = dict(re.findall(r"\bconst CHAIN_ID_(\w+): u64 = ([\d_]+);", source(CHAIN_IDS_RS)))
    ids.pop("SEPOLIA", None)
    host = re.search(r"\bDEPOSIT_L2S\s*=\s*\(([\d_,\s]+)\)", source(REPO / "docker/check-an-keys.py"))
    if not ids or not host:
        return ["cannot compare DEPOSIT_L2S with deposit-chain-ids"]
    expected, actual = sorted(map(int, ids.values())), sorted(map(int, re.findall(r"[\d_]+", host[1])))
    return [] if actual == expected else [f"DEPOSIT_L2S {actual} must match deposit-chain-ids {expected}"]


def main() -> int:
    errors = [e for abi, compiled, called in BUILT_IN for e in check(abi, compiled, called)]
    errors.extend(check_sender_abis())
    errors.extend(check_beacon_chains())
    errors.extend(check_deposit_l2s())
    included = included_files()
    expected = {abi.resolve() for abi, _, _ in BUILT_IN}
    for missing in sorted(expected - included):
        errors.append(f"{rel(ABI_RS)} does not build in {rel(missing)}")
    for extra in sorted(included - expected):
        errors.append(f"{rel(ABI_RS)} builds in {rel(extra)}, which this check does not cover")
    for e in errors:
        print(e, file=sys.stderr)
    if errors:
        return 1
    print(f"{len(BUILT_IN)} built-in relayer ABIs hold every function the relayer calls")
    print("All four sender ABIs exclude owner calls and the chain ID lists agree")
    return 0


if __name__ == "__main__":
    sys.exit(main())
