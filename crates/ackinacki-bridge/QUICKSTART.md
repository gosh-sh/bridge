# ackinacki-bridge — quick start

The short path for both directions:

- **[Withdrawing](#withdrawing-usdc)** moves USDC from an Acki Nacki multisig
  to an address on an EVM chain. About 50 minutes, most of it waiting for
  the bundle that covers your burn.
- **[Depositing](#depositing-usdc)** moves USDC from an EVM wallet to an Acki
  Nacki account. About 17 to 23 minutes by estimate, plus however long the
  bridge owner takes to anchor your block.

Both start with the same install, section 1. [README.md](README.md) is the
full reference, and
[docs/advanced_user_withdraw_runbook.md](docs/advanced_user_withdraw_runbook.md)
is for people running their own bridge deploy.

---

## 1. Install

```bash
curl -fLO https://raw.githubusercontent.com/gosh-sh/bridge/main/crates/ackinacki-bridge/scripts/install.sh
less install.sh          # it downloads and installs; read it before running it
bash install.sh
```

Nothing is compiled: it downloads the CLI, the `aggregate-proof` subprocess
it shells out to, the verifier bytecode and source the proof is checked
against, and the Hermez KZG ceremony for withdrawals — about 320 MB in
total, most of it the ceremony. Deposits need nothing more than the CLI.
Neither Rust, a Solidity compiler nor a checkout of the repository is
needed. Every release asset is verified against the release's `SHA256SUMS`
before it is written. It wants ~11 GB free: withdrawal keys take ~9.5 GB.
Later withdrawals reuse those keys. The first withdrawal after an upgrade
may write a new ~6.85 GB aggregator key beside the old one, so it wants
~7.5 GB more — ~10.7 GB when the upgrade also brings a new Circuit-4 key
— or the old aggregator key removed first (README, Step 0).

`--check` reports what is missing and downloads nothing. `--prefix` installs
somewhere other than `~/.local/share/ackinacki-bridge`. When it finishes it
prints the two lines that put the install on your `PATH` and name the
profile.

A withdrawal's `--dry-run` needs none of the prover artifacts. A real
withdrawal needs all of them, and stage 1 refuses without them — before
anything is broadcast.

Over an older installation, run the new `install.sh`. It replaces a CLI that
still runs the retired deposit prover, fetches what else is missing, and
appends the deposit settings to a profile from before deposits, leaving the
rest of it as it was. The old `deposit-prover/` directory and the
`BRIDGE_DEPOSIT_PROVER_DIR` line are no longer used; it names both, and you
can delete them.

---

## Withdrawing USDC

Moves USDC from an Acki Nacki multisig to an address on an EVM chain. One
withdrawal takes **about 50 minutes**, most of it spent waiting for the
bundle that covers your burn; the worst case is ~101 minutes.

**The burn is irreversible.** Once stage 3 broadcasts, the USDC has left the
multisig whatever happens next. Everything before it is designed to refuse
instead of guessing, which is why the first two steps below are worth the
time they take.

## 2. What you need to have

- **A single-custodian AN multisig** holding at least the amount in ECC[3],
  and its owner key file at mode `0400`. This is the wallet the USDC is
  coming out of, so you have it already. The AN bridge must also have
  bridged inventory (`getTotalBridged(3)` minted − burned) covering the
  amount: `mintAndSend` ECC does not add that headroom, and
  `initiateWithdrawal` refuses the burn with 233 without it. (If you are
  only testing, the repository's `scripts/deploy_msig_and_mint.sh` deploys
  one and seeds it with 1 USDC — that one needs a checkout and `tvm-cli`,
  neither of which a withdrawal does, and a freshly minted wallet still
  needs a prior deposit on that bridge.)
- **A Sepolia wallet with ~0.02 ETH** to pay for `withdrawByProof`. Use a
  fresh, disposable one — never a wallet holding real funds.

## 3. Set your values

```bash
export BRIDGE_CONFIG=$PWD/config/bridge_config   # endpoints and prover paths
export BRIDGE_ADDRESS='0x<new-bridge-address>'

export WITHDRAW_FROM=<dapp_id>::<account_id>     # the AN multisig
export WITHDRAW_FROM_KEYS=/path/to/owner.keys.json
export WITHDRAW_TO=0xYourRecipient
export WITHDRAW_TO_CHAIN=11155111                # Sepolia
export WITHDRAW_AMOUNT=1.000000                  # USDC, at most 6 decimals

export BURNER_PRIVATE_KEY=0x…                    # the Sepolia signer
```

RPC and GraphQL endpoints and the prover directories come from the profile.
The shipped profile leaves the deployment target unset: obtain `BRIDGE_ADDRESS`
from the operator of the new paired deployment. Exported shell variables win over it,
so if you change the profile, open a new shell or re-`export`.

## 4. Dry run

```bash
BIN=../bridge-prover-libraries/target/release/ackinacki-bridge

$BIN withdraw --dry-run --token usdc \
  --from "$WITHDRAW_FROM" --from-keys "$WITHDRAW_FROM_KEYS" \
  --to "$WITHDRAW_TO" --to-chain "$WITHDRAW_TO_CHAIN" \
  --amount "$WITHDRAW_AMOUNT"
echo "exit=$?"
```

Exit 0 means nothing about either chain is misconfigured: the multisig is
active and single-custodian, the key file is readable and matches the
on-chain custodian, ECC[3] covers the amount, the RPC answers on the right
chain id, and the bridge is deployed with a complete verifier stack. The
EVM bridge's treasury is not read: the Acki Nacki bridge's limits decide.

It does **not** mean a real run will succeed — a dry run has no prover
plumbing, so it never checks the verifier files, the ceremony or the key
cache. That is what `scripts/install.sh --check` is for.

Nothing is broadcast and nothing is written to disk, and it never
prompts — the confirmation belongs to the burn, which a dry run skips.

## 5. The real withdrawal

```bash
$BIN withdraw --token usdc \
  --from "$WITHDRAW_FROM" --from-keys "$WITHDRAW_FROM_KEYS" \
  --to "$WITHDRAW_TO" --to-chain "$WITHDRAW_TO_CHAIN" \
  --amount "$WITHDRAW_AMOUNT"
echo "exit=$?"
```

It prints what it is about to do and waits for `y`. Pass `--yes` to skip
that; pass `--non-interactive` to refuse rather than prompt, which is the
shape a CI wrapper wants.

Six stages, and the log names each one:

| Stage | What happens | How long |
|-------|--------------|----------|
| 1 preflight | every check above, plus the prover artifacts | seconds |
| 2 reserve | writes the idempotency record | instant |
| 3 burn | **the irreversible step** — USDC leaves the multisig | ~3 s |
| 4 capture | finds your `WithdrawalInitiated` event | ~2 s |
| 4b coverage | waits for the bundle covering your block | **~45–91 min** |
| 5 prove | Circuit-4 proof and SHPLONK aggregation | ~3–20 min |
| 6 submit | `withdrawByProof` on the EVM chain | ~30 s |

Stage 4b is the wait. Leave it running.

## 6. Exit codes

| Code | Meaning | Your USDC |
|------|---------|-----------|
| 0 | paid out | delivered |
| 2 | refused before sending | untouched |
| 3 | this exact withdrawal already has a record | see below |
| 10 | do not treat this withdrawal as untouched | may be burned |
| 11 | burned, the event was not captured in time | burned |
| 12 | burned, the proof failed | burned |
| 13 | burned, `withdrawByProof` reverted | burned |

**Codes 2 and 3 are safe.** Fix what the message names and run again.

**Codes 10–13 mean a burn may be, or is, on the wire.** Two rules:

1. **Never delete the state record.** It is the only local trace that a burn
   may have happened, and deleting it is how the same USDC gets burned
   twice. The refusal names the file.
2. **Re-run the command with `--allow-retry`, changing only what the error
   asks for** — a larger `--prover-timeout-s`, say. It resumes from
   whatever is already done — it does not burn again if the record carries
   an AN transaction hash.

If that does not resolve it, the refusal text names the runbook case to
read. Every one of them tells you what to check on chain first.

## 7. If you run it twice

Withdrawals are keyed on `(from, to, chain, amount)`. Running the identical
command again finds the record from the first run and refuses with exit 3
rather than moving money twice. To send the same amount again, change one of
the four — a different recipient, or an amount one micro-USDC apart.

---

## Depositing USDC

Moves USDC from an EVM wallet to an Acki Nacki account, where it arrives as
eccUSDC. Your wallet signs; the CLI never sees its key. One deposit should
take **about 17 to 23 minutes** — an estimate from its parts, not a timed run —
plus however long the bridge owner takes to anchor your block by hand; the
receipt proof itself takes seconds.

**Once the deposit transaction is sent, the USDC is in the bridge.**
Everything before it refuses instead of guessing. Everything after it can
be resumed, except the two outcomes only the bridge operator can settle
(exit 35 and 37, section 12).

## 8. What you need for a deposit

- **The install from section 1.** `install.sh --check` tells you whether
  the CLI is in place and new enough.
- **An EVM wallet that speaks WalletConnect, on a plain account** — see
  [section 13](#13-which-wallets-work) first. It needs the USDC you deposit
  and a little Sepolia ETH for two transactions, `approve` and `deposit`.
  On the shellnet deploy the token is Circle's Sepolia USDC,
  `0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238`, which Circle's faucet hands
  out.
- **The recipient**, the Acki Nacki account as `dapp_id::account_id`. If the
  account is deployed, the dapp must be the one it lives in; if it does not
  exist yet, the deposit creates it.
- **An EVM RPC that serves `eth_getBlockReceipts`.** The receipt proof
  reads every receipt of the deposit's block; the profile's endpoint does.

## 9. Set your values

With the two lines `install.sh` printed in effect (`PATH` and
`BRIDGE_CONFIG`):

```bash
export BRIDGE_ADDRESS='0x<new-bridge-address>'      # deposit(address,uint256,bytes32)
export DEPOSIT_TO=<dapp_id>::<account_id>        # the Acki Nacki recipient
export DEPOSIT_AMOUNT=1.000000                   # USDC, at most 6 decimals
```

There is no per-transfer limit; an amount only has to fit `uint64`. Each EVM
bridge caps deposited principal minus completed payouts at the owner's USDC
`tvlCap`; AN does not check the USDC TVL. Withdrawals have an owner-set rolling
24-hour limit per token on both sides. Limit reads must succeed before an
approval, deposit or burn is requested.

`--network` takes Sepolia and Arbitrum Sepolia in this version; Ethereum
mainnet is not a deposit network at all. An Arbitrum Sepolia deposit waits
35–75 minutes for its block to be anchored. The new EVM deployment must expose `deposit(address,uint256,bytes32)`
and be paired with an AN bridge at version 1.20.0 through 1.25.0, which finalizes a
deposit from its receipt proof and whose limit getters this CLI reads; a new
deployment uses 1.25.0. Older deployment addresses are incompatible. The RPC,
Acki Nacki endpoint and state directory come from the profile. When reusing a
profile, replace its old deployment values before running this build.

The standalone `deposit-relayer` requires exactly `eccBridge` 1.25.0 for its
storage ABI. Install matching contracts and binaries using the
[fresh deployment procedure](../../contracts/an/README.md#new-deployments-with-1250).
This release does not migrate existing voucher deposits.

## 10. Dry run

```bash
ackinacki-bridge deposit --dry-run --network sepolia --token usdc \
  --amount "$DEPOSIT_AMOUNT" --to "$DEPOSIT_TO"
echo "exit=$?"
```

Exit 0 means the RPC is on Sepolia and serves `eth_getBlockReceipts`, the
EVM bridge is deployed and not paused, the Acki Nacki bridge answers, is the
version this CLI was built for, is not paused and trusts this EVM bridge, and
the recipient's dapp matches. It prints both
transactions and whom the wait for the anchor would wait for — `waiting for
the bridge owner` on shellnet. Nothing is sent and no wallet is involved.

A dry run still writes to disk: it creates the state and work directories if
they are missing and holds the state directory's lock while it runs. So it
answers exit 3 while another deposit run on this machine is between its
preflight and the confirmation of its deposit, or while an earlier deposit of
the same amount to the same recipient has an unknown outcome (section 12).

## 11. The deposit

```bash
ackinacki-bridge deposit --network sepolia --token usdc \
  --amount "$DEPOSIT_AMOUNT" --to "$DEPOSIT_TO"
echo "exit=$?"
```

1. Preflight runs, then the CLI prints `operation <op-id> (keep it: …)`.
   **Keep the operation id.** It is how an interrupted deposit continues.
2. A QR code. In the wallet, open WalletConnect, scan it, and approve the
   connection. If the wallet is on another network, it is asked to switch
   to Sepolia or to add it. Terminals that show images (kitty, Ghostty,
   iTerm2, WezTerm, terminals with sixel) get the code as a picture; if the
   phone does not read it, run with `--qr-display text`.
3. **Sign the account check.** The wallet shows a message that starts with
   `Acki Nacki bridge deposit check` and names the operation, the bridge, the
   amount and the network. Signing it sends nothing and costs nothing: it
   shows the account is a plain one whose deposit the CLI can follow.
4. **Confirm `approve`**, the bridge's spending limit, set to exactly the
   amount. It is skipped when your allowance already covers the amount. Keep
   the limit as proposed: a lower one stops the run with exit 21 before any
   USDC moves. So does an `approve` that does not show on chain within five
   minutes (`--pair-timeout-s`); run the deposit again.
5. **Confirm `deposit`**, the transaction that moves the USDC. Do not change
   the amount, and do not speed it up with different parameters: a deposit
   that differs from the request is not finalized by the CLI (exit 35).
6. From here the CLI works alone. On shellnet the status line reads `waiting
   for the bridge owner` and prints the call the owner has to make,
   `setAcceptedBlockHash(…)`. Pass it on if nobody is watching.

| Step | What happens | How long |
|------|--------------|----------|
| 1 preflight | both chains are checked | seconds |
| 2 wallet pairing | QR code, connection, account check | as fast as you confirm |
| 3 approve | the spending limit | a block after you confirm |
| 4 deposit request | **the USDC goes into the bridge** | a block after you confirm |
| 5 EVM confirmation | 12 confirmations | ~2.5 min |
| 6 block anchor | **the bridge owner anchors your block by hand** | **from 13–19 min**, once the block is finalized |
| 7 proof | the receipt proof, from the block's receipts on the RPC | seconds |
| 8 finalizeDeposit | a message to the Acki Nacki bridge; it pays the gas | seconds |
| 9 credit | the eccUSDC reach the recipient, checked by the deposit's identity | seconds |

Step 6 is the wait. Leave it running; if it stops anyway,
`ackinacki-bridge deposit --resume <op-id>` picks it up.

The run ends with `deposit complete:` on stdout: the amount, the recipient,
the operation, the deposit transaction and its `depositId`, `anchored by:
bridge owner`, the `confirmDeposit` and delivery transactions, and the
recipient's balance before and after.

## 12. Deposit exit codes

| Code | Meaning | Your USDC |
|------|---------|-----------|
| 0 | credited | on Acki Nacki |
| 2 | refused before the deposit was requested; an `approve` may have been sent | not moved |
| 3 | another deposit is in the way; the message names it | untouched |
| 20 | the wallet did not pair; you rejected the connection, the check or the deposit; or it is a smart-contract account | untouched |
| 21 | `approve` failed, was rejected, or did not show on chain (or could not be confirmed) in time, or the limit was lowered | untouched |
| 22 | the deposit transaction reverted | not taken; gas spent |
| 30 | the deposit transaction has not been found yet | maybe sent |
| 31–34 | the deposit is on chain; the Acki Nacki side has not finished (32: the receipt proof could not be built from the RPC) | in the bridge; resumable |
| 38 | the Acki Nacki bridge could not pay the deposit yet, and finalizing it again did not help | in the bridge; resumable |
| 35, 37 | the CLI cannot finalize this deposit (35: it needs the operator's wallet, or no message can finalize it, or it is not the deposit you asked for) | in the bridge; only the operator can help |

**2, 3, 20, 21 and 22: nothing is stuck.** Fix what the message names and
run again.

**30 to 34 and 38: resume, never repeat.** Run `ackinacki-bridge deposit --resume
<op-id>`. The same command without `--resume` is a second deposit. After exit
30, look in the wallet first: if the deposit is there, resume; if the wallet
never sent it, `--abandon <op-id>` releases the operation. README.md, "After
exit 30", has the details.

**35 and 37: go to the operator.** The message says what to give them: the
`depositId`, the amount, the bridge address and the operation id, with the
deposit's transaction hash after 35 and the Acki Nacki transaction that aborted
after 37. After exit 35 for a deposit with many other events in its
transaction, the operator's relayer finalizes it from its wallet, or anyone can
with `deposit-relayer prove-one` and `finalize-one --an-wallet`
(`crates/deposit-relayer-daemon/docs/operator_runbook.md`); the CLI has no wallet
path. Exit 37 is not something a working bridge does: it pays a deposit or
refuses it, and the CLI finalizes a refused one again. It means the bridge or
the network is misconfigured. The operator fixes the cause and then settles the
deposit, as `contracts/an/README.md`, *An aborted confirmation*, describes.

## 13. Which wallets work

- **Mobile wallets with WalletConnect** scan the QR code. This is the main
  path.
- **Desktop wallets that take a WalletConnect URI** (`wc:…`) as text work
  too: `--uri-only` prints the URI instead of the picture, and `--qr-out
  pairing.png` also writes the QR code to a file.
- **Browser-extension wallets** (MetaMask in the browser and the like) do
  not take a `wc:` URI. In this version they work only with `--qr-mode eip681
  --from-address 0x…`: one `ethereum:` QR code per transaction. **The risk of
  this mode: the wallet will not add the network, and some wallets drop the
  call data, which leaves a transaction that deposits nothing.** The CLI asks
  you to accept that before it shows the codes.

Refused before any transaction is sent (exit 20):

- **Safe and other smart-contract accounts, and ERC-4337 accounts.** The
  CLI refuses an account that holds code, and,
  with WalletConnect, one whose signature on the check message is not made
  with the account's own key — which catches an ERC-4337 account that is not
  deployed yet. `--qr-mode eip681` has no signature check: there an
  undeployed ERC-4337 account is not caught, and a deposit sent through
  another contract ends at exit 35 because the CLI requires the call to
  go straight to the bridge. Deposit from a plain account.

Accepted, with a warning:

- **EIP-7702 accounts**, a plain account delegating to a contract. **Turn off
  gas sponsoring (a paymaster) and batched calls for this deposit.** A
  sponsored or batched transaction goes through another contract and is not
  recognised as this deposit: the USDC would stay in the bridge (exit 35).
