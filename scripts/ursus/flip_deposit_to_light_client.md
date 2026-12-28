# Flip ETH→AN canonicality onto the beacon light client

`finalizeDeposit` reads `USDCBridge._acceptedBlockHash`. The light client
**pushes** proven checkpoint hashes into that map
(`acceptBlockHashFromLightClient`); the owner writes the rest with
`setAcceptedBlockHash`. The flip turns that direct owner path off for the
selected chain. Both contracts retain owner-controlled upgrades. A bridge
upgrade resets the flags; `setLightClientCode` followed by `deployLightClient`
can replace a flipped chain's writer. The light-client owner also retains
`reAnchorCommittee`. The flip therefore does not remove either owner from the
trust model. After a bridge upgrade, restore configuration, repeat the intended
per-chain flips and check `isOwnerAnchorsEnabled(chainId)`.

**Do not flip yet.** `disableOwnerAnchors` turns the owner writer off only for
the light client's L1; L2s on the allowlist keep `setAcceptedBlockHash`. The
light client writes checkpoints and the ancestry spans between them
(`docs/eth-light-client.md` §3.4). A block no span covers — accepted
checkpoints are often two or more epochs apart — fails
`finalizeDeposit` with `ERR_UNKNOWN_BLOCK` (224). See §3.5.

Run [`bridge-owner`](../../crates/eth-light-client-relayer/README.md#owner-operations) on the
owner's machine. The daemon uses an unprivileged key. Keep the light-client owner's
`AN_KEYS_PATH` off the relayer host. For a separate bridge owner, export
`AN_BRIDGE_KEYS_PATH` on the owner's machine. Otherwise leave it unset.

1. The bridge is `eccBridge` from the zerostate. The zerostate installs the
   light-client code (`setLightClientCode`); the address of a chain's client
   follows from that code salted with the chain id and exists only after
   `deployLightClient` (`getLightClient(l1ChainId)`, `addr_none` until then).
2. With the owner key, call `deployLightClient(pubkey, l1ChainId, 0, 0)` on the
   bridge. The light client's constructor accepts only the bridge as sender, so
   a copy deployed with `sold` or `tvm-cli deploy` — including the standalone
   `contracts/an/EthBeaconLightClient.sol` — is not the one the bridge listens
   to, and the flip refuses it. `getLightClient(l1ChainId)` returns
   `0:<account>`; set `AN_LIGHT_CLIENT` to `<bridge_dapp_id>::<account>`.
3. Pin the Gloas fork slot. The constructor does not set it, and
   `submitUpdate` / `submitRotate` revert 256 until it is set:
   `bridge-owner set-gloas-fork-slot --slot 11296768` on Sepolia,
   `--slot 16179200` on mainnet.
   The daemon does not call this itself. A later published date is the
   same `set-gloas-fork-slot` call, including after `disableOwnerRotation`.
   The daemon stalls with `ProofFailed` and names `setGloasForkSlot`
   rather than proving into 255. `getGloasForkSlot()` returns
   `(slot, isSet)`. Slot table: `docs/eth-light-client.md` §4.5.
   Then write the fork schedule with `bridge-owner set-fork-schedule` and two
   beacon URLs of different operators; both calls revert 263 until it is set.
   Repeat it before every Ethereum fork, including after the flip: past a fork
   the schedule does not hold, the light client refuses every proof (265).
4. For a deliberate test flip only, check that the first `submitUpdate` has landed.
   Run the following on the owner's machine.

```bash
bridge-owner flip-owner --an-usdc-bridge "$AN_USDC_BRIDGE"
```

The command uses the built-in ABIs and makes these calls in order.

```text
EthBeaconLightClient.getConfig()                 # l1ChainId and light-client owner pubkey
eccBridge.getLightClient(l1ChainId)              # must match AN_LIGHT_CLIENT
EthBeaconLightClient.getCommitteeState()         # currentCommittee must be nonzero
eccBridge.isOwnerAnchorsEnabled(l1ChainId)        # false skips the next two calls
eccBridge.getOwnerPubkey()                       # must match the bridge signing key
eccBridge.disableOwnerAnchorsOn(l1ChainId)
EthBeaconLightClient.disableOwnerRotation()
```

If the bridge's client for the chain the light client reports does not match
`AN_LIGHT_CLIENT`, or `getConfig` / `getLightClient` fails, the flip sends
nothing. Check both contracts before retrying. If the bridge step succeeded,
a retry skips it when `isOwnerAnchorsEnabled` returns false.

Non-checkpoint deposits: `eth-lc-relayer submit-ancestry --eth-rpc-url
$ETH_RPC_URL --checkpoint-hash 0x<newer> --older-anchor-hash 0x<older>` fills
the blocks between two proven anchors (`docs/eth-light-client.md` §3.4). A
deposit in a block no span covers — one whose bracketing anchors are further
apart than a span — needs the owner's `setAcceptedBlockHash`, which the flip
turns off for that L1. L2 deposits keep the owner writer.

The daemon rotates committees by default. If the installed trust has expired,
verify a fresh checkpoint and the current committee, then install them with
[`re-anchor-checkpoint`](../../docs/eth-light-client.md#recovery-and-historical-block-authentication).
The daemon resumes backfill from the on-chain checkpoint.
