# Acki Nacki contracts

The TVM side of the bridge, deployed on Acki Nacki. These are the contracts in
`exchange/` — `eccBridge` at version 1.24.0, `DepositVoucher` at 1.6.0,
`EthBeaconLightClient` at 1.8.1 and `ArbitrumBlockVerifier` at 1.0.0:

- `eccBridge`, which walks receipts with the `EthTrieFast` library (CI checks it against the `EthTrie` reference) — premined into the zerostate. Mints USDC on a proven
  Ethereum deposit (`finalizeDeposit`, confirmed back by the voucher through
  `confirmDeposit`) once the deposit's block is in its anchor set, and burns
  USDC on `initiateWithdrawal`. A withdrawal without enough bridged or destination-chain inventory
  returns the attached ECC without a burn. ECC is fungible: owner-minted and TIP-3-minted ECC can still
  consume headroom created by deposits or treasury backing. The cap stops
  burned from exceeding credited inventory. If an upgrade carries more
  burned than credited (`getTotalBridged`), withdrawals are returned until
  credited inventory covers the existing burned amount and the new withdrawal.
  A funded zerostate starts with the paired chain's USDC backing and zero
  burned. The owner can stop `finalizeDeposit` and `initiateWithdrawal`
  with `setPaused(true)`, which makes them throw `ERR_PAUSED` (231) until
  it is lifted; `confirmDeposit` and manual settlement (`mintAndSendBridged`) keep running.
  That switch is independent of `AckiNackiBridge.pause()` on Ethereum and
  of a Circle freeze of USDC — see *Two pause domains* below.
- `DepositVoucher` — deployed once per finalized deposit at an address derived
  from the deposit identity and from the voucher's own code; a second
  finalization of the same deposit collides with it and does not mint again.
  The bridge holds that code in `_depositVoucherCode`, and it is what makes the
  collision happen — part of the replay protection rather than an
  implementation detail. It can be changed, see *Upgrading the bridge* below.
- `EthBeaconLightClient`, with the `EthKeccak` library — deployed by the bridge
  (`deployLightClient`) from the code the zerostate installs
  (`setLightClientCode`). It verifies Ethereum sync-committee step proofs and
  pushes the execution block hashes it admits into the bridge's anchor set. Its
  bridge address is a constant, and its constructor accepts only the bridge as
  sender.
- `ArbitrumBlockVerifier`, with the `EthTrie` library — one per Arbitrum chain,
  deployed by the bridge (`deployL2Verifier`) from the code the zerostate
  installs (`setL2VerifierCode`). It proves an Arbitrum block from the state
  assertion the chain posts on its parent chain, whose block the light client
  has already admitted, and pushes the block's hash into the anchor set. See
  *Arbitrum blocks* below.

### Voucher-mediated payout

The unreleased payout path uses four internal messages:

1. `eccBridge` deploys the deposit voucher with the proven recipient and amount.
2. The voucher calls `confirmTokenDeposit` on the bridge.
3. The bridge checks inventory, mints or unlocks ECC and funds `DepositVoucher.pay(tokenId)`.
4. The voucher forwards that exact ECC amount to its stored recipient without bounce.

The final payment originates from the voucher, which has no authority over the bridge's
TIP-3 wallet. Those operations remain on the unchanged original Exchange at `1a`.
Only the bridge can call `pay`; a voucher pays once and cannot be released after payment.
A refused confirmation still calls `release` before payment and can be retried.
`DepositFinalized` includes the voucher address. It reports bridge confirmation and funding;
recipient delivery requires following the voucher's outgoing transfer. The CLI follows that hop
and does not report a credit merely because the voucher was funded.

The bridge supplies 2 VMSHELL for deployment; the constructor sends 0.5 VMSHELL with confirmation,
and the bridge funds `pay` with 1 VMSHELL plus ECC. The voucher forwards 1 VMSHELL plus ECC to the
recipient using its remaining deployment balance for fees. The bridge calls `ensureBalance()`
before funding; the voucher does not need mint authority.

This change replaces voucher code and storage, even though release version assignment is
pending. Rebuild and install both contracts together; do not keep the old voucher code with the
new bridge. Apply the source cutover in *Upgrading the bridge* below. The first EVM launch has no
old EVM deposits. Install the dedicated bridge at `1c`; do not upgrade the existing
Exchange at `1a` into this bridge.

`finalizeDeposit(chainId, header, txIndex, receiptProof, logIndex)` is
permissionless — the receipt is the authorization. It hashes the RLP block
`header` with `KECCAK256` and requires that hash in the anchor set of `chainId`
(224 otherwise): the receipt places the event in a block, but cannot show that
the block is canonical, and the anchor set is per chain, so a block of one chain
does not prove a deposit on another. It then proves, with `EthTrieFast`, the receipt of transaction `txIndex` against the header's
`receiptsRoot` (`receiptProof` is the receipts-trie path, root first; errors
300–305). The transaction must have succeeded (308). The deposit is read from
log `logIndex` of that receipt — counted within the receipt, not the block-wide
`logIndex` an RPC reports (307 if there is none) — and that log must be exactly
`Deposit(uint256 indexed depositId, address indexed sender, uint256 amount,
bytes32 anAccount, uint256 timestamp, address token)`: three topics, four data
words, nothing more (244 otherwise). Its emitter must be a trusted L1 bridge
for `chainId` (`setTrustedL1Bridge`; the zerostate seeds one, see below; 222
otherwise). The log names no chain, so one address is trusted under one chain
only: `setTrustedL1Bridge` refuses an address trusted under another chain with
228, and the EVM bridges on different chains must sit at different addresses.
Revoking the address there lifts the refusal, but trust an address only under
the chain its EVM bridge is deployed on and never move it to another (see
below). `getTrustedL1BridgeChain(l1Bridge)` returns the chain an address is
trusted under. The token and limit checks follow, and only then does the bridge
accept the message, so a refused deposit costs it nothing. A deposit already
finalized is not refused before accept: it passes every check, the bridge pays
for that transaction, and it ends at its existing voucher without a second
mint. The check runs before the bridge accepts the message, and an external
message may spend 500 000 gas before that. A deposit alone takes about 93 000
gas, one with 60 ERC-20 transfers before the `Deposit` in its receipt about
247 000 (measured in `tvm-debugger`, `scripts/measure_finalize_gas.py`). Three
outcomes follow from the estimate `DepositWitness::estimated_gas` in
`crates/deposit-receipt` makes of a proof (`55 600 + 14 000` per proof node
`+ 5` per byte of header and proof `+ 1 840` per `logIndex`):

- **Up to 500 000 gas: an external message.** By the estimate, 149 transfers of
  157 bytes before the `Deposit` fit, or 126 when the deposit sits at the end
  of a large block (a proof of 7 nodes). The size of the other logs decides, not
  only their number: a receipt with hundreds of very small logs is sent through
  a wallet earlier than its real cost requires.
- **Over 500 000 and up to 10 000 000 gas (one transaction's limit): a message
  from a wallet.** An internal message from the operator's
  `UpdateCustodianMultisigWallet` (1.x or `_v2` 2.x) calls `finalizeDeposit` with the same arguments and
  attaches the value that pays for the check. `deposit-relayer` sends it from its wallet
  (`--an-wallet`), or anyone can with `deposit-relayer prove-one` and
  `finalize-one --an-wallet`. `ackinacki-bridge` has no wallet path and ends
  such a deposit at exit 35.
- **Over 10 000 000 gas: not finalizable.** No message can finalize it. A
  message longer than 64 916 base64 characters (what one request to a node
  carries; about 260 transfers of 157 bytes by calculation, not measured end
  to end) is not finalizable either.

Only other events in the deposit's own transaction make a proof that large.
`AckiNackiBridge.deposit` called on its own emits three to eight, so **make
every deposit a transaction of its own**, not one step of a batch or of another
contract's call that emits dozens of events: a deposit that cannot be finalized
leaves its USDC in the EVM bridge, which has no refund.
Three writers
fill the anchor set: the owner, the light clients and the Arbitrum block
verifiers. The owner admits or retracts hashes with `setAcceptedBlockHash`
until the flip. The bridge does not check a hash the owner admits: the block
must be final on its chain, by the rule in
[Anchoring a block by hand](../../crates/deposit-relayer-daemon/docs/operator_runbook.md#anchoring-a-block-by-hand).
The `Deposit` event carries no chain id, so the `chainId` a
hash is admitted under binds its block to a chain, and the emitter must be
trusted under that same `chainId`. While an address stays trusted under one
chain, one deposit cannot be finalized under two chains. Moving its trust to
another chain, or trusting it again under another one after `updateCode`
(which drops the binding, see Upgrading the bridge), gives that up: a voucher
is keyed by chain, so a deposit finalized under the first chain is not
protected under the second. The emitter is compared by
address alone, though: a block of another chain admitted under `chainId` still
finalizes a `Deposit` logged there by a contract at a trusted bridge's address,
such as an untrusted copy the same deployer created at the same nonce. A block
admitted under the wrong chain finalizes nothing (222) only while no contract
sits at a trusted bridge's address on another chain. The light clients and the
Arbitrum block verifiers admit blocks under their own chain only; the owner's
`setAcceptedBlockHash` takes the chain from its caller. `disableOwnerAnchorsOn(chainId)` turns the owner writer off
for one chain and needs a light client or an Arbitrum block verifier deployed
for it (`ERR_LIGHT_CLIENT_UNSET` (226) otherwise, `ERR_NOT_LIGHT_CLIENT_CHAIN` (227)
for chain id 0). A chain with an Arbitrum block verifier closes only after its
parent chain: until the owner writer is off there, `disableOwnerAnchorsOn`
throws `ERR_PARENT_OWNER_ANCHORS_ENABLED` (240), because a parent-chain block
the owner accepts lets the verifier admit any block of the Arbitrum chain. The
no-argument `disableOwnerAnchors()` does the same for the chain whose client
was deployed last. Neither checks that the light-client
account is Active. Each client writes only for its own chain:
`acceptBlockHashFromLightClient` and `forgetBlockHashFromLightClient` compare
the sender against the client of the chain named in the call. An L2 source
chain on the deposit allowlist keeps the owner writer until it has a verifier. `getLightClient(chainId)` is
the client of a chain (`addr_none` if none), `isOwnerAnchorsEnabled(chainId)` the
per-chain writer state, and `getAnchorConfig()` the pair for the chain
deployed last — with clients on several chains, read the per-chain getters.
`deployLightClient` rejects a zero owner key (232) and unsupported chains (227)
before registering a client. Use Ethereum mainnet (1), Sepolia (11155111) or
Hoodi (560048). For Arbitrum Sepolia deploy the client for Sepolia.
A successful call queues deployment and initialization separately.
Check the recorded address and its `getConfig()` before disabling owner anchors.
The flip disables `setAcceptedBlockHash` for the selected chain; it does not
revoke the owner's configuration or upgrade authority. There is no direct
re-enable function in the current code. A bridge `updateCode` resets the
owner-anchor flags and recorded clients, so operators must restore configuration
and repeat the intended flips after upgrading. `setLightClientCode` alone keeps
recorded clients unchanged, but calling `deployLightClient` afterwards for the
same chain can replace its writer even while the owner-anchor flag is off;
`setL2VerifierCode` followed by `deployL2Verifier` does the same for an
Arbitrum chain's verifier. The light client's owner also retains `reAnchorCommittee`, `reAnchorCheckpoint` and `updateCode`.
The placed client accepts only the current Ethereum committee plus two hours of the previous
committee. After expiry, install a fresh owner-verified finalized checkpoint and current
committee; recover historical blocks by ancestry. See `docs/eth-light-client.md` for the tuple,
byte order, expiry and retention rules. Upgrading clears ancestry authorization for cached roots.
An owner who retains `updateCode` can install arbitrary replacement code,
including code that removes these checks. The current implementation cannot
constrain owner-selected replacement code, even if a migration preserves the
flags. Both owner keys therefore remain trusted after a flip.

| Path | Contents |
|------|----------|
| `exchange/` | Sources and a `Makefile` that builds them in place |
| `token/interface/ISubscriber.sol` | Copy of the token subscriber interface from acki-nacki; `eccBridge.sol` imports it as `../token/interface/ISubscriber.sol` |
| `0.81.0_compiled/exchange/` | `DepositVoucher.tvc`, `DepositVoucher.abi.json` |
| `0.80.1_compiled/exchange/` | `eccBridge.tvc`, `eccBridge.abi.json` |
| `0.81.1_compiled/exchange/` | `EthBeaconLightClient.tvc`, `EthBeaconLightClient.abi.json`, `ArbitrumBlockVerifier.tvc`, `ArbitrumBlockVerifier.abi.json` |
| `zerostate/` | `BridgeZerostateData.sol` with its artefacts, and `test_zerostate_init.py`, which tests `zerostate_init.py` one level up. The contract is never deployed: it builds the data cell the premined bridge is upgraded with |
| `EthBeaconLightClient.sol`, `EthKeccak.sol` | A separate, standalone variant of the light client with a settable bridge address (`_usdcBridge`). It is not part of the zerostate and not built by the `Makefile` |
| `place.json` | Manifest of every file's destination in acki-nacki, or that it stays here; `scripts/check_place_manifest.py` checks it against the tracked files |

The compiled artefacts are what goes into a zerostate. acki-nacki does not keep
its own copy: `contracts/an/place.json` lists every file that goes into an
Acki Nacki tree together with its destination there, and names what stays only
here — the standalone light-client variant (`EthBeaconLightClient.sol`,
`EthKeccak.sol`), the two `Makefile`s, the zerostate encoder's source
`BridgeZerostateData.sol` (only its compiled artefacts travel), the module's
own test, this README, and this repository's copy of `ISubscriber.sol`, which
acki-nacki keeps its own original of. acki-nacki's
`contracts/scripts/bridge_contracts.py` pins one commit of this repository and
places every file the manifest lists at the destination it names, before the
zerostate is generated, so a new contract or artefact only needs adding to
`place.json` — no edit on the acki-nacki side beyond moving the pin, and no
file list there to keep in step. `scripts/check_place_manifest.py` fails if a
tracked file under `contracts/an/` is left out of both lists, and if a
destination is not one of the few directories acki-nacki gives us —
`contracts/exchange/`, `contracts/zerostate/`, the two `*_compiled/exchange/`
folders and `contracts/scripts/bridge_*.py`, never
`contracts/scripts/bridge_contracts.py`, which is acki-nacki's own module and
the one that does the placing. A change here reaches a network only after that
pin is moved.

### Registering bridged currencies

Before opening deposits from a source chain, call
`setBridgeToken(chainId, evmToken, tokenId, maxTvl, dailyLimit, depositsEnabled)` as the AN owner.
USDC is registered under ECC id `3` and NACKL under id `1`; any other id is refused with `242`. Both sides must use the same ECC id and ERC-20 address. Amounts and limits use the token's base units. The association is
immutable; subsequent calls can raise `maxTvl` (lowering it is refused with `242`), change
`dailyLimit` (it must stay above zero, `242`) and the deposit switch, retaining outstanding
inventory. There is no per-transfer limit and no protocol constant above the owner's figures.
`getTokenDepositConfig(chainId, evmToken)` returns `(listed, tokenId, maxTvl, dailyLimit,
outstanding, depositsEnabled)` and `getTokenWithdrawalConfig(chainId, tokenId)` returns
`(listed, evmToken, maxTvl, dailyLimit, outstanding, depositsEnabled)`. An unregistered pair reads
`listed = false`, `maxTvl = 0`, `dailyLimit = 0` and deposits disabled; `outstanding` for id 3 is
still the chain's USDC counter. Closing or throttling deposits does not touch withdrawals.
`finalizeDeposit` reads the token from the `Deposit` log, and DepositVoucher
1.6.0 calls `confirmTokenDeposit` to mint its registered ECC currency. `initiateWithdrawal`
burns the attached currency and decrements only that currency's destination-chain inventory.
A withdrawal of any token whose recipient is not 20 bytes, the only form Circuit 4 proves, is
refunded with 246 before any burn or lock.

### NACKL

NACKL is Acki Nacki's own currency, so the bridge never mints or burns it
([`docs/NACKL-bridge-extension.md`](../../docs/NACKL-bridge-extension.md)). Register it with
`setBridgeToken(chainId, <ERC20 NACKL on that chain>, 1, maxTvl, dailyLimit, true)`. For NACKL
`maxTvl` is the most NACKL the bridge may hold locked for that chain.

- A NACKL `initiateWithdrawal` keeps the NACKL on the bridge: the lock. It adds the amount to the
  chain's NACKL `outstanding` (`getTokenWithdrawalConfig(chainId, 1)`) and to
  `getNacklLockedTo(chainId, evmBridge)`, the total ever locked for the EVM bridge the withdrawal
  is bound to. It is refunded with 235 when the chain's `outstanding` plus the amount would pass
  the owner's `maxTvl`, and with 247 above the daily limit.
- A NACKL deposit unlocks: the bridge sends NACKL it holds from that chain's locks.
  `finalizeDeposit` refuses one above the lock with 236 before accepting it, so the voucher stays
  unspent and the deposit can be finalized later. One that still finds the lock short when its
  voucher confirms it — another deposit took the lock first — is refused like any deposit the
  bridge cannot pay at that moment (see below).
- `mintAndSendTokenBridged` refuses id `1` with 242, and `getTotalBridged(1)` stays `(0, 0)`.
- `updateCode` carries the locks, the amounts locked for each EVM bridge and the daily
  withdrawal windows. From 1.17.0 the bridge starts with none of them.
- From 1.17.0, each token config keeps `maxTvl`, `outstanding` and the deposit switch, and its
  `dailyLimit` becomes the old `maxWithdrawal`, the largest payout one withdrawal could make
  before. `maxTransfer` is dropped. Set the intended `dailyLimit` with `setBridgeToken` after
  the upgrade.

The owner key can still replace the code with `updateCode`, and the bridge is a special account
that may mint ECC: only the node refusing `MintToken` and `BurnToken` with id 1 from this address
takes that away.

Historical 1.15.0 bridge upgrades used `getTokenUpgradeData` and an older outer
storage tuple. That procedure does not initialize the current eight-field
layout and is not supported as a direct upgrade to this build. The mainnet
first deployment uses a fresh dedicated account, as described below. Register
USDC for each source and configure trusted bridges, EVM bridges and anchors
before opening deposits. Voucher rotation on any already active network still
requires source cutover; there is no automatic block-number cutoff.

## Arbitrum blocks

A deposit made on an Arbitrum chain is finalized like any other: its block hash
has to be in the anchor set for that chain. `ArbitrumBlockVerifier` puts it
there without the owner.

An Arbitrum chain posts state assertions to its rollup contract on the parent
chain, and each `AssertionCreated` names the hash of the last Arbitrum block it
covers, M. Arbitrum keeps the hashes of its last 393 168 blocks in the EIP-2935
history contract `0x0000F90827F1C53a10cb7A02335B175320002935`. So M's state
holds the hash of every block N up to 393 168 blocks behind M, about 27 hours at
0.25 s a block. `proveBlock(l1Header, txIndex, receiptProof, l2Header,
accountProof, blockNumber, storageProof)` checks each piece with `KECCAK256`:

1. The receipt of transaction `txIndex` in the parent-chain block `l1Header`
   holds an `AssertionCreated` from the verifier's rollup. Its data word 13
   (`afterState.globalState.bytes32Vals[0]`) is M.
2. `l2Header` hashes to M. Under M's state root, `accountProof` and
   `storageProof` (an `eth_getProof` answer at M) give history slot
   `blockNumber % 393168`, which holds N's hash.

The verifier then sends `acceptBlockHashFromL2Verifier(l2ChainId,
parentBlockHash, blockHash)` to the bridge. The bridge takes it only from the
verifier it recorded for that chain (`ERR_INVALID_SENDER` (207) otherwise), and
only if the parent-chain block is already in that chain's anchor set
(`ERR_UNKNOWN_BLOCK` (224) otherwise). The message bounces and the verifier
stores nothing, so after a 224 the same call succeeds once the light client
has admitted that block.

`proveBlock` is permissionless: the hashes are the authorization. Like the
light client, the verifier pays its own gas and mints the shell for it. One
call on Arbitrum One data costs about 0.55M gas against the 10M
per-transaction limit (`scripts/l2-block-proof-bench`). The verifier's
errors are 300–307 from `EthTrie` and 310–315 from the verifier, named at the
top of each source file.

| Chain | `l2ChainId` | Parent chain | Rollup (`SequencerInbox.rollup()`, 2026-10-25) | Assertions |
|---|---|---|---|---|
| Arbitrum Sepolia | 421614 | Sepolia, 11155111 | `0x042b2e6c5e99d4c521bd49beed5e99651d9b0cf4` | about every 30 min |
| Arbitrum One | 42161 | Ethereum, 1 | `0x4dceb440657f21083db8add07665f8ddbe1dcfc0` | about every hour |

**The trust assumption.** The verifier accepts an assertion as soon as it is
posted, not when the rollup confirms it. A hash it admits stays in the anchor
set: the verifier has nothing like the light client's
`forgetBlockHashFromLightClient`, and a successful challenge neither removes
the hash nor undoes a deposit already finalized. What stands behind an
assertion is what posting it costs, read from each rollup on 2026-10-26:

| Rollup | Who may post (`validatorWhitelistDisabled()`) | Stake (`baseStake()`) | Confirmed after (`confirmPeriodBlocks()`) |
|---|---|---|---|
| Arbitrum One | anyone | 3 600 WETH | 45 818 blocks, about 6.4 days |
| Arbitrum Sepolia | whitelisted validators only | 36 of a test token (`0xefb383126640fe4a760010c6e59c397d2b6c7141`) | 20 blocks, about 4 minutes |

On Arbitrum One a false assertion locks 3 600 ETH, none has ever been posted,
and the owner's USDC `tvlCap` of that chain's bridge bounds what one could
take. That holds only while the cap stays below the stake and a challenged assertion loses
it. On Arbitrum Sepolia nothing of value backs an assertion, only the
whitelist: use its verifier on test networks only.

Read the rollup address from the chain's `SequencerInbox.rollup()` rather than
from a list: Arbitrum Sepolia's rollup moved when it switched to BoLD, and
Arbitrum's docs still name the old one. The verifier keeps the address it was
initialized with, so a move needs new verifier code: the same code under the
same salt is the same account, already initialized.

A deposit in block N can be proven once an assertion with M at or after N is
posted and the light client has admitted the parent-chain block that holds it
(Ethereum finality, about 13 minutes). It has to be proven before M runs more
than 393 168 blocks past N.

### Deploying a verifier

1. The zerostate installs the verifier code. On a bridge without it, send
   `setL2VerifierCode` with the code of
   `0.81.1_compiled/exchange/ArbitrumBlockVerifier.tvc`.
2. Deploy a light client for the parent chain first: its accepted blocks are
   what the verifier's assertions are checked against.
3. `deployL2Verifier(421614, 11155111, 0x042b2e6c5e99d4c521bd49beed5e99651d9b0cf4)`
   for Arbitrum Sepolia, or `deployL2Verifier(42161, 1,
   0x4dceb440657f21083db8add07665f8ddbe1dcfc0)` for Arbitrum One. The bridge
   deploys the verifier at the address of its code salted with `l2ChainId`,
   with 10 vmshell, and initializes it with 2. Without the code it throws
   `ERR_L2_VERIFIER_UNSET` (237). Re-running it with the code of the recorded
   verifier throws `ERR_L2_VERIFIER_DEPLOYED` (238): that code reaches the
   same account, which keeps the rollup and parent chain it was first given.
   A new rollup address or parent chain needs new verifier code (see above),
   which deploys at a new address and replaces the recorded verifier.
4. Check `getL2Verifier(l2ChainId)` on the bridge, which returns the address
   and the parent chain, and `getConfig()` on the verifier.
5. When the verifier is admitting blocks, turn the owner writer off for the
   parent chain (`disableOwnerAnchorsOn(parentChainId)`, or
   `bridge-owner flip-owner`), then `disableOwnerAnchorsOn(l2ChainId)` for the Arbitrum
   chain. In the other order the second call throws
   `ERR_PARENT_OWNER_ANCHORS_ENABLED` (240). On a closed Arbitrum chain,
   `deployL2Verifier` throws 240 too for a parent chain the owner still
   anchors.

The verifier code and the recorded verifiers are not carried through
`updateCode`. After a bridge upgrade, repeat steps 1 and 3 with the arguments
the verifier was first deployed with. The verifier account already exists at
the same address, so the deploy and `initialize` fail on it and bounce, and the
bridge records the address again, with the `parentChainId` of this call: the
upgraded bridge has no record to refuse it against, so check `getConfig()` on
the verifier against `getL2Verifier` (step 4).

`eth-lc-relayer arbitrum-anchors` calls `proveBlock`; see section 9 of
`crates/deposit-relayer-daemon/docs/operator_runbook.md`. It needs the state
at M, and M is already 30 minutes (Arbitrum Sepolia) or an hour (Arbitrum One)
old when its assertion lands, which is more state than an ordinary node keeps.
M is always the last block of a batch, and the batch is posted to the parent
chain's `SequencerInbox` within a minute of M. So the relayer rolls forward: on
each `SequencerBatchDelivered` it takes M's header and one `eth_getProof` for
the slots of the deposits still waiting, 40–60 s after M. The Arbitrum node has
to keep M's state that long: public endpoints keep about 128 blocks, half a
minute, and miss many batches; a free Alchemy key keeps it. When an assertion ends at that block, it calls
`proveBlock` with the parent-chain receipt.

## Transfer and network limits

Acki Nacki sets no per-transfer limit on deposits or withdrawals; an amount only
has to fit `uint64` (a larger withdrawal is refunded with 214).
Each L1 bridge refuses a deposit that would take `treasuryBalance` (deposited
principal minus completed payouts) past the owner's USDC `tvlCap` (set with
`setTokenLimits`, `USDC_TVL_CAP` at deploy), including principal
supplied to Aave. Owner `fundTreasury` and `migrateTreasury` top-ups are not
checked against that cap. Yield and
direct token donations do not increase that counter or its capacity.
`MAX_DEPOSIT_AMOUNT = type(uint64).max` remains the deposit width guard.

The USDC TVL cap is checked on the EVM bridge only; AN stores the USDC `maxTvl`
but checks it nowhere. NACKL's TVL is checked on AN only, where NACKL is locked:
`initiateWithdrawal` refunds with 235 when the chain's locked NACKL plus the
amount would pass the owner's `maxTvl`.

Withdrawals (AN → EVM) of every registered currency have an owner-set daily
limit per destination chain and currency, the `dailyLimit` of `setBridgeToken`.
The bridge keeps the amounts withdrawn in hourly buckets (`block.timestamp /
3600`) and sums the current hour and the 24 before it, as `WithdrawalWindow.used`
does on EVM for every token. A withdrawal that would take that sum past `dailyLimit` is refunded
with 247 (`ERR_DAILY_LIMIT`) and counts for nothing; a successful one adds its
amount to the current hour. An amount leaves the window 25 hours after the hour
it was withdrawn in. The buckets are a ring of 25 slots per (chain, currency),
slot `hour % 25`, so storage does not grow with time. Raising or lowering
`dailyLimit` applies to the next withdrawal; amounts already in the window stay.
USDC to a chain where USDC is not registered reads `dailyLimit = 0`, so it is
refunded with 247 until the owner registers it. Deposits (EVM → AN) have no
rate limit. `getWithdrawalWindow(chainId, tokenId)` returns `(dailyLimit, used)`.

`getDepositLimits(chainId)` returns the USDC `maxTvl`, `dailyLimit` and
`outstanding` in base units; before USDC is registered for the chain the first
two read 0. `confirmDeposit` and `fundTreasury` increase that chain's
outstanding amount. A successful `initiateWithdrawal` decreases the
destination chain's amount. A deposit that no longer fits when its voucher confirms it (another
NACKL deposit took the lock first) is refused: the bridge emits `DepositRefused`
with the reason (236 or 241) and calls the voucher's `release`, which
deletes the voucher, so the same deposit can be finalized again once there is
room.
There are no deposit reservations or permanent voucher registry. A repeated
finalization deploys the same voucher, whose consumed constructor prevents another
confirmation. Trust only one funded L1 bridge per chain for this accounting.
For that pair,
`L1 treasuryBalance = AN outstanding + unconfirmed deposits + unpaid burns`.
Thus confirming a valid pending deposit cannot exceed the L1 cap; simultaneous
finalizations need no reservation. Pause deposits and drain pending transfers
before rotating the trusted L1 contract. Initial backing and later treasury
top-ups preserve this identity when AN credits the same new principal that
the paired EVM treasury received. See *Crediting treasury backing* below.

AN finalization checks the token after the receipt proof, since the amount and
token come from it, so the bridge pays for the proof of a deposit it refuses. A
withdrawal to a chain with no EVM bridge set, one that does not fit `uint64`,
one that would burn more than bridged minted less bridged burned, one that
exceeds its destination chain's outstanding amount, a NACKL lock past `maxTvl`,
or one past the daily limit returns the attached ECC without burning it and
emits `WithdrawalRefused` instead of `WithdrawalInitiated`. That event carries
the same fields except `dstBridge`, plus `reason` — the error code the call
would have thrown had the refusal thrown: 239, 214, 233, 236, 235 and 247 for
these cases in that order. It calls `ensureBalance()` and sends back `min(msg.value, 0.1 vmshell)`;
it uses no `rawReserve`.
`ensureBalance()` is free. Dapp 0 contains only system contracts, and mainnet
has an unlimited dapp configuration deployed for dapp 0. Withdrawal messages
arrive from another dapp id, so SHELL sent back to that dapp is burned.

External messages use expiring message hashes instead of a shared increasing
timestamp. `expire` must be in the future and less than five minutes ahead of
block time (errors 402 and 401); an identical recorded message is rejected with
400. Changing `time` cannot block another sender or the owner. These hashes
expire; voucher identity remains the deposit double-mint protection. CLI and
relayer finalizations cap expiry at 240 seconds; uncertain CLI sends reuse the
same BOC while valid.

### An aborted confirmation

A voucher's confirmation has two outcomes: the bridge pays the deposit, or it
refuses it and releases the voucher (above). It does not abort while the bridge
and the network are set up as this document describes. When it does abort, the
voucher is spent, nothing is paid, and the deposit cannot be finalized again
at that voucher; the CLI ends with exit 37, and `deposit-relayer` rejects the
deposit, or on the wallet path parks it for the bridge owner (`needs_owner`). The causes are on the operator's side or the network's:

- The owner replaced the voucher code (`updateCode` with a non-empty
  `userCell`) while the confirmation was on its way. The bridge then expects
  another voucher address and throws 207. *Upgrading the bridge* says to finish
  every deposit first.
- The network no longer lists the bridge among its special accounts. Minting
  is an action of such an account only, so the transaction's action phase
  fails.
- The bridge has no SHELL for the payout. `ensureBalance()` mints it against
  the credit of dapp 0, which is unlimited on mainnet; on a network where that
  credit is limited and spent, the action phase fails for lack of funds.
- The chain's outstanding amount was written near `2^128` before 1.21.0 and an
  upgrade carried it over: adding the deposit to it overflows (exit 4).
  *Upgrading the bridge* says to check the counters before deposits resume.
- The network's gas price (config parameter 21) rose so far that the 0.5 vmshell
  the voucher sends with the confirmation no longer buys the gas the bridge
  spends before it accepts the message, about 10,600: the compute phase runs
  out of gas (-14). At the prices the node ships today the message buys about
  509,000: the first 10,000 at a flat price, the rest at about 1,000 nanovmshell
  each. So the per-unit price has to rise some 300 times with the flat price, or
  some 800 times alone; it comes with a node release, with no change in this
  repository.

Fix the cause first: until then every confirmation ends the same way. The
aborted deposit itself has no call bound to it, and the owner's mint below
knows nothing of deposits, so the owner has to rule out a second payout by
hand. The abort shows one thing only: the voucher at the address the deposit
had under the voucher code of that moment paid nothing. Under any other voucher
code the same deposit has another, unoccupied address, and while its EVM bridge
is a trusted source anyone can finalize it there and get it paid. That is the
case after the first cause above, and after any later change of the voucher
code. So, before paying the deposit by hand, in this order:

1. Establish whether both the voucher code and its initial-data layout are
   unchanged from the release that deployed the aborted voucher. The code hash
   from `getDepositVoucherCodeHash()` alone does not establish this: compare the
   release's voucher ABI fields and the bridge's `encodeStateInit` layout too.
   If either changed, or unchanged layout cannot be established, the deposit's
   EVM bridge must not remain a trusted source: `isTrustedL1Bridge(chainId,
   l1Bridge)` must answer `false` (`setTrustedL1Bridge(chainId, l1Bridge, false)`
   otherwise), and it stays untrusted. This is the source-cutover rule in
   *Upgrading the bridge*. Only when both code and initial-data layout are
   unchanged does the spent voucher retain the same address and block another
   finalization; in that case the source may stay trusted: go on with step 3.
2. Then let every finalization the bridge accepted before that run to its end.
   `finalizeDeposit` checks the source when it accepts the call; the voucher's
   confirmation that follows does not check it again. A call accepted just
   before the source was closed therefore still pays, and can do so after the
   events were looked at. List the bridge's transactions from the first change
   of voucher code or initial-data layout after the aborted voucher was deployed up to the
   transaction that closed the source: the `setTrustedL1Bridge` of step 1, or
   the earlier call that left it untrusted (an `updateCode` empties the list
   of trusted sources). For each `finalizeDeposit` among
   them whose message to a voucher address carries this deposit's `depositId`,
   `contractAddr` and `chainId`, follow that message to the transaction that
   handled it, and that transaction's `confirmTokenDeposit` to the bridge
   transaction that ran it. Wait until every one of these bridge transactions
   exists. A message handled without deploying a voucher — one stood at the
   address already — sends no confirmation, and its finalization is over.
3. Only then check that the bridge has not paid the deposit meanwhile: none of
   its `DepositFinalized` events (external messages to `:…026b`) carries the
   deposit's `chainId`, `contractAddr` and `depositId`. If one does, the
   deposit is paid and there is nothing left to settle.
4. Then rule out a payout made by hand already. The owner's mint emits
   `UsdcMinted(recipient, value)`, which names neither the deposit nor the
   nonce, so step 3 does not see an earlier manual payout: one whose answer
   was lost, or one another operator made from the same exit 37 report. Keep
   one record for everybody who holds the owner key, keyed by the deposit's
   `(chainId, contractAddr, depositId)`, write the nonce into it before the
   call is sent and the transaction after it — `mintNonce`, the only field `getNonces()` returns, is the
   last one used, and the call takes the next. A nonce stands in the record for one deposit only. Two operators
   paying two deposits would otherwise both take the next nonce, and where
   the recipient, the amount and the chain are the same the two calls are
   one: it runs once, and each operator reads it as their payout. So manual
   payouts are made one at a time, across all deposits: the next nonce is
   chosen only when the record shows what became of every nonce before it,
   and the next payout starts only after the transaction of this one is
   read. A deposit that has a record already is not paid with a new nonce:
   find out what became of the recorded one first. The bridge takes
   `mintNonce + 1` and nothing else, so one transaction at most ever moved the
   counter to that nonce. Calls that carry it can be many: a call that aborted
   left the counter where it was, and the next call took the same number. So a
   call with the right arguments proves no payout, and a call that failed is
   no reason to pay again. While `mintNonce` is still below the recorded
   nonce, no call with it ran to the end, and it is sent again with the same
   nonce. Otherwise find the one bridge transaction that did not abort and
   moved `mintNonce` to it, and read what it paid: the currency, the amount
   and the recipient of the transfer it sent, and the `chainId` of its call.
   If that is the recorded payout, the deposit is settled. If it is another
   mint, the payout did not run: record the next nonce and send.

Only then, for USDC, the owner settles it with `mintAndSendBridged(recipient,
value, nonce, chainId)`, which credits the deposit's source chain as well as
the global bridged total. It has no transfer limit, only the `uint64` width
guard, and no deposit-id deduplication: match the deposit's recipient, amount
and EIP-155 chain id exactly, once. A second call, a wrong amount, or a mint
for a deposit that is finalized as well, credits bridged inventory the EVM
treasury does not hold. For NACKL no call pays it out —
`mintAndSendTokenBridged` refuses id 1 — so the locked NACKL is released only
by new bridge code; the first three steps apply to it all the same.

### Which EVM bridge pays a withdrawal

`WithdrawalInitiated` names the EVM bridge that may pay it: `dstBridge`, the
address the owner set for the destination chain with
`setEvmBridge(dstChainId, evmBridge)` (read back with `getEvmBridge(dstChainId)`,
0 if unset; `evmBridge = 0` clears it). Circuit 4 publishes those bytes of the
event, and `AckiNackiBridge.withdrawByProof` refuses a proof naming any address
but its own (`WrongDstBridge`). A withdrawal to a chain with no EVM bridge set is
refused with 239 and burns nothing.

`setEvmBridge` decides where every later burn to that chain is paid; a burn
already made stays bound to the bridge it named. When an EVM bridge is replaced,
`setEvmBridge(dstChainId, 0)` closes withdrawals to that chain while the old
bridge pays the burns bound to it, and `setEvmBridge` with the new bridge reopens
them once the principal has moved — the order is in `docs/aave-yield.md`,
"Replacing a bridge on the same chain".

On the EVM side `migrateTreasury` moves USDC. NACKL (id 1) is not held in custody:
`migrateToken(1, successor)` hands the NACKL token's minter to the successor. The contract
checks that the successor lists the same token with a daily withdrawal limit no lower than the
old listing's (`NacklSuccessorNotReady`, `SuccessorWithdrawalLimitTooLow`); the operator calls it only
once `getNacklLockedTo(chainId, oldBridge)` here equals the old bridge's `nacklState().minted`
(`docs/NACKL-bridge-extension.md`, NB-HO-3). Until then the successor refuses NACKL payouts with
`NacklNotMinter`, leaving their nullifiers unspent, so they are sent again after the handover; the
old bridge refuses them with `NacklMinterGone` once it has handed over. For any other listed token
`migrateToken(tokenId, successor)` moves its custody and liabilities together, with nothing
minted here, and the new bridge must list the token under the same id, with a daily withdrawal limit no
lower than the old listing's (`FundedTokenMismatch`, `SuccessorWithdrawalLimitTooLow`). All of them
run on the paused old bridge, and the registry here does not change. A token left behind strands later burns:
`setEvmBridge` binds every currency on a chain to one address, so the old bridge
refuses them with `WrongDstBridge`, and the new one with
`WithdrawTreasuryShortfall` if its liabilities fall short, with the ECC already
burned.

Like `_trustedL1Bridge`, the binding is not carried through `updateCode`: after
an upgrade every withdrawal is refused with 239 until the owner calls
`setEvmBridge` again for each chain.

### Crediting treasury backing

For USDC already in circulation as ECC on Acki Nacki, first confirm that the
bound EVM bridge received new USDC through its `fundTreasury(amount)`. Then
the AN owner calls `fundTreasury(chainId, tokenId, amount, nonce)` with that exact
increment and token id 3. Amounts are in base units (micro-USDC). The call
increases the global credited inventory and the selected chain's outstanding
by the same amount. The burned counter, withdrawal window, settlement nonce,
and circulating ECC supply stay unchanged.

Use one AN credit per EVM top-up. The owner reconciles the EVM receipt against
the AN accounting before crediting it. Message replay protection rejects an
identical signed message within its expiration window. Set `nonce` to
`getNonces().mintNonce + 1` for a new credit; it shares the sequence with owner
mint operations. Persist that nonce with the EVM receipt before signing. If
submission times out, reconcile the nonce and balances, and retry with the
same nonce, including when signing a fresh message. A successful credit
consumes it, so a re-signed retry fails with 215, including after an upgrade.
Never allocate a fresh nonce merely to retry the same receipt: that denotes
a new credit. Deposits are already credited through voucher confirmation.

The call requires a bound payout bridge and the token's registration on the
same chain. NACKL uses lock accounting and is ineligible. Zero amounts fail
with 204. Each resulting credited counter must fit under the existing
owner-accounting ceiling of `2^127 - 1` (214), leaving room for subsequent
voucher confirmations. The usual daily and per-withdrawal checks apply when
the new backing is spent.

A chain whose existing outstanding counter disagrees with custody needs
separate reconciliation. Compare it with
`EVM treasuryBalance - unconfirmed deposits - unpaid burns`. Using
`fundTreasury` to repair a chain-only deficit would credit the global
inventory again. Historical pre-split layouts require a separately reviewed migration.
The dedicated bridge does not decode Exchange or combined-bridge payloads.

### Deployment

Deploy the bridge as a fresh pair with initial accounting encoded by
`BridgeZerostateData`. All per-chain token counters, including USDC, live in
`_bridgeTokens[chainId][tokenId].outstanding`; there is no separate USDC table.
Set the initial USDC backing when the EVM treasury already holds it;
`usdcChainId` assigns the unburned inventory to that chain's token record.
The zerostate registry uses format 2 and is not enabled for deposits until
the initializer registers its paired token and limit.

The dedicated bridge retains its eight-field upgrade envelope. New writes carry all
counters in the registry and leave the old dictionary slot empty. When loading
pre-registry or format-1 state, the old USDC dictionary is authoritative:
its values replace the previously unused USDC registry values. A missing old
entry means zero. Counters for lanes not yet registered are preserved in
inactive token records; registration preserves them. Other token counters,
nonces, locks, windows and replay hashes are retained. Historical pre-split
layouts still require a separately reviewed migration.

Do not downgrade format-2 state to older builds that only understand the old
registry formats. Install the matching encoder and bridge artifacts together.

#### Coordinated upgrade to 1.24.0

The persistent storage layout differs from released `eccBridge` 1.23.0.
`deposit-relayer` reads `_depositVoucherCode` with its built-in bridge ABI;
its released binary must not run against the new layout. Released CLI
`deposit` commands refuse version 1.24.0 until the CLI is updated.

1. Stop every `deposit-relayer` instance and CLI deposit/finalize/resume job.
   Retain their operation state. Build the replacement relayer and
   `ackinacki-bridge` CLI from the same commit as the new bridge, but keep
   them stopped while the old bridge is deployed.
2. Deploy the dedicated account at `1c` with the matching encoder and artifacts;
   leave the legacy Exchange at `1a` unchanged. For later dedicated-bridge
   upgrades, use only its matching eight-field payload. Complete the
   token, trusted-bridge and light-client configuration described here.
   Check that `getVersion` reports `1.24.0` and that the configured voucher
   code hash matches the matching build.
3. Install and start the matching relayer and CLI binaries, then resume
   saved deposit operations. Do not mix the released 1.23.0-layout relayer
   with the new bridge, or the new-layout relayer with the old bridge.

The CLI supports the compatible getter interfaces of 1.20.0 through 1.24.0;
it uses its bundled voucher code after checking `getDepositVoucherCodeHash`,
rather than reading the bridge storage. This `deposit-relayer` build requires
`eccBridge` 1.24.0: it checks `getVersion` at live daemon startup, before
decoding bridge storage, and before sending or signing deposits. An unreadable
version prevents the operation; a different version or contract name stops
the daemon with `incompatible bridge storage`. This also applies to
`finalize-one` and the wallet path, including cached voucher code.
The relayer's storage ABI still requires the coordinated order above. Stop
old relayers explicitly: already released binaries have no bridge-version gate
and cannot be protected by installing a new binary elsewhere.

`mintAndSendBridged(recipient, value, nonce, chainId)` is the owner's mint for
a deposit whose confirmation aborted; *An aborted confirmation* above says when
that happens and how to use it. The USDC TVL is checked on the EVM bridge only.

Before replacing a funded pair, stop new deposits, finish every pending deposit
and withdrawal, and verify the old books are empty. Pause every old L1 bridge
and check `paused() == true` before enabling its replacement. Never run two
funded payout contracts for the same AN identity and destination chain. Moving
custody and consumed withdrawal nullifiers is a separate migration: complete it
before funding a replacement that accepts the same AN history, or use a fresh
AN identity/history. That migration is not implemented.

## Rebuilding

    make -C contracts/an/exchange SOLD_0_80_1=/path/to/sold-0.80.1 SOLD_0_81=/path/to/sold-0.81.0 SOLD_0_81_1=/path/to/sold-0.81.1

The `.tvc` metadata of the tracked artefacts records `sold` 0.80.1 for
`eccBridge.tvc`, 0.81.0 for `DepositVoucher.tvc` and 0.81.1 for
`EthBeaconLightClient.tvc` and `ArbitrumBlockVerifier.tvc`, which is why the
compiled folders carry those names. Any other compiler changes the code hash, so
the `Makefile` builds each contract with its own compiler, `SOLD_0_80_1`,
`SOLD_0_81` or `SOLD_0_81_1`, and stops when a variable is unset or the binary
reports a different version. CI rebuilds all four with the released compilers
and compares them byte for byte with the tracked artefacts.

`eccBridge`, the light client and the verifier call `gosh.keccak256`. The light
client and the verifier are built with
[`gosh_0.81.1`](https://github.com/gosh-sh/TVM-Solidity-Compiler/releases/tag/gosh_0.81.1);
`eccBridge` with
[`gosh_0.80.1`](https://github.com/gosh-sh/TVM-Solidity-Compiler/releases/tag/gosh_0.80.1),
the 0.80 line with `KECCAK256`: 0.81.x emits events with another external
outbound header (tag `$110110`), and the withdrawal proof (Circuit 4) is built
for the 0.80 one, `ext_out_msg_info$11`. CI
checks that the `WithdrawalInitiated` the tracked `eccBridge.tvc` emits has that
header. `DepositVoucher` stays on 0.81.0 because its code is part of every voucher's address:
it reaches the bridge through an interface, not by importing `eccBridge.sol`, so 0.81.0 still
builds it. The bridge does not import the verifier,
only `ArbitrumBlockVerifierDeploy.sol`, a contract with the verifier's state
variables and the two calls the bridge makes. Keep the
two contracts' state variables identical: the bridge lays out the verifier's
initial data, and so its address, from the deploy surface. `sold` 0.82.0 does not
compile the bridge. The bridge keeps the voucher's code in its data, and the
zerostate installs the light client's code into the bridge, so replace the
rebuilt artefacts together.

Editing `BridgeZerostateData.sol` is a separate rebuild:

    make -C contracts/an/zerostate SOLD=/path/to/sold

and its rebuilt `.tvc` / `.abi.json` are committed too.

Before committing new artefacts:

    scripts/check_voucher_abi_consistency.py
    scripts/check_zerostate_data_encoder.py

`scripts/test_an_bridge_limits.py` runs the bridge on `tvm-debugger` (`TVM_DEBUGGER`, a build
with `KECCAK256`): `finalizeDeposit` against real Arbitrum Sepolia receipts and synthetic blocks
from `scripts/deposit-receipt/vectors.py`, including foreign emitters, other events, altered
logs, unanchored blocks, failed transactions and tampered proofs.

## Two pause domains

Custody on Arbitrum (USDC in `AckiNackiBridge`, some of it in AAVE) and the ECC
ledger on Acki Nacki are two books. Each side has its own stop switch, and
neither reaches the other:

- Arbitrum: `AckiNackiBridge.pause()` / `unpause()`. While `paused` is true,
  `deposit`, `verifyBlock`, `applyBkSetUpdate` and `withdrawByProof` revert
  `BridgePaused`. Owner AAVE management stays available so funds can be moved
  out of the pool.
- Acki Nacki: `eccBridge.setPaused(true)`, read back with `isPaused()`.
  `finalizeDeposit` and `initiateWithdrawal` throw 231 until it is lifted.
- Circle can freeze the USDC contract itself. That is a third control, not
  wired to either bridge.

Pausing Ethereum does not pause Acki Nacki, and `setPaused` does not pause
Ethereum. An incident that must stop both directions of the bridge has to
flip **both** owner switches. There is no single stop switch (QC-AN-J5).

## Upgrading the bridge

### Mainnet first-release boundary

**Deployment scope confirmed by the owner on 2026-12-15:** mainnet runs
`Exchange` 1.0.4 in TIP-3 exchange mode. The EVM bridge and the voucher-based
mainnet deposit path have not been deployed. Consequently, there are no old
mainnet EVM deposit vouchers to update, drain or migrate for this release.
This is the owner's deployment statement, not an inventory of other networks.

**Do not update a mainnet voucher before the mainnet bridge release.** There is
no such voucher deployment in the existing Exchange. Prepare and review the
bridge, voucher and CLI artifacts off-chain now; install the approved pair as
part of the first mainnet bridge release, before enabling EVM deposits.
Version numbers are assigned at release. The current source version strings
must not be used to distinguish the old voucher from the new payout code.

The first release procedure is:

1. Pin the reviewed bridge TVC and voucher TVC from the same commit, together
   with their ABIs and the matching CLI. The voucher must implement `pay`.
   Compare the actual voucher code-cell hash with `EXPECTED_VOUCHER_CODE_HASH`
   in `crates/ackinacki-bridge/src/deposit/identity.rs`.
2. Initialize the dedicated EVM bridge at `0:` followed by 32 `1c` bytes.
   Leave the original `Exchange` 1.0.4 at `0:` followed by 32 `1a` bytes
   unchanged, including its TIP-3 wallet and exchange operations. This is a
   first deployment, not an Exchange migration; no old mainnet EVM vouchers exist.
3. Install the approved bridge and voucher pair on the dedicated account.
   The constructor takes only `pubkey`. `BridgeZerostateData.getBridgeData`
   takes `(pubkey, mintNonce, mintedKeys, mintedValues, burnedKeys, burnedValues,
   usdcChainId, depositVoucherCode)`. Verify its payload against `eccBridge.onCodeUpgrade`.
   The upgrade tuple is `(pubkey, mintNonce, totalMintedBridgeByToken,
   totalBurnedBridgeByToken, depositVoucherCode, userCell, legacyOutstanding, messages)`.
4. Check `getDepositVoucherCodeHash()` against the compiled release artifact,
   regenerate deterministic voucher fixtures using an independent TVM oracle,
   and configure the registry and EVM source before enabling deposits.
   New EVM deployments and proof account bindings must target `1c`; existing
   deployments with immutable `1a` bindings do not acquire this binding automatically.

The node initialization context is `ctxv2` and has no `usdc_wallet` entry.
Do not pass the legacy Exchange wallet or its counters into this context.
The dedicated bridge's manual-settlement `mintNonce` is independent of the
legacy Exchange's mint nonce 408 and accumulator nonce 118 observed in the
historical mainnet snapshot. Those are historical readings, not initialization
values or current deployment defaults. `getNonces()` has no accumulator field.

The dedicated bridge retains manual settlement `mintAndSendBridged`.
`getTotalBridged(tokenId)` reports minted and burned inventory; `getNonces()`
returns only `mintNonce`. Exchanger APIs
`onTransferReceived`, `mintAndSend`, `mintAndSendAccumulator`, `triggerTransaction`,
`getUsdcWallet` and `getTotalMinted` are removed from the dedicated bridge.
Voucher-mediated payout remains unchanged. Historical snapshots and legacy
Exchange ABI fixtures retain their original addresses and layouts.

### Later upgrades and networks with existing EVM deposits

The mainnet first-release statement must not be applied to a network that
already has finalized EVM deposits. Voucher addresses depend on their code and
initial-data layout. Keeping both preserves the existing replay markers;
changing either does not. This bridge has no on-chain block-number cutoff and
no global registry of finalized deposit identities.

For a later voucher-code rotation, stop deposits at each old EVM source and
finish all accepted deposits before upgrading. After rotation, trust only new
EVM source contracts whose deposits were never finalized under the old voucher
code. Never re-admit an old emitter whose deposits were finalized. Follow the
same rule for accepted-block anchors and relayer state. If that source cutover
cannot be completed, do not rotate the voucher code under this procedure.
This is an operator procedure, not an automatically enforced block cutoff.

Older pre-payout 1.20.0/1.21.0/1.22.0 artifacts preserved the release-only 1.6.0
voucher when `userCell` was empty. That historical recipe does not install this
branch's `pay`-capable voucher, even though its release version is not yet
assigned. Do not mix artifacts selected only by those version strings.

Before resuming deposits after an upgrade, reconcile `getDepositLimits(chainId)`
and `getTotalBridged(tokenId)` against custody and transfers in flight.
Older code could carry an outstanding counter near `2^128`, where the next
USDC confirmation could overflow after spending its voucher. Resolve existing
discrepancies before re-admitting the source bridge.

**What `updateCode` keeps.** The owner key, the settlement mint nonce
and per-token totals, each chain's outstanding amount, the replay-protection
messages, the voucher code (or the one in `userCell`), the token registry, the
NACKL locks and the withdrawal windows. Everything else starts empty, and the
owner restores it after the upgrade:

- the trusted EVM bridges (`setTrustedL1Bridge`); deposits fail with 222 until
  then. Re-admit a previously finalized source only if both voucher code and
  initial-data layout are unchanged; otherwise apply the new-source cutover
  above. Each admitted address must retain its original chain binding;
- the EVM bridge that pays each chain's withdrawals (`setEvmBridge`);
  withdrawals are refused with 239 until then;
- the accepted block hashes: a deposit not yet finalized fails with 224 until
  its block is admitted again;
- the light-client code and clients (`setLightClientCode`,
  `deployLightClient`) and the Arbitrum verifier code and verifiers
  (`setL2VerifierCode`, `deployL2Verifier`, see Deploying a verifier);
- the owner-anchor flips: owner anchors are on for every chain until
  `disableOwnerAnchorsOn` is repeated, after the chain's client or verifier;
- the pause: a paused bridge runs unpaused from the upgrade until
  `setPaused(true)`.

The voucher's code can also change by accident: rebuilding `DepositVoucher.tvc`
with a different compiler yields a different code hash.
`getDepositVoucherCodeHash()` reports the stored code cell — compare it against
its release artifact before and after an upgrade. It does not identify the
initial-data layout compiled into the bridge; compare that layout separately
before concluding that an existing deposit keeps the same voucher address.

## The zerostate module

`zerostate_init.py` brings a premined `eccBridge` to the state a fresh chain
needs: it builds the data cell with `BridgeZerostateData`, upgrades the premine
stub to the bridge's code, seeds the trusted L1 bridge and binds withdrawals to that chain to it, installs the
light-client and Arbitrum block verifier code, and writes the account into the
zerostate. acki-nacki places
it next to the contracts and calls `initialize(ctx)` while generating a
zerostate, so a new setup call or a new storage field is a change in this
repository alone.

Set `BRIDGE_ZS_L1_BRIDGE` to the fresh paired L1 bridge's nonzero `0x` address
before generating a zerostate. It is both the trusted L1 bridge for deposits and
the EVM bridge withdrawals to `BRIDGE_ZS_L1_CHAIN_ID` are bound to. There is no default: missing or malformed values
stop generation before any account is changed. `BRIDGE_ZS_L1_CHAIN_ID` defaults
to Sepolia (`11155111`); set it to the deployment's EIP-155 chain id for another
network.

To start with USDC backing that is already in the EVM treasury for circulating
ECC[3], supply these values before generating the zerostate:

- `BRIDGE_ZS_INITIAL_USDC_BACKING` is the matched principal in micro-USDC. It
  defaults to zero. A positive amount requires the associated chain id to be
  nonzero and both settings below to be present.
- `BRIDGE_ZS_USDC_TOKEN` is the paired EVM USDC token's nonzero `0x` address.
- `BRIDGE_ZS_USDC_DAILY_LIMIT` is the initial AN withdrawal limit in micro-USDC.

The encoder stores the amount in credited USDC inventory with zero burned and
in the paired chain's outstanding counter. For positive backing, generation
also registers the USDC withdrawal lane with its daily limit, reported
`maxTvl` of zero, and deposits initially closed. Withdrawal capacity is
available on the first block under the normal withdrawal checks. The module
requires the node's context version 2 schema; `usdc_wallet` is not a Bridge input.

    python3 contracts/an/zerostate/test_zerostate_init.py
    scripts/check_zerostate_data_encoder.py

AN `maxTvl` cannot decrease after registration, and AN no longer bounds deposits by it.
To restrict new deposits, close them on EVM
(`setTokenDepositsEnabled`) or lower the EVM TVL cap; earlier deposits stay payable.
`finalizeDeposit` reads the AN deposit switch when the receipt arrives,
not when the deposit was made. Closing the switch therefore also
refuses deposits already locked on EVM, with 243, until it is reopened.
Close it only after those deposits are finalized.
