# `deposit-relayer` operator runbook

verified-against: `e529ad96ddc18b05df06b0658c91dfd5c30578fe` (PR base)
plus [PR #127](https://github.com/gosh-sh/bridge/pull/127) for queue, anchor
readiness, backoff, monitoring and the outstanding-deposit description in
section 1, and bridge-audit#139 (the relayer sends a receipt proof instead of
a Halo2 proof) throughout. After merge, replace this stamp with the merge commit. The rest of
section 1 and sections 5, 6 and 8 retain their original verification against
`6f5de05c5f21e9938fae00b99ec925e2b4e81087` rather than a fresh verification.

Sections 10 and 11 (the wallet path and the recovery mint) are checked against base commit
`78485861f965a23bca2ae3ccb2a11e94964f17ec` plus this change, pending a merge-commit stamp after merge:
`crates/deposit-relayer-daemon/src/`, `crates/deposit-receipt/src/lib.rs` and
`contracts/an/exchange/eccBridge.sol`.

"Anchoring a block by hand" in section 4 is checked against base commit
`7e5a4d39b9a3b227e660d16e57639101a80860d8` plus this change, pending a merge-commit stamp after merge:
`scripts/deposit_anchor_params.py` and `setAcceptedBlockHash` in `contracts/an/exchange/eccBridge.sol`.

covers: `crates/deposit-relayer-daemon/src/`, `scripts/deposit_anchor_params.py`, `scripts/ursus/deposit-relayer.{service,env.example}`, `crates/deposit-receipt/src/lib.rs`, `contracts/an/exchange/eccBridge.sol`, `docker/compose.wallet.yaml`

How to run the EVM → Acki Nacki deposit relayer so that it does not get stuck, does not
skip anyone, and gets back on its feet after a crash, a redeploy or a lost host. It
answers audit questions QC-OFF-01, -02, -08 and -11. Claims cite the symbol that
implements them; where a statement is a recommendation rather than a property of the
code, it says so.

## 1. What the daemon owns, and what it does not

The daemon watches `AckiNackiBridge` on Ethereum for `Deposit` events. For each one it
reads the deposit block's header and the receipts of that block from the Ethereum RPC,
builds the Merkle proof of the deposit transaction's receipt, and calls
`finalizeDeposit(chainId, header, txIndex, receiptProof, logIndex)` on the AN-side
bridge (`witness::ReceiptWitnessBuilder`, `deposit_receipt::fetch`). The bridge checks
the header against its accepted blocks, walks the proof, reads the `Deposit` log out of
the receipt itself and deploys the deposit's `DepositVoucher`. The voucher mints the
USDC to the recipient through `confirmDeposit`. There is no prover: building the proof
takes a few RPC calls and no noticeable memory.

The bridge checks the receipt before it accepts the message, and an external message may spend
500 000 gas before that. A deposit whose check costs more (roughly 126 to 149 ERC-20 transfers
before the `Deposit` in its receipt, §10) is finalized by a message from the operator's wallet,
which pays for it. One that costs more than a transaction may spend (10 000 000 gas), or whose
message is longer than a node takes, cannot be finalized by any message (`unprovable`, §4).
`deposit-relayer` is built from source (`cargo build --release --bin deposit-relayer` in
`crates/deposit-relayer-daemon`, or the `bridge-deposit-relayer` image); it is not a release
download.

- **Source of truth: the `DepositVoucher` on AN.** A deposit is finalized exactly when
  its voucher exists. The voucher's address is derived from `(depositId, source
  contract, chainId)` and the voucher code the bridge carries
  (`voucher::voucher_account_id`). A second `finalizeDeposit` for the
  same deposit fails in the voucher constructor with exit 51, so no deposit can be minted
  twice, whoever submits it (`submitter::classify_exit`).
- **`state.json` is a cache plus a to-do list** (`state::RelayerState`). It holds the
  high-water mark (`last_processed_deposit_id`), unfinished ids waiting for
  anchors, pending submissions or retries (`outstanding_deposits`), and the
  log-scan cursor (`scan_done_through_block`), all of
  which can be rebuilt from the chain. It also holds `parked_deposit_ids`, which
  nothing else records. **Losing the file loses that list, and on failover without a
  copy also loses every outstanding id below the new `START_DEPOSIT_ID`.** The wallet path
  (§10) adds `wallet_deposit_ids`, `wallet_attempts` and `wallet_send_times_unix`: the deposits
  waiting for a wallet, the sends from the wallet whose outcome is not settled, and when each
  send in the last 24 hours was made. A file written by the previous relayer loads as it is.
  **Do not go back to the previous relayer while `wallet_attempts` or `wallet_deposit_ids` hold
  anything:** it drops these fields on its next save, and a send in flight is forgotten.
  **After the upgrade,** `unprovable_deposit_ids` may hold deposits the previous relayer set aside only
  because their check was over the 500 000 gas credit. The relayer never revisits that list. Finish those by
  hand: `prove-one`, then `finalize-one`, with `--an-wallet` and `--an-wallet-keys` for one whose witness needs
  a wallet (§10).
- **USDC never leaves Ethereum because of the relayer.** If the daemon is down, deposits
  wait; nobody loses funds, and they are delivered once a relayer runs again.

## 2. Setup that avoids the known problems

Use separate unprivileged keys for `AN_KEYS_PATH` and the optional wallet custodian.
Both `daemon` and `finalize-one` check the signing keys they load against
`eccBridge.getOwnerPubkey()` and `getConfig().ownerPubkey` on every light client
returned by `getLightClient` for Ethereum mainnet (1), Sepolia (11155111), Hoodi
(560048) and the configured L2 parent, even for deposits on another network.
The daemon checks at startup and again before preparing each deposit for submission.
A wallet message that expires before sending gets a fresh check before the
replacement signature. This also covers a client deployed after startup. A missing or malformed getter response
or a zero owner key blocks submission. A matching owner key stops the daemon.
A node that cannot read an account now (no state, a bare 404, no answer) is asked twice more within
three seconds. An account missing from its thread's finalized state, which a just-deployed light client
can be, blocks submission the same way and does not stop the daemon at startup. With `--an-wallet` the
daemon still reads the wallet at startup and exits if the node cannot; its supervisor restarts it. The
check's error names the account, with its chain for a light client, the address, the thread and the
height. The daemon stops once the bridge or a light client it registers is still missing after its
thread has moved 1,000 blocks on over at least five minutes, or after 10 minutes when the node reports
no height; the error names the address, the thread and the height. `finalize-one` fails on the first
such error. `deposit_relayer_account_unreadable_since_timestamp_seconds` holds the Unix time since
which such an account has not been readable, 0 while all are; after 10 minutes this is also logged as
an error, every 10 minutes.

If a light client has a zero owner key or its account is unreadable, use the
chain ID and address in the error to check `getLightClient` and `getConfig` on
a second, current node. Wait for in-flight messages and rule out node lag.
If deployment failed and the account is absent or uninitialized, the bridge
owner can repeat `deployLightClient` with the intended nonzero public key and
verified bootstrap committee and period. The same client code and chain ID
give the same address. Verify the chain, owner and committee before restarting
a stopped daemon. See [deployment recovery](../../../docker/README.md#recover-an-incomplete-light-client-deployment).

| Setting | Value | Why |
|---|---|---|
| Daemons per AN bridge | **exactly one** | `StateLock` (an advisory `flock` on `<state>.lock`) only stops a second daemon on the *same host and file*. Two hosts with the same keys would both submit every deposit. The vouchers keep that safe, but the bridge pays gas twice and the two senders compete. |
| `DEPOSIT_RELAYER_STATE_DIR`, `DEPOSIT_RELAYER_LOG_DIR` | two absolute directories on persistent disk (`--state-dir`, `--log-dir`; bridge-audit#132) | The state directory holds `deposit-relayer-state.json`, its lock and the temporary file of its atomic write; the log directory the daemon's own log (a file per day, beside stdout). Nothing goes to the system temp directory or `$HOME`. `--work-dir` / `DEPOSIT_RELAYER_WORK_DIR` are gone with the prover; remove them from the command line. |
| State file backup | copy it every few minutes, with the keys | The file is replaced atomically (temp file, `fsync`, `rename`, in `RelayerState::save`), so a plain `cp` always reads a complete file. The copy is what keeps `parked_deposit_ids` if the host dies. |
| bridge ABI | built into the binary (`crates/ackinacki-bridge/abi/USDCBridge.abi.json` at build time) | No ABI file is read (bridge-audit#132); a daemon built from a commit whose ABI lacks a getter the contract has is upgraded, not reconfigured. |
| `RPC_URL` | an endpoint that serves `eth_getLogs`, `eth_getTransactionReceipt`, `eth_getBlockByHash` and **`eth_getBlockReceipts`** for at least the last 7 days, 30 preferred, and `eth_getLogs` back to `FROM_BLOCK` while `state.json` has no cursor | The scan finds a deposit with `eth_getLogs`; the receipt proof needs the receipt of every transaction in the deposit's block, read in one `eth_getBlockReceipts` call. A node without that method fails every deposit as `proof_failed`. A node that keeps ~10 000 blocks, as some public endpoints do, drops receipts after about a day on Ethereum and within an hour on Arbitrum; a deposit older than that cannot be finalized through it. The margin is what lets the relayer catch up after a stall. |
| `FROM_BLOCK` / `BRIDGE_DEPLOY_BLOCK` | at or just below the oldest deposit still to deliver | The log scan starts here until `state.json` has a cursor. If it is above an undelivered deposit, every tick fails, naming the blocks it scanned (`EthLogSource::fetch`). |
| `START_DEPOSIT_ID` | first deposit not yet finalized on the current AN bridge | Used only while `state.json` has no progress. A too-low id is only a cheap re-check when `FROM_BLOCK` still covers that deposit (the voucher is active, so it is not submitted again). If `FROM_BLOCK` is above it — the row above, "just below the oldest still to deliver" — `fetch` finds no log and every tick fails; raise `START_DEPOSIT_ID` or lower `FROM_BLOCK`. |
| `SKIP_AFTER_ATTEMPTS` | **recommendation:** a value that takes a few hours of backoff to reach (for example 64) | 0 (the default) never parks: a broken deposit stays in `outstanding_deposits` and later ids still go through. That queue also contains normal anchor waits; monitor failed attempts and prolonged waits as described in §7. |
| `--backoff-initial-secs` / `-max-secs` / `-multiplier` | defaults 5 / 120 / 2 | A zero initial delay or a multiplier of 0 is rejected at start-up (`BackoffConfig::validate`); either would busy-loop. |
| `AN_WALLET`, `AN_WALLET_KEYS` | optional, both or neither: the wallet's `dapp_id::account_id` and the path of its custodian's keys file | The operator's wallet for deposits an external message cannot carry (§10). Checked at start: the daemon exits with the reason if the wallet is not active, is not an `UpdateCustodianMultisigWallet` 1.x or `UpdateCustodianMultisigWallet_v2` 2.x or has other than one custodian, or if the key is not the custodian's. Without them such a deposit waits in `wallet_deposit_ids`. `--dry-run` ignores them, with a warning. |
| `WALLET_MAX_SENDS_PER_DAY` | default 20; `0` turns sending off; the wallet is still checked at start | At most this many sends from the wallet in any 24 hours, and at most 2 per deposit (§10). |
| `DEPOSIT_RELAYER_METRICS_ADDR` | loopback or a monitoring-only interface | Prometheus `GET /metrics`; alerts in §7. |
| systemd | `Restart=on-failure`, `TimeoutStopSec=180`, `KillMode=mixed` (as in `scripts/ursus/deposit-relayer.service`) | Shutdown is checked only between ticks; a tick waits up to 60 s for the AN confirmation. |
| GraphQL endpoint | HTTPS, on a node that also serves `/v2/messages` | A gateway that only answers `/graphql` cannot submit. Plain HTTP needs `--allow-insecure-graphql`. |

## 3. The queue: new work, outstanding retries, parking (QC-OFF-01)

The daemon alternates new work with ready outstanding retries, so continuous
arrivals do not hold older deposits indefinitely and a stuck retry does not
block new deposits. `next_target` walks `last_processed + 1`, skipping parked,
unprovable (cannot be finalized from the receipt, §4) and outstanding ids (`RelayerState::next_target_at`). When that walk
has nothing new to fetch, one ready outstanding id is retried on the same tick.
Retries rotate through finite rounds; new entries join the next round instead
of extending the current round indefinitely. After restart, an existing ready
outstanding deposit gets the first turn. Retries still honor per-id backoff
(`--outstanding-backoff-secs` / `OUTSTANDING_BACKOFF_SECS`, default
2 s, doubled each *failed* attempt up to 64×). A pending submit does not increment
`attempts`, so it stays at the base delay until a receipt-proof failure or an AN
rejection.
Anchor waits also increase their per-id delay with age: the larger of the
existing failure backoff and `min(wait_age_seconds / 4, 60)` seconds, where
age starts at `anchor_wait_started_unix`. Thus an old uncovered block does
not cause an anchor getter, voucher lookup and state write on every daemon
tick. `OUTSTANDING_BACKOFF_SECS=0` disables per-id delays. These deadlines
survive restarts and do not delay fresh deposits behind older waits.
A retry uses the cached event when available, otherwise the stored Deposit
tx's receipt (or its block), so the log-scan cursor can keep moving with later
deposits. An outstanding id that has no stored log — a `state.json`
written by an earlier relayer that only recorded `attempts_since_progress` — is
scanned from the `scan_done_through_block` that file had on load, plus one,
with a fallback to `--from-block` if that snapshot was already past the deposit.

A stuck deposit no longer holds every later user. What gets the stuck one moving:

1. **On its own**, a transient failure (RPC blip, a node missing the block's receipts) is
   retried with that
   per-id backoff on retry turns. A pending submit is retried at the base delay (it
   does not count as an attempt). A retry with a stored tx uses the cached
   event or receipt and makes no `eth_getLogs` walk from the shared cursor.
2. **With `--skip-after-attempts N`**, after N consecutive *failed* attempts (a
   receipt-proof failure or a rejection by AN) the deposit is **parked**. It is appended to
   `parked_deposit_ids`, dropped from outstanding, and the log shows `daemon: deposit
   parked; run finalize-one manually`. Anchor waits, pending submits (§4) and
   "deposit not made yet" do not count toward N. Pending still goes into
   `outstanding_deposits` with backoff, so
   a paused lane does not hold later ids and does not walk those ids toward parking. A send from the
   operator's wallet that the wallet refused counts too, but its message may still run until it expires:
   such a deposit is parked only once the message is past running and its voucher, read first, shows no
   credit (§10).
3. **By hand**, finish a parked deposit:

   ```bash
   deposit-relayer prove-one --rpc-url "$RPC_URL" --bridge-address "$BRIDGE_ADDRESS" \
     --deposit-id <N> --from-block <block at or below the deposit> \
     --out-dir ./bundle-<N>                                  # writes ./bundle-<N>/witness.json
   deposit-relayer finalize-one --bundle-dir ./bundle-<N>   # AN_* settings from the env file
   ```

   `--tx-hash` with `--log-index` (the position of the log inside the transaction's
   receipt) skips the log scan. A deposit that needs a wallet (§10) is finished the same way,
   with `finalize-one --an-wallet <dapp_id::account_id> --an-wallet-keys <keys.json>`, which
   needs no `--an-keys-path` and `--an-sender`; `prove-one` prints the value the wallet attaches. Fix the cause first (table in §5); a deposit AN rejected
   will be rejected again. Then `finalize-one` exits 0 and says the deposit is credited, or
   exits non-zero with the reason (§10). `witness.json` is the block header and receipt proof; it does not go
   stale, but it only finalizes once the AN bridge has accepted that block. Neither command takes the
   state lock, so the daemon can keep running.
4. **Clear the entry.** The daemon never removes ids from `parked_deposit_ids`, and the
   `deposit_relayer_parked_deposits` gauge counts them. Stop the daemon, delete the
   finished ids from the file, then start it again. An edit made while the daemon runs
   is overwritten by its next save.

## 4. Pending, timeouts and backoff (QC-OFF-11)

Each tick ends in one outcome (`relayer::TickOutcome`). Progress or the first
observed wait for a deposit's anchor resets the daemon delay to
`--backoff-initial-secs`, including after idle polls or errors. Repeat anchor
waits reset idle backoff only when no failure backoff is active. After a tick
error, receipt-proof failure or AN rejection, repeat waits preserve the current delay;
further failures increase it up to `--backoff-max-secs`. Progress or a newly
observed wait clears that failure streak (`Relayer::run_until_shutdown`).
Thus a permanently uncovered block cannot repeatedly cancel backoff for a
failing forward RPC, while healthy anchor polling stays at the initial daemon
interval. Per-deposit retry deadlines and age-based delays (§3) still apply.

| Outcome | Meaning | Automatic handling | Counts toward parking |
|---|---|---|---|
| `finalized`, `already_finalized` | voucher deployed / already there | next deposit | resets the count |
| `not_yet_available` | deposit not made, or not `--confirmations` deep | wait | no |
| `waiting_for_anchor` | the confirmed deposit's block is not yet accepted by the AN bridge | save the log reference; a first wait resets daemon delay, repeat waits preserve failure backoff and otherwise reset idle delay; honor per-id retry deadlines; nothing is built or broadcast, later ids remain runnable | **no** |
| `an_pending` | the deposit can be retried, including when a message expires before sending, the send response is lost or confirmation is still missing | outstanding with backoff, no extra attempt. Ready retries alternate with new work. On the next retry the voucher pre-check (`AnSubmitter::is_finalized`) answers before anything is sent again | **no** |
| `proof_failed` | building the receipt proof failed: an RPC error, a node that does not serve `eth_getBlockReceipts` or no longer has the block, receipts that do not rebuild the block's `receiptsRoot`, or a deposit that moved to another block; or the `finalizeDeposit` message could not be encoded to be measured (nothing was sent) | retried | yes |
| `an_rejected` | AN refused the deposit (exit code in the log) | retried with a freshly built proof | yes |
| `unprovable` | the deposit cannot be finalized by any message: the transaction failed, the log is not a `Deposit` in the one shape the AN bridge reads (3 topics, 4 data words), the transaction or log index is over 65535, the AN bridge's check of the receipt takes more gas than one transaction may spend (`deposit_receipt::AN_TX_GAS_LIMIT`, 10 000 000), or the message is longer than one request to a node takes (`MAX_MESSAGE_BASE64`, 64 916 base64 characters: a node's 64 KiB request less the fields tvm-sdk sends beside the message; about 260 ERC-20 transfers of 157 bytes by calculation), judged first by the header and proof alone (`DepositWitness::check_payload_size`: over 48 687 bytes no message can carry them), before anything is encoded | recorded in `unprovable_deposit_ids` and skipped at once; nothing is sent. For a deposit over one transaction's gas or too long for one request no command helps, and **no mint is made for it**: its voucher is unspent, and a message that later gets through would credit it a second time (§11). An entry written by the previous relayer for the 500 000 gas credit alone is different: finish it by hand with `prove-one` and `finalize-one`, with `--an-wallet` when the witness needs a wallet (§10) | no |
| `wallet_needed` | the deposit's check costs more than the 500 000 gas of an external message, and no wallet is set or sending is off (`WALLET_MAX_SENDS_PER_DAY=0`); a deposit whose message is too long for any request is `unprovable` instead, wallet or not | recorded in `wallet_deposit_ids` and the cursor moves on; a start with a wallet queues it again (§10) | no |
| `wallet_waiting` | a deposit on the wallet path was not sent in this tick: the daily cap is reached, the wallet is short of funds, the wallet cannot send the call or the bridge runs nothing (logged as an error, §10), a send is not settled, the next send after one that never ran waits, its voucher exists and the callback is not found yet, its voucher was released and is not gone yet, or a read it needs failed | retried after the deposit's own delay, no sooner than its wait in §10; not a failure | no |
| `needs_owner` | a deposit on the wallet path: its voucher exists and its callback failed, so nothing was minted and no new `finalizeDeposit` can mint. A deposit an external message carries ends otherwise: each retry sends its `finalizeDeposit` again, meets the existing voucher and ends `an_rejected` ("confirmDeposit failed …", naming `contracts/an/README.md`, *An aborted confirmation*), counted, until the deposit is `skipped`. That text carries no payout details; `finalize-one` on the deposit sends nothing and prints them for the owner | recorded in `parked_deposit_ids`; the log carries the text for the bridge owner (§11). `finalize-one` cannot help | resets the count |
| `skipped` | parked after N failures, or after two sends from the wallet that ended without a credit | next deposit; manual finish (§3) | resets the count |
| `error` | the tick itself failed (RPC down, state file unwritable) | retried with backoff | no |

`an_pending` also covers temporary bridge and message refusals:

- `finalizeDeposit` was not confirmed within the fixed 60-second confirm timeout
  (`AnSubmitConfig::confirm_timeout_secs`; no CLI flag);
- it exited 0, but its voucher deploy and `confirmDeposit` were not both visible within
  that time (`AnInterfaceSubmitter::settle`);
- the lane is paused, `ERR_PAUSED` (231), or source-chain capacity is full (235, from an AN bridge
  older than 1.19.0);
- the token is not registered for the source chain (241), or its deposits are closed on AN (243).
  Both clear once the owner calls `setBridgeToken`;
- an external message was already recorded or expired (400 / 402). Observe the
  voucher before retrying; this does not establish that its mint succeeded.

Before building the receipt proof, the daemon reads `isAcceptedBlockHash(chainId, blockHash)`
on its configured AN token bridge. `--confirmations` controls Ethereum log
discovery; it does not guarantee that the light-client relayer has delivered
the block's anchor. A `false` result is `waiting_for_anchor`, not an AN rejection.
A getter error or malformed response remains an `error` and does not allow
submission. An actual `finalizeDeposit` rejection is still
`an_rejected`; the readiness check does not suppress contract failures.

Waiting deposits keep `anchor_wait_started_unix` in their outstanding entry.
The first wait time survives retries and restarts and is cleared once the
anchor is observed (or the deposit is already finalized). Existing state files
without this optional field remain readable.

At the default `info` log level, the daemon logs the start of each anchor wait
once with `deposit_id`, `chain_id`, `block_number` and `block_hash`. It also
warns immediately by default, then at most once every 15 minutes per deposit.
`--anchor-wait-warn-after-secs` (`ANCHOR_WAIT_WARN_AFTER_SECS`, default `0`)
sets the warning delay from the first observed wait. Use a positive delay
only when block coverage is monitored separately and expected anchor delivery
latency is understood; missing anchors can need manual action. The optional
`anchor_wait_last_warned_unix` timestamp survives restarts; existing state
files without it remain readable.
The initial warning says the wait has started; later warnings distinguish
continued waiting from exceeding a configured delay. Expected anchor delivery
may still be in progress. Warnings identify the deposit before saving state,
so a write error does not hide the diagnostic. These warnings do not count
as failed attempts or park the deposit.
Inspect the light-client relayer and block coverage: some blocks can remain
uncovered rather than merely delayed (`docs/eth-light-client.md`, §3.4).
For an anchor wait nothing has been built yet: compare the logged `block_number`
and `block_hash` using `eth_getBlockByNumber` (hex block number, `false`) on
an independent RPC for the logged `chain_id`, and check the returned hash
matches. Confirm that manual admission is
needed, rather than normal delivery still being in progress, before the
anchor writer admits a missing hash: the owner by hand
([Anchoring a block by hand](#anchoring-a-block-by-hand)) while owner anchors are
enabled, otherwise the light client. The deposit daemon never
admits hashes itself.

For pending submissions, if the submit did land, the next tick sees the
voucher and moves on without submitting again. If it did not, a later tick
builds the proof and submits again once the anchor is present, and a duplicate
cannot mint. Pending submissions need no manual action unless the pending status
persists (alert in §7). If it does, check the AN endpoint and `isPaused()`
on the bridge.

### Anchoring a block by hand

While owner anchors are on for a chain, the bridge owner can admit a block with
`setAcceptedBlockHash(chainId, blockHash, true)`. The bridge does not check the block, and taking
the hash back does not undo a deposit already finalized against it. Admit a hash only when a node
the relayer does not control says the block is final:

- the block's number is not above the number of the node's `finalized` block, and
- the node has the same hash at that height.

| Source chain | What `finalized` means there | `--rpc` |
|---|---|---|
| Sepolia (11155111); Ethereum (1), for a parent block of Arbitrum One | the beacon chain finalized the block | optional |
| OP Mainnet (10), Base (8453), Arbitrum One (42161) | the batch that carries the block is published on Ethereum and final there | optional |
| World Chain (480), Mantle (5000), Blast (81457) | the same | required |
| Arbitrum Sepolia (421614) | the batch that carries the block is published on Sepolia and final there | optional |

No number of blocks behind the head replaces the rule: 64 blocks are 16 seconds on Arbitrum One
and two minutes on Base. Expect to wait 13 to 25 minutes after the deposit: in a few readings on
2026-12-21 `finalized` was 13 to 23 minutes behind the head, depending on the chain and the moment.
Blast was not measured: its public nodes gave no answer.

`scripts/deposit_anchor_params.py` checks the rule and prints the arguments of the call:

```bash
scripts/deposit_anchor_params.py --chain-id <chainId> --block-hash 0x<blockHash> [--rpc <url>]
```

It also takes `witness.json` files. For a block that does not pass it prints `REJECT` with the
reason instead of the arguments, and exits 1; for a block that is not final yet, run it again
later. Without `--rpc` it asks a public node, where it has one for the chain; `RPC_URL` is not
read. A node that does not serve `finalized` is refused: use another. `--no-verify` prints the
arguments of a block nobody checked, marked `UNCHECKED`: do not send them.

## 5. Rejections: what the exit code tells you

The daemon logs the decoded reason (`submitter::describe_exit_code`,
`describe_voucher_exit`). Exit codes that point at bridge configuration hit every
deposit, so parking will not help; fix the setting, and parked deposits then finish with
`finalize-one`.

| Exit | Where | Cause | Fix |
|---|---|---|---|
| 222 `ERR_UNSUPPORTED_SRC_CHAIN` | `finalizeDeposit` | `(chainId, source contract)` not allowlisted | owner: `setTrustedL1Bridge(chainId, l1Bridge, true)`. If that exits with 228, `l1Bridge` is trusted under another chain (`getTrustedL1BridgeChain`): when that trust is right, the deposit came from a contract at the same address on another chain and is not finalized while the trust stands (the EVM bridge has no refund); revoke it only if it was set by mistake |
| 224 `ERR_UNKNOWN_BLOCK` | `finalizeDeposit` | the deposit's block hash is not an accepted anchor | the chain's anchor writer admits it: `setAcceptedBlockHash` while owner anchors are on for that chain, once `scripts/deposit_anchor_params.py` says the block is final ([Anchoring a block by hand](#anchoring-a-block-by-hand)), the light client for Ethereum, the Arbitrum block verifier (`eth-lc-relayer arbitrum-anchors`) for Arbitrum |
| 204 / 230 | `finalizeDeposit` | zero amount / zero recipient was proven | genuinely bad deposit; leave it parked |
| 214 `ERR_OVERFLOW` | `finalizeDeposit` | the proven amount does not fit a uint64 | genuinely bad deposit; leave it parked |
| 244 `ERR_NOT_DEPOSIT_LOG` | `finalizeDeposit` | the log at `logIndex` of the proven receipt is not a `Deposit` with 3 topics and 4 data words | the EVM bridge emitting it is not the one this AN bridge reads; the relayer refuses such a log itself, so this points at a relayer bug or a mismatched deployment |
| 300–303, 305 (`EthTrieFast`; 300 and 301 also from reading the header, `EthTrie`) | `finalizeDeposit` | the receipt proof does not lead from the header's `receiptsRoot` to the receipt at `txIndex` (300 short, 301 malformed RLP, 302 node hash, 303 path, 305 no receipt at that index) | retried with a freshly built proof; if it keeps failing, the RPC serves receipts that are not the block's: point `RPC_URL` at another node |
| 304 `ERR_INLINE` (`EthTrieFast`) | `finalizeDeposit` | the block's receipt trie has a node under 32 bytes, which the bridge cannot walk | cannot be finalized by the relayer; contact the operator |
| 307 `ERR_NO_LOG` (`EthTrieFast`) | `finalizeDeposit` | the proven receipt has no log at `logIndex` | `logIndex` counts within the receipt, not the block; the relayer computes it from the receipt, so this points at a relayer bug |
| 308 `ERR_RECEIPT_STATUS` (`EthTrieFast`) | `finalizeDeposit` | the deposit transaction failed on the source chain | no deposit was made; the relayer refuses a failed transaction itself (`unprovable`) |
| 234 `ERR_TRANSFER_TOO_LARGE` | `finalizeDeposit` | AN bridge before 1.19.0 only: the proven amount exceeds its per-transfer cap | contact the operator; from 1.19.0 there is no per-transfer cap and 234 is not raised |
| 235 `ERR_TVL_CAP` | `finalizeDeposit` | chain capacity is full (AN bridge before 1.19.0; from 1.19.0 the EVM bridge bounds it) | retried without counting a failed attempt; wait for withdrawals |
| 236 `ERR_CHAIN_BALANCE_EXCEEDED` | `finalizeDeposit` | a NACKL deposit above the NACKL locked for its chain | retried without counting a failed attempt; wait for NACKL withdrawals to that chain |
| 400 / 402 | message header | identical recorded message / expired message | pending; observe the voucher before retrying |
| 231 `ERR_PAUSED` | `finalizeDeposit` | the lane is paused | pending until `setPaused(false)` |
| 401 | message header | expiry is at least five minutes ahead of block time | use the matching client and check clock synchronization; this build caps finalization expiry at 240 seconds |
| 9 | voucher deploy | the bridge's `_depositVoucherCode` predates the voucher ABI (the 2026-07-02 outage) | recompile and redeploy the bridge and voucher as a pair |
| 51 | voucher deploy | the deposit's voucher exists: its callback decides | paid: `already_finalized`; released: pending, sent again once the voucher is gone; failed: `an_rejected` until parked (the `needs_owner` row) |
| `DepositRefused` | voucher confirmation | the bridge could not pay the deposit when its voucher confirmed it (236 or 241) and released the voucher | pending; `finalizeDeposit` is sent again on a later attempt |
| aborted | voucher confirmation | the bridge transaction that ran the confirmation aborted: the voucher is spent and nothing was paid. A bridge in working order pays or refuses, so the bridge or the network is misconfigured | rejected; fix the cause and settle the deposit as `contracts/an/README.md`, *An aborted confirmation*, describes |

Settings 222 and 224 do not survive an AN bridge code upgrade. Configure trusted
sources and anchors before admitting deposits, but do not blindly restore an
old source after voucher-code rotation. Follow the [mainnet first-release and
later source-cutover procedures](../../../contracts/an/README.md#upgrading-the-bridge).
Mainnet currently runs Exchange only: no mainnet voucher update is performed
before release; install the reviewed bridge/voucher/CLI set at first release.
An empty `userCell` keeps old voucher code and cannot install the new `pay` path.

## 6. `state.json` across redeploys (QC-OFF-08)

The file is stamped with the deployment it belongs to: EVM chain id and EVM bridge
address (`state::DeploymentIdentity`). Files written while the relayer took `AN_DAPP_ID`
also carry a `dapp_id`; it is ignored on load and dropped on the next save, so an existing
file keeps working. If a daemon starts with a different one,
it refuses with `state.json deployment mismatch`, so a cursor from one bridge cannot
silently skip another bridge's deposits.

`--force-state` accepts the mismatch by **starting the file over**. Progress, scan
cursor, parked ids, outstanding ids and `last_finalized_deposit_id` are discarded, the
old values are logged at `warn`, and the daemon begins at `--start-deposit-id`
(`RelayerState::ensure_deployment`). Checklist before using it:

1. Is this really a new deployment? A typo in `BRIDGE_ADDRESS` also mismatches. Fix the
   env instead.
2. Write down `parked_deposit_ids`, `wallet_deposit_ids`, the ids in `outstanding_deposits`
   and every entry of `wallet_attempts` from the old file. They are dropped, and each one still
   needs `finalize-one` against the bridge it belongs to. A message of a dropped
   `wallet_attempts` entry can still run until its `expire_unix`: do not send that deposit
   again before its `expire_unix` plus 60 seconds (`PAST_EXPIRY_SECS`), the wait the daemon
   keeps itself. `wallet_send_times_unix` is kept, so the daily cap still counts the
   sends of the last 24 hours.
3. Set `START_DEPOSIT_ID` (0 for a new EVM bridge) and `FROM_BLOCK` (its deploy block).
4. Keep a copy of the old file, then start once with `--force-state`, and remove the
   flag again. Leaving it on accepts the next mismatch without asking.

Other cases:

- **Crash between submit and save.** The next tick finds the voucher and records the
  deposit as `already_finalized`; nothing is submitted twice.
- **A corrupt or unreadable file** stops the daemon at start-up. Restore the backup. If
  there is none, deleting the file is safe apart from the parked and outstanding
  ids: the daemon restarts at `START_DEPOSIT_ID` and skips finalized deposits by
  their vouchers. An outstanding id below `START_DEPOSIT_ID` is never retried.
- **Two daemons on one file**: the second fails to take the lock and exits.

## 7. Monitoring

Suggested alert rules over the exported metrics (`metrics` module). The thresholds are
recommendations, not tested values.

| Condition | Meaning |
|---|---|
| `time() - deposit_relayer_last_tick_timestamp_seconds > 900` | daemon dead or hung (a tick takes seconds, at most about a minute while it waits for AN) |
| `deposit_relayer_unprovable_deposits > 0` | a deposit cannot be finalized from its receipt; its id is in `state.json` → `unprovable_deposit_ids` |
| `deposit_relayer_outstanding_deposits > 0` | deposits remain to retry, including normal anchor waits; inspect their outcome and age before treating this as a failure. `target_deposit_id` is the forward id on an idle relayer, so `deposit_counter - target` stays 0 while outstanding ids sit below it |
| `deposit_relayer_waiting_for_anchor > 0` | at least one block anchor is missing; the default warning identifies the deposit and block immediately. Notify the operator promptly if block coverage can require manual admission. For separately monitored automatic coverage, use an age budget based on expected delivery latency with `time() - deposit_relayer_oldest_anchor_wait_timestamp_seconds`; a fixed hour is not a universal grace period. The timestamp is 0 when no deposit is waiting and survives restarts |
| `deposit_relayer_eth_deposit_counter - deposit_relayer_target_deposit_id > 0` and `time() - deposit_relayer_last_finalized_timestamp_seconds > 3600` | new deposits are waiting at the high-water mark and none was delivered for an hour |
| `deposit_relayer_attempts_since_progress >= 3` | the last failed outstanding id's attempt count; it resets when *any* later id finalizes, so it is not a stuck-queue signal on its own |
| `deposit_relayer_parked_deposits > 0` | manual finish needed (§3), or the bridge owner (§11) when the log says the voucher's callback failed |
| `deposit_relayer_wallet_deposits > 0` | deposits wait for a wallet: set `AN_WALLET` and restart, or finish them by hand (§10) |
| `deposit_relayer_wallet_attempts_open > 0` for longer than 120 s (a wallet message's lifetime) plus 60 s plus the index's delay, a few minutes in all | a send from the wallet is not settled and nothing new is sent for that deposit; each retry of that deposit warns with the message id, the wallet and the age (§10) |
| `increase(deposit_relayer_wallet_sends_total[24h])` close to `WALLET_MAX_SENDS_PER_DAY` | the wallet is sending at its cap; each send counts against it, and those that ran were paid for |
| `increase(deposit_relayer_ticks_total{outcome="an_pending"}[30m]) > 10` | AN slow, unreachable, or the lane paused |
| `increase(deposit_relayer_eth_get_logs_total{outcome="error"}[15m]) > 0` | the Ethereum RPC is refusing log queries |
| `deposit_relayer_account_unreadable_since_timestamp_seconds > 0` and `time() - deposit_relayer_account_unreadable_since_timestamp_seconds > 900` | the bridge or a light client it registers has not been readable for 15 minutes and nothing that needs it is signed (§2) |

`deposit_relayer_outstanding_deposits` does not count deposits waiting for a wallet; those are
`deposit_relayer_wallet_deposits`. `deposit_relayer_parked_deposits` counts the deposits parked after
`--skip-after-attempts` or two wallet sends, and those whose voucher's callback failed.

`deposit_relayer_last_finalized_deposit_id` is seeded from `state.json` on start and
only moves up. `deposit_relayer_target_deposit_id` shows the retried id during a
retry, then the forward id again. Use `deposit_relayer_outstanding_deposits` for the
stuck-id backlog.

## 8. When the primary is down (QC-OFF-02)

The daemon is a single point of liveness, not of safety: while it is down, deposits
wait. Nobody can lose funds or be paid twice.

**Recommendation:** a cold standby rather than a second live daemon. Prepare a host with
the same binary, env file and AN keys, and keep the service disabled. To fail over:

1. Make sure the primary is really stopped (`systemctl stop`, or the host powered off).
   The lock does not reach across hosts.
2. Copy the latest backup of `deposit-relayer-state.json` into the standby's `DEPOSIT_RELAYER_STATE_DIR`,
   including `outstanding_deposits`. If there is no backup, start without a file and
   set `START_DEPOSIT_ID` to the primary's last `target_deposit_id` **only if that
   file had no outstanding ids**. `target_deposit_id` is the forward id; every
   outstanding id below it is then never delivered, and nothing records it. If it is
   lower, keep `FROM_BLOCK` at or below that deposit — then the daemon only re-checks.
   A `FROM_BLOCK` above it makes every tick fail (`EthLogSource::fetch` finds no log).
3. Start the service and watch for `finalized` / `already_finalized` ticks.

A one-off `finalize-one` by another operator while the daemon runs is safe: the slower
submit gets exit 51 and is reported as already finalized.

No service-level targets are defined in the code. How quickly a dead daemon must be
replaced, and how long a parked deposit may wait, is a production decision for the
bridge operator.

## 9. Deposits from an Arbitrum chain: `arbitrum-anchors`

`daemon` finalizes a deposit only once its block is in the bridge's anchor set
(`isAcceptedBlockHash`). For a bridge on Arbitrum Sepolia or Arbitrum One,
`eth-lc-relayer arbitrum-anchors` puts it there: it calls
`ArbitrumBlockVerifier.proveBlock` on Acki Nacki
(`crates/eth-light-client-relayer/src/arbitrum.rs`). Build `eth-lc-relayer` with
`--features live-submit`. Run one per Arbitrum chain, next to that chain's `daemon`.

| Setting | Value | Why |
|---|---|---|
| `PARENT_RPC_URL` | Sepolia for Arbitrum Sepolia, Ethereum for Arbitrum One; must serve `eth_getBlockReceipts` | The assertion and its receipt are on the parent chain. Checked against the Arbitrum chain at start-up. |
| `ARBITRUM_RPC_URL` | any Arbitrum node, a public one included (`sepolia-rollup.arbitrum.io`, publicnode); `--arbitrum-log-span` within its `eth_getLogs` range | The head, the bridge's `depositCounter`, its `Deposit` logs, blocks and NodeInterface. The counter is read each tick, and the logs only when it moved. |
| `ARBITRUM_PROOF_RPC_URL` | a node that serves `eth_getProof` on blocks a few minutes old, such as an Alchemy key | Only `eth_getProof`, read when a batch lands past a deposit, 40–60 s after its last block. Public nodes keep about 128 blocks of state, half a minute on Arbitrum, and miss many batches; a missed batch waits for the next one. Unset, `ARBITRUM_RPC_URL` serves the proofs and has to keep that state. |
| `--bridge-address`, `--from-block` | `AckiNackiBridge` on the Arbitrum chain and its deploy block | Its `Deposit` logs are the blocks to anchor. Without a state file the relayer refuses to start without `--from-block`. |
| `AN_GRAPHQL_URL`, `AN_KEYS_PATH`, `AN_TOKEN_BRIDGE` | as for `daemon` | Use a key distinct from the bridge owner and all registered light-client owners, including the L2 parent. The bridge and verifier ABIs are built in; the verifier's address comes from the bridge (`getL2Verifier`), and the relayer refuses to start before `deployL2Verifier` or when the verifier's `getConfig()` names another chain, parent chain or rollup. |
| `ARBITRUM_ANCHORS_STATE_DIR`, `ARBITRUM_ANCHORS_WORK_DIR`, `ARBITRUM_ANCHORS_LOG_DIR` | three absolute directories on persistent disk (`--state-dir`, `--work-dir`, `--log-dir`) | The state directory holds `arbitrum-anchors-state.json`, backed up like the deposit relayer's: it keeps the proofs taken at batch time until their assertion lands, 30–60 min later, and they cannot be fetched again. The work directory stays empty (the command starts no prover); the log directory holds its own log. |
| `ARBITRUM_ANCHORS_METRICS_ADDR` | loopback or a monitoring-only interface (`--metrics-addr`); 9469 in `docker/compose.yaml` | Prometheus `GET /metrics`; unset, no metrics. The names are listed below. |

The proofs wait in the state file until the bridge accepts the parent-chain block
that holds the assertion. That is the parent chain's light client: run
`eth-lc-relayer` with `--submit-ancestry`, since an assertion is rarely in a
checkpoint block. While owner anchors are on, the owner can
[accept the block by hand](#anchoring-a-block-by-hand) instead.

A restart loses nothing that is in the state file. A batch that lands while the
relayer is down costs a delay: the next batch covers the same blocks, as long as
the deposit block is within the 393 168 blocks (about 27 hours) an Arbitrum
block's state remembers. A deposit block older than that is out of every later
batch's reach: the relayer logs it as an error and stops trying. Only the
owner's `setAcceptedBlockHash` can anchor it then, and only while owner anchors
are on. A fresh state file starts from the current
parent-chain block.

### Monitoring `arbitrum-anchors`

The metrics are `arbitrum_anchors_*`; every name, with its type and labels, is in the table
at the top of `crates/eth-light-client-relayer/src/arbitrum_metrics.rs`. What each round did
is counted under the name of its `TickReport` field (`new_deposit_blocks`, `batches_taken`,
`assertions_matched`, `assertions_missed`, `proofs_sent`, `proofs_failed`, `accepted`,
`spans_sent`, `spans_failed`, each with `_total`), a failed round's part included;
`arbitrum_anchors_waiting_for_parent` is a gauge. `arbitrum_anchors_rpc_requests_total`
counts every JSON-RPC request by endpoint (`rpc`), `method` and `outcome`: it shows what a
paid endpoint is asked for. Suggested alert rules; the thresholds are recommendations, not
tested values.

| Condition | Meaning |
|---|---|
| `up == 0` for the relayer's scrape target | the relayer is down or cannot be reached. Every rule below goes silent with it |
| `changes(arbitrum_anchors_start_timestamp_seconds[30m]) > 2` | the relayer keeps restarting |
| `time() - (arbitrum_anchors_last_successful_tick_timestamp_seconds or arbitrum_anchors_start_timestamp_seconds) > 600` | no round has ended without an error for 10 minutes (a round takes seconds, every 12): `--parent-rpc-url`, `--arbitrum-rpc-url` or Acki Nacki does not answer, or the relayer hangs. The `or` covers a relayer that has had no good round since it started |
| `sum(increase(arbitrum_anchors_rpc_requests_total{rpc="proof",outcome!="ok"}[30m])) > 3` | the proof endpoint fails `eth_getProof`: throttled, down, or no longer keeping the state of a block a minute old. The rounds still end `ok`; every batch is missed meanwhile and the deposit blocks wait |
| `arbitrum_anchors_oldest_pending_deposit_block > 0` and `arbitrum_anchors_arbitrum_head_block - arbitrum_anchors_oldest_pending_deposit_block > 43200` | the oldest waiting deposit block is about three hours old (four blocks a second): longer than a batch, an assertion and the light client take together. Its deposits wait too (`deposit_relayer_waiting_for_anchor`) |
| `arbitrum_anchors_oldest_pending_deposit_block > 0` and `arbitrum_anchors_arbitrum_head_block - arbitrum_anchors_oldest_pending_deposit_block > 300000` | that block is three quarters through the 393 168 blocks after which it can no longer be proven; past them only the owner's `setAcceptedBlockHash` anchors it |
| `increase(arbitrum_anchors_expired_deposit_blocks_total[1h]) > 0` | a deposit block was given up as too old: it needs the owner now |
| `increase(arbitrum_anchors_proofs_failed_total[1h]) > 3` or `increase(arbitrum_anchors_spans_failed_total[1h]) > 0` | Acki Nacki keeps refusing `proveBlock` or `submitAncestry` |
| `arbitrum_anchors_account_unreadable_since_timestamp_seconds > 0` and `time() - arbitrum_anchors_account_unreadable_since_timestamp_seconds > 900` | the bridge, the verifier or a light client the bridge registers has not been readable for 15 minutes and nothing that needs it is signed ([recovery](../../../docker/README.md#recover-an-incomplete-light-client-deployment)) |

When a deposit block waits too long, the gauges say where: `arbitrum_anchors_held_batch_ends`
and `arbitrum_anchors_ready_proofs` both at 0 mean no batch was taken (the proof endpoint),
`arbitrum_anchors_waiting_for_parent` above 0 that the proofs wait for the parent chain's
light client to accept the assertion's block (`eth-lc-relayer daemon`).
`arbitrum_anchors_assertions_missed_total` grows with every
assertion while no deposit block waits, which is the normal idle state. In
`arbitrum_anchors_rpc_requests_total`, `rpc_error` is any JSON-RPC error the node answered
with, a rate limit sent as one (HTTP 429 with an error object) included, and a reverted
`eth_call` is how the Arbitrum node says a block is in no batch yet; `transport_error` is a
request with no JSON-RPC answer. A series of it starts with its first request, which
`increase()` therefore does not see: the rule on the proof endpoint fires one failure later
after a start. An event counted before the first scrape after a start (a block given up by the
first batch seen) is in its counter when it is first read, and is no increase either.

`eth-lc-relayer arbitrum-vector --out <file>` writes one `proveBlock` vector from
the live chains, built the way `arbitrum-anchors` builds its calls, and sends
nothing. The bench (`scripts/l2-block-proof-bench`) and the local-network test take
that file.

## 10. Deposits that need the operator's wallet

The bridge checks a deposit's receipt before it accepts the message. An external message may spend
500 000 gas on that check (`AN_GAS_CREDIT`). A refused message costs nobody anything; the bridge pays for the
one it accepts. `deposit-relayer` and the
`deposit-receipt` library estimate the check from the proof (`DepositWitness::estimated_gas`:
`55 600 + 14 000` per proof node `+ 5` per byte of header and proof `+ 1 840` per `logIndex`), and the
estimate decides the way:

| Estimate | Way |
|---|---|
| up to 500 000 gas | an external message |
| over 500 000, up to 10 000 000 (`AN_TX_GAS_LIMIT`) | a message from the operator's wallet, which attaches `(gas + gas / 4) * 1 000` nano-shell and pays the fees on top |
| over 10 000 000, or a message over 64 916 base64 characters (for a header and proof over 48 687 bytes this is known before anything is encoded) | none: `unprovable` (§4) |

By the estimate, an external message carries a deposit with 149 ERC-20
transfers of 157 bytes before the `Deposit` in its receipt, or 126 when the deposit sits at the end of a
large block (a proof of 7 nodes). The size of the other logs decides, not only their number: receipts
with hundreds of very small logs go to the wallet earlier than their real cost requires, because the
estimate is deliberately high there. For the wallet path the binding limit is the message size: about 260
transfers of 157 bytes, calculated, not measured end to end. `ackinacki-bridge` has no wallet path: such a
deposit ends at its exit 35, and the operator finishes it.

**The wallet.** An `UpdateCustodianMultisigWallet` (1.x) or `UpdateCustodianMultisigWallet_v2` (2.x) with one
custodian; the daemon tells which by its `getVersion` and signs `sendTransaction` by that version's ABI (v2's
takes a `dapp_id`, v1's does not). Every send costs the value above plus fees. Fund a v1 wallet with a balance;
a v2 wallet also tops itself up from a SHELL reserve (its `minBalance` and `targetBalance`), which v1 cannot. Set `AN_WALLET` and `AN_WALLET_KEYS` (§2; with Docker, `docker/compose.wallet.yaml`
mounts the key file). The daemon checks the wallet before its first tick and exits with the reason if it
fails. A wallet that fails the check, or a key file that cannot be read, stops the whole daemon, not only the
wallet path, and it does so with `WALLET_MAX_SENDS_PER_DAY=0` too. To run without a wallet, unset both `AN_WALLET` and
`AN_WALLET_KEYS`; with Docker, also drop `compose.wallet.yaml` (from the `-f` options or from `COMPOSE_FILE`),
because it sets `AN_WALLET_KEYS`, and `AN_WALLET_KEYS` without `AN_WALLET` is refused. The deposit's own send is judged by a local run on the wallet's current state first; one that would fail
is not sent. A wallet too short for the value and the fees waits 60 seconds. A wallet that cannot run anything
(no code, frozen or deleted, suspended) or whose own code refuses the call (a key that is not its custodian's,
for example), and a bridge that runs nothing, wait 5 minutes and are logged as errors; none of them counts as
a failed attempt. A call whose cell tree is over the executor's limit, on the bridge or on the wallet, can
never go out, and the deposit is recorded as `unprovable`.

**Caps.** At most `WALLET_MAX_SENDS_PER_DAY` sends in any 24 hours (default 20), and at most 2 per deposit.
At the daily cap a deposit's voucher is read first (an existing one decides, as below), and a deposit with
no voucher is looked at again after 5 minutes. A deposit that has had two sends without a
credit is parked (`parked_deposit_ids`) for `finalize-one`; when the second was refused by the wallet, only
once its message is past running (its expiry plus 60 seconds) and the voucher, read first, shows none.

**Waits.** Every send counts against the deposit's two and the day's, however it ends, also one confirmed
never to have run: that confirmation can be wrong (below). A send the node did not take stays open on that
answer: the SDK may have delivered the message more than once, and the answer is for the last delivery alone,
so the send is looked up by its message id, like a send in doubt, and closed once the message is found or
confirmed never to have run. Two sends the node did not take therefore use the deposit's two up, and it is
parked unless its voucher shows a credit. After a refusal the next send for the deposit waits for the message's
expiry plus 60 seconds, because such a message can still run until it expires (the node can run it again, and
the SDK may have delivered it more than once). A send whose wallet transaction the index shows aborted sent
nothing and is handled the same way. After a send confirmed never to have run the wait is 60 seconds.
`finalize-one` says when it is safe to run again.

Every wait below is a floor on the deposit's own retry time: nothing is read or built for the deposit before
it has passed, the other deposits are served meanwhile, and of the floor and any other deadline the deposit
has, the later one holds. The floor is saved in the state file, so a restart keeps it
(`relayer/wallet_path.rs`).

| The deposit | Looked at again no sooner than |
|---|---|
| at the daily cap | 5 minutes (`DAILY_CAP_WAIT_SECS`) |
| the wallet is short: the local run of its message shows it cannot pay for the message, its gas or the value it sends | 60 seconds (`WALLET_SHORT_WAIT_SECS`) |
| the wallet cannot run anything (no code, frozen or deleted, suspended) or its own code refuses the call, or the bridge cannot run anything (logged as an error; a top-up does not fix it) | 5 minutes (`UNUSABLE_WAIT_SECS`) |
| its send was refused by the wallet, or its wallet transaction shows aborted | the message's expiry plus 60 seconds (`PAST_EXPIRY_SECS`) |
| its recorded send is still in doubt (a send the node did not take is one), or reading what it led to failed | 30 seconds (`IN_DOUBT_WAIT_SECS`) |
| its send was confirmed never to have run; at its second send, before its voucher decides whether it is parked | 60 seconds (`NO_VERDICT_WAIT_SECS`) |
| its voucher exists and the callback is not found or released the voucher, its voucher could not be read, or the checks before a send could not run (a read or the signing failed, or a message signed anew still expires too soon) | 60 seconds (`NO_VERDICT_WAIT_SECS`) |

**What the node's answer means.** A node's answer to a send is not final until the message has expired. "This
message was never executed" is concluded from the wallet's own state, not from its history, which a node keeps
only so far back: the wallet's replay protection keeps in `_timestamp` the time of the last external message
it accepted and accepts none at or before it. Read together with an index time past the message's expiry plus
a minute, a `_timestamp` below the time the message was signed with says it never ran, and the deposit may be
sent again. That index time is the newest block of any thread, and the wallet's own thread may not be indexed
so far, so the conclusion can be wrong; the send stays counted, and a message that ran after all costs at most
a send the caps allow, never a second credit. A `_timestamp` at or past it cannot tell: this message or a
later one of the wallet ran. Such a send, whose transaction the node does not show either, is closed as spent:
it stays counted against the deposit's two and the day's, and the voucher, read before the next send, decides.
A send recorded by an earlier relayer, without the message's time, ends the same way. No outcome is a second
credit: the voucher is read from the account state before every send, and the bridge refuses a second
finalization.

**An open send is visible.** While a send's outcome is unknown, `wallet_attempts` holds it (`deposit_id`,
`message_id`, `expire_unix`, `wallet`, `reserved_unix`, `sent`, and `time_ms`, the time the message was
signed with, in milliseconds), nothing new is sent for that deposit, other
deposits go on, each retry of that deposit warns with the message id, the wallet and the age, and
`deposit_relayer_wallet_attempts_open` is above 0. A wallet message lives 120 seconds
(`WALLET_MESSAGE_LIFETIME_SECS`); an attempt normally closes after that lifetime, then 60 seconds, then the index's delay. The relayer settles it from the wallet and the message id
recorded with it, so it can be settled after a restart, and with another wallet configured. The index can lack
a transaction for good: while a send stays in doubt because the wallet's transaction, the bridge's or the
voucher's are not visible, each later look at it also reads the deposit's voucher, whoever's message deployed
it. A voucher whose callback paid the deposit closes the send as settled (`already_finalized`); one whose
callback failed closes it too and parks the deposit for the bridge owner (`needs_owner`, §11), because the
voucher is spent and no later send can mint. A callback not found, one that released the voucher, no
voucher, or a read of it that fails leaves the send open.

**Without a wallet.** The deposit's voucher is read first, as at the daily cap: a voucher whose callback
failed parks the deposit for the bridge owner (`needs_owner`), since no wallet can help it, and one with no
callback found, a released one, or a read of it that fails leaves it waiting (60 seconds,
`NO_VERDICT_WAIT_SECS`). With no voucher the deposit goes to `wallet_deposit_ids` (`wallet_needed`,
`deposit_relayer_wallet_deposits`), the cursor moves on, and the next start with a wallet and a non-zero cap
queues it again.

**What an existing voucher means.** Before a send, and in `finalize-one`, the deposit's voucher is read. A
voucher alone is not a credit: its callback is read as well, the one of the voucher's latest deploy, found by
reading the voucher's transactions back from the newest and no further, at most 10 000 of them (200 pages,
`MAX_DEPLOY_PAGES` in `crates/acki-nacki-interface/src/account_reads.rs`): a deploy further back is a failed read, and the deposit waits. The bridge deletes a voucher it
releases, and a later `finalizeDeposit` deploys it at the same address again, so only the latest deploy speaks
for the voucher there now. Whether a callback that succeeded paid the deposit or released the voucher is read
from the event the bridge emitted in it, `DepositFinalized` or `DepositRefused`, not from where its messages
went: a deposit may name its own voucher's address as its recipient. Four results:

1. *Credited*: the callback succeeded and paid the deposit. `finalize-one` exits 0 and prints that the deposit
   is credited once the AN bridge accepts the witness's block (`isAcceptedBlockHash`): only that ties the
   credit to the deposit the file holds. If the bridge no longer accepts the block, as for an old deposit, it
   exits non-zero, and the callback that paid is what shows the credit; for a recent deposit, make the witness
   again with `prove-one`. A failed read of the block exits non-zero too: run it again later.
2. *The callback failed*: nothing was paid and a new `finalizeDeposit` cannot pay. The deposit needs the
   bridge owner (§11); `finalize-one` exits non-zero and prints the text for the owner, and the daemon parks the
   deposit (`needs_owner`).
3. *Released*: the callback succeeded but the bridge could not pay the deposit (its token is not registered,
   241, or less NACKL is locked for its chain than the deposit, 236) and told the voucher to delete itself.
   Nothing was paid, and there is nothing for the owner to pay by hand. The daemon waits (`wallet_waiting`)
   and sends again once the voucher is gone; the bridge refuses that send for free while it still cannot pay
   (§5). `finalize-one` exits non-zero, says the voucher was released, and sends nothing. A send from the
   wallet that met a voucher (exit 51) which is gone by the time the send is settled ends the same way: only a
   release deletes a voucher, so the send is closed, still counted, and the deposit is sent again.
4. *Credit not confirmed*: the voucher exists but its callback is not found yet. The daemon waits
   (`wallet_waiting`); `finalize-one` exits non-zero and says to run it again in a few minutes. It sends
   nothing in the meantime.

**By hand, including with someone else's wallet.** Anyone can finish a deposit that needs a wallet, with any
`UpdateCustodianMultisigWallet` 1.x or `UpdateCustodianMultisigWallet_v2` 2.x of one custodian whose key they
hold:

```bash
deposit-relayer prove-one --rpc-url "$RPC_URL" --bridge-address "$BRIDGE_ADDRESS" \
  --deposit-id <N> --from-block <block at or below the deposit> --out-dir ./bundle-<N>
deposit-relayer finalize-one --bundle-dir ./bundle-<N> --an-graphql-url "$AN_GRAPHQL_URL" \
  --an-token-bridge "$AN_TOKEN_BRIDGE" \
  --an-wallet <dapp_id::account_id> --an-wallet-keys <keys.json>
```

`prove-one` writes the witness (it refuses only a deposit over one transaction's gas) and prints the value the
wallet attaches. `--an-wallet` and `--an-wallet-keys` are command-line options of `finalize-one` only; it reads
no environment variable for them. A deposit an external message carries is sent that way: only the address
given is parsed, and the wallet's account and keys file are not read. `finalize-one` checks the witness before it reads anything from Acki
Nacki, then the voucher, then the message's size; it sends once, records nothing between runs, and exits 0
only for a confirmed credit. The deposit's block must already be accepted by the AN bridge (exit 224
otherwise). A credit by an external message is confirmed by reading the voucher's callback strictly after
the send; until that read confirms it, the command exits non-zero, says the credit is not confirmed, and asks
to be run again later.

**A non-zero exit after a send from the wallet.** Once the wallet's transaction for the message shows,
`finalize-one` waits for what the message led to as the external path waits for its own send: up to 60
seconds (`AnSubmitConfig::confirm_timeout_secs`), looking every 2 seconds (`SETTLE_POLL`). It still sends
nothing more. Every end after a send but a confirmed credit is non-zero. Most are final for that message, and
the error says what follows: the bridge refused the call (its code, §5); the voucher was not deployed; the
bridge released the voucher because it cannot pay the deposit yet (run again once it can); the voucher's
callback failed (the text for the owner, §11); the message met a voucher that already existed and whose
callback is not found yet (run again in a few minutes); the voucher's callback paid, but the AN bridge no
longer accepts the witness's block or that could not be read (as in *Credited* under "What an existing
voucher means"). Two leave the message's outcome open:

- *The wallet sent the message, and what it led to is not settled.* The wallet's transaction shows, so the
  message ran and is on its way through the bridge and the voucher, but within the wait its outcome stayed out
  of sight, two reads of it disagreed (the error names both), or reading it failed. Run `finalize-one` again a
  few minutes later: it reads the voucher first, and once the voucher exists it sends nothing and reports what
  the voucher's callback says. A run before the bridge has taken the first message can send a second one; that
  one cannot credit the deposit again (its voucher deploy fails with exit 51), but the wallet pays for it.
- *The wallet's transaction did not show*: the node's answer was in doubt, the wallet refused, the node did not
  take the message, the transaction did not show in time, or a read before it showed failed. The message may
  still run until it expires: do not run `finalize-one` for the deposit again before the unix time the error
  names, the message's expiry plus 60 seconds (`PAST_EXPIRY_SECS`).

**A paid deposit needs no receipt.** The pre-check counts a deposit as finalized once the payout behind its
voucher shows, or the bridge's `DepositFinalized` event for it, and builds nothing for it: a catch-up over
paid deposits does not need the EVM RPC to still serve their receipts.

**The local run.** The relayer runs the wallet's message locally before it sends, under a copy of the node's
`blockchain.conf.json` kept in `crates/deposit-relayer-daemon/an/` (the node compiles its own in, as
`node/blockchain.conf.json` of the acki-nacki repository). The copy has to follow the node's releases: a
test in `src/wallet/sdk_tests.rs` pins its `gas_credit`, `gas_limit` and gas price to the constants of
`deposit-receipt`, so a copy that drifts from them fails `cargo test`. Five files of
`crates/deposit-relayer-daemon/` are copies from the acki-nacki repository, the first three taken at `dev` @
`f574d3d1`, the v1 wallet's at `dev` @ `5e00796f2`:

| File here | In acki-nacki |
|---|---|
| `an/blockchain.conf.json` | `node/blockchain.conf.json` |
| `abi/UpdateCustodianMultisigWallet_v2.abi.json` | `contracts/0.81.0_compiled/updatecustodianmultisigwallet_v2/UpdateCustodianMultisigWallet_v2.abi.json` |
| `tests/fixtures/UpdateCustodianMultisigWallet_v2.tvc` | `contracts/0.81.0_compiled/updatecustodianmultisigwallet_v2/UpdateCustodianMultisigWallet_v2.tvc` |
| `abi/UpdateCustodianMultisigWallet.abi.json` | `contracts/0.79.3_compiled/updatecustodianmultisigwallet/UpdateCustodianMultisigWallet.abi.json` |
| `tests/fixtures/UpdateCustodianMultisigWallet.tvc` | `contracts/0.79.3_compiled/updatecustodianmultisigwallet/UpdateCustodianMultisigWallet.tvc` |

## 11. The voucher's callback failed: the recovery mint

A voucher whose callback failed has consumed the deposit's identity and paid nothing. A new `finalizeDeposit`
cannot pay for it. (A callback that released the voucher is not this case: nothing is owed by hand, and the
deposit is finalized again once the voucher is gone, §10.) The relayer prints a text that starts "The
voucher's callback failed." (`needs_owner` in the daemon, an error of `finalize-one`), built from the
callback's own message: the recipient, the amount in the token's smallest unit, the EVM token, the chain, the
EVM bridge address, the `depositId`, and that the callback's transaction failed (aborted, or an exit code other
than zero), naming that transaction when it is known and its exit code when it is not zero. The token is the one the bridge registers for that
EVM token on that chain when the callback is read. It parks the deposit; `finalize-one` cannot help. The
daemon reads a voucher's callback this way only for a deposit on the wallet path. For a deposit an external
message carries, the daemon counts an active voucher as finalized only once the payout behind its callback
shows, or the bridge's `DepositFinalized` event for the deposit when the callback cannot be followed;
otherwise it sends `finalizeDeposit` again, the repeat meets the voucher (exit 51) and is rejected
with `confirmDeposit failed …`, which names `contracts/an/README.md`, *An aborted confirmation*, and the
deposit is retried and parked like any other
rejection (§3). `finalize-one` on that deposit, or the CLI's exit 37, shows the failure.

**Fix the cause first, then follow one procedure.** A bridge in working order pays a callback or refuses
it: a failed callback means the bridge or the network is misconfigured, and until that is fixed every
callback ends the same way. `contracts/an/README.md`, *An aborted confirmation*, lists the causes and the
steps of a manual payout — close the source if the voucher code changed, follow every accepted
`finalizeDeposit` of the deposit, check the bridge's `DepositFinalized`, keep the shared record below —
and the mint is the last of them.

**Only the bridge owner can pay, and only USDC by a mint.** The recovery mint is for a confirmed failed
callback of a spent voucher, and for USDC only: `mintAndSendBridged(recipient, value, nonce, chainId)` with
the callback's recipient and value, the deposit's `chainId`, and a nonce one above the bridge's current mint
nonce. It credits `getTotalBridged` the way `confirmDeposit` would have; the dedicated bridge has no ordinary `mintAndSend` API. Check
on chain that the callback failed before minting: the message is built from it, but the decision is the
owner's. A NACKL deposit has no recovery mint, and the text says so: NACKL is unlocked on Acki Nacki from what
the bridge holds locked for the chain, never minted, `mintAndSendTokenBridged` refuses NACKL, and this version
of the bridge has no call that pays such a deposit out by hand. Its NACKL stays burned on the EVM chain and
locked on the Acki Nacki bridge. For an EVM token the bridge does not register at the time, the text names no
function: check the token's registration first.

**Keep a record of recovery mints.** The message is printed again after a payout, because a recovery mint
carries no `depositId`: neither the relayer nor the bridge can tell whether the deposit was already paid by
hand. Before every mint, look the deposit up in **the record** of recovery mints that everybody who holds
the owner key shares, keyed by network, EVM bridge address and `depositId`: write the nonce into it before the
call is sent, and the recovery transaction after it (`contracts/an/README.md`, *An aborted confirmation*, says
how to read what became of a recorded nonce). Without an unambiguous record, a second mint is a manual investigation, not a routine step: the
treasury does not hold headroom for a duplicate.

**A deposit that cannot be finalized by size is not this case.** A deposit in `unprovable_deposit_ids` because
its check is over 10 000 000 gas, or its message over 64 916 base64 characters, has an unspent voucher: nothing was
minted and nothing failed. Do not mint for it: a message that later gets through would credit it a second time.
It is a manual case with no mint; the USDC stays in the EVM bridge, which has no refund.
