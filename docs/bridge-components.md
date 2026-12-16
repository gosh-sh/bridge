# Bridge components

> **Verified against `bfbd83d4` and the component documentation update in `8a88fd9c`,**
> with bridge-audit#163 updates for committee expiry, trusted checkpoint recovery and ancestry
> provenance. The NACKL/ERC-20 connections and voucher release from PR #189 are retained.
> Changed light-client and relayer connections cite stable symbols; other references retain
> the baseline commit's line numbers. BRI-217 AN connections below were rechecked
> against base `7d3a9958` plus the current split changes; they cite stable functions.

A UML component diagram of the bridge topology for Arbitrum Sepolia: the contracts on the
three chains, the relayers and the end-user CLI between them, and the interfaces that connect them.

The current candidate uses the dedicated `eccBridge` account `0:1c…1c`
(32 `1c` bytes), in dapp 0. This is a first deployment boundary, not a claim
that an existing Arbitrum deployment has been rebound. The original Exchange
1.0.4 at `0:1a…1a` and its TIP-3 wallet remain unchanged and outside this
EVM flow. Current defaults are in
`crates/ackinacki-bridge/config/bridge_config.local` and
`crates/bridge-relayer-daemon/src/bin/relayer.rs` (`DEFAULT_AN_TOKEN_BRIDGE`);
the contract binding is `contracts/an/exchange/modifiers/modifiers.sol`
(`USDC_BRIDGE_ADDRESS`). Existing EVM contracts keep their immutable withdrawal
identity and require a matching deployment for `1c` proofs.

![UML component diagram of the bridge](bridge-components.svg)

## Notation

- **«component»** — a program: a relayer, the CLI, a prover, an RPC node. **«component, contract»**
  — a smart contract on a chain. **«external»** — a third-party service.
- **Frame with a tab** — a chain. The contracts sit inside their chain; the relayers and the CLI sit
  between the chains.
- **Ball** — an interface a component provides, labelled with its name. **Socket** (the half circle
  around a ball) — a component that uses it. When several components use one interface, each gets its
  own ball with the same label.
- **Color** — each relayer and the CLI has its own: its box and every connection it makes.
- **Dashed arrow** — a dependency: a process the component starts, a library it links, or a contract
  that reads another. The operator's wallet is drawn this way too, for the call it forwards to
  `eccBridge`.
- Writes are drawn to the contract interface they call; physically they go through the chain's node:
  the RPC node on Arbitrum, the Block Manager's `REST /v2/messages` on Acki Nacki. Reads go through the
  RPC node (Arbitrum, Sepolia) or the Block Manager (Acki Nacki). A getter called through the SDK
  downloads the account over `REST /v2/account` and runs locally; it does not go through GraphQL.
- `verify*` — the four verifiers `AckiNackiBridge` calls: `verifyPrimaryAttestation`,
  `verifyFallbackAttestation` and `verifyLayerHashesMovement` for `verifyBlock` (the first two also
  for `applyBkSetUpdate`), `verifyWithdrawal` for `withdrawByProof`. `transfer*` — `transferFrom` on deposit, `transfer` on payout. The bridge
  also calls USDC's `approve`: for the AAVE pool before `supply`, for the successor bridge in
  `migrateTreasury`. NACKL on Arbitrum is the ERC-20 `NacklToken`
  (`contracts/ethereum/src/NacklToken.sol:8`): OpenZeppelin `ERC20`, `ERC20Burnable` and `Ownable`,
  9 decimals (`:16`), `mint` for its owner only (`:20`). The bridge calls `burnFrom` on deposit and
  `mint` on payout; it is the token's owner and hands the ownership over with `transferOwnership` in
  `migrateToken`; what that handover does to the old and the new bridge is in
  [`NACKL-bridge-extension.md`](NACKL-bridge-extension.md) §5 (NB-EVM-10, NB-EVM-11) and §6.
- **test market** — the AAVE V3 deployment on Arbitrum Sepolia. The bridge is deployed with its
  pool and aUSDC (`contracts/ethereum/script/ArbitrumSepoliaAave.sol:12`, `:13`), never a mock.

## Connections

Paths are relative to the repository root.

| From | To | Interface | Call site |
|---|---|---|---|
| `ackinacki-bridge` (CLI) | USDC, NACKL | `approve` | `crates/ackinacki-bridge/src/deposit/evm.rs:288` |
| `ackinacki-bridge` (CLI) | `AckiNackiBridge` | `deposit` | `crates/ackinacki-bridge/src/deposit/evm.rs:277` |
| `ackinacki-bridge` (CLI) | `deposit-receipt` | library: `fetch` | `crates/ackinacki-bridge/src/deposit/evm.rs:809` |
| `ackinacki-bridge` (CLI) | `eccBridge` | `finalizeDeposit` | `crates/ackinacki-bridge/src/deposit/an.rs:773` |
| `ackinacki-bridge` (CLI) | user multisig | `sendTransaction` carrying `initiateWithdrawal` | `crates/ackinacki-bridge/src/burn.rs:267`, payload `burn.rs:497` |
| `ackinacki-bridge` (CLI) | Block Manager | `REST /v2/account`, `/v2/messages`: getters, `finalizeDeposit`, `sendTransaction` | getters `crates/ackinacki-bridge/src/deposit/an.rs:501`, `deposit/an_preflight.rs:90`, `:333`, `:384`, `:512`; messages `deposit/an.rs:857`, `burn.rs:359` |
| `ackinacki-bridge` (CLI) | Block Manager | GraphQL: `account`, its `messages` and `transactions`, `message`, `transaction`, `block`, `blockByHeight` | deposit `crates/ackinacki-bridge/src/deposit/an.rs:527`, `:590`, `:610`, `:622`, `:635`; withdrawal `crates/bridge-relayer-daemon/src/withdraw_e2e/capture.rs:73`, `:142`, `:236`, `crates/bridge-prover-libraries/bridge-event-witness/src/enrich.rs:500`, client at `crates/ackinacki-bridge/src/orchestrator.rs:281` (`withdraw proof`) and `:1060` |
| `ackinacki-bridge` (CLI) | WalletConnect relay | wss | `crates/ackinacki-bridge/src/deposit/args.rs:407`, `deposit/wc/mod.rs:168` |
| `ackinacki-bridge` (CLI) | `AckiNackiBridge` | `withdrawByProof` | `crates/bridge-relayer-daemon/src/bridge.rs:1031`, called from `crates/ackinacki-bridge/src/orchestrator.rs:1583` |
| `ackinacki-bridge` (CLI), `relayer daemon-live`, `relayer daemon-withdraw-live` | `aggregate-proof` | process | started at `crates/bridge-relayer-daemon/src/aggregator.rs:621`; the CLI hands it the binary at `crates/ackinacki-bridge/src/orchestrator.rs:1280`, `daemon-live` at `crates/bridge-relayer-daemon/src/bin/relayer.rs:2747`, `daemon-withdraw-live` at `:2857` |
| `deposit-relayer daemon` | `deposit-receipt` | library: `fetch` | `crates/deposit-relayer-daemon/src/witness.rs:161` |
| `deposit-receipt` | Arbitrum RPC node | JSON-RPC: `eth_getTransactionReceipt`, `eth_getBlockByHash`, `eth_getBlockReceipts` | `crates/deposit-receipt/src/lib.rs:791`, `:798`, `:811`; through the caller's provider, so the same RPC node the CLI or the daemon uses |
| `deposit-relayer daemon` | `eccBridge` | `finalizeDeposit` | `crates/deposit-relayer-daemon/src/submitter.rs:1017`, through `crates/acki-nacki-interface/src/tvm_client.rs:134` (`call_contract`) |
| `deposit-relayer daemon` | operator's wallet (`UpdateCustodianMultisigWallet` 1.x or `_v2` 2.x, one custodian) | `sendTransaction` carrying `finalizeDeposit`, for a deposit an external message cannot carry | `SdkWalletIo::sign` and `SdkWalletIo::send` in `crates/deposit-relayer-daemon/src/wallet/sdk.rs` |
| operator's wallet | `eccBridge` | `finalizeDeposit` as an internal message with the value that pays for the receipt check | `internal_message` in `crates/deposit-relayer-daemon/src/wallet/sdk.rs` |
| `deposit-relayer daemon` | Block Manager | `REST /v2/account`, `/v2/messages`: `isAcceptedBlockHash`, `finalizeDeposit`, the wallet's message and its getters; GraphQL: `account` (the bridge, the deposit's voucher and the wallet's state), the voucher's `transactions`, the bridge's ExtOut `messages` (`DepositFinalized`), `transaction` and `message` (the transactions `finalizeDeposit` set off, and the events of the voucher's callback, `DepositFinalized` or `DepositRefused`), the wallet's and the bridge's transactions | `crates/deposit-relayer-daemon/src/submitter.rs:1032`; GraphQL `submitter.rs:314`, `:342`, `:833`, `:871`, `:710`, `:737`, `:784`, `:836`; the wallet's reads in `SdkWalletRead` and `SdkWalletIo` in `crates/deposit-relayer-daemon/src/wallet/sdk.rs`; through `crates/acki-nacki-interface/src/tvm_client.rs:117` (`get_account`), `:141` (`process_message`), `:353` (`account`), `:455` (`transactions`), `:472` (`messages`), `:310` (`transaction`, `message`), `:413` (`transaction` with its `out_messages`, the callback's events), `:370` (`account_transactions`), `:435` (`account_state_at_index`, the wallet's `_timestamp`) |
| `relayer daemon-withdraw-live` | `AckiNackiBridge` | `withdrawByProof` | `crates/bridge-relayer-daemon/src/bridge.rs:1031`, called from `crates/bridge-relayer-daemon/src/withdraw_claimer.rs:676` |
| `relayer daemon-withdraw-live` | Block Manager | GraphQL: the bridge account's `messages`, `block`, `blockByHeight` | `crates/bridge-relayer-daemon/src/withdraw_claimer.rs:448`, the witness through `crates/bridge-prover-libraries/bridge-event-witness/src/enrich.rs:499`; client at `crates/bridge-relayer-daemon/src/bin/relayer.rs:2805` |
| `relayer daemon-live` | `AckiNackiBridge` | `verifyBlock` | `crates/bridge-relayer-daemon/src/bridge.rs:1924` |
| `relayer daemon-live` | `AckiNackiBridge` | `applyBkSetUpdate` | `crates/bridge-relayer-daemon/src/bridge.rs:1141` |
| `relayer daemon-live` | Block Manager | GraphQL: `blocks`, `blockByHeight`, `bkSetUpdates` | `crates/bridge-prover-libraries/bridge-prover-lib/src/live_driver/mod.rs:768`, `live_driver/bundle.rs:261`, `live_driver/bk_update.rs:116`, `crates/bridge-prover-libraries/bridge-gql-fetcher/src/bk_set_fetcher.rs:59`; the BK set at startup `crates/bridge-prover-libraries/bridge-prover-lib/src/bk_set_history.rs:71`, `:98`; client at `crates/bridge-relayer-daemon/src/bin/relayer.rs:2513` |
| `eth-lc-relayer arbitrum-anchors` | `ArbitrumBlockVerifier` | `proveBlock` | `crates/eth-light-client-relayer/src/arbitrum.rs:1576` |
| `eth-lc-relayer arbitrum-anchors` | `EthBeaconLightClient` | `submitAncestry` | `crates/eth-light-client-relayer/src/arbitrum.rs:1612` |
| `eth-lc-relayer arbitrum-anchors` | Block Manager | `REST /v2/account`, `/v2/messages`: `getL2Verifier`, `getConfig`, `getLightClient`, `isAcceptedBlockHash`, light-client `getHead`, `proveBlock`, `submitAncestry` | `crates/eth-light-client-relayer/src/arbitrum.rs:1445`, `:1468`, `:1527`, `:1556`, `:1589`, `:1576`, `:1612`; through `crates/acki-nacki-interface/src/tvm_client.rs:117` (`get_account`), `:141` (`process_message`) |
| `eth-lc-relayer daemon` | `EthBeaconLightClient` | `submitUpdate`, `submitRotate`, `submitAncestry`, `rePushAnchor`; operator `re-anchor-checkpoint` calls `reAnchorCheckpoint` | `crates/eth-light-client-relayer/src/submitter.rs`: `submit_update`, `submit_rotate`, `submit_ancestry`, `re_push_anchor`, `re_anchor_checkpoint` |
| `eth-lc-relayer daemon` | Block Manager | `REST /v2/account`, `/v2/messages`: light-client `getConfig`, `getGloasForkSlot`, `getCommitteeState`, `getTrustState`, `getHead`, `isProvenExecutionBlockHash`; bridge `getLightClient`, `isOwnerAnchorsEnabled`; and the calls above | `crates/eth-light-client-relayer/src/submitter.rs`: `get_trust_state`, `get_committee_state`, `get_head_finalized_slot`, `call_on`; transport: `crates/acki-nacki-interface/src/tvm_client.rs` |
| `eth-lc-relayer daemon` | `eth-light-client-prover` | process: step (`export_step_vk_blob`); the rotate in three stages, `export_shard_snark`, `export_step_snark`, `rotate_tree_n8` | `crates/eth-light-client-relayer/src/prover.rs:207`; `crates/eth-light-client-relayer/src/rotate.rs:537`, `:543`, `:550` |
| `AckiNackiBridge` | verifiers | `verify*` | `verifyBlock`: `contracts/ethereum/src/AckiNackiBridge.sol:1324`, `:1332`, `:1344`; `applyBkSetUpdate`: `:1476`, `:1484`; `withdrawByProof`: `:1913` |
| `AckiNackiBridge` | USDC | `approve` | `contracts/ethereum/src/AckiNackiBridge.sol:2425` (the AAVE pool), `:2207` (the successor bridge) |
| `AckiNackiBridge` | NACKL (ERC-20) | `burnFrom`, `mint`, `transferOwnership` | `burnFrom`: `contracts/ethereum/src/AckiNackiBridge.sol:1007`, in `deposit`. `mint`: `contracts/ethereum/src/NacklMint.sol:36`, in the library `NacklMint`, from `withdrawByProof` (`AckiNackiBridge.sol:1921`). `transferOwnership`: `NacklMint.sol:47`, from `migrateToken` (`AckiNackiBridge.sol:2247`) |
| `AckiNackiBridge` | Pool (AAVE V3) | `supply`, `withdraw` | `supply`: `contracts/ethereum/src/AckiNackiBridge.sol:2427`, from `deposit` at `:1017`. `withdraw`: `:2442`, `:2465`, from `withdrawByProof` through `_payFromTreasury` at `:1965`; and from the owner's `withdrawFromAave` (`:2061` → `:2465`), `harvestYield` (`:2128`) and `emergencyWithdrawAll` (`:2073`) |
| `AckiNackiBridge` | aUSDC (AAVE V3) | `balanceOf` | `contracts/ethereum/src/AckiNackiBridge.sol:2484` |
| `ArbitrumBlockVerifier` | `eccBridge` | `acceptBlockHashFromL2Verifier` | `contracts/an/exchange/ArbitrumBlockVerifier.sol`, `proveBlock` |
| `EthBeaconLightClient` | `eccBridge` | `acceptBlockHashFromLightClient` | `contracts/an/exchange/EthBeaconLightClient.sol`: `_notifySink` |
| `DepositVoucher` | `eccBridge` | `confirmTokenDeposit` | `contracts/an/exchange/DepositVoucher.sol`, `constructor` |
| `eccBridge` | `DepositVoucher` | `pay(tokenId)` with ECC | `contracts/an/exchange/eccBridge.sol`, `_confirmTokenDeposit` |
| `DepositVoucher` | recipient | Plain non-bouncing ECC payout | `contracts/an/exchange/DepositVoucher.sol`, `pay` |
| `eccBridge` | `DepositVoucher` | `release` | `contracts/an/exchange/eccBridge.sol`, `_confirmTokenDeposit` refusal branch after `_depositRefusal` |

`deposit-receipt` also tells which way a deposit can go: an external message (up to 500,000 gas of receipt
check), the operator's wallet (up to 10,000,000), or none. The CLI sends only the first; `deposit-relayer`
the first two.

Both the CLI and `deposit-relayer daemon` send `finalizeDeposit` for the same deposit; the second is
a no-op, because the `DepositVoucher` address is derived from the deposit's identity
(`contracts/an/exchange/eccBridge.sol:1112`) and a voucher is deployed once. A resend still goes
through `finalizeDeposit`'s own checks, which can refuse even a paid deposit: an unregistered token
(241), a token with deposits off (243), more NACKL than is locked for the chain (236), all before
any voucher (`contracts/an/exchange/eccBridge.sol:1096`, `:1097-1099`). If the voucher's
`confirmTokenDeposit` finds the token unregistered, or the NACKL lock or the bridge's NACKL short of
the deposit (`contracts/an/exchange/eccBridge.sol:830`), `eccBridge` calls `release`, the voucher
deletes itself (`contracts/an/exchange/DepositVoucher.sol:90`), and a later `finalizeDeposit`
deploys it again.

## Executables and state files

A UML deployment diagram at specification level: which executable manifests which process, and
which directory each process keeps its state in. Servers and containers are not drawn; the
container layout is in [`docker/README.md`](../docker/README.md).

![UML deployment diagram at specification level: executables, the processes they manifest and their state directories](bridge-executables.svg)

- **«executable»** — a UML artifact: the binary file. **«file»** — one file on disk.
  **«directory»** — a directory, with the files it holds drawn as artifacts inside it; `{op}` and
  `<key>` stand for one file per deposit or per withdrawal.
- **`{flag = …, env = …}`** — tagged values: the command-line flag and the environment variable that
  set the directory. `<state-dir>` is that flag's value: the daemons have no default and require it;
  in the containers of `docker/compose.yaml` it is `/data/state`. What each file holds is in the
  table below.
- **«manifest»** — the executable implements the process. **«use»** — the process reads and writes
  the files in the directory.
- A daemon's state is a directory (bridge-audit#132): the state file, its lock and the temporary
  file of its atomic write (`.tmp`, not drawn) are inside it. The flags that named the state file
  are gone; an old command line with `--state`, `DEPOSIT_RELAYER_STATE` or `RELAYER_STATE_PATH`
  fails with a migration hint.
- Every daemon also takes `--work-dir`, the files of a proof in flight, removed once read back, and
  `--log-dir`, its log one file per day and the prover transcripts. Neither holds state, and neither
  is drawn, with one exception: `eth-lc-relayer daemon` keeps a rotate in `<work-dir>/rotate-<P>/`,
  one directory per stage, until the contract has the rotate, so a restart proves only the stage
  that had not finished.
- One `relayer` executable runs two processes, the `daemon-live` and `daemon-withdraw-live`
  commands, each with its own state directory. One `eth-lc-relayer` executable runs two processes,
  the `daemon` and `arbitrum-anchors` commands.
  `eth-light-client-prover` is four executables from `eth-light-client-prover/examples`: the step
  and the rotate's three stages.
- Not drawn: the provers' own state, and the read-only inputs — SRS and keys (`--params-dir`,
  `--prover-dir`), verifier bytecode, ABIs. The exceptions are `<prover-dir>/rotate-keys/` and the
  step key directory: the provers write their proving keys there themselves.

| File | Holds | Default path | Code |
|---|---|---|---|
| `~/.bridge-deposit-state/` | `{op}.json`, the record of one deposit; `{op}.lock`, held while a run works on that deposit; `deposit.lock`, held from asking the wallet until the deposit is on chain, so one run does that at a time | `crates/ackinacki-bridge/src/deposit/args.rs:713` | `crates/ackinacki-bridge/src/deposit/store.rs:368`, `deposit/locks.rs:158`, `:129` |
| `~/.bridge-withdraw-state/` | `<key>.json`, the record of one withdrawal; `<key>.lock`, held while a run works on it | `crates/ackinacki-bridge/src/orchestrator.rs:2880` | `crates/ackinacki-bridge/src/idempotency.rs:991`, `:1151` |
| `deposit-relayer-state.json` | deposit ids processed and finalized (or parked), the outstanding ones, the scan cursor, the deposits waiting for a wallet (`wallet_deposit_ids`), the wallet's open sends (`wallet_attempts`) and send times (`wallet_send_times_unix`) | none, `--state-dir` is required: `crates/deposit-relayer-daemon/src/bin/deposit-relayer.rs:83` | `crates/deposit-relayer-daemon/src/dirs.rs:17`, `state.rs:180` |
| `deposit-relayer-state.json.lock` | an exclusive lock held while the daemon runs; a second one refuses to start | in the state directory | `crates/deposit-relayer-daemon/src/state.rs:935` |
| `./state/` (`daemon-live`) | `prover_state.json`: the layer windows, the BK-set commitment, the last key block applied; `prover_bk_set.json`, the BK set the prover holds, written before `prover_state.json`; `relayer-state.json`, the daemon's cursor, which `daemon-live` keeps only here and refuses another `--state-dir` for | `crates/bridge-relayer-daemon/src/bin/relayer.rs:419` | `crates/bridge-prover-libraries/bridge-prover-lib/src/bridge_state.rs:133`; `crates/bridge-relayer-daemon/src/live_source.rs:49`, `:50`; `crates/bridge-relayer-daemon/src/bin/relayer.rs:95`, `:1016` |
| `withdraw-claims.json` | every `WithdrawalInitiated` `daemon-withdraw-live` saw and where it stands: pending (waiting for the bundle that covers it, or for the next round after a failure, or for room in the daily withdrawal limit), paid, paid by someone else, or not for this bridge | `./state`, `--withdraw-state-dir`: `crates/bridge-relayer-daemon/src/bin/relayer.rs:492` | `crates/bridge-relayer-daemon/src/withdraw_claimer.rs:66`, `:174`, `:208` |
| `eth-lc-relayer-state.json` | the last finalized slot, the committee period, the header spans still owed, a rotation in flight, expired-signer and skipped-slot watermarks | none, `--state-dir` is required: `crates/eth-light-client-relayer/src/bin/eth-lc-relayer.rs:76` | `crates/eth-light-client-relayer/src/dirs.rs:21`, `state.rs:56` |
| `eth-lc-relayer-state.json.lock` | an exclusive lock held while the daemon runs; a second one refuses to start | in the state directory | `crates/eth-light-client-relayer/src/state.rs:153` |
| `eth-lc-relayer-state.json.steps/` | the checkpoints taken from the beacon node and not yet on the light client, one `<finalized slot>.json` each: the beacon answer, the committee, the signing domain; a file that does not parse is renamed `.unreadable` | beside the state file: `crates/eth-light-client-relayer/src/step_queue.rs:100` | `crates/eth-light-client-relayer/src/step_queue.rs:108`, `:142`; opened at `crates/eth-light-client-relayer/src/relayer.rs:309` |
| `STEP_KEY_DIR` | the step proving key, tied to the build of `export_step_vk_blob`: written by the first proof of a build, read by every later one; `step_key.lock`, shared while a run reads the key, exclusive while one generates it | `step-key/` next to the SRS: `eth-light-client-prover/examples/export_step_vk_blob.rs:218` | `eth-light-client-prover/examples/export_step_vk_blob.rs:240`, `:259`, `:359` |
| `<work-dir>/rotate-<P>/` | the rotate of period P: one directory per stage, `shard/`, `step/`, `tree/`, each written whole or not at all; removed once the contract is past P | none, `--work-dir` is required: `crates/eth-light-client-relayer/src/bin/eth-lc-relayer.rs:84` | `crates/eth-light-client-relayer/src/rotate.rs:163`, `:177`; removed at `crates/eth-light-client-relayer/src/relayer.rs:926`, `:1070` |
| `<prover-dir>/rotate-keys/` | the proving keys of every rotate stage and tree level, each tied to the build of its prover; written on the first rotate after an install or a binary upgrade, reused after that | none, `--prover-dir` is required when the daemon may rotate: `crates/eth-light-client-relayer/src/bin/eth-lc-relayer.rs:333` | `crates/eth-light-client-relayer/src/rotate.rs:482`; written by `eth-light-client-prover/src/key_cache.rs` |
| `arbitrum-anchors-state.json` | the parent-chain and deposit cursors, the deposits the bridge made up to the deposit cursor, the deposit blocks still pending, the slot proofs taken per batch, the proofs ready to send | none, `--state-dir` is required: `crates/eth-light-client-relayer/src/bin/eth-lc-relayer.rs:100` | `crates/eth-light-client-relayer/src/dirs.rs:23`, `arbitrum.rs:251` |
| `arbitrum-anchors-state.json.lock` | an exclusive lock held while the process runs; a second one refuses to start | in the state directory | `crates/eth-light-client-relayer/src/state.rs:153` |

## Not on the diagram

- The user's wallet itself (a WalletConnect app or a local key); only the WalletConnect relay the CLI
  talks to is drawn.
- `BlockHeaderOracle` and the prover's helper daemons.
- The libraries `NacklMint` and `WithdrawalWindow`: their functions are `public`, so each is deployed
  on its own and linked into `AckiNackiBridge`, which runs their code as itself (`DELEGATECALL`).
  The `mint` and `transferOwnership` that `NacklMint` sends to NACKL are drawn as the bridge's.
- ECC amounts on the deposit path: `eccBridge._confirmTokenDeposit` funds the authenticated
  voucher, and `DepositVoucher.pay` sends to the stored recipient. The bridge also returns a
  refused withdrawal's currency to its sender through `_refundWithdrawal`.
- Reads one contract makes of another, other than aUSDC's `balanceOf`: among them NACKL's `owner`
  and `decimals` (`contracts/ethereum/src/NacklMint.sol:22`, `:26`, `:34`) and USDC's `balanceOf`
  (`contracts/ethereum/src/AckiNackiBridge.sol:1947`).
- What the AAVE pool calls itself: it takes the USDC with `transferFrom` on `supply`, pays it out
  with `transfer` on `withdraw`, and mints and burns aUSDC. That is AAVE's code, not this
  repository's.
- `finalizeDeposit` deploying the `DepositVoucher`: the creation arrow is left out.

The unreleased deposit path is `eccBridge -> DepositVoucher -> eccBridge -> DepositVoucher -> recipient`.
`DepositFinalized` carries the voucher address; the CLI follows its payout before confirming delivery.
The executable process topology is unchanged; current account configuration targets
the dedicated bridge at `1c`, while historical deployments retain their original bindings.
