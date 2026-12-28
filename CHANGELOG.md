# Acki Nacki Bridge Release Notes

All notable changes to the bridge are documented in this file — the contracts on
both chains, the ZK circuits and verification keys, the relayer and prover
binaries, and the deployment and operational surface around them.

Written for the people who deploy and run the bridge, not for the people who
wrote it. See the changelog policy in [AGENTS.md](AGENTS.md) for what belongs
here and how versions are assigned.

<!--
Add entries here, grouped under the headings below, most disruptive first.
Drop a heading if it has no entries. Do not add a version number — a human
assigns it when the release is tagged.

### Breaking Changes
### New / Improvements

### Fixes
-->

## [Unreleased]

### Breaking Changes

- `EthBeaconLightClient` 1.9.0 has new step and rotate verification keys (`VK_BLOB`, `ROTATE_VK_BLOB`): proofs and bundles of earlier `export_step_vk_blob`, `export_shard_snark`, `export_step_snark` and `rotate_tree_n8` builds no longer verify. Stop `eth-lc-relayer daemon`, upgrade the light client with `updateCode`, run `bridge-owner set-fork-schedule`, remove `<work-dir>/rotate-*`, then start the relayer and prover binaries of this release together; the first step and rotate proofs generate new proving keys.
- `EthBeaconLightClient` accepts only proofs signed on its own network under the fork version `getForkSchedule()` has at the attested slot. The owner writes the versions with `setForkSchedule(uint64[] forkSlots, uint32[] forkVersions)`: after a deployment, after an upgrade from an earlier version, and before every Ethereum fork. New exit codes: 263 no schedule, 264 another network, 265 another fork version, 266 bad schedule.
- Step proofs have 14 public inputs and rotate proofs 20: both now end with `genesis_validators_root` (two halves) and `fork_version`.
- `eccBridge` 1.24.0 (code hash `31a855f6…`) embeds the light-client deployment layout of `EthBeaconLightClient` 1.9.0. Before `deployLightClient`, upgrade the bridge to it and then call `setLightClientCode` with the 1.9.0 code; a bridge of an earlier build writes initial data 1.9.0 cannot read.

- `bridge-owner set-committee`, `re-anchor-committee` and `re-anchor-checkpoint` now require two beacon URLs run by different operators and the matching `export_step_vk_blob` before reading the owner key. Install Python 3 and supply `BEACON_URL`, `INDEPENDENT_BEACON_URL` and `--step-prover-bin` on the owner machine.

- Owner deployments through `DeployRealBridge` now require `--ffi`, a trusted `verify_bridge_bootstrap` executable, an independently approved AN checkpoint and two independent public GraphQL providers through `BRIDGE_BOOTSTRAP_*`. The checkpoint must match all five genesis inputs before the script reads the deployment key.

- `production-preflight` also requires the owner-approved `network_reads` mapping and checks node account code/keys, BK versions and the complete ECC[3] export before artifact gates. Supply AN and EVM endpoints through `AN_NODE_URL` and `EVM_RPC_URL`; the expected EVM chain ID is checked before proceeding. `shellnet_e2e.sh` retains artifact-only test gates.

- `make production-preflight` now requires independently pinned AN release approval and reviewed evidence through `AN_RELEASE_APPROVAL`, `AN_RELEASE_APPROVAL_SHA256`, `AN_RELEASE_EVIDENCE` and `AN_RELEASE_EVIDENCE_SHA256`. Run `scripts/production_preflight.sh --an-evidence-only` to check the records offline before deployment and the first deposit.

- AN `eccBridge` 1.24.0 changes its persistent storage layout. Stop deposit relayers and CLI deposit jobs, upgrade the bridge with its matching encoder, then install matching `deposit-relayer` and `ackinacki-bridge` binaries before resuming. The former USDC counters migrate into the token registry; do not downgrade format-2 state.

- AN `eccBridge` (code hash `31a855f6…`) replaces `setOutstandingByChain` with owner-only `fundTreasury(chainId, tokenId, amount, nonce)`. Use the updated ABI and the next mint nonce (`getNonces().mintNonce + 1`) to credit new, confirmed EVM treasury backing; retain the same nonce when retrying an uncertain submission.
- Deploy a new `AckiNackiBridge` and move `relayer` to this release with it. `daemon`, `daemon-bridge`, `daemon-live`, `smoke-fixture`, `submit-verify-block` (without `--dry-run`), `verify-fixture` and `verify-prover-proof` refuse a bridge without `expectedBkSetCommitment(uint64)`. Withdrawals from an older bridge keep working.
- `verifyBlock` reverts `NotBundleBoundary(numLayers)` (`0x400c4a58`) for a block with fewer layers than a bundle boundary at the bridge's `bundleStride`: at 16384 a block needs at least two, the first block included. Deploy mainnet bridges with a non-zero genesis seed.
- `applyBkSetUpdate` no longer reverts `PrevSlotStillOwedForBundle` (`0x4613e279`); remove handling of that error. `storedPrevBkSetCommitment()` keeps its selector, but storage slot 16 now holds every replaced BK set: regenerate slot-based readers.
- `--anchor-level` / `BRIDGE_ANCHOR_LEVEL` of `daemon`, `daemon-bridge` and `smoke-fixture` only checks the bridge's `bundleStride()`; a bridge that cannot report it is refused.

### New / Improvements

- `bridge-owner set-fork-schedule` reads the network's fork versions from `BEACON_URL` and `INDEPENDENT_BEACON_URL` and writes them to the light client if both providers agree.
- `eth-lc-relayer daemon` reads `getForkSchedule()` and, if the light client would refuse an update's fork version, logs the owner command to run instead of proving it. It now sees a fork scheduled after its start without a restart.
- AN zerostate supports immediate USDC withdrawals against initial backing. Set `BRIDGE_ZS_INITIAL_USDC_BACKING`, `BRIDGE_ZS_USDC_TOKEN`, and `BRIDGE_ZS_USDC_DAILY_LIMIT` when generating a funded [zerostate](contracts/an/README.md#the-zerostate-module).
- `AckiNackiBridge.expectedBkSetCommitment(uint64 blockSeqNo)` returns the BK-set commitment `verifyBlock` requires for a block. The bridge keeps every replaced set, so rotations can be applied any number of bundles ahead, and `daemon-live` keeps running and starts when another sender has applied several.
- `daemon-live` takes the bridge's layer windows when another sender's `verifyBlock` gets ahead and goes on with the next boundary, however far ahead the bridge is. No restart or state rebuild is needed; `chain drift: last_seen_block_seq_no_jumped` is gone.
- `--anchor-layer auto` and `--anchor-layer <n>` with n ≥ 2 (`relayer`, `ackinacki-bridge`, `bridge-event-witness-builder`) take a later boundary of the layer when the bridge has no root for the burn's own, so a burn under a skipped boundary can be withdrawn.
- Service images are also pushed from `dev`, as `sha-<12>`; `latest` still comes from `main`, which now moves only at a release or a hotfix. Pull requests go into `dev`.

### Fixes

- Rotate proofs require the finalized and attested slots in the same sync-committee period; `eth-lc-relayer daemon` refuses other updates before proving.
- `eth-lc-relayer` proves an update signed in the first slot of an Ethereum fork under the version before the fork, as the committee signs it.
- `daemon-live` no longer stalls at the next layer-3 boundary with `PrevAnchorMismatch` after another sender skipped one. If it now stops at startup with `per-layer windows diverge`, check `--bridge-address`, move `prover_state.json` away and restart.
- `daemon-withdraw-live` parks an unanchored claim only once the bridge is past every boundary a proof can still reach. To retry claims parked earlier, set them back to `"pending"` in `withdraw-claims.json` and restart the claimer.
- Relayer daemons abort with `stuck — hard aborting` after three refusals of the same bundle or rotation. Refusals of earlier ones that another sender landed no longer add up.
- `daemon-live` and `docker/relayer/preflight.sh` no longer refuse to start when the bridge's `storedLastSeenBlockSeqNo()` is not a multiple of the bundle stride. The relayer image includes both; outside Compose, replace the script by hand.
- `daemon-live` and `bridge-prover-daemon` no longer crash when Acki Nacki has more than 300 block keepers: they log the set size and the limit, stop proving and keep running. Alert when the new `daemon-live` gauge `relayer_prover_bk_set_size` nears `relayer_prover_bk_set_limit`; past it the bridge needs new circuits ([runbook §5.6](crates/bridge-relayer-daemon/docs/live_relayer_bridge_runbook.md#56-bk-set-larger-than-the-circuits-take)).

- CI checks verifier ceremony constants against the established reference before accepting regenerated Ethereum verifiers.

- `verify_bridge_bootstrap` refuses non-genesis seed history that does not match the layer-history leaf of the approved block ID before owner deployment.

- `production-preflight` refuses AN, BK, supply-export and EVM RPC redirects that change the configured scheme, host or port; configure the final origin explicitly.

- `deposit-relayer` requires `eccBridge` 1.24.0 before reading its storage or sending deposits, including `finalize-one` and wallet sends. Upgrade the bridge and relayer together; stop already released relayers explicitly.

## [0.11.0] – 2026-12-21

### Breaking Changes

- **Shellnet restarted from a new genesis on 2026-12-18 and runs on a new `AckiNackiBridge`,
  `0x1f65185F576dE3658992fdbCd27203D11fFEFDa9`**, on Arbitrum Sepolia from block `339633307`, with
  `eccBridge` 1.23.0 and a new NACKL token; shellnet's `eccBridge` trusts only this bridge. Set
  `BRIDGE_ADDRESS`, `BRIDGE_DEPLOY_BLOCK` and `FROM_BLOCK` as `README.md` lists them, set the new genesis pins
  of `daemon-live` (`BRIDGE_BOOTSTRAP_SEQNO`, `EXPECTED_BK_SET_COMMITMENT`, `EXPECTED_GENESIS_PREV_ANCHOR`),
  and move every relayer's old state away before its first start.
- Do not deposit to the 0.10.0 bridge `0xBD444F65E30A85bCd13cc4f6331Efe3BD242CD55`: the restarted network does
  not mint its deposits. Its owner pauses it; never trust it on the new `eccBridge`, which has no record of
  the deposits already finalized.
- Build `bridge-owner` on the owner's machine in `crates/eth-light-client-relayer` with `cargo build --release --locked --features live-submit --bin bridge-owner`. Releases and service images omit it.
- Run `set-committee`, `set-gloas-fork-slot`, `re-anchor-checkpoint` and `flip-owner` with `bridge-owner` instead of `eth-lc-relayer`. Drop `--state-dir` and set `AN_BRIDGE_KEYS_PATH` for a separate bridge owner on `flip-owner`.
- Remove `--owner-hop`, `--flip-owner` and `--no-flip-owner` from `eth-lc-relayer daemon`. With `--no-rotate`, arrange rotation every sync period (about 27 hours). If the new committee is missing, install it within two hours of the boundary. After trust expires use `bridge-owner re-anchor-checkpoint`.
- Use an unprivileged `AN_KEYS_PATH` for `eth-lc-relayer daemon`, `submit-one`, `submit-rotate` and `submit-ancestry`. They refuse the light-client and connected bridge owner keys. In Compose replace `keys/an-owner.keys.json` with a fresh `keys/lc-sender.keys.json`.
- Leave `AN_USDC_BRIDGE` empty on a shadow client. The daemon refuses to start if this variable is set and `getConfig().usdcBridge` is zero.
- `deposit-relayer daemon`, `finalize-one` and `eth-lc-relayer arbitrum-anchors` reject the `eccBridge` owner and the parent light client's owner. Replace any matching `keys/deposit-sender.keys.json` or `keys/deposit-wallet.keys.json`.
- AN relayers also reject owners of other Ethereum mainnet, Sepolia and Hoodi light clients on the same bridge. Check every sender against all deployed clients with `docker/check-an-keys.py` ([how](docker/README.md#check-the-an-keys)).
- `deposit-relayer finalize-one` accepts only the deposit chains supported by `prove-one`. The live daemon refuses to sign deposits from a different chain than the one it checked at startup.
- Remove queries for the `setCommitteeCommitment` and `flipOwner` values of the `function` label on `eth_lc_relayer_an_calls_total`.
- For the optional Compose `cli` service, move CLI user keys to `$BRIDGE_OPT/cli/keys/` to keep using `/run/keys`.
- Shellnet shadow `deploy-contract.sh` now requires `--keys` on the owner's machine.
- The previous preflight required `daemon-live` to own the EVM bridge. [Transfer and accept ownership](docker/README.md#moving-owner-keys-off-existing-hosts) before replacing `RELAYER_ADDRESS` and `RELAYER_PRIVATE_KEY` with a dedicated funded EOA.
- All signing commands of the EVM `relayer` and both `preflight.sh` roles reject `owner()` and `pendingOwner()`. Use distinct bundle and withdrawal senders.
- AN and EVM daemons stop if their sender becomes an owner or pending EVM owner. Stop services during ownership changes.
- AN relayers refuse to send if the bridge or any registered light client has an unreadable or zero owner key. [Check the deployment](docker/README.md#recover-an-incomplete-light-client-deployment).
- Use `tvm-cli` from `v3.1.2.an` for the Python bridge tests. For shellnet tests and `deploy_msig_and_mint.sh`, set `USDC_BRIDGE_KEY_PATH` on the owner's machine. The tracked keys are public local-network fixtures.
- Set `BUNDLE_SENDER_ADDRESS` to `RELAYER_ADDRESS` for both preflight roles in Compose and on hosts. Install `sender-checks.sh` alongside `preflight.sh` on hosts.
- Deploy `eccBridge` 1.23.0 (code hash `63da491c…`) for new bridges, and upgrade a 1.19.0 bridge straight to it with `updateCode` and an empty `userCell`; the steps under 1.22.0 and 1.21.0 below apply to 1.23.0. `deployLightClient` rejects a zero owner key (232) and chains other than mainnet, Sepolia and Hoodi (227). Use the parent chain ID for L2s.
- `eccBridge` 1.22.0 (code hash `2715643a…`) trusts an EVM bridge address under one chain only:
  `setTrustedL1Bridge(chainId, l1Bridge, true)` exits with 228 while `l1Bridge` is trusted under
  another `chainId`. Deploy EVM bridges on different chains at different addresses, trust each
  only under its own chain and never move it to another, and leave no contract at a trusted
  bridge's address on another chain. The new getter
  `getTrustedL1BridgeChain(uint256 l1Bridge)` returns the chain an address is trusted under, or null;
  the ABI in `contracts/an/0.80.1_compiled/exchange/eccBridge.abi.json` gains it. Upgrade a 1.19.0,
  1.20.0 or 1.21.0 bridge with `updateCode` and an empty `userCell` first, then `ackinacki-bridge` (an earlier
  CLI refuses 1.22.0 at preflight) and `deposit-relayer`: neither build of the relayer reads the other
  bridge version's storage, and a running one keeps the voucher code it has read, so restart it only
  on the new build. Then restore what `updateCode` resets: trusted EVM bridges, each
  under the chain it was trusted under before, `setEvmBridge`, anchors, light clients, Arbitrum
  verifiers, owner-anchor flips and the pause (`contracts/an/README.md`, Upgrading the bridge).
- `eccBridge` 1.21.0, code hash `de0ae85b…`, checks a deposit's receipt for less gas, with the
  `DepositVoucher` 1.6.0 of 1.19.0: upgrade a 1.19.0 bridge with `updateCode` and an empty `userCell`,
  which keeps every voucher address (from 1.17.0 or 1.18.0, take the 1.19.0 step of 0.10.0 first).
  acki-nacki places the new `contracts/an/exchange/EthTrieFast.sol` (`contracts/an/place.json`). Upgrade
  `ackinacki-bridge` and `deposit-relayer` with the bridge.
- `eccBridge` 1.21.0: `setOutstandingByChain` refuses an amount above `2^127 - 1` with 214. An upgrade carries
  each chain's `outstanding` over unchecked: before deposits resume, read `getDepositLimits(chainId)` for every
  chain in use and write the right figure where it differs
  ([Restoring a chain's outstanding amount](contracts/an/README.md#restoring-a-chains-outstanding-amount)).
- `ackinacki-bridge deposit` adds `refused_txs`, `settled_sends`, `accepted_txs` and `accepted_untraced` to the
  `finalize` block of `<state-dir>/<op-id>.json`; an older CLI drops them, and with them the limit on its sends:
  do not resume an operation in `Finalizing` with one.
- `ackinacki-bridge` needs `eccBridge` 1.20.0 (the receipt check of 1.21.0, without its `setOutstandingByChain`
  bound), 1.21.0, 1.22.0 or 1.23.0 (`MIN_BRIDGE_VERSION` 1.20.0, `NEWEST_KNOWN_BRIDGE_VERSION` 1.23.0):
  deposit and `withdraw` preflight refuse an older bridge, 1.19.0 included, whose receipt check
  costs other gas than the CLI estimates. Upgrade the AN bridge before the CLI.
- `deposit-relayer` upgrade: deposits the previous relayer put in `unprovable_deposit_ids` for the 500,000
  gas credit alone are not revisited; finish them with `prove-one` and `finalize-one` (with `--an-wallet`
  when the witness needs a wallet).
- `deposit-relayer`: a deposit whose receipt check is over 500,000 and up to 10,000,000 gas, and whose
  message fits a request, no longer goes to `unprovable_deposit_ids`: alert on
  `deposit_relayer_wallet_deposits` above 0, where it waits while no wallet sends it;
  `deposit_relayer_outstanding_deposits` does not count it.
- `deposit-relayer` `state.json` gains `wallet_deposit_ids`, `wallet_attempts`,
  `wallet_send_times_unix` and, in each entry of `outstanding_deposits`, `wallet_sends` and
  `wallet_last_refusal`: do not downgrade the relayer while a wallet attempt is open or a deposit waits
  for a wallet.

- `scripts/deposit_anchor_params.py` accepts a block only if it is not above the node's `finalized` block, on every chain; 64 confirmations are no longer enough, so expect to wait 13 to 25 minutes. Drop `--min-confirmations`, and use a node that serves `finalized`.
- `scripts/deposit_anchor_params.py` checks the block without `--verify` too; the flag is still accepted. Only `--no-verify` prints the arguments of an unchecked block, marked `UNCHECKED`.
- `scripts/deposit_anchor_params.py` no longer reads `RPC_URL`. Pass `--rpc` for World Chain, Mantle and Blast, with a node the relayer does not control.

### New / Improvements

- `bridge-owner`, `eth-lc-relayer` and `deposit-relayer` use `tvm-sdk` `v3.1.2.an`. On updated nodes account read errors say whether the account is missing or the node lacks its state, with its thread and height. Update log filters that match the old error messages.
- `bridge-owner`, `eth-lc-relayer` and `deposit-relayer` read an AN account twice more within three seconds when the node has no state for it, answers a bare 404 or another error status, or does not answer.
- `eth-lc-relayer daemon`, `eth-lc-relayer arbitrum-anchors` and `deposit-relayer daemon` start, and sign nothing, while the bridge or a light client it registers is missing from its thread's finalized state or unreadable, and check again before each send; `arbitrum-anchors` waits at start for its bridge and verifier. They stop once such an account is still missing after its thread moved 1,000 blocks on over at least five minutes (10 minutes without a height), naming the address, thread and height: [check the deployment](docker/README.md#recover-an-incomplete-light-client-deployment). `submit-one`, `submit-rotate`, `submit-ancestry` and `finalize-one` fail at once; `deposit-relayer daemon --an-wallet` still exits at start on a wallet the node cannot read.
- New gauges `eth_lc_relayer_account_unreadable_since_timestamp_seconds`, `arbitrum_anchors_account_unreadable_since_timestamp_seconds` and `deposit_relayer_account_unreadable_since_timestamp_seconds` hold the Unix time since which an account the relayer needs has not been readable (0 while all are); after 10 minutes it is logged as an error every 10 minutes. Alert on 15 minutes ([eth-light-client.md](docs/eth-light-client.md), operator runbook §7 and §9).
- `eccBridge.finalizeDeposit` takes an external message for a receipt proof estimated at up to 500,000
  gas: 149 ERC-20 transfers of 157 bytes before the `Deposit`, 126 when it sits at the end of a large
  block (the size of the other logs decides, not only their number). A larger one needs a message from
  a wallet, up to 10,000,000 gas and 64,916 base64 characters (`MAX_MESSAGE_BASE64`); beyond that no
  message finalizes it.
  `deposit-relayer` records a deposit whose header and proof exceed 48,687 bytes as unprovable, and
  `ackinacki-bridge` refuses it, before encoding anything; `deposit-relayer` retries, as `proof_failed`, a
  deposit whose message it cannot encode to measure.
- `ackinacki-bridge deposit` exit 35 for a receipt check over 500,000 gas now says the operator's
  `deposit-relayer` wallet finalizes it (or anyone with `prove-one` and `finalize-one --an-wallet`); a
  deposit no message can finalize (a check over 10,000,000 gas, or an external message over 64,916
  base64 characters) also ends at exit 35, and gets no mint.
- `deposit-relayer daemon` `--an-wallet` (`AN_WALLET`, `dapp_id::account_id`) with `--an-wallet-keys`
  (`AN_WALLET_KEYS`) sends such a deposit from an `UpdateCustodianMultisigWallet` (1.x) or
  `UpdateCustodianMultisigWallet_v2` (2.x) of one custodian, paid from the wallet's balance: keep it funded. In Compose, add `docker/compose.wallet.yaml` (`docker/README.md`). `--wallet-max-sends-per-day`
  (`WALLET_MAX_SENDS_PER_DAY`, default 20, `0` = off) and two sends per deposit cap the spending. Without a
  wallet such a deposit waits in `wallet_deposit_ids` until the daemon starts with one (its waits:
  operator runbook §10).
- `deposit-relayer` counts every send from the wallet against both caps, however it ended. A deposit whose
  last send the wallet refused is parked, after its two sends or by `--skip-after-attempts`, no sooner than
  that message is past running.
- `deposit-relayer finalize-one --an-wallet <addr> --an-wallet-keys <file>` (command line only) sends
  from any `UpdateCustodianMultisigWallet` (1.x) or `UpdateCustodianMultisigWallet_v2` (2.x) of one
  custodian, and waits up to 60 seconds for what the wallet's message led to; a non-zero exit after a
  send says whether the message may still run and, if it may, not to run the command again before the
  unix time it names (operator runbook §10). A deposit an external message carries is sent that way, and
  the wallet's account and keys file are not read. `prove-one` writes the witness of such a deposit and prints
  the value the wallet attaches.
- `deposit-relayer` (the wallet path and `finalize-one`): a voucher the AN bridge released because it could
  not pay the deposit (241, 236) is not a credit, and the daemon sends the deposit again once the voucher is
  gone; a voucher whose callback failed parks the deposit for the bridge owner (`needs_owner`).
- `deposit-relayer daemon`: a wallet that cannot send the call (no code, frozen or deleted, suspended, or
  its own code refuses it) or a bridge that runs nothing is logged as an error, and the deposit is looked
  at again every 5 minutes; a call over the executor's cell limit makes the deposit `unprovable`.
- `deposit-relayer`: the text for the bridge owner after a failed voucher callback names
  `mintAndSendBridged` for USDC only; a NACKL deposit has no recovery mint in this version (operator
  runbook §11).
- `deposit-relayer` metrics `deposit_relayer_wallet_deposits`, `deposit_relayer_wallet_attempts_open`,
  `deposit_relayer_wallet_sends_total` and the `deposit_relayer_ticks_total` outcomes `wallet_waiting`,
  `wallet_needed` and `needs_owner`; `deposit_relayer_parked_deposits` also counts deposits whose voucher
  callback failed (they need the bridge owner, `crates/deposit-relayer-daemon/docs/operator_runbook.md`).
- `deposit-relayer daemon`: a wallet that fails the start check, or an unreadable `AN_WALLET_KEYS` file, stops
  the whole daemon, also with `WALLET_MAX_SENDS_PER_DAY=0`; to run without a wallet, unset both `AN_WALLET` and `AN_WALLET_KEYS` (with Docker, also drop `compose.wallet.yaml`, which sets `AN_WALLET_KEYS`).
- `ackinacki-bridge deposit` sends `finalizeDeposit` again by itself, twice a run at most, for a deposit
  the bridge refused for now; exit 38 (`CreditRefused`) means nothing was paid, exit 34 that this is not
  known yet: continue with `--resume`. `--credit-timeout-s` also bounds the wait for the released voucher.
- `crates/bridge-prover-libraries` (`ackinacki-bridge`, `relayer` and the prover daemons), `eth-light-client-prover` and `crates/bridge-circuits` build against `gosh-halo2-crypto-lib` tag `v0.1.0` instead of branch `bump-halo2-lib-v0.4.1`. Its code is unchanged: verification keys and proofs stay valid, nothing to do.

### Fixes

- `eth-lc-relayer`, `deposit-relayer` and `bridge-owner` no longer let the SDK re-sign expired messages. Check the on-chain result before repeating a one-off call.
- For `launch_withdraw_e2e_real.sh` on Arbitrum Sepolia, set `RPC_URL`, `BRIDGE_ADDRESS` and `DST_CHAIN_ID=421614` in `L1_config/env` after sourcing `shellnet.common`. Clear `RPC_FAILOVER_URLS` or set it to endpoints on chain 421614. Keep `RELAYER_PRIVATE_KEY` in the untracked `.env`. Before burning, the launcher rejects the owner and pending owner as signers and checks the bridge address against `getEvmBridge(DST_CHAIN_ID)`.
- The shellnet `launch_withdraw_e2e*.sh` scripts stop the relayer on preparation failure (exit 78) and leave it running if a burn may have been sent. Check the event before retrying.
- `deposit-relayer` retains reported aborts when confirmation fails. Local expiry, unconfirmed sends and codes 52, 57, 231, 235, 236, 241, 243, 400 and 402 stay pending without counting toward `SKIP_AFTER_ATTEMPTS`. Code 51 means already finalized.
- `deposit-relayer`, `eth-lc-relayer` and `bridge-owner` include the node error code when available and a short SDK message in unconfirmed send and confirmation errors.
- `eth-lc-relayer` and `deposit-relayer` take a refused call's exit code only from the node's or the SDK's answer, never from error text; unconfirmed send and confirmation errors quote the node's text unchanged, `exit_code` and `STALE_UPDATE` included.
- `ackinacki-bridge deposit` exit 37, `deposit-relayer`'s `confirmDeposit failed` and its text after a
  failed voucher callback point to `contracts/an/README.md`, *An aborted confirmation*.
- `deposit-relayer` no longer sends `finalizeDeposit` for ever for a deposit whose recipient is its own
  voucher's address.
- `deposit-relayer` (`daemon`, `prove-one`) retries a receipt proof that leads to another deposit than the
  one the RPC's logs named, instead of taking that deposit's credit for this one's.
- `deposit-relayer finalize-one` checks the witness and the deposit's voucher before it sends, and
  exits 0 only for a credit the voucher's callback confirms, after an external send too.

## [0.10.0] – 2026-12-04

### Breaking Changes

- **Shellnet restarted from a new genesis on 2026-12-03 and runs on a new `AckiNackiBridge`,
  `0xBD444F65E30A85bCd13cc4f6331Efe3BD242CD55`**, on Arbitrum Sepolia from block `334946818`, with
  `eccBridge` 1.19.0; shellnet's `eccBridge` trusts only this bridge. Set `BRIDGE_ADDRESS`,
  `BRIDGE_DEPLOY_BLOCK` and `FROM_BLOCK` and the Acki Nacki addresses as `README.md` lists them.
- `EthBeaconLightClient` 1.8.1 (code hash `c1303c43…`) accepts the current Ethereum committee and its predecessor only until two hours after the period boundary; upgrade with `updateCode` and install a fresh finalized checkpoint with `reAnchorCheckpoint` before backfill.
- `EthBeaconLightClient.submitUpdate` only advances the finalized head; recover historical blocks through `submitAncestry` from an authorized checkpoint or its proven ancestors (259: expired committee, 261: future header/signer, 262: endpoint needs a checkpoint).
- The light client supports Ethereum mainnet (1), Sepolia (11155111) and Hoodi (560048). Other chain IDs return `ERR_UNKNOWN_L1` (260). The owner committee setters require a nonzero commitment for an eligible period (243 or 245), and an expired initialized client requires `reAnchorCheckpoint` (262).
- Use `nextRecoveryHash` to list recovery checkpoints and `isAncestryAnchor` to check ancestry endpoints. `reAnchorCheckpoint` emits `CheckpointReAnchored` (708). `reAnchorsApplied` counts owner bootstrap, committee changes and checkpoint recovery.
- `eccBridge` 1.19.0 (code hash `46def3aa…`) embeds the updated light-client deployment layout: upgrade it and call `setLightClientCode` before deploying another light client.
- `eth-lc-relayer` requires the matching `EthBeaconLightClient` ABI (`getTrustState`); stop the daemon to run `re-anchor-checkpoint --checkpoint <verified.json> --state-dir <state>`, then restart it to recover pending block spans.
- NACKL (ECC id `1`) crosses the bridge (`docs/NACKL-bridge-extension.md`): redeploy
  `AckiNackiBridge` and upgrade `eccBridge`, `relayer`, `deposit-relayer` and `ackinacki-bridge`
  together.
- `eccBridge` 1.19.0, code hash `46def3aa…`, with `DepositVoucher` 1.6.0 and the 1.8.1 light
  clients: upgrade a 1.17.0 or 1.18.0 bridge with `updateCode` and the 1.6.0 voucher code in
  `userCell`. That moves every voucher address: finish the old EVM bridge's deposits first, and
  afterwards trust only the new EVM bridge.
- `AckiNackiBridge` links the external library `NacklMint`: deploy with `forge script --broadcast`.
- `AckiNackiBridge` storage: `TokenInfo` is three words (`token`/`decimals`/`depositsEnabled`,
  `tvlCap`, `liabilities`); `_nackl` takes slots 19–20 and `_withdrawalWindows` slot 21.
- Bridge limits (gosh-sh/bridge-audit#161): no per-transfer limit on either side; the owner sets
  TVL where the token is locked and a rolling 24-hour withdrawal limit on both sides; over a limit
  the transfer is refused, never queued.
  - `eccBridge`: `setBridgeToken(chainId, evmToken, tokenId, maxTvl, dailyLimit, depositsEnabled)`
    replaces `maxTransfer` with `dailyLimit`; `getTokenDepositConfig`, `getTokenWithdrawalConfig`
    and `getDepositLimits` return `dailyLimit` in its place; new `getWithdrawalWindow(chainId,
    tokenId)` returns `(dailyLimit, used)`. 234 is gone; an amount above uint64 is refunded with
    214. A USDC withdrawal to a chain without a registered config is refunded with 247: register
    USDC with `setBridgeToken` after the upgrade. The upgrade sets each config's `dailyLimit` to its
    old per-withdrawal cap; set the real limit afterwards.
  - `AckiNackiBridge`: `MAX_TRANSFER_AMOUNT`, `MAX_BRIDGE_TVL`, `maxWithdrawalAmount()` and
    `TransferTooLarge` are gone; `setTokenLimits(tokenId, tvlCap, dailyLimit)`; `tokenInfo` returns
    `(token, decimals, depositsEnabled, tvlCap, dailyLimit, liabilities)`; new `withdrawalWindow(tokenId)`
    returns `(dailyLimit, used)`; `TokenListed` and `TokenLimitsSet` carry `tvlCap, dailyLimit`. The
    constructor's `BridgeWithdrawConfig` adds `usdcTvlCap` and `usdcDailyLimit` (deploy env
    `USDC_TVL_CAP`, `USDC_DAILY_LIMIT`, default 10,000 USDC each).
  - `AckiNackiBridge` links a second external library, `WithdrawalWindow`.
- `ackinacki-bridge` needs `eccBridge` 1.19.0 (`MIN_BRIDGE_VERSION` and
  `NEWEST_KNOWN_BRIDGE_VERSION`): deposit and `withdraw` preflight refuse a 1.18.0 or older bridge,
  whose limit getters answer in the old shape. Upgrade the AN bridge before the CLI.
- `contracts/ethereum` needs `@openzeppelin/contracts` 5.4.0: run `npm install` before `forge
  build`.
- `docker compose up` also starts `withdraw-live`: give it its own funded EOA, `env/withdraw-live.env`,
  its directories and the Circuit 4 keys in `params/relayer/`, rerun `finalize-params.sh` and set the new
  `PARAMS_MANIFEST_SHA256` in `daemon-live.env` and `withdraw-live.env` (`docker/README.md`).
- `ackinacki-bridge withdraw` whose burn is already paid out (by a relayer, say) exits 0 with
  `submit.status` `already_paid` and `submit.nullifier`, not 13. The proof is always built; the send
  is where the payout is found.
- `ackinacki-bridge`: `--token usdc|nackl` is required on `withdraw` and `deposit`;
  `withdraw --token-id` and `deposit --token <address>` (`DEPOSIT_TOKEN`) are gone: add `--token usdc`
  to scripts.
- `ackinacki-bridge deposit --relayer-grace-s` is gone: the CLI builds the receipt proof once the block
  is anchored; a deposit finalized by then (by a relayer, say) is not sent again and ends with exit 0
  and `finalize: "already_finalized"`, even when its receipt proof cannot be built.
- `ackinacki-bridge withdraw`, `relayer daemon-live` and `relayer daemon-withdraw-live` no longer take
  `--bridge-deploy-block`, `--get-logs-chunk-blocks` and `--get-logs-pause-ms`: remove them from start
  commands. These commands ignore `BRIDGE_DEPLOY_BLOCK`, `BRIDGE_GET_LOGS_CHUNK_BLOCKS` and
  `BRIDGE_GET_LOGS_PAUSE_MS`; the deposit relayer and `eth-lc-relayer` still read `BRIDGE_DEPLOY_BLOCK`.

### New / Improvements

- `eccBridge`: `setBridgeToken` accepts NACKL (id `1`).
- `eccBridge`: a NACKL `initiateWithdrawal` locks the NACKL on the bridge
  (`getNacklLockedTo(chainId, evmBridge)`), refunded when the chain's locked NACKL would pass the
  owner's `maxTvl` (235).
- `eccBridge`: `initiateWithdrawal` of any token, USDC included, is refunded with 246
  (`ERR_RECIPIENT_NOT_EVM`) when the recipient is not 20 bytes, the only form Circuit 4 proves.
  A USDC withdrawal to such a recipient used to be burned with no proof possible.
- `eccBridge`: `initiateWithdrawal` of USDC and NACKL is refunded with 247 (`ERR_DAILY_LIMIT`) when it
  does not fit the owner's `dailyLimit` for its chain and token over the last 24 hours (25 hourly
  buckets). A refunded withdrawal does not count.
- `eccBridge`: `finalizeDeposit` refuses a NACKL deposit above the chain's locked NACKL with 236.
- `eccBridge`: the USDC TVL cap is checked on the EVM bridge only; `finalizeDeposit`, the
  voucher confirmation, `mintAndSendBridged` and `setOutstandingByChain` no longer refuse with 235.
  Deposits have no rate limit.
- `eccBridge`: a deposit the bridge cannot pay when its voucher confirms it (the NACKL lock 236, an
  unregistered token 241) is refused instead of aborting:
  the bridge emits `DepositRefused` with the reason and calls the voucher's `release`, which
  deletes the voucher. Nothing is paid, and the same deposit can be finalized again.
- `DepositVoucher` 1.6.0: confirms with `bounce: false`; `release` (only from the bridge) deletes
  it.
- `eccBridge`: `mintAndSendTokenBridged` refuses id `1` with 242; `getTotalBridged(1)` stays `(0,
  0)`.
- `AckiNackiBridge`: `listNackl(token, dailyLimit)` lists the NACKL token under id `1`, with no TVL
  cap (`tvlCap` stays `type(uint256).max`).
- `AckiNackiBridge`: `withdrawByProof` of every token reverts `WithdrawalWindowFull(tokenId, used,
  amount, dailyLimit)` when the payout does not fit the token's `dailyLimit` over the last 24
  hours; the nullifier stays unspent and the same proof pays once the window has room.
- `AckiNackiBridge`: a NACKL `deposit` burns with `burnFrom`, without a TVL cap.
- `AckiNackiBridge`: a NACKL `withdrawByProof` mints at once, or reverts without spending the
  nullifier, so the same proof can be sent again: `NacklNotMinter` on a successor before the
  handover, `NacklMinterGone` on a bridge that handed the minter over. There is no payout queue.
- `AckiNackiBridge`: `nacklState()` reports `minted` and `handedOver`.
- `AckiNackiBridge`: new errors `WithdrawalWindowFull`, `SuccessorWithdrawalLimitTooLow`,
  `NacklMinterGone`, `NacklNotMinter`, `NacklBadDecimals`, `NacklSuccessorNotReady`; events
  `NacklListed`, `NacklMinterHandedOver`.
- `AckiNackiBridge`: `migrateToken` and `migrateTreasury` refuse a successor whose daily withdrawal
  limit for the token is lower (`SuccessorWithdrawalLimitTooLow`).
- `AckiNackiBridge`: `migrateToken(1, successor)` hands the NACKL minter over while paused; run it only after `setEvmBridge` to the
  successor and once `getNacklLockedTo` for the old bridge equals its `nacklState().minted`.
- `NacklToken`: OpenZeppelin ERC20 `NACKL`, nine decimals, deployed and optionally listed by
  `script/DeployNacklToken.s.sol` (`NACKL_BRIDGE`, `NACKL_INITIAL_SUPPLY`, `NACKL_INITIAL_HOLDER`,
  `NACKL_LIST`, `NACKL_DAILY_LIMIT`).
- `relayer daemon-withdraw`, `daemon-bridge` and `daemon-withdraw-live` retry a proof refused with
  `WithdrawalWindowFull` or `NacklNotMinter` later and park one refused with `NacklMinterGone`.
- `ackinacki-bridge withdraw send` burns and captures the event; `withdraw proof --tx-hash <AN tx>
  --token …` proves any burn to the chain of `--rpc-url` and sends `withdrawByProof` (JSON `submit` is
  `null` after `send`); a burn to the EVM bridge's alternative destination chain id is refused.
- `ackinacki-bridge deposit send` stops once the deposit is confirmed on the EVM chain;
  `deposit proof --tx-hash <EVM tx> --token …` finalizes any deposit to the bridge, reading its sender,
  amount and recipient from the receipt.
- `ackinacki-bridge deposit` JSON `finalize`, once credited: `sent` when the operation's own
  `finalizeDeposit` paid it, in this run or one it resumes, otherwise `already_finalized`.
- `ackinacki-bridge withdraw` no longer reads the EVM bridge's treasury before burning. Before the
  burn or lock it refuses (exit 2) an amount that does not fit the Acki Nacki daily window (247;
  with no daily limit set, it names `setBridgeToken`), a NACKL lock above `maxTvl` (235) and an amount above the EVM bridge's `dailyLimit`, which could
  never be paid; it warns when the EVM window has no room now.
- `ackinacki-bridge withdraw --token nackl` withdraws NACKL.
- `ackinacki-bridge withdraw` whose proof the EVM bridge refuses with `WithdrawalWindowFull` exits 13 with
  nothing spent; later, re-run the same `withdraw proof` as it is, or a `withdraw` with `--allow-retry`.
- `ackinacki-bridge deposit` exits 38 (`CreditRefused`) when the bridge refuses the deposit for now;
  `--resume` sends `finalizeDeposit` again and confirms the credit.
- `deposit-relayer` treats a deposit whose voucher the bridge released as pending and sends it
  again on a later attempt.
- `ackinacki-bridge deposit --amount` takes as many fractional digits as the token has decimals (9
  for NACKL).
- `ackinacki-bridge deposit` summary shows the token's currency and decimals and its balance; the
  JSON `tx` carries `token_id`.
- `deposit-relayer` retries a deposit refused with 236; when the deposit's voucher shows a payout,
  it counts the deposit as already finalised instead.
- The frontend no longer refuses a deposit above 50 USDC; only the `uint64` bound and the EVM
  bridge's USDC `tvlCap` apply.
- `deposit-relayer` and `finalize-one` no longer send `finalizeDeposit` again for an old paid deposit:
  the bridge's `DepositFinalized` event, read back to the deposit's time, shows it paid.
- `eth-lc-relayer arbitrum-anchors` `--arbitrum-proof-rpc-url` (`ARBITRUM_PROOF_RPC_URL`) takes
  `eth_getProof` alone, and logs are read only when `depositCounter` moves: point it at the Alchemy
  node and `ARBITRUM_RPC_URL` at a public one.
- `eth-lc-relayer arbitrum-anchors --metrics-addr` (`ARBITRUM_ANCHORS_METRICS_ADDR`) serves
  `GET /metrics` with `arbitrum_anchors_*`: a counter per `TickReport` field (`waiting_for_parent`
  is a gauge), the rounds by outcome, the time of the last good one, what the state holds and every
  JSON-RPC request by endpoint and method
  (`crates/eth-light-client-relayer/src/arbitrum_metrics.rs`). `docker/compose.yaml` publishes it
  on `ARBITRUM_ANCHORS_METRICS_PORT` (default 9469): add it to the scrape config.
- `eth-lc-relayer daemon` `GET /metrics` adds the rounds by outcome
  (`eth_lc_relayer_ticks_total{outcome}`), `eth_lc_relayer_last_successful_tick_timestamp_seconds`,
  the queue, the head, the beacon node's answers, the messages to Acki Nacki and the proof times
  (`crates/eth-light-client-relayer/src/metrics.rs`); alert rules in `docs/eth-light-client.md`
  §4.7 and the deposit relayer's runbook §9.
- `docker/compose.yaml`: `eth-lc-relayer` and `arbitrum-anchors` have a healthcheck that reads their
  `/metrics`; with an image older than this, `arbitrum-anchors` shows `unhealthy`.
- `relayer daemon-withdraw-live` (service `withdraw-live`) pays every burn on the Acki Nacki bridge
  `AN_TOKEN_BRIDGE` to this bridge with `withdrawByProof` from its own `WITHDRAW_PRIVATE_KEY`, recording
  each in `withdraw-claims.json`.
- `ackinacki-bridge withdraw`, `relayer daemon-live` and `relayer daemon-withdraw-live` no longer read
  `LayerAnchorAppended` logs: their EVM requests per withdrawal and per start do not grow with the
  bridge's age.
- `ackinacki-bridge withdraw proof --proof-gql-endpoint <URL>` (`BRIDGE_PROOF_GQL_ENDPOINT`) reads the
  blocks of the proof's witness from that GraphQL endpoint; the burn and the bridge account still come
  from `--gql-endpoint`. Without the flag nothing changes.

### Fixes

- `AckiNackiBridge.withdrawByProof` refuses a `pub.amount` above `type(uint64).max` with the new
  `WithdrawalAmountOutOfRange(uint256 amount)`, and the four `*AggregatorVerifier` adapters refuse
  calldata with an instance word at or above the BN254 scalar field order: redeploy the bridge and
  its adapters (the Yul verifiers and verification keys are unchanged) and upgrade `relayer`, which
  parks a proof refused with the new error.
- The `bridge-cli` image ships `BridgeWithdrawalAggregatorVerifier_calldata.bin`: `withdraw` from the
  image no longer stops in preflight.
- `eth-lc-relayer` proves a checkpoint with the committee of its signature slot: a checkpoint
  finalized in one sync period and signed in the next no longer stops the light client. Before
  upgrading, check `<state file>.steps/`: such an entry keeps the wrong `committee_json` and fails
  with `live committee+bits+signature do not verify` until it is replaced by hand.
- `eth-lc-relayer daemon` records a checkpoint already on chain after a refused `submitUpdate`
  instead of resending it for ever.
- Acki Nacki call errors carry the contract's `exit_code=N`: `deposit-relayer` waits out
  `ERR_PAUSED`, `ERR_TVL_CAP` and the token gates instead of counting them as failed attempts.
- `eth-lc-relayer arbitrum-anchors` finds a deposit block again after a round that failed while
  placing it (Acki Nacki did not answer `isAcceptedBlockHash`). The count of deposits seen moved
  before the block was pending, so the next round read no logs and passed the block: its deposits
  waited for the owner's `setAcceptedBlockHash`.

## [0.9.0]

### Breaking Changes

- **Shellnet runs on a new `AckiNackiBridge`, `0xaf413BC4BFeb55b5dd31dD48D7AD75EC47A21aDe`**, on
  Arbitrum Sepolia from block `328488622`, with `eccBridge` 1.17.0 and `EthBeaconLightClient` 1.7.0.
  `0xcEe5D884BC1b7F4CC84A31FEA74f3C8809D19Bd5` is paused, its treasury moved to the new bridge, and
  `eccBridge` no longer trusts it. Set `BRIDGE_ADDRESS`, `BRIDGE_DEPLOY_BLOCK` and `FROM_BLOCK` as
  `README.md` lists them.
- `eccBridge` 1.17.0 (code hash `c25d1ac0…`) proves a deposit from its Ethereum receipt instead of
  a ZK proof: `finalizeDeposit(uint256 chainId, bytes header, uint16 txIndex, bytes[] receiptProof, uint16 logIndex)`,
  `logIndex` counted within the receipt. Switch every caller to
  `contracts/an/0.80.1_compiled/exchange/eccBridge.abi.json`; finalized deposits keep their vouchers.
- The deposit circuit, its VK (`f09aa7fa…`), `deposit-prover/` and refusal 220 are removed.
- New `finalizeDeposit` refusals: 244 (not the `Deposit` log), 300–305 (bad receipt proof), 307
  (no log at `logIndex`), 308 (failed transaction); 224 is a block not anchored for `chainId`, 222
  an untrusted emitter, 214 an amount over uint64. Anchor a block only under its own chain.
- `eccBridge` is built with `sold` 0.80.1 into `contracts/an/0.80.1_compiled/exchange/`
  (`place.json` still places it at `contracts/0.80.0_compiled/exchange/`). Upgrade a 1.16.0 bridge
  with `updateCode` and an empty `userCell`, then restore trusted EVM bridges, anchors and light clients.
- The release ships no deposit prover and no `kzg_params_18.srs`: drop `BRIDGE_DEPOSIT_PROVER_DIR`,
  `DEPOSIT_PROVER_DIR`, `DEPOSIT_FETCH_DEPOSIT_DATA_BIN`, `DEPOSIT_EXPORT_VK_BLOB_BIN`,
  `DEPOSIT_EXPORT_BLAKE2B_PROOF_BIN`, `AN_DAPP_ID` and the relayer's `params/deposit-prover` mount.
- `deposit-relayer` refuses to start with `--deposit-prover-dir`, `--fetch-deposit-data-bin`,
  `--export-vk-blob-bin`, `--export-blake2b-proof-bin`, `--prover-rpc-url`, `--degree`,
  `--max-data-byte-len`, `--max-log-num`, `--dapp-id`, `--work-dir` or `prove-one --log-dir`;
  `prove-one --out-dir` writes `witness.json`, which `finalize-one --bundle-dir` reads; the
  `deposit_relayer_prover_stage_*` metrics are removed.
- `ackinacki-bridge` requires `eccBridge` 1.17.0 exactly; `deposit` drops `--deposit-prover-dir`,
  `--log-dir`, `--prover-timeout-s`, `BRIDGE_DEPOSIT_PROVER_DIR` and `BRIDGE_DEPOSIT_LOG_DIR`, writes
  `<work-dir>/<op-id>/receipt_proof.json` at step 7, and its success JSON drops
  `tx.access_list_len`. Upgrade the AN bridge, the CLI and `deposit-relayer` together.
- A deposit whose receipt proof needs more than the 500 000 gas an external message may spend
  (about 65 or more other events before `Deposit` in its transaction) cannot be finalized: CLI exit
  35, `deposit-relayer` `unprovable_deposit_ids`. Make every deposit a transaction of its own.
- The EVM RPC for deposits must serve `eth_getBlockByHash` and `eth_getBlockReceipts`.
- `scripts/deposit_anchor_params.py` takes a `witness.json`, or `--chain-id` with `--block-hash`;
  `--verify` refuses a node whose `eth_chainId` is not the anchor's chain.

- Only USDC can be bridged: Acki Nacki has no other currency for the bridge to mint. `eccBridge`
  `setBridgeToken` refuses any ECC id but `3` with exit code 242, and `AckiNackiBridge` lists USDC
  in its constructor and has no `listToken` or `delistToken`. A new currency takes new versions of
  both contracts, but no circuit or verification key change.
- The Acki Nacki bridge contract `eccUSDCBridge` is now `eccBridge`, since its accounting is
  per token. Its source, `.tvc` and `.abi.json` are renamed, including their placed paths
  in `contracts/an/place.json`, and `getVersion` returns `eccBridge`. The rename changes nothing in the ABI. Anything
  that reads these files by path must follow. `USDC_BRIDGE_*` settings and `USDCBridge.keys.json`
  keep their names.
- `deposit` is now `deposit(address token,uint256 amount,bytes32 anAccount)`; `Deposit` adds
  the token as its sixth field. Redeploy the EVM bridge and update clients and indexers together.
- The deposit circuit has 13 public inputs (`token` at slot 11, `promiseCommit` at 12) and a new
  VK (SHA-256 `f09aa7fa781fd111dbc6421fdc3aed33af633a9c2fc696b9649d80b717c007b9`).
  Deploy `eccBridge` 1.16.0 and the matching prover/CLI together. Old-event receipts cannot
  be re-proven with this key: finalize pending deposits on the old pair before switching.
  `eccBridge` 1.17.0 drops the circuit again (see above).
- After the upgrade to `eccBridge` 1.16.0, and on a fresh zerostate, the AN token registry
  is empty: every deposit, USDC included, is refused with 241 until `setBridgeToken` registers
  USDC as ECC `3` for each source chain. Pause the AN bridge and let pending vouchers confirm
  before `updateCode`; register, then unpause.
- `ackinacki-bridge` requires AN bridge 1.16.0 (`MIN_BRIDGE_VERSION`) for the token registry
  and token-aware voucher callback. Withdrawal preflight also requires EVM `usdcTokenId()` and
  `maxWithdrawalAmount(uint32)` getters. Upgrade the paired contracts and CLI together.
- The EVM storage layout adds `_tokens`, `_tokenIdOf`, `_tokenRegistered` and `_listedTokenIds`
  after `treasuryBalance`, shifting later slots (`supplyMultiplierBps` moves from slot 5 to 9).
  Redeploy; do not reuse historical storage offsets.
- Deployment scripts use `USDC_TOKEN_ID` instead of `WITHDRAW_ALT_TOKEN_ID`; shellnet preflight
  uses `EXPECTED_USDC_TOKEN_ID` and reads `usdcTokenId()`. Use ECC id `3` with the current AN
  bridge. `DeployRealBridge` defaults to `3`.
- The BK-set file is gone: `--bk-set-config` / `BRIDGE_BK_SET_CONFIG` (`relayer daemon-live`,
  `compute_bridge_anchors`, `bridge-prover-daemon`, `bridge-verifier-daemon`),
  `BRIDGE_BK_SET_BOOTSTRAP`, `BRIDGE_BK_SET_TARGET_SEQNO`, the `seed_prover_bk_set` example, the
  Compose service `fold-bk-set`, the `keys/bk_set.json` mount, `BRIDGE_BK_SET_EXPECTED_SHA256`
  and `bk_set.shellnet.json` / `bk_set.local.json` are removed. Drop them from env files and
  scripts (`--bk-set-config` is refused now); keep `state/`.
- A cold start of `daemon-live` or `bridge-prover-daemon` without `state/prover_bk_set.json`, and
  every `compute_bridge_anchors` run, need gql-server >= 1.5.0 serving `blockchain.latestBkSet`;
  against an older server they exit 1 at once. A restart whose `state/` still fits the contract does not.
- `EthBeaconLightClient` 1.7.0 keeps a proven Ethereum block hash 14 days instead of a year
  (`PROVEN_WINDOW_SLOTS = 100_800`), and `slotsPerYear()` is now `provenWindowSlots()`. Upgrade a
  running light client with `updateCode` (empty `userCell`): it then deletes the older hashes and
  has the bridge forget them, at most 32 per transaction, two to three weeks for shellnet's backlog.
  A block older than 14 days can no longer be accepted through the light client. Point anything
  that reads `slotsPerYear()` at the new getter.
- `eth-lc-relayer daemon` does not start without `ETH_RPC_URL` (`--eth-rpc-url`): set it to an
  execution RPC of the followed chain.
- The `eth-lc-relayer` container needs about 100 GB of memory: two step proofs at once
  (`LIGHT_CLIENT_PARALLEL_PROOFS`, default 2) beside a rotate stage; 75 GB with `1`. Raise a
  memory limit set for the previous 75 GB. A host running all of `docker/compose.yaml` needs 256 GB.

### New / Improvements

- `eth-lc-relayer arbitrum-anchors` sends `submitAncestry` for the Ethereum epoch each Arbitrum
  assertion landed in, to the light client the bridge's `getLightClient` names, once its head has
  passed that epoch; at most three sends per block. Upgrade it first, then turn `SUBMIT_ANCESTRY`
  (`--submit-ancestry`) off on `eth-lc-relayer daemon`: the daemon's spans admitted every block.
  `docker/env/eth-lc-relayer.env.example` no longer sets it.
- `eth-lc-relayer daemon` proves every Ethereum checkpoint: a watcher asks the beacon node every
  slot, apart from proving and sending, and queues each checkpoint on disk in
  `<state file>.steps/` as it appears; proofs run in the background, `--parallel-proofs`
  (`LIGHT_CLIENT_PARALLEL_PROOFS`, default 2) at once. A checkpoint that fails is tried again
  until it is on chain, and a version signed by fewer than 342 of the committee is not taken.
- `eth-lc-relayer daemon --metrics-addr` (`ETH_LC_RELAYER_METRICS_ADDR`) serves `GET /metrics` with
  the counter `eth_lc_relayer_checkpoint_failures_total{stage="prove"|"submit"|"rotate"}`;
  `docker/compose.yaml` publishes it on `ETH_LC_RELAYER_METRICS_PORT` (default 9468). Add it to
  the scrape config.
- `eth-lc-relayer daemon` closes the blocks of checkpoints it missed with `submitAncestry` back from
  the next one and logs `checkpoints missed` as an ERROR.
- `EthBeaconLightClient` 1.7.0 `submitAncestry` takes 2 to 33 headers and needs only the last one
  proven; it admits every header before it.
- `export_step_vk_blob` always keeps its proving key, in `STEP_KEY_DIR` or `step-key/` next to the
  SRS, and replaces a key another build generated; `lc-keygen` is optional.

- `relayer daemon-withdraw` and `daemon-bridge` retry existing proof files on `TransferTooLarge`
  or `UnsupportedTokenId`, instead of parking them; later payable proofs continue to be submitted,
  and such a proof does not slow other payouts or `verifyBlock` with `--backoff-max-secs`.
- `deposit-relayer` keeps retrying a deposit refused with 241 (`ERR_TOKEN_UNREGISTERED`) or 243
  (`ERR_TOKEN_DEPOSITS_DISABLED`) without counting it against `--skip-after-attempts`, so it is not
  parked while a token is unregistered or closed on AN.
- `eccBridge` 1.16.0 (code hash `e6810f06…`) credits the proven ERC-20 to its registered
  ECC currency and tracks outstanding inventory independently for each source chain and currency.
  Before opening deposits on EVM, register USDC under ECC id `3` on AN with
  `setBridgeToken(chainId, evmToken, tokenId, maxTransfer, maxTvl, depositsEnabled)`; limits use
  token base units. AN refuses unregistered tokens and the CLI refuses mismatched currency ids.
  `DepositVoucher` 1.5.0 carries the token to `confirmTokenDeposit`; the existing
  `initiateWithdrawal` and `confirmDeposit` signatures are preserved (`finalizeDeposit` changes
  in 1.17.0, see above).
  Upgrading from 1.15.0 requires the structured `userCell` returned by
  `BridgeZerostateData.getTokenUpgradeData(newVoucherCode)`, followed by token registration
  and restoration of the trusted bridge, EVM bridge (`setEvmBridge`) and anchor configuration. Subsequent upgrades preserve
  token configuration and outstanding inventory automatically.
- `ackinacki-bridge withdraw --token-id` selects the registered ECC currency (default `3`,
  USDC). Amount precision comes from the destination token registry; no rounding is performed.
  Withdrawal records and locks include the currency, while existing USDC keys are preserved.
  The JSON burn summary includes `token_id` and uses that token's decimal precision.

- `AckiNackiBridge.migrateToken(tokenId, successor)` (owner, paused only) hands a non-USDC listing's
  custody and liabilities to the successor through its `fundToken`, with nothing minted on Acki Nacki.
  The successor must list the same token under the same id, with a withdrawal cap no lower than the
  old one. When replacing a bridge, call it for every such token before `setEvmBridge` reopens
  withdrawals: both bridges can refuse a later burn of a token left behind, with the ECC already burned.
  With USDC the only listed token, it has nothing to hand over today.
- The EVM token registry exposes `setTokenLimits`, `setTokenDepositsEnabled`, `tokenInfo`,
  `tokenIdOf`, `listedTokenIds`, `liabilitiesOf` and `maxWithdrawalAmount`. Liabilities and limits
  use each token's base units; AAVE stays USDC-only. Withdrawals require a listed id and outstanding
  liabilities.
- `--token` (`DEPOSIT_TOKEN`) defaults to the EVM bridge's `usdc()` and refuses a token the bridge
  does not list. Amounts use the listing's decimals, checked against the ERC-20. Deposits retain
  exact-balance and uint64 width checks.

- The constructor emits `TokenListed` for USDC; owner changes emit `TokenLimitsSet` and
  `TokenDepositsEnabledSet`. Deposits can revert with `TokenNotListed` or `TokenDepositsDisabled`;
  `setTokenLimits` can revert with `TokenLimitsInvalid` or `TokenLimitExceedsMintCeiling`.
- AN `setBridgeToken` refuses a lower `maxTvl`. `finalizeDeposit` does not reserve capacity, so two
  deposits finalized against the same headroom can still leave the later confirmation refused with
  `ERR_TVL_CAP`. Close deposits on EVM or lower the EVM TVL cap to throttle intake. Closing the AN
  switch or lowering AN `maxTransfer` also holds back deposits already locked on EVM.
- `relayer daemon-live` starts under a running bridge with no local state, in the rotation hold
  window too: it builds the BK set from GraphQL and checks it against the contract. The Compose
  `preflight` no longer refuses that start once the contract has moved past
  `BRIDGE_BOOTSTRAP_SEQNO`.
- `bkSetUpdates` queries filter by `thread_id` and height instead of paging through the whole
  rotation history.
- `daemon-live` renames a `prover_bk_set.json` that does not fit `state/` to
  `prover_bk_set.json.mismatch-<unix time>` and rebuilds it; `bridge-prover-daemon` does so for a
  file left by a start that never acknowledged a bundle. Delete such files once inspected.

### Fixes

- `scripts/ursus/deposit-relayer.service` starts again: in `deposit-relayer.env` replace
  `DEPOSIT_RELAYER_STATE` with `DEPOSIT_RELAYER_STATE_DIR` and `DEPOSIT_RELAYER_LOG_DIR` and drop
  `AN_BRIDGE_ABI_PATH`.
- Listed ERC-20 tokens whose `transfer` / `transferFrom` return no data can deposit and pay out.
  False and malformed returns still revert, and exact custody-delta checks remain in force.
- USDC deposit limits cannot exceed AN's 50 USDC per transfer and 10,000 USDC per-chain
  outstanding caps. Lowering deposit limits leaves existing withdrawals payable; payout caps
  retain the highest accepted deposit limit. Withdrawal preflight checks the payout cap and ECC
  id before a burn. Configuration-dependent payout reverts retry the existing proof file.
- Deposit preflight retries transient failures of `usdc()`, `tokenIdOf()` and `tokenInfo()`
  for up to 120 seconds; wrong-chain and missing-contract errors are reported before those reads.
- The web UI checks USDC's current `tokenInfo` transfer limit, TVL capacity and deposit switch
  before approval and again before deposit. A closed, absent or unreadable listing refuses the request.
- `eth-lc-relayer arbitrum-anchors` discovers the new token-bearing `Deposit` event.
- `daemon-live` catches up rotations another relayer applied to the bridge, at startup and while
  running, instead of stalling.
- `daemon-live` no longer gets stuck after a stop between a bundle and a rotation at the same height.
- `daemon-live` no longer proves again a rotation the contract already holds.
- `daemon-live` on a bridge seeded at 0 (`BRIDGE_BOOTSTRAP_SEQNO=0`) no longer stops when restarted
  in the rotation hold window before its first `verifyBlock`.
- `daemon-live` and `bridge-prover-daemon` can prove a rotation when the bundle at its height was
  verified first.
- `daemon-live` exits with code 1 (`BK set diverged from the bridge at rotation …`), naming both
  sides, when its BK set is not the one that signs the next rotation on Acki Nacki or a rotation it
  catches up does not match the contract's BK set; if it stops the same way again after a restart,
  check that `BRIDGE_GQL_ENDPOINT` serves the network the bridge was deployed for.

## [0.8.0] – 2026-11-06

### Breaking Changes

- **Shellnet runs on a new `AckiNackiBridge`, `0xcEe5D884BC1b7F4CC84A31FEA74f3C8809D19Bd5`**, on
  Arbitrum Sepolia from block `326573145`, with `eccUSDCBridge` 1.15.0. `eccUSDCBridge` no longer
  trusts `0x3FB082a905a895151224F6d93bD074E816338638`. Set `BRIDGE_ADDRESS`,
  `BRIDGE_DEPLOY_BLOCK` and `FROM_BLOCK` as `README.md` lists them.
- **AAVE is mandatory, automatic, and Arbitrum Sepolia only** (#142). Redeploy the bridge:
  storage slots from `owner` on move down by one (`supplyMultiplierBps` is slot 5), and the
  constructor reverts `InvalidAaveAddress` when either AAVE address is zero, on every chain.
  - `supplyToAave(uint256)` is removed, and with it the errors `AaveDisabled` and
    `NothingToSupply`. A keeper that called it has nothing left to call. `deposit` now keeps
    `liquidReserveBps` of the book liquid and supplies the rest once the liquid principal reaches
    `supplyMultiplierBps` times that; below it a deposit makes no pool call. A pool that refuses
    never fails a deposit: it emits `AaveSupplyRefused` and the USDC stays on the bridge. USDC sent
    to the bridge directly is never supplied.
  - `withdrawByProof` pays from the bridge's USDC while the liquid principal covers the payout.
    Otherwise it pulls from AAVE what the USDC on hand cannot pay — if the pool cannot return that,
    the payout reverts and its nullifier stays unused, as before — and tries to pull enough more to
    leave the target of the new book liquid; a refused refill emits `AaveRefillFailed` and the
    payout still goes through.
  - `setLiquidReserveBps` reverts `ReserveBpsTooLow` below `1_000` (10 %); it and
    `setSupplyMultiplierBps` revert `ReserveBandTooWide(reserveBps, multiplierBps)` when their
    product exceeds 100 %, and `setSupplyMultiplierBps` reverts `MultiplierTooLow` at 1× or below.
  - `excessUsdc()` returns the liquid USDC above the principal that a pool loss does not need,
    `min(U + S − B, U + A − B)`: USDC sent to the bridge is skimmable while principal sits in the
    pool, and never while it covers a loss.
  - `DeployRealBridge` deploys on Arbitrum Sepolia (421614) only, on the AAVE market there: pool
    `0xBfC91D59fdAA134A4ED45f7B584cAf96D7792Eff`, aToken
    `0x460b97BD498E1157530AEb3086301d5225b91216`, Circle USDC
    `0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d`, from `script/ArbitrumSepoliaAave.sol` with no
    override. Chain ids 1 and 11155111 and `USE_AAVE` are gone; `USE_AXIOM_ORACLE=true` reverts.
    `deployment_real.json` gains `aave_pool` and `aave_ausdc`. `DeployShellnetE2EBridge` gets the
    same market on 421614 and reverts on any chain but 421614 and anvil; `DeployTestBridge` runs on
    anvil only and needs `USDC_ADDRESS`.
  - `DeployReuseVerifiersBridge.s.sol` and `crates/bridge-prover-libraries/scripts/deploy_bridge_bundle.sh`
    are removed. Deploy with `DeployShellnetE2EBridge` on Arbitrum Sepolia, fed by
    `compute_bridge_anchors`, as `tests/e2e/local-net/prover-host/jobs/deploy.sh` does.
  - Replacing the live 421614 bridge `0x3FB082a905a895151224F6d93bD074E816338638` follows
    `docs/aave-yield.md`; it predates `migrateTreasury`, so the new bridge's owner covers its
    `treasuryBalance()` with `fundTreasury`. Before `migrateTreasury` on a bridge with this change,
    pull the position back with `withdrawFromAave(type(uint256).max)` (`TreasuryNotLiquid`
    otherwise).
- **A withdrawal proof names the one EVM bridge that may pay it** (bridge-audit#140). A second
  `AckiNackiBridge` on the same chain for the same Acki Nacki bridge could pay a withdrawal the
  first had already paid; it no longer can, and neither bridge has to be paused for that. Burns
  made before the switch below are paid by the bridge they named. Upgrade in this order:
  `eccUSDCBridge` on Acki Nacki, then a newly deployed `AckiNackiBridge` with the new verifier,
  then `setEvmBridge` for its chain, then the relayers and `ackinacki-bridge`. Replacing an
  existing bridge closes withdrawals to its chain (`setEvmBridge(<chainId>, 0)`) until the old
  bridge has paid the burns bound to it and its principal has moved; deposits stay open. The
  order is in `docs/aave-yield.md`, "Replacing a bridge on the same chain".
- **Circuit 4 verification key rotated.** Withdrawal proofs built for the previous key do not
  verify against the new `BridgeWithdrawalAggregatorVerifier`, and new proofs do not verify
  against the old one. `BridgeWithdrawalAggregatorVerifier.{bin,sol}` and its
  `_calldata.bin` are regenerated; the `vkDigest` pinned in `ShplonkDeployLib`
  (`WITHDRAWAL_VK_DIGEST`) and the Yul code hash (`WITHDRAWAL_YUL_CODEHASH`) change with them.
  The verifier is immutable in `AckiNackiBridge`, so a bridge needs a new deployment. Circuit 4
  has twelve public inputs, the twelfth being `dstBridge`; `proof_event_*.json` carries twelve
  `public_instances_hex`, the aggregated calldata is 3 712 bytes with the inner-VK digest at
  word 24, and the witness JSON is `schema_version` 2. Event keys under `params/` carry circuit
  revision 4: the first prover or CLI run regenerates `event_pk.bin` / `event_vk.bin`. Burns made
  before the upgrade are proven with the release their bridge was deployed for.
- **`eccUSDCBridge` 1.15.0** (code hash `71074c89af517458c73566d3e84937279547622e01e827eb9bf7161e156135a3`):
  `WithdrawalInitiated` gains `uint160 dstBridge` between `tokenId` and `sender` (event id
  `0x728804fc`); `WithdrawalRefused` is unchanged. New owner call `setEvmBridge(dstChainId,
  evmBridge)` (`0` clears) and getter `getEvmBridge(dstChainId)`. A withdrawal to a chain with no
  EVM bridge set is refused with reason 239 (`ERR_NO_EVM_BRIDGE`) and burns nothing. The binding
  is not carried through `updateCode`: call `setEvmBridge` for every chain right after the
  upgrade, before withdrawals reopen. The zerostate binds `BRIDGE_ZS_L1_BRIDGE` for
  `BRIDGE_ZS_L1_CHAIN_ID`.
- **`AckiNackiBridge.withdrawByProof`**: `WithdrawalPublicInputs` gains `dstBridge` as its last
  field, so the selector is `0xc7d38069` (was `0xa9753d18`) and
  `IBridgeWithdrawalVerifier.verifyWithdrawal` is `0xbcd3e6c9`. A proof whose `dstBridge` is not
  the bridge's own address reverts `WrongDstBridge(uint256)`. Tooling that encodes the call by
  hand needs the twelve-field tuple.
- **`ackinacki-bridge withdraw`** needs `eccUSDCBridge` 1.15.0. Before burning it requires
  `getEvmBridge(<chain>)` to equal `--bridge-address` and stops with exit 2 otherwise, naming
  the bridge Acki Nacki binds that chain to. After the burn it checks that the captured event
  names `--bridge-address` and stops with exit 13 otherwise, before proving; re-run with the
  bridge the message names and `--allow-retry` — the idempotency key does not include the
  bridge, so the run resumes without a second burn; without the flag it stops with exit 3. Deposits still work against 1.14.0.
- **`relayer daemon-withdraw` and `relayer daemon-bridge`** park a `proof_event_*.json` whose
  `dstBridge` is another bridge without sending it, and treat `WrongDstBridge` as permanent;
  `relayer submit-withdraw` and `relayer withdraw-e2e` refuse such a proof. `bridge-verifier-daemon`
  accepts twelve public instances and refuses eleven.
- `deposit-relayer arbitrum-anchors` and `deposit-relayer arbitrum-vector` move to `eth-lc-relayer`
  (`arbitrum-anchors` needs a build with `--features live-submit`): change the binary in the unit
  file and drop `deposit-relayer`'s global `--state` if the command line has it; the subcommands'
  flags and environment variables carry over; the `ARBITRUM_ANCHOR_STATE` file gives way to the
  state directory of the next entry.
- `EthBeaconLightClient` and `ArbitrumBlockVerifier` are built with the `sold` 0.81.1 release and
  move to `contracts/an/0.81.1_compiled/exchange/` (code hashes `d0fa5bca…`, `7bf4ec29…`); ABIs
  are unchanged, and the relayers build them in from the new folder. Rebuild with
  `make SOLD_0_81_1=<sold 0.81.1>`.
- **`AckiNackiBridge` constructor: `BridgeWithdrawConfig` gains a last field, `predecessor`** —
  the bridge on the same chain whose treasury this one may take over with `migrateTreasury` /
  `fundTreasury`, or zero. A non-zero one must have code on this chain and the same
  `WITHDRAW_DAPP_FR` / `WITHDRAW_ACC_FR`, else the deploy reverts `InvalidPredecessor`; it need not
  be paused. New view: `predecessor()`. Update tooling that encodes the constructor; deployed
  bridges are unchanged. The bridge deploy scripts read it from `PREDECESSOR_BRIDGE` (optional,
  zero by default); `deploy_bridge_bundle.sh` requires `PREDECESSOR_BRIDGE` to be set, to the zero
  address if there is none.
- Every long-running service takes three directories and writes nowhere else
  (bridge-audit#132): `--state-dir`, `--work-dir`, `--log-dir`, each with an environment
  variable (`DEPOSIT_RELAYER_*_DIR`, `ETH_LC_RELAYER_*_DIR`, `ARBITRUM_ANCHORS_*_DIR`,
  `BRIDGE_WORK_DIR` and `BRIDGE_LOG_DIR` beside `BRIDGE_STATE_DIR` for `relayer daemon-live`).
  The state is a directory now: `deposit-relayer daemon --state` / `DEPOSIT_RELAYER_STATE`,
  `eth-lc-relayer daemon --state`, `eth-lc-relayer arbitrum-anchors --anchor-state` /
  `ARBITRUM_ANCHOR_STATE` and `relayer --state` / `RELAYER_STATE_PATH` are gone. An old
  command line stops: without the directory flags clap names the missing ones, and an old
  `--state` flag or `*_STATE` variable beside them fails with the migration hint. Move each
  state file into
  its service's state directory (`deposit-relayer-state.json`, `eth-lc-relayer-state.json`,
  `arbitrum-anchors-state.json`, `relayer-state.json` next to `prover_state.json`); the
  daemons name the files; `deposit-relayer`, `eth-lc-relayer daemon` and `arbitrum-anchors`
  refuse to start when they find other JSON files in their state directory but not their own
  (`relayer daemon-live` re-reads the bridge's on-chain state at start, so its cursor file is
  rebuilt). `deposit-relayer status` and `prove-one`, `eth-lc-relayer prove-one`,
  `set-committee`, `submit-rotate` and the other `relayer` daemon modes take the directory flags
  too; `set-committee` and `submit-rotate` take the daemon's state lock, so the daemon is
  stopped while they run. The provers' files go under the work directory instead of the system
  temp directory, their transcripts and each daemon's own log (a file per day, the newest 14
  kept, beside stdout) into the log directory.
- The contract ABIs are built into the binaries: `AN_BRIDGE_ABI_PATH`,
  `AN_ARBITRUM_VERIFIER_ABI_PATH`, `AN_LC_ABI_PATH`, `AN_USDC_ABI_PATH` and their flags are
  removed from `deposit-relayer` and `eth-lc-relayer`; `crates/eth-light-client-relayer/abi/`
  is gone. Remove the variables from the unit files.
- The Docker Compose kit moved from `crates/bridge-relayer-daemon/deploy/shellnet-l2` to
  `docker/` and covers every service (bridge-audit#135): `docker/compose.yaml` runs
  `daemon-live`, `deposit-relayer`, `eth-lc-relayer` and `arbitrum-anchors` from the images
  `docker/Dockerfile` builds, with the one-shot commands `preflight`, `lc-keygen`,
  `fold-bk-set` and `cli` under `--profile ops`. The old `compose.yaml`, `compose.env.example`
  and `Dockerfile` are deleted; the scripts are `docker/relayer/`, the runtime env template is
  `docker/env/daemon-live.env.example`, the compose service `relayer` is `daemon-live`. The
  BK set file is no longer baked into the image: it is mounted from `$BRIDGE_OPT/keys/bk_set.json`,
  and `EXPECTED_BRIDGE_COMMIT` is the commit of the image. `EXPECTED_RELAYER_SHA256` and
  `EXPECTED_AGGREGATE_PROOF_SHA256` are optional. The layout and the migration are in
  `docker/README.md`.
- `eth-lc-relayer daemon` proves the committee rotate itself (bridge-audit#145). With rotate on
  (the default) it needs two more prover binaries beside `--rotate-prover-bin`:
  `--shard-prover-bin` / `LIGHT_CLIENT_SHARD_PROVER_BIN` (`export_shard_snark`) and
  `--step-snark-prover-bin` / `LIGHT_CLIENT_STEP_SNARK_PROVER_BIN` (`export_step_snark`), all three
  built from `eth-light-client-prover` with `--features aggregation`, and two SRS files in
  `--prover-dir`: `kzg_bn254_21.srs` (the release asset of that name) and `kzg_bn254_20.srs`,
  cut from it once with `downsize_srs --input kzg_bn254_21.srs --output kzg_bn254_20.srs --k 20`
  (`eth-light-client-prover`'s, shipped in the `bridge-eth-lc-relayer` image). Without them it
  refuses to start and names what is missing; `--no-rotate` starts it without.
  `scripts/ursus/eth-light-client-relayer.service` and its env example carry the new binaries
  and the `--state-dir` / `--work-dir` / `--log-dir` flags (`ETH_LC_RELAYER_*_DIR` in the env
  file) in place of `--state`: update an installed unit before restarting it. In Docker the
  `bridge-eth-lc-relayer` image ships the binaries; put `kzg_bn254_21.srs` into
  `$BRIDGE_DATA/params/lc-prover/` and cut `kzg_bn254_20.srs` beside it (`docker/README.md`,
  Install, item 2). The daemon no longer auto-rotates the one committed fixture period.
  Verification keys are unchanged.
- `export_shard_snark`, `export_step_snark` and `rotate_tree_n8` no longer fall back to an SRS
  under `data/`: `SHARD_SRS_PATH`, `STEP_SRS_PATH` and `OUTER_SRS` are required, and `STEP_SRS`
  with a step snark. `rotate_tree_n8` fails when `STEP_DIR` is set and holds no
  `step_proof.bin`, instead of building the tree without the step snark, which is a different
  circuit than the one the light client pins.

### New / Improvements

- `eth-lc-relayer daemon` starts the rotate of period P as soon as the contract holds P and the
  beacon serves `light_client/updates?start_period=P`, in the background while the steps of P go
  on. Its stages run as child processes and keep their inputs and outputs in
  `<work-dir>/rotate-<P>/`: a restart re-runs only the stage that had not finished, and the
  directory goes once the contract is past P. The stages' proving keys are written to
  `<prover-dir>/rotate-keys/` on the first rotate after an install or a binary upgrade and
  reused after that. Before `submitRotate` the daemon checks the bundle: a bundle for a period the
  contract has left is dropped, and one whose verification key is not the pinned
  `rotate_vk_blob.bin` or whose current committee is not the contract's is logged and not sent.
  Each stage is killed after `--rotate-timeout-secs` (default 10800) and on daemon shutdown;
  transcripts are `rotate-<P>-<stage>-<time>-{stdout,stderr}.log` in `--log-dir`. A failed
  stage is started again after 10, then 20 minutes, from the beacon node's answers fetched anew;
  after the third failure in a period the daemon leaves that period alone. A `submitRotate`
  whose outcome stays unknown no longer holds up the steps: it is sent again on the next ticks
  until it lands or the contract moves past it. A bundle proven for another Gloas fork slot than the contract's
  is proven again instead of sent. To prove a period again by hand, stop the daemon, remove
  `<work-dir>/rotate-<P>/` and start it. The prove takes about 1.5 h; the tree stage peaks at
  about 50 GB RSS and the step prover keeps running beside it, so plan for about 75 GB (a
  container memory limit has to sit above that). `rotate-keys/` takes about 40 GB of disk. The
  nodes need the tvm-sdk#284 decider (tvm-sdk `v3.1.0.an`).
- `--owner-hop` works with rotate on: at the first update of a new period without a sent rotate,
  the daemon logs an error naming why (still proving, failed, refused) and falls back to the owner
  hop; a rotate sent and not yet confirmed gets five sends first. Once the contract refuses
  the hop (after `disableOwnerRotation`) the daemon stops hopping and proves the rotate past the
  boundary instead; take `--owner-hop` off when disabling owner rotation. It no longer requires
  `--no-rotate`. `docker/compose.yaml` runs `eth-lc-relayer` that way
  (`--owner-hop --rotate-timeout-secs 10800`, no `--no-rotate`).
- `export_shard_snark`, `export_step_snark` and `rotate_tree_n8` prove a live hand-off:
  `ROTATE_UPDATE_PATH` names the beacon update of period P (`/updates?start_period=P`) and, for
  `export_step_snark`, `COMMITTEE_JSON_PATH` the update of P−1, whose next committee signed it.
  `ROTATE_KEY_DIR` keeps their proving keys between runs; a key written by another build is
  regenerated, not used.
- `AckiNackiBridge.migrateTreasury(address successor)` (owner, paused only) sends the whole
  `treasuryBalance` to a contract whose `predecessor()` returns this bridge; emits
  `TreasuryMigrated`. The bridge cannot tell a real successor from any contract giving that answer:
  the owner key decides where the book goes. Pull AAVE principal back first (`TreasuryNotLiquid`).
- `AckiNackiBridge.fundTreasury(uint256 amount)` (owner or `predecessor`) adds USDC to
  `treasuryBalance` with no `Deposit` event and no `MAX_BRIDGE_TVL` check; emits `TreasuryFunded`.
- `deposit-relayer` needs an EVM RPC that serves `eth_getLogs` and transaction receipts for at
  least the last 7 days (30 preferred); one that keeps ~10 000 blocks cannot prove a deposit
  older than that. Check `RPC_URL` before the next restart.
- Images for every service, built from the sources of one commit by `docker/Dockerfile`:
  `docker.gosh.sh/bridge-relayer`, `bridge-deposit-relayer`, `bridge-eth-lc-relayer` and
  `bridge-cli` (`.woodpecker/images.yaml`: built on every pull request, pushed on `main` and
  on a version tag, tagged `sha-<12>`, `latest` and the release). `--target tools` gives
  every binary as plain files.
- `deposit-relayer` reads `RPC_URL`, `BRIDGE_ADDRESS` and `EXPECT_CHAIN_ID` from the
  environment, `eth-lc-relayer arbitrum-anchors` reads `BRIDGE_ADDRESS`, `PARENT_LOG_SPAN` and
  `ARBITRUM_LOG_SPAN`: a service is configured from an env file alone.
- `deposit-relayer` and `eth-lc-relayer` cut every URL in their logs and prover transcripts to
  `scheme://host`: RPC URLs carry API keys, and transport errors quote them.
- `ackinacki-bridge deposit --log-dir` / `BRIDGE_DEPOSIT_LOG_DIR` keeps each prover tool's
  stderr, one file per run; `withdraw` keeps the aggregator's calldata under `--work-dir`.
- The five `*.patch` files in the repository root and `scripts/check_eth_beacon_lc_sources.sh`
  are removed: acki-nacki takes the AN contracts through `contracts/an/place.json`. Nothing to do.
- `AckiNackiBridge` gains `setSupplyMultiplierBps(uint256)` (owner) and the view
  `supplyMultiplierBps()`, default `20_000` (2×); it emits `SupplyMultiplierBpsSet(uint256)`. A
  deposit supplies once the liquid principal reaches that multiple of the target. New events to
  alert on: `AaveSupplyRefused(uint256 amount, bytes reason)` — the pool refused a deposit's
  supply, the USDC stayed on the bridge — and `AaveRefillFailed(uint256 amount, bytes reason)` —
  a payout went through but the pool did not return the refill above the shortfall. `reason` is
  the pool's revert data. `supplyForSelf(uint256)` is external only for the bridge's own use and
  reverts `NotSelf` for any other caller.
- `DeployShellnetE2EBridge`, `DeployTestBridge` and `GenDepositSetup` deploy a mock AAVE market
  on local anvil (31337). `DeployShellnetE2EBridge` and `DeployRealBridge` expose `deploy()`,
  which returns the bridge. The local e2e (`tests/e2e/local-net`) checks that the bridge is on the
  421614 market, that the deposit supplied part of its USDC, and that `withdrawByProof` pulled it
  back.
- `.woodpecker/solidity.yaml` runs the Arbitrum Sepolia fork suite
  (`AckiNackiBridgeArbSepoliaAaveForkTest`) against `https://sepolia-rollup.arbitrum.io/rpc` on
  every pull request; an outage of that RPC fails the check.

### Fixes

- `eccUSDCBridge` 1.15.0 (`contracts/an/0.80.0_compiled/exchange/`, code hash `71074c89…`):
  `disableOwnerAnchorsOn(l2ChainId)` for a chain with an Arbitrum block verifier throws
  `ERR_PARENT_OWNER_ANCHORS_ENABLED` (240) until the owner's anchors are off for the verifier's
  parent chain, and `deployL2Verifier` throws 240 on a closed chain for a parent chain the owner
  still anchors. Before, the owner could still reach a closed Arbitrum chain by accepting a
  parent-chain block, while `isOwnerAnchorsEnabled` reported it closed. Turn off Sepolia
  (or Ethereum) first, then the Arbitrum chain. `updateCode` drops the verifier code and the
  verifiers: install and deploy them again after the upgrade.
- `scripts/deposit_anchor_params.py --call` takes only `setAcceptedBlockHash`: `eccUSDCBridge` has
  no `attestBlockHash`. The `deposit-relayer` hint on exit code 224 names the Arbitrum block
  verifier (`eth-lc-relayer arbitrum-anchors`) as the anchor writer for an Arbitrum chain.
- `eth-lc-relayer daemon` no longer hangs on a rotate prover that prints more than a pipe
  holds: both streams are read to the end, and its transcript is written like the step
  prover's.
- Version tags publish their release assets again (`ackinacki-bridge-linux-x86_64.tar.gz`,
  `kzg_bn254_21.srs`, `kzg_params_18.srs`, `SHA256SUMS`). v0.3.0 to v0.7.0 have none;
  `install.sh` needs a tag cut after this change.
- `relayer daemon-live` no longer stalls after a late `applyBkSetUpdate` or `verifyBlock` receipt,
  or when its bundle cursor is behind a rotation the contract already accepted. If the receipt is
  not back within 180 seconds, the update counts as applied when the contract already shows that
  seq_no — and, for a rotation, the new BK-set commitment. A deferred rotation ack no longer fails
  the tick: the daemon acks the bundles the contract already has, then rotates. The rotation
  proof already built for that ack is kept until the cursor passes it, instead of being proved
  again on every tick of the catch-up. Restart the relayer. Do not delete `prover_state.json`
  because of this stall. Verification keys are unchanged.
- **A withdrawal in the last 128 blocks before an L2 boundary can be proven.**
  The Circuit 4 witness put that boundary's own L2 root into leaf 0 of its L1
  tree (every 16 384 blocks). The rebuilt root did not match the root the bridge
  stores, so `withdrawByProof` reverted `UnknownAnchor` on an L1 anchor, and an
  L2 anchor failed while the witness was built. The USDC was already burned on
  Acki Nacki. Leaf 0 is now the L2 root of the previous L2 boundary, or 32 zero
  bytes at the first boundary (block 16 384). A missing layer root fails the
  build instead of becoming a tree of zeros, and the rebuilt L1 root must match
  the root the key block published. No verification key changes.
  A `proof_event_*.json` already built with the old leaf 0 still makes
  `withdrawByProof` revert `UnknownAnchor`. `relayer daemon-withdraw` and
  `relayer daemon-bridge` treat that revert as transient and submit the same
  file again. Move those files out of `--proofs-dir`. Prove the withdrawal
  again with `ackinacki-bridge withdraw --allow-retry` (the burn is already
  recorded), or let `daemon-withdraw` / `daemon-bridge` pick up the new
  `proof_event_*.json`. Do this while that L2 root is still inside the bridge
  window (about 8 days at 3 blocks/s).
- `eth-lc-relayer daemon` exits cleanly on SIGTERM, as it does on SIGINT.
- `eth-lc-relayer arbitrum-anchors` and `arbitrum-vector` give up an RPC request after 60 s and
  retry on the next tick, instead of waiting forever on a node that does not answer.
- `eth-lc-relayer arbitrum-anchors` locks its `--anchor-state` file (`<file>.lock` next to it) and
  refuses to start while another instance holds it.
- `ackinacki-bridge` accepts bridges 1.14.0 and newer (`MIN_BRIDGE_VERSION`): a release build works
  with the deployed bridge, and `release.yaml` publishes the binaries again.
- A bridge on a fresh network can be seeded at the network's genesis instead of waiting for the
  first 16384-block boundary: `compute_bridge_anchors --seed-seqno 0 --level 2` prints the genesis
  (zero anchor, the BK set file's commitment) without reading the chain, and `relayer daemon-live`
  with `BRIDGE_BOOTSTRAP_SEQNO=0` proves its first bundle at seq_no 16384. L2 anchoring only.
- A bridge seeded on a key block of higher order than its anchor level (L2 on a W³ boundary, L1 on
  a W² boundary) no longer stalls `verifyBlock` at the next boundary of that order. On a
  `prover_state.json` an earlier build seeded that way, `relayer daemon-live` and
  `bridge-prover-daemon` refuse to start and name the layer: for `relayer daemon-live` remove the
  file and restart; for `bridge-prover-daemon` move it and `prover_bk_set.json` aside and restart
  with `BRIDGE_BOOTSTRAP_SEQNO` set to the bridge's seed seq_no.

## [0.7.0] – 2026-10-27

### Breaking Changes

- A CLI built before this release refuses a 1.14.0 bridge as newer than it knows: install this
  `ackinacki-bridge` before upgrading the bridge to 1.14.0.
- `deposit-relayer arbitrum-anchors` refuses to start without a state file and without
  `--from-block` (`BRIDGE_DEPLOY_BLOCK`), instead of scanning Arbitrum from block 0. It also refuses
  a verifier whose `getConfig()` names another chain, parent chain or rollup, a
  `--parent-rpc-url` without `eth_getBlockReceipts`, and a state file of another `--bridge-address`.

### New / Improvements

- `ArbitrumBlockVerifier` 1.0.0 (`contracts/an/0.81.0_compiled/exchange/`, code hash `ba8c1342…`):
  proves an Arbitrum block from the assertion its rollup posts on the parent chain and admits the
  block's hash to the bridge's anchor set without the owner; `proveBlock` is permissionless. Deploy
  it after the parent chain's light client with `deployL2Verifier(421614, 11155111,
  0x042b2e6c5e99d4c521bd49beed5e99651d9b0cf4)` or `deployL2Verifier(42161, 1,
  0x4dceb440657f21083db8add07665f8ddbe1dcfc0)`; see *Arbitrum blocks* in `contracts/an/README.md`.
  It accepts an assertion when it is posted, not when the rollup confirms it: on Arbitrum Sepolia
  only the rollup's validator whitelist backs that, so deploy 421614's verifier on test networks
  only. Rebuilding it needs `sold` 0.81.0 from TVM-Solidity-Compiler `feature/keccak256-builtin`.
- `eccUSDCBridge` 1.14.0 (code hash `5cada5db…`): `setL2VerifierCode`, `deployL2Verifier`,
  `getL2Verifier`, `acceptBlockHashFromL2Verifier`, error 237 `ERR_L2_VERIFIER_UNSET`, error 238
  `ERR_L2_VERIFIER_DEPLOYED` when `deployL2Verifier` is called again with the recorded verifier's
  code (a new rollup or parent chain needs new verifier code); `disableOwnerAnchorsOn` also takes a
  chain that has an Arbitrum verifier. `updateCode` from 1.13.0 keeps balances but not the verifier
  code or the verifiers: install and deploy them again.
- The zerostate installs the verifier code, and `place.json` places the verifier, `EthTrie.sol`,
  `ArbitrumBlockVerifierDeploy.sol` and the compiled verifier in acki-nacki.
- Arbitrum Sepolia (421614) is a deposit chain for the deposit prover and relayer;
  `ackinacki-bridge withdraw --to-chain` accepts 42161 and 421614, and the CLI knows bridge 1.14.0.
- `deposit-relayer arbitrum-anchors` gets the Arbitrum blocks that hold deposits accepted through
  `proveBlock`, with an Arbitrum RPC that keeps a few minutes of state (public ones keep ~30 s).
  Run one per Arbitrum chain next to `daemon`, keep `ARBITRUM_ANCHOR_STATE` across restarts, and run `eth-lc-relayer` with `--submit-ancestry`. It
  scans for deposits 240 blocks behind the Arbitrum head; a `proveBlock` Acki Nacki refuses is sent
  again after 5 minutes without holding up the others; a deposit block older than 393 168 blocks is
  logged as an error saying it now needs the bridge owner, and dropped. An RPC failure while it
  looks up a batch's last block is retried on the next tick instead of being read as "not posted
  yet". A batch whose last block's state the Arbitrum node no longer keeps ("historical state … is
  not available") is dropped at once, since the next batch covers the same deposits; any other
  failure on a batch is tried on at most 2 more ticks.
  `deposit-relayer arbitrum-vector` writes a test vector.
- `scripts/l2-block-proof-bench` runs the verifier offline; one proof costs about 0.55M gas on
  Arbitrum One data.
- `ackinacki-bridge deposit --network arbitrum-sepolia` deposits from Arbitrum Sepolia. A bridge
  whose `getL2Verifier(chainId)` names a verifier for that chain needs no light client there. While
  owner anchors are on, the wait prints the owner's `setAcceptedBlockHash` call, as on Sepolia; with
  them off, preflight refuses the deposit when the verifier's parent chain has no light client.
- The light client's step prover `export_step_vk_blob` keeps its proving key: `STEP_KEYGEN_ONLY=1`
  with `STEP_KEY_DIR` generates it once, and every later run with that `STEP_KEY_DIR` only proves
  (about 2 minutes instead of 6 on 24 cores). `eth-lc-relayer` passes its environment to the
  prover, so set `STEP_KEY_DIR` in its unit after one keygen run. The key is tied to the binary
  that generated it: after every prover upgrade the prover refuses the stored key until
  `STEP_KEYGEN_ONLY=1` is run again.
- `ackinacki-bridge deposit` tries a failed EVM read in preflight again for 2 minutes instead of
  refusing at once, so a load-balanced public RPC's dropped request no longer ends the run. A call
  that reverts or answers something other than the bridge's reply is refused at once.
- `ackinacki-bridge deposit --qr-mode local-key` signs with the key in `BRIDGE_DEPOSIT_PRIVATE_KEY`
  instead of a wallet, for unattended runs. It needs `--from-address`, which must be the key's
  address. `--from-address` now also reads `BRIDGE_DEPOSIT_FROM`. It never signs below the nonce
  after its own last transaction, so a load-balanced `--rpc-url` that missed the `approve` does not
  make the `deposit` reuse its nonce.

### Fixes

- `disableOwnerAnchorsOn(chainId)` in `eccUSDCBridge` 1.13.0 turns the owner writer off for any
  chain, including one with no light client, which then has no anchor writer until the next
  `updateCode`. 1.14.0 throws 226 for such a chain.

### Changed

- The `shellnet-l2` relayer kit (`crates/bridge-relayer-daemon/deploy/shellnet-l2`) runs against
  any EVM chain: `EXPECTED_EVM_CHAIN_ID` is the chain the bridge is deployed on (11155111
  Sepolia, 421614 Arbitrum Sepolia), and every `RPC_URL` / `RPC_FAILOVER_URLS` endpoint must
  serve it. Before, the entrypoint and the preflight refused any value but 11155111.

## [0.6.0] – 2026-10-23

### Breaking Changes

- `shellnet.common` no longer ships a relayer key: put your own Sepolia key into
  `crates/bridge-prover-libraries/.env` as `RELAYER_PRIVATE_KEY`.

### New / Improvements

- `eccUSDCBridge`: owner `setOutstandingByChain(chainId, amount)` and the `WithdrawalRefused` event;
  still 1.13.0, code hash `66d15d49…`.
- `relayer`: Ethereum RPC failover through `RPC_FAILOVER_URLS`; `shellnet.common` builds the list
  from `INFURA_API_KEY` and `ALCHEMY_API_KEY` in `.env`. `BRIDGE_RPC_REQUEST_TIMEOUT_SECS` is now
  per endpoint, default 20 s (was 60 s).
- `relayer`: reads the nonce from the chain before every transaction and replaces a stuck one; give
  each relayer its own key and do not send from it by hand.
- `relayer daemon-live` exits with status 78 when the Acki Nacki chain is behind the bridge; the
  shellnet-l2 container then stays stopped.
- shellnet-l2 `preflight.sh` warns about a pending transaction instead of refusing to start, and
  refuses RPC entries that are not http(s).
- `bk_set.shellnet.json` holds the genesis committee of shellnet as restarted on 2026-10-14.

### Fixes

- A `withdrawByProof` that reverts on chain is retried instead of being recorded as paid;
  `ackinacki-bridge withdraw` exits with code 13.
- The relayer no longer stalls on a lost, stuck or replaced transaction; `daemon-withdraw` and
  `daemon-bridge` wait at most 180 s for a `withdrawByProof` receipt.

## [0.5.0] – 2026-10-23

### Breaking Changes

- Transfers are capped at 50 USDC and each L1 bridge's principal at 10 000 USDC: EVM errors
  `TransferTooLarge` and `TvlCapReached`, AN errors 234 and 235, `getDepositLimits(chainId)`.
- Deploy the limits as a fresh AN and L1 pair (AN 1.13.0 cannot upgrade from 1.12.0) and pause
  the old L1 bridge first. `BRIDGE_ZS_L1_BRIDGE` has no default and must name the new L1 bridge.
- AN external messages: `expire` must be later than block time and under five minutes ahead
  (errors 401 and 402; a duplicate returns 400).
- The rotate verification key is rotated: old rotate proofs stop verifying. Light client `1.6.0`
  (`c4b63228…`); the new `eth-lc-relayer` refuses old rotate bundles.
- `getCommitteeState` gains `prevCommittee`, which changes its function id: use the new light
  client ABI everywhere, including `AN_LC_ABI_PATH`.
- The deposit daemon's `AN_BRIDGE_ABI_PATH` must include `isAcceptedBlockHash`;
  `deposit_relayer_outstanding_deposits` now counts anchor waits, so adjust alerts.
- The Python withdrawal E2E tools default to Sepolia (`11155111`); set `DST_CHAIN_ID` elsewhere.

### New / Improvements

- Light client `1.6.1`: `setGloasForkSlot` stays owner-callable after `disableOwnerRotation`;
  `eth-lc-relayer gloas-slot-user-cell --slot <n>` prints the `updateCode` user cell for it.
- Deposit relayer: anchor-wait metrics and warnings (`--anchor-wait-warn-after-secs`), and retries
  alternate with new deposits.

- **Local acki-nacki network e2e in CI.** `.woodpecker/local-net-e2e.yaml` runs
  for a pull request labelled `local-network` (or by hand): it bakes the PR's
  `contracts/an/*` into a fresh acki-nacki zerostate, brings a whole network up on
  one host (acki-nacki `tests/dexdo/up.sh` + `ansible/dexdo-e2e-*.yml`; the
  network follows acki-nacki's `dev` branch: each run resolves that branch's
  latest build and uses one build for the checkout, the zerostate helpers and
  the nodes, which run by digest) and runs
  `crates/bridge-prover-libraries/python/test_deploy_and_withdraw_only.py` there,
  then tears the network down. Paths, pins and the Woodpecker secrets it
  needs (ssh key, host, user, the private inventory repository, a GitHub
  token that reads acki-nacki and that repository) are listed in
  `tests/e2e/local-net/README.md`; the host scripts (`gen-zerostate.sh`,
  `host-lease.sh`, `run-test-on-host.sh`, `checkout-acki-on-host.sh`) live next
  to it and work by hand with the same variables. `up.sh.patch` there makes
  acki-nacki's `tests/dexdo/up.sh` start a node again when its first run dies
  at once, and hand over only once node0 serves accounts; it is applied on the
  host until acki-nacki carries the change.

- `eth-lc-relayer gloas-slot-user-cell --slot <n>` prints the `updateCode`
  user cell that carries a Gloas fork slot (one cell, the slot as 64 bits)
  as the base64 BOC `tvm-cli callx` takes. It only encodes and sends
  nothing; needs a build with `--features live-submit`. Use it when an
  upgrade should set the pin in the same `updateCode` as the new code.
- **Deposit anchor-wait diagnostics.** The relayer exports
  `deposit_relayer_waiting_for_anchor`,
  `deposit_relayer_oldest_anchor_wait_timestamp_seconds`, the
  `deposit_relayer_ticks_total{outcome="waiting_for_anchor"}` outcome, and
  `stage="is_block_accepted"` label in
  `deposit_relayer_stage_duration_seconds`.
  Outstanding entries in `state.json` gain optional
  `anchor_wait_started_unix` and `anchor_wait_last_warned_unix` timestamps;
  older state files remain readable. Missing anchors warn immediately by
  default; `--anchor-wait-warn-after-secs` (`ANCHOR_WAIT_WARN_AFTER_SECS`,
  default `0`) can delay the warning when coverage is monitored separately.
  Warnings repeat at most every 15 minutes per deposit across restarts.
  The logs identify the deposit, chain and block, distinguish the initial
  wait from a delayed warning, and remain visible if saving state fails.
  Before manual admission, compare the logged block number and hash using
  `eth_getBlockByNumber` on an independent RPC for that chain; an expected
  delivery delay alone is not a reason to admit a hash manually.

- `deposit-relayer daemon --outstanding-backoff-secs` /
  `OUTSTANDING_BACKOFF_SECS` (default 2): base delay before a failed deposit
  is retried, doubled on each later failure of that id up to 64×. Gauge
  `deposit_relayer_outstanding_deposits`. `state.json` gains
  `outstanding_deposits` (per-id attempts, `retry_after_unix`, and the
  Deposit tx / block / log index when known) and `last_finalized_deposit_id`
  (seeds `deposit_relayer_last_finalized_deposit_id` across restarts).

- `AckiNackiBridge.writeOffUnbackedPrincipal()` (owner): after an AAVE loss,
  cuts `suppliedPrincipal` down to `aUsdcBalance()` and emits
  `UnbackedPrincipalWrittenOff(amount)`; moves no tokens. Reverts
  `NothingToWriteOff` when the book is already covered. Use it once the loss
  is accepted, so `accruedYield()` reflects interest again (ETH-28).
  Available only on a bridge deployed from this release.

- `harvestYield(amount)` pays at most the surplus of liquid USDC + aUSDC
  over `treasuryBalance`, so `harvestYield(accruedYield())` is safe after
  AAVE rounding and after a write-off. It reverts
  `HarvestWouldBreakSolvency(amount, backing, treasuryBalance)` only when
  that surplus is zero. After a loss, interest goes to users first.

- **`deposit-relayer daemon` no longer proves deposits that are already
  finalized on Acki Nacki.** Before proving, it computes the address of the
  deposit's `DepositVoucher` and checks whether that account is active. The
  address comes from the deposit id, source contract and source chain plus
  the voucher code stored in the bridge. If the voucher is active, the daemon
  advances without proving, which saves a full proof (minutes) when an
  operator replays a deposit range or another relayer got there first.
  Before this the check always answered "not finalized".
  - The voucher code is read once per process from the bridge's account
    data, using the ABI in the AN config's `bridge_abi_path`. That ABI must
    list the bridge's storage `fields`, including `_depositVoucherCode`; the
    one compiled under `contracts/an/0.80.0_compiled/` does.
  - If the check cannot run (unreachable endpoint, ABI without the field),
    the daemon logs `voucher pre-check failed; proving the deposit anyway`
    and behaves as before.
  - The check now runs after the deposit event is fetched, not before, since
    it needs the event's source contract and chain (bridge-audit#26).

- AAVE pulls are exact and bounded by the aToken balance (ETH-28):
  - `withdrawByProof` tops up the missing part of a payout from all of
    `aUsdcBalance()`, interest included, instead of stopping at
    `suppliedPrincipal`. When liquid USDC + aUSDC cannot cover the payout it
    reverts `InsufficientTreasury`; a bridge without an AAVE position used to
    fail later, inside the USDC transfer.
  - `withdrawFromAave(amount)` accepts at most
    `min(suppliedPrincipal, aUsdcBalance)`; `type(uint256).max` pulls exactly
    that. A larger explicit amount reverts `InvalidAmount` rather than being
    trimmed to a partial pull, so `WithdrawnFromAave` always reports a pull
    that was paid in full.
  - `supplyToAave` reverts `AaveSupplyFailed(requested, 0)` when AAVE mints
    no aUSDC (was `AaveWithdrawFailed`).
  - `harvestYield` sends exactly `amount` to `yieldRecipient`; anything a
    pool pays above it stays on the bridge.

- `deposit-relayer daemon` accepts `AN_DAPP_ID=0` / `--dapp-id 0` without
  `--dry-run`; it used to refuse to start. Zero is the right value:
  `eccUSDCBridge` pins every deposit's dappId to 0 and ignores the proof's
  dappId inputs. `scripts/ursus/deposit-relayer.env.example` now ships
  `AN_DAPP_ID=0`. The value has no effect on-chain, but it is part of the
  `state.json` deployment binding (`chain_id`, EVM bridge, `AN_DAPP_ID`).
  Changing it on an existing file fails start-up with a deployment
  mismatch; `--force-state` then discards the cursor, parked ids,
  outstanding ids, `last_finalized_deposit_id` and unprovable ids even
  though no bridge changed (QC-OFF-09).

- `deposit-relayer daemon` no longer re-scans Ethereum logs while it retries a
  deposit that AN keeps refusing. Once a deposit is found, retries reuse it
  with no `eth_getLogs` or `depositCounter()` call, and `scan_done_through_block`
  in `state.json` moves to the block before the deposit right away instead of
  waiting for a finalize, so a restarted daemon finds it again in a single
  10-block chunk. `deposit_relayer_eth_scan_from_block` reflects that. Nothing
  to configure (QC-OFF-10).

- `deposit-relayer` reads `--state` from `DEPOSIT_RELAYER_STATE`.
  `scripts/ursus/deposit-relayer.env.example` has always set that variable,
  but nothing read it, so a daemon started by the unit kept `state.json` in
  its working directory (`/home/ubuntu/bridge-e2e/deposit-relayer-state.json`
  on the Ursus host). **Before upgrading**, if your env file sets
  `DEPOSIT_RELAYER_STATE`, move the existing file there. Otherwise the daemon
  starts over at `--start-deposit-id` and forgets its parked ids
  (QC-OFF-08).

- A `finalizeDeposit` the daemon reports as pending no longer counts toward
  `--skip-after-attempts`. This covers a confirmation that outlasted the
  60-second timeout, and a paused lane (`ERR_PAUSED`, 231). Every pending tick
  used to raise `attempts_since_progress`, so after a long pause the first real
  failure parked a healthy deposit. Pending ticks are now logged at `info`
  (QC-OFF-11).

- `deposit-relayer daemon --force-state` now starts `state.json` over when the
  file was stamped for another deployment (chain id, EVM bridge address or
  `AN_DAPP_ID`). It used to re-stamp the binding and keep the old
  `last_processed_deposit_id`, `scan_done_through_block` and
  `parked_deposit_ids` and `unprovable_deposit_ids`. After a bridge redeploy,
  that silently skipped the new bridge's deposits up to the old cursor. The
  daemon now logs every discarded field (record parked and unprovable ids
  before you run it) and begins at `--start-deposit-id`. If the AN bridge did
  not change, the replay is cheap: deposits that are already finalized are
  recognised by their voucher and are not proven again (QC-OFF-08).

- **`deposit-relayer daemon` judges `finalizeDeposit` by the voucher deploy
  and `confirmDeposit`, not by the bridge transaction's exit code.** The
  bridge exits 0 as soon as the proof verifies; the mint happens later. A
  failed voucher or confirm is Rejected; a duplicate (voucher exit 51) is
  AlreadyFinalized; hops not yet visible — including a GraphQL
  `transaction: null` that parses as no children — are Pending and are
  polled until `--confirm-timeout`. The AN GraphQL endpoint must serve
  `blockchain { message(hash) }`, which shellnet does (QC-OFF-06 /
  bridge-audit#27).

- Gloas (ePBS) support in the beacon light client. `eth-lc-relayer` reads
  `GLOAS_FORK_EPOCH` from the beacon node's `/eth/v1/config/spec` and hands
  the fork slot to the step and rotate provers as `BEACON_GLOAS_FORK_SLOT`;
  run by hand, the provers default to the network's own value (Sepolia
  `11296768`, mainnet not scheduled) and take the variable as an override. It
  must equal the contract's slot. From Gloas the beacon block carries a
  payload bid instead of the payload, so the hash the light client stores for
  a finalized block is the bid's `parent_block_hash`, the execution block that
  block built on, read from `finalized_header.execution_block_hash`; before
  Gloas it is still the payload's own `block_hash`.
- `EthBeaconLightClient.setGloasForkSlot(uint64)` (owner) and
  `getGloasForkSlot() → (uint64 gloasForkSlot, bool isSet)`; errors 255 (proof made for
  a different Gloas fork slot) and 256 (fork slot not set). `eth-lc-relayer
  set-gloas-fork-slot --slot …` is the operator call; a fresh deploy rejects
  every submission with 256 until it runs.
- **`daemon-live` checks the bridge's `bundleStride` at startup.** It reads
  `bundleStride()` and refuses to start when it differs from the stride of
  its anchor level: `bridge … has bundleStride=…, but this daemon runs at
  L… with stride … (BRIDGE_ANCHOR_LEVEL / --anchor-level)`. A bridge
  deployed with a different `BUNDLE_STRIDE` reverts rotations the daemon
  expects to land, and only a redeploy clears that. A bridge deployed
  before the field existed is refused too (`bridge …: the bridge cannot
  report bundleStride() (…)`): it still applies the old rotation gate
  (`VerifyBlockLagBehindRotation`), which the daemon no longer follows, so
  its rotations would revert until the daemon aborted.
- **`crates/bridge-prover-libraries/scripts/deploy_bridge_bundle.sh`
  takes `BRIDGE_SEED_SEQNO`.** When set, the bridge is seeded at that key
  block (`compute_bridge_anchors --seed-seqno`; it must be a multiple of
  the level's stride and at or below chain head) instead of the newest
  boundary at deploy time (`--at-head`). Use it with a BK-set file built
  for the same seed.
- `ackinacki-bridge withdraw` checks in stage 1, dry runs included, that
  neither bridge is paused: `AckiNackiBridge.paused()` and the Acki Nacki
  bridge's `isPaused()`. Either one refuses with exit 2 before the burn.
  Before, a paused Acki Nacki bridge bounced the burn and the run waited out
  the capture (exit 11); a paused EVM bridge let the burn through and the run
  failed in stage 4b or 6. A resume over a recorded burn checks only the EVM
  side and refuses with exit 10, naming `--allow-retry`.
- **`ackinacki-bridge deposit`: USDC from an EVM wallet to an Acki Nacki
  account.** The wallet signs `approve` and `deposit` from a QR code —
  WalletConnect v2 (`--qr-mode walletconnect`, the default) or EIP-681
  (`--qr-mode eip681`, or `both`) — and keeps its keys: the CLI takes no EVM
  private key and no Acki Nacki key. It then waits for the deposit block's
  anchor on Acki Nacki, proves the deposit on the same machine, sends
  `finalizeDeposit` and confirms the credit by the deposit's identity
  `(chainId, EVM bridge, depositId)`, not by the recipient's balance.
### Fixes

- The deposit relayer waits for the deposit block's AN anchor instead of failing with exit 224.

## [0.4.0] – 2026-10-20

### Breaking Changes

- Deposits drop the workchain parameter: `deposit(uint256,bytes32)`, a new `Deposit` event layout
  and a regenerated deposit verification key in `eccUSDCBridge` 1.12.0 (`a1fd7d19…`), so old deposit
  proofs stop verifying. Deploy a fresh EVM/AN pair and upgrade the CLI, frontend, deposit relayer
  and prover together.
- After `updateCode` to `eccUSDCBridge` 1.12.0, re-run `setPaused`, `setTrustedL1Bridge` and
  `setLightClientCode` / `deployLightClient`; deposits fail with 222/224 until then.
- Relayers run prebuilt provers instead of `cargo run`: `eth-lc-relayer` takes `--step-prover-bin`
  and `--rotate-prover-bin`, `deposit-relayer` takes `--fetch-deposit-data-bin`,
  `--export-vk-blob-bin` and `--export-blake2b-proof-bin`, and `relayer` takes
  `--aggregate-proof-bin` (replacing `--aggregator-dir`) and `prove-withdraw --prover-bin`. Build
  them and set the paths in the env and unit files.
- The CLI profile and relayer template no longer pin an EVM deployment: set `BRIDGE_ADDRESS`,
  `BRIDGE_DEPLOY_BLOCK` and `FROM_BLOCK`, and build the frontend with `BRIDGE_CONTRACT_ADDRESS`.

### New / Improvements

- `deposit-relayer daemon` retries a failed deposit with backoff (`--outstanding-backoff-secs`)
  instead of stalling later ones; alert on `deposit_relayer_outstanding_deposits`.
- `eccUSDCBridge` 1.12.0 adds owner `mintAndSendBridged` to recover a deposit whose
  `confirmDeposit` aborted (CLI exit 37).

### Fixes

- The web deposit form uses the entered Acki Nacki recipient, rejects an invalid one before sending,
  and explains wallet errors.
- The withdraw relayer no longer builds proofs rejected with `AttestationProofRejected()` when an
  attestation repeats a signer.
- `deposit-relayer` and `relayer prove-withdraw` kill a prover that runs past its timeout.

## [0.3.0] – 2026-10-19

### Breaking Changes

- Redeploy `AckiNackiBridge` with all four SHPLONK verifier adapters: each adapter now pins its
  inner-circuit key (`vkDigest()`), and the layer-hashes verification key is rotated.
- The withdrawal (Circuit 4) verification key is rotated: 11 public inputs with `anchorLayer`, and
  `withdrawByProof` moves to selector `0xa9753d18`. Redeploy `BridgeWithdrawalAggregatorVerifier`.
- `VerifyBlockConfig` gains `bundleStride` and `genesisLastBkSetUpdateSeqNo`; custom deploy scripts
  must set both (`compute_bridge_anchors` prints them).
- `applyBkSetUpdate` takes `attestationLastSeen` after `blockSeqNo` (selector `0xdcb4c795`).
- Ownership transfer is two-step (`transferOwnership`, then `acceptOwnership`), and
  `DeployRealBridge` requires `WIRE_VERIFY_BLOCK=true`.
- `relayer daemon`, `daemon-bridge` and `smoke-fixture` read the stride from `bundleStride()`; against
  an older bridge, set `BRIDGE_ANCHOR_LEVEL`.
- The prover's `BootstrapSeed` is schema v3: move the old `state/` aside and cold-restart the prover
  daemon.
- Upgrade `ackinacki-bridge`, `aggregate-proof` and the relayer image together. A verifiers
  directory needs `<name>.sol` beside each `<name>.bin`; `--allow-bin-drift` is now
  `--allow-source-drift`.
- `solc` is no longer needed by the CLI or the relayer image: remove `SOLC_BIN_DIR` from the
  shellnet-l2 `.env`. The kit's preflight requires `BRIDGE_DEPLOY_BLOCK`.
- The deposit-prover verification key is rotated: old deposit proofs stop verifying. Deploy the new
  `eccUSDCBridge`, rebuild the `deposit-prover` examples and drop `--max-data-byte-len 256`. Only
  type 1 and 2 deposit transactions are provable.
- `deposit-relayer` reads `DEPOSIT_RELAYER_STATE` and `SKIP_AFTER_ATTEMPTS`: move `state.json` to that
  path before upgrading.
- Deploy `eccUSDCBridge` 1.10.0 (`4b2a9600…`) and `EthBeaconLightClient` 1.5.0 (`3e6e5102…`) on a
  node with the `KECCAK256` instruction. Redeploy the light client with `deployLightClient`; after a
  bridge upgrade, run `setLightClientCode` and `deployLightClient` again.
- The light client's step and rotate verification keys are rotated for Gloas: regenerate proofs and
  set the fork slot with `setGloasForkSlot` (`11296768` on Sepolia) after every `deployLightClient`.
- Owner anchors are disabled per chain with `disableOwnerAnchorsOn(chainId)`; upgrade the AN bridge
  to 1.9.0 or later before `eth-lc-relayer`.
- `submitAncestry` takes the headers between two proven anchors; `eth-lc-relayer submit-ancestry`
  requires `--older-anchor-hash`.
- `eccUSDCBridge.initiateWithdrawal` refuses a burn above the bridged minted total (exit 233).
- Shellnet addresses changed: in an existing CLI profile, update `BRIDGE_ADDRESS` and `RPC_URL` and
  add `BRIDGE_DEPLOY_BLOCK`.
- Removed `make generate-proof`, `make test-integration`, `make generate-verifier` and
  `scripts/regenerate_verifier.sh`; regenerate verifiers with `export-inner-aggregator`.

### New / Improvements

- `ackinacki-bridge deposit` moves USDC from an EVM wallet to an Acki Nacki account
  (`--to <dapp_id>::<account_id>`); the wallet signs from a QR code, and `--resume` continues a run.
- The release ships the deposit prover and `kzg_params_18.srs`; `scripts/install.sh` installs and
  checks both.
- Both bridges can be paused separately: `AckiNackiBridge.pause()` / `unpause()` and
  `eccUSDCBridge.setPaused(bool)`.
- `AckiNackiBridge` gains `anchorRemainingAppends` and `layerWindowWriteCursor` to watch anchor
  eviction.
- `relayer daemon-live` and `ackinacki-bridge withdraw` rebuild the window heights from logs: set
  `BRIDGE_DEPLOY_BLOCK`, and `BRIDGE_GET_LOGS_CHUNK_BLOCKS` / `BRIDGE_GET_LOGS_PAUSE_MS` for a
  rate-limited RPC.
- `deploy_bridge_bundle.sh` takes `BRIDGE_SEED_SEQNO` and writes `BRIDGE_DEPLOY_BLOCK`.
- The withdraw scan parks a proof whose revert is permanent, and `ackinacki-bridge withdraw` checks
  the withdrawal adapter's `vkDigest()` in preflight.
- `deposit-relayer daemon` exports Prometheus metrics (`--metrics-addr`) and skips deposits that are
  already finalized or unprovable.
- `eth-lc-relayer` reads the Gloas fork slot from the beacon node; on-chain ancestry is opt-in with
  `--submit-ancestry`, and the owner flip runs only with `--flip-owner`.
- The Acki Nacki contracts and the bridge zerostate live in `contracts/an/`, and the halo2 circuits
  are vendored under `crates/bridge-circuits/`.

### Fixes

- Light-client anchors now finalize deposits (`finalizeDeposit` used to fail with 224); re-push an
  older block a deposit needs with `rePushAnchor`.
- A zero owner key can no longer be installed in `eccUSDCBridge` or `EthBeaconLightClient`; install
  the rebuilt code with `updateCode`.
- The light client no longer aborts a valid ancestry span, and `submitRotate` refuses a hand-off that
  keeps the committee.
- `relayer daemon-live` no longer stops on RPC errors or a missing receipt.
- The window-heights read no longer fails on a bridge with history.
- `aggregate-proof` is killed at its timeout, and a damaged key cache is regenerated.
- `ackinacki-bridge withdraw` refuses a captured event that does not match the run (exit 10) and
  serialises runs that share a `--snark-dir`.
- `deposit-relayer` no longer loses deposits it has seen.
- An AAVE loss no longer locks the treasury: the owner writes it off with
  `writeOffUnbackedPrincipal()`.
- The deposit web form requires a 64-hex Acki Nacki recipient.

## [0.2.1] – 2026-09-15

### Breaking Changes

- The step verification key is rotated (`bd108c08…` → `2d66c205…`): old step proofs stop verifying.
- `EthBeaconLightClient` keeps proven execution hashes for one year, and the proven-set encoding
  changed: redeploy shadow deployments or re-prove them from the checkpoint.
- `EthBeaconLightClient_rotate_decider.patch` is removed; do not apply it to `acki-nacki`.

### New / Improvements

- New `eth-lc-relayer` runs the Ethereum beacon light client on Acki Nacki: `beacon-watch`,
  `prove-one`, `submit-one`, `submit-rotate`, `ancestry-one`, `submit-ancestry`, `set-committee`,
  `flip-owner`, `daemon`.
- `EthBeaconLightClient.submitAncestry` links up to 31 parent execution headers to a proven
  checkpoint; the daemon sends it on chain only with `--submit-ancestry`.
- Sepolia proves without code changes: the relayer passes the beacon signing domain to
  `export_step_vk_blob`.

### Fixes

- `EthKeccak` computes keccak256 in the TVM; it used to throw on every input.
- `submitAncestry` and `rePushAnchor` no longer fail with exit 252.

## [0.2.0] – 2026-09-11

### Breaking Changes

- **Sub-workspace directory renamed `crates/an-bridge-prover/` → `crates/bridge-prover-libraries/`.**
  Only the parent directory moved: every Cargo package name inside the
  sub-workspace is unchanged, so `cargo -p bridge-prover-lib` and friends
  keep working. The workspace exclude, every path-dep, and every runbook,
  script, env file and CI reference have been repointed. Migrations:
    - `cd crates/an-bridge-prover` → `cd crates/bridge-prover-libraries`
      everywhere (docs, scripts, systemd unit files, personal shell
      history).
    - `relayer prove-withdraw --an-bridge-prover-dir …` →
      `--bridge-prover-libraries-dir …`; env var
      `AN_BRIDGE_PROVER_DIR` → `BRIDGE_PROVER_LIBRARIES_DIR`.
    - `BRIDGE_PARAMS_DIR=../an-bridge-prover/params` (in the standalone
      CLI `bridge_config`) → `../bridge-prover-libraries/params`.
    - Compose / systemd bind-mounts pointing at
      `crates/an-bridge-prover/…` need the same path swap.
    - Any personal `.env.local` or shell profile setting
      `AN_BRIDGE_PROVER_DIR=…` needs renaming to
      `BRIDGE_PROVER_LIBRARIES_DIR=…`.

- **CLI crate + binary renamed `bridge-withdraw-e2e-cli` → `ackinacki-bridge`.**
  Package name, `cargo -p …` selector, `[[bin]]` name, crate directory and
  the sub-workspace symlink move together. Everything sits under the
  `withdraw` subcommand, ahead of sibling subcommands like `deposit`.
  Migrations:
    - Build: `cargo build -p ackinacki-bridge` (was `-p bridge-withdraw-e2e-cli`),
      run from `crates/bridge-prover-libraries/`.
    - Invoke: `./target/release/ackinacki-bridge withdraw --from … --to …`
      (was `./target/release/bridge-withdraw-e2e-cli withdraw …`).
    - Log filter: `RUST_LOG=ackinacki_bridge=info` (was `bridge_withdraw_e2e_cli=info`).
    - Config: `config/bridge_config` moved with the crate to
      `crates/ackinacki-bridge/config/bridge_config`; contents unchanged.
    - Smoke scripts (`scripts/local_smoke.sh`, `live_smoke.sh`,
      `deploy_msig_and_mint.{sh,py}`) moved with the crate; behaviour unchanged.

- **`contracts/ethereum/.env.shellnet` and `.env.shellnet.l2` deleted.**
  The shared shellnet burner now lives once, in
  `crates/bridge-prover-libraries/shellnet.common` under
  `RELAYER_PRIVATE_KEY`, covering both the deployer and the relayer role.
  Replace `set -a && source contracts/ethereum/.env.shellnet && forge
  script …` with `PRIVATE_KEY=$RELAYER_PRIVATE_KEY LEVEL={1,2}
  ./scripts/deploy_bridge_bundle.sh`, run from
  `crates/bridge-prover-libraries/`: the wrapper re-derives genesis anchors
  from live chain head and writes `L{1,2}_config/env` atomically.

- **Per-mode config directory layout in `crates/bridge-prover-libraries/`.**
  The parallel `state/` + `state_l2/` + `proofs/` + `proofs_l2/` +
  `.env.shellnet` + `.env.shellnet.l2` layout is retired. Runtime data
  now lives under `L1_config/{env,state,proofs,work_dir}` and
  `L2_config/{env,state,proofs,work_dir}`. Shared env lines are
  extracted to a single `shellnet.common` sourced by each per-mode
  `env` file. Operators must migrate any existing on-disk state before
  restarting the daemon (`mv state L1_config/state && mv proofs
  L1_config/proofs`); the file-first startup guard reads only the new
  paths.
- **The first withdrawal after this upgrade regenerates the Circuit-4
  proving keys.** Cached keys now carry an `event_manifest.json` naming the
  circuit revision they were built for, the manifest format version, and a
  SHA-256 of each key file. Caches written before this release have none, so
  they count as cold and are rebuilt. There is no in-place migration:
  nothing in the old files records which circuit produced them, which is the
  gap being closed.

  **Before the first run on each host, `params/` must be writable with
  ~4.3 GB free.** A host that is read-only or short on space now refuses in
  stage 1 instead of failing after the burn — which also means an upgrade
  can turn a previously-working host into one that refuses until it is given
  room. The keygen itself still runs in stage 5, after the burn, as before.
  README, "Reaching `params/` from your own shell", carries the space check,
  the procedure for regenerating up front instead, and `probe_event_keys`
  with its `--repair` for a corrupt cache.

  **Restart `bridge-verifier-daemon` only after the keys are regenerated.**
  It reads the verifying key and never generates one; against a cache with
  no manifest it exits with "event VK not found … run the event prover
  (Circuit 4) first". Order the upgrade regenerate → restart. The CLI
  regenerates on its own, and the bundle relayer does not use Circuit 4.

  **Do not point two builds at one `--params-dir`.** Nothing locks the
  directory, a build that does not understand a manifest treats the cache as
  cold, and two keygens interleaving can leave a cache that passes every
  check while holding the other build's keys. Give a new build its own
  directory until every consumer is upgraded.

  Key files are now written atomically — temp file, fsync, rename — so an
  interrupted or out-of-space keygen leaves nothing half-written. Modes are
  unchanged, but **ownership is not preserved and cannot be**: a rename
  publishes a new inode owned by whoever wrote it. A `params/` seeded by a
  provisioning script or by root moves to the account that runs keygen on
  the first regeneration. `chown` it back if something relied on ownership
  rather than on the mode.
- **`--from-keys` must now be mode `0400`, not `0600`.** The CLI reads the
  multisig owner's key file and never writes it, so read-only-to-owner is
  the tightest mode that works, and it is now an exact requirement rather
  than a "no group or world bits" range. **Every existing key file needs
  one command**, because the previous documentation told operators to set
  `0600`:

  ```bash
  chmod 400 /path/to/owner.keys.json
  ```

  The refusal names the mode it found and the exact remedy, so a run that
  hits this is one copy-paste from working. `scripts/deploy_msig_and_mint.sh`
  now emits `0400` directly. Unchanged: idempotency state files under
  `--state-dir` stay `0600` — those the CLI does write.

### Added

- **New binary `ackinacki-bridge`** — end-user CLI for withdrawing USDC from
  an Acki Nacki multisig to an EVM recipient. Counterpart to `daemon-live`:
  the daemon owns bundle proving, this CLI owns per-withdrawal composition.
  It runs the six-stage pipeline (preflight → idempotency reserve → burn →
  capture, with resurrect and coverage-wait as stage 4b → Circuit-4 SHPLONK
  proof → `withdrawByProof`) and reads **no local `prover_state.json`**: its
  only view of prover state is the on-chain contract, so it works against any
  deploy the operator has RPC and `--bridge-address` for.

- **`relayer daemon-live` GraphQL failover + retry.** The daemon now takes a
  primary Acki Nacki GraphQL endpoint (`--gql-endpoint` /
  `BRIDGE_GQL_ENDPOINT`, unchanged) plus an optional ordered failover list
  `--gql-failover-endpoints` / `BRIDGE_GQL_FAILOVER_ENDPOINTS` (comma-separated,
  e.g. `http://bm1:8080/graphql,http://bm2:8080/graphql`). Every GraphQL
  request starts at the primary, retries it 3 times 1 s apart, then moves to
  the next endpoint, and cycles through the whole list until one attempt
  succeeds — there is no stickiness and no give-up: a request that never
  succeeds blocks the daemon tick, which is what the new metrics and the
  error-rate alert are for. Any failure counts: transport error, timeout,
  non-2xx status, undecodable body, a GraphQL `errors` array, and a `null`
  block for the block/attestation/bk-set-update queries the daemon depends on.
  Tuning (all optional): `BRIDGE_GQL_RETRIES_PER_ENDPOINT` (3),
  `BRIDGE_GQL_RETRY_DELAY_MS` (1000), `BRIDGE_GQL_REQUEST_TIMEOUT_SECS` (30),
  `BRIDGE_GQL_CONNECT_TIMEOUT_SECS` (10, new — a black-holed endpoint no longer
  costs the full request timeout per attempt), `BRIDGE_GQL_MAX_ROUNDS` (unset =
  loop forever). Other `bridge-gql-fetcher` users (`bridge-prover-daemon`,
  `bridge-verifier-daemon`, `compute_bridge_anchors`, `ackinacki-bridge`,
  `relayer withdraw-e2e`) keep the previous single-attempt behaviour.
- **`relayer daemon-live --metrics-addr` / `RELAYER_METRICS_ADDR`** (e.g.
  `0.0.0.0:9464`) starts a Prometheus text exporter at `GET /metrics`. Unset =
  no listener. First metrics, all labelled by GraphQL `endpoint` and `op`:
  `relayer_gql_requests_total` (attempts), `relayer_gql_errors_total{kind}`
  (`transport|timeout|http_status|decode|graphql_error|null_data`),
  `relayer_gql_failovers_total{from,to}`, `relayer_gql_full_rounds_total` (a
  request went through every endpoint without success) and the histogram
  `relayer_gql_request_duration_seconds{outcome}`. Alert example:
  `sum(rate(relayer_gql_errors_total[1m])) * 60 > 10`.
- Compose kit (`crates/bridge-relayer-daemon/deploy/shellnet-l2/`): the
  `relayer` service now sets `RELAYER_METRICS_ADDR=0.0.0.0:9464` and publishes
  it on `${RELAYER_METRICS_LISTEN:-127.0.0.1:9464}` (set the scrape-network
  address in `.env`); `runtime.env.example` gained
  `BRIDGE_GQL_FAILOVER_ENDPOINTS`; `preflight.sh` (run by the container
  entrypoint on every start) now fails only when neither the primary nor any
  failover endpoint answers, so one dead Block Manager no longer keeps the
  container in a restart loop; `status.sh` queries the endpoints in the same
  order and prints the `relayer_gql_*` counters.

  ```
  ackinacki-bridge withdraw \
    --from <dapp_id>::<account_id> --from-keys /path/to/owner.keys.json \
    --to 0xRecipient --to-chain 11155111 --amount 1.000000
  ```

  Global flags: `--json` (one-line JSON on stdout, human logs on stderr),
  `--yes`, `--non-interactive`, `--dry-run`, `--allow-retry`.

  Every flag has a matching environment variable: `BRIDGE_GQL_ENDPOINT`,
  `USDC_BRIDGE_ACCOUNT_ID`, `RPC_URL`, `BRIDGE_ADDRESS`,
  `BURNER_PRIVATE_KEY` (the `withdrawByProof` signer, distinct from the AN
  multisig owner key), `BRIDGE_AGGREGATOR_DIR`, `BRIDGE_VERIFIERS_DIR`,
  `BRIDGE_PARAMS_DIR`, `BRIDGE_PK_CACHE_DIR`, and the new
  `BRIDGE_WITHDRAW_STATE_DIR` (per-withdrawal idempotency state, defaulting
  to `$CONFIG_DIR/withdraw-state/`).

  Exit codes distinguish "nothing broadcast" from "broadcast, outcome
  unknown" so a wrapper does not blind on a single non-zero: `0` success or
  dry-run OK, `2` preflight refused, `3` duplicate in-flight refused, `10`
  do not treat this identity as untouched, `11` capture timeout, `12` proof
  failed, `13` `withdrawByProof` reverted.

  Idempotency is a SHA-256 dedup key over `(from, to, to_chain, amount)`.
  State files hold only chain-observable identifiers — AN tx hash,
  `WithdrawalInitiated` msg id, block seq no, ETH tx hash — never key
  material, and `--from-keys` and `--eth-private-key` contents are never
  logged, printed or persisted. The burn payload defaults to `bounce = true`
  so USDC returns to the source multisig on any bridge revert; the
  historical Python driver used `bounce = false`.

- **`scripts/install.sh` installs from published releases, and
  `QUICKSTART.md` is one withdrawal in seven steps.** A withdrawal needs four
  artifacts that a checkout alone does not give you — the CLI, the
  `aggregate-proof` subprocess it shells out to, `solc 0.8.19`, and the
  Hermez `kzg_bn254_21.srs` ceremony — plus the verifier bytecode the proof
  is self-checked against. A host missing any of them fails at stage 5, after
  the burn.

  The script downloads them and compiles nothing, so neither Rust nor a
  checkout is required. `--check` reports without downloading, `--prefix`
  chooses where it lands (default `~/.local/share/ackinacki-bridge`), and
  `--yes` skips the questions. Release assets are verified against the
  release's `SHA256SUMS` — an asset the list does not name is refused rather
  than installed on the strength of a successful download — and `solc`
  against the version it reports, because another version emits different
  bytecode and fails the stage-5 self-check.

  It also writes the profile, taking the published one and rewriting only its
  seven path keys to absolute paths inside the prefix; endpoints, the bridge
  address and the pinned identity stay as released. The installed tree puts
  the aggregator at `<prefix>/aggregator/target/release/aggregate-proof`
  because that is the shape `--aggregator-dir` resolves, and the closing
  message names the `PATH` export explicitly: the aggregator looks up `solc`
  by bare name, so a pinned copy that is not on `PATH` is not used.

  **This needs the release to publish three assets**:
  `ackinacki-bridge-linux-x86_64.tar.gz` (the two binaries, `verifiers/*.bin`
  and the profile), `kzg_bn254_21.srs`, and `SHA256SUMS`.
  `BRIDGE_RELEASE_BASE` points the script at a mirror or an internal build.

- **Helper scripts under `crates/ackinacki-bridge/scripts/`.**
  `deploy_msig_and_mint.{sh,py}` deploys a fresh single-custodian
  `UpdateCustodianMultisigWallet` and seeds it with 1 USDC on ECC[3] via
  `USDCBridge.mintAndSend`, stopping there — it fires no
  `initiateWithdrawal` and runs no Rust binary. It emits eval-able
  `export WITHDRAW_FROM=…` and `export WITHDRAW_FROM_KEYS=…` on stdout with
  everything else on stderr, so `eval "$(scripts/deploy_msig_and_mint.sh)"`
  leads straight into `local_smoke.sh` (dry-run wrapper) or `live_smoke.sh`
  (real submit). `check_fixture_prereqs.sh` refuses before any of that if
  `tvm-cli` is absent or cannot execute on this platform — the usual cause
  being a binary built for another architecture, which otherwise surfaces
  part-way through a deploy. `scripts/check_bridge_abi_in_sync.sh` guards
  that the two runtime `USDCBridge.abi.json` copies stay byte-identical.

- **Production Docker Compose kit for the shellnet → Sepolia L2 relayer**
  under `crates/bridge-relayer-daemon/deploy/shellnet-l2/`: non-root
  read-only runtime image, external secret env template, bind-mount layout,
  full artifact and on-chain preflight, and an operator status command. The
  service uses `restart: unless-stopped` and reruns the fail-closed
  preflight on every start. The `bridge-evm-aggregator` lockfile is now
  tracked so target-host and image builds can use `cargo build --locked`.

- **New environment variables consumed by `bridge_prover_lib::paths`:**
  `BRIDGE_CONFIG_DIR` (broad selector, resolving both state and proofs
  under it), and the narrower `BRIDGE_STATE_DIR` and `BRIDGE_PROOFS_DIR`,
  which win when set. **Export `BRIDGE_CONFIG_DIR` before sourcing the
  per-mode env file** — the env files no longer set it themselves. New
  launch scripts under `crates/bridge-prover-libraries/scripts/` source that
  file: `launch_withdraw_e2e.sh` (dry-run L1),
  `launch_withdraw_e2e_real.sh` (real submit L1),
  `launch_withdraw_e2e_l2.sh` (dry-run L2) and
  `replay_withdraw_shplonk.sh` (offline replay against a retained witness).

- **CI now reaches the `ackinacki-bridge` crate.** It lives in the
  `bridge-prover-libraries` sub-workspace, so no existing `*:rust:*` job
  touched it and every one of its tests was unrun.

  | Job | Runs on | What it covers |
  |-----|---------|----------------|
  | `build:rust:ackinacki-bridge` | every pipeline | `cargo build --locked -p ackinacki-bridge --all-targets` |
  | `test:rust:ackinacki-bridge` | every pipeline | the crate's suite, plus the `bridge-prover-lib` key-cache and ceremony probes |
  | `lint:rust:ackinacki-bridge:{fmt,clippy}` | every pipeline | 118 formatting diffs and four clippy warnings were invisible before; `--all-targets`, `allow_failure: false` |
  | `test:rust:ackinacki-bridge:enospc` | opt-in | the reserve-under-ENOSPC test against a real 1 MiB tmpfs |
  | `test:rust:ackinacki-bridge:keycache` | scheduled or manual | the fixture-dependent key-cache and alternate-keyset tests — a ~464 MB ceremony and two ~7 min keygens |

  The last two are deliberately not per-MR gates: keycache takes ~20 minutes
  and ENOSPC needs `CAP_SYS_ADMIN`. **That leaves a real gap between merge
  time and the nightly schedule**, named here rather than papered over.

  The key-cache job also runs the keygen-lock and sweep tests, which none of
  its four substring filters previously matched, and **asserts how many
  tests its filters select**: a libtest filter matching nothing still exits
  0, so a renamed test used to stop running with the job still green.

  Two variables are set in the project's CI settings rather than in
  `.gitlab-ci.yml`. `BRIDGE_ENOSPC_RUNNER=1` once a runner carrying the
  `privileged` tag exists — the variable is the switch and the tag is not,
  because a job whose tag no runner carries sits `pending` and the scheduled
  pipeline never finishes. `BRIDGE_ALT_KEYS_REF` names a commit carrying a
  *different* event keyset; unset, the job skips its three alternate-keyset
  regressions and says so, and set to a ref without that path it fails
  rather than passing empty.

- **README documents the one-time KZG ceremony provisioning (Step 0).**
  `crates/bridge-prover-libraries/params/` is gitignored and no
  operator-facing document said how to create it. A withdrawal needs exactly
  one file, `kzg_bn254_21.srs` (~256 MB); lower degrees are derived from it.
  The `~17 GB` figure in the flags table described a `params/` shared with a
  bundle relayer and is corrected — a withdraw-only machine needs roughly
  3 GB plus the aggregator's `pk_cache/`.

### Changed

- **`ackinacki-bridge withdraw` takes five per-request flags; everything
  else comes from the `$BRIDGE_CONFIG` profile.**

  ```
  ackinacki-bridge withdraw \
      --from <dapp_id::account_id> --from-keys <path> \
      --to <0x…> --to-chain <chain-id> --amount <usdc> \
      [--dry-run] [--yes] [--json]
  ```

  `--rpc-url`, `--bridge-address`, `--gql-endpoint`, `--anchor-layer`,
  `--i-know-the-wait`, `--params-dir`, `--aggregator-dir`,
  `--verifiers-dir`, `--work-dir`, `--snark-dir`, `--pk-cache-dir`,
  `--state-dir` and `--usdc-bridge-account` are read from the profile, which
  the CLI sources with `dotenvy` before clap reads any `env=` attribute.
  Precedence: **explicit flag > shell environment > profile > compiled
  default**. Existing flag-heavy invocations keep working.

  `config/bridge_config` is now a symlink to `config/bridge_config.shellnet`
  with identical content, and `bridge_config.local` and
  `bridge_config.mainnet` ship beside it, so switching network is
  `export BRIDGE_CONFIG=./config/bridge_config.local`. The hardcoded
  shellnet default on `--usdc-bridge-account` is gone: the value comes from
  `USDC_BRIDGE_ACCOUNT_ID` in each profile, so a wrong-network profile fails
  loudly instead of silently talking to the shellnet canonical account.
  `deploy_msig_and_mint.py` drops its `MODE=shellnet|local` branch and reads
  `NETWORK` / `BRIDGE_GQL_ENDPOINT` / `USDC_BRIDGE_KEY_PATH` from the same
  file, deriving local detection from the resolved URL — adding a network is
  one new profile and no Python edit. New dependency: `dotenvy = "0.15"`.

- **The smoke scripts source `config/bridge_config` by default** rather than
  the relayer's `L1_config/env`, and dropped ~90 lines each: they export
  `$BRIDGE_CONFIG`, canonicalize `$BRIDGE_SNARK_DIR` to absolute (the
  aggregator subprocess changes directory), and pass the five intent flags.
  Both now `cd` to `crates/ackinacki-bridge/`, so the profile's relative
  `BRIDGE_PARAMS_DIR=../bridge-prover-libraries/params` resolves, and both
  require `BURNER_PRIVATE_KEY` in the caller's environment.
  `live_smoke.sh` passes `--anchor-layer 2 --i-know-the-wait` by default to
  match the pinned L2 deploy; override with `ANCHOR_LAYER=1`.

- **The pinned `BRIDGE_ADDRESS` rotated to
  `0x0F4F8b7EF2E40587ff1cC5d3393b9c1Fb8f02fc7`** (was
  `0x8D9190666128ab897C5ABd8C107239A197e08467`). The new deploy's `usdc()`
  points at a real Circle FiatToken
  (`0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238`), not the previous bridge's
  mint-anyone test token — so treasury seeding can no longer use the old
  faucet's `mint(address,address,uint256)`. Confirm the token with
  `cast call $BRIDGE_ADDRESS 'usdc()(address)'` and use the balance the
  burner already holds, or ask a Circle-token minter.

- **The shellnet profile documents how to tell a live deploy from a dead
  one, because an address alone does not.** The values are unchanged, but
  the relayer was moved to a second deploy
  (`0x8545129b215B248944A3aE40f711F34CAb458644`, over a new AN-side
  eccUSDCBridge) and rolled back within the day, and the retired deploy
  answers every getter exactly like the live one. A bridge nobody advances
  accepts the burn and then never produces a covering bundle, so the run
  waits out `COVERAGE_WAIT` and exits 11 or 12 with the USDC gone. The
  profile carries the check — `storedLastSeenBlockSeqNo` plus the
  `BlockVerified` cadence, ~437 Sepolia blocks (~87 min) in L2 mode — and
  says that a last event older than that means this is not the live deploy.

  Two invariants are written down beside it:

  - `BRIDGE_ADDRESS` and `USDC_BRIDGE_ACCOUNT_ID` move **together**. A
    deploy is pinned at construction to one AN-side account, and
    `withdrawByProof` compares the `(dappFr, accFr)` a proof carries against
    that pinning *before* verifying the proof, so a half-updated profile is
    a refusal after the burn. The id never has to be looked up:
    `cast call $BRIDGE_ADDRESS 'bridgeWithdrawalAccFr()(uint256)'` printed
    as `064x` **is** this line.
  - A deploy carries its **own** treasury and switching does not bring the
    balance along. `treasuryBalance` is a counter on the bridge, not an
    address, and only `deposit` moves it — a plain USDC `transfer` funds
    nothing, leaves the tokens as skimmable liquid surplus, and the
    withdrawal still reverts with `WithdrawTreasuryShortfall`.

  Nothing has to be re-provisioned on the prover side for either deploy:
  both verifier stacks end in a Yul runtime matching this build's embedded
  `BridgeWithdrawalAggregatorVerifier.bin` byte for byte.

- **`--allow-retry` resumes in place instead of overwriting the state
  file.** It used to rewrite the prior record with a fresh `Reserved`,
  dropping the stored `an_tx_hash`, after which the orchestrator re-fired
  the burn — a second `sendTransaction` for the same withdrawal, on a
  multisig with no nonce guard. It now keeps the record verbatim and skips
  any stage whose outputs are on file. `Confirmed` and `Submitted` refuse
  the flag outright: the first has paid out, the second has an unresolved
  in-flight EVM tx to reconcile on chain. `Failed` **with** a hash resumes
  without the flag, because the only production writer of `Failed` is the
  post-burn revert path; `Failed` without one still restarts clean.

- **The record reaches `Submitted` only after `withdrawByProof` returns a
  tx hash.** It used to flip immediately before the call, so an RPC error,
  a wallet reject or a gas-estimation failure left the record claiming a tx
  was broadcast, and later runs refused as duplicates over something that
  never hit Sepolia. `Submitted` and `Confirmed` are now both written inside
  the paid branch.

- **The CLI prompts before the AN burn unless `--yes` is passed.** `--yes`
  and `--non-interactive` were accepted by clap and never consulted. The
  prompt prints the source multisig, recipient and chain, amount, target
  bridge and the anchor-mode wait estimate. No TTY without `--yes` refuses
  with exit 2.

- **Capture-stage errors map to exit 11, not 12.** GQL unreachable, event
  never emitted, poll ceiling exceeded — these are reconcile-and-resume
  situations, and the catch-all `ProofFailed` sent operators to debug the
  aggregator when the burn had bounced or the AN GQL was down. Stage 4b's
  coverage wait still maps to 12, being a prove-path prerequisite.

- **Capture is multi-user safe.** The CLI no longer youngest-picks a shared
  `USDCBridge → ExtOut` queue after firing its burn. It chain-follows the
  multisig transaction hash through two GraphQL hops —
  `transaction(hash).out_messages` → the outbound whose `dst` is
  USDCBridge → `message(hash).dst_transaction.out_messages` → the outbound
  whose `dst` is `makeAddrExtern(618)` — and persists the msg id and its
  block seq no at the `Captured` stage. Concurrent operators can no longer
  capture each other's events even in the sub-second window between burns.
  The daemon's `run_once` is unchanged.

- **`--dry-run` documentation corrected to preflight-only scope.** README,
  runbook Step 4, runbook Case 8 and `local_smoke.sh`'s header claimed it
  ran the full pipeline including `dry_run_withdraw`. The code has always
  stopped after preflight. (Its scope has since grown again — see Fixed.)

- **The CLI documents split by audience.** The single
  `docs/live_cli_withdraw_runbook.md` covered both default users on the
  pinned shellnet deploy and advanced users deploying their own bridge.
  `crates/ackinacki-bridge/README.md` is now the default-user runbook —
  wallet setup, multisig deploy, treasury check, dry run, real submit, with
  every real value inlined — and the old file, renamed
  `docs/advanced_user_withdraw_runbook.md`, keeps what only advanced users
  need: the L1-vs-L2 timing model, the self-deploy sequence (Steps L0–L5),
  the stress-test loop and the failure-mode catalog.

- **`bridge-prover-daemon` and `bridge-verifier-daemon` resolve their paths
  at runtime** via `bridge_prover_lib::paths` instead of hardcoding
  `./state/` and `proofs/` at compile time. Defaults match the previous
  literals, so operators who do not set `BRIDGE_CONFIG_DIR` see no change.

- **`bridge-relayer-daemon` docs**: Case 1 is a single unified cold-start
  section with a `BRIDGE_CONFIG_DIR=./L1_config` / `./L2_config` selector at
  the top, and Case 7 collapses to a table of the four operator-visible L2
  deltas — W²-aligned bootstrap seqno, up to ~101 min first-verify wait,
  `layers=2` log field, ~15 sub-bundle diagnostic window.
  `live_withdrawByProof_runbook.md` Case 8 sources `L2_config/env` instead
  of `.env.shellnet.l2`.

- **Python E2E drivers deduplicated.** `deploy_multisig` and `mint_usdc`
  moved to `python/helper/msig.py`;
  `materialize_usdc_bridge_key_from_node_config` and
  `validate_usdc_bridge_key` to `helper/bridge_e2e.py`. Both drivers import
  the shared implementations, keeping the fresher variant — explicit
  `RuntimeError` on multisig-materialization timeout, richer owner-key
  mismatch hints.

### Fixed

#### Exit codes

- **A stage-1 refusal on a withdrawal that already has a record on disk is
  exit 10, not exit 2.** Exit 2's contract has two halves — nothing was
  broadcast, **and** there is no record for this identity — and a long list
  of refusals satisfied only the first. A wrapper keying on 2 to mean
  "clean slate, safe to retry" would have retried into a live reservation,
  and on a multisig with no replay guard that is a second burn.

  What moves to 10, all of it pre-send:

  - the six stage-1 checks — balance, destination chain, bridge deploy,
    signer key, prover artifacts, client context;
  - a missing `--eth-private-key`, `--work-dir`, `--params-dir`,
    `--aggregator-dir` or `--verifiers-dir`;
  - an unset `HOME` with no `--state-dir` — there is nowhere to read a
    record from, so the run cannot claim the withdrawal is untouched;
  - a record that cannot be read, including the read taken behind a
    contended lock;
  - every pre-send refusal on the resume path, and the four reservation
    failures it reaches;
  - `--anchor-layer` above 2, which is exit 2 with no record and 10 with
    one;
  - the pre-send check that this run still holds its withdrawal lock.

  The refusals name the AN transaction already on the wire where there is
  one, say nothing new was sent or written, and say not to delete the
  record. A first run's preflight refusal is unchanged: with no prior burn,
  exit 2 is exactly right.

- **Refusals downstream of the burn report their own stage.** Four
  state-file writes after the burn — two of them after `withdrawByProof`
  had paid out — reported exit 2, which means "refused before sending".
  A stage-6 signer failure is now **13**, an internal inconsistency at the
  start of capture is **12**, and a post-burn state-write failure carries
  the stage it is in and names what has already happened. An invariant
  broken after the burn is exit 12 rather than an `expect` panic: exit 101
  is not one of this CLI's codes, so a `--json` consumer got no envelope
  at all about a withdrawal whose USDC had moved.

- **`--dry-run` reads the idempotency store before it reports.** It still
  reserves nothing and writes nothing, but it used not to LOOK, so all
  eight refusals it can raise came out as exit 2 — including over a
  `burned` record whose hash is on file. A dry run that finds a record now
  reports **10**, names it, and forbids deleting it; over a terminal
  record, one in flight without `--allow-retry`, or one with no AN tx
  hash it reports **3** with the real run's own remedy, where it used to
  exit 0. With `HOME` unset and no `--state-dir` it still runs — it is
  meant to be safe anywhere — but its refusals there are 10.
  `--dry-run` therefore produces 0, 2, 3 or 10.

- **A full or closed output stream no longer replaces the exit code with
  101.** `println!` panics when the write fails, so `> /dev/full`, a full
  disk or a closed pipe discarded the whole 0/2/3/10/11/12/13 contract —
  worst in the success summary, reached only after both chains had moved.
  Every terminal write is a checked `write_all` with one fallback hop to
  the other stream. With both gone the process stays silent and still
  exits with the code that describes what happened to the money.

- **A `tvm_client` context that cannot be built is exit 2, not 10.** It
  only builds configuration and does not connect, so every failure is
  local and pre-send. Both call sites now share one constructor.

- **Exit 10 covers six situations.** The README table described it as "AN
  burn WAS broadcast", which is one of them. It now names what they share,
  which is what a script should key on: do not treat this identity as
  untouched. Exit 2's row gains the half that distinguishes it — no record
  on disk.

#### The double-burn guard

- **Two concurrent runs of the same withdrawal no longer both burn.** The
  reservation answered the same way whether it had created the record or
  found someone else's, so the second run read a record with no hash on it
  — because the first had not returned from the broadcast yet — and sent a
  second `initiateWithdrawal`. Finding a record somebody else created is
  now exit 3, and the record's fields are no longer how the two cases are
  told apart.

- **An unreadable state directory is no longer read as an empty one.**
  `Path::exists()` folds every `stat` failure into `false`, so a directory
  this process cannot traverse — wrong mode, wrong owner, a half-restored
  backup — meant "no record", and the run burned again. Only `NotFound`
  means there is no record; anything else refuses.

- **The withdrawal lock is held for the whole run, on every path.** It
  used to cover the send alone, and only in one arm of one branch: the
  resume path took none at all, so a resuming run was invisible to the
  liveness probe that the exit-3 refusal promises, and two concurrent
  resumes both reached submit — where the loser's `withdrawByProof`
  reverts on the nullifier and writes `Failed` over the winner's
  `Confirmed`. Releasing the lock anywhere in between now fails to
  compile. The last step before the broadcast asks the kernel whether this
  run still holds it and refuses with exit 10 if not, and
  `stage 3/6: broadcasting the burn` logs `locked=true|false`.

- **A lock this run could not take is a refusal, not a downgrade.** Every
  failure was read as "this filesystem does not implement `flock`" and the
  run continued holding nothing. Only `ENOLCK`, `EOPNOTSUPP` and `ENOSYS`
  mean that now; everything else refuses with exit 2 and nothing sent.
  **Runs that previously continued past a lock failure will now stop.**
  Relatedly, the first withdrawal on a host now takes its lock at all — the
  lock file lives in the state directory, which the reservation had not yet
  created, so `open` returned ENOENT and the run proceeded holding nothing.

- **Deleting the state record no longer substitutes for `--allow-retry`.**
  A record removed between the run's first read and its reservation — the
  window the exit-3 message sends a reconciled operator into — is restored
  and put back through `reserve`, so a `burned` record deleted in that
  window needs the flag exactly as one still on disk does. A restored
  `confirmed` or `submitted` record is refused with exit 3 rather than
  carried through capture, prove and a **second** `withdrawByProof`.

- **A `Failed` record keeps its AN tx hash.** `Failed` is written only by
  the post-burn `withdrawByProof` revert path, so the burn has already
  landed; wiping it dropped the hash and sent the next run into the burn
  branch. Concretely: hit a `WithdrawTreasuryShortfall`, top up the
  treasury, re-run — and the old code burned a second time. Only `Failed`
  with no hash still wipes.

- **A state record that claims a burn it cannot name is refused on read.**
  No `an_tx_hash` with a status of `burned`, `captured`, `proved`,
  `submitted`, `failed` or `confirmed`, or a `key` that disagrees with the
  filename, cannot both be true. These are reachable by hand, and the
  post-burn recovery procedure asks operators to edit exactly those fields.

- **The reservation is durable before the burn goes out.** The record, the
  state directory and every directory level the run creates are `fsync`ed
  before `sendTransaction`; a reservation that fails to write removes its
  own partial file. Previously a power loss between reservation and burn
  could lose the record while the burn landed.

- **A withdrawal refused before broadcast leaves no record.** Declining the
  prompt used to write a `reserved` file that made the next identical
  invocation fail with exit 3. The confirmation and every fallible pre-send
  step now run before the reservation, which is taken immediately before
  the message goes on the wire.

- **A reservation that fails after publishing says so.** If the directory
  fsync failed after the record was linked, the refusal still read "no
  partial record was left behind" while a complete record sat on disk. The
  record is deliberately not removed: unlinking a published reservation is
  the double-burn the file exists to prevent.

#### Refusal messages

- **The exit-3 refusal says what to do, and reports whether another run is
  executing the withdrawal.** A `reserved` record with no `an_tx_hash` has
  two meanings the file cannot separate — a run is inside the burn right
  now, or a run died in that window. A withdrawal now holds an advisory
  `flock` on `<state-dir>/<key>.lock`, and a later run reports which case
  it is. The refusal names the record's path, states that `--allow-retry`
  does not override it, and gives the two branches: hash found on chain →
  write it in and resume; nothing broadcast **and** no live holder →
  delete and re-run. Where `flock` is unavailable the verdict comes back
  unanswered rather than as a guess.

- **The reconciliation steps depend on the liveness verdict.** They were
  baked into the message and printed under every verdict, including
  "another process … RIGHT NOW … Do not touch the record" two lines above
  an unconditional "write its hash into an_tx_hash". A held lock now gets
  the wait and nothing else. Reconciliation under a live holder is not
  merely risky: the chain state it reads is being written as it reads.

- **The "could not be determined" verdict no longer blames the
  filesystem.** `EACCES` on the state directory and `EMFILE` reach the same
  arm as a mount that cannot `flock`, and the errno was discarded — an
  operator out of file handles was sent to check their mount. The verdict
  names no cause, and both arms log theirs as a `warn` line above the
  refusal.

- **`--allow-retry` is no longer advised where it cannot work.** A
  hash-less record was told to "re-run with `--allow-retry`", which reaches
  a different exit 3 saying the flag does not override it — leaving
  deletion of the record as the only escape an operator could find, which
  is what permits a second burn. The advice remains on records that carry a
  hash. `confirmed` and `submitted` refuse the flag outright and now say so
  instead of repeating the generic line.

- **The duplicate refusal prints a hash, not Rust syntax.** `Prior AN tx:
  Some("0x2a91…")` came from `{:?}` on an `Option<String>`; the quotes
  travelled with a careless copy and `cast` then rejected the argument, and
  the absent case rendered as a bare `None`. Both fields now print the
  value alone or `none recorded`. `Debug` was also what escaped control
  characters in those values, so the replacement escapes deliberately — a
  record is a file anything can rewrite, and it must not be able to forge a
  line in its own refusal.

- **The pinned-identity refusal prints `(dappFr, accFr)` in hex.** The last
  line sends you to `USDC_BRIDGE_ACCOUNT_ID`, which every profile writes as
  64 lowercase hex characters, while the pair above it arrived as `U256`
  decimal — so the comparison it prescribed could not be done by eye. Exit
  code and `--json` envelope are unchanged; only the four numbers inside
  `message` are rendered differently.

- **Burn and signing failures no longer echo the key file.** The SDK's
  signing errors embed the public key verbatim and the first eight
  characters of the secret, and both reached stderr and `--json`. These
  refusals now carry the SDK error code and nothing else.

- **A malformed argument no longer crashes the CLI.** Truncating untrusted
  arguments split multibyte characters, so a `--to` with non-ASCII at the
  wrong offset exited 101 instead of emitting the error envelope. Control
  characters are escaped rather than replayed into the terminal.

- **The burn confirmation prompt refuses instead of reading an answer
  nobody saw.** Every line was written with the result discarded, so with
  stderr unwritable — a closed pager, a full disk — the terminal sat blank
  and whatever was typed counted as consent to an irreversible burn. A
  redirect to a file is unaffected; only a write that actually fails is
  refused.

- **The ceremony refusal says why.** An SRS that loads but is not the
  Hermez Perpetual Powers of Tau produced "no usable ceremony at k=N" plus
  instructions to provision a file that was already there. The sentence
  that matters — its toxic waste is public, so every proof made with it is
  forgeable — was the error's source and was never printed. A file that is
  present but unreadable now reports that rather than "no ceremony", and an
  absent one no longer warns as unreadable.

- **`--json` errors carry the cause chain.** The envelope rendered only the
  outermost `Display`, so the aggregator's stderr and the keygen-lock
  timeout were dropped entirely. A `causes` array is added alongside
  `message`, outermost first. **`message` is unchanged** — consumers match
  on it. Human mode gains indented `caused by [N]:` lines, and both modes
  walk the chain through one function.

- **`--json` covers usage and configuration errors.** A malformed
  invocation or an unloadable `$BRIDGE_CONFIG` bypassed the contract
  entirely: clap printed its own usage block and the config path used an
  undocumented exit 1. Both emit the one-line envelope and exit 2.
  `--help` and `--version` still print normally and exit 0.

#### Preflight

- **`solc` was an undeclared, unchecked runtime dependency of every
  withdrawal.** `aggregate-proof` compiles the generated Yul verifier at
  stage 5 by shelling out to `solc` and self-checks the bytecode against
  the committed `BridgeWithdrawalAggregatorVerifier.bin`. With no `solc` on
  `PATH` that is a panic in a subprocess — surfacing as exit 12 — reached
  **after** the irreversible burn and up to ~91 min of waiting. Stage 1 now
  refuses a real run without it, and the version must be exactly `0.8.19`:
  another emits different bytecode and fails the same self-check at stage
  5. Platform build metadata after `+` is ignored. README gains Step 0b and
  the runbook a third mandatory build step. Both now say that `--dry-run`
  skips every prover-artifact check, so a clean dry run is not evidence
  that stage 5 can finish.

- **The EVM side is checked before the AN burn, on every run including
  `--dry-run`.** None of it needs a signing key: an `RPC_URL` whose
  `eth_chainId` is not `--to-chain`; a `--bridge-address` with no contract
  behind it; an unset or incomplete verifier stack (`adapter →
  shplonkVerifier → yulVerifier`, code required at every level, with the
  deployed Yul runtime byte-compared against the local `.bin` when
  `--verifiers-dir` is given, otherwise skipped with a warning); a bridge
  pinned to different `(bridgeWithdrawalDappFr, bridgeWithdrawalAccFr)`
  values than this withdrawal will prove; a `treasuryBalance` that already
  cannot cover the amount. The first contract call used to happen in stage
  4b, after the burn and up to ~101 min of anchor wait. The treasury check
  is a preflight, not a guarantee — the treasury is shared and can be
  drained again while a withdrawal waits.

- **The signing key and the prover artifacts are checked in stage 1 too,
  on real runs.** Parsing `BURNER_PRIVATE_KEY`, the KZG ceremony at **both**
  degrees a withdrawal loads (k=20 and k=21 — checking only the larger
  missed a bad `kzg_bn254_20.srs`, which `load_srs` prefers by exact
  filename), the Circuit-4 key cache, a runnable `aggregate-proof`, and
  writable output directories with room for what will be written. These
  need the submit-only flags, so a dry run does not reach them: a clean
  `--dry-run` means "nothing about either chain is misconfigured", not "a
  real run will succeed", and its `--help` now says so.

- **`--dry-run` no longer requires `BURNER_PRIVATE_KEY`, the prover
  directories, or `HOME`.** Those five flags are optional at parse time and
  resolved only for a real withdrawal, which refuses at stage 1 naming all
  of them at once instead of clap listing nine flags before any check runs.
  The unset-`HOME` refusal is likewise raised only when the run will
  actually use the state directory — under systemd, cron and most Docker
  images the one command whose purpose is to be safe to run anywhere was
  failing with a double-burn refusal about a directory it never touches.

- **`ackinacki-bridge withdraw` refuses when `HOME` is unset instead of
  putting its state directory in the current directory.** The fallback made
  the double-burn guard depend on where the operator was standing. Pass
  `--state-dir` or `BRIDGE_WITHDRAW_STATE_DIR` under systemd, cron, `sudo`
  without `-H`, and many Docker images.

- **A `BRIDGE_CONFIG` that is not valid UTF-8 is refused instead of
  silently ignored.** A variable whose bytes are not UTF-8 was treated like
  an unset one and the profile was never sourced — silently, because this
  runs before tracing starts. `BRIDGE_WITHDRAW_STATE_DIR` comes from the
  profile, and the dedup key does not include the directory, so the record
  and the lock for a withdrawal in flight end up somewhere nobody is
  reading and the run burns again. Exit 2, with the value rendered lossily
  and escaped.

- **Preflight accepts the `--from` form the CLI itself mandates.** The
  `getCustodians` call threaded the extended `dapp_id::account_id` string
  into the ABI encoder, which rejects it (`Invalid address`). The encoder
  path uses `from.legacy()` now; the extended form is still used for the
  BOC fetch and for log lines. Before this, every dry run and every live
  withdraw failed at preflight step 3 regardless of on-chain state.

- **The USDCBridge liveness check no longer misreports an Active bridge as
  `Unknown`.** The GraphQL query asked for the numeric `info.acc_type` and
  matched it as a string, falling back to `"Unknown"` on every
  well-deployed bridge. It requests `info.acc_type_name` now.

- **`--from-keys` refusals name the actual problem**, and a `0x`-prefixed
  or short keys.json is accepted. A missing file and a directory were both
  reported as "not owner-only readable". Preflight normalised the file's
  halves while the signing path only lowercased them, so such a file passed
  preflight and then failed against the very key preflight had approved —
  permanently, with the same command and the same file. The two halves are
  now verified to be an actual key pair during preflight rather than at
  burn time, where a mismatch surfaced as exit 10 though nothing had been
  broadcast. Key files are parsed as hex only: an all-decimal-digit key is
  a hex key.

- **`--to 0x0000…0000` is refused at preflight.** The ERC-20 leg could
  otherwise succeed against a token whose `transfer` treats the zero
  address as a burn sink, consuming an ECC[3] draw against an unrecoverable
  recipient. Exit 2.

- **`--amount` is capped at `u64::MAX` micro-USDC at preflight.** The
  ECC[3] balance and the `initiateWithdrawal(amount)` argument are u64 on
  the wire, and a larger value caused a silent cast at broadcast time.
  Exactly `u64::MAX` micros (`18446744073709.551615` USDC) is still
  accepted. Exit 2.

- **`--anchor-layer` above 2 is refused.** `--anchor-layer 3` parsed, and
  the three places that consumed it disagreed: the coverage wait used the
  L1 stride, the resurrected `BridgeState` was stamped level 3, and the
  prompt printed "unbounded". The run burned and then waited against a
  stride that does not match the level it recorded — and no relayer
  advances an anchor above layer 2, so that wait never ends. `auto`, `1`
  and `2` are the accepted values.

- **`--yes` and `--non-interactive` can be passed together**, which is the
  normal shape for a CI wrapper.

#### The Circuit-4 key cache

- **Two keygens can no longer run over each other in one `params_dir`.**
  That directory is shared with the bundle daemon. Per-file writes are
  atomic, but the manifest is written last and hashes whatever is on disk
  at that moment, so two processes building different circuits could
  publish a manifest that is internally consistent and describes a mixed
  keyset: every later check passes, the verdict is "warm", and the proof
  fails at stage 5 after the burn. Keygen now takes an exclusive `flock` on
  `<prefix>_keygen.lock` per circuit, so unrelated circuits still run in
  parallel. A second arrival waits up to 30 minutes with progress logged,
  then refuses rather than blocking a withdrawal forever, and on getting in
  it adopts what the other process published. **Never delete the lock file
  to "clear" it** — the kernel releases it when the holder exits, so a lock
  that is held proves a live holder.

- **The proving key is re-verified at stage 5, before it is used.** Its
  ~2.65 GB digest was streamed once, in preflight, and between that and its
  use sit the irreversible burn and up to ~91 minutes of anchor wait. A key
  replaced in that window — an rsync, a restored backup, another keygen —
  was not caught, and a same-length corruption past the embedded verifying
  key deserialises happily. Stage 5 re-streams the key and compares it
  against the digest preflight recorded, not against the manifest read
  again, so replacing key and manifest together does not pass. A mismatch
  is exit 12 with instructions that resume rather than re-burn.

- **The key cache is validated, not just counted.** Stage 1 asks the key
  manager what it will do with `--params-dir` instead of testing that
  `event_pk.bin` exists. A proving key with no matching config or verifying
  key means keygen will run, so the ~3 GB headroom check applies; a
  truncated one beside a valid verifying key is refused outright. The two
  keys are also checked as a **pair** — two keysets from different circuit
  revisions each load cleanly, and the proof is made with the proving key's
  embedded verifying key while self-verification uses `event_vk.bin`.
  A directory at one of the four key paths — usually a bind mount whose
  host path does not exist — is refused in stage 1 rather than surfacing as
  a stage-5 `EISDIR`. So is a FIFO or device node, which used to hang the
  probe with no timeout: `open(2)` on a FIFO blocks until a writer appears.
  A real run makes two extra passes over the ~2.65 GB key during preflight;
  `--dry-run` makes none, so it says nothing about the cache.

- **An interrupted keygen no longer leaves 2.65 GB nobody can see.** Key
  files are published through a temp file that removes itself on drop — but
  not when the process is killed, and a proving-key write is ~2.65 GB over
  minutes. What was left behind was a `.tmpXXXXXX` dotfile that `ls` did
  not show and nothing removed, holding exactly the headroom the next
  keygen needs. `probe_event_keys` now reports them on every invocation and
  removes them under `--repair`, matching `.tmp` plus exactly six
  alphanumerics and regular files only. **The sweep takes every keygen lock
  first and refuses if any is held**, naming the circuit: that name shape is
  what a live keygen is writing into, and unlinking it kills the keygen at
  the end of its seven minutes — under the withdraw CLI, at stage 5 after
  the burn. The preflight's out-of-space refusal names how much of the
  shortfall they hold and the command that reclaims it.

- **The halo2 circuit crates are pinned by revision, not `branch = "main"`.**
  `EVENT_CIRCUIT_REVISION` is bumped by hand and is the only thing between
  a moved Circuit 4 and a "warm" verdict over keys built for the old one —
  the manifest, the revision and the digests all still match, because the
  *files* did not change. Under a branch, one `cargo update` did that
  silently and the mismatch surfaced as a rejected proof at stage 5. All
  five crates now name revision `5356b178cce8ab5a283096032c774533bcab8e28`,
  the commit `Cargo.lock` already resolved, so nothing that gets built
  changes. Not covered: `crates/bridge-snark-utils` declares the same
  crates at `branch = "main"`, has no committed lockfile, and is built by
  no CI job.

#### Documents

- **A state-write failure has its own exit-10 recovery.** When the AN side
  succeeds and the CLI cannot record it — a full disk, a read-only mount, a
  state directory it may not write — the refusal points at the advanced
  runbook's Case 3a, which is capture-timeout diagnostics for exit 11 and
  whose two sub-cases are both about an event that never arrived. An
  operator whose log says `capture + prove complete` reads that heading and
  concludes they are in the wrong place. Case 3a gains a third sub-case,
  and the README names this as its own exit-10 situation: the outcome is
  not unknown here, only the record is behind. The remedies differ — a
  record still carrying an `an_tx_hash` resumes on a plain `--allow-retry`,
  while a hash-less `reserved` one needs reconciliation first.

- **Every `cast logs` command in the withdraw docs was unrunnable, and each
  failed silently** — an empty result reads as "nothing happened on chain",
  the opposite of what a recovery needs. `--from-block latest-2000` and
  `-1000` are not things `cast` accepts, and both now compute the height
  from `cast block-number`. `grep -c BlockVerified` counted a string
  `cast logs` never prints, and answered `0` for a healthy daemon; it
  counts `blockNumber` lines now. And
  `WithdrawalExecuted(uint256,address,uint256,uint256)` is not an event
  this bridge emits — it is `WithdrawalByProofExecuted(uint256 indexed
  nullifier, address indexed recipient, uint256 amount, uint256 indexed
  tokenId, address submitter)`, so the query returned nothing after a
  *successful* payout, in the two places an operator reaches while
  reconciling one.

  The bundle-daemon health check also gets a criterion that matches what it
  guards: freshness rather than a count. Bundles land ~437 Sepolia blocks
  apart (~87 min) in L2 mode and `COVERAGE_WAIT` is 120 min, so a daemon one
  cadence behind consumes the whole stage-4b budget *after* the burn. It
  reads the last event's age and pairs it with a GraphQL query for the
  chain's own `seq_no`, which is what separates a stalled relayer from an
  idle chain.

- **The witness check read the wrong nesting level.**
  `jq .layer_idx work_dir/event_*_witness.json` answers `null` on a healthy
  run — the field lives under `.anchor` — and `null` is not `1`, so the
  check reported the failure it exists to detect. It is
  `jq '.anchor | {layer_idx, height}'` now, with `height` included because
  it must equal the `target_covering_seq_no` stage 4b printed. Relatedly,
  no binary ever prints `layer_idx=`, which both documents told operators
  to grep for: the enricher logs `resolved anchor: L2` and `anchor_layer=L2`
  (1-indexed), and `layer_idx` is a witness-JSON field that is 0-indexed.

- **README's dedup-key formula did not describe the key.** It promised
  "SHA-256 of `{from}|{to}|{to_chain}|{amount}` (all ASCII)". Only `from` is
  ASCII: the recipient is hashed as **20 raw bytes**, the chain id as a
  big-endian `u64` and the amount as a big-endian `u128`. The record's
  filename is that digest and Case 3a asks the operator to compute it, so
  the published formula sent them to the wrong file. Two golden vectors are
  now beside it.

- **`proof_event_<seq>.json` is not in `work_dir/`.** Both directory
  listings placed it there and two runbook diagnostics looked for it there;
  it is written only under `--prover-out-dir`, which has no default, so the
  listings described a file that never appears and the diagnostics could not
  fire. The witness file beside it does live under `--work-dir`.

- **Witness and proof files are named after the event again.** The seq_no
  stamped into `event_<seq>_witness.json` and `proof_event_<seq>.json` was
  hard-coded to `0`, so two withdrawals through one `--work-dir` overwrote
  each other's witness — which the runbook tells operators to keep, because
  regenerating it is expensive. The documents also had the witness filename
  backwards (`witness_event_<seq>.json`).

- **There is no age at which deleting a `Reserved` record is safe.** Both
  documents said files over 24 hours old with no `an_tx_hash` could be
  pruned because "the burn never happened" — asserting as fact exactly the
  half the code says is unknowable, about the file that prevents a second
  burn. They now state the two real conditions: on-chain reconciliation
  showing no `initiateWithdrawal`, **and** no process holding the
  withdrawal.

- **The delete-the-record procedure covers all three liveness verdicts.**
  It listed two and said to delete in the second, so an operator on a
  lockless mount reading by elimination deleted a record while another run
  may have been inside `burn::send`. The three verdicts are a table now,
  the third routed to "do not delete" with its two ways out. The same
  two-verdict elimination appeared in three more places — the README's
  cleanup rule, a "safe to prune between demos" list, and step 3 of the
  refusal the CLI itself prints — and all now point at the canonical
  procedure. A test holds the shipped documents to it: any block that sends
  someone to the exit-3 refusal for the liveness answer has to say the
  answer can be missing.

- **Exit 10 no longer tells you to deploy a fresh multisig.** Its
  remediation for a key mismatch ended "re-run
  `scripts/deploy_msig_and_mint.sh` … and start over". That deploys a NEW
  multisig — a different `--from`, so a different dedup identity — which
  orphans the record for the burn already on the wire. Both documents now
  say to correct the key file and re-run the same command.

- **Exit 10 no longer promises the AN tx hash is on the record.** The table
  said the record is "persisted with the AN tx hash", which is the reverse
  of the dominant case: a failure inside the send propagates before the
  write, so the CLI cannot record a hash it never learned. The hash is
  there only for the exit 10s raised after the send returned.

- **A re-run resumes a recorded burn only with `--allow-retry`.** Five
  sentences across both documents promised it unconditionally. A test now
  holds them to it: any sentence promising a reader that their re-run will
  resume has to name the flag it needs.

- **Case 3a's first diagnostic matches the log again.** It grepped for
  `capture: matched`, `capture: polling` and `enrich_witness: filling`,
  none of which any binary has ever written, so an operator could not
  classify their incident before reaching the advice below it. It greps
  `captured WithdrawalInitiated event` now — the one line the capture stage
  writes on success, whose absence is the whole diagnosis.

- **The live relayer runbook** now provisions the required K=22 SRS,
  documents runtime `solc 0.8.19`, isolates the relayer cursor per mode,
  treats deploys as irreversible broadcasts and keeps production secrets
  outside Git. The deployment helper no longer writes a private key into
  tracked config, archives previous prover state instead of deleting it,
  and requires `CONFIRM_NEW_BRIDGE_DEPLOY=DEPLOY_NEW_CONTRACTS` before any
  broadcast.

#### Scripts and fixtures

- **`scripts/deploy_msig_and_mint.sh` works on Linux and emits a 0400 keys
  file.** The committed `python/bin/tvm-cli` was a macOS-arm64 binary that
  PATH injection made win over a working system install ("Exec format
  error"). It is no longer tracked, and tvm-cli is discovered by trying
  candidates until one answers `version` (`CLI_NAME` still overrides). The
  emitted keys file is mode 0400, which the very next documented step
  requires.

- **`scripts/deploy_msig_and_mint.py` quotes what it prints.** README Step
  2 is `eval "$(scripts/deploy_msig_and_mint.sh)"`, so every character on
  stdout becomes shell code: `WITHDRAW_FROM_KEYS` derives from
  `BRIDGE_WORK_DIR`, so a path with a space produced a broken `export` and
  one containing `;` or `$(…)` executed. The path is `shlex.quote`d, and
  the address is refused unless it is `<64-hex>::<64-hex>`. The Python
  helpers also no longer build `cd {dir} && {cmd}` for `shell=True`; they
  pass `cwd=`, which hands the path to the kernel rather than to a parser.

- **Importing the Python helpers no longer runs `tvm-cli`.**
  `helper/common.py` resolved the binary at import and ran
  `tvm-cli version` through a shell with no timeout, so a candidate that
  blocks hung anything that merely imported the module. Resolution is lazy,
  cached and bounded by a five-second timeout with stdin closed, and its
  banner goes to stderr — it used to go to stdout, straight into the `eval`
  above.

- **The fixture's `tvm-cli` resolver fails where it decides.** When every
  candidate failed its probe it returned the first one anyway, so the
  deploy started and the failure arrived later as "Exec format error" from
  a command the operator never chose; with nothing on `PATH` it returned a
  path that does not exist in this repository. It raises now, listing every
  candidate. `scripts/check_fixture_prereqs.sh` picks the same one: it used
  `command -v`, which answers with the first match only, and therefore
  refused the exact arrangement the fixture supports.

- **`scripts/check_voucher_abi_consistency.py`'s default `--compiled` path
  exists.** It pointed at a nonexistent directory.

- **The CI alternate-keyset guard can fire.** `git ls-tree` ran after a
  `cd` into `crates/bridge-prover-libraries` and asked for that path again,
  so it always answered empty: setting `BRIDGE_ALT_KEYS_REF` failed the job
  every run while blaming the operator's ref, and the three regressions
  never ran.

- **`scripts/live_smoke.sh` forwards its arguments.** It `exec`ed the CLI
  without `"$@"`, so `live_smoke.sh --allow-retry` ran without the flag and
  produced a perfectly plausible refusal. Extras are echoed as
  `extra args:` before the run.

- **`bridge-prover-lib`'s test suite stops reporting a moving number.**
  Four tests in `paths::tests` mutate the process-wide environment behind a
  guard that restored but did not serialise, and a fifth reads what they
  write; measured at 7 failures in 40 runs before, 0 in 40 after. Expect
  **`108 passed; 2 failed; 16 ignored`** — the two always being
  `keys::common::tests::load_srs_downsizes_*`, which need a
  `params/kzg_bn254_17.srs` this repository does not ship. Any other number
  is a real regression. None of this was visible in CI: every
  `-p bridge-prover-lib` invocation is filtered to `keys::`, and no fmt or
  clippy job covers the crate. **Until a fmt job lands, do not run
  `cargo fmt` against it** — it is 347 hunks from rustfmt's output at HEAD.

#### Elsewhere

- **`aggregate-proof` receives an absolute `--inner-snark` path.** The
  subprocess is spawned with `current_dir = aggregator_dir`, so a relative
  snark path — which the default `--snark-dir=./shplonk-snark` produces —
  resolved against the wrong CWD and the subprocess exited with `No such
  file or directory`.

- **The state record drops its unused `proof_json_path` field.** It was
  written as `null` on every record and read by nothing. `--prover-out-dir`
  still writes `<dir>/proof_event_<seq>.json`; what it never did was put
  that path on the record. Records stay compatible in both directions, so a
  rollback mid-withdrawal is unaffected.

- **The burn stage no longer invents a success.** A transaction carrying
  neither `aborted` nor `compute.exit_code` was read as "fine", and an
  empty transaction id was left-padded into `0x000…0` and reported as the
  burn's hash — the first wrote a durable `burned` status after a
  possibly-reverted call, the second produced a hash matching nothing in
  the event query, forever. Both are exit 10 now. A short id is also
  lowercased, since the event query is byte-exact and an upper-case one
  timed out five minutes after the money moved. This logic is now its own
  function with tests, where previously nothing in the suite could reach
  it.

- **On-AN ABI artifacts realigned to shellnet.** Dropped stale
  `anWorkchain int8` from `confirmDeposit` inputs and the `DepositFinalized`
  event in both runtime copies of `USDCBridge.abi.json`; rewrote
  `DepositVoucher.abi.json`'s constructor to the 5-arg `(depositId,
  contractAddr, dappId, amount, anAccount)` schema. Withdraw runtime paths
  were already correct — no calldata change.

- **GraphQL BK-update range queries** cap their open-ended upper bound at
  the schema's signed 64-bit `Int` maximum instead of serializing
  `u64::MAX`, which live servers reject during integer coercion.

- **L2 warm-resume startup** compares the immutable genesis anchor at
  `anchor_level - 1`; a valid level-2 state no longer fails drift
  validation after a clean restart.

### Removed

- **`relayer daemon-prover` subcommand deleted.** The legacy file-based
  standalone verifyBlock daemon (reads `proof_<seqno>.json` bundles
  from `PROVER_PROOFS_DIR`, submits `verifyBlock`) is superseded by
  `daemon-bridge` (file-based, both legs on one EOA) and `daemon-live`
  (in-process, GraphQL-driven, bundle-only). No active systemd unit,
  runbook, CI job, or E2E test invoked `daemon-prover` — the last
  reference was an "example manual/one-off invocation" in
  `AGENTS.md` which is also removed. Operators who need the standalone
  verifyBlock leg can still use `submit-verify-block` (one-shot) or
  `daemon-bridge` (long-running).
- `scripts/ursus/USDCBridge.abi.json` and
  `crates/bridge-prover-libraries/python/contracts/README.md` — unreferenced
  ABI mirror and its documentation. Systemd/env templates under
  `scripts/ursus/` retained.
- Fossil `.tvc` files under `python/contracts/`
  (`USDCBridge.tvc`, `DepositVoucher.tvc`); nothing loaded them.
- `crates/bridge-prover-libraries/python/bin/tvm-cli` and
  `crates/ackinacki-bridge/tvm-cli.conf.json` are no longer tracked;
  both are now gitignored. Supply `tvm-cli` on `PATH` or via `CLI_NAME`.

## [0.1.0] – 2026-06-11

Tagged at `0f7c635`. Changes up to this tag predate this changelog and are not
recorded here; use `git log` for that history.
