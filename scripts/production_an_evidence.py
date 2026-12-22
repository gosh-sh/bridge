#!/usr/bin/env python3
"""Validate operator-reviewed AN release evidence against independent approval.

This is an offline release gate, not a network collector or a finality verifier.
The two file digests must arrive through independent owner/reviewer channels.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import sys


class InvalidEvidence(ValueError):
    pass


def require(condition, message):
    if not condition:
        raise InvalidEvidence(message)


def object_fields(value, fields, label):
    require(isinstance(value, dict) and set(value) == set(fields),
            f"{label}: missing or unknown fields")


def text(value, label):
    require(isinstance(value, str) and bool(value.strip()), f"{label}: required text")


def number(value, label):
    require(type(value) is int and value >= 0, f"{label}: required nonnegative integer")


def digest(value, label):
    require(isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value),
            f"{label}: required lowercase SHA-256/256-bit identifier")


def records(value, fields, key, label, empty=False):
    require(isinstance(value, list) and (empty or bool(value)), f"{label}: required list")
    seen = set()
    for item in value:
        object_fields(item, fields, label)
        identity = tuple(item[k] for k in key)
        require(all(isinstance(x, str) and x for x in identity), f"{label}: invalid identity")
        require(identity not in seen, f"{label}: duplicate identity")
        seen.add(identity)
    return value


def unique_pairs(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, "JSON: duplicate key")
        result[key] = value
    return result


def load_pinned(path, pin):
    digest(pin, "file pin")
    data = Path(path).read_bytes()
    require(hashlib.sha256(data).hexdigest() == pin, "file digest differs from approved pin")
    return json.loads(data, object_pairs_hook=unique_pairs,
                      parse_constant=lambda _: require(False, "JSON: non-finite value"))


def validate_state(state, forbidden):
    object_fields(state, ("network", "cut", "accounts", "inventory", "supply", "protocol",
                          "block_keepers", "receipts"), "state")
    network = state["network"]
    object_fields(network, ("zerostate_id", "global_id"), "network")
    digest(network["zerostate_id"], "zerostate_id")
    require(type(network["global_id"]) is int, "global_id: required integer")
    for cut in records(state["cut"], ("thread", "block_id", "height", "seqno"),
                       ("thread",), "cut"):
        digest(cut["block_id"], "cut block_id")
        number(cut["height"], "cut height")
        number(cut["seqno"], "cut seqno")
    receipts = state["receipts"]
    require(isinstance(receipts, dict) and bool(receipts), "receipts: required mapping")
    for name, sha in receipts.items():
        text(name, "receipt name")
        digest(sha, "receipt digest")

    def receipt(name):
        require(isinstance(name, str) and name in receipts, "missing source receipt")

    identities = set()
    for a in records(state["accounts"], ("address", "dapp_id", "code_hash", "owner_public_key",
                                         "kind", "provenance_receipt"),
                     ("address", "dapp_id"), "accounts"):
        require(re.fullmatch(r"-?\d+:[0-9a-f]{64}", a["address"]), "invalid account address")
        digest(a["dapp_id"], "account dapp_id")
        digest(a["code_hash"], "account code_hash")
        digest(a["owner_public_key"], "account owner key")
        require(a["owner_public_key"] not in forbidden, "published fixture owner key")
        text(a["kind"], "account kind")
        require(a["kind"] != "giver", "giver in release inventory")
        if a["kind"] in ("accumulator", "tip3_root"):
            require(int(a["owner_public_key"], 16) != 0, "zero privileged owner key")
        receipt(a["provenance_receipt"])
        identities.add((a["address"], a["dapp_id"]))
    inventory = state["inventory"]
    object_fields(inventory, ("special_accounts", "premine_accounts", "upgradeable_accounts",
                              "roles", "legacy_tip3", "coverage_receipt"), "inventory")
    receipt(inventory["coverage_receipt"])
    for category in ("special_accounts", "premine_accounts", "upgradeable_accounts"):
        for a in records(inventory[category], ("address", "dapp_id"),
                         ("address", "dapp_id"), category, empty=category != "special_accounts"):
            require((a["address"], a["dapp_id"]) in identities, "inventory account missing from snapshot")
    for role in records(inventory["roles"], ("role", "public_identifier", "custody_receipt"),
                        ("role",), "roles"):
        text(role["public_identifier"], "role identifier")
        require(role["public_identifier"].lower().removeprefix("0x") not in forbidden,
                "published fixture role identifier")
        receipt(role["custody_receipt"])
    tip3 = inventory["legacy_tip3"]
    if tip3 is not None:
        object_fields(tip3, ("wallet_address", "root_address", "subscriber", "mint_disabled",
                            "circulating", "receipt"), "legacy_tip3")
        for field in ("wallet_address", "root_address", "subscriber"):
            value = tip3[field]
            match = re.fullmatch(r"-?\d+:([0-9a-f]{64})", value) if isinstance(value, str) else None
            require(match and int(match.group(1), 16) != 0, "invalid or zero legacy TIP-3 address")
        require(type(tip3["mint_disabled"]) is bool, "mint_disabled: required boolean")
        number(tip3["circulating"], "TIP-3 circulation")
        receipt(tip3["receipt"])
    supply = state["supply"]
    object_fields(supply, ("total_ecc3", "accumulator_ecc3", "exchange_cumulative_minted",
                           "inherited_supply_approval", "receipt"), "supply")
    for field in ("total_ecc3", "accumulator_ecc3", "exchange_cumulative_minted"):
        number(supply[field], field)
    require(supply["accumulator_ecc3"] <= supply["total_ecc3"], "inconsistent ECC3 supply")
    receipt(supply["receipt"])
    if supply["total_ecc3"]:
        receipt(supply["inherited_supply_approval"])
    else:
        require(supply["inherited_supply_approval"] is None, "unexpected inherited supply approval")
    protocol = state["protocol"]
    object_fields(protocol, ("version", "blockchain_config_hash", "block_gas_limit",
                             "tracked_ext_out_account_routings", "receipt"), "protocol")
    text(protocol["version"], "protocol version")
    digest(protocol["blockchain_config_hash"], "blockchain config hash")
    number(protocol["block_gas_limit"], "block gas limit")
    require(protocol["block_gas_limit"] > 0, "zero block gas limit")
    require(isinstance(protocol["tracked_ext_out_account_routings"], list), "missing routing configuration")
    receipt(protocol["receipt"])
    for bk in records(state["block_keepers"], ("public_key", "version", "binary_sha256",
                                             "build_recipe", "features", "config_sha256", "receipt"),
                      ("public_key",), "block_keepers"):
        digest(bk["public_key"], "BK key")
        require(bk["public_key"] not in forbidden, "published fixture BK key")
        match = re.fullmatch(r"v?(\d+)\.(\d+)\.(\d+)", bk["version"])
        require(match and tuple(map(int, match.groups())) >= (0, 19, 6), "BK version below v0.19.6")
        digest(bk["binary_sha256"], "BK binary")
        digest(bk["config_sha256"], "BK config")
        require(bk["build_recipe"] == "docker/all-bin.dockerfile", "unapproved BK build recipe")
        require(bk["features"] == [], "additional BK build features")
        receipt(bk["receipt"])


def validate(approval_path, approval_pin, evidence_path, evidence_pin):
    approval = load_pinned(approval_path, approval_pin)
    evidence = load_pinned(evidence_path, evidence_pin)
    object_fields(approval, ("schema_version", "approval_id", "known_public_identifiers", "state"), "approval")
    object_fields(evidence, ("schema_version", "review_id", "state", "files"), "evidence")
    require(type(approval["schema_version"]) is int and approval["schema_version"] == 1,
            "unsupported approval schema")
    require(type(evidence["schema_version"]) is int and evidence["schema_version"] == 1,
            "unsupported evidence schema")
    text(approval["approval_id"], "approval_id")
    text(evidence["review_id"], "review_id")
    forbidden = approval["known_public_identifiers"]
    require(isinstance(forbidden, list) and bool(forbidden), "missing public fixture identifier inventory")
    for identifier in forbidden:
        require(isinstance(identifier, str) and re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", identifier),
                "invalid public fixture identifier")
    validate_state(approval["state"], set(forbidden))
    validate_state(evidence["state"], set(forbidden))
    # JSON serialization also distinguishes booleans from integers.
    normalized = lambda x: json.dumps(x, sort_keys=True, separators=(",", ":"), ensure_ascii=True)
    require(normalized(approval["state"]) == normalized(evidence["state"]),
            "observed state differs from independently approved state")
    files = evidence["files"]
    require(isinstance(files, dict) and set(files) == set(evidence["state"]["receipts"]),
            "source evidence files incomplete")
    for name, sha in evidence["state"]["receipts"].items():
        text(files[name], "receipt file path")
        path = Path(evidence_path).resolve().parent / files[name]
        require(path.is_file() and hashlib.sha256(path.read_bytes()).hexdigest() == sha,
                "source evidence file missing or changed")
    return approval["approval_id"], evidence["review_id"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--approval", required=True)
    parser.add_argument("--approval-sha256", required=True)
    parser.add_argument("--evidence", required=True)
    parser.add_argument("--evidence-sha256", required=True)
    args = parser.parse_args()
    try:
        approval, review = validate(args.approval, args.approval_sha256,
                                    args.evidence, args.evidence_sha256)
    except (InvalidEvidence, OSError, ValueError, TypeError, KeyError) as error:
        print(f"AN evidence: FAIL: {error}", file=sys.stderr)
        return 1
    print(f"AN evidence: PASS (approval={approval}, review={review}); offline records only")
    return 0


if __name__ == "__main__":
    sys.exit(main())
