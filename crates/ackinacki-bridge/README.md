# ackinacki-bridge

`--token usdc|nackl` names the token on `withdraw` and on `deposit`, and is required. NACKL
(`docs/NACKL-bridge-extension.md`): the AN bridge locks it, and the EVM bridge mints the payout at once or, when its daily limit
is full, refuses it with nothing spent, and the run exits 13; later, re-run the same `withdraw proof` command as it is, or a `withdraw` with `--allow-retry`.
A NACKL deposit is refused above the NACKL the AN bridge holds locked for its chain. The amount is read in that token's registered decimals,
without rounding. Preflight refuses mismatched token addresses, missing registrations,
insufficient per-chain inventory and owner limits before burning: an amount that does not fit the
AN bridge's rolling 24-hour withdrawal limit for the token and chain (`getWithdrawalWindow`;
`initiateWithdrawal` would refund it with 247, `ERR_DAILY_LIMIT`), and a NACKL lock past the
owner's `maxTvl` for the chain (235). There is no per-transfer limit. Records and locks are
separate for each ECC id; existing USDC records retain their original keys. The JSON burn
summary includes `token_id` and displays the token amount at its own precision.

Each direction runs whole, or in two steps, each a run of its own:
`withdraw send` burns and stops once the bridge's `WithdrawalInitiated` is captured, and
`withdraw proof --tx-hash <AN tx> --token …` proves that burn and sends `withdrawByProof`;
`deposit send` stops once the deposit is confirmed on the EVM chain, and
`deposit proof --tx-hash <EVM tx> --token …` waits for its anchor, proves it and sends
`finalizeDeposit`. `proof` takes any burn or deposit, made by this CLI or by a wallet; a burn must
be to the chain of `--rpc-url` (one to the EVM bridge's alternative destination chain id is
refused). The proof is always tried; a burn the bridge has paid out, or a deposit somebody has finalized, by the time the
proof is to be sent (a relayer, say) ends in success, exit 0: `submit.status: "already_paid"`,
`finalize: "already_finalized"`, also when that deposit's receipt proof cannot be built. A USDC or NACKL proof the EVM bridge refuses because the owner's
rolling 24-hour withdrawal limit for the token is full (`WithdrawalWindowFull`) exits 13 with
nothing spent and the nullifier unspent; later, re-running `withdraw` with `--allow-retry`, or the
same `withdraw proof` command, sends the same proof.
`deposit proof` takes a deposit made through a contract wallet too: the `Deposit` event decides, not
the transaction's calldata. A transaction with several deposits to the bridge is refused (the
deposit relayer's `finalize-one` takes it). One operation holds one deposit: `deposit proof` of a transaction an operation in
the state directory already holds (the one `deposit send` made, say) continues that operation.

End-user CLI for the Acki Nacki ↔ EVM bridge, one subcommand per direction:

- **`withdraw`** (Acki Nacki → EVM) withdraws USDC from an Acki Nacki
  multisig to an EVM recipient. It is the operator-facing counterpart to
  the relayer daemon: the daemon owns the continuous bundle-proving stream
  (`verifyBlock`); this CLI owns per-withdrawal composition (multisig burn →
  capture → Circuit-4 SHPLONK proof → `withdrawByProof`). Most of this README
  is about it.
- **`deposit`** (EVM → Acki Nacki) deposits USDC from an EVM wallet to an
  Acki Nacki account. The wallet signs from a QR code and keeps its keys;
  the CLI proves the deposit on this machine and finalizes it on Acki Nacki.
  Its reference is the [Deposit](#deposit) section below.

**In a hurry?** [QUICKSTART.md](QUICKSTART.md) is one withdrawal or one
deposit in a few steps, starting with `scripts/install.sh`. This README is
the reference behind it.

For withdrawals this README is the **default-user runbook**: obtain a paired
deployment and its deployment block from the operator, point the CLI at it,
bring your own Sepolia burner wallet, deploy a fresh AN multisig with
the bundled script, and drive one withdrawal end-to-end. You deploy
no bridge and run no daemon.

Running your own bridge + bundle relayer end-to-end (self-deploy,
stress-test loops, deeper failure-mode diagnostics) is the
**advanced** path — see
[docs/advanced_user_withdraw_runbook.md](docs/advanced_user_withdraw_runbook.md).

## What it does

Given the four user inputs (`--from`, `--from-keys`, `--to`,
`--to-chain`, `--amount`), the tool runs a six-stage in-process
pipeline:

1. **Preflight** — everything that can be checked before anything is
   broadcast, on **both** chains.

   *Acki Nacki side:* `--from-keys` file mode is exactly `0400` and its
   two halves are a real key pair, `--from` is an active single-custodian
   multisig whose owner matches `--from-keys`, USDCBridge resolves via
   GraphQL, multisig ECC[3] balance ≥ amount.

   *EVM side, and this runs on `--dry-run` too* — none of it needs a
   signing key: `eth_chainId` must equal `--to-chain`, `--bridge-address`
   must hold code, the withdrawal verifier stack must walk (adapter →
   `shplonkVerifier` → `yulVerifier`, code at every level), the bridge's
   pinned `(dappFr, accFr)` must be the pair this withdrawal will prove,
   and the read of the bridge's windows stage 4b will need must succeed
   now. **So a dry run can
   fail for EVM reasons — a wrong RPC, a wrong `--bridge-address`, a
   half-wired deploy — not only AN-side ones.** How much may be withdrawn
   is the Acki Nacki bridge's answer (`getTotalBridged`, the chain's
   limits); an amount above the EVM bridge's daily withdrawal limit for
   the token (`withdrawalWindow`) is refused, and one that does not fit the
   window's room right now is only a warning (`WithdrawalWindowFull`, exit
   13 at submit, retried later). Its treasury is not read.

   *Real runs only*, because these need the submit-only flags: the burner
   key parses, the KZG ceremony resolves at k=20 **and** k=21, the
   Circuit-4 key cache is usable, `aggregate-proof` is prebuilt and
   answers `--help`, and the output directories are writable with room for
   what will be written. This is the one part of preflight that writes:
   it creates those directories and drops a short-lived probe file in
   each.
2. **Idempotency reserve** — SHA-256 dedup key over
   `(from, to, to_chain, amount)`; refuse a duplicate in-flight unless
   `--allow-retry` is passed.
3. **Burn** — compose the multisig `sendTransaction` payload calling
   `USDCBridge.initiateWithdrawal(dstChainId, recipient)` using
   `tvm_client` in-process (no `tvm-cli` shell-out), broadcast it,
   record the AN tx hash. Bounce defaults to `true` so USDC returns to
   the multisig on any bridge revert.
4. **Capture** — chain-walk from the multisig `an_tx_hash` through
   `USDCBridge.dst_transaction` to the `WithdrawalInitiated` ExtOut
   event, filtering by the specific broadcast tx hash so concurrent
   burns from other operators cannot be mis-selected as ours.
5. **Resurrect + wait for coverage** — poll `storedLastSeenBlockSeqNo`
   on the deployed `AckiNackiBridge` at `--bridge-address` (one call per
   round) until it has advanced past the covering L2 bundle boundary
   (`W² = 16 384` seq_nos) for the burn's block, then read the full state
   via `EthBridgeClient::read_full_state` (ten windows). Once the covering bundle has landed
   on-chain (fed by the server-side bundle relayer),
   `BridgeState::from_contract` builds a byte-for-byte mirror.
6. **Prove + submit** — enrich the resurrected `BridgeState`
   (single-shot, no retry), produce a Circuit-4 SHPLONK proof via the
   in-process Circuit-4 prover + `aggregate-proof` subprocess, always
   `dry_run_withdraw` first, then unless `--dry-run` is set, submit
   `withdrawByProof` and wait for the receipt.

Every stage transition is persisted to a per-withdrawal state file so
a mid-flight crash leaves a resumable trace (v1: refuse-duplicate +
`--allow-retry` blunt override; v2: `--resume` semantics).

## Prerequisites

- A bridge relayer daemon (`daemon-live`) is running against the same
  `AckiNackiBridge` deploy, maintained by its operator. Its `verifyBlock` submissions
  are what advance the on-chain state the CLI polls in stage 5. No
  shared filesystem or daemon-produced JSON is needed: everything the
  CLI needs lives in contract storage.
- USDCBridge is deployed and unpaused; treasury is seeded on the EVM
  side (a shared deployment's prior withdrawals may have
  drained it; you'll top it up in Step 3 if short).
- The `--from` multisig is deployed, single-custodian, and holds ≥
  amount USDC in ECC[3]. `scripts/deploy_msig_and_mint.sh` does both
  in one shot — see Step 2 below.
- **`tvm-cli` on `PATH`**, needed only by that fixture script (the CLI
  itself talks to the chain in-process and needs no external binary).
  It is platform-specific and is **not** shipped in this repo. Check
  before running Step 2:

  ```bash
  crates/ackinacki-bridge/scripts/check_fixture_prereqs.sh
  ```

  `CLI_NAME=/path/to/tvm-cli` overrides whatever is discovered on
  `PATH`.

## Timing model

The shipped profile defaults to **L2 anchors**; confirm your deployment's
anchor level before using it. For an L2-anchored deployment, bundles land at
`W² = 16 384` seq_no boundaries ≈ 91 min of chain-time at ~3 seq/s.
End-to-end wall time from `withdraw` invocation to
`withdrawByProof` receipt is dominated by the wait for the next
covering L2 bundle:

| Phase                                      | Budget                       |
|--------------------------------------------|------------------------------|
| Capture (`WithdrawalInitiated` poll)       | up to 300 s                  |
| Wait for covering L2 bundle on-chain       | up to ~91 min (typical ~45)  |
| Enrich + Circuit-4 SHPLONK proof           | ~3 min warm PK, ~8 min cold  |
| `withdrawByProof` submit + receipt         | ~30 s                        |
| **End-to-end (typical / worst case)**      | **~50 min / ~101 min**       |

Plan a half-day for stress-test loops of 3+ cycles. Advanced users
running their own bridge can opt into the L1 fast-lane (stride 1024
seq_nos ≈ 5.7 min chain-time) — see the advanced runbook.

## Environment / flags

The CLI auto-sources the file pointed to by `$BRIDGE_CONFIG` at
startup (default: `config/bridge_config`, a symlink to
`bridge_config.shellnet`) before clap reads any `env=` attr, so the
env-var form is the normal path — a `withdraw` invocation carries only
the five per-request intent flags (`--from` / `--from-keys` / `--to` /
`--to-chain` / `--amount`) unless you want to override a plumbing
value one-off. Precedence: **explicit `--flag` > shell env > profile
file > compiled default.**

Switch networks by pointing at a sibling profile file:
```bash
export BRIDGE_CONFIG=./config/bridge_config.local     # local devnet
export BRIDGE_CONFIG=./config/bridge_config.mainnet   # placeholder (unfilled)
```

| Flag                    | Env var / profile key       | Purpose |
|-------------------------|-----------------------------|---------|
| `--gql-endpoint`        | `BRIDGE_GQL_ENDPOINT`       | AN GraphQL for account queries + event capture |
| `--proof-gql-endpoint`  | `BRIDGE_PROOF_GQL_ENDPOINT` | `withdraw proof` only, optional: AN GraphQL the blocks of the proof's witness are read from instead of `--gql-endpoint` (the burn's block, its window and the layer roots, by height) — a server that has a block manager's history proofs store is enough. The burn and the bridge account still come from `--gql-endpoint`. An empty value is refused |
| `--usdc-bridge-account` | `USDC_BRIDGE_ACCOUNT_ID`    | On-chain USDCBridge acc id (required in profile) |
| `--anchor-layer`        | `BRIDGE_ANCHOR_LAYER`       | `auto` (default), `1`, or `2` — must match the deploy's anchoring mode. `2` falls forward to a later L2 boundary when the bridge has no root for the burn's own |
| `--i-know-the-wait`     | `BRIDGE_I_KNOW_THE_WAIT`    | Acknowledge L2's ~91 min chain-time budget when `--anchor-layer 2` |
| `--rpc-url`             | `RPC_URL`                   | EVM JSON-RPC — used for polling coverage, reading the bridge's windows and submitting `withdrawByProof`; `deposit` also needs `eth_getBlockReceipts`, which the profile's endpoint serves |
| `--bridge-address`      | `BRIDGE_ADDRESS`            | Deployed `AckiNackiBridge` — the sole source of prover state |
| `--eth-private-key`     | `BURNER_PRIVATE_KEY`        | Signer for `withdrawByProof` (distinct from `--from-keys`) |
| `--aggregator-dir`      | `BRIDGE_AGGREGATOR_DIR`     | Circuit-4 aggregator artifacts |
| `--verifiers-dir`       | `BRIDGE_VERIFIERS_DIR`      | Committed withdrawal verifier: `BridgeWithdrawalAggregatorVerifier.bin` (compared with the chain), `.sol` (the proof self-check) and `_calldata.bin` (word 24 is the adapter `vkDigest` pin) |
| `--params-dir`          | `BRIDGE_PARAMS_DIR`         | KZG ceremony + generated pk/vk. Needs `kzg_bn254_21.srs`; see Step 0 |
| `--snark-dir`           | `BRIDGE_SNARK_DIR`          | Aggregator scratch (must be absolute; smoke scripts canonicalize). Withdrawals sharing it prove one at a time (`.prove.lock` inside) |
| `--work-dir`            | `BRIDGE_WORK_DIR`           | Per-withdrawal working directory |
| `--pk-cache-dir`        | `BRIDGE_PK_CACHE_DIR`       | Warm-start pk cache (optional; defaults to `$BRIDGE_PARAMS_DIR/pk_cache`) |
| `--state-dir`           | `BRIDGE_WITHDRAW_STATE_DIR` | Per-withdrawal idempotency state dir (optional; defaults to `$HOME/.bridge-withdraw-state`) |

These are `withdraw`'s. `deposit` shares the endpoint and bridge keys and adds
its own (`BRIDGE_DEPOSIT_STATE_DIR`,
`BRIDGE_DEPOSIT_CONFIRMATIONS`, `BRIDGE_WC_PROJECT_ID`); see [Command
line](#command-line) under Deposit.

`BURNER_PRIVATE_KEY` is intentionally **not** shipped in any profile —
every operator brings their own; see Step 1. `NETWORK` (tvm-cli
`--url` target) is also in the profile and consumed by
`scripts/deploy_msig_and_mint.py`.

## Quick start

Six ordered steps, the first a one-off. All commands run from
`crates/ackinacki-bridge/`;
paths in the CLI invocation are relative to that directory.

```bash
cd crates/ackinacki-bridge
export BRIDGE_CONFIG=./config/bridge_config              # symlink → bridge_config.shellnet
export BRIDGE_ADDRESS='0x<new-bridge-address>'
# The CLI auto-sources this. We ALSO source it into the current shell
# so the `cast call $BRIDGE_ADDRESS …` steps below can reach it.
set -a && source "$BRIDGE_CONFIG" && set +a
```

### Two preconditions the command line does not show

The published invocation is exactly:

    ackinacki-bridge withdraw --token usdc --from <dapp_id::account_id> --from-keys <path> \
                              --to <0x…> --to-chain <chain-id> --amount <usdc> \
                              [--dry-run] [--yes] [--non-interactive] [--json]

`--yes` and `--non-interactive` are not the same flag and are not
alternatives. `--yes` answers the confirmation; `--non-interactive`
promises that nothing may ever wait for an answer, and a real run given
it without `--yes` is refused with exit 2 rather than left to block —
`--non-interactive requires --yes or --dry-run`. A wrapper that means "do
not hang" wants both.

For it to resolve, two things must be true, and neither is visible in the
command itself:

1. `$BRIDGE_CONFIG` points at a profile file for endpoints and state dirs.
   Set `BRIDGE_ADDRESS` for the new paired deployment;
   the shipped profile leaves it unset. Deposits require `deposit(address,uint256,bytes32)`
   on EVM and `eccBridge` 1.20.0 through 1.24.0 on AN; a new deployment uses 1.24.0, and a bridge of 1.19.0 or
   older is refused. The standalone `deposit-relayer` requires exactly 1.24.0
   for its storage ABI; follow the [coordinated upgrade](../../contracts/an/README.md#coordinated-upgrade-to-1240)
   before moving an existing deployment to 1.24.0.
2. The working directory is `crates/ackinacki-bridge/`, because every path
   in every shipped profile is relative to it.

`--dry-run` needs nothing beyond those two. A **real** withdrawal also
needs `BURNER_PRIVATE_KEY` exported (Step 1): it is per-operator and is
deliberately in no profile. A real run without it refuses at stage 1,
naming every missing value at once.

### Step 0 — Provision the KZG ceremony (one-off, ~30 min)

A real withdrawal proves Circuit 4 and aggregates it on this machine, so it
needs the Hermez Perpetual Powers of Tau ceremony on disk. The directory
`../bridge-prover-libraries/params/` is gitignored — a fresh checkout has
nothing in it. `--dry-run` does not need any of this; skip to Step 1 if you
are only preflighting.

Exactly one file is required: **`kzg_bn254_21.srs` (~256 MB)**. Degree 21,
not 19, because `KeyManager` loads every circuit's ceremony at startup —
including the K=21 fallback circuit a withdrawal never proves — and the
SHPLONK aggregator for `BridgeWithdrawalAggregatorVerifier` is also K=21.
Degrees 17/19/20 are derived from it automatically on first use.

The K=21 ceremony `.ptau` is **not** auto-downloaded (the shared SHA-256
trust anchor only reaches K=20), so fetch it once by hand:

```bash
mkdir -p ~/.cache/halo2-kzg-srs
curl -L --fail --progress-bar \
  https://storage.googleapis.com/aptos-circuit-testing-setups/ptau/powersOfTau28_hez_final_21.ptau \
  -o ~/.cache/halo2-kzg-srs/powersOfTau28_hez_final_21.ptau      # ~2.4 GB

cd ../bridge-prover-libraries
cargo build --release --bin bootstrap_hermez_srs
./target/release/bootstrap_hermez_srs --k 21 --params-dir ./params
cd ../ackinacki-bridge
```

> `scripts/bootstrap_hermez_srs.sh` at the repo root is a **different**
> tool: it writes K=20 into `crates/bridge-snark-utils/params/` and will not
> satisfy the CLI. Use the Rust bin above.

The first real withdrawal then generates `event_pk.bin` (~2.65 GB) by
keygen, and the aggregator writes its ~6.85 GB key into `params/pk_cache/`.
Budget ~10.7 GB for a withdraw-only machine, plus headroom — the figure
preflight checks on the first run, the two keys rounded up to 3 GiB and
7 GiB. Later withdrawals load both keys and need no room for them: after a
proof, `withdraw` notes in `params/pk_cache/.withdraw-slot.json` which
aggregator key the proof used — `aggregate-proof` names it in
`<snark-dir>/aggregator-slot` — and which Circuit-4 key and
`aggregate-proof` it ran with, and preflight reserves nothing while both are
unchanged and that key and its `.meta.json` are still there. Stage 5
re-checks that `aggregate-proof` is the binary preflight hashed, and
preflight refuses an `aggregate-proof` too old to name its key: build or
install the two together.

The first withdrawal after an upgrade reserves room again, while the
previous keys are still on disk: ~17 GB in all after an upgrade that brings
a new `aggregate-proof` (the 7 GiB), ~20 GB when it also brings a new
Circuit-4 key (3 GiB more). Or remove the previous
`BridgeWithdrawalAggregatorVerifier__v3__*.pk` and the `.meta.json` beside
it before that withdrawal; if it was still the right key, the proof
generates it again (a cold `aggregate-proof`, keygen included, took ~2 min
on the test host).

A `params/` shared with a bundle relayer needs more: it also stores the
primary/fallback/layer proving keys a withdrawal never reads. A cold
withdrawal peaked at ~19 GB of RAM on the test host, system-wide and sampled
every 5 s: the CLI reached 9.5 GB RSS in Circuit 4, and the `aggregate-proof`
it waits on 12.6 GB while the CLI still held part of its own.
`install.sh` warns below 24 GB of RAM and swap.

**Do not wipe `params/` between runs** — keygen and the cold aggregator
cache cost minutes each time.

Finally, build the SHPLONK aggregator. A real withdrawal shells out to it,
and the CLI refuses to start one without a **prebuilt** binary it can probe
— it will not fall back to `cargo run`, because a cold build cannot be
verified inside a preflight and an unverified aggregator costs the burn:

```bash
cd ../bridge-evm-aggregator
cargo build --release --bin aggregate-proof
cd ../ackinacki-bridge
```

`--dry-run` does not need this either; it is required only for a real run.

#### Reaching `params/` from your own shell

Several maintenance commands below act on the params directory, and one of
them deletes files, so they must resolve it the way the CLI does — shell
environment first, profile second. A plain `. "$BRIDGE_CONFIG"` inverts that
precedence: `dotenvy` does not overwrite what the shell already set, so the
profile would beat an explicit export. Declare this once per shell, from
`crates/ackinacki-bridge/`:

```bash
# Prints the resolved directory on stdout, diagnostics on stderr.
params_dir() {
  # `printenv`, not `${VAR+x}`: the shell's test is true for a variable that
  # was assigned but never exported, and the CLI reads the process
  # environment. An exported-but-empty value is refused rather than guessed,
  # because clap refuses it too.
  if BRIDGE_PARAMS_DIR=$(printenv BRIDGE_PARAMS_DIR); then
    [ -n "$BRIDGE_PARAMS_DIR" ] ||
      { echo "BRIDGE_PARAMS_DIR is exported but empty" >&2; return 1; }
  else
    BRIDGE_CONFIG=$(printenv BRIDGE_CONFIG) && [ -n "$BRIDGE_CONFIG" ] ||
      { echo "BRIDGE_CONFIG is not exported, so the CLI would load no profile" >&2
        echo "at all. Use \`export\`, or pass --params-dir to both." >&2; return 1; }
    # `dotenvy` parses KEY=value; `.` executes the file. On these constructs
    # the two disagree, so refuse rather than resolve to whichever this shell
    # happens to produce. The shipped profile is plain assignments.
    grep -E '^[[:space:]]*(export[[:space:]]+)?BRIDGE_PARAMS_DIR=' "$BRIDGE_CONFIG" |
      grep -q '[$`]' &&
      { echo "BRIDGE_PARAMS_DIR in $BRIDGE_CONFIG uses \$ or backticks; pass" >&2
        echo "--params-dir explicitly and give these commands the same path." >&2
        return 1; }
    BRIDGE_PARAMS_DIR=$( set -a; . "$BRIDGE_CONFIG"; printf '%s' "${BRIDGE_PARAMS_DIR-}" )
    [ -n "$BRIDGE_PARAMS_DIR" ] ||
      { echo "BRIDGE_PARAMS_DIR is absent from $BRIDGE_CONFIG" >&2; return 1; }
  fi
  printf '%s' "$BRIDGE_PARAMS_DIR"
}
```

`--params-dir` is not covered and cannot be: it belongs to a run that has not
happened yet. If you intend to pass it, pass the same path to these commands.

Three things are worth running against the result. Free space, before the
first withdrawal on a host:

```bash
PD=$(params_dir) && echo "params -> $PD" && df -h "$PD"
```

Key regeneration up front, instead of letting stage 5 do it — this is also
how you prepare `bridge-verifier-daemon`, which reads the verifying key and
never generates one. The event prover takes no `--params-dir` and reads
`./params` relative to the working directory
(`bridge-event-halo2-prover/src/main.rs:38,151`), hence the symlink:

```bash
PD=$(realpath "$(params_dir)") &&
MANIFEST=$(realpath ../bridge-prover-libraries/Cargo.toml) &&
WORK=$(mktemp -d) && ln -s "$PD" "$WORK/params" &&
( cd "$WORK" && cargo run --release --manifest-path "$MANIFEST" \
    -p bridge-event-halo2-prover -- --selftest )
rm -rf "$WORK"
```

Cache repair, when `probe_event_keys` reports `corrupt`. This one deletes
files, so the `params ->` line above is worth reading before you run it:

```bash
PD=$(params_dir) && echo "params -> $PD" &&
cargo run --release --manifest-path ../bridge-prover-libraries/Cargo.toml \
  -p bridge-prover-lib --bin probe_event_keys -- --params-dir "$PD" --repair
```

`probe_event_keys` without `--repair` reports what the next run will decide
and changes nothing: `warm` and `cold` both need no action, `corrupt` is the
case above, and `blocked` means a directory is sitting where a key file
belongs — usually a bind mount whose host path does not exist. `--repair`
refuses `blocked` without touching anything; remove the directory by hand.

### Step 1 — Create + fund a Sepolia burner wallet

The CLI signs `withdrawByProof` with an EVM key you provide. Never
reuse a wallet that holds real funds; never commit the private key.

```bash
# 1a. Generate a fresh wallet (keep the private key OUT of the repo).
cast wallet new
# Successfully created new keypair.
# Address:     0x1234…
# Private key: 0x…

# 1b. Fund it with Sepolia ETH from either:
#     - pk910 PoW faucet:            https://sepolia-faucet.pk910.de/
#     - Google Cloud Web3 faucet:    https://cloud.google.com/application/web3/faucet/ethereum/sepolia
#     ~0.05 ETH covers many withdrawals; refill when balance drops below ~0.02 ETH.

# 1c. Export the private key in your shell — the CLI reads it via clap `env` attr.
export BURNER_PRIVATE_KEY=0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef   # ← REPLACE. 32-byte hex, 0x-prefixed.
```

### Step 2 — Deploy a fresh AN multisig + mint 1 USDC

`scripts/deploy_msig_and_mint.sh` deploys a single-custodian
`UpdateCustodianMultisigWallet` on shellnet and seeds it with 1 USDC
on ECC[3] via `USDCBridge.mintAndSend`, then prints two eval-able env
lines on stdout. Everything else (tvm-cli output, tracer logs) goes
to stderr, so the `eval` line does not pollute the shell.

`mintAndSend` funds the multisig through Exchange. To withdraw, check that
`getTotalBridged(3)` minted minus burned and the destination chain's
outstanding both cover the amount. Deposits, funded zerostate, and confirmed
treasury top-ups can add withdrawal capacity. See
[Crediting treasury backing](../../contracts/an/README.md#crediting-treasury-backing).

The script shells out to `tvm-cli`, which is platform-specific and is
not shipped here. Confirm the one it will pick actually runs on this
machine before spending a deploy on finding out:

```bash
scripts/check_fixture_prereqs.sh
# OK: tvm-cli = /usr/local/bin/tvm-cli (tvm-cli 3.1.2)
```

Use `tvm-cli` from `v3.1.2.an`. Set `CLI_NAME=/path/to/tvm-cli` to select the binary.
Run the shellnet mint on the owner's machine with a private key outside the checkout.

```bash
exports=$(USDC_BRIDGE_KEY_PATH=/private/path/to/bridge-owner.keys.json \
  scripts/deploy_msig_and_mint.sh) && eval "$exports"
# → sets WITHDRAW_FROM      (e.g. 2bd287b8ddb28adec2a17863ffc2d6e1c4fc48fbd1c833c6564f7f843588aad0::2bd287b8ddb28adec2a17863ffc2d6e1c4fc48fbd1c833c6564f7f843588aad0)
#     format: <64-hex dapp_id>::<64-hex account_id> — single-custodian, both halves match
# → sets WITHDRAW_FROM_KEYS (e.g. ./work_dir/msig_withdraw_cli.keys.json — the script emits an absolute path)
#     format: path to a keys.json file, mode 0400
```

Set the remaining per-invocation vars yourself:

```bash
export WITHDRAW_TO=0x742d35Cc6634C0532925a3b844Bc9e7595f0aC49                   # ← REPLACE. Sepolia recipient EOA (20-byte hex, 0x-prefixed, EIP-55).
export WITHDRAW_TO_CHAIN=11155111                                                # Sepolia chain id.
export WITHDRAW_AMOUNT=1.000000                                                  # Decimal USDC, ≤ 6 fractional digits, no rounding.
```

### Step 3 — Confirm bridge treasury covers your amount

The C4 submit reverts `WithdrawTreasuryShortfall(amount, 0)` if
`treasuryBalance() < WITHDRAW_AMOUNT` — the on-chain USDC that pays
the recipient comes from the bridge treasury. On a shared deployment,
prior withdrawals may have drained it.

```bash
cast call $BRIDGE_ADDRESS 'treasuryBalance()(uint256)' --rpc-url $RPC_URL
# Compare against your WITHDRAW_AMOUNT scaled to µUSDC (6 decimals: 1 USDC = 1_000_000).
```

If it covers, skip to Step 4. Otherwise, read `usdc()` and obtain that exact
token from its faucet. Circle's public Sepolia faucet supplies canonical USDC
at `0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238`; use it only if your
deployment's `usdc()` matches. Other deployments may use a different test token.

```bash
# Sanity-check what the bridge expects (defends against USDC rotations):
cast call $BRIDGE_ADDRESS 'usdc()(address)' --rpc-url $RPC_URL
# Use the returned token address below.

# a) Open https://faucet.circle.com, select Ethereum Sepolia, paste your burner
#    address (cast wallet address --private-key $BURNER_PRIVATE_KEY), and request
#    USDC — 10 USDC per call, throttled per address/IP. Repeat if you need more.
# b) Approve + deposit into the bridge:
export USDC=$(cast call "$BRIDGE_ADDRESS" 'usdc()(address)' --rpc-url "$RPC_URL")
export AMOUNT=10000000    # 10.000000 USDC in µUSDC — comfortably covers a 1 USDC burn
AN_ACCOUNT_ID="${WITHDRAW_FROM##*::}"  # your own destination, from Step 2
cast send $USDC 'approve(address,uint256)' $BRIDGE_ADDRESS $AMOUNT \
  --rpc-url $RPC_URL --private-key $BURNER_PRIVATE_KEY
cast send $BRIDGE_ADDRESS 'deposit(address,uint256,bytes32)' \
  $USDC $AMOUNT "0x${AN_ACCOUNT_ID#0x}" \
  --rpc-url $RPC_URL --private-key $BURNER_PRIVATE_KEY
cast call $BRIDGE_ADDRESS 'treasuryBalance()(uint256)' --rpc-url $RPC_URL
```

Use an AN account you control: this is a real deposit, and the deposit relayer
can finalize its credit to that account.

### Step 4 — Dry-run

Preflight-only preview: nothing is broadcast on either side and no
idempotency state is written. It does **read** the store, though: its
job is to say what a real run would do, and over a record already on
disk a real run refuses — so a dry run refuses too, with the same exit
code and the same remedy. See "Exit codes" for the four it can produce.

**It is not AN-side only.** Argument validation, key file perms, the
single-custodian check, USDCBridge resolution and the balance check all
run — and so does the whole EVM side, which needs no signing key:
`eth_chainId` against `--to-chain`, code at `--bridge-address`, the
verifier-stack walk and the pinned-identity comparison. A dry run that fails may be telling you about your RPC or your
bridge deploy, not about your multisig.

What it does **not** do: compose or sign the burn, capture, prove, or run
the `dry_run_withdraw` eth_call. It also does not check the prover
artifacts — the ceremony, the verifier `.bin` and `.sol`, `aggregate-proof`,
the key cache or disk headroom — because those are gated on the submit-only
flags a dry run does not require. Pass `--verifiers-dir` and the
deployed-verifier bytecode comparison joins in; otherwise it is skipped
with a warning.

So a clean dry run means "nothing about either chain is misconfigured",
not "the real run will succeed".

Every network endpoint, bridge address, prover-plumbing dir, and the
L2 anchor selection is resolved from `$BRIDGE_CONFIG`. The invocation
therefore carries only the six per-request intent flags:

```bash
cargo run --release -p ackinacki-bridge \
  --manifest-path ../bridge-prover-libraries/Cargo.toml -- \
  withdraw \
    --dry-run --yes \
    --token      usdc \
    --from       "$WITHDRAW_FROM" \
    --from-keys  "$WITHDRAW_FROM_KEYS" \
    --to         "$WITHDRAW_TO" \
    --to-chain   "$WITHDRAW_TO_CHAIN" \
    --amount     "$WITHDRAW_AMOUNT"
```

Equivalent, shorter form:

```bash
scripts/local_smoke.sh          # same command; canonicalizes $BRIDGE_SNARK_DIR to absolute
```

Any of the plumbing values (`--rpc-url`, `--bridge-address`, etc.)
can still be passed as explicit flags to override the profile for a
single invocation — clap resolves in precedence order **explicit
`--flag` > shell env > profile file > compiled default**.

**Expected dry-run log — success markers on stderr:**

```
INFO stage 1/6: preflight
INFO preflight ok multisig_ecc3=<amount> usdc_bridge=<dapp>::<acc>
INFO stage 2/6: idempotency (skipped for --dry-run)
INFO dry-run: skipping burn / capture / prove / submit

withdraw complete:
  amount:       1.000000 USDC
  AN tx:        (dry-run)
  msg id:       (dry-run)
  block:        seq=0 id=(dry-run)
  proof:        0 bytes, 0 public inputs, self_verified=false
  ETH tx:       (none) (dry-run-ok)
```

`ETH tx: (none) (dry-run-ok)` + shell exit `0` = preflight passed
and the CLI touched nothing beyond it.

### Step 5 — Real submit

Drop `--dry-run`, re-run the same invocation (or `scripts/live_smoke.sh`
for the wrapper form). Expect all six stages, then the summary block:

```
INFO stage 1/6: preflight
INFO stage 2/6: idempotency reserve
INFO stage 3/6: burn (multisig sendTransaction → USDCBridge.initiateWithdrawal)
INFO stage 4/6: capture WithdrawalInitiated event (targeted by an_tx_hash)
INFO stage 4b/6: resurrect BridgeState from AckiNackiBridge + wait for covering bundle
INFO resolved anchor: L2 (mode=Explicit(2), auto_escalated=false)   # L2; "L1" = fallback bug
INFO chain built: anchor_layer=L2, anchor_kb=…, active_links=…, final_root=…
INFO stage 5/6: Circuit-4 SHPLONK proof (in-process C4 → aggregator subprocess)
INFO stage 6/6: submit withdrawByProof
INFO withdrawByProof paid out tx=0x…             # ← definitive on-chain payout marker

withdraw complete:
  amount:       1.000000 USDC
  AN tx:        0x…
  msg id:       0x…
  block:        seq=<N> id=0x…
  proof:        <NNNN> bytes, 12 public inputs, self_verified=true
  ETH tx:       0x… (confirmed)
```

**Success contract — three independent checks:**

1. Shell exit code: `echo $?` → `0`.
2. Stderr ends with a `withdraw complete:` block whose last line is
   `ETH tx: 0x… (confirmed)`.
3. The log contains all six stage lines and the
   `withdrawByProof paid out tx=0x…` line.

Grep verdict from the saved log (both smoke wrappers `tee` to
`./work_dir/withdraw_{smoke_live,smoke,dry}_<ts>.log`):

```bash
LOG=$(ls -t ./work_dir/withdraw_*_*.log | head -1)
grep -E 'stage [1-6]/6|withdrawByProof paid out|withdraw complete:|^error:' "$LOG"
grep -E 'resolved anchor:|anchor_layer=|anchor_stride=' "$LOG"
# On an L2-anchored deployment: `resolved anchor: L2`, `anchor_layer=L2`,
# `anchor_stride=16384`. The log is 1-INDEXED (L1/L2); the witness file
# is 0-indexed, so the same fact reads as 1 there:
# `layer_idx` is nested under `.anchor`; at the top level it is null.
# `height` is the covering bundle, so it must equal the
# `target_covering_seq_no` printed by stage 4b.
jq '.anchor | {layer_idx, height}' work_dir/event_*_witness.json  # 1 = L2, 0 = L1 fallback
grep -E '^error:|^ERROR|ProofFailed|reverted|timed out' "$LOG"
```

## Exit codes

These are `withdraw`'s; `deposit` has its own, under [Deposit exit
codes](#deposit-exit-codes).

Distinguishing "nothing broadcast" from "broadcast, unknown outcome"
is the whole point of the exit-code discipline — scripts that
pattern-match on a single non-zero would blind an operator to the
difference that matters for money. `--dry-run` can produce 0, 2, 3 or
10 — it never reserves and never writes, but it does READ the store, and
its whole job is to report what a real run would do. So a dry run that
finds a record for this identity refuses exactly as the real run would:
**exit 3** where the record is terminal, in flight, or hash-less, and
**exit 10** where some other stage-1 check refuses over a record that
exists. A dry run that cannot name a state directory at all (no `HOME`,
no `--state-dir`) still runs, and reports its refusals as 10 rather than
claiming there is no record — it never opened one to find out.

| Code | Meaning | Nothing broadcast? | Where to look |
|------|---------|-------------------|---------------|
| 0    | Success (or `--dry-run` returned OK); also a burn the bridge paid out before this run's proof was sent (`submit.status: "already_paid"`); for `withdraw send`, the burn is on the wire and captured | — | — |
| 2    | Preflight refused — key perms, `--from` not an active MS, balance short, either bridge paused, etc. | ✓ nothing, **and no record for this identity on disk** | Error scenarios § "Preflight refused" |
| 3    | Duplicate in-flight refused — same dedup key already exists | ✓ nothing by this run | § Idempotency semantics |
| 10   | This run must not act as if the withdrawal were untouched | ✗ **a burn may be on the wire** | § "Burn broadcast, outcome unknown" |
| 11   | Burn confirmed, `WithdrawalInitiated` capture timed out | ✗ AN burn done | § "Capture timeout" |
| 12   | Capture succeeded, Circuit-4 proof failed | ✗ AN burn done, no ETH tx | § "Prover failed" |
| 13   | Proof succeeded, `withdrawByProof` reverted / dry-run reverted; the EVM bridge's daily withdrawal limit for the token is full (`WithdrawalWindowFull`, USDC or NACKL; later, re-run the same `withdraw proof` as it is, or a `withdraw` with `--allow-retry`); or, before proving, the captured event is bound to another EVM bridge than `--bridge-address` | ✗ AN burn done, no ETH tx | § "On-chain submit reverted" |

**Exit 10 covers seven situations, and only the first two involve this
run broadcasting anything.** The first is the send itself: a burn went
out and its outcome is unknown. The second is its mirror — the AN side
did exactly what it was asked and the run **could not write down that
it had**, because the state write failed (full disk, read-only mount,
a directory it may not write). There the outcome is not unknown at all;
the log may even say `capture + prove complete`. The other four are
refusals: a preflight check
that failed on a withdrawal whose burn a PREVIOUS run already recorded;
a state record that exists and could not be read (torn, or in a
directory this process cannot traverse); a reservation on disk this
run may not act on — published but not durable, or reached without
owning the withdrawal lock; and a run that had **nowhere to look**,
because `HOME` is unset and no `--state-dir` was given. None of the four
broadcasts or writes anything — but in the first three a record for this
identity is on disk, and in the fourth the run cannot say whether one
is, which comes to the same instruction: a burn may be on the wire and
nothing may be deleted. The seventh comes after capture: the event the
record's `an_tx_hash` leads to is **not this withdrawal's** — its amount,
recipient, chain, token or sender differs, as a hash from another
withdrawal of the same multisig written into the record by hand would.
The refusal lists what differs; nothing is proved or submitted and the
record is left as it was. What the seven share, and what a script should
key on, is "do not treat this identity as untouched".

Exit codes 11–13 all leave the AN burn broadcast: the USDC has left
the source multisig regardless. The question is whether the EVM side
saw the withdrawal.

## Error scenarios

Short summaries for the default-user path. For deeper diagnostics
(cast-decoding revert selectors, USDCBridge keypair drift, in-process
vs subprocess failure origins, etc.) see the
[advanced runbook](docs/advanced_user_withdraw_runbook.md#case-3--incidents--failure-modes).

### Preflight refused (exit 2)

Nothing was broadcast; no state file written. The CLI prints the
specific reason. Common causes:

- `--from-keys` file is not mode `0400` → `chmod 400 <path>`
- `--from` is not `dapp_id::account_id` shape, or points to a
  multisig with >1 custodian, or the owner pubkey from `--from-keys`
  does not match the on-chain multisig
- `multisig ECC[3] balance < requested` — deploy a new multisig with
  more via Step 2 (bump the amount inside `deploy_msig_and_mint.py`
  if you need more than the 1 USDC default)
- USDCBridge account_id does not resolve via GQL
- the bridge's windows cannot be read: `--rpc-url` does not answer calls
  pinned to a recent block, or `--bridge-address` is not an `AckiNackiBridge`
- a bridge is paused: `AckiNackiBridge.paused()` is true, or the Acki
  Nacki bridge's `isPaused()` is. Nothing is sent; re-run once the owner
  lifts the pause. A `--dry-run` checks both too. On a resume over a
  recorded burn only the EVM pause is checked, and it refuses with exit 10
  (the burn is on the wire): re-run with `--allow-retry` after `unpause()`

**Remediation:** fix the specific issue, re-run. Preflight is
side-effect-free.

### Burn broadcast, outcome unknown (exit 10)

`sendTransaction` broadcast but the CLI could not observe the resulting
message on GQL within its budget. Check the multisig transaction
and its outgoing messages before retrying. The burn uses the user's wallet.
No bridge owner key is needed.

**Whether that resumes depends on the record.** If it carries an
`an_tx_hash`, a re-run **with `--allow-retry`** skips the burn and picks
up at capture — for a `reserved`, `burned`, `captured` or `proved`
record, without the flag that same record is refused with exit 3,
because resuming is what the flag authorises there. (A `failed` record
with a hash is the exception and needs no flag: see § Idempotency
semantics.) If it
does not — which is what an exit 10 out of the send itself leaves,
because the hash is written only after the send returns — the re-run
neither resumes nor goes straight to exit 3: preflight runs first, a
record showing no burn puts the ECC[3] balance check back in force, and
the balance is genuinely spent. Reconcile on chain first (advanced
runbook, Case 3a). If a burn landed, write its hash into the record and
re-run with `--allow-retry`, which is what lets the reservation hand the
recorded burn back; if none landed, the next run refuses with exit 3 and
that refusal is the procedure. Either way the record stays.

**A refusal reading `…, but the state file could not be updated` is a
different animal.** Nothing is wrong with the withdrawal — the write
was. The refusal names the record it failed to write; fix whatever
stopped the write (the directory needs `drwx------`, because the record
is published through a temp file and a `rename`), then read `.status`.
If it carries an `an_tx_hash`, the record is behind by one transition
and is resumable with a plain `--allow-retry` — no hand-editing. Full
procedure: advanced runbook,
[Case 3a-iii](docs/advanced_user_withdraw_runbook.md#3a-iii--the-record-is-behind-the-chain-the-state-write-failed).

**Do not re-run `scripts/deploy_msig_and_mint.sh` here.** It deploys a
fresh multisig, which is a different `--from`, which is a different dedup
identity — the record for the burn already on the wire is orphaned, and
nothing will ever resume it. That script is for standing up a new test
withdrawal, not for recovering one.

### Capture timeout (exit 11)

The refusal ends with the AN burn's hash, the path of this withdrawal's
record, and the command that carries on: the same command with
`--allow-retry`, which skips the burn and resumes at stage 4 (capture).

The burn's `WithdrawalInitiated` event was not seen within 300 s. Where
the capture stalled is in the error text:

- `stalled at stage 1` (`not visible via GQL`) → the node has not shown
  the multisig transaction yet. Re-run with `--allow-retry` once it does;
  the CLI replays capture and does NOT re-fire the burn.
- `stalled at stage 2` (`dst_transaction never surfaced`), or the
  transaction sent nothing to USDCBridge → USDCBridge may have bounced the
  call, and then no event is coming however often the run waits. Look for
  a bounce back to the multisig first — the advanced runbook, Case 3a —
  and re-run with `--allow-retry` only if the bridge's transaction did
  emit the event.

### Prover failed (exit 12)

The refusal ends with the AN burn's hash, the path of this withdrawal's
record, and the command that carries on: the same command with
`--allow-retry`, changed only where the refusal asks — a larger
`--prover-timeout-s`, say — which skips the burn and resumes at stage 4
(capture).

Circuit-4 in-process prover or the `aggregate-proof` subprocess
errored. Almost always local resource pressure (disk, RAM, corrupt
PK cache) or cold-cache slowness beyond the default timeout. The
aggregator's own log lines are in the CLI's log as they come, each starting
`aggregate-proof:` and at the level it logged them with — the lines of an
error it prints at `error` — and the refusal
quotes its error — or, without one, its last 40 lines — on a timeout too. A
`RUST_LOG` of your own must let `bridge_relayer_daemon=info` through to show
them; the aggregator itself is not given it and logs at its own default. An
`aggregate-proof` that hits `--prover-timeout-s` is killed; if it was
writing its new key by then, it leaves `<stem>.pk.partial-<pid>-<random>`
in the pk cache — a write that fails, on a full disk say, removes its own.
The next `aggregate-proof` that takes the cache's lock removes a leftover,
but preflight measures first and counts it as used space: if it refuses
for want of room, remove the file by hand while no `aggregate-proof` is
running. The next run generates the key from scratch again, so retry with a
larger `--prover-timeout-s`, not the same one.

A cached key that is not whole fails with `cached aggregator key … is
damaged`. One of the right length whose wrong bytes still read fails the
check the SDK runs on every proof it makes: `aggregate-proof` exits 1 — the
CLI's exit 12 — with `making the aggregated proof failed (assertion failed:
accept)`, saying the key read from the cache is damaged in place, or the
ceremony file it names is. In both cases the aggregator sets the slot aside
(`<stem>.meta.json.damaged`) when it can, and says so: the next run that
needs it removes both files and generates the key again. Remove the
`<stem>.pk` and the set-aside `.meta.json` by hand before `--allow-retry` to
free its ~6.85 GB at once — preflight reserves room for the new key and
cannot count the old one's, so a host sized for one key is refused for space
until then. It waits for another `aggregate-proof` that holds the cache lock
to finish first; with the `.meta.json` replaced since it was read, or a
rename that fails, the slot stays published, and the error names the `.pk`
and `.meta.json` to remove. A key the run generated itself that fails the check
points at the ceremony file or at a keygen and prover that disagree — a bug
or a hardware fault — and its slot is set aside too.

Preflight refuses — with exit 2, or exit 10 on a run that resumes a recorded
burn, as `--allow-retry` after an exit 12 does — a withdrawal slot whose
`.meta.json` is not whole, is not one the aggregator wrote, or records
another length for its key, or whose key's header is not a key's at the
degree it records (a slot published before this version gets a length once a
run that can take the cache's lock, and owns the `.meta.json`, has read its
key back), and one this user cannot read, which wants its permissions fixed
rather than removed. It names a set-aside slot with a warning, and, when the
aggregator is to generate its key, refuses a key without its `.meta.json`
that this user cannot remove.

A refusal that says `… is not the aggregate-proof preflight checked` means
the binary was rebuilt or replaced after preflight, which stage 5 refuses
rather than run a binary nothing probed. Do not rebuild `aggregate-proof`
while a withdrawal waits at stage 4b; re-run with `--allow-retry`, whose
preflight checks the new one.

Exit 12 also covers the wait for the covering bundle (stage 4b): a
refusal that starts `wait_for_coverage:` means the server-side bundle
relayer landed no bundle in the CLI's 120 min budget. Wait for it
(monitor `storedLastSeenBlockSeqNo` with the health-check snippet below);
once it advances past your event's `ceil(seq / 16384) * 16384` boundary,
re-run with `--allow-retry`.

```bash
du -sh ../bridge-prover-libraries/params/    # ~9.5 GB withdraw-only after the first run; more if this host also runs the bundle relayer
df -h ../bridge-prover-libraries/params/     # free disk headroom — a cold run needs ~10.7 GB (see Step 0)
```

**Remediation:** free resources, re-run with `--allow-retry`. If the
first attempt was a cold cache and merely slow (not OOM/thrashing),
bump `--prover-timeout-s 3600` on the retry. Don't delete
`./work_dir/event_<seq>_witness.json` between attempts — it's
deterministic and reused.

### On-chain submit reverted (exit 13)

`withdrawByProof` reverted on Sepolia. One possible cause is
`WithdrawTreasuryShortfall` — the treasury drained
below your amount between Step 3's check and Step 5. Top it up as in
Step 3, then re-run the same `withdraw proof` command as it is, or a
`withdraw` with `--allow-retry`; the proof regenerates
deterministically against the topped-up state and neither re-fires
the AN burn (this prevents double-spend on the AN side).

The refusal names the bridge's error and its arguments first — for example
`NullifierAlreadyUsed(nullifier: 0x2f01…)` or
`WithdrawTreasuryShortfall(requested: 1000000, available: 20)` — and for
`NullifierAlreadyUsed`, `BridgePaused`, `WithdrawTreasuryShortfall`,
`UnknownAnchor`, `WithdrawalProofRejected`, `WithdrawalWindowFull`, `NacklNotMinter` and
`NacklMinterGone` says what to do. The node's
own text follows on a `node said:` line.

Exit 13 also comes before any proof, when the captured
`WithdrawalInitiated` names another EVM bridge than `--bridge-address`
(the one Acki Nacki bound the chain to when it burnt). Only that bridge
pays the burn. Re-run with `--bridge-address` set to the bridge the
message names and `--allow-retry`; the burn is not repeated.

Reverts it cannot name, and what lies behind the ones it can, are
advanced-runbook territory — see the selector → error table in
[docs/advanced_user_withdraw_runbook.md](docs/advanced_user_withdraw_runbook.md#case-3c--on-chain-withdrawbyproof-revert).

### Health check — is the server-side bundle daemon alive?

```bash
cast call $BRIDGE_ADDRESS 'storedLastSeenBlockSeqNo()(uint64)' --rpc-url $RPC_URL --json | jq -r '.[0]'
# In L2 mode this counter only jumps at 16384-block bundle boundaries
# (~91 min chain-time). Alive-signal via cadence:
TIP=$(cast block-number --rpc-url $RPC_URL)
cast logs --address $BRIDGE_ADDRESS --from-block $((TIP - 10000)) \
  'BlockVerified(uint256,uint64,uint8,uint8)' --rpc-url $RPC_URL \
  | grep -E '^  blockNumber' | tail -5
```

Two things that are easy to get wrong here, and both fail SILENTLY —
an empty result reads as "daemon is dead" when it is really "the query
never ran":

* `--from-block` takes a height or one of `earliest|finalized|safe|latest|pending`.
  Arithmetic (`latest-2000`) is not accepted, and a negative offset
  (`-1000`) is parsed as a flag. Compute the height, as above.
* `cast logs` never prints the event NAME — its output is `address`,
  `blockHash`, `blockNumber`, `data`, `logIndex`, `topics`,
  `transactionHash`. Count `blockNumber` lines; `grep -c BlockVerified`
  counts a string that is never there and answers `0` for a perfectly
  healthy daemon.

**Reading it:** events arrive one per bundle, so ~437 Sepolia blocks
apart (~87 min) in L2 mode. What matters is FRESHNESS, not the count:
`COVERAGE_WAIT` is 120 min, so a daemon more than one cadence behind
the tip eats the whole budget after the burn. Last event more than
~600 blocks old = stalled; then check whether the chain is even
producing, before blaming the relayer:

```bash
curl -sS -X POST $BRIDGE_GQL_ENDPOINT -H 'Content-Type: application/json' \
  -d '{"query":"{blockchain{blocks(last:1){edges{node{seq_no gen_utime}}}}}"}'
```

Compare that `seq_no` with the `blockSeqNo` of the last `BlockVerified`
(its second topic). More than one W² = 16384 ahead means the chain is
running and bundles are not being published — a relayer problem. Less
than one W² means the next bundle is simply not due yet.

## Idempotency semantics

**Dedup key.** SHA-256 over four fields joined by `|`, and only the
first of them is ASCII — this matters, because the record's filename
IS this digest and reconciliation procedures ask you to compute it:

    sha256( from_extended ASCII || "|" || to  20 RAW bytes
                                || "|" || to_chain  u64 big-endian
                                || "|" || amount    u128 big-endian, micro-USDC )

Golden vectors, checked against `idempotency.rs::key`
(`from = "a"×64 :: "b"×64`, `to = 0x841709B6842233d8474aeA1d773e8d0F7c7c0B9f`,
`chain = 11155111`):

    1_000_000 → 21e77410bb5b3e6f8e403f09c07357d11e1f4e8f17e2e5ed0d7c9bd4b9f12893
    1_000_001 → c43d9eebd538cbd547f47854fbf491a6b2ea74f45db1b97a16f749173b343462

Two withdrawals with identical tuples collide; anything different
(recipient, amount, or chain) does not.

**One proof per `--snark-dir`.** Withdrawals with different tuples run side
by side, but two with one `--snark-dir` prove one at a time: stage 5 takes
`<snark-dir>/.prove.lock`, and a second run logs "another withdrawal is
proving in this --snark-dir; waiting for it to finish" until the first is
done. A run that waited reads the bridge's state again and re-checks the
proving key before it proves, so its proof binds to an anchor that is still
in the window. Preflight tries this lock without waiting — and the
aggregator's `<pk-cache>/.keygen.lock` too when the aggregator will generate
its key, which then waits for any other process generating one in that cache
— and refuses with exit 2 if one cannot be taken: another user's lock file
this user cannot read, or, on NFS, one this user cannot write (NFS will not
lock a file opened read-only). A lock held by another run passes with a
warning; the wait for `.keygen.lock` counts against `--prover-timeout-s`.
On a filesystem without `flock` it proves unlocked, with a warning.

**State-file lifecycle** (each file lives at `$STATE_DIR/<sha256>.json`):

| Status | Set when | Persisted fields |
|--------|----------|-----------------|
| `Reserved` | idempotency reserve succeeds | dedup tuple, timestamp |
| `Burned` | multisig `sendTransaction` broadcast | + `an_tx_hash` |
| `Captured` | `WithdrawalInitiated` event observed | + `withdrawal_msg_id`, `block_seq_no` |
| `Proved` | Circuit-4 proof produced | (same as Captured) |
| `Submitted` | EVM `withdrawByProof` returned a tx hash | + `eth_tx_hash` |
| `Confirmed` | EVM receipt observed | + `eth_tx_hash` |
| `Failed` | any stage errors out | fields preserved from last successful stage |

**Duplicate refusal (exit 3).** A file exists with status other than
`Failed`. The CLI prints the file path, the recorded stage, and the
prior AN/ETH tx hashes so an operator can reconcile before retrying.

**`--allow-retry`.** Resume-in-place; the CLI keeps the prior record
verbatim. **Exactly one stage is ever skipped: the burn.** Capture,
proving and submission re-run from scratch on every attempt, whatever
the recorded status says — the record's later fields are an audit
trail, not a resume point. That is deliberate: the proof is
deterministic for a given `(event, on-chain state)`, and re-deriving it
against the *current* chain state is what lets a retry succeed after
the condition that failed it has been fixed.

- `Burned` / `Captured` / `Proved` → skip the burn, re-run from
  capture. Prior `an_tx_hash` reused, so **the burn is never broadcast
  twice.**
- `Failed` **with** an `an_tx_hash` → same resume, and no flag needed.
  This is the normal `withdrawByProof`-reverted path: the burn happened,
  so it is skipped and everything after it re-runs.
- `Failed` **without** an `an_tx_hash` → **refused.** No production path
  writes that combination — the sole writer of `Failed` is the post-burn
  revert, which by construction has a hash — so it is a hand-edited or
  corrupt record, and acting on it would broadcast a second burn. There
  is no "clean slate" you can ask for; see the cleanup rule below for
  what to do with a record you have reconciled.
- `Submitted` → **refused even with `--allow-retry`.** There is a
  broadcast EVM tx whose receipt we never observed; re-broadcasting
  risks a double payout. Reconcile the `eth_tx_hash` on-chain first,
  then either wait (rerun will become `Confirmed`) or edit the state
  file to `Failed` manually.
- `Confirmed` → **refused always.** The withdrawal already paid out.
  Fire a new withdrawal with a different (amount, recipient, chain).

**Cleanup rule.** `Confirmed` files are keepable forever (small; they
are your on-chain audit trail). `Failed` files are safe to prune once
the corresponding AN/ETH tx status is reconciled.

**Deleting a `Reserved` record is what a second burn looks like.** A
record whose status is `Reserved` with no `an_tx_hash` has two readings,
and nothing in the file distinguishes them: a run is inside the burn
right now and has not come back to write the hash, or a run died in that
window. Age does not tell them apart — a run can be mid-anchor-wait for
90 minutes — so there is no "safe after N hours" rule and this document
used to state one.

Two conditions, both required, before deleting one:

1. **On-chain reconciliation shows no `initiateWithdrawal`** from this
   multisig for this identity (advanced runbook, [Case
   3a](docs/advanced_user_withdraw_runbook.md)).
2. **No process holds the withdrawal.** The CLI answers this for you: run
   the identical command again and read the liveness line in the exit-3
   refusal. It says one of **three** things, and only the middle one is
   the condition you need:

   | The refusal says | What you do |
   |---|---|
   | "Another process on this host is executing this withdrawal **RIGHT NOW**" | **Wait** for that run and read its outcome. |
   | "**No other process** on this host holds this withdrawal, so the record was left by a run that has already exited" | This condition is met. |
   | "Whether another process holds this withdrawal **could not be determined**" | **Do not delete.** The question was never answered. |

   The check is a `flock` the running command holds across the burn, so
   the kernel releases it when that process dies, however it dies — but
   `flock` is not available everywhere. On a filesystem that cannot do it
   (NFS without a lock daemon, some container overlay mounts) every run
   gets the third line, including one that is mid-send. The `warn` line
   the CLI prints just above the refusal says why the verdict is missing;
   the advanced runbook's Case 3a says what to do about it.

   Do not read this list by elimination. "Not the first line, and my
   reconciliation is clean" lands on a deletion that the third line never
   authorised.

With step 1 clean **and** the refusal on the middle line of the
three-verdict table above, delete the record and re-run; on either of the
other two lines,
**do not delete** — including "could not be determined", which is what
every run gets on a filesystem without `flock`. With a burn found in step 1, do
not delete either: write its hash into `an_tx_hash`, set `status` to
`"burned"`, and re-run with `--allow-retry` to resume at capture.

## Safety

- `--from-keys` file contents are never logged, printed, or persisted
  anywhere the CLI writes. The owner public key derived from the file
  is *printed* by preflight, which compares it against the multisig's
  on-chain custodian — an on-chain-observable identifier, not a secret.
  It is **not** written to the state file; `Record` holds only
  `from_extended`, `to_hex`, `to_chain`, `amount_micro`, the timestamp,
  and the chain identifiers listed below.
- ETH signer key (`--eth-private-key`) same discipline; never
  persisted, never logged.
- Idempotency state files under `--state-dir` contain only
  chain-observable identifiers (AN tx hash, WithdrawalInitiated
  msg id, block seq no, ETH tx hash).

## Scripts

Located under `scripts/`:

| Script                     | Purpose |
|----------------------------|---------|
| `deploy_msig_and_mint.sh`  | Deploy a fresh single-custodian AN multisig + mint 1 USDC on ECC[3]. Emits eval-able `export WITHDRAW_FROM=…` / `WITHDRAW_FROM_KEYS=…` lines on stdout. See Step 2. |
| `deploy_msig_and_mint.py`  | Python driver behind the `.sh`. Reads `NETWORK` and `BRIDGE_GQL_ENDPOINT` from `$BRIDGE_CONFIG`. On shellnet, supply `USDC_BRIDGE_KEY_PATH` in the environment. `BRIDGE_WORK_DIR` optional override. |
| `local_smoke.sh`           | `--dry-run` wrapper — same command as Step 4; reads all plumbing from `$BRIDGE_CONFIG` (default: `config/bridge_config`). |
| `live_smoke.sh`            | Real-submit wrapper — same command as Step 5. Same profile handshake. |

All three wrappers pick up the network profile via `$BRIDGE_CONFIG`
(default: `config/bridge_config`, a symlink to `bridge_config.shellnet`)
and expect the five per-withdrawal identity vars (`WITHDRAW_FROM`,
`WITHDRAW_FROM_KEYS`, `WITHDRAW_TO`, `WITHDRAW_TO_CHAIN`,
`WITHDRAW_AMOUNT`) plus `BURNER_PRIVATE_KEY` to be exported in the
shell. Switch networks by re-exporting `$BRIDGE_CONFIG` — no other
change.

## File layout

```
crates/ackinacki-bridge/                       ← run cwd
├── config/
│   ├── bridge_config                          ← default profile symlink → bridge_config.shellnet
│   ├── bridge_config.shellnet                 ← shellnet template; set the paired deployment
│   ├── bridge_config.local                    ← local devnet
│   └── bridge_config.mainnet                  ← placeholder
├── docs/
│   └── advanced_user_withdraw_runbook.md      ← self-deploy + deep failure diagnostics
├── deposit-state/                             ← BRIDGE_DEPOSIT_STATE_DIR: <op-id>.json, deposit.lock,
│                                                 <op-id>.lock — never delete or move while an
│                                                 operation in it is unfinished
├── scripts/                                   ← see § Scripts
├── src/                                       ← Rust crate source
└── work_dir/                                  ← created on first run; deposits use <op-id>/ in it
    ├── event_<seq>_witness.json               ← enriched witness (input to Circuit 4)
    ├── shplonk-snark/                         ← intermediate SHPLONK artifacts
    │                                             (proof_event_<seq>.json is NOT here — it is
    │                                              written only under --prover-out-dir)
    └── withdraw_{smoke,smoke_live,dry}_*.log  ← CLI stdout+stderr via the smoke wrappers

$HOME/.bridge-withdraw-state/                  ← default idempotency state dir
└── <sha256>.json                              ← one per unique (from,to,chain,amount)
                                               #   override with BRIDGE_WITHDRAW_STATE_DIR

$HOME/.bridge-deposit-state/                   ← deposit state dir when BRIDGE_DEPOSIT_STATE_DIR is unset
$HOME/.bridge-deposit-work/                    ← deposit work dir when BRIDGE_WORK_DIR is unset

../bridge-prover-libraries/                    ← halo2 sub-workspace (shared with the daemon)
├── params/                                    ← BRIDGE_PARAMS_DIR (SRS + pk/vk; ~9.5 GB withdraw-only, more shared with the relayer)
│   └── pk_cache/                              ← Circuit-4 PK cache
└── target/release/ackinacki-bridge            ← this CLI when pre-built (cargo run --release also caches here)

../bridge-evm-aggregator/                      ← BRIDGE_AGGREGATOR_DIR — SHPLONK aggregator source
└── target/release/aggregate-proof             ← the CLI's only subprocess

../../contracts/ethereum/verifiers/            ← BRIDGE_VERIFIERS_DIR — verifier bytecode (.bin) and source (.sol)
```

**Safe to prune between demos.** `work_dir/`, `proofs/` — regeneration
is deterministic; ~3 min per proof with warm PK cache.
`withdraw-state/<sha256>.json` files with status `Confirmed` — keep
for audit; `Failed` — safe to prune once reconciled. **`Reserved` with
no `an_tx_hash`: there is no age at which deleting one is safe, and the
rule is not repeated here.** It takes the three-verdict procedure under
"Idempotency semantics" above — the exit-3 refusal answers the liveness
question only sometimes, and a shorter version of the rule is how the
wrong one keeps getting copied.

**Do NOT touch between demos.** `../bridge-prover-libraries/params/`
and its `pk_cache/` — cold cache costs ~8 min per proof; warm cache
is ~3 min.

## Not this CLI's job

- Multisig deploy is `scripts/deploy_msig_and_mint.sh` (Python-based;
  mirrors the vendored driver).
- USDC treasury seeding on the EVM side is manual `cast` + Circle
  faucet (Step 3).
- Continuous bundle proving is a daemon (`daemon-live`) running
  somewhere — for the pinned default path this is our server; the CLI
  only waits for its output to land on-chain (stage 5).
- Full `--resume` semantics for `withdraw` → v2 (v1 has refuse-duplicate
  + blunt `--allow-retry` override). `deposit` has `--resume` already.
- Self-deploy of `AckiNackiBridge` + running your own bundle
  relayer → [docs/advanced_user_withdraw_runbook.md](docs/advanced_user_withdraw_runbook.md).

## Deposit

`deposit` moves USDC from an EVM wallet to an Acki Nacki account. The wallet
signs `approve` and `deposit` from a QR code and keeps its keys: **the CLI
never takes an EVM private key**, and it needs no Acki Nacki key either,
because `finalizeDeposit` is an unsigned external message whose gas the Acki
Nacki bridge pays. The rest is the CLI's job: it waits for the `Deposit`
event, waits for the deposit block's anchor on Acki Nacki, builds the
deposit's receipt proof from the EVM RPC, sends `finalizeDeposit` and confirms
that the eccUSDC reached the recipient.

[QUICKSTART.md](QUICKSTART.md) walks through one deposit with a wallet. This
section is the reference behind it.

### What a deposit does

Nine steps, drawn as a checklist on stderr with a status line underneath — a
plain append-only log when stderr is not a terminal, NDJSON events on stdout
under `--json`:

| # | Step | What happens |
|---|------|--------------|
| 1 | preflight | Every check that can be made before the wallet is asked (below). A refusal is exit 2 and nothing is sent. The run then creates the **operation** and prints its id. |
| 2 | wallet pairing | You scan the QR code and approve the connection; if the wallet is on another network, the CLI asks it to switch, or to add the network. Then the **account check**: an account holding contract code, other than an EIP-7702 delegation, is refused, and the wallet signs a short message (`personal_sign`) whose signer must be the account itself. A failure is exit 20; nothing is sent. |
| 3 | approve | Skipped when the bridge's allowance already covers the amount. Otherwise `approve(bridge, amount)` for exactly the amount, after resetting a smaller non-zero allowance to 0. The allowance is read back afterwards: if the wallet let you lower the spending limit, the run stops with exit 21 before the deposit is requested. The read-back and the deposit's gas estimate are made at the block that holds the approve — looked up again by its receipt, so that an approve a reorg moved is followed, or, for an approve from the QR code, the block where the new allowance was seen — and the nonce the deposit is expected at counts the approve: an RPC node that has not caught up with that block is asked again, not taken for a lowered limit or a deposit that would revert. |
| 4 | deposit request | The CLI checks again that the EVM bridge is not paused, estimates gas, and asks the wallet for `deposit(token, amount, account)` as a type-2 transaction without an access list, gas 1.25 × the estimate. The request is written to the operation record before the wallet sees it. |
| 5 | EVM confirmation | The receipt, read again once it is `--confirmations` blocks deep. A negative verdict — reverted, not the deposit that was requested, a deposit the Acki Nacki bridge cannot finalize — is only taken once the block is finalized. The bridge finalizes a successful receipt whose `Deposit` log has the bridge's exact shape (three topics, four data words), at a transaction index and a log index within the receipt that both fit in `uint16` (up to 65535). Any transaction type and any calldata length are fine. The wallet session is closed after this step. |
| 6 | block anchor on Acki Nacki | `isAcceptedBlockHash(chainId, blockHash)` every 30 s. The status line says whom it waits for and, for the bridge owner, the exact call to make. It moves on only when the block is anchored, finalized on the EVM side with the same receipt, and the Acki Nacki bridge is not paused. A reorg sends the run back to step 5. Every poll, once the receipt is read and before the anchor and the pause, it also looks whether the deposit is finalized already — by the operator's relayer, say: then it tries to build the receipt proof (step 7), sends nothing (step 8) and goes to step 9, even while the bridge is paused or the anchor is gone. The voucher shows it while the bridge keeps the voucher code; after a code change, or when the voucher cannot be read, the bridge's `DepositFinalized` events do. Only when nothing could be read is it not known, and the wait goes on. |
| 7 | proof | The **receipt proof**, built in seconds from the RPC: the block header and every receipt of the deposit's block (`eth_getBlockReceipts`). The CLI checks that the header hashes to the anchored block hash, that the receipts rebuild the header's `receiptsRoot`, and that the log is the bridge's `Deposit`, then writes it to `<work-dir>/<op-id>/receipt_proof.json`. The Acki Nacki bridge checks the same against the anchored block itself. A receipt proof already on disk for the same block and log — after a 224, or on a resume — is sent again. An RPC failure, or receipts that do not match the header, is exit 32 and is retried by `--resume`. Whenever the proof cannot be built, written, or placed (no work directory), the run first looks whether the deposit is finalized already: from step 6, or with one read of each source now: the voucher code, the voucher, and the bridge's `DepositFinalized` events when the voucher code moved or either read fails. If it is, the run skips the proof and step 8 and goes to step 9; if that cannot be read, the run exits 32 (34 while a `finalizeDeposit` of the operation may have executed) and the operation stays open, also for a proof that could never be built. A proof the Acki Nacki bridge could not check within the 500 000 gas an external message may spend before the bridge accepts it is exit 35, not retried (34 while a `finalizeDeposit` of the operation may have executed), once the look above has read that the deposit is not finalized. By the CLI's estimate that takes more than about 126 to 149 ERC-20 transfers before the `Deposit` in its transaction (126 when the deposit sits at the end of a large block, 149 in a small one; the size of the other logs decides, not only their number). The CLI has no wallet path: such a deposit is finalized by the operator's `deposit-relayer`, or by anyone with `deposit-relayer prove-one` and `finalize-one --an-wallet`. The CLI sends `deposit` as a transaction of its own, which never comes near that. |
| 8 | `finalizeDeposit` | Before every send the CLI checks that the deposit is not finalized already and that the bridge is not paused, and waits while it is. A deposit finalized already is not sent again: the run goes to step 9 and ends with `finalize: "already_finalized"`, as does a deposit someone else finalized after this run's send was refused. A refusal with code 231 (paused) is waited out too; 224 (the anchor is gone) goes back to step 6. Either answer says that send ran nothing: a timeout after it is exit 31, and exit 34 only while another send of the operation may have executed. Before every send the CLI reads the voucher's history: a confirmation the bridge refused while the CLI was not running, or the confirmation of somebody else's `finalizeDeposit`, goes on record through step 9 first, and the sends after the first such refusal are counted (step 9). A refusal already on record is passed over. The history is read again after every send the bridge refuses with 231 or 236, the last one allowed included, and after every send that got no answer, so a refusal that comes during the wait ends it the same way, and the refusal of an accepted send of an earlier run is found whether or not the sends are counted already. Once those sends are spent, 224 does not go back to step 6: no anchor brings another send, and the run ends with exit 38, or 34. Before it says that nothing was paid, the CLI reads the bridge's `DepositFinalized` events once: a deposit somebody else got paid meanwhile goes to step 9, and events that cannot be read end the run with exit 34. |
| 9 | credit | Confirmed only by the deposit's identity `(chainId, EVM bridge, depositId)`: the voucher's deployment, its `confirmDeposit`, the bridge transaction that sends ECC[3] to the recipient and emits `DepositFinalized`, and that transfer's delivery. The recipient's balance before and after is printed as a diagnostic and decides nothing: another deposit or a spend moves it too. When the bridge refuses the confirmation instead (`DepositRefused`: another deposit took the locked NACKL first) it releases the voucher; the CLI waits for the voucher to go away, returns to step 8 and sends `finalizeDeposit` again — a voucher that still stands when the wait ends gives exit 34: it may be the refused one, whose release has not arrived, or one deployed again since whose confirmation has not run — at most twice a run whatever the bridge answers, and ends with exit 38 when that does not help — after the voucher of the last refusal is seen gone, the wait for it runs at the limit too; once those sends are spent it does not wait for a paused bridge either. A refusal it has acted on is recorded in the operation, the refusal of a `finalizeDeposit` somebody else sent included: one the index still shows after the next send is waited out, not counted again, and a `--resume` after exit 38 picks the deposit up from it, with at most two sends. A refusal counts as the refusal of this operation's own accepted `finalizeDeposit` only once the voucher is seen to have handled that send's message — and the message of an earlier accepted send too, when a resume sent again before the first one's voucher showed: until then the refusal is of somebody else's finalization, the CLI's own send may still be paid, and the CLI goes on waiting for the credit (exit 34 at `--credit-timeout-s`). An accepted send whose transaction the operation's record does not name — a record written by an earlier build — cannot be followed and is never seen to arrive. It stays unaccounted for after the bridge accepts another send, made once the voucher is gone: until the credit is confirmed no refusal counts as the operation's own, and the run ends with exit 34, never 38. A refused confirmation in the voucher's history still limits the sends after it. A `--resume` treats an accepted send the record does name the same way when the voucher is gone and the node does not show that send's message handled there: the refusal goes on record, `finalizeDeposit` is sent again within the limit, and the run ends with exit 34 until the send is seen at the voucher or the deposit is paid. Once the node shows the send there, the next `--resume` takes the refusal on record for that send's outcome: it is not counted a second time, and exit 38 is possible again. While it waits for the voucher the CLI also looks for the bridge's `DepositFinalized`: a deposit the operator's relayer finalized meanwhile is confirmed, not sent again. Exit 38 says that nothing was paid, so the run ends with exit 34 instead while that is not known: a `finalizeDeposit` of the operation got no answer and may still execute, or the bridge's events could not be read by the end of the wait. |

Preflight, in order:

- **EVM** (`--rpc-url`): the chain id is the network's; the bridge has code;
  its `usdc()` is an ERC-20 with 6 decimals; its `paused()` is not `true` (a
  bridge without that getter counts as not paused); the amount is at most
  `u64::MAX` micro-USDC; the sender's USDC balance covers it, when
  `--from-address` names the sender (otherwise the balance is checked after
  pairing); and the RPC serves `eth_getBlockReceipts` for the latest block,
  with receipts that rebuild its `receiptsRoot` — the receipt proof of step 7
  needs exactly that.
- **Acki Nacki** (`--gql-endpoint`): REST `/v2/` and GraphQL both answer; the
  bridge's `getVersion()` is at least the [minimum bridge
  version](#minimum-bridge-version); `isPaused()` is `false`;
  `isTrustedL1Bridge(chainId, bridge)` is `true`; `getLightClient(chainId)`
  names the light client of this deposit's chain (on bridges below 1.9.0,
  `getAnchorConfig()` names the only one); `isOwnerAnchorsEnabled(chainId)`
  says whether the owner
  still anchors this deposit's chain (on 1.7.0 that flag is still
  `getAnchorConfig().ownerAnchorsEnabled`, one bool for every chain); and
  with owner anchors off the light client must pass its
  [readiness checks](#when-only-the-light-client-anchors); from bridge
  1.14.0, `getL2Verifier(chainId)` naming an Arbitrum verifier for the
  deposit's chain takes the light client's place: that verifier accepts the
  chain's blocks from the assertions the rollup posts to its parent chain;
  `getDepositVoucherCodeHash()` is the voucher code this build carries
  (otherwise the CLI cannot compute the voucher's address, and a newer CLI is
  needed); and the recipient: an active account must live in the dapp `--to`
  names, while a missing or undeployed one only gets a warning.
- **Work directory** (`--work-dir`): created if it is missing, and a file is
  written, synced and removed there. A path that is a file, or a directory
  that cannot be written, is refused with the error the system gave.
- **Unfinished operations** in `--state-dir`: none whose EVM outcome is
  unknown for the same network, bridge, `--to` and amount. Otherwise exit 3,
  with the `--resume` command to run instead. The same check by sender runs
  again after pairing.

`--dry-run` stops there. It prints the calldata of both transactions, the QR
payloads and whom the anchor wait would wait for, and sends nothing. It is not
read-only, though: it creates the state and work directories if they are
missing, writes and removes its probe file in the work directory, takes the state directory's lock for as long as it runs, and
closes operations an interrupted run left before the deposit was requested.
So a dry run answers exit 3 too, while another run on this machine holds the
state directory or an operation for the same deposit has an unknown outcome.

### Command line

    ackinacki-bridge deposit --network sepolia --token usdc --amount 12.500000 --to <dapp_id>::<account_id>

In two steps: `deposit send` (the same flags) stops after step 5, and
`deposit proof --network sepolia --token usdc --tx-hash <the deposit's transaction>`
creates an operation for a deposit already on the EVM bridge, made by any wallet, and runs steps 5 to
9. It reads the sender, amount and recipient from the transaction's receipt and refuses a deposit of
another token than `--token`; caps, balance and allowance are not read.

Everything else comes from the profile, exactly as for `withdraw`: explicit
flag > shell environment > profile file > compiled default. The shipped
profiles carry the deposit keys, and `scripts/install.sh` appends them to a
profile it installed before deposits existed.

**Per deposit:**

| Flag | Value | Refused with exit 2 |
|------|-------|---------------------|
| `--network` | `sepolia` (chain id 11155111) or `arbitrum-sepolia` (chain id 421614) | any other name |
| `--token` | `usdc` (the bridge's `usdc()`) or `nackl` (the token the bridge lists under ECC id 1) | a token the bridge does not list under that id |
| `--amount` | the deposited token's amount, at most as many fractional digits as it has decimals (6 for USDC, 9 for NACKL), never rounded; above 0 and at most `u64::MAX` base units | anything else |
| `--to` | `dapp_id::account_id`, both halves 64 hex characters without `0x`, the account non-zero | a wrong shape; an active account that lives in another dapp: `--to names dapp <x>, but account <acc> lives in dapp <y>` |

The bridge takes only the account id, and the eccUSDC land on that account in
whatever dapp it lives in. The dapp in `--to` is your statement of where that
is, and preflight checks it once the account is deployed. A recipient that
does not exist yet, or exists without code, gets a warning instead: the
transfer creates it, and its dapp becomes known only when it is deployed.

**From the profile:**

| Flag | Env var / profile key | Default | Purpose |
|------|-----------------------|---------|---------|
| `--rpc-url` | `RPC_URL` | — | EVM JSON-RPC. It must serve `eth_getBlockReceipts`: the receipt proof reads every receipt of the deposit's block (the profile's endpoint does) |
| `--bridge-address` | `BRIDGE_ADDRESS` | — | `AckiNackiBridge` on the EVM chain |
| `--gql-endpoint` | `BRIDGE_GQL_ENDPOINT` | — | The Acki Nacki host. GraphQL for reads; `finalizeDeposit` goes to `POST /v2/messages` on the same host, so it has to serve both |
| `--usdc-bridge-account` | `USDC_BRIDGE_ACCOUNT_ID` | — | Account id of the Acki Nacki bridge; its dapp is resolved live |
| `--state-dir` | `BRIDGE_DEPOSIT_STATE_DIR` | `$HOME/.bridge-deposit-state`; none when `HOME` is unset or empty | Operation records, their locks and claims. Keep it the same for one sender: [why](#operations-resume-and-abandon) |
| `--work-dir` | `BRIDGE_WORK_DIR` | `$HOME/.bridge-deposit-work`; none when `HOME` is unset or empty | `<op-id>/receipt_proof.json` of each operation. Each operation records its own, so only a new deposit needs this setting |
| `--confirmations` | `BRIDGE_DEPOSIT_CONFIRMATIONS` | `12` | How deep the receipt must be before step 5 decides |
| `--wc-project-id` | `BRIDGE_WC_PROJECT_ID` | none | WalletConnect Cloud project id. Neither a release nor a build from source has one: pass it, set it in the profile, or set `ACKINACKI_BRIDGE_WC_PROJECT_ID` when building |

**Time limits**, flags only:

| Flag | Default | What it limits | When it runs out |
|------|---------|----------------|------------------|
| `--pair-timeout-s` | 300 | pairing with the wallet; and the wait for an `approve` to show on chain — its receipt once the wallet returned a hash, or the allowance once the QR code is shown (`eip681`) — with the allowance read back after it, every read, retry and pause included: an RPC that keeps failing ends the wait too | exit 20 for pairing, exit 21 for an `approve` |
| `--recovery-window-s` | 600 | the search for the deposit transaction when the wallet did not return its hash, the session dropped, or the node does not show the hash the wallet returned | exit 30 |
| `--anchor-timeout-s` | 0 = no limit | the anchor wait and the whole of step 8, pauses and sends included | exit 31; exit 34 if a `finalizeDeposit` was in doubt |
| `--credit-timeout-s` | 300 | the credit confirmation of step 9, and after a refused confirmation the wait for the released voucher to go away; `0` leaves no time for a single read | exit 34 |

Each limit takes at most 315360000 s (ten years), `--pair-timeout-s` at most
2592000 s (30 days, the longest the WalletConnect relay keeps a message); a
larger value is refused with exit 2.

A read that fails is retried without a limit, backing off from 1 to 60 s,
and every attempt is logged as `ERROR` — except inside a step with its own
time limit, which covers the retries too. Preflight's EVM reads are tried for
2 minutes, then refuse the deposit with exit 2: nothing has been sent yet.

**QR code and wallet:**

| Flag | Value | Default or effect |
|------|-------|-------------------|
| `--qr-mode` | `walletconnect`, `eip681`, `both` or `local-key` | `walletconnect`. `local-key` uses no wallet: the CLI signs both transactions itself with the private key in `BRIDGE_DEPOSIT_PRIVATE_KEY` (environment only, never a flag) and sends them through `--rpc-url`; for unattended runs such as CI |
| `--from-address` | `0x…`, the sending account; `BRIDGE_DEPOSIT_FROM` | checked against the wallet session in `walletconnect` and against the key in `local-key`; required by `eip681`, `both` and `local-key` |
| `--qr-out` | a path ending in `.png` or `.svg` | the WalletConnect QR is written there as well |
| `--uri-only` | flag | print the URI as text, without the QR picture |
| `--qr-invert` | flag | swap dark and light in the text code, for a light-on-dark terminal |
| `--qr-display` | `auto`, `text`, `kitty`, `iterm2` or `sixel`; `BRIDGE_QR_DISPLAY` | `auto`: an image where the terminal shows one, text elsewhere |
| `--wc-relay-url` | URL | `wss://relay.walletconnect.org` |

- **`walletconnect`** — one QR code, a WalletConnect v2 pairing URI (`wc:…`),
  carries the whole deposit: the account check, `approve` and `deposit`. It
  works with mobile wallets that scan it, and with desktop wallets that take a
  `wc:` URI as text (`--uri-only`, `--qr-out`).
- **`eip681`** — an `ethereum:` QR code per transaction, for wallets without
  WalletConnect, browser extensions among them. The wallet returns no
  transaction hash, so step 5 finds the deposit by its `Deposit` event. The
  wallet will not add the network, and some wallets drop the call data, which
  leaves a transaction that deposits nothing. The CLI asks you to accept that
  risk: `--yes` accepts it, `--non-interactive` or `--json`
  without `--yes` declines it (exit 20), and Ctrl-C at the question ends the
  run at once, as anywhere else. There is no signature check in this mode,
  only the check of the account's code, so an ERC-4337 account that is not
  deployed yet is not caught: its deposit goes through the account's contract
  and ends at exit 35.
- **`both`** — WalletConnect first, and the EIP-681 codes only if pairing
  itself fails.

**The code as an image.** Under `--qr-display auto` the CLI asks the terminal,
before the first code, whether it shows images: kitty graphics (kitty, Ghostty,
Konsole from 22.04), iTerm2 inline images (iTerm2, WezTerm) or sixel. The
answers take a fraction of a second, and keys pressed meanwhile are lost. A
run in the background (`&`) does not ask: the system would stop it. A
terminal that does not answer is judged by its name (`TERM`, `TERM_PROGRAM`,
`KITTY_WINDOW_ID` and the like). iTerm2 inline images cannot be asked about,
so they go by the name alone: iTerm2 and WezTerm (`TERM_PROGRAM`, or
`LC_TERMINAL` over ssh) get them unless the answer offered kitty graphics or
sixel. Inside tmux, screen and zellij, and in the terminals of nvim and
emacs, the code is always text: a multiplexer accepts an image and shows
something else. An image is followed by `(QR shown as an image; if it does
not scan, run with --qr-display text)`; `--qr-display kitty`, `iterm2` or
`sixel` forces an image where detection gives text. The image shrinks until
it fits in the window together with the hint, the URI and the step board,
down to two pixels per module; a window too short even for that loses the
top of the code, so make it taller. `--qr-invert` changes only the text
code.

**Run modes:**

- `--dry-run` — preflight only, then both transactions and the QR payloads.
- `--resume <op-id>` — continue an operation, [below](#operations-resume-and-abandon).
  Once step 5 is done, its `depositId` works too.
- `--tx-hash <hash>` — with `--resume` only: bind this transaction when the
  search is ambiguous.
- `--abandon <op-id>` — release an operation whose EVM outcome is unknown.

`--json`, `--yes` and `--non-interactive` are global, as for `withdraw`. In a
human run the QR codes and the final summary go to stdout and everything else
to stderr. Under `--json` stdout carries NDJSON events — `step`, `status`,
`retry`, `warn`, `qr` (the URI, no picture), `op_id`, `confirm` — then one
final object: the summary, or the error envelope, which carries `op_id` too.

**Secrets.** `--help` does not show the values of `--rpc-url`,
`--gql-endpoint` and `--wc-project-id` taken from the environment or the
profile. Every line a deposit run prints — logs, the checklist, events,
errors — shows a configured URL as
`scheme://host[:port]/…` and never shows the project id: RPC providers put API
keys into the URL, and HTTP clients quote it whole in their errors. The
operation records hold chain identifiers only.

**From a source checkout**, from `crates/ackinacki-bridge/`. Until the
[minimum bridge version](#minimum-bridge-version) is set, a build from source
refuses every bridge with exit 2 unless it is built with
`--features dev-unfixed-bridge`, and such a build is for development only:

```bash
export BRIDGE_CONFIG=./config/bridge_config
cargo run --release -p ackinacki-bridge --features dev-unfixed-bridge \
  --manifest-path ../bridge-prover-libraries/Cargo.toml -- \
  deposit --dry-run --network sepolia --amount 1.000000 \
    --to <dapp_id>::<account_id> --wc-project-id <project id>
```

### Networks

`deposit --network` takes Sepolia (`sepolia`) and Arbitrum Sepolia
(`arbitrum-sepolia`) in this version; an Arbitrum Sepolia deposit needs a
bridge at 1.14.0 or newer with a verifier for 421614. **Ethereum mainnet is
not a deposit network**: the deposit bridge accepts OP Mainnet, World Chain,
Mantle, Base, Arbitrum One, Blast, Sepolia and Arbitrum Sepolia
(`crates/deposit-chain-ids`), so production deposits come from L2s. `bridge_config.mainnet` cannot be used for
`deposit`.

### Deposit timing

The wait for the block anchor dominates. On the shellnet deploy the bridge
owner anchors blocks by hand, and
[the owner's procedure](../deposit-relayer-daemon/docs/operator_runbook.md#anchoring-a-block-by-hand)
(`scripts/deposit_anchor_params.py` at the repository root) wants the block
finalized: on Sepolia the anchor comes no sooner than 13 to 19 minutes
after the deposit, plus however long the owner takes to act. The status line
prints the owner's call to pass on:
`setAcceptedBlockHash(<chainId>, 0x<blockHash>, true)`.

| Phase | On Sepolia | On Arbitrum Sepolia |
|-------|------------|---------------------|
| Preflight | seconds | seconds |
| Pairing, account check, `approve`, `deposit` | as fast as you confirm in the wallet; pairing, and an `approve` that does not show on chain, give up after `--pair-timeout-s` | the same |
| EVM confirmation, 12 blocks | ~2.5 min | seconds |
| Block anchor | by the owner: **from 13–19 min, plus the owner's reaction; no limit by default** | by `eth-lc-relayer arbitrum-anchors` through the verifier: **35–75 min** (the rollup's next assertion on Sepolia, then the Sepolia light client admitting its block; 70 min in one measured run); the owner can anchor it sooner, once the block is finalized (13–25 min) |
| Deposit block finalized on the EVM side | 13–19 min, inside the anchor wait | 13–25 min, inside the anchor wait |
| Receipt proof | seconds: one block header and the block's receipts | the same |
| `finalizeDeposit` and the credit | under a minute; at most `--credit-timeout-s` | the same |
| **End to end** | **~17–23 min, plus the owner's reaction** — an estimate summed from the rows above, not a measured run | **~40–80 min** — an estimate from the rows above |

On Arbitrum One the assertion comes about once an hour and covers blocks up to
about an hour before it, so the anchor takes about 2–2.5 hours there.

With owner anchors disabled, the light client anchors a block once it is
finalized and the next checkpoint is proven: at least two epochs (~13 minutes
on Sepolia) plus the light-client relayer's delay. That mode has its
[own conditions](#when-only-the-light-client-anchors).

Leave the run going. If it is interrupted, `--resume` picks it up where it
stopped.

### Operations, resume and abandon

Each deposit is an **operation**: an id printed right after preflight —
`operation <op-id> (keep it: --resume <op-id> continues this deposit)` — and a
record, `<state-dir>/<op-id>.json` (mode 0600), written before every step that
could make it wrong: before the wallet is asked for the deposit, before the
first `finalizeDeposit`. Ctrl-C, SIGTERM and SIGHUP end a run cleanly: the
locks are released, the record keeps the last stage,
and the exit code follows it — 2 before the deposit was requested, 30 while
its transaction is unknown, 31 once it is confirmed, 32 once it is anchored,
34 after that. An operation that has already ended answers as its run did: a
closed one with its recorded code and message (22, 35 and so on), a credited
one with its summary and exit 0.

`--resume <op-id>` continues from the first unfinished step and checks only
what that step still needs. It first compares the command line and the
profile with the record — the EVM chain and bridge, the Acki Nacki bridge
account, and the Acki Nacki network (scheme, host and port of
`--gql-endpoint`) — and refuses a mismatch with exit 2 before doing anything:
under another profile, a resume could finalize the same deposit through
another bridge. A finished operation answers from its record: a credited one
with its summary, a failed one with its exit code and message. A state
directory that cannot be opened, or a record that cannot be read, is exit 34:
how far the operation got is unknown. The operation's lock,
`<state-dir>/<op-id>.lock`, held by another run is exit 3. A lock that cannot
be taken for any other reason leaves the record to answer, read without the
lock: a finished operation as above, any other with the exit code an
interrupt at its stage gives (2 only if the deposit was never requested), and
the operation is left as it is until the lock is fixed.

The EVM chain and bridge, the Acki Nacki bridge, the recipient and the work
directory come from the record, so a finished or failed operation is answered
with `--state-dir` alone, and `--abandon` needs nothing else either. The other
settings are asked for only when the operation needs them: `--rpc-url` and
`--gql-endpoint` to go on with an operation that has not ended. A missing one
is named in the message, with the exit code an interrupt at the operation's
stage gives (30 to 34). A receipt proof that is gone from the work directory
is built again. An operation that a CLI from before the receipt proof left
after its Halo2 proof resumes by building the receipt proof; the old
`proof.bin` and `public_inputs.bin` are not read, and can be deleted.
`--resume <depositId>` needs `--bridge-address` as well: a deposit id is
unique only within its bridge.

An operation that stopped in the anchor wait or after the anchor may have
been finalized meanwhile, by the operator's relayer. A resume of it first
passes its own checks, in this order: the command line against the record,
then the chains and the Acki Nacki bridge. A command
line that contradicts the record, or an RPC on another chain, is exit 2 as
above; any other refusal there takes the stage's exit code (31 in the anchor
wait, 32 after the anchor), even if the deposit was finalized meanwhile.
Then, in the anchor
wait on every poll once the receipt is read, before the anchor and the
pause, and before the send, the resume looks whether the deposit is
finalized already. If it is, the resume builds the receipt proof, sends
nothing and confirms the credit; a bridge paused since, or an anchor
withdrawn since, does not hold it.

**After exit 30.** The wallet was asked for the deposit and its transaction
was not found within `--recovery-window-s`: it may be pending, stuck, or never
sent. Until that is settled, a new deposit with the same network, bridge,
`--to` and amount, or from the same sender, is refused with exit 3 — a second
deposit is not requested while the first one's outcome is unknown.

1. Look for the deposit in the wallet's activity.
2. If it is there, pending or mined: `ackinacki-bridge deposit --resume
   <op-id>`. A resume searches without a time window.
3. If exit 30 listed candidates — several transactions could be this deposit,
   or the wallet's hash is not visible and another deposit took its nonce —
   find yours in the wallet and run `--resume <op-id> --tx-hash <hash>`. The
   hash is checked (the sender, success, a `Deposit` of this bridge, not
   claimed by another operation) before it is bound.
4. If you have made sure the wallet never sent it: `ackinacki-bridge deposit
   --abandon <op-id>`. That lifts the block on new deposits. Should the
   transaction turn up after all, `--resume <op-id>` still continues it; if its
   hash was never recorded, that takes `--tx-hash`.

The CLI never repeats step 4: sending the deposit again would be a second
deposit. A deposit transaction the wallet replaced or cancelled in a finalized
block closes the operation with exit 20: nothing was deposited.

**Why `--state-dir` must not change.** The records, their locks and the claims
(which transaction belongs to which operation) all live in the state
directory. An operation in another directory is invisible: `--resume` cannot
find it, and the checks that stop a second deposit while the first one's
outcome is unknown do not see it. Keep one state directory per sender, and do
not move it or point the profile elsewhere while an operation in it is
unfinished. For the same reason neither `--state-dir` nor `--work-dir` falls
back to the current directory. With `HOME` unset or empty (systemd, cron, many
containers) every `deposit` run needs `--state-dir`, and a new deposit or a
dry run `--work-dir` too, as absolute paths that persist between runs;
without them it is refused with exit 2.

### Deposit exit codes

| Code | Meaning | Your USDC | What to do |
|------|---------|-----------|------------|
| 0 | The credit is confirmed by the deposit's identity, by this run or an earlier one; or `--dry-run` passed | on Acki Nacki | — |
| 2 | Refused before the deposit was requested: preflight, including a paused bridge on either side and a USDC balance below the amount; a filesystem without `flock`; a `--resume` or `--abandon` whose command line contradicts the operation's record. Also the EVM bridge paused, or the deposit's gas estimate reverting, right before the request — by then an `approve` may have been sent | not moved; `approve` gas may be spent | fix what the message names, run again |
| 3 | Another deposit holds the state directory; an operation with an unknown outcome exists for the same deposit or the same sender; the operation is being run by another process | untouched by this run | wait for the other run, or `--resume` / `--abandon` the operation the message names |
| 20 | Wallet: not paired, rejected, timed out; a smart-contract account (code, or a signature not made with the account's key); or the wallet replaced the deposit transaction in a finalized block | untouched | pair again, from a plain account |
| 21 | `approve` reverted, was rejected, would revert, or did not show on chain within `--pair-timeout-s` — or could not be confirmed within it, the RPC failing, with its last error; or the wallet set a spending limit below the amount | not moved; `approve` gas may be spent | fix the cause, run again |
| 22 | The deposit transaction reverted on the EVM side, or succeeded without a `Deposit` event of the bridge | not taken; gas spent | read the cause it names, run again |
| 30 | The wallet was asked; the transaction was not found in the recovery window | possibly in flight | [after exit 30](#operations-resume-and-abandon) |
| 31 | The deposit is confirmed; the Acki Nacki side (the anchor, or a paused bridge) did not come in time | in the EVM bridge | `--resume <op-id>` later |
| 32 | The receipt proof could not be built — the RPC failed, or its header or receipts do not match the anchored block; or `finalizeDeposit` could not be built, with no earlier send in doubt | in the EVM bridge | fix the RPC the message names (it must serve `eth_getBlockReceipts`), `--resume <op-id>` |
| 33 | The Acki Nacki bridge refused `finalizeDeposit` | in the EVM bridge | 222: `--resume <op-id>` once the owner restores the allowlist; 244, 300–305, 307, 308: the bridge does not accept this receipt or its log — keep the work directory (`receipt_proof.json`) and report it; other codes: report them |
| 34 | `finalizeDeposit` was sent and the credit was not confirmed in time; or step 8 ran out of time with a send in doubt; or, after a refused confirmation, the run stopped — its sends spent, or the released voucher not seen gone in time — while a `finalizeDeposit` of the operation had no answer, the bridge's events could not be read, or a voucher still stood at the deposit's address; or a `--resume` could not open the state directory or read the operation's record | unknown | `--resume <op-id>`; never make a new deposit instead |
| **35** | **The deposit is on chain but the Acki Nacki bridge cannot finalize it from the CLI's external message (it needs the operator's wallet, or no message can finalize it), or it is not the deposit that was requested** | **in the EVM bridge** | [hand it to the operator](#handing-a-deposit-to-the-operator) |
| **37** | **The voucher exists and the bridge transaction that should have minted (USDC) or unlocked (NACKL) the credit aborted. A bridge in working order pays a confirmation or refuses it (38): an abort means the bridge or the network is misconfigured** | **USDC: in the EVM bridge, beyond a retry; only the operator can pay it out. NACKL: burned on the EVM chain and still locked on the AN bridge; no call in this version pays it out** | [hand it to the operator](#handing-a-deposit-to-the-operator) |
| **38** | **The deposit is proven, but the AN bridge could not pay it when its voucher confirmed it: less NACKL was locked for its chain (236) or the token is not registered (241). The CLI sent `finalizeDeposit` again, twice at most, and the bridge refused each send, before accept (236, 231 or 224) or when the voucher confirmed it** | **nothing paid; the bridge released the voucher** | `--resume <op-id>` once the bridge has room for it sends `finalizeDeposit` again, twice at most as well, and confirms the credit |

`--resume <op-id>` continues 30–34 and 38. 22, 35 and 37 close the operation for
good, and it blocks no new deposit. The withdrawal codes 10–13 never come from
`deposit`.

### Handing a deposit to the operator

Exit 35 and exit 37 are final: the CLI cannot move the USDC any further. It
prints what the operator needs, and `--resume <op-id>` prints it again from the
record.

- **Exit 35, a deposit the bridge cannot finalize from an external message** —
  the `Deposit` log is not in the shape the Acki Nacki bridge reads, or the
  transaction sits past index 65535 of its block or the log past index 65535 of
  its receipt. These can never be finalized. The USDC is in the EVM bridge,
  which has no refund.
- **Exit 35, a deposit that needs a wallet** — found at step 7, the bridge
  could not check the receipt proof within the 500 000 gas an external message
  may spend before the bridge accepts it, but it fits one transaction (10 000 000
  gas): the deposit's transaction carried more than about 126 to 149 ERC-20
  transfers. The message says the bridge operator's relayer finalizes it from its
  wallet, or anyone can with `deposit-relayer prove-one` and `deposit-relayer
  finalize-one --an-wallet`. Give the operator the details the CLI prints; the
  deposit is not lost.
- **Exit 35, no message can finalize it** — the check takes more gas than one
  transaction may spend (10 000 000), or the CLI's own external message is too
  long for one request (over 64 916 base64 characters). Nobody can finalize the
  deposit by a message. The operator makes no mint for it: its voucher is
  unspent, and a message that later gets through would credit it a second time.
  The USDC stays in the EVM bridge.
- **Exit 35, not the deposit that was requested** — `the wallet broadcast a
  deposit that differs from the request`, with the actual amount and recipient
  next to the requested ones. You changed the amount in the wallet, the wallet
  altered the arguments (it happens with EIP-681), or the wallet sent the call
  through its own contract. The CLI does not finalize a deposit you did not
  ask for. The operator or the operator's relayer can finalize it to the
  recipient in its call data.
- **Exit 37, an aborted confirmation** — the voucher is spent, so the deposit
  cannot be finalized again, and nothing was paid. This is not an outcome the
  bridge reaches on its own: it pays a confirmation, or refuses it and releases
  the voucher, and the CLI finalizes a refused deposit again. An abort means the
  bridge or the network is misconfigured — for example, the owner replaced the
  voucher code while this confirmation was on its way, the network stopped
  listing the bridge as a special account, or the bridge has no SHELL for the
  payout. The operator
  fixes the cause, which otherwise aborts every later deposit too, and then
  settles this one: `contracts/an/README.md`, *An aborted confirmation*, says
  how for USDC and why NACKL needs new bridge code.

Give the operator the deposit's transaction hash, its `depositId`, the amount
and recipient actually deposited, the EVM bridge address and the operation id;
for exit 37 also the Acki Nacki bridge transaction the message names. The
record holds all of it, though not all in the same place:

```bash
jq '{op_id, bridge: .params.bridge, tx: .tx.tx_hash,
     requested_units: .params.amount_units, requested_to: .params.to,
     deposit_id: .deposit.deposit_id, detail: .failure.detail}' <state-dir>/<op-id>.json
```

- `detail` is the message the run ended with. After exit 35 its `Give the
  bridge operator:` line carries the transaction, what it deposited — every
  `depositId` with its amount and recipient, as `deposited: depositId …, …
  USDC units to account …` — the bridge and the operation; after exit 37 it
  names the `depositId`, amount, recipient, EVM bridge, chain, operation
  and the Acki Nacki bridge transaction that aborted.
- `deposit_id` is set only after exit 37. After exit 35 it is `null`: the
  operation was closed before the deposit was recorded, so take the
  `depositId` from `detail`.
- `requested_units` (micro-USDC) and `requested_to` are what was asked for.
  For exit 37 and for a deposit the bridge cannot finalize that is also what
  was deposited.
  When the amount, recipient or sender differs from the request, the `Give
  the bridge operator:` line has what was deposited, and the sentence before
  it has both: `… units to account … from … were deposited, … were
  requested`.

### When a bridge is paused

Each side has an owner switch.

- **The EVM bridge** (`AckiNackiBridge.paused()`): `deposit()` reverts with
  `BridgePaused` while it is on. Preflight refuses (exit 2), and the CLI checks
  again right before it asks the wallet for the deposit, so a pause set during
  pairing or `approve` ends the run with exit 2 before the deposit is
  requested; an `approve` already mined stays, and the next run skips it. A pause
  that lands between that check and the transaction reverts it: exit 22, gas
  spent, no USDC taken. Run again once the owner lifts it.
- **The Acki Nacki bridge** (`isPaused()`): preflight refuses a new deposit
  (exit 2), since it would not finalize until the pause is lifted. Once the
  deposit is made, a pause is waited out, in step 6 and before every
  `finalizeDeposit`, with the status `the bridge is paused by its owner;
  deposits finalize once it is lifted` — within `--anchor-timeout-s` (exit 31,
  resumable). A deposit somebody finalized before the pause — the operator's
  relayer, while the run was stopped — does not wait for it: the CLI looks for
  that before the pause, and confirms the credit.

### Locks need `flock`

`deposit` keeps two `flock` locks, which the kernel releases when their
holder dies: `<state-dir>/deposit.lock` (one run at a time from the check for
unfinished operations to the confirmed deposit, so two runs cannot both ask a
wallet) and `<state-dir>/<op-id>.lock` (one process per operation, `--resume`
and `--abandon` included). **So `--state-dir` must be on a filesystem that
supports `flock`.** On one that does not — NFS without a lock daemon, some FUSE and
container overlay mounts — `deposit` refuses with exit 2 before the wallet is
asked, and names the directory. Here it differs from `withdraw`, which carries
on without its lock and relies on its record: for a deposit the lock is what
keeps two runs from requesting the same deposit, and records alone cannot.

### Minimum bridge version

The CLI sends `finalizeDeposit` again whenever an earlier send's outcome is
unknown, and that is only safe on an Acki Nacki bridge that cannot mint one
deposit twice, whatever happens to its voucher code. The first such bridge
version is the build constant `MIN_BRIDGE_VERSION`
(`src/deposit/an_preflight.rs`). Preflight reads the bridge's `getVersion()`
and refuses an older bridge with exit 2. `--resume` refuses it as well, with
the exit code of the operation's stage, since the deposit may be on chain
already. This build also requires the registry-format-3 ABI: deploy the matching AN contract and
CLI together; an older ABI is refused when its getters cannot be read. The deprecated
USDC `maxTvl` is no longer a configuration argument or getter field.
The minimum source version is `1.20.0`, the bridge the CLI's gas estimate for the
receipt proof is fitted to; 1.19.0 and older check a receipt at another cost,
1.18.0 and older also answer the limit getters this build reads
(`getWithdrawalWindow`, five-field token configs, `getDepositLimits` as
`(dailyLimit, outstanding)`, plus the separate `getNacklMaxTvl`) in another shape, and the oldest expect a
Halo2 proof this CLI no longer makes. `withdraw` preflight refuses an older
bridge as well. A bridge newer than the newest this build was checked against
(`NEWEST_KNOWN_BRIDGE_VERSION`, `1.24.0`) is refused by a released CLI too,
since its `finalizeDeposit` may take other arguments. A source build with `--features dev-unfixed-bridge`
turns the refusal of a newer bridge into a warning.

A build whose `MIN_BRIDGE_VERSION` is unset refuses every bridge: `this build
does not know which bridge version it needs`, and `--features
dev-unfixed-bridge` turns that refusal into a warning (`development build …
never ship this build`). The release pipeline refuses to build a tag in that
state, so a released CLI always names its minimum. No flag lifts either
refusal in a released binary.

### When only the light client anchors

`getLightClient(chainId)` returns the light client of a source chain, and
`getAnchorConfig()` the one deployed last together with its owner-anchor
flag. The deposit's own chain is
`isOwnerAnchorsEnabled(chainId)`: after an L1 flip, L2 deposits keep the
owner writer.

- **Owner anchors enabled on this chain** (the shellnet deploy, and every
  L2 after an L1 flip): the owner anchors the deposit's block by hand, with
  no time limit. The light client may anchor it too; preflight checks
  whether it could, but only to word the status line.
- **Owner anchors disabled on this chain** (the light client's L1 after
  `disableOwnerAnchors`): only the light client anchors, and the owner can
  no longer help on that L1. Preflight lets a deposit through only if the
  light client demonstrably anchors blocks a deposit can use, and otherwise
  refuses with exit 2, naming the first check that failed:
  1. the light client follows the deposit's chain (`getConfig().l1ChainId`) —
     never the case for an L2, which the light client does not cover;
  2. the bridge accepts the light client's head block under its real hash;
  3. ancestry works and reaches the bridge after the switch: a block between
     two checkpoints, newer than the last `disableOwnerAnchors` or
     `disableOwnerAnchorsOn`, is anchored in the bridge; the light
     client's head is at most 1536 s behind the EVM
     chain's finalized head; its latest ancestry checkpoint is at most 768 s
     behind its head. The bounds are build constants, not flags.

  Ancestry runs on Acki Nacki once the light client hashes headers with the
  `KECCAK256` instruction ([docs/eth-light-client.md](../../docs/eth-light-client.md)).
  Check 3 does not look at the deposit's own block. It asks whether the light
  client's own event history carries an `AncestryAccepted` with new hashes
  since the switch-off, whether the bridge accepted the block before that
  event's checkpoint, and whether the head and the event are fresh enough. A
  deposit in a block no span covers passes check 3, and then `finalizeDeposit`
  is refused with `ERR_UNKNOWN_BLOCK` (224), which `deposit/refusals.rs:85`
  maps back to the anchor wait: the depositor gets a wait that runs to
  `--anchor-timeout-s` and exit 31, with the funds already locked in the EVM
  bridge. With owner anchors off nothing can admit that block until ancestry
  covers it. The CLI starts accepting deposits by itself once the checks pass;
  that needs no new CLI release.

**The residual risk of this mode.** Preflight only shows that ancestry worked
recently. If it stops after the deposit is made, the block is not anchored
until ancestry runs again, and the owner cannot anchor it instead. The CLI
keeps checking the same freshness bounds while it waits; once the checkpoint
covering the deposit is proven and ancestry has not reached the block, the
status line says that the light client's ancestry has stopped and the operator
must restart it. The wait then runs to `--anchor-timeout-s` (exit 31,
resumable). The deposit stays in the EVM bridge, and only the operator can get
ancestry going again.

## Layout note

Physical crate at `crates/ackinacki-bridge/`. Symlinked into the
`bridge-prover-libraries` sub-workspace at
`crates/bridge-prover-libraries/ackinacki-bridge/` so it can depend on
the halo2-heavy prover crates while remaining excluded from the root
workspace. Building via `cargo run --release -p ackinacki-bridge
--manifest-path ../bridge-prover-libraries/Cargo.toml -- …` (as in
Step 4) drives cargo through the sub-workspace and drops the binary
at `../bridge-prover-libraries/target/release/ackinacki-bridge`.

Vendored ABIs live under `abi/`:
- `USDCBridge.abi.json` — the Acki Nacki bridge: the `initiateWithdrawal`
  body cell, and for `deposit` its getters, `finalizeDeposit` and its events
- `UpdateCustodianMultisigWallet.abi.json` — for the outer `sendTransaction`

`deposit` also compiles in `DepositVoucher.tvc` and its ABI from
`contracts/an/0.81.0_compiled/exchange/` and the light-client ABI from
`contracts/an/0.81.1_compiled/exchange/`: the voucher's address is computed
from its code.
