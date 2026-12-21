#!/usr/bin/env python3
"""Fetch a public CI pin from an operator-approved beacon authority.

Install this file and verify_beacon_anchor.py together in the dispatcher's bin/.
Never import a checker or read a bundle from the candidate checkout on the host.
"""

import json
import os
from pathlib import Path
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify_beacon_anchor import fields, preflight_anchor, provider_host, provider_url, remote, require, root


def public_endpoint(value):
    url = provider_url(value)
    require(url.scheme == "https" and url.username is None and url.password is None
            and url.path in ("", "/"), "expected a public HTTPS beacon origin")
    return value


def refresh(profile, now, transport=remote):
    fields(profile, "chainId", "genesisValidatorsRoot", "trustedBeaconUrl", "independentBeaconUrl")
    require(type(profile["chainId"]) is int and profile["chainId"] == 11155111, "expected Sepolia")
    root(profile["genesisValidatorsRoot"])
    trusted = public_endpoint(profile["trustedBeaconUrl"])
    independent = public_endpoint(profile["independentBeaconUrl"])
    require(provider_host(trusted) != provider_host(independent), "independent beacon hosts are required")
    authority, peer = transport(trusted), transport(independent)
    # HTTPS authenticates the authority explicitly approved in the operator profile.
    # Agreement of arbitrary peers alone does not establish a new trust root.
    latest = authority("/eth/v1/beacon/headers/finalized")
    beacon_root = "0x" + root(latest["data"]["root"]).hex()
    bootstrap = authority("/eth/v1/beacon/light_client/bootstrap/" + beacon_root)
    anchor = {"chainId": profile["chainId"], "genesisValidatorsRoot": profile["genesisValidatorsRoot"],
              "committee": {"beaconRoot": beacon_root, "fork": bootstrap["version"]}}
    period = preflight_anchor(anchor, [authority, peer], now)
    return {"anchor": anchor, "independentBeaconUrl": independent}, period


def main(argv):
    temporary = None
    try:
        require(len(argv) in (1, 2), "expected operator profile and optional snapshot path")
        with Path(argv[0]).open("rb") as source:
            raw = source.read(65537)
        require(len(raw) <= 65536, "operator profile is too large")
        pin, period = refresh(json.loads(raw), int(time.time()))
        if len(argv) == 2:
            destination = Path(argv[1])
            with tempfile.NamedTemporaryFile(mode="w", dir=destination.parent, prefix=".lc-pin-",
                                             delete=False) as output:
                temporary = Path(output.name)
                json.dump(pin, output)
                output.write("\n")
            os.replace(temporary, destination)
            temporary = None
    except Exception:
        sys.exit("beacon pin refresh failed: check the approved source profile, provider availability and current-period finality")
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    print(f"Authenticated beacon pin for current period {period}")


if __name__ == "__main__":
    main(sys.argv[1:])
