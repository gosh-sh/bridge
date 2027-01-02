"""
The Acki Nacki side of the Arbitrum Sepolia e2e (tests/e2e/local-net/arbitrum/), run on the
local-network host, where the tvm client reaches the nodes. Owner calls on the zerostate
bridge, and the reads the tests assert on. Each command prints KEY=VALUE lines on stdout;
logs go to stderr.

  bridge                    BRIDGE_ACTIVE, BRIDGE_VERSION
  verifier <l2> <parent> <rollup>
                            deployL2Verifier unless getL2Verifier already records one for
                            that parent (the bridge refuses the same code twice, 238), then
                            VERIFIER, VERIFIER_PARENT, VERIFIER_L2/L1/ROLLUP (its getConfig)
  trust <evm bridge> [nackl]
                            setTrustedL1Bridge(421614, bridge, true) and setEvmBridge(421614,
                            bridge), and with the run's NACKL token setBridgeToken(421614, it, 1):
                            TRUSTED=true|false, EVM_BRIDGE (0x-hex), NACKL_REGISTERED read back
  lightclient               deployLightClient(light-client owner pubkey, 11155111, 0, 0): the Sepolia light
                            client, its committee unset (lc-bootstrap sets it once); LC (as
                            dapp::account), LC_L1, LC_OWNER and the owner key path LC_KEYS
  lc <dapp::account>        the light client's state: LC_FINALIZED_SLOT, LC_UPDATES, LC_COMMITTEE,
                            LC_PERIOD, LC_OWNER_ROTATION, LC_GLOAS_SLOT, LC_GLOAS_SET
  disable-owner-anchors <chain>
                            disableOwnerAnchorsOn(chain); OWNER_ANCHORS read back
  owner-anchors <chain>     OWNER_ANCHORS=true|false (isOwnerAnchorsEnabled)
  msig [name]               deploy a multisig without USDC (the deposit brings it):
                            MSIG, MSIG_ACCOUNT, MSIG_KEYS (the keys file). A run that needs a
                            second one names it (lower-case letters and digits); the default
                            name is e2e
  sender-keys               generate a non-owner sender for the AN daemons
  relayer-wallet            deploy the wallet the deposit relayer finalizes from when an external
                            message cannot carry a deposit: an UpdateCustodianMultisigWallet_v2
                            of one custodian, from the files the relayer's own tests use:
                            WALLET (as dapp::account), WALLET_KEYS (the keys file),
                            WALLET_BALANCE
  balance <dapp::account>   BALANCE=<the account's balance>
  msig-funded <amount>      deploy a multisig and have the owner mint <amount> base units of
                            USDC to it with mintAndSendBridged for 421614, so the withdrawal
                            does not wait for the deposit: MSIG, MSIG_ACCOUNT, MSIG_KEYS
  msig-nackl <amount>       deploy a multisig and have the giver send it <amount> base units of
                            NACKL (ECC 1): MSIG, MSIG_ACCOUNT, MSIG_KEYS
  nackl <evm bridge>        NACKL locked for 421614 (LOCKED) and locked to that bridge (LOCKED_TO)
  burn <dapp::account> <keys> <amount> <0x recipient>
                            the multisig burns <amount> base units of USDC to <recipient> on
                            421614: sendTransaction to the bridge with initiateWithdrawal, as the
                            wallet does, and nothing after it (daemon-withdraw-live pays it out). Waits
                            until the multisig holds no USDC: ECC3_AFTER
  accepted <chain> <hash>   ACCEPTED=true|false
  ecc <dapp::account>       ECC3=<base units of USDC>, ECC1=<base units of NACKL> on the account

Env: as test_deploy_and_withdraw_only.py (MODE=local, NETWORK, WORK_DIR, PROVER_DIR,
ACKI_NACKI_ROOT).
"""

import contextlib
import json
import os
import re
import subprocess
import sys
import time

_HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, _HERE)
os.environ["PATH"] = os.path.join(_HERE, "bin") + os.pathsep + os.environ.get("PATH", "")
# mintAndSendBridged books what it mints for this chain (helper.bridge_e2e.DST_CHAIN_ID).
os.environ.setdefault("DST_CHAIN_ID", "421614")

from helper import common  # noqa: E402
from helper import bridge_e2e as be  # noqa: E402
from helper.bridge_e2e import (  # noqa: E402
    USDC_BRIDGE_ABI, USDC_BRIDGE_ADDRESS, USDC_BRIDGE_KEYS,
    materialize_usdc_bridge_key_from_node_config, validate_usdc_bridge_key,
)
from helper.bridge_e2e import (  # noqa: E402
    MSIG_ABI, USDC_BRIDGE_ADDRESS_LEGACY, USDC_TOKEN_ID, encode_initiate_withdrawal_body,
    require_bridged_headroom, require_evm_bridge,
)
from helper.msig import deploy_multisig, mint_usdc  # noqa: E402
from helper.bridge_e2e import GIVER_ABI, GIVER_ADDRESS, GIVER_KEY_PATH  # noqa: E402

ARB_SEPOLIA = 421614
NACKL_ID = 1
NACKL_DAILY_LIMIT = 100_000_000_000
SEPOLIA = 11155111
PROVER_DIR = os.environ.get("PROVER_DIR", os.path.dirname(_HERE))
WORK_DIR = os.environ.get("WORK_DIR", os.path.join(PROVER_DIR, "work-local"))
GRAPHQL_URL = os.environ.get("GRAPHQL_URL", "http://localhost/graphql")
_COMPILED = os.path.join(_HERE, "..", "..", "..", "contracts", "an", "0.81.1_compiled", "exchange")
VERIFIER_ABI = os.path.join(_COMPILED, "ArbitrumBlockVerifier.abi.json")
LC_ABI = os.path.join(_COMPILED, "EthBeaconLightClient.abi.json")
# The v2 wallet deposit-relayer sends from, as its own tests deploy it.
_RELAYER = os.path.join(_HERE, "..", "..", "deposit-relayer-daemon")
WALLET_V2_TVC = os.path.join(_RELAYER, "tests", "fixtures", "UpdateCustodianMultisigWallet_v2.tvc")
WALLET_V2_ABI = os.path.join(_RELAYER, "abi", "UpdateCustodianMultisigWallet_v2.abi.json")
# Account state can lag a call by a block or two.
READ_BACK_SECS = float(os.environ.get("READ_BACK_SECS", "120"))


def setup(tracer):
    common.NETWORK = os.getenv("NETWORK", "http://127.0.0.1:80")
    common.set_config({"async_call": "false"})
    common.setup()
    os.makedirs(WORK_DIR, exist_ok=True)
    materialize_usdc_bridge_key_from_node_config(tracer, PROVER_DIR, USDC_BRIDGE_KEYS)
    validate_usdc_bridge_key(tracer, USDC_BRIDGE_KEYS, overridden=False)


def fresh_keys(name):
    # The shared CLI logger echoes genphrase output, including its seed.
    path = os.path.join(WORK_DIR, name)
    subprocess.run([common.tvm_cli(), "-j", "genphrase", "--dump", path],
                   stdout=subprocess.DEVNULL, check=True, umask=0o077)
    return path


def owner_call(method, params):
    result = common.call_contract(USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, USDC_BRIDGE_KEYS, method, params)
    if not common.is_ok(result):
        raise SystemExit(f"{method}: {result}")


def getter(method, params):
    out = common.run_getter(USDC_BRIDGE_ADDRESS, USDC_BRIDGE_ABI, method, params)
    if not isinstance(out, dict):
        raise SystemExit(f"{method} answered {out!r}")
    return out


def until(check):
    deadline = time.time() + READ_BACK_SECS
    while True:
        value = check()
        if value or time.time() > deadline:
            return value
        time.sleep(3)


def uint(v):
    return int(str(v or "0"), 0)


def truth(v):
    return v in (True, "true")


def accepted(chain, block_hash):
    return truth(getter("isAcceptedBlockHash", {"chainId": str(chain), "blockHash": block_hash}).get("value0"))


def recorded_verifier(l2, parent):
    got = getter("getL2Verifier", {"l2ChainId": l2})
    return got if uint(got.get("parentChainId")) == int(parent) and got.get("verifier") else None


def deployed(address):
    """`0:<account>` when an address getter names an account; None for addr_none or zero."""
    a = str(address or "")
    return a if re.fullmatch(r"0:[0-9a-f]{64}", a) and int(a[2:], 16) else None


def owner_anchors(chain):
    return truth(getter("isOwnerAnchorsEnabled", {"chainId": str(chain)}).get("value0"))


def lc_getter(target, method):
    out = common.run_getter(target, LC_ABI, method, {})
    return out if isinstance(out, dict) else {}


def verifier_config(target, l2):
    cfg = common.run_getter(target, VERIFIER_ABI, "getConfig", {})
    return cfg if isinstance(cfg, dict) and uint(cfg.get("l2ChainId")) == int(l2) else None


def main():
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    cmd, args = sys.argv[1], sys.argv[2:]
    tracer = be.Tracer()
    # Everything the helpers print is a log here: stdout carries only the answer.
    with contextlib.redirect_stdout(sys.stderr):
        setup(tracer)
        if cmd == "bridge" and not args:
            version = getter("getVersion", {})
            answer = [f"BRIDGE_ACTIVE={str(common.is_account_active(USDC_BRIDGE_ADDRESS)).lower()}",
                      f"BRIDGE_VERSION={version.get('value0')}"]
        elif cmd == "verifier" and len(args) == 3:
            l2, parent, rollup = args
            # An earlier test on this network may have deployed it; its getConfig is checked below.
            if not recorded_verifier(l2, parent):
                owner_call("deployL2Verifier", {"l2ChainId": l2, "parentChainId": parent, "rollup": rollup})
            got = until(lambda: recorded_verifier(l2, parent)) or {}
            target = common.to_dapp_address(got["verifier"]) if got.get("verifier") else ""
            cfg = (until(lambda: verifier_config(target, l2)) if target else None) or {}
            answer = [f"VERIFIER={got.get('verifier', '')}", f"VERIFIER_PARENT={uint(got.get('parentChainId'))}",
                      f"VERIFIER_L2={uint(cfg.get('l2ChainId'))}", f"VERIFIER_L1={uint(cfg.get('l1ChainId'))}",
                      f"VERIFIER_ROLLUP={uint(cfg.get('rollup')):#042x}"]
        elif cmd == "trust" and len(args) in (1, 2):
            usdc_token = int("75faf114eafb1BDbe2F0316DF893fd58CE46AA4d", 16)
            owner_call("setBridgeToken", {"chainId": str(ARB_SEPOLIA), "evmToken": str(usdc_token),
                                          "tokenId": 3, "dailyLimit": "10000000000",
                                          "depositsEnabled": True})
            listed = until(lambda: truth(getter("getTokenDepositConfig", {
                "chainId": str(ARB_SEPOLIA), "evmToken": str(usdc_token)}).get("listed")))
            if not listed:
                raise RuntimeError("AN USDC lane did not become registered")
            owner_call("setTrustedL1Bridge", {"chainId": str(ARB_SEPOLIA), "l1Bridge": args[0], "allowed": True})
            trusted = until(lambda: truth(getter("isTrustedL1Bridge",
                                                 {"chainId": str(ARB_SEPOLIA), "l1Bridge": args[0]}).get("value0")))
            owner_call("setEvmBridge", {"dstChainId": str(ARB_SEPOLIA), "evmBridge": args[0]})
            want = int(args[0], 16)
            bound = until(lambda: (lambda b: b if b == want else None)(
                uint(getter("getEvmBridge", {"dstChainId": str(ARB_SEPOLIA)}).get("value0"))))
            answer = [f"TRUSTED={str(bool(trusted)).lower()}", "TOKEN_REGISTERED=true",
                      f"EVM_BRIDGE={bound or 0:#042x}"]
            if len(args) == 2:
                nackl = int(args[1], 16)
                owner_call("setBridgeToken", {"chainId": str(ARB_SEPOLIA), "evmToken": str(nackl),
                                              "tokenId": NACKL_ID, "dailyLimit": str(NACKL_DAILY_LIMIT), "depositsEnabled": True})
                owner_call("setNacklMaxTvl", {"chainId": str(ARB_SEPOLIA),
                                              "maxTvl": str(NACKL_DAILY_LIMIT * 10)})
                registered = until(lambda: truth(getter("getTokenDepositConfig", {
                    "chainId": str(ARB_SEPOLIA), "evmToken": str(nackl)}).get("listed")))
                answer.append(f"NACKL_REGISTERED={str(bool(registered)).lower()}")
        elif cmd == "msig" and len(args) <= 1 and re.fullmatch(r"[a-z0-9]{1,16}", (args or ["e2e"])[0]):
            gql = be.GqlClient(GRAPHQL_URL)
            keys = os.path.join(WORK_DIR, f"msig_arbitrum_{(args or ['e2e'])[0]}.keys.json")
            address, _abi = deploy_multisig(
                tracer, gql, work_dir=WORK_DIR, msig_key_path=keys,
                usdc_bridge_key_path=USDC_BRIDGE_KEYS, is_shellnet=False,
                verbose_faucet=False, mint=False,
            )
            # A multisig lives in its own dapp: keep the address the helper returns.
            ext = address if "::" in address else common.to_dapp_address(address)
            answer = [f"MSIG={ext}", f"MSIG_ACCOUNT={ext.split('::')[1]}", f"MSIG_KEYS={keys}"]
        elif cmd == "sender-keys" and not args:
            keys = fresh_keys("relayer_sender.keys.json")
            answer = [f"SENDER_KEYS={keys}"]
        elif cmd == "relayer-wallet" and not args:
            gql = be.GqlClient(GRAPHQL_URL)
            keys = os.path.join(WORK_DIR, "relayer_wallet.keys.json")
            # No top-up of its own: the wallet pays from the balance the giver leaves it.
            address, _abi = deploy_multisig(
                tracer, gql, work_dir=WORK_DIR, msig_key_path=keys,
                usdc_bridge_key_path=USDC_BRIDGE_KEYS, is_shellnet=False,
                verbose_faucet=False, mint=False,
                tvc_path=WALLET_V2_TVC, abi_path=WALLET_V2_ABI,
                extra_constructor={"minBalance": "0", "targetBalance": "0"},
            )
            ext = address if "::" in address else common.to_dapp_address(address)
            answer = [f"WALLET={ext}", f"WALLET_KEYS={keys}", f"WALLET_BALANCE={uint(common.get_balance(ext))}"]
        elif cmd == "balance" and len(args) == 1:
            answer = [f"BALANCE={uint(common.get_balance(args[0]))}"]
        elif cmd == "msig-funded" and len(args) == 1:
            gql = be.GqlClient(GRAPHQL_URL)
            keys = os.path.join(WORK_DIR, "msig_arbitrum_withdraw.keys.json")
            address, _abi = deploy_multisig(
                tracer, gql, work_dir=WORK_DIR, msig_key_path=keys,
                usdc_bridge_key_path=USDC_BRIDGE_KEYS, is_shellnet=False,
                verbose_faucet=False, mint=False,
            )
            ext = address if "::" in address else common.to_dapp_address(address)
            mint_usdc(tracer, gql, "0:" + ext.split("::")[1], int(args[0]),
                      usdc_bridge_key_path=USDC_BRIDGE_KEYS, bridged=True)
            answer = [f"MSIG={ext}", f"MSIG_ACCOUNT={ext.split('::')[1]}", f"MSIG_KEYS={keys}"]
        elif cmd == "msig-nackl" and len(args) == 1:
            gql = be.GqlClient(GRAPHQL_URL)
            keys = os.path.join(WORK_DIR, "msig_arbitrum_withdraw_nackl.keys.json")
            address, _abi = deploy_multisig(
                tracer, gql, work_dir=WORK_DIR, msig_key_path=keys,
                usdc_bridge_key_path=USDC_BRIDGE_KEYS, is_shellnet=False,
                verbose_faucet=False, mint=False,
            )
            ext = address if "::" in address else common.to_dapp_address(address)
            common.call_contract(GIVER_ADDRESS, GIVER_ABI, GIVER_KEY_PATH, "sendCurrencyWithFlag",
                                 {"dest": "0:" + ext.split("::")[1], "value": "1000000000",
                                  "ecc": {str(NACKL_ID): args[0]}, "flag": "1", "bounce": False})
            held = until(lambda: int(((common.get_account(ext) or {}).get("ecc_balance") or {})
                                     .get(str(NACKL_ID), 0)) >= int(args[0]))
            if not held:
                raise RuntimeError(f"the giver's NACKL did not reach {ext}")
            answer = [f"MSIG={ext}", f"MSIG_ACCOUNT={ext.split('::')[1]}", f"MSIG_KEYS={keys}"]
        elif cmd == "nackl" and len(args) == 1:
            cfg = getter("getTokenWithdrawalConfig", {"chainId": str(ARB_SEPOLIA), "tokenId": NACKL_ID})
            locked_to = getter("getNacklLockedTo", {"chainId": str(ARB_SEPOLIA), "evmBridge": str(int(args[0], 16))})
            answer = [f"LOCKED={uint(cfg.get('outstanding'))}", f"LOCKED_TO={uint(locked_to.get('value0'))}"]
        elif cmd == "lightclient" and not args:
            def current_client():
                return deployed(getter("getLightClient", {"l1ChainId": str(SEPOLIA)}).get("value0"))

            # A retry may follow a successful deployment with a lost response.
            # The address is deterministic and the owner cannot be reinitialized.
            keys = os.path.join(WORK_DIR, "lc_owner.keys.json")
            got = current_client()
            if not os.path.isfile(keys):
                if got:
                    raise RuntimeError(f"missing owner key for deployed light client {got}")
                fresh_keys("lc_owner.keys.json")
            pubkey = common.read_public_key(keys)
            if not got:
                owner_call("deployLightClient", {"pubkey": "0x" + pubkey, "l1ChainId": str(SEPOLIA),
                                                 "bootstrapCommittee": "0", "bootstrapPeriod": "0"})
                got = until(current_client)
            target = common.to_dapp_address(got) if got else ""
            cfg = (until(lambda: lc_getter(target, "getConfig")) if target else None) or {}
            answer = [f"LC={target}", f"LC_L1={uint(cfg.get('l1ChainId'))}",
                      f"LC_OWNER={uint(cfg.get('ownerPubkey')):064x}", f"LC_KEYS={keys}"]
        elif cmd == "lc" and len(args) == 1:
            head, committee = lc_getter(args[0], "getHead"), lc_getter(args[0], "getCommitteeState")
            gloas = lc_getter(args[0], "getGloasForkSlot")
            answer = [f"LC_FINALIZED_SLOT={uint(head.get('finalizedSlot'))}",
                      f"LC_UPDATES={uint(head.get('updatesApplied'))}",
                      f"LC_COMMITTEE={uint(committee.get('currentCommittee')):#066x}",
                      f"LC_PERIOD={uint(committee.get('committeePeriod'))}",
                      f"LC_OWNER_ROTATION={str(truth(committee.get('ownerRotationEnabled'))).lower()}",
                      f"LC_GLOAS_SLOT={uint(gloas.get('gloasForkSlot'))}",
                      f"LC_GLOAS_SET={str(truth(gloas.get('isSet'))).lower()}"]
        elif cmd == "disable-owner-anchors" and len(args) == 1:
            owner_call("disableOwnerAnchorsOn", {"chainId": args[0]})
            answer = [f"OWNER_ANCHORS={str(not until(lambda: not owner_anchors(args[0]))).lower()}"]
        elif cmd == "owner-anchors" and len(args) == 1:
            answer = [f"OWNER_ANCHORS={str(owner_anchors(args[0])).lower()}"]
        elif cmd == "burn" and len(args) == 4:
            msig, keys, amount, recipient = args[0], args[1], int(args[2]), args[3].lower()
            if recipient.startswith("0x"):
                recipient = recipient[2:]
            require_bridged_headroom(amount, ARB_SEPOLIA)
            require_evm_bridge(ARB_SEPOLIA)
            result = common.call_contract(msig, MSIG_ABI, keys, "sendTransaction", {
                "dest": USDC_BRIDGE_ADDRESS_LEGACY,
                "value": "1000000000",
                "cc": {str(USDC_TOKEN_ID): str(amount)},
                "bounce": True,
                "flags": 1,
                "payload": encode_initiate_withdrawal_body(ARB_SEPOLIA, recipient),
            }, True)
            print(f"sendTransaction: {result}", file=sys.stderr)

            def usdc():
                return int(((common.get_account(msig) or {}).get("ecc_balance") or {}).get("3", 0))
            until(lambda: usdc() == 0)
            answer = [f"ECC3_AFTER={usdc()}"]
        elif cmd == "accepted" and len(args) == 2:
            answer = [f"ACCEPTED={str(accepted(args[0], args[1])).lower()}"]
        elif cmd == "ecc" and len(args) == 1:
            account = common.get_account(args[0]) or {}
            ecc = account.get("ecc_balance") or {}
            answer = [f"ECC3={int(ecc.get('3', 0))}", f"ECC1={int(ecc.get('1', 0))}"]
        else:
            raise SystemExit(__doc__)
    print("\n".join(answer))


if __name__ == "__main__":
    main()
