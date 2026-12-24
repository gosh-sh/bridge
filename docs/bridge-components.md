# Bridge components

> Checked against main `7e5a4d39` and the dedicated AN bridge in PR #201.
> Call sites use source files and operation names. Line numbers help locate them.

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
| `ackinacki-bridge` (CLI) | `deposit-receipt` | library: `fetch` | `deposit_witness` in `crates/ackinacki-bridge/src/deposit/evm.rs` |
| `ackinacki-bridge` (CLI) | `eccBridge` | `finalizeDeposit` | `crates/ackinacki-bridge/src/deposit/an.rs:773` |
| `ackinacki-bridge` (CLI) | user multisig | `sendTransaction` carrying `initiateWithdrawal` | `crates/ackinacki-bridge/src/burn.rs:267`, payload `burn.rs:497` |
| `ackinacki-bridge` (CLI) | Block Manager | `REST /v2/account`, `/v2/messages`: getters, `finalizeDeposit`, `sendTransaction` | getters `crates/ackinacki-bridge/src/deposit/an.rs:501`, `deposit/an_preflight.rs:90`, `:333`, `:384`, `:512`; messages `deposit/an.rs:857`, `burn.rs:359` |
| `ackinacki-bridge` (CLI) | Block Manager | GraphQL: `account`, its `messages` and `transactions`, `message`, `transaction`, `block`, `blockByHeight` | deposit `crates/ackinacki-bridge/src/deposit/an.rs:527`, `:590`, `:610`, `:622`, `:635`; withdrawal `crates/bridge-relayer-daemon/src/withdraw_e2e/capture.rs:73`, `:142`, `:236`, `crates/bridge-prover-libraries/bridge-event-witness/src/enrich.rs:500`, client at `crates/ackinacki-bridge/src/orchestrator.rs:281` (`withdraw proof`) and `:1060` |
| `ackinacki-bridge` (CLI) | WalletConnect relay | wss | `crates/ackinacki-bridge/src/deposit/args.rs:407`, `deposit/wc/mod.rs:168` |
| `ackinacki-bridge` (CLI) | `AckiNackiBridge` | `withdrawByProof` | `EthBridgeClient::submit_withdraw` in `crates/bridge-relayer-daemon/src/bridge.rs`, called from `prove_and_submit` in `crates/ackinacki-bridge/src/orchestrator.rs` |
| `ackinacki-bridge` (CLI), `relayer daemon-live`, `relayer daemon-withdraw-live` | `aggregate-proof` | process | `SubprocessAggregator::command` in `crates/bridge-relayer-daemon/src/aggregator.rs`. The binary path comes from `prove_and_submit` in `crates/ackinacki-bridge/src/orchestrator.rs` or `run_daemon_live` and `run_daemon_withdraw_live` in `crates/bridge-relayer-daemon/src/bin/relayer.rs`. |
| `deposit-relayer daemon` | `deposit-receipt` | library: `fetch` | `ReceiptWitnessBuilder::build` in `crates/deposit-relayer-daemon/src/witness.rs` |
| `deposit-receipt` | Arbitrum RPC node | JSON-RPC: `eth_getTransactionReceipt`, `eth_getBlockByHash`, `eth_getBlockReceipts` | `fetch` calls `rpc` in `crates/deposit-receipt/src/lib.rs` using the CLI's or daemon's provider. |
| `deposit-relayer daemon` | `eccBridge` | `finalizeDeposit` | `finalize_call` in `crates/deposit-relayer-daemon/src/submitter.rs`, through `call_contract` in `crates/acki-nacki-interface/src/tvm_client.rs` |
| `deposit-relayer daemon` | operator's wallet (`UpdateCustodianMultisigWallet` 1.x or `_v2` 2.x, one custodian) | `sendTransaction` carrying `finalizeDeposit`, for a deposit an external message cannot carry | `SdkWalletIo::sign` and `SdkWalletIo::send` in `crates/deposit-relayer-daemon/src/wallet/sdk.rs` |
| operator's wallet | `eccBridge` | `finalizeDeposit` as an internal message with the value that pays for the receipt check | `internal_message` in `crates/deposit-relayer-daemon/src/wallet/sdk.rs` |
| `deposit-relayer daemon` | Block Manager | `REST /v2/account`, `/v2/messages`: `isAcceptedBlockHash`, `finalizeDeposit`, the wallet's message and its getters; GraphQL: `account` (the bridge, the deposit's voucher and the wallet's state), the voucher's `transactions`, the bridge's ExtOut `messages` (`DepositFinalized`), `transaction` and `message` (the transactions `finalizeDeposit` set off, and the events of the voucher's callback, `DepositFinalized` or `DepositRefused`), the wallet's and the bridge's transactions | `accepted_block_hash`, `voucher_code`, `voucher_active`, `voucher_verdict`, `finalized_by_event`, `children_of` and `payout` in `crates/deposit-relayer-daemon/src/submitter.rs`. Wallet reads use `SdkWalletRead` and `SdkWalletIo` in `crates/deposit-relayer-daemon/src/wallet/sdk.rs`. In `crates/acki-nacki-interface/src/tvm_client.rs`, REST uses `fetch_account_boc` and `call_contract`. GraphQL reads use `get_account_info`, `get_last_deploy`, `get_ext_out_page`, `get_internal_children`, `get_events`, `account_transactions` and `account_state_at_index`. |
| `relayer daemon-withdraw-live` | `AckiNackiBridge` | `withdrawByProof` | `EthBridgeClient::submit_withdraw` in `crates/bridge-relayer-daemon/src/bridge.rs`, called from `WithdrawClaimer::advance` in `crates/bridge-relayer-daemon/src/withdraw_claimer.rs` |
| `relayer daemon-withdraw-live` | Block Manager | GraphQL: the bridge account's `messages`, `block`, `blockByHeight` | `WithdrawClaimer::discover` in `crates/bridge-relayer-daemon/src/withdraw_claimer.rs` and `build_events_tree_proof` in `crates/bridge-prover-libraries/bridge-event-witness/src/enrich.rs`. The client is built by `run_daemon_withdraw_live` in `crates/bridge-relayer-daemon/src/bin/relayer.rs`. |
| `relayer daemon-live` | `AckiNackiBridge` | `verifyBlock` | `EthBridgeClient::submit_block` in `crates/bridge-relayer-daemon/src/bridge.rs` |
| `relayer daemon-live` | `AckiNackiBridge` | `applyBkSetUpdate` | `EthBridgeClient::send_bk_set_update` in `crates/bridge-relayer-daemon/src/bridge.rs` |
| `relayer daemon-live` | Block Manager | GraphQL: `blocks`, `blockByHeight`, `bkSetUpdates` | `run_daemon_live` in `crates/bridge-relayer-daemon/src/bin/relayer.rs` creates the client. In `crates/bridge-prover-libraries/bridge-prover-lib/src/`, see `live_driver/mod.rs` (`poll_next_bundle_inner`), `live_driver/bundle.rs` (`generate_layer_proof_for_key_block`), `live_driver/bk_update.rs` (`next_row`) and `bk_set_history.rs` (`bk_set_updates`, `block_leaves`, and at startup `last_update_at_or_below` and `first_update_at_or_above`). The next BK update comes from `next_update_after` in `crates/bridge-prover-libraries/bridge-gql-fetcher/src/bk_set_fetcher.rs`. |
| `eth-lc-relayer arbitrum-anchors` | `ArbitrumBlockVerifier` | `proveBlock` | `crates/eth-light-client-relayer/src/arbitrum.rs` in `TvmAnchorTarget::prove_block` |
| `eth-lc-relayer arbitrum-anchors` | `EthBeaconLightClient` | `submitAncestry` | `crates/eth-light-client-relayer/src/arbitrum.rs` in `TvmAnchorTarget::submit_ancestry` |
| `eth-lc-relayer arbitrum-anchors` | Block Manager | `REST /v2/account`, `/v2/messages`: `getL2Verifier`, `getConfig`, `getLightClient`, `isAcceptedBlockHash`, light-client `getConfig` and `getHead`, `proveBlock`, `submitAncestry` | `crates/eth-light-client-relayer/src/arbitrum.rs` in `TvmAnchorTarget`; through `crates/acki-nacki-interface/src/tvm_client.rs` in `fetch_account_boc` and `call_contract` (`send_message`, `wait_for_transaction`) |
| `eth-lc-relayer daemon` | `EthBeaconLightClient` | `submitUpdate`, `submitRotate`, `submitAncestry`, `rePushAnchor` | `crates/eth-light-client-relayer/src/submitter.rs`: `submit_update`, `submit_rotate`, `submit_ancestry`, `re_push_anchor` |
| `bridge-owner` on a separate machine | `EthBeaconLightClient`, `eccBridge` | `setCommitteeCommitment`, `setGloasForkSlot`, `reAnchorCheckpoint`, `disableOwnerRotation` on the light client and `disableOwnerAnchorsOn` on the bridge | `crates/eth-light-client-relayer/src/bin/bridge-owner.rs` in `run` and `Flip::flip_owner` |
| All signing commands of `relayer` | `AckiNackiBridge` | Refuse `owner()` and `pendingOwner()` as transaction senders | `crates/bridge-relayer-daemon/src/bridge.rs` in `EthBridgeClient::check_relayer_sender` |
| `deposit-relayer daemon`, `deposit-relayer finalize-one`, `eth-lc-relayer arbitrum-anchors` | `eccBridge`, `EthBeaconLightClient` | Reject senders and wallet custodians matching `getOwnerPubkey()` or `getConfig().ownerPubkey` on any client returned by `getLightClient` for 1, 11155111, 560048 or the L2 parent | `crates/deposit-relayer-daemon/src/sender.rs` in `SenderCheck`, `crates/eth-light-client-relayer/src/arbitrum.rs` in `TvmAnchorTarget::connect` |
| `eth-lc-relayer daemon` | Block Manager | `REST /v2/account`, `/v2/messages`: light-client `getConfig`, `getGloasForkSlot`, `getCommitteeState`, `getTrustState`, `getHead`, `isProvenExecutionBlockHash`; bridge `getOwnerPubkey`, `getLightClient` for 1, 11155111 and 560048, each registered client's `getConfig().ownerPubkey`, `isAcceptedBlockHash`; and the calls above | `crates/eth-light-client-relayer/src/submitter.rs`: `check_sender`, `get_trust_state`, `get_committee_state`, `get_head_finalized_slot`, `call_on`; transport: `crates/acki-nacki-interface/src/tvm_client.rs` |
| `eth-lc-relayer daemon` | `eth-light-client-prover` | process: step (`export_step_vk_blob`); the rotate in three stages, `export_shard_snark`, `export_step_snark`, `rotate_tree_n8` | `SubprocessProofGenerator::run_step` in `crates/eth-light-client-relayer/src/prover.rs` and `SubprocessRotateRunner::command` in `crates/eth-light-client-relayer/src/rotate.rs` |
| `AckiNackiBridge` | verifiers | `verify*` | In `contracts/ethereum/src/AckiNackiBridge.sol`, `verifyBlock` and `applyBkSetUpdate` check attestations. `verifyBlock` also calls `verifyLayerHashesMovement`. `withdrawByProof` calls `verifyWithdrawal`. |
| `AckiNackiBridge` | USDC | `approve` | `supplyForSelf` approves the AAVE pool and `migrateTreasury` approves the successor bridge in `contracts/ethereum/src/AckiNackiBridge.sol`. |
| `AckiNackiBridge` | NACKL (ERC-20) | `burnFrom`, `mint`, `transferOwnership` | In `contracts/ethereum/src/AckiNackiBridge.sol`, `deposit` calls `burnFrom`, `withdrawByProof` mints through `NacklMint.pay` and `migrateToken` transfers ownership through `NacklMint.handOver` in `contracts/ethereum/src/NacklMint.sol`. |
| `AckiNackiBridge` | Pool (AAVE V3) | `supply`, `withdraw` | In `contracts/ethereum/src/AckiNackiBridge.sol`, `deposit` supplies USDC through `_supplyAboveTarget` and `supplyForSelf`. Payouts withdraw through `_payFromTreasury` and `_refillFromAave`. Both `_refillFromAave` and `withdrawFromAave` can call `_pullFromAave`. The owner can also withdraw through `harvestYield` and `emergencyWithdrawAll`. |
| `AckiNackiBridge` | aUSDC (AAVE V3) | `balanceOf` | `aUsdcBalance` in `contracts/ethereum/src/AckiNackiBridge.sol` |
| `ArbitrumBlockVerifier` | `eccBridge` | `acceptBlockHashFromL2Verifier` | `contracts/an/exchange/ArbitrumBlockVerifier.sol:136` |
| `EthBeaconLightClient` | `eccBridge` | `acceptBlockHashFromLightClient` | `contracts/an/exchange/EthBeaconLightClient.sol`: `_notifySink` |
| `DepositVoucher` | `eccBridge` | `confirmTokenDeposit` | `contracts/an/exchange/DepositVoucher.sol`, `constructor` |
| `eccBridge` | `DepositVoucher` | `release` | `_confirmTokenDeposit` in `contracts/an/exchange/eccBridge.sol` calls `release` when `_depositRefusal` returns a refusal code. |
| `eccBridge` | `DepositVoucher` | `pay(tokenId)` with ECC | `contracts/an/exchange/eccBridge.sol`, `_confirmTokenDeposit` |
| `DepositVoucher` | recipient | Plain non-bouncing ECC payout | `contracts/an/exchange/DepositVoucher.sol`, `pay` |

`deposit-receipt` also tells which way a deposit can go: an external message (up to 500,000 gas of receipt
check), the operator's wallet (up to 10,000,000), or none. The CLI sends only the first; `deposit-relayer`
the first two.

Both the CLI and `deposit-relayer daemon` send `finalizeDeposit` for the same deposit; the second is
a no-op, because the `DepositVoucher` address is derived from the deposit's identity
(`finalizeDeposit` in `contracts/an/exchange/eccBridge.sol`) and a voucher is deployed once. A resend still goes
through `finalizeDeposit`'s own checks, which can refuse even a paid deposit: an unregistered token
(241), a token with deposits off (243), more NACKL than is locked for the chain (236), all before
any voucher (`_requireDepositToken` and the lock check in `finalizeDeposit`). If the voucher's
`confirmTokenDeposit` finds the token unregistered, or the NACKL lock or the bridge's NACKL short of
the deposit (`eccBridge._depositRefusal`), `eccBridge` calls `release`, and the voucher
deletes itself (`DepositVoucher.release`), so a later `finalizeDeposit`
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
- `bridge-owner` runs on a separate machine and uses no daemon state directory.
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
| `deposit-relayer-state.json` | deposit ids processed and finalized (or parked), the outstanding ones, the scan cursor, the deposits waiting for a wallet (`wallet_deposit_ids`), the wallet's open sends (`wallet_attempts`) and send times (`wallet_send_times_unix`) | none, `--state-dir` is required: `DirArgs::state_dir` in `crates/deposit-relayer-daemon/src/bin/deposit-relayer.rs` | `ServiceDirs::state_file` in `crates/deposit-relayer-daemon/src/dirs.rs` and `RelayerState` in `state.rs` |
| `deposit-relayer-state.json.lock` | an exclusive lock held while the daemon runs; a second one refuses to start | in the state directory | `StateLock::acquire` in `crates/deposit-relayer-daemon/src/state.rs` |
| `./state/` (`daemon-live`) | `prover_state.json`: the layer windows, the BK-set commitment, the last key block applied; `prover_bk_set.json`, the BK set the prover holds, written before `prover_state.json`; `relayer-state.json`, the daemon's cursor, which `daemon-live` keeps only here and refuses another `--state-dir` for | `Cmd::DaemonLive` in `crates/bridge-relayer-daemon/src/bin/relayer.rs` | `BridgeState` in `crates/bridge-prover-libraries/bridge-prover-lib/src/bridge_state.rs`, `StatePaths::under` in `crates/bridge-relayer-daemon/src/live_source.rs` and `main` in `crates/bridge-relayer-daemon/src/bin/relayer.rs` |
| `withdraw-claims.json` | every `WithdrawalInitiated` `daemon-withdraw-live` saw and where it stands: pending (waiting for the bundle that covers it, or for the next round after a failure, or for room in the daily withdrawal limit), paid, paid by someone else, or not for this bridge | `./state`, `--withdraw-state-dir`: `Cmd::DaemonWithdrawLive` in `crates/bridge-relayer-daemon/src/bin/relayer.rs` | `ClaimsFile::load` and `ClaimsFile::save` in `crates/bridge-relayer-daemon/src/withdraw_claimer.rs` |
| `eth-lc-relayer-state.json` | the last finalized slot, the committee period, the header spans still owed, a rotation in flight, expired-signer and skipped-slot watermarks | none, `--state-dir` is required: `DaemonDirs::state_dir` in `crates/eth-light-client-relayer/src/bin/eth-lc-relayer.rs` | `STATE_FILE_NAME` in `crates/eth-light-client-relayer/src/dirs.rs` and `RelayerState` in `state.rs` |
| `eth-lc-relayer-state.json.lock` | an exclusive lock held while the daemon runs; a second one refuses to start | in the state directory | `StateLock::acquire` in `crates/eth-light-client-relayer/src/state.rs` |
| `eth-lc-relayer-state.json.steps/` | the checkpoints taken from the beacon node and not yet on the light client, one `<finalized slot>.json` each: the beacon answer, the committee, the signing domain; a file that does not parse is renamed `.unreadable` | beside the state file: `crates/eth-light-client-relayer/src/step_queue.rs:100` | `crates/eth-light-client-relayer/src/step_queue.rs:108`, `:142`; opened at `crates/eth-light-client-relayer/src/relayer.rs:309` |
| `STEP_KEY_DIR` | the step proving key, tied to the build of `export_step_vk_blob`: written by the first proof of a build, read by every later one; `step_key.lock`, shared while a run reads the key, exclusive while one generates it | `step-key/` next to the SRS: `eth-light-client-prover/examples/export_step_vk_blob.rs:218` | `eth-light-client-prover/examples/export_step_vk_blob.rs:240`, `:259`, `:359` |
| `<work-dir>/rotate-<P>/` | the rotate of period P: one directory per stage, `shard/`, `step/`, `tree/`, each written whole or not at all; removed once the contract is past P | none, `--work-dir` is required: `DaemonDirs::work_dir` in `crates/eth-light-client-relayer/src/bin/eth-lc-relayer.rs` | `RotateDir::new`, `RotateDir::stage` and `remove_rotate_dirs_before` in `crates/eth-light-client-relayer/src/rotate.rs`. See `drop_rotate_before` and `settle_rotate` in `crates/eth-light-client-relayer/src/relayer.rs`. |
| `<prover-dir>/rotate-keys/` | the proving keys of every rotate stage and tree level, each tied to the build of its prover; written on the first rotate after an install or a binary upgrade, reused after that | none, `--prover-dir` is required when the daemon may rotate: `Cmd::Daemon` in `crates/eth-light-client-relayer/src/bin/eth-lc-relayer.rs` | `SubprocessRotateConfig::key_dir` in `crates/eth-light-client-relayer/src/rotate.rs`, written by `eth-light-client-prover/src/key_cache.rs` |
| `arbitrum-anchors-state.json` | the parent-chain and deposit cursors, the deposits the bridge made up to the deposit cursor, the deposit blocks still pending, the slot proofs taken per batch, the proofs ready to send | none, `--state-dir` is required: `AnchorsDirs::state_dir` in `crates/eth-light-client-relayer/src/bin/eth-lc-relayer.rs` | `ANCHORS_STATE_FILE_NAME` in `crates/eth-light-client-relayer/src/dirs.rs` and `AnchorState` in `arbitrum.rs` |
| `arbitrum-anchors-state.json.lock` | an exclusive lock held while the process runs; a second one refuses to start | in the state directory | `StateLock::acquire` in `crates/eth-light-client-relayer/src/state.rs` |

## Not on the diagram

- The user's wallet itself (a WalletConnect app or a local key); only the WalletConnect relay the CLI
  talks to is drawn.
- `BlockHeaderOracle` and the prover's helper daemons.
- The libraries `NacklMint` and `WithdrawalWindow`: their functions are `public`, so each is deployed
  on its own and linked into `AckiNackiBridge`, which runs their code as itself (`DELEGATECALL`).
  The `mint` and `transferOwnership` that `NacklMint` sends to NACKL are drawn as the bridge's.
- ECC accounting on deposit. The bridge mints the registered ECC or debits locked NACKL
  in `_confirmTokenDeposit` and funds the voucher. The voucher sends the payout.
  The bridge returns refused withdrawals through `_refundWithdrawal`.
- Reads one contract makes of another, other than aUSDC's `balanceOf`: among them NACKL's `owner`
  and `decimals` (`contracts/ethereum/src/NacklMint.sol:22`, `:26`, `:34`) and USDC's `balanceOf`
  (for example, in `_payFromTreasury` in `contracts/ethereum/src/AckiNackiBridge.sol`).
- What the AAVE pool calls itself: it takes the USDC with `transferFrom` on `supply`, pays it out
  with `transfer` on `withdraw`, and mints and burns aUSDC. That is AAVE's code, not this
  repository's.
- `finalizeDeposit` deploying the `DepositVoucher`: the creation arrow is left out.

The unreleased deposit path is `eccBridge -> DepositVoucher -> eccBridge -> DepositVoucher -> recipient`.
`DepositFinalized` carries the voucher address; the CLI follows its payout before confirming delivery.
The deposit and withdrawal processes target the dedicated bridge at `1c`.
Historical deployments retain their original bindings. The separate `bridge-owner` process
signs light-client administration on the owner's machine. Relayers read the resulting state
through their normal read APIs and use their own sender credentials.
