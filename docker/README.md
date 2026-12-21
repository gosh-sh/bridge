# Docker: the bridge services from images

> Written with the change that introduced it (bridge-audit#132, #135); the paths and
> variables below are the ones `docker/Dockerfile`, `docker/compose.yaml` and
> `docker/relayer/*.sh` use. Operations of each daemon are in its crate's runbook.

Four images, one `Dockerfile`, one compose file. The images are built from the sources of
one commit; the compose file runs the five services and the one-shot commands around them;
every value a host has to know is in two files the operator fills in. Nothing in the image
knows a host path, an address or a key.

## Images

| Image | Target | Holds | Runs |
|---|---|---|---|
| `bridge-relayer` | `bridge-relayer` | `relayer`, `aggregate-proof`, `compute_bridge_anchors`, `cast`, the verifier bytecode and sources, the preflight scripts | `relayer daemon-live`, `relayer daemon-withdraw-live` (`withdraw-live`); one-shot `preflight` |
| `bridge-deposit-relayer` | `bridge-deposit-relayer` | `deposit-relayer` | `deposit-relayer daemon` |
| `bridge-eth-lc-relayer` | `bridge-eth-lc-relayer` | `eth-lc-relayer`, `export_step_vk_blob`, `export_shard_snark`, `export_step_snark`, `rotate_tree_n8` | `eth-lc-relayer daemon`, `eth-lc-relayer arbitrum-anchors`; one-shot `lc-keygen` |
| `bridge-cli` | `bridge-cli` | `ackinacki-bridge`, `aggregate-proof`, `cast`, `forge`, the verifiers | `docker compose run --rm cli …` |
| (files) | `tools` | every binary above plus `bridge-owner` as plain files | `docker build --target tools --output type=local,dest=out .` |

Every image runs as the unprivileged user `bridge` (UID/GID build args, default 998), on
`debian:bookworm-slim`, the same glibc as the `rust:1-bookworm` builder. The commit the
sources came from is the OCI label `org.opencontainers.image.revision` and the file
`/opt/bridge/SOURCE_COMMIT`; `/opt/bridge/IMAGE-SHA256SUMS` pins every binary the image
carries, and the relayer's preflight checks it on every start.

CI (`.woodpecker/images.yaml`) builds all four on every pull request and pushes them to
`docker.gosh.sh/<image>` on a push to `dev` (`sha-<12>`) or `main` (`sha-<12>`, `latest`) and on a version tag.
Locally:

```bash
# the names the compose file runs: ${BRIDGE_REGISTRY}/<image>:${BRIDGE_IMAGE_TAG}
for t in bridge-relayer bridge-deposit-relayer bridge-eth-lc-relayer bridge-cli; do
  docker build -f docker/Dockerfile --target $t -t docker.gosh.sh/$t:dev .
done
# then BRIDGE_IMAGE_TAG=dev and BRIDGE_PULL_POLICY=never in docker/.env
```

The first build compiles every workspace (tens of minutes); BuildKit cache mounts keep the
cargo registry and one target directory per workspace, so a rebuild after a small change is
short. `CLI_FEATURES` passes cargo features to `ackinacki-bridge` (the local-network e2e
builds it with `ackinacki-bridge/dev-unfixed-bridge`).

## Host memory

All the services of `compose.yaml` on one host need 256 GB of RAM; 128 GB is not enough. Their
peaks, summed and not measured together: `eth-lc-relayer` about 100 GB (two step proofs of about
25 GB each beside a rotate stage of about 50 GB, `docs/eth-light-client.md` §5), `daemon-live`
about 14 GB for the block proofs and 12.6 GB for `aggregate-proof`, `withdraw-live` about 19 GB
for a withdrawal (`crates/ackinacki-bridge/README.md`), `deposit-relayer` about 9.6 GB: about
155 GB. The attestation proof in `daemon-live` grows with the number of signers its
circuit is built for: about 38 GB at 1000 and 78 GB at 2000
(`crates/bridge-circuits/attestation-bls-checker-circuit/PARALLEL_BENCHMARK_N14_REPORT.md`), up
to about 220 GB in all. A memory limit on the `eth-lc-relayer` container has to sit above
100 GB, or the kernel kills its rotate stage.

## Layout on the host

Two roots (bridge-audit#132): what is small and not recoverable, and what is large and can
be computed again. On a stage host they are the mirrored system volume and the large data
volume.

```text
$BRIDGE_OPT/                         # e.g. /opt/bridge-shellnet, root:bridge
  env/daemon-live.env                # 0640: daemon-live's settings and EOA key
  env/withdraw-live.env              # 0640: the withdrawal payer's settings and its own EOA key
  env/deposit-relayer.env            # 0640
  env/eth-lc-relayer.env             # 0640
  env/arbitrum-anchors.env           # 0640
  env/cli.env                        # optional, for `compose run cli`
  keys/lc-sender.keys.json           # bridge:bridge 0600, unprivileged eth-lc-relayer sender
  keys/deposit-sender.keys.json      # bridge:bridge 0600: finalizeDeposit and proveBlock signer
  keys/deposit-wallet.keys.json      # bridge:bridge 0600, optional: the operator's wallet custodian (deposit-relayer)
  daemon-live/state/                 # relayer-state.json, prover_state.json, prover_bk_set.json
  withdraw-live/state/               # withdraw-claims.json
  deposit-relayer/state/             # deposit-relayer-state.json, .lock
  eth-lc-relayer/state/              # eth-lc-relayer-state.json, .lock
  arbitrum-anchors/state/            # arbitrum-anchors-state.json, .lock
  cli/keys/                          # CLI user keys only, for the optional ops profile
  cli/state/                         # the CLI's deposit and withdrawal records
$BRIDGE_DATA/                        # e.g. /mnt/data/bridge-shellnet, bridge:bridge
  daemon-live/work/  daemon-live/logs/
  withdraw-live/work/  withdraw-live/logs/
  deposit-relayer/logs/
  eth-lc-relayer/work/  eth-lc-relayer/logs/
  arbitrum-anchors/work/  arbitrum-anchors/logs/
  cli/work/  cli/logs/
  params/relayer/                    # SRS k=17..22, inner keys, SHA256SUMS (finalize-params.sh); pk_cache/ rw
  params/lc-prover/                  # kzg_bn254_19.srs, kzg_bn254_20.srs, kzg_bn254_21.srs;
                                     #   step-key/ written by the first step proof;
                                     #   rotate-keys/ written by the daemon at its first rotate (~40 GB)
```

`daemon-live` has no BK-set input. It resumes from `prover_bk_set.json` in its `state/`;
without that file (the first start, a new host, or once it is lost) it builds the set from GraphQL
(`blockchain.latestBkSet`, then `bkSetUpdates`) and checks it against the contract, which
needs gql-server 1.5.0 or later at `BRIDGE_GQL_ENDPOINT`. A `prover_bk_set.json` that does
not fit the prover state is renamed `prover_bk_set.json.mismatch-<unix time>` and rebuilt; such
a file can be deleted. When a rotation the daemon catches up does not match the contract's BK
set, it exits with code 1, naming both, and `restart: unless-stopped` starts it again. It exits
the same way when its BK set is not the set Acki Nacki signs the next rotation block with (that
block's leaf [2]). If it stops the same way again, check that
`BRIDGE_GQL_ENDPOINT` serves the network the bridge was deployed for. The
bridge's seed, `BRIDGE_BOOTSTRAP_SEQNO`, must be at or above L3\*, the first L3 boundary the
block managers' history covers
([relayer runbook §3.1](../crates/bridge-relayer-daemon/docs/live_relayer_bridge_runbook.md#31-pick-the-seed)).

Each daemon logs to stdout and to one file per day in its `logs/` directory, keeping the newest
14; the prover transcripts it writes beside them are not pruned, so that directory needs a
retention rule of its own (logrotate, a cron `find -mtime`).

Inside every container the same four paths: `/data/state`, `/data/work`, `/data/logs` and
`/data/params` (read-only for the relayer except `pk_cache`, writable for the light-client
prover, which generates keys; the deposit relayer has none). The env files of `daemon-live` and `withdraw-live` are mounted at `/run/secrets/runtime-env` and
sourced by its entrypoint; the other services get theirs as container environment
(`env_file`). Keys are mounted read-only at `/run/keys`.

## Settings

| File | Template | Holds |
|---|---|---|
| `docker/.env` (next to the compose file) | `.env.example` | `BRIDGE_NET`, `BUNDLE_SENDER_ADDRESS`, registry and image tag, `BRIDGE_OPT`, `BRIDGE_DATA`, `BRIDGE_UID`/`GID`, `METRICS_LISTEN_ADDR` and the four metrics ports |
| `$BRIDGE_OPT/env/daemon-live.env` | `env/daemon-live.env.example` | `EXPECTED_BRIDGE_COMMIT`, RPC and GraphQL endpoints, bridge address, EOA and **private key**, every `EXPECTED_*` pin, `PARAMS_MANIFEST_SHA256`, the deployed BK-set commitment |
| `$BRIDGE_OPT/env/withdraw-live.env` | `env/withdraw-live.env.example` | `EXPECTED_BRIDGE_COMMIT`, RPC and GraphQL endpoints, bridge address, its own EOA and **private key** (`WITHDRAW_ADDRESS`, `WITHDRAW_PRIVATE_KEY`), the withdrawal `EXPECTED_*` pins, `PARAMS_MANIFEST_SHA256` |
| `$BRIDGE_OPT/env/deposit-relayer.env` | `env/deposit-relayer.env.example` | RPC, bridge address and deploy block, `AN_GRAPHQL_URL`, `AN_TOKEN_BRIDGE`, `AN_SENDER`; optional `AN_WALLET` and `WALLET_MAX_SENDS_PER_DAY` (see [The operator's wallet](#the-operators-wallet-for-the-deposit-relayer)) |
| `$BRIDGE_OPT/env/eth-lc-relayer.env` | `env/eth-lc-relayer.env.example` | `BEACON_URL`, `ETH_RPC_URL`, `AN_GRAPHQL_URL`, `AN_LIGHT_CLIENT`, `AN_SENDER`, `AN_USDC_BRIDGE` |
| `$BRIDGE_OPT/env/arbitrum-anchors.env` | `env/arbitrum-anchors.env.example` | `PARENT_RPC_URL`, `ARBITRUM_RPC_URL`, `ARBITRUM_PROOF_RPC_URL`, bridge address and deploy block, `AN_GRAPHQL_URL`, `AN_TOKEN_BRIDGE` |
| `$BRIDGE_OPT/env/cli.env` (optional) | none | endpoints and addresses for `compose run cli`; never a private key, which goes in as `run -e …` for the one run or as a file under `cli/keys/` |

`METRICS_LISTEN_ADDR` is required and is the host's address on the monitoring network: a
`ports:` entry without an address publishes the port on every interface, past the host
firewall. `/metrics` is served by `daemon-live` (9464), `deposit-relayer` (9467),
`eth-lc-relayer` (9468) and `arbitrum-anchors` (9469); the compose healthcheck of each reads it.
The metric names are listed where they are declared: `eth_lc_relayer_*` in
`crates/eth-light-client-relayer/src/metrics.rs`, `arbitrum_anchors_*` in
`src/arbitrum_metrics.rs` next to it, `deposit_relayer_*` in
`crates/deposit-relayer-daemon/src/metrics.rs`.

Flags without an environment variable (`eth-lc-relayer daemon --rotate-timeout-secs …`)
are the service's `command:` in the compose file; override it in a `compose.override.yaml`
next to it.

## Install

1. Create the user and the layout above (`BRIDGE_UID`/`GID` in `.env` must be the user's).
2. Params. `daemon-live` and `withdraw-live` share `params/relayer/`: the SRS and inner keys go
   there, among them the Circuit 4 keys `withdraw-live` proves withdrawals with: `event_pk.bin`, `event_vk.bin`,
   `event_config_params.json` and `event_manifest.json`. Copy them from the `params/` of an
   `ackinacki-bridge withdraw` of the same release, which generates them on its first
   withdrawal; the container reads `params/` only and cannot. Then
   `docker/relayer/finalize-params.sh $BRIDGE_DATA/params/relayer bridge` seals them and
   writes `SHA256SUMS`; its sha256 goes into `daemon-live.env` and `withdraw-live.env` as
   `PARAMS_MANIFEST_SHA256`.
   The deposit relayer needs no params. Light client: `kzg_bn254_19.srs` into
   `params/lc-prover/`; the first step proof of an image writes its key there, or ahead of it
   `docker compose --profile ops run --rm lc-keygen` (minutes, a few GB). The rotate needs the
   Hermez `kzg_bn254_21.srs` there too: the release asset of that name, checked against the
   release's `SHA256SUMS`. Its shard stage reads `kzg_bn254_20.srs`, cut from that file once
   with the image's `downsize_srs`:

   ```bash
   docker compose --profile ops run --rm --entrypoint /opt/bridge/bin/downsize_srs lc-keygen \
     --input /data/params/kzg_bn254_21.srs --output /data/params/kzg_bn254_20.srs --k 20
   ```

   The daemon refuses to start with the rotate on while either file is missing.

   The rotate keys are not an install step: the daemon writes them to `rotate-keys/` during
   its first rotate after an image upgrade, and writes them again when the image changes.
3. Deploy from the EVM owner's machine using the owner's `PRIVATE_KEY`. If a separate
   deployer signs, call `transferOwnership(newOwner)` immediately and have the new owner
   call `acceptOwnership()`. Check `owner()` and [review `yieldRecipient()`](../docs/aave-yield.md).
   Fund separate EOAs for `daemon-live` and `withdraw-live`. Both must differ from the owner
   and pending owner, and from each other. Fill `.env` and the five env files from the templates.
   Put only unprivileged AN sender keys and any operator wallet in `keys/`. The optional
   `cli` container mounts only `cli/keys/` at `/run/keys`. Use `keys/lc-sender.keys.json` for the light client
   and set `AN_USDC_BRIDGE` to the extended address of `eccBridge`.
4. Set `BUNDLE_SENDER_ADDRESS` in `.env` to the public `RELAYER_ADDRESS` from `daemon-live.env`.
   Both services check this address on startup. The bundle signer must match it and the
   withdrawal payer must differ. Recreate both services when changing this address.
   Outside Compose, install `sender-checks.sh` next to `preflight.sh` and export the same
   `BUNDLE_SENDER_ADDRESS` for both roles before running preflight.
   `docker compose --profile ops run --rm preflight` checks `daemon-live`, and
   `docker compose run --rm withdraw-live preflight` checks `withdraw-live`: no transaction, no
   daemon. Both checks also run on every start of their container.
5. `docker compose up -d`.

The old Docker Compose kit under `crates/bridge-relayer-daemon/deploy/shellnet-l2` is this
directory now: its scripts are `docker/relayer/`, its runtime env template is
`env/daemon-live.env.example`, its compose service `relayer` is `daemon-live`. A host that
ran the kit moves `L2_config/relayer-state.json` and `L2_config/state/*` into
`$BRIDGE_OPT/daemon-live/state/` and `params/` into `$BRIDGE_DATA/params/relayer/`; the BK
set file is not carried over. `EXPECTED_BRIDGE_COMMIT` becomes the commit of the image;
`RELAYER_STATE_PATH` and `BRIDGE_CONFIG_DIR` in a reused env file are ignored. A host that
ran the systemd units moves each state file into its service's `state/` directory **under the
name the daemon expects** (`deposit-relayer-state.json`, `eth-lc-relayer-state.json`,
`arbitrum-anchors-state.json`): a daemon that finds other JSON files there but not its own
refuses to start rather than begin from an empty state, and an old `--state` flag or `*_STATE`
variable fails with the hint. `eth-lc-relayer submit-rotate` takes the daemon's state lock.
Stop it before that command and restart it afterwards.

## Moving owner keys off existing hosts

The relayers check ownership at startup and again when preparing a transaction.
These reads and the signature are separate operations. Stop the services during
key rotation and never nominate a live sender as an owner.

1. Stop all services and preserve their state directories and queues. Confirm that the
   owner's machine can sign for each contract. Check every installed key against **all**
   AN owners before rotation, including `keys/deposit-sender.keys.json` (shared by
   `deposit-relayer` and `arbitrum-anchors`), the wallet custodian, CLI keys and overrides.
   See [Check the AN keys](#check-the-an-keys).
2. The old bundle preflight required `RELAYER_ADDRESS` to own the EVM bridge. **Before
   replacing that key**, have the current owner call `transferOwnership(newOwner)`
   from the owner's machine and the new owner call `acceptOwnership()`. Check that
   `owner()` is the new owner and `pendingOwner()` is zero. Verify `yieldRecipient()`.
   It follows the owner on acceptance only if it matched the previous owner. Use
   `setYieldRecipient` if another destination needs to change.
3. [Rotate exposed AN owner keys](#rotate-an-owner-keys) on the owner's machine.
   Remove `keys/an-owner.keys.json` and all old owner copies from service hosts,
   overrides and backups. Treat the tracked
   `crates/bridge-prover-libraries/python/contracts/USDCBridge*.keys.json`
   test fixtures as public. Rotate any owner that still uses one.
4. [Install fresh sender keys](#generate-an-sender-keys). If the wallet custodian
   held an owner key, check that the deployed wallet now has a separate custodian.
   Keep only CLI user keys in `$BRIDGE_OPT/cli/keys/`. Their container paths stay under
   `/run/keys`. Repeat the AN key check. Remove `--owner-hop`, `--flip-owner` and
   `--no-flip-owner` from overrides and units.
5. Assign a funded, dedicated EOA to `RELAYER_ADDRESS` and `RELAYER_PRIVATE_KEY` in
   `env/daemon-live.env`. Set `BUNDLE_SENDER_ADDRESS` in `.env` to that public address.
   Use a different funded EOA for `WITHDRAW_ADDRESS` and `WITHDRAW_PRIVATE_KEY`.
6. Update the images and Compose file together. Run both preflights in
   [Install](#install), step 4, then recreate the services. If the current committee
   is missing, complete rotation within two hours of the period boundary or follow
   [checkpoint recovery](../crates/eth-light-client-relayer/README.md#owner-operations).

### Check the AN keys

Use Bash, Python 3 and a separately installed `tvm-cli` from the repository root.
The service images omit `tvm-cli`. Use the deployment's trusted env files. The check
reads the bridge owner, the configured light client and every client returned by
`getLightClient` for Ethereum mainnet (1), Sepolia (11155111), Hoodi (560048) and
the parent chains reported by `getL2Verifier` for supported L2s. Run it once per
bridge with an endpoint serving that bridge and its clients.

```bash
(
  set -euo pipefail
  source docker/.env
  source "$BRIDGE_OPT/env/deposit-relayer.env"
  bridge=$AN_TOKEN_BRIDGE
  source "$BRIDGE_OPT/env/eth-lc-relayer.env"
  python3 docker/check-an-keys.py "$BRIDGE_OPT" "$AN_GRAPHQL_URL" "$bridge" "$AN_LIGHT_CLIENT"
)
```

A nonzero exit means an owner key was found or the check failed. The script compares
the `public` fields of `*.keys.json` under `keys/` and `cli/keys/`. The latter directory
is optional. If present, it must be readable by the operator. Check files with
other names and locations separately. Never install a former owner key as a sender.
A matching sender or custodian stops the corresponding daemon even if it serves
another network.

### Recover an incomplete light client deployment

An unreadable light client or a zero owner key blocks AN submissions across the
bridge. Use the chain and address in the error to check `getLightClient` and
`getConfig`. Allow time for deployment messages to arrive and confirm the state
on a second, up-to-date node. A single missing-account response can mean node lag.
The AN relayers stop only when the account is still missing after its thread has moved
1,000 blocks on over at least five minutes, or after 10 minutes when the node reports no
height; their error names the thread and the height the node read.

If deployment failed and the account is absent or uninitialized, fix the cause
and have the bridge owner repeat `deployLightClient` on the owner's machine.
Use the same installed client code and `l1ChainId` to derive the same address.
Supply the intended nonzero `pubkey` and independently verified
`bootstrapCommittee` and `bootstrapPeriod`. This retries initialization. It cannot
reset an initialized client. Verify the address, chain, owner and committee with
`getLightClient`, `getConfig` and `getCommitteeState`. Repeat the key check and
restart any stopped services.

### Rotate AN owner keys

Run only on the owner's machine. Prepare and back up fresh, verified TVM key pairs
outside the checkout. Set `AN_GRAPHQL_URL`, `AN_TOKEN_BRIDGE` and `AN_LIGHT_CLIENT`
to the verified endpoint and contract addresses. Set `OLD_BRIDGE_KEYS`, `NEW_BRIDGE_KEYS`,
`OLD_LC_KEYS` and `NEW_LC_KEYS` to the corresponding key file paths. The old keys may
share a path. Run only the calls for the owners being rotated. These transactions
are independent. After each call confirm the new public key with the getter before
continuing or retrying.

```bash
(
  set -euo pipefail
  rotate_owner() {
    local abi=$1 address=$2 old=$3 new=$4 getter=$5 field=$6 public result
    public=$(jq -er '.public | select(test("^[0-9a-fA-F]{64}$"))' "$new")
    tvm-cli -j -u "$AN_GRAPHQL_URL" callx --abi "$abi" --addr "$address" \
      --keys "$old" -m setPubkey "{\"pubkey\":\"0x$public\"}"
    result=$(tvm-cli -j -u "$AN_GRAPHQL_URL" runx --abi "$abi" --addr "$address" -m "$getter")
    python3 -c 'import json, sys
if int(json.loads(sys.argv[1])[sys.argv[2]], 0) != int(sys.argv[3], 16):
    sys.exit("Owner change unconfirmed. Recheck the getter before retrying.")' "$result" "$field" "$public"
  }
  rotate_owner crates/ackinacki-bridge/abi/USDCBridge.abi.json "$AN_TOKEN_BRIDGE" \
    "$OLD_BRIDGE_KEYS" "$NEW_BRIDGE_KEYS" getOwnerPubkey value0
  rotate_owner contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient.abi.json "$AN_LIGHT_CLIENT" \
    "$OLD_LC_KEYS" "$NEW_LC_KEYS" getConfig ownerPubkey
)
```

### Generate AN sender keys

Generate senders in a new private directory. The redirected output contains the seed phrase.
Install the files from the printed directory under `$BRIDGE_OPT/keys/` with mode 0600,
owned by the service user. Keep the wallet's custodian key paired with its deployed wallet.

```bash
(
  set -eu
  umask 077
  senders=$(mktemp -d)
  for name in lc-sender deposit-sender; do
    tvm-cli -j genphrase --dump "$senders/$name.keys.json" >/dev/null
  done
  printf '%s\n' "$senders"
)
```

## The operator's wallet for the deposit relayer

A deposit whose receipt check takes more gas than an external message may spend (500 000; roughly
126 to 149 ERC-20 transfers before the `Deposit` in its transaction) is finalized by a message
from the operator's wallet, paid for by the wallet. Without a wallet the deposit waits in
`wallet_deposit_ids` of the relayer's state file. `compose.wallet.yaml` adds the wallet to the
`deposit-relayer` service:

1. Have an `UpdateCustodianMultisigWallet` (1.x) or `UpdateCustodianMultisigWallet_v2` (2.x) of one
   custodian, funded (a balance; a v2 wallet can also top itself up from a SHELL reserve with
   `minBalance` and `targetBalance`), and the tvm-cli keys file of its custodian.
2. Put the file at `$BRIDGE_OPT/keys/deposit-wallet.keys.json`. The service runs as
   `${BRIDGE_UID:-998}:${BRIDGE_GID:-998}` (`compose.yaml`): that user must be able to read the file,
   so make it that user's own, mode `0600`, like the other keys. A file that user cannot read
   passes `docker compose config` and stops the daemon at start.
3. Set `AN_WALLET=<dapp_id>::<account_id>` in `$BRIDGE_OPT/env/deposit-relayer.env`, and
   optionally `WALLET_MAX_SENDS_PER_DAY` (default 20; `0` turns sending off, the wallet is still checked at start). The override
   sets `AN_WALLET_KEYS`.
4. Start the service with both files, from this directory:

   ```bash
   docker compose -f compose.yaml -f compose.wallet.yaml up -d deposit-relayer
   ```

   Without the override the service has `AN_WALLET` from the env file but no `AN_WALLET_KEYS`; the two
   require each other, so the daemon refuses to start and `restart: unless-stopped` restarts it in a loop,
   and no deposit is finalized. To make every command pick the override up, the Upgrade steps included,
   put `COMPOSE_FILE=compose.yaml:compose.wallet.yaml` in `docker/.env` and run `docker compose`
   from this directory without `-f`. `COMPOSE_FILE` is ignored when `-f` is given, and it is read from the
   project directory's `.env` when the command runs from another directory with `--project-directory`, but
   its paths then resolve against the working directory and the command fails (`compose file "compose.yaml" set
   by COMPOSE_FILE environment variable is invalid: stat …/compose.yaml: no such file or directory`): run
   `docker compose` from this directory. To run the service without the wallet again, remove
   `compose.wallet.yaml` from `COMPOSE_FILE` and from the `-f` options, and unset `AN_WALLET` in the env
   file: `AN_WALLET_KEYS` without `AN_WALLET` is refused.

The daemon checks the wallet at start (active, an `UpdateCustodianMultisigWallet` 1.x or 2.x, one
custodian, the key given) and exits
with the reason if it fails. The runbook has the caps, the waits and what to do with a deposit that
cannot be sent (`crates/deposit-relayer-daemon/docs/operator_runbook.md`).

## Upgrade

Set `BRIDGE_IMAGE_TAG` to the new tag, `docker compose pull`, run `preflight`, then
`docker compose up -d` service by service. A release that adds a service needs its env file
and directories first (`withdraw-live`: its own funded EOA too). The state directories carry over; the light
client's step key is per image, replaced by the first proof of an image whose prover changed. To roll back, set
the previous tag and `up -d` again.

## Status

`docker/relayer/status.sh docker` (the directory with `compose.yaml` and `.env`) prints the
container, chain cursor, EOA, Acki Nacki head, state files and metrics of `daemon-live`.
