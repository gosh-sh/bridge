# Shellnet E2E — beacon light client (PR #36)

Operator procedure on n14 + shellnet. This is the M6 E2E for this PR, not a
follow-up ticket.

tvm-sdk#284 co-deploys with this contract (every node on the opcode decider).

## Preconditions

- Docker / live AN cluster GraphQL on n14 (`http://localhost/graphql`) **or**
  shellnet GraphQL.
- Hermez SRS at `STEP_SRS_PATH` (opcode is Hermez-keyed).
- `eth-light-client-prover` + `crates/eth-light-client-relayer` synced to this
  branch.
- `EthBeaconLightClient` deployed from the bridge (`deployLightClient`).
  Set `AN_USDC_BRIDGE` and use an unprivileged `AN_KEYS_PATH` on the daemon host.
- Build with `cargo build --release --features live-submit` in the relayer crate.
  Run [`bridge-owner`](../../crates/eth-light-client-relayer/README.md#owner-operations)
  on the owner's machine with a separate environment.
- Both owner keys remain trusted after the flip: upgrades and client replacement
  remain available. After a bridge upgrade, restore configuration and repeat the
  intended per-chain flips; check `isOwnerAnchorsEnabled(chainId)`.

## Steps

1. `eth-lc-relayer beacon-watch --beacon-url $BEACON_URL` — slots parse.
2. `bridge-owner set-gloas-fork-slot --slot 11296768` (Sepolia; mainnet
   `16179200`). Required after
   `deployLightClient` (and again if the published slot later changes);
   `submitUpdate` and `submitRotate` revert 256 until it runs. The daemon
   does not set it. Then `bridge-owner set-fork-schedule` with two beacon
   URLs of different operators: both calls revert 263 until it runs, and
   265 past an Ethereum fork the schedule does not hold.
3. `eth-lc-relayer prove-one --beacon-url $BEACON_URL --step-prover-bin … --srs-path … --out-dir ./bundle`
   on **n14** (~k=19, tens of GB). `COMMITTEE_JSON_PATH` is filled by the
   relayer from `light_client/updates`. Synthetic OsRng committee is a bug.
   Verify the signing committee independently, then bootstrap on the owner's machine
   with `bridge-owner set-committee --bundle-dir ./bundle`.
4. `eth-lc-relayer submit-one --bundle-dir ./bundle …` — `submitUpdate` ACCEPTED,
   `getHead` matches the proven execution hash.
5. Independent Ethereum node: that hash is canonical and its block is not above the node's
   `finalized` block (`scripts/deposit_anchor_params.py` checks both).
6. Sepolia (or local) `deposit` whose receipt is **in that checkpoint block**
   → `deposit-relayer prove-one` → `finalizeDeposit` ACCEPTED.
7. For a deposit in a non-checkpoint block of the same epoch:
   `eth-lc-relayer submit-ancestry --eth-rpc-url $ETH_RPC_URL
   --checkpoint-hash 0x<newer> --older-anchor-hash 0x<older>` then
   `finalizeDeposit`. `ancestry-one` only reports whether the block sits on the
   parent chain of a checkpoint; coverage also needs both ends of the span
   proven and the span sent (`docs/eth-light-client.md` §3.4).
8. Period boundary: the daemon proves the rotate of the contract's period
   in the background as soon as the beacon serves its `/updates` hand-off
   (about 1.5 h on n14 with the first keygen, see `docs/eth-light-client.md` §5) and sends
   `submitRotate`; `getCommitteeState` then reports the next period. Its
   transcripts are `logs/rotate-<period>-<stage>-*.log`. A bundle proved
   elsewhere still goes through `eth-lc-relayer submit-rotate --state-dir`.
9. Only for a deliberate test flip, run `bridge-owner flip-owner` on the owner's machine.
   The Gloas pin is a setting, not a gate
   (step 2). After it, deposits outside checkpoint blocks and from L2s
   have no L1 owner writer; read
   `scripts/ursus/flip_deposit_to_light_client.md` first. Confirm
   `getLightClient(l1ChainId) != 0` for the chain under test and owner flags
   are off.

Negative: a privately mined `Deposit` whose `blockHash` is not on the parent
chain of a proven checkpoint must still revert `finalizeDeposit`.
