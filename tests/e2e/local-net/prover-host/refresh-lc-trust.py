#!/usr/bin/env python3
"""Refresh a public CI pin from an operator-approved, independently trusted beacon node.

Install beside ci-entry on the trusted dispatcher host. Never execute the candidate
checkout's copy to establish its own trust input.
"""

import json
import ipaddress
import os
from pathlib import Path
import re
import sys
import tempfile
import time
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener


CHAIN = 11155111
GENESIS = 1655733600
PERIOD_SLOTS = 8192
FORKS = {"altair", "bellatrix", "capella", "deneb", "electra", "fulu", "gloas"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def word(value):
    require(isinstance(value, str) and re.fullmatch(r"0x[0-9a-fA-F]{64}", value) and int(value, 16),
            "expected a nonzero public beacon root")
    return value.lower()


def public_endpoint(value):
    require(isinstance(value, str) and value.isascii() and not re.search(r"[\x00-\x20\x7f]", value),
            "CI beacon endpoints must be public HTTPS origins")
    try:
        url = urlsplit(value)
        _port = url.port
    except ValueError:
        raise ValueError("CI beacon endpoints must be public HTTPS origins") from None
    require(url.scheme == "https" and url.hostname and url.username is None and url.password is None
            and url.path in ("", "/") and not url.query and not url.fragment,
            "CI beacon endpoints must be credential-free HTTPS origins")
    host = url.hostname
    require("%" not in host, "CI beacon endpoints must use canonical public hostnames")
    if ":" in host:
        ipaddress.ip_address(host)
    else:
        require(re.fullmatch(r"[a-zA-Z0-9._-]+", host) is not None, "invalid public beacon host")
    return value.rstrip("/")


def profile(value):
    require(isinstance(value, dict) and set(value) == {
        "chainId", "genesisValidatorsRoot", "trustedBeaconUrl", "independentBeaconUrl"},
        "expected the operator's public CI trust profile")
    require(type(value["chainId"]) is int and value["chainId"] == CHAIN, "CI follows Sepolia")
    return {"chainId": CHAIN, "genesisValidatorsRoot": word(value["genesisValidatorsRoot"]),
            "trustedBeaconUrl": public_endpoint(value["trustedBeaconUrl"]),
            "independentBeaconUrl": public_endpoint(value["independentBeaconUrl"])}


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def reader(endpoint):
    opener = build_opener(NoRedirect())

    def fetch(path):
        with opener.open(Request(endpoint + path, headers={"Accept": "application/json"}), timeout=20) as response:
            raw = response.read(1024 * 1024 + 1)
        require(len(raw) <= 1024 * 1024, "oversized trusted beacon response")
        return json.loads(raw)
    return fetch


class AwaitFinality(Exception):
    pass


def refresh(config, fetch, now, proposal_slot=None):
    genesis = fetch("/eth/v1/beacon/genesis")["data"]
    network = fetch("/eth/v1/config/spec")["data"]
    require(word(genesis["genesis_validators_root"]) == config["genesisValidatorsRoot"]
            and int(genesis["genesis_time"]) == GENESIS and int(network["DEPOSIT_CHAIN_ID"]) == CHAIN,
            "trusted beacon source is on the wrong network")
    now_slot = int(now - GENESIS) // 12
    requested_period = now_slot // PERIOD_SLOTS
    header_path = "/eth/v1/beacon/headers/finalized"
    if proposal_slot is not None:
        require(type(proposal_slot) is int and 0 < proposal_slot <= now_slot,
                "invalid proposal slot selector")
        requested_period = proposal_slot // PERIOD_SLOTS
        require(requested_period == now_slot // PERIOD_SLOTS or
                (requested_period + 1 == now_slot // PERIOD_SLOTS and now_slot % PERIOD_SLOTS < 600),
                "proposal is outside the owner signing window")
        # A candidate may select a public finalized header, never its root or
        # authority. Authenticate that header through the approved source.
        if requested_period != now_slot // PERIOD_SLOTS:
            header_path = "/eth/v1/beacon/headers/" + str(proposal_slot)
    header = fetch(header_path)
    require(header.get("finalized") is True and header.get("execution_optimistic") is False
            and header["data"]["canonical"] is True, "trusted beacon source has no execution-validated finality")
    block_root = word(header["data"]["root"])
    slot = int(header["data"]["header"]["message"]["slot"])
    require(0 < slot <= now_slot, "trusted finalized slot is in the future or invalid")
    if slot // PERIOD_SLOTS != requested_period:
        raise AwaitFinality()
    if header_path != "/eth/v1/beacon/headers/finalized":
        require(slot == proposal_slot, "trusted header does not match the proposal selector")
    bootstrap = fetch("/eth/v1/beacon/light_client/bootstrap/" + block_root)
    require(bootstrap["version"] in FORKS and int(bootstrap["data"]["header"]["beacon"]["slot"]) == slot,
            "trusted bootstrap does not match finalized header")
    # Only public, strictly typed fields reach a candidate job. The operator's
    # source selection and any unexpected profile fields never do.
    return {"anchor": {"chainId": CHAIN, "genesisValidatorsRoot": config["genesisValidatorsRoot"],
                       "committee": {"beaconRoot": block_root, "fork": bootstrap["version"]}},
            "independentBeaconUrl": config["independentBeaconUrl"]}


def main(source, target, bundle_inputs=None):
    try:
        config = profile(json.loads(Path(source).read_text()))
        proposal_slot = None
        if bundle_inputs is not None:
            with Path(bundle_inputs).open("rb") as bundle:
                slot_word = bundle.read(32)
            require(len(slot_word) == 32, "missing proposal slot word")
            proposal_slot = int.from_bytes(slot_word, "little")
            require(proposal_slot < 2**64, "invalid proposal slot word")
            selected = json.loads(Path(bundle_inputs).with_name("finality_update.json").read_text())
            selected = selected.get("data", selected)
            require(int(selected["attested_header"]["beacon"]["slot"]) == proposal_slot,
                    "public witness differs from bundle slot")
            signature_slot = int(selected["signature_slot"])
            require(proposal_slot < signature_slot < 2**64, "invalid signature slot selector")
            proposal_slot = signature_slot
        fetch = reader(config["trustedBeaconUrl"])
        deadline = time.monotonic() + 900
        while True:
            try:
                result = refresh(config, fetch, time.time(), proposal_slot)
                break
            except AwaitFinality:
                require(time.monotonic() < deadline, "trusted source did not finalize the current signing period")
                time.sleep(5)
        fd, temporary = tempfile.mkstemp(prefix=".lc-public-", dir=Path(target).parent)
        try:
            with os.fdopen(fd, "w") as output:
                json.dump(result, output)
                output.write("\n")
            os.replace(temporary, target)
        finally:
            Path(temporary).unlink(missing_ok=True)
        return 0
    except Exception:
        # Neither raw operator data nor transport exception text belongs in CI logs.
        print("CI beacon trust refresh failed; check the approved source and public profile on the trusted host",
              file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
