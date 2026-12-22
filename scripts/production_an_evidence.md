# AN release evidence gate

Verified against the PR206 base `b299fc8e1074e3e627611ec8a01b1b9d1591048e` and the adjacent gate implementation. This procedure addresses the release-record requirement in `gosh-sh/bridge-audit#211` (private audit tracker). It does not declare any network ready and does not close that issue without real operator evidence.

## Configurable endpoints

The checker uses supplied endpoints, with no shellnet/mainnet mode or hardcoded
network selection. Set `AN_NODE_URL` for the default AN account API endpoint and
`EVM_RPC_URL` for the EVM JSON-RPC endpoint. A per-account `node_url` in the
approved read plan can name a different AN endpoint; `null` explicitly selects
`AN_NODE_URL`. The approved `network_reads.evm.chain_id` is checked through
`eth_chainId`, so an endpoint serving another EVM chain is refused. No default
RPC is selected, and the checker never changes endpoints after an error.

The EVM RPC URL is read from the environment, not recorded in approval JSON,
child-process arguments or receipts. This permits RPC URLs with provider API
keys in their path/query without publishing them. Responses are reduced to
the checked chain ID; provider errors and extra fields are not retained.
The configured endpoints must still serve the independently approved target
network/cut and authenticated BK inventory. Endpoint choice does not extend
the set of EVM networks supported by deployment contracts.

`shellnet_e2e.sh` remains a test acceptance driver: it uses the shared artifact
checks directly, without requiring owner release approvals. Owner deployment
and first-deposit checks use `make production-preflight`, which requires the
approved records and live reads regardless of the selected target network.

## Release procedure

Before deployment and again before the first deposit, obtain two independently authenticated records for the exact target network and agreed finalized cut:

1. The owner approves the expected state and the complete inventory of known published role identifiers. Publish an approval identifier and the SHA-256 of the exact approval JSON through the owner's authenticated channel.
2. An independent operator/reviewer authenticates the source records, checks their completeness against the network's full account and active BK inventories, and prepares the evidence JSON plus public receipt files. Publish a review identifier and the SHA-256 of the exact evidence JSON through the reviewer's authenticated channel.
3. Set the four variables in `production_env.example` and export them. Check the records offline:

   ```bash
   bash scripts/production_preflight.sh --an-evidence-only
   ```

4. Include the same independently reviewed `network_reads` plan in both records, as described below, then run the full `make production-preflight` after the offline gate passes. Retain all gate results and obtain release approval before signing a deployment or accepting the first deposit. A changed cut, account inventory, binary or configuration requires fresh records and independently issued pins.

Never compute the two trusted pins from unreviewed downloaded inputs as part of this procedure. The script does not authenticate a signature, create trust from an RPC response, or verify finality. The owner entry point reads node account BOCs and build information and downloads the approved full-network ECC[3] balance export; the offline-only option does not. A matching pair of fabricated records is not production evidence. The owner and independent reviewer authenticate provenance, finality, completeness, custody and coverage; the script enforces exact approved-state correspondence, local receipt integrity and observed code/key/version/supply matches. Pins cannot prove those facts by themselves.

The owner preflight stops before artifact checks and build/test commands when the AN records are missing, invalid or differ from network observations. `--an-evidence-only` does not run those later gates. The ordinary relayer startup preflight and end-user CLI are unchanged. Full-preflight working logs go to a unique directory under `TMPDIR` (default `/tmp`).

## JSON schema, version 1

Both JSON files must use unique keys. Additional fields are rejected except inside the public routing-configuration list. Use lowercase hexadecimal without `0x` for 256-bit identifiers. Supply all integer quantities as JSON integers, not decimal strings or booleans. Arrays are ordered and must match exactly between approval and evidence.

Approval has the fields below; `network_reads` is mandatory for the full owner gate and may be omitted for offline record checks:

| Field | Content |
|---|---|
| `schema_version` | Integer `1` |
| `approval_id` | Authenticated owner decision reference |
| `known_public_identifiers` | Nonempty inventory of published role public keys (64 hex digits) and EVM addresses (40 hex digits), including the bridge and pinned node repositories and their historical fixture keys |
| `state` | Complete approved target state, described below |
| `network_reads` | Authenticated account/BK source mapping and complete supply-export source, described below |

Evidence has these fields; `network_reads` is required whenever either record supplies a read plan or the full owner gate is run:

| Field | Content |
|---|---|
| `schema_version` | Integer `1` |
| `review_id` | Authenticated independent review reference |
| `network_reads` | Exact copy of the independently reviewed source/ABI/account/BK mapping and supply-export plan from approval |
| `state` | Actual reviewed state; must exactly equal the approved state |
| `files` | Map from every receipt name in `state.receipts` to its local public file path; relative paths resolve beside the evidence JSON |

`state` has exactly these sections:

| Section | Required fields |
|---|---|
| `network` | `zerostate_id` (256-bit), `global_id` (integer) |
| `cut` | Nonempty array of `{thread, block_id, height, seqno}`. Distinct thread IDs; include every relevant thread's authenticated finalized position. Heights are thread-local. |
| `accounts` | Nonempty array of `{address, dapp_id, code_hash, owner_public_key, kind, provenance_receipt}`. Unique `(address,dapp_id)` pairs. Include every relevant routed account, not just the route normally queried by a client. |
| `inventory` | `special_accounts`, `premine_accounts`, `upgradeable_accounts` (arrays of `{address,dapp_id}` referencing `accounts`); `roles` (nonempty array of `{role,public_identifier,custody_receipt}`); `legacy_tip3`; `coverage_receipt` |
| `supply` | `total_ecc3`, `accumulator_ecc3`, `exchange_cumulative_minted`, `inherited_supply_approval`, `receipt` |
| `protocol` | `version` (the node's protocol string), `blockchain_config_hash`, `block_gas_limit`, `tracked_ext_out_account_routings` (the complete effective configuration list), `receipt` |
| `block_keepers` | Nonempty array of `{public_key,version,binary_sha256,build_recipe,features,config_sha256,receipt}`; one authenticated measurement per active BK |
| `receipts` | Nonempty map of public source receipt names to SHA-256 digests of the exact local bytes |

All referenced receipts must exist in `receipts`, and every receipt must have a matching local file. No private keys, credentials or secrets belong in these files. Publish only public identifiers and independently authenticated evidence references.

### Automated network reads

Both independently pinned JSON records bind the same `network_reads` object with exactly four fields. Any missing or different plan is refused before a network request. The supply export must also be the local public receipt referenced by `state.supply.receipt`: its exact bytes and SHA-256 are checked against the independent evidence before downloading the URL. The reviewer authenticates the complete inventory, source mappings and export provenance before issuing the evidence pin.

| Field | Required contents |
|---|---|
| `accounts` | One entry for every approved existing `(address,dapp_id)` (a null `node_url` selects `AN_NODE_URL`): `{address,dapp_id,node_url,abi_file,abi_sha256,owner_field,owner_encoding}` |
| `block_keepers` | One entry for every approved active BK: `{public_key,node_url}`; the operator authenticates the mapping from identity to that node endpoint |
| `supply_export` | `{url,sha256}` for the operator's complete machine-generated ECC[3] balance export at the approved cut |
| `evm` | `{chain_id}` for the expected EVM network; transport URL comes from `EVM_RPC_URL` |

Supply HTTP or HTTPS endpoints appropriate to the independently approved
network. HTTPS uses normal certificate verification. Redirects must retain the
configured origin: the same scheme, hostname and effective port (443 for HTTPS,
80 for HTTP when omitted). Redirects to another host or port, and HTTP/HTTPS
scheme changes, are refused. Configure the final origin explicitly when it
changes. Use plain HTTP only over the operator-authenticated
network/tunnel. AN source URLs in the public approval file must not contain
credentials; supply credentialed EVM RPC paths/queries through `EVM_RPC_URL`. `node_url` is the node API base, without a query
or fragment. Accounts are fetched with the SDK's `GET /v2/account?account_id=…&dapp_id=…`
form, preserving each route. The reply must echo both IDs and include a state
timestamp. The collector decodes the returned BOC locally with trusted `tvm-cli`
`account --boc --dumptvc` and `decode account data --tvc --abi` commands. It checks
the BOC's address/code hash and the ABI-decoded owner field against the approved
state. There are no signing or message-sending commands. Set `TVM_CLI` to the
trusted SDK CLI executable if it is not on PATH. The CLI runs with an empty
credential environment in a fresh observation directory.

`abi_file` resolves beside the approval file; `abi_sha256` pins its exact bytes.
The decoder consumes a sealed local copy. `owner_field` names the field in the
pinned contract ABI that actually controls ownership; review that mapping
against the approved code. `owner_encoding` is `hex` or `uint256` (decimal, or
`0x`-prefixed ABI integer). Missing accounts, unsupported decoding and unknown
owner fields refuse the gate rather than silently skipping an account.

For every BK the collector reads the node's `GET /v2/version`, compares the
release version and retains all returned build metadata. This is the node API,
not the GraphQL server version. Nodes must support that endpoint. A self-reported
version is not a binary measurement: source/build/configuration provenance and
endpoint-to-BK attribution still require the authenticated operator receipts.
The account/CLI interfaces are those of pinned SDK `v3.0.6.an`; the version
endpoint is defined in `acki-nacki/http-server/src/api/version.rs`.

There is no assumed global-supply getter. The operator publishes the complete
machine-generated nonzero-ECC[3] holder export from the authoritative network
state as public JSON, with exactly `{network,cut,balances}`. `network` and `cut`
match the approved state; `balances` is an array of unique
`{address,dapp_id,ecc3}` records with nonnegative integer balances. No aggregate
`total` field is accepted. The collector downloads and pins the exact export,
sums all balances itself, and separately sums the approved accumulator routes.
The downloaded bytes must match the independently reviewed local supply receipt,
not merely a digest chosen in the owner record.
Those results must match `total_ecc3` and `accumulator_ecc3`; the Exchange mint
counter is not used. Export generation, completeness and authentication at the
agreed cut require operator review; this transport schema does not invent a
node global-supply API or prove that an omitted holder has zero balance.

Current account reads do not prove finality at the approved cut. Retain the
independently reviewed cut/inventory receipts; a public API response alone
cannot establish them. Public source replies and decoded observations are
retained in a unique `bridge-an-observations-*` directory under `TMPDIR` (default
`/tmp`), including partial failed runs. Archive the required release evidence
outside Git and remove disposable observation directories after review.

### Required operator coverage

The reviewer must establish coverage before issuing the evidence pin. A JSON list cannot independently prove that no account or BK was omitted.

- Inspect `0:1a…1a`, `0:35…35`, `0:05…05`, `0:00…00` and `0:11…11`, and the target bridge address. Inspect the bridge and accumulator under every dApp where they exist, including dApp zero and the accumulator route. Include code/build provenance, keys and roles. Refuse giver deployments. For `kind=accumulator` and `kind=tip3_root`, zero owner keys are rejected automatically.
- Include every premine account and every `UpdateZeroContract` or other account upgradable by one signature under dApp zero. Record each public key, its relationship to the BK root, and who holds it. `coverage_receipt` must authenticate the complete inventory and active BK roster, not just assert a count.
- Include bridge, light-client, verifier, accumulator, TIP-3 and EVM ownership/custody records. Compare all role identifiers with the complete published-key inventory from both pinned repositories and relevant historical fixtures. The gate rejects matches against the approved inventory; the reviewer must prove that inventory is complete.
- If the legacy TIP-3 path exists, `legacy_tip3` is `{wallet_address,root_address,subscriber,mint_disabled,circulating,receipt}`. Include wallet/root account code and key records in `accounts`. Record the live nonzero `getUsdcWallet()` result, wallet subscriber, root mint policy and circulation in the authenticated receipt. Use `null` only when the independent review explicitly proves the path inapplicable to this target.
- Measure actual network-total ECC[3] before the first deposit and the accumulator balance. The Exchange cumulative mint counter is separate and is not network supply. Nonzero inherited ECC[3] requires an explicitly named owner-approval receipt; an equal observed number alone is insufficient release approval.
- Include each BK's measured binary, configuration and source/build provenance. The automatic gate requires release `v0.19.6` or newer, recipe `docker/all-bin.dockerfile`, and no extra features, including `allow-dappid-thread-split`. A version string alone is not evidence that the measured binary implements that release; the reviewer authenticates the build receipt. Check the actual protocol, config hash, block gas and routing settings, not repository defaults.

All source receipts must refer to the same agreed cut or explicitly authenticate the relevant deployment/build facts for that cut. Public GraphQL observations alone do not authenticate role custody, network-total supply, complete account coverage, finality or running builds. Missing records mean the release remains blocked. Synthetic fixtures in `test_production_an_evidence.py` demonstrate parser/gate behavior only and are never release approval templates.

## Local checks

```bash
python3 -B -m unittest discover -s scripts -p 'test_production_an_*.py' -v
bash -n scripts/production_preflight.sh scripts/artifact_preflight.sh scripts/shellnet_e2e.sh
```

These offline checks require no network, signing, production evidence, node processes or builds. Passing them qualifies the validator's implementation; it does not qualify a production deployment.
