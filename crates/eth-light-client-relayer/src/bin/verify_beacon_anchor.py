"""Validate manual light-client writes against an independently pinned anchor."""

import argparse
import base64
import hashlib
from http.client import HTTPException
import ipaddress
import json
from pathlib import Path
import re
import subprocess
import sys
import time
from urllib.parse import unquote, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener


SLOTS_PER_PERIOD = 8192
GRACE_SLOTS = 600
GENESIS_TIME = {1: 1606824023, 11155111: 1655733600, 560048: 1742213400}
COMMITTEE_INDEX = {"altair": 54, "bellatrix": 54, "capella": 54, "deneb": 54,
                   "electra": 86, "fulu": 86, "gloas": 2945}


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def fields(obj, *names):
    require(isinstance(obj, dict) and set(obj) == set(names), f"expected fields {', '.join(names)}")
    return obj


def uint64(value):
    if type(value) is str and re.fullmatch(r"[0-9]+", value):
        value = int(value)
    require(type(value) is int and 0 <= value < 2**64, "expected a uint64")
    return value


def hex_bytes(value, width):
    require(isinstance(value, str) and re.fullmatch(rf"0x[0-9A-Fa-f]{{{2 * width}}}", value),
            f"expected {width} hex bytes")
    return bytes.fromhex(value[2:])


def root(value):
    result = hex_bytes(value, 32)
    require(any(result), "expected a nonzero root or commitment")
    return result


def proposed_word(value):
    # TVM ABI input already accepts uint256 decimal and 0x hex strings.
    require(isinstance(value, str) and re.fullmatch(r"(?:0x[0-9A-Fa-f]+|[0-9]+)", value),
            "expected a uint256 proposal word")
    number = int(value, 16 if value.startswith("0x") else 10)
    require(0 < number < 2**256, "expected a nonzero uint256 proposal word")
    return number.to_bytes(32, "big")


def hex_word(word):
    return "0x" + word.hex()


def pair(left, right):
    return hashlib.sha256(left + right).digest()


def merkleize(leaves):
    while len(leaves) > 1:
        leaves = [pair(leaves[i], leaves[i + 1]) for i in range(0, len(leaves), 2)]
    return leaves[0]


def header_root(header):
    leaves = [uint64(header[key]).to_bytes(32, "little") for key in ("slot", "proposer_index")]
    leaves += [hex_bytes(header[key], 32) for key in ("parent_root", "state_root", "body_root")]
    return merkleize(leaves + [bytes(32)] * 3)


def verify_committee(bootstrap, anchor, period, slot_now):
    pinned_root = root(anchor["beaconRoot"])
    fork = anchor["fork"]
    require(fork in COMMITTEE_INDEX and bootstrap["version"] == fork, "committee fork mismatch")
    data = bootstrap["data"]
    header = data["header"]["beacon"]
    require(header_root(header) == pinned_root, "committee bootstrap does not match the trusted beacon root")
    slot = uint64(header["slot"])
    require(0 < slot <= slot_now and slot // SLOTS_PER_PERIOD == period, "committee bootstrap is outside the requested period")
    committee = data["current_sync_committee"]
    require(isinstance(committee["pubkeys"], list) and len(committee["pubkeys"]) == 512,
            "expected 512 committee public keys")
    pubkeys = [hex_bytes(key, 48) for key in committee["pubkeys"]]
    aggregate = hex_bytes(committee["aggregate_pubkey"], 48)
    pubkey_roots = [pair(key[:32], key[32:] + bytes(16)) for key in pubkeys]
    node = pair(merkleize(pubkey_roots), pair(aggregate[:32], aggregate[32:] + bytes(16)))
    index = COMMITTEE_INDEX[fork]
    branch = data["current_sync_committee_branch"]
    require(isinstance(branch, list) and len(branch) == index.bit_length() - 1,
            "wrong sync committee branch length")
    for word in branch:
        sibling = hex_bytes(word, 32)
        node = pair(sibling, node) if index & 1 else pair(node, sibling)
        index >>= 1
    require(node == hex_bytes(header["state_root"], 32), "sync committee branch does not match the trusted state root")
    return b"".join(pubkeys) + aggregate


def finalized_header(fetch, block_root):
    reply = fetch("/eth/v1/beacon/headers/" + hex_word(block_root))
    require(reply.get("finalized") is True and reply.get("execution_optimistic") is False
            and reply["data"]["canonical"] is True, "checkpoint is not finalized and execution-validated")
    beacon = reply["data"]["header"]["message"]
    require(root(reply["data"]["root"]) == block_root and header_root(beacon) == block_root,
            "finalized header does not match the independent pin")
    return beacon


def verify_checkpoint(fetch, bootstrap, checkpoint):
    block_root = root(checkpoint["beaconRoot"])
    beacon = finalized_header(fetch, block_root)
    require(uint64(beacon["slot"]) == uint64(checkpoint["slot"]), "checkpoint slot does not match the independent pin")
    if header_root(bootstrap["data"]["header"]["beacon"]) != block_root:
        bootstrap = fetch("/eth/v1/beacon/light_client/bootstrap/" + hex_word(block_root))
    header = bootstrap["data"]["header"]
    require(header_root(header["beacon"]) == block_root, "checkpoint bootstrap root mismatch")
    require(bootstrap["version"] in ("capella", "deneb", "electra", "fulu", "gloas"),
            "unsupported checkpoint execution format")
    execution_hash = (header["execution_block_hash"] if bootstrap["version"] == "gloas"
                      else header["execution"]["block_hash"])
    # The independent anchor includes the execution hash and its association
    # with this root. The peer response only corroborates that pin.
    require(root(execution_hash) == root(checkpoint["executionBlockHash"]), "checkpoint execution hash mismatch")


def verify_network(fetch, network, genesis_root, genesis_time):
    genesis = fetch("/eth/v1/beacon/genesis")["data"]
    config = fetch("/eth/v1/config/spec")["data"]
    require(root(genesis["genesis_validators_root"]) == genesis_root
            and uint64(genesis["genesis_time"]) == genesis_time
            and uint64(config["DEPOSIT_CHAIN_ID"]) == network, "beacon provider is on the wrong network")


def preflight_anchor(anchor, peers, now):
    """Check the operator's current committee pin without a bundle, key or write."""
    fields(anchor, "chainId", "genesisValidatorsRoot", "committee")
    network = uint64(anchor["chainId"])
    require(network in GENESIS_TIME, "unsupported beacon chain id")
    genesis_time = GENESIS_TIME[network]
    genesis_root = root(anchor["genesisValidatorsRoot"])
    require(now >= genesis_time, "system clock precedes beacon genesis")
    slot_now = (now - genesis_time) // 12
    period = slot_now // SLOTS_PER_PERIOD
    committee = fields(anchor["committee"], "beaconRoot", "fork")
    committee_root = root(committee["beaconRoot"])
    require(len(peers) == 2, "two independent beacon providers are required")
    materials = []
    for fetch in peers:
        verify_network(fetch, network, genesis_root, genesis_time)
        bootstrap = fetch("/eth/v1/beacon/light_client/bootstrap/" + hex_word(committee_root))
        materials.append(verify_committee(bootstrap, committee, period, slot_now))
        finalized_header(fetch, committee_root)
    require(materials[0] == materials[1], "beacon providers disagree about the committee")
    return period


def verify(anchor, expected, peers, commitment, now):
    allowed = ("chainId", "genesisValidatorsRoot", "committee")
    fields(anchor, *(allowed + (("checkpoint",) if "checkpoint" in anchor else ())))
    network = uint64(anchor["chainId"])
    require(network in GENESIS_TIME, "unsupported beacon chain id")
    genesis_root = root(anchor["genesisValidatorsRoot"])
    genesis_time = GENESIS_TIME[network]
    require(now >= genesis_time, "system clock precedes beacon genesis")
    slot_now = (now - genesis_time) // 12
    period_now = slot_now // SLOTS_PER_PERIOD
    period = uint64(expected["period"])
    committee = fields(anchor["committee"], "beaconRoot", "fork")
    checkpoint = None
    proposed = expected.get("checkpoint")
    if proposed is not None:
        checkpoint = fields(anchor.get("checkpoint"), "beaconRoot", "slot", "executionBlockHash")
        slot = uint64(checkpoint["slot"])
        require(period == period_now and 0 < slot <= slot_now and slot_now - slot <= GRACE_SLOTS,
                "checkpoint or committee period is outside the recovery window")
        require(uint64(proposed["finalizedSlot"]) == slot
                and proposed_word(proposed["finalizedBeaconRoot"]) == root(checkpoint["beaconRoot"])
                and proposed_word(proposed["executionBlockHash"]) == root(checkpoint["executionBlockHash"]),
                "proposed checkpoint differs from the independent pin")
    else:
        require(period == period_now or (period + 1 == period_now and slot_now % SLOTS_PER_PERIOD < GRACE_SLOTS),
                "committee signing period is stale or in the future")
        attested = uint64(expected["attestedSlot"])
        attested_period, offset = divmod(attested, SLOTS_PER_PERIOD)
        require(period == attested_period or (period == attested_period + 1 and offset >= SLOTS_PER_PERIOD - 32),
                "requested signing period is inconsistent with the bundle")

    expected_commitment = proposed_word(expected["commitment"])
    materials = []
    require(len(peers) == 2, "two independent beacon providers are required")
    for fetch in peers:
        verify_network(fetch, network, genesis_root, genesis_time)
        committee_root = root(committee["beaconRoot"])
        bootstrap = fetch("/eth/v1/beacon/light_client/bootstrap/" + hex_word(committee_root))
        materials.append(verify_committee(bootstrap, committee, period, slot_now))
        if checkpoint is not None:
            verify_checkpoint(fetch, bootstrap, checkpoint)
        if checkpoint is None or committee_root != root(checkpoint["beaconRoot"]):
            finalized_header(fetch, committee_root)
    require(materials[0] == materials[1], "beacon providers disagree about the committee")
    require(commitment(materials[0]) == expected_commitment, "committee commitment differs from the proposed write")
    return network


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def remote(endpoint):
    url = provider_url(endpoint)
    try:
        opener = build_opener(NoRedirect())
    except (ValueError, TypeError, OSError, HTTPException):
        raise OSError("could not initialize beacon transport") from None
    headers = {"Accept": "application/json"}
    if url.username is not None:
        credentials = unquote(url.username) + ":" + unquote(url.password or "")
        headers["Authorization"] = "Basic " + base64.b64encode(credentials.encode()).decode("ascii")
    # Credentials belong in the header, never the request URL or an exception.
    address = url._replace(netloc=url.netloc.rsplit("@", 1)[-1]).geturl()

    def fetch(path):
        try:
            request = Request(address.rstrip("/") + path, headers=headers)
            with opener.open(request, timeout=20) as response:
                limit = 1024 * 1024
                raw = response.read(limit + 1)
        except (ValueError, TypeError, OSError, HTTPException):
            raise OSError("could not read beacon transport") from None
        require(len(raw) <= limit, f"oversized beacon response for {path}")
        return json.loads(raw)
    return fetch


def provider_url(endpoint):
    require(isinstance(endpoint, str) and endpoint.isascii()
            and not re.search(r"[\x00-\x20\x7f]", endpoint),
            "expected a percent-encoded beacon HTTP(S) base URL")
    try:
        url = urlsplit(endpoint)
        host, _port = url.hostname, url.port
    except ValueError:
        raise ValueError("expected a beacon HTTP(S) base URL") from None
    require(url.scheme in ("http", "https") and host and not url.query and not url.fragment,
            "expected a beacon HTTP(S) base URL")
    canonical = unquote(host).rstrip(".").lower()
    if ":" in canonical:
        require("%" not in host, "expected an IPv6 literal without encoded delimiters")
        try:
            ipaddress.ip_address(canonical)
        except ValueError:
            raise ValueError("expected a valid beacon provider host") from None
    else:
        require(re.fullmatch(r"[a-z0-9._-]+", canonical) is not None, "expected a valid beacon provider host")
    require(url.username is None or url.scheme == "https", "credentialed beacon URLs require HTTPS")
    return url


def provider_host(endpoint):
    host = unquote(provider_url(endpoint).hostname).rstrip(".").lower()
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        return host
    if isinstance(address, ipaddress.IPv6Address) and address.ipv4_mapped is not None:
        return str(address.ipv4_mapped)
    return address.compressed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trusted-anchor", type=Path, required=True)
    parser.add_argument("--beacon-url")
    parser.add_argument("--independent-beacon-url")
    parser.add_argument("--request-stdin", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--step-prover-bin", required=True)
    args = parser.parse_args()
    try:
        request = json.load(sys.stdin)
        if args.request_stdin:
            require(args.beacon_url is None and args.independent_beacon_url is None,
                    "stdin request cannot be combined with provider URL arguments")
            fields(request, "proposal", "beaconUrl", "independentBeaconUrl")
            proposal, beacon, independent = request["proposal"], request["beaconUrl"], request["independentBeaconUrl"]
        else:
            proposal, beacon, independent = request, args.beacon_url, args.independent_beacon_url
        require(provider_host(beacon) != provider_host(independent),
                "beacon providers must use distinct hosts")

        def commitment(material):
            result = subprocess.run([args.step_prover_bin, "--committee-commitment"], input=material,
                                    capture_output=True, timeout=30, check=False)
            require(result.returncode == 0, "trusted step prover could not compute the committee commitment")
            return root(result.stdout.decode("ascii").strip())

        print(verify(json.loads(args.trusted_anchor.read_text()), proposal,
                     [remote(beacon), remote(independent)], commitment, int(time.time())))
    except (ValueError, KeyError, TypeError, OSError, HTTPException, subprocess.TimeoutExpired) as error:
        # URL and OS exceptions can carry operator configuration. Keep them out of logs.
        reason = str(error) if isinstance(error, (ValueError, KeyError, TypeError)) else "could not read provider, anchor or prover"
        print(f"beacon anchor verification failed: {reason}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
