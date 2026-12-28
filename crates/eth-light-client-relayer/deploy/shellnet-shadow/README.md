# Shellnet shadow deployment of the Ethereum beacon light client

Operator kit for running `eth-lc-relayer` against **Sepolia** (beacon) and a
**private `EthBeaconLightClient`** on Acki Nacki shellnet, in shadow mode:

- the contract is ours (fresh deploy, our owner key), `usdcBridge` unset, so
  nothing it does reaches `USDCBridge` or `finalizeDeposit`;
- step proofs only (`--no-rotate`): shellnet nodes run tvm-sdk `v3.0.4.an`
  without the rotate decider (tvm-sdk#284), so `submitRotate` is unsound
  there. The owner advances the committee manually with `bridge-owner set-committee`.
- the owner leaves rotation enabled.

What it proves: the whole pipeline beacon → Halo2 step proof → opcode
`ZKHALO2VERIFYWITHVK` on shellnet → light-client head advancing with Sepolia
finality, and that the finalized execution hashes it records match Sepolia.

Everything here is public. Host-specific facts (which box, key file
locations, addresses of the live instance) live in the GOSH infra runbook.

## Requirements

- Linux x86_64 host, ~40 GB RAM for a step proof, `cargo` with rustup
  (the repo pins `nightly-2026-08-03`) for `build.sh` only — the daemon runs
  the prebuilt prover binary — `python3`, `curl`.
- Hermez KZG SRS `kzg_bn254_19.srs` (see `install-srs.sh`; the public
  ceremony mirrors are gone, copy the slice from an existing relayer host).
- `tvm-cli` 3.0.6 (`linux-musl-amd64` build on Ubuntu 22.04, the glibc build
  needs 2.38) and `sold` >= gosh_0.81.0 (Linux release tarball).
- Outbound HTTPS to a Sepolia beacon REST node with light-client endpoints
  (`finality_update`, `updates`, `beacon/genesis`, `config/spec`) and to
  `shellnet.ackinacki.org`.
- Shellnet giver key (bridge repo `crates/an-bridge-prover/python/contracts/GiverV3.keys.json`)
  to fund the new contract.

## Layout

`ETH_LC_ROOT` (default `/mnt/data/gosh-eth-lc-relayer`):

| Path | Content |
|---|---|
| `src/bridge` | bridge checkout (branch with this kit) |
| `bin/` | `tvm-cli`, `sold`, `eth-lc-relayer` |
| `srs/kzg_bn254_19.srs` | Hermez SRS, mode 0444 |
| `contracts/` | compiled `EthBeaconLightClient.{tvc,abi.json}` |
| `config/` | `eth-lc-relayer.env`, sender key, `tvm-cli.conf.json` (mode 0700) |
| `state/` | daemon state file |
| `bundles/` | `prove-one` outputs, prover logs |
| `logs/` | build / prove logs |

## Procedure

```bash
export ETH_LC_ROOT=/mnt/data/gosh-eth-lc-relayer
K=$ETH_LC_ROOT/src/bridge/crates/eth-light-client-relayer/deploy/shellnet-shadow

$K/build.sh                          # prover example + relayer (live-submit) -> bin/eth-lc-relayer
$K/install-srs.sh /path/kzg_bn254_19.srs
$K/compile-contract.sh               # sold -> contracts/, checks VK_BLOB == fixture
cp $K/env.example $ETH_LC_ROOT/config/eth-lc-relayer.env && chmod 600 $ETH_LC_ROOT/config/eth-lc-relayer.env
```

Set `ETH_RPC_URL` in the environment file to a Sepolia execution RPC that serves the headers
needed for checkpoint backfill. The supplied template sets a public endpoint.

Smoke-test the beacon side (prints slots, `signature_slot`, fork version and
`genesis_validators_root` the prover will be given):

```bash
$ETH_LC_ROOT/bin/eth-lc-relayer beacon-watch --beacon-url https://lodestar-sepolia.chainsafe.io
```

On the owner's machine, use the compiled shadow contract and run
`$K/deploy-contract.sh --keys /path/to/owner.keys.json` with the giver and owner keys. Build
[`bridge-owner`](../../README.md#owner-operations) there. Set the printed light-client and
sender addresses on both machines. Set `AN_KEYS_PATH` to the owner's file only on the owner
machine. Run `bridge-owner set-gloas-fork-slot --slot 11296768` there for Sepolia, then
`bridge-owner set-fork-schedule` with two beacon URLs of different operators.

On the service host, generate a fresh sender key for the path in the service env file.
Prove a bootstrap bundle.

```bash
set -a; source "$ETH_LC_ROOT/config/eth-lc-relayer.env"; set +a
(umask 077 && "$ETH_LC_ROOT/bin/tvm-cli" getkeypair -o "$AN_KEYS_PATH" >/dev/null)
"$ETH_LC_ROOT/bin/eth-lc-relayer" prove-one --beacon-url "$BEACON_URL" \
    --step-prover-bin "$LIGHT_CLIENT_STEP_PROVER_BIN" --srs-path "$STEP_SRS_PATH" \
    --out-dir "$ETH_LC_ROOT/bundles/bootstrap" --work-dir "$ETH_LC_ROOT/work" --log-dir "$ETH_LC_ROOT/logs"
```

Copy the bundle to the owner machine, independently verify the signing committee and run
`bridge-owner set-committee --bundle-dir <bundle>`. On the service host run
`eth-lc-relayer submit-one --bundle-dir "$ETH_LC_ROOT/bundles/bootstrap"` and check
`getHead` with `$K/status.sh`.

Run the daemon:

```bash
install -m 644 $K/eth-lc-relayer-shadow.service /etc/systemd/system/
systemctl daemon-reload && systemctl enable --now eth-lc-relayer-shadow
journalctl -u eth-lc-relayer-shadow -f
```

Each Sepolia finalized epoch (~6.4 min) the daemon fetches the finality
update, proves it (keygen + prove, ~7 min at k=19 on 48 threads) and calls
`submitUpdate`. Expect `HeadUpdated` roughly every 7 to 13 minutes.

## Verifying against Sepolia

`status.sh` prints `getHead` (finalized slot, execution block hash) next to
the live `finality_update`. The getter returns roots in the contract's
encoding, `(hi << 128) | lo` over little-endian 16-byte halves; for the
execution block hash that is the light client's stored key, not the
Ethereum-order hash it sends `USDCBridge`;
`status.sh` also prints the Ethereum form (each half byte-reversed).
Independently, for any recorded hash:

```bash
curl -s https://ethereum-sepolia-rpc.publicnode.com -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByHash","params":["0x<executionBlockHash>",false]}' \
  | python3 -c 'import sys,json; b=json.load(sys.stdin)["result"]; print(int(b["number"],16), b["hash"])'
```

The block must exist and be canonical (`eth_getBlockByNumber` for that number
returns the same hash).

## Manual rotation every 27 hours

Complete the hand-off within the first two hours of the new period, while the
previous committee is still trusted. Generate the bootstrap proof in a fresh directory
for the new signing period, verify the committee and run `bridge-owner set-committee`
on the owner's machine. The running daemon observes the change. If the window closes
without a current committee, use `bridge-owner re-anchor-checkpoint` after
[verifying a fresh checkpoint](../../../../docs/eth-light-client.md#recovery-and-historical-block-authentication).

This is the trust seam `submitRotate` removes once tvm-sdk#284 is on the
nodes; in shadow it is acceptable and logged (`CommitteeRotated` is not
emitted, `getCommitteeState` shows the new period).

## What is not covered by shadow

- `USDCBridge` wiring (`getAnchorConfig`, `acceptBlockHashFromLightClient`,
  `disableOwnerAnchors`): shadow does not call them; the separate owner CLI handles the flip.
- `submitRotate` and `disableOwnerRotation`.
- The kit compiles a private deployment of the exchange light client with the same daemon ABI.
  It uses the owner's constructor and has no deposit bridge sink. Ancestry is optional in shadow
  and uses the same trusted endpoints and header ordering as the deployed bridge.

## Notes

- The prover's signing domain (`fork_version`, `genesis_validators_root`) is
  resolved by the relayer from the beacon node (`/eth/v1/beacon/genesis`,
  `/eth/v1/config/spec` for the slot before `signature_slot`) and passed to the
  prover as `BEACON_FORK_VERSION` / `BEACON_GENESIS_VALIDATORS_ROOT`. Both are
  public inputs of the proof, which the light client compares with its own
  network and `getForkSchedule()`; the VK does not depend on the network.
- The state file is pinned to the first network it sees
  (`genesis_validators_root`); pointing the daemon at another network fails
  instead of mixing heads.
- `prove-one` keeps `prover-stdout.log` / `prover-stderr.log` next to the
  bundle; a failed daemon prove carries the stderr tail in its error.

Manual `bridge-owner set-committee`, `re-anchor-committee` and
`re-anchor-checkpoint` require the [two-provider beacon checks](../../README.md#owner-operations)
on the owner's machine, including two provider URLs run by different
operators and the matching step prover. Keep Python and these owner-side inputs off
the relayer service host; they are not daemon configuration.
