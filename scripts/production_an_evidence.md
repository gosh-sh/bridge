# AN release evidence gate

Verified against the PR206 base `b299fc8e1074e3e627611ec8a01b1b9d1591048e` and the adjacent gate implementation. This procedure addresses the release-record requirement in [bridge-audit #211](https://github.com/gosh-sh/bridge-audit/issues/211). It does not declare any network ready and does not close that issue without real operator evidence.

## Release procedure

Before deployment and again before the first deposit, obtain two independently authenticated records for the exact target network and agreed finalized cut:

1. The owner approves the expected state and the complete inventory of known published role identifiers. Publish an approval identifier and the SHA-256 of the exact approval JSON through the owner's authenticated channel.
2. An independent operator/reviewer authenticates the source records, checks their completeness against the network's full account and active BK inventories, and prepares the evidence JSON plus public receipt files. Publish a review identifier and the SHA-256 of the exact evidence JSON through the reviewer's authenticated channel.
3. Set the four variables in `production_env.example` and export them. Check the records offline:

   ```bash
   bash scripts/production_preflight.sh --an-evidence-only
   ```

4. Run the existing full `make production-preflight` only after the offline gate passes. Retain all gate results and obtain release approval before signing a deployment or accepting the first deposit. A changed cut, account inventory, binary or configuration requires fresh records and independently issued pins.

Never compute the two trusted pins from unreviewed downloaded inputs as part of this procedure. The script does not authenticate a signature, create trust from a GraphQL response, collect chain state, or verify finality. A matching pair of fabricated records is not production evidence. The owner and independent reviewer authenticate provenance, finality, completeness, custody and coverage; the script enforces exact approved-state correspondence and local receipt integrity. Pins cannot prove those facts by themselves.

The full preflight stops before artifact checks and build/test commands when the AN records are missing or invalid. `--an-evidence-only` does not run those later gates. The ordinary relayer startup preflight and end-user CLI are unchanged. Full-preflight working logs go to a unique directory under `TMPDIR` (default `/tmp`).

## JSON schema, version 1

Both JSON files must use unique keys. Additional fields are rejected except inside the public routing-configuration list. Use lowercase hexadecimal without `0x` for 256-bit identifiers. Supply all integer quantities as JSON integers, not decimal strings or booleans. Arrays are ordered and must match exactly between approval and evidence.

Approval has exactly these fields:

| Field | Content |
|---|---|
| `schema_version` | Integer `1` |
| `approval_id` | Authenticated owner decision reference |
| `known_public_identifiers` | Nonempty inventory of published role public keys (64 hex digits) and EVM addresses (40 hex digits), including the bridge and pinned node repositories and their historical fixture keys |
| `state` | Complete approved target state, described below |

Evidence has exactly these fields:

| Field | Content |
|---|---|
| `schema_version` | Integer `1` |
| `review_id` | Authenticated independent review reference |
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
python3 -B -m unittest discover -s scripts -p 'test_production_an_evidence.py' -v
bash -n scripts/production_preflight.sh
```

These offline checks require no network, signing, production evidence, node processes or builds. Passing them qualifies the validator's implementation; it does not qualify a production deployment.
