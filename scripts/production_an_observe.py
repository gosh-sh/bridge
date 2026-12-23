#!/usr/bin/env python3
"""Read public node state; never sign, send messages, or infer network finality."""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request

from production_an_evidence import InvalidEvidence, digest, number, object_fields, records, require, text, unique_pairs


def source_url(url):
    parsed = urllib.parse.urlsplit(url)
    require(parsed.scheme in ("http", "https") and parsed.hostname
            and parsed.username is None and parsed.password is None and not parsed.fragment,
            "invalid state source URL")
    return parsed


def source_origin(parsed):
    port = parsed.port
    if port is None:
        port = 443 if parsed.scheme == "https" else 80
    return parsed.scheme, parsed.hostname, port


class StateRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, message, headers, new_url):
        previous = source_url(request.full_url)
        target = source_url(new_url)
        require(not (previous.scheme == "https" and target.scheme == "http"),
                "state source redirect would downgrade HTTPS")
        require(source_origin(previous) == source_origin(target),
                "state source redirect would change the approved origin")
        return super().redirect_request(request, fp, code, message, headers, new_url)


def http_json(url, payload=None):
    source_url(url)
    try:
        request = urllib.request.Request(url, headers={"Accept": "application/json", "Content-Type": "application/json"},
                                         data=None if payload is None else json.dumps(payload).encode())
        with urllib.request.build_opener(StateRedirect()).open(request, timeout=30) as reply:
            raw = reply.read()
        return json.loads(raw, object_pairs_hook=unique_pairs), raw
    except (OSError, ValueError):
        raise InvalidEvidence("state source unavailable or invalid JSON") from None


def endpoint(base, route, query=None):
    text(base, "AN_NODE_URL or account node_url")
    parsed = urllib.parse.urlsplit(base)
    require(not parsed.query and not parsed.fragment, "node base URL must not contain a query or fragment")
    return base.rstrip("/") + route + ("?" + urllib.parse.urlencode(query) if query else "")


def codec_json(codec, arguments, directory):
    try:
        result = subprocess.run([codec, "-j", *arguments], cwd=directory,
                                env={"PATH": os.defpath}, capture_output=True, check=True)
        decoded = json.loads(result.stdout, object_pairs_hook=unique_pairs)
    except (OSError, ValueError, subprocess.CalledProcessError):
        raise InvalidEvidence("read-only TVM account decoder failed") from None
    require(isinstance(decoded, dict) and "Error" not in decoded, "invalid TVM account decoder output")
    return decoded


def owner_hex(value, encoding):
    require(encoding in ("hex", "uint256"), "unknown owner key encoding")
    require(type(value) is int or isinstance(value, str), "missing decoded owner key")
    if isinstance(value, str):
        value = int(value.removeprefix("0x"), 16 if encoding == "hex" or value.startswith("0x") else 10)
    require(0 <= value < 2**256, "decoded owner key exceeds uint256")
    return f"{value:064x}"


def check_network(approval, approval_path, codec_name="tvm-cli", output_root=None):
    state = approval["state"]
    plan = approval.get("network_reads")
    object_fields(plan, ("accounts", "block_keepers", "supply_export", "evm"), "network_reads")
    account_sources = records(plan["accounts"], ("address", "dapp_id", "node_url", "abi_file", "abi_sha256",
                                                "owner_field", "owner_encoding"),
                              ("address", "dapp_id"), "network account sources")
    bk_sources = records(plan["block_keepers"], ("public_key", "node_url"), ("public_key",), "network BK sources")
    expected_accounts = {(a["address"], a["dapp_id"]): a for a in state["accounts"]}
    require({(a["address"], a["dapp_id"]) for a in account_sources} == set(expected_accounts),
            "network account sources do not cover the approved inventory")
    expected_bks = {b["public_key"]: b for b in state["block_keepers"]}
    require({b["public_key"] for b in bk_sources} == set(expected_bks), "network BK sources are incomplete")
    codec = shutil.which(codec_name)
    require(codec is not None, "read-only TVM CLI is required for network account decoding")
    codec = str(Path(codec).resolve())
    plan_root = Path(approval_path).resolve().parent
    # Public source bytes are retained outside the checkout for operator review,
    # including a partial failed observation. Never overwrite an earlier run.
    output = Path(tempfile.mkdtemp(prefix="bridge-an-observations-", dir=output_root))
    observed = {"accounts": [], "block_keepers": [], "supply": None, "evm": None}
    try:
        object_fields(plan["evm"], ("chain_id",), "EVM target")
        chain_id = plan["evm"]["chain_id"]
        number(chain_id, "expected EVM chain ID")
        require(chain_id > 0, "expected EVM chain ID must be positive")
        rpc_url = os.environ.get("EVM_RPC_URL")
        text(rpc_url, "EVM_RPC_URL")
        reply, _ = http_json(rpc_url, {"jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": []})
        require(isinstance(reply, dict) and reply.get("jsonrpc") == "2.0"
                and type(reply.get("id")) is int and reply["id"] == 1 and reply.get("error") is None,
                "invalid EVM chain ID response")
        result = reply.get("result")
        require(isinstance(result, str) and re.fullmatch(r"0x[0-9a-fA-F]+", result), "missing EVM chain ID")
        require(int(result, 16) == chain_id, "EVM RPC endpoint serves a different chain")
        # Never retain the RPC URL or untrusted provider error/extra fields:
        # credentialed RPC paths can be supplied through the environment.
        observed["evm"] = {"chain_id": chain_id}
        (output / "evm-chain.json").write_text(json.dumps({"chain_id": chain_id}) + "\n")
        for index, source in enumerate(account_sources):
            expected = expected_accounts[(source["address"], source["dapp_id"])]
            abi = (plan_root / source["abi_file"]).resolve()
            digest(source["abi_sha256"], "account ABI digest")
            require(abi.is_file(), "account ABI missing or changed")
            abi_bytes = abi.read_bytes()
            require(hashlib.sha256(abi_bytes).hexdigest() == source["abi_sha256"], "account ABI missing or changed")
            sealed_abi = output / f"account-{index}.abi.json"
            sealed_abi.write_bytes(abi_bytes)
            query = {"account_id": source["address"].split(":", 1)[1], "dapp_id": source["dapp_id"]}
            node_url = os.environ.get("AN_NODE_URL") if source["node_url"] is None else source["node_url"]
            response, raw = http_json(endpoint(node_url, "/v2/account", query))
            (output / f"account-{index}.json").write_bytes(raw)
            require(response.get("account_id") == query["account_id"] and response.get("dapp_id") == query["dapp_id"],
                    "node returned a different account route")
            number(response.get("state_timestamp"), "node account state timestamp")
            boc = output / f"account-{index}.boc"
            try:
                boc.write_bytes(base64.b64decode(response["boc"], validate=True))
            except (KeyError, ValueError):
                raise InvalidEvidence("node returned invalid account BOC") from None
            tvc = output / f"account-{index}.tvc"
            account = codec_json(codec, ["account", "--boc", str(boc), "--dumptvc", str(tvc)], output)
            require(account.get("address") == source["address"], "BOC account identity mismatch")
            require(account.get("code_hash") == expected["code_hash"], "network account code hash mismatch")
            fields = codec_json(codec, ["decode", "account", "data", "--tvc", str(tvc), "--abi", str(sealed_abi)], output)
            key = owner_hex(fields.get(source["owner_field"]), source["owner_encoding"])
            require(key == expected["owner_public_key"], "network account owner key mismatch")
            observed["accounts"].append({"address": source["address"], "dapp_id": source["dapp_id"],
                                         "code_hash": account["code_hash"], "owner_public_key": key,
                                         "state_timestamp": response["state_timestamp"]})
        for index, source in enumerate(bk_sources):
            response, raw = http_json(endpoint(source["node_url"], "/v2/version"))
            (output / f"bk-{index}.json").write_bytes(raw)
            version = response.get("version")
            text(version, "network BK version")
            require(version.removeprefix("v") == expected_bks[source["public_key"]]["version"].removeprefix("v"),
                    "network BK version mismatch")
            observed["block_keepers"].append({"public_key": source["public_key"], "build_information": response})
        export = plan["supply_export"]
        object_fields(export, ("url", "sha256"), "supply export source")
        digest(export["sha256"], "supply export digest")
        response, raw = http_json(export["url"])
        (output / "ecc3-export.json").write_bytes(raw)
        require(hashlib.sha256(raw).hexdigest() == export["sha256"], "network supply export changed")
        object_fields(response, ("network", "cut", "balances"), "network supply export")
        canonical = lambda value: json.dumps(value, sort_keys=True, allow_nan=False, separators=(",", ":"))
        require(canonical(response["network"]) == canonical(state["network"])
                and canonical(response["cut"]) == canonical(state["cut"]),
                "network supply export belongs to a different cut or network")
        balances = records(response["balances"], ("address", "dapp_id", "ecc3"),
                           ("address", "dapp_id"), "network ECC3 balances", empty=True)
        total = 0
        accumulator = 0
        accumulator_ids = {identity for identity, account in expected_accounts.items() if account["kind"] == "accumulator"}
        for balance in balances:
            require(re.fullmatch(r"-?\d+:[0-9a-f]{64}", balance["address"]), "invalid supply export account address")
            digest(balance["dapp_id"], "supply export dApp")
            number(balance["ecc3"], "network ECC3 balance")
            total += balance["ecc3"]
            if (balance["address"], balance["dapp_id"]) in accumulator_ids:
                accumulator += balance["ecc3"]
        require(total == state["supply"]["total_ecc3"] and accumulator == state["supply"]["accumulator_ecc3"],
                "network ECC3 supply or accumulator balance mismatch")
        observed["supply"] = {"total_ecc3": total, "accumulator_ecc3": accumulator}
        (output / "observed.json").write_text(json.dumps(observed, indent=2) + "\n")
        return output
    except Exception:
        print(f"AN network observations retained at {output}", file=sys.stderr)
        raise
