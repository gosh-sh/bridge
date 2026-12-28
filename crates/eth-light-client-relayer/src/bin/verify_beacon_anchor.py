"""Validate manual light-client writes against two independent beacon providers."""

import argparse
import base64
import hashlib
from http.client import HTTPException
import ipaddress
import json
import re
import subprocess
import sys
import time
from urllib.parse import unquote, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener


SLOTS_PER_PERIOD = 8192
GRACE_SLOTS = 600
GENESIS_TIME = {1: 1606824023, 11155111: 1655733600, 560048: 1742213400}
# Network metadata: github.com/eth-clients/{mainnet,sepolia,hoodi}.
GENESIS_VALIDATORS_ROOT = {
    1: "0x4b363db94e286120d76eb905340fdd4e54bfe9f06bf33ff6cf5ad27f511bfe95",
    11155111: "0xd8ea171f3c94aea21ebc42a1ed61052acf3f9209c00e4efbaaddac09ed9b8078",
    560048: "0x212f13fc4df078b6cb7db228f1c8307566dcecf900867401a92023d7ba99cb5f",
}
SLOTS_PER_EPOCH = 32
FAR_FUTURE_EPOCH = 2**64 - 1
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
    require(header_root(header) == pinned_root, "committee bootstrap does not match the selected beacon root")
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
    require(node == hex_bytes(header["state_root"], 32), "sync committee branch does not match the selected state root")
    return b"".join(pubkeys) + aggregate


def finalized_header(fetch, block_root):
    reply = fetch("/eth/v1/beacon/headers/" + hex_word(block_root))
    require(reply.get("finalized") is True and reply.get("execution_optimistic") is False
            and reply["data"]["canonical"] is True, "checkpoint is not finalized and execution-validated")
    beacon = reply["data"]["header"]["message"]
    require(root(reply["data"]["root"]) == block_root and header_root(beacon) == block_root,
            "finalized header does not match the selected block")
    return beacon


def verify_checkpoint(fetch, bootstrap, checkpoint):
    block_root = root(checkpoint["beaconRoot"])
    beacon = finalized_header(fetch, block_root)
    require(uint64(beacon["slot"]) == uint64(checkpoint["slot"]), "checkpoint slot does not match the selected block")
    if header_root(bootstrap["data"]["header"]["beacon"]) != block_root:
        bootstrap = fetch("/eth/v1/beacon/light_client/bootstrap/" + hex_word(block_root))
    header = bootstrap["data"]["header"]
    require(header_root(header["beacon"]) == block_root, "checkpoint bootstrap root mismatch")
    require(bootstrap["version"] in ("capella", "deneb", "electra", "fulu", "gloas"),
            "unsupported checkpoint execution format")
    execution_hash = (header["execution_block_hash"] if bootstrap["version"] == "gloas"
                      else header["execution"]["block_hash"])
    # Both providers must report the proposed execution hash for this exact block.
    require(root(execution_hash) == root(checkpoint["executionBlockHash"]), "checkpoint execution hash mismatch")


def verify_network(fetch, network, genesis_root, genesis_time):
    genesis = fetch("/eth/v1/beacon/genesis")["data"]
    config = fetch("/eth/v1/config/spec")["data"]
    require(root(genesis["genesis_validators_root"]) == genesis_root
            and uint64(genesis["genesis_time"]) == genesis_time
            and uint64(config["DEPOSIT_CHAIN_ID"]) == network, "beacon provider is on the wrong network")


def known_network(peers):
    require(len(peers) == 2, "two independent beacon providers are required")
    network = uint64(peers[0]("/eth/v1/config/spec")["data"]["DEPOSIT_CHAIN_ID"])
    require(network in GENESIS_TIME, "unsupported beacon chain id")
    genesis_root = root(GENESIS_VALIDATORS_ROOT[network])
    for fetch in peers:
        verify_network(fetch, network, genesis_root, GENESIS_TIME[network])
    return network


def scheduled_forks(config):
    """First slot of each fork the provider has an epoch for, and its version."""
    require(uint64(config["SLOTS_PER_EPOCH"]) == SLOTS_PER_EPOCH, "unexpected SLOTS_PER_EPOCH")
    forks = {}
    for key in config:
        name = re.fullmatch(r"(\w+)_FORK_VERSION", key)
        if name is None:
            continue
        name = name.group(1)
        epoch = 0 if name == "GENESIS" else uint64(config.get(name + "_FORK_EPOCH", FAR_FUTURE_EPOCH))
        if epoch == FAR_FUTURE_EPOCH:
            continue
        version = int.from_bytes(hex_bytes(config[key], 4), "big")
        # Forks of the same epoch: only the last of them is ever signed under.
        forks[epoch * SLOTS_PER_EPOCH] = max(version, forks.get(epoch * SLOTS_PER_EPOCH, 0))
    require(0 in forks, "beacon provider reports no genesis fork version")
    slots = sorted(forks)
    versions = [forks[slot] for slot in slots]
    require(versions == sorted(set(versions)), "fork versions do not grow with their epochs")
    return slots, versions


def fork_schedule(peers):
    network = known_network(peers)
    first, second = (scheduled_forks(fetch("/eth/v1/config/spec")["data"]) for fetch in peers)
    require(first == second, "beacon providers disagree about the fork schedule")
    return {"chainId": network, "forkSlots": first[0], "forkVersions": first[1]}


def committee_block(fetch, period):
    # Choose one block with the first provider; the second must corroborate it.
    reply = fetch("/eth/v1/beacon/headers/finalized")
    beacon = reply["data"]["header"]["message"]
    if uint64(beacon["slot"]) // SLOTS_PER_PERIOD != period:
        # During the previous-period grace window, use the last slot of that
        # period. An unavailable/skipped block fails closed; no other root is used.
        reply = fetch("/eth/v1/beacon/headers/" + str((period + 1) * SLOTS_PER_PERIOD - 1))
    block_root = root(reply["data"]["root"])
    require(header_root(reply["data"]["header"]["message"]) == block_root,
            "selected committee header root mismatch")
    return block_root


def verify(expected, peers, commitment, now):
    network = known_network(peers)
    genesis_time = GENESIS_TIME[network]
    require(now >= genesis_time, "system clock precedes beacon genesis")
    slot_now = (now - genesis_time) // 12
    period_now = slot_now // SLOTS_PER_PERIOD
    period = uint64(expected["period"])
    checkpoint = None
    proposed = expected.get("checkpoint")
    if proposed is not None:
        checkpoint = {
            "beaconRoot": hex_word(proposed_word(proposed["finalizedBeaconRoot"])),
            "slot": uint64(proposed["finalizedSlot"]),
            "executionBlockHash": hex_word(proposed_word(proposed["executionBlockHash"])),
        }
        slot = checkpoint["slot"]
        require(period == period_now and 0 < slot <= slot_now and slot_now - slot <= GRACE_SLOTS,
                "checkpoint or committee period is outside the recovery window")
    else:
        require(period == period_now or (period + 1 == period_now and slot_now % SLOTS_PER_PERIOD < GRACE_SLOTS),
                "committee signing period is stale or in the future")
        attested = uint64(expected["attestedSlot"])
        attested_period, offset = divmod(attested, SLOTS_PER_PERIOD)
        require(period == attested_period or (period == attested_period + 1 and offset >= SLOTS_PER_PERIOD - 32),
                "requested signing period is inconsistent with the bundle")

    expected_commitment = proposed_word(expected["commitment"])
    committee_root = committee_block(peers[0], period)
    materials = []
    fork = None
    for fetch in peers:
        finalized_header(fetch, committee_root)
        bootstrap = fetch("/eth/v1/beacon/light_client/bootstrap/" + hex_word(committee_root))
        if fork is None:
            fork = bootstrap["version"]
        committee = {"beaconRoot": hex_word(committee_root), "fork": fork}
        materials.append(verify_committee(bootstrap, committee, period, slot_now))
        if checkpoint is not None:
            verify_checkpoint(fetch, bootstrap, checkpoint)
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
    parser.add_argument("--beacon-url")
    parser.add_argument("--independent-beacon-url")
    parser.add_argument("--request-stdin", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--step-prover-bin")
    parser.add_argument("--fork-schedule", action="store_true",
                        help="print the fork schedule both providers report")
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

        peers = [remote(beacon), remote(independent)]
        if args.fork_schedule:
            print(json.dumps(fork_schedule(peers)))
            return 0
        require(args.step_prover_bin is not None, "--step-prover-bin is required")

        def commitment(material):
            result = subprocess.run([args.step_prover_bin, "--committee-commitment"], input=material,
                                    capture_output=True, timeout=30, check=False)
            require(result.returncode == 0, "trusted step prover could not compute the committee commitment")
            return root(result.stdout.decode("ascii").strip())

        print(verify(proposal, peers, commitment, int(time.time())))
    except (ValueError, KeyError, TypeError, OSError, HTTPException, subprocess.TimeoutExpired) as error:
        # URL and OS exceptions can carry operator configuration. Keep them out of logs.
        reason = str(error) if isinstance(error, (ValueError, KeyError, TypeError)) else "could not read provider or prover"
        print(f"beacon verification failed: {reason}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
