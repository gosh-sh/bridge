# Documentation — the register of what exists, and the rules for adding to it

> **Everything outside `docs/archive/` is current. `docs/archive/` is not.**

**As of 2026-08-18** the repository's prose was consolidated so that documentation can be rewritten
from scratch instead of patched. The table below is the register: every current document is listed
there, so **add your row when you add a document**. The rewrite plan further down is what the register
is being emptied into — read the rules in it before writing anything new.

## What exists now

| Path | Status |
|---|---|
| [`docs/owner-trust-requirements.md`](docs/owner-trust-requirements.md) | **Requirements and acceptance.** Public task context for private audit items 198 and 202, the owner/CI trust boundaries, enforcement points and evidence needed for acceptance. Results remain SHA-specific in the pull request. |
| [`docs/EVM-contracts-spec.md`](docs/EVM-contracts-spec.md) | **Verified.** The Ethereum contract system as implemented, derived by reading the Solidity sources at commit `a69ba36`, every behavioural claim carrying a `file:line` citation. Safe to act on. |
| [`docs/EVM-custody-and-accounting.md`](docs/EVM-custody-and-accounting.md) | **Verified.** What the bridge owes versus what it holds, the exact operation order on the deposit and payout paths, and the labelled rules (DEP-#, CUST-#, CEI-#) restated against the code. EVM side only. |
| [`docs/eth-light-client.md`](docs/eth-light-client.md) | **Verified** against `675cbd5` + PR #42. The Ethereum beacon light client on Acki Nacki: what the contract, relayer and prover are, how a step update, a period rotation and the owner controls work (the retained owner authority in section 3.5 was checked against `98df1a9`), deployment topology with ports and endpoints, configuration, operating numbers. Design and deployment reference; the runbooks stay in `crates/eth-light-client-relayer/deploy/shellnet-shadow/README.md` and `scripts/ursus/`. |
| [`docs/bridge-components.md`](docs/bridge-components.md) · [`bridge-components.svg`](docs/bridge-components.svg) · [`bridge-executables.svg`](docs/bridge-executables.svg) | **Verified** against `bfbd83d4` (PR 182, bridge-audit#152), every row. A UML component diagram of the whole bridge on Arbitrum Sepolia — the contracts on three chains (NACKL's ERC-20 among them), the relayers and the CLI between them, the interfaces that connect them — with every connection's call site as `file:line`; and a specification-level deployment diagram of which executable runs which process and the state directory each keeps, with its flag and the files in it as `file:line`. Reference; it covers what talks to what, not the order of a transfer. |
| [`docs/aave-yield.md`](docs/aave-yield.md) | **Verified.** Operator runbook for the AAVE module: where the money sits, which collector applies to which pocket, the two ways to get it wrong, and the owner/`yieldRecipient` divergence. Written against the same commit. |
| [`docs/NACKL-bridge-extension.md`](docs/NACKL-bridge-extension.md) | **Normative.** NACKL through the bridge (gosh-sh/bridge-audit#152): lock and unlock on Acki Nacki, a token the EVM bridge mints and burns, the daily limit, minting at once or reverting, the minter handover. A glossary, EARS requirements, properties, and a table from every requirement to its tests. |
| [`docs/aave-integration-spec.md`](docs/aave-integration-spec.md) | **Normative, implemented by gosh-sh/bridge#142.** The requirements the AAVE integration of `AckiNackiBridge` meets: the 2× supply band in `deposit`, the refill to the target in `withdrawByProof`, the bounds on the reserve and the multiplier, Arbitrum-only deployment on the AAVE test market of Arbitrum Sepolia. A glossary, EARS requirements, Certora-style properties, and a table from every requirement to the existing and the new tests. Written against `d58c8553`; re-verify against the merge commit. |
| [`crates/ackinacki-bridge/QUICKSTART.md`](crates/ackinacki-bridge/QUICKSTART.md) · [`README.md`](crates/ackinacki-bridge/README.md) · [`docs/advanced_user_withdraw_runbook.md`](crates/ackinacki-bridge/docs/advanced_user_withdraw_runbook.md) | **User documentation for the end-user CLI, `withdraw` and `deposit`**, next to its crate per rule 3 below. QUICKSTART is the install-and-run path for an operator with no checkout and no Rust; the crate README is the reference; the runbook is the withdrawal's six stages done by hand, for when a run has to be picked apart. Written alongside the code it describes, not verified independently of it. |
| [`docker/README.md`](docker/README.md) · [`docker/Dockerfile`](docker/Dockerfile) · [`docker/compose.yaml`](docker/compose.yaml) | **Operations.** The four service images and the compose file that runs every bridge service from them (bridge-audit#132, #135): the two directory roots on the host, the env files and their templates, the install, upgrade and migration steps. Written with the change that introduced it; the scripts under `docker/relayer/` are the former shellnet-l2 kit's. |
| [`crates/deposit-relayer-daemon/docs/operator_runbook.md`](crates/deposit-relayer-daemon/docs/operator_runbook.md) | **Operations.** Queue, anchor readiness, backoff, monitoring and the outstanding-deposit description in section 1 checked against base commit `e529ad96ddc18b05df06b0658c91dfd5c30578fe` plus [PR #127](https://github.com/gosh-sh/bridge/pull/127), pending a merge-commit stamp after merge; the rest of section 1 and sections 5, 6 and 8 retain verification against `6f5de05c5f21e9938fae00b99ec925e2b4e81087`; sections 10 and 11 (the operator's wallet path and the recovery mint) are checked against base commit `78485861f965a23bca2ae3ccb2a11e94964f17ec` plus this change, and "Anchoring a block by hand" in section 4 against `7e5a4d39b9a3b227e660d16e57639101a80860d8` plus this change, both pending a merge-commit stamp after merge (header carries `verified-against` / `covers`). Running the EVM → AN deposit relayer: setup that avoids the known failure modes, alternating new work and ready outstanding retries, anchor waits and configurable warnings, the owner's finality rule for anchoring a block by hand, parking, pending/timeout handling, exit-code fixes, `state.json` across redeploys and `--force-state`, alerts, cold-standby failover, deposits sent from the operator's wallet (caps, waits, funding, finishing by hand) and the recovery mint of a failed voucher callback. Answers audit QC-OFF-01/02/08/11. |
| [`crates/bridge-relayer-daemon/docs/live_relayer_bridge_runbook.md`](crates/bridge-relayer-daemon/docs/live_relayer_bridge_runbook.md) | **Operations runbook for `relayer daemon-live`**, the AN→ETH relayer, on shellnet → Sepolia with L2 anchoring: prerequisites, fresh deploy and cold start, healthy operation, restart and recovery, revert selectors. Rewritten 2026-10-14. The deploy, cold start, BK rotations and `verifyBlock` it describes were exercised in the shellnet run of 2026-10-13/14 against the bridge in `crates/bridge-prover-libraries/L2_config/env`; its restart and recovery steps (§5) were not. States no commit and few `file:line` citations, so it falls short of rule 1 below. |
| [`crates/bridge-relayer-daemon/docs/live_withdrawByProof_runbook.md`](crates/bridge-relayer-daemon/docs/live_withdrawByProof_runbook.md) · [`daemon_live_performance.md`](crates/bridge-relayer-daemon/docs/daemon_live_performance.md) · [`verifyBlock_changelog.md`](crates/bridge-relayer-daemon/docs/verifyBlock_changelog.md) · [`withdrawByProof_changelog.md`](crates/bridge-relayer-daemon/docs/withdrawByProof_changelog.md) | **The rest of the relayer's docs, registered 2026-10-14 without review.** The withdraw runbook is the operations guide for the withdrawal leg (`relayer withdraw-e2e`, Circuit 4) on shellnet → Sepolia, written alongside the code, not verified independently of it. `daemon_live_performance.md` is a point-in-time table measured on one Mac, and the two changelogs are incident logs, newest entry 2026-08-18; all three are the status-report genre rule 4 bars today — history, not instructions. `verifyBlock_changelog.md` belonged to the verifyBlock runbook that is now archived. |
| [`tests/e2e/local-net/README.md`](tests/e2e/local-net/README.md) | **Operations.** The local acki-nacki network e2e in CI (`.woodpecker/local-net-e2e.yaml`): what each step does and where, every knob and secret, the host prerequisites, and how to run the same thing by hand. Checked against base commit `c7054529ae3bf33839dd0c45119540f4f1196c7a` plus [PR #128](https://github.com/gosh-sh/bridge/pull/128), pending a merge-commit stamp after merge (header carries `verified-against` / `covers`). |
| [`turn_on_bk_sets_on_shellnet.md`](turn_on_bk_sets_on_shellnet.md) | **Operations guide for enabling and disabling BK rotation on shellnet** (`minBlockKeepers` on `BlockKeeperContractRoot`): reading the live config, the `setConfig` call that overwrites all six fields, checking the result through GraphQL `bkSetUpdates`, rollback, coordination with the relayer. Describes Acki Nacki contracts outside this repository, so there is no `file:line` to cite; its sample values are from the 2026-07-14 shellnet deploy — read `getConfig` live before acting. |
| `docs/archive/` (12 files) | Everything else the repository had. **Staged for deletion.** Not maintained, not authoritative, and in several places contradicted by the code. Source material for the rewrite — nothing more. |
| [`REFACTORING.md`](REFACTORING.md) | **Backlog, verified against `b5928a6c`.** Things worth changing that are not bugs: a name that lies, a fact written down twice, a value that should adapt and is a literal. Each entry cites `file:line` and says what shape the change would take; entries are deleted when done, not ticked. Not a plan and not an instruction to change code on sight — several entries are deliberate and need a decision first. |
| [`AGENTS.md`](AGENTS.md) | Context for agents and contributors: changelog policy, workspaces, build and CI. Rewritten 2026-09-23 against the tree; its paths are current. |
| [`crates/bridge-circuits/docs/BLOCK_ID_ALG_NEW.md`](crates/bridge-circuits/docs/BLOCK_ID_ALG_NEW.md) · [`GLOBAL_HISTORY_DATA_SPEC.md`](crates/bridge-circuits/docs/GLOBAL_HISTORY_DATA_SPEC.md) · [`BRIDGE_PROVER_THINNING_SPEC.md`](crates/bridge-circuits/docs/BRIDGE_PROVER_THINNING_SPEC.md) · [`test_boc.md`](crates/bridge-circuits/docs/test_boc.md) · [`bridge-event-prove-circuit/src/EVENT_LAYOUT_COMPARISON.md`](crates/bridge-circuits/bridge-event-prove-circuit/src/EVENT_LAYOUT_COMPARISON.md) · [`attestation-bls-checker-circuit/PROVER_OPS.md`](crates/bridge-circuits/attestation-bls-checker-circuit/PROVER_OPS.md) · [`PARALLEL_BENCHMARK_N14_REPORT.md`](crates/bridge-circuits/attestation-bls-checker-circuit/PARALLEL_BENCHMARK_N14_REPORT.md) · [`src/bin/PARALLEL_BENCHMARK_RESULTS.md`](crates/bridge-circuits/attestation-bls-checker-circuit/src/bin/PARALLEL_BENCHMARK_RESULTS.md) | **Vendored** with the `crates/bridge-circuits/` sub-workspace (see the `Changed` entry under `## [Unreleased]` in `CHANGELOG.md` that landed the vendoring). Design + reference material carried over from `gosh-sh/acki-nacki-to-eth-bridge-halo2-circuits`. Only two of these — `BLOCK_ID_ALG_NEW.md` and `GLOBAL_HISTORY_DATA_SPEC.md` — pin an upstream commit in-body (`acki-nacki@poseidon_profile_new` HEAD `36cd98721`); the other six pin only files, or nothing. **Not independently re-verified against this repo** — treat as source material and cross-check against the code before acting, not as canon. The two `PARALLEL_BENCHMARK_*` files are point-in-time benchmark snapshots that would be barred by rule 4 (No orphan status reports) if written today; they remain as measured data referenced by `AGENTS.md` and the crate `README.md`, and should be replaced by dated tables inside a verification-genre document during the rewrite. |
| `README.md`, `*/README.md`, `.cursor/skills/**` | Left in place, unchanged, by decision. See *Reference conventions* below. |

Everything under `docs/` other than the spec was moved into `docs/archive/`, with directory structure
preserved so a half-remembered path still finds its file: `docs/reviews/x.md` → `docs/archive/reviews/x.md`,
`crates/bridge-prover-libraries/docs/y.md` → `docs/archive/crates/bridge-prover-libraries/docs/y.md`.

## Reference conventions (transitional — delete with the archive)

* **Stale path in a doc or comment?** The rule is mechanical: `docs/<name>` → `docs/archive/<name>`.
  References in code, scripts, `Makefile` and `.gitignore` were repointed during the move.
* `README.md` and the agent skills under `.cursor/` were deliberately **not** edited, so
  their `docs/…` paths still read as they did before the move. Apply the rule above when following one.
* Inside `docs/archive/`, cross-references were left untouched. The files are being replaced, not
  maintained.
* `docs/EVM-contracts-spec.md` cites `src/…`, `test/…`, `script/…`, `verifiers/…` relative to
  **`contracts/ethereum/`** — it was written next to those sources and moved without rewriting its
  citations.

## The rewrite

**Goal:** delete `docs/archive/` and replace it with a small set of documents that are true, each
covering one genre for one audience. The archive exists so that step loses no knowledge.

**Rules for anything new:**

1. **Verified or nothing.** A document states the commit it was checked against and cites `file:line`
   for claims about code. If a claim cannot be verified from the source, it says so in the text rather
   than being asserted or quietly dropped.
2. **One genre per document.** Design-and-correctness, operations, and verification are three
   different documents about one subject; a new one of the first kind does not replace the other two.
   Most of the archive's damage came from ignoring this.
3. **Live next to what it describes** where that is a component (a crate's own docs), and under
   `docs/` where it spans components.
4. **No orphan status reports.** Point-in-time snapshots (`*_status_*.md`, handoffs, per-PR reviews)
   belong in the PR or the issue tracker, not in `docs/`.
5. When a document falls behind the code, re-verify it and bump the commit, or delete it. Do not let
   it sit and rot — that is how the archive happened.
6. **No new document may reference `docs/archive/`.** Read the archive while writing if it helps, but
   cite the code, never the archived prose — a citation into a folder that is about to be deleted is
   a dead link by construction. When the last document is rewritten, `docs/archive/` is deleted and
   the two transitional sections below go with it.

**Proposed target set** — to be confirmed before writing:

| Document | Genre | Must cover | Source material in the archive |
|---|---|---|---|
| `docs/EVM-contracts-spec.md` | reference (exists) | Contract system, ABI, storage, deploy, tests, security observations | — already verified |
| `docs/architecture.md` | design | Four circuits, cross-circuit binding, the two directions end to end, trust assumptions | `four_circuit_architecture.md`, `audit_trail_v2.md`, `integration_analysis.md`, `storage_v2_abi_note.md` |
| `docs/deposit-direction.md` | design + reference | ETH → AN: the `finalizeDeposit` receipt proof checked on AN (`contracts/an/exchange/EthTrie.sol`), the accepted-block-hash anchors per chain id and who writes them, the exact `Deposit` log shape, the gas and message-size limits, the off-chain witness builder `crates/deposit-receipt/`. The archived material describes the retired Halo2 deposit circuit; only its anchor and replay-protection parts still apply | `deposit_*.md` (7 files), `verifying_eth_proof_on_an.md`, `zk_halo2_an_side_design.md`, `zkhalo2verifywithvk_reference.md` |
| `docs/withdrawal-direction.md` | design + reference | AN → ETH: `verifyBlock`, `applyBkSetUpdate`, Circuit 4 payout, anchors and windows | `circuit_4_open_questions.md`, `an_eth_daemon_withdraw_e2e_*.md`, `shellnet_an_eth_relayer_wiring.md` |
| `docs/operations.md` | operations | Running the daemons, the two live lanes, deploy timing, failure modes actually hit, monitoring queries | `archive/crates/bridge-prover-libraries/docs/live_*_runbook.md` (the freshest material in the archive), `archive/audit/*runbook*.md`, `bridge_verification.md` §11 |
| `docs/verification.md` | verification | How to convince yourself a proof and a deployment are correct, stage by stage. The **contract-side** invariants of that material — DEP-#, CUST-#, CEI-# — were re-derived early, in answer to audit question QC-A1-4, and now live in `EVM-custody-and-accounting.md`; what remains here is the proof pipeline (LH-#, CC-#, OR-#, FORK-#) | `verifying_an_proof.md`, `bridge_verification.md`, `manual_verification_runbook.md` |
| ~~`docs/aave-yield.md`~~ | operations | **Written 2026-08-19.** Still open on the design side: threat model, the solvency and principal-conservation invariants, and the correctness-verification protocol are only in the archived `aave_integration.md` and need re-deriving from the code | — |
| `docs/user-guide.md` | user | End-user deposit and withdrawal flow | `archive/user/USER_GUIDE.md` |

**Known traps in the source material** — carry these into the rewrite, they are verified against the
code and were wrong in the old docs:

* Deposits take **a listed ERC-20**, signature `deposit(address,uint256,bytes32)`: USDC via
  `transferFrom` into custody, NACKL via `burnFrom` with nothing held. The constructor lists USDC;
  the only owner call that adds a token is `listNackl`, for NACKL under id 1. There is no
  per-transaction cap (gosh-sh/bridge-audit#161): the owner sets `tvlCap` and a daily withdrawal
  limit per token, and `type(uint64).max` is retained as a width guard — it is the ceiling
  `gosh.mintecc` imposes. Any archive text with `msg.value`, ETH
  deposits, a `100 ether` cap or a USDC-only deposit path is dead.
  The contract has no `receive()`/`fallback()` — it cannot hold native ETH at all.
* Verification is **SHPLONK aggregator Yul** for four circuits. 
* BK-set rotation **shipped** as `applyBkSetUpdate` (16-leaf, depth-4). Archive text calling it
  "pending Phase 1.C" is stale, and so is any monitor asserting the commitment never changes.
* The payout path is `withdrawByProof` against a Circuit-4 proof, nullifier-guarded. The refund-style
  `withdraw(depositId, …)` and `processedDeposits` are gone.
* `skimExcessUsdc` (added `9cc2fdb`, audit finding QC-A1-3) is the *only* way to collect yield after
  `emergencyWithdrawAll` — `harvestYield` necessarily reverts `NoYield` at that point. No archive
  document knows this.
* Key-block stride is `W·P` = 128 × 8 = **1024**; `P` was 4 until `a69ba36`.
* The relayer submits to the contract directly — the `.result.json` ACK gate on
  `bridge-verifier-daemon` was deleted in `a69ba36`.

**Two code-level observations** found while verifying, both since fixed: the old `supplyToAave`
booked uncollected yield into `suppliedPrincipal` after an emergency unwind — the supply in
`deposit` now takes only principal — and `usdc.approve`'s return value was ignored; it now fails
the supply, which `deposit` reports as `AaveSupplyRefused`.

## Open decisions — making this self-maintaining

Recorded 2026-08-19, undecided. The aim is that documentation is produced and refreshed as a
side effect of ordinary development, rather than in cleanup passes like the one that created this
file. Each item is a decision with a recommendation, not a wish — accept it or strike it.

**Frame the problem correctly.** Nothing here was missing: 66 documents existed and confidently
described a system that no longer matched them. Optimise for *a wrong document being impossible to
miss*, not for volume.

1. **A header contract on every document.** Two fields: `verified-against: <commit>` and
   `covers: <paths>`. *Recommended.* Without them no reviewer can know which document a diff just
   falsified — and asking them to know is how this folder happened.
2. **A staleness check in CI.** If `git diff <verified-against>..HEAD -- <covers>` is non-empty, the
   document is stale and the PR says so. ~20 lines of script; catches exactly the failure mode seen
   here. *Recommended, highest leverage of anything on this list.*
3. **Cite symbols, not line numbers.** `AckiNackiBridge.withdrawFromAave` survives a reformat;
   `:1240` does not. `EVM-contracts-spec.md` carries ~400 line citations, and keeping them valid
   already forced line-count-neutral edits during the consolidation. *Recommended for new documents;
   converting the spec is a separate, larger job.*
4. **Two document types per component** — a spec (design, invariants, trade-offs) and a README
   (interfaces, purpose, how to use it). *Agreed.* But note that operations and verification are a
   third genre that is **not** per-component: deploy timing, the live proving lanes, monitoring
   queries. Keep two or three of those for the system as a whole, and do not instantiate them per
   crate. Conflating genres is what made half the archive look replaceable when it was not.
5. **Generate the surface, never the reasoning.** Signatures, errors, events and defaults can be
   derived from code. The value of a spec is what the code cannot say: why `optimizer_runs = 1`, why
   `P` went 4 → 8, why the anchor layer is deliberately not asserted, that `yieldRecipient` does not
   follow `transferOwnership`. *Recommended:* a generated skeleton whose "why / trade-offs / traps"
   sections must be filled before review passes.
6. **A skill triggered by code changes, not by intent.** Right prompt: "you touched code covered by
   document X — here are its claims about what you changed, check them." A skill that writes a
   document from scratch produces a restatement of the code. The repo already has a skills
   convention under `.cursor/skills/`.
7. **`owner:` and `review-by:` in the same header.** The archive grew because no document had either.
   Past its date with no re-verification, a document is archived automatically rather than sitting as
   canon. *Recommended.*
8. **Scope: not everything gets documents.** A component earns a spec + README when it has an
   external consumer. An internal helper's consumer is the module next door; doc comments are enough.
   *Recommended* — this is the only rule on the list that prevents the volume growing back.

## Archive contents, by theme (transitional — delete with the archive)

Source material for the table above, and the coverage checklist for the rewrite: every theme here
must be answered by some document in the target set before the archive is deleted. It listed 66
files; `8d90f60` deleted 56 of them, so most names below no longer exist. The archive holds 12 files now.

| Theme | Files |
|---|---|
| Architecture and integration | `four_circuit_architecture`, `an_partner_integration_plan`, `integration_analysis`, `audit_trail_v2`, `storage_v2_abi_note`, `integration_plan` (legacy M0–M9), `archive/*live_integration_plan*`, `*live_driver_refactor_plan*` |
| Verifiers, R15 / SHPLONK | `r15_snark_verifier_roadmap`, `r15_verifier_sizing_report`, `halo2_on_chain_verification_paths`, `circuit1a_yul_verifier_implementation_plan`, `layer_hashes_circuit_audit`, `proof_metrics_report`, `hermez_kzg_repos_and_branches`, `keccak_coprocessor_flowchart.mmd` |
| Deposit direction | `deposit_chain_binding_track2`, `deposit_max_key_byte_len`, `deposit_vk_witness_independence`, `deposit_vk_reproducibility`, `deposit_vk_mpt_depth_witness_dependence_*`, `deposit_finalize_vk_gap_*`, `bridge_deposit_chain_binding_fix_proposal_*`, `verifying_eth_proof_on_an`, `zk_halo2_an_side_design`, `zkhalo2verifywithvk_reference`, `shellnet_usdcbridge_deposit_vk_redeploy`, `partner_note_usdcbridge_chainid_hermez_*` |
| Withdrawal / state direction | `verifying_an_proof`, `circuit_4_open_questions`, `an_partner_questions_circuit4_*`, `an_partner_circuit4_alina_replies_*`, `an_partner_circuit4_concept_response_*`, `an_eth_daemon_withdraw_e2e_*`, `shellnet_an_eth_relayer_wiring`, `legacy/verifying_an_proof_v1` |
| Operations and runbooks | `archive/crates/bridge-relayer-daemon/docs/live_relayer_bridge_verifyBlock_runbook` (superseded by `live_relayer_bridge_runbook.md`), `archive/crates/bridge-prover-libraries/docs/live_verifyBlock_runbook`, `…/live_withdrawByProof_runbook`, `…/daemon_live_performance`, `…/bridge-prover-daemon/docs/PROBE_BK_UPDATES`, `audit/deposit-relayer-operator-runbook`, `audit/eth-qc-hardening-runbook`, `ursus_operator_host_2026-06-11`, `shellnet_e2e_acceptance_runbook`, `manual_verification_runbook`, `bridge_verification`, `user/USER_GUIDE` |
| Status, plans, handoffs | `production_plan`, `testnet_security_status`, `m7_eth_side_prover_status_*`, `handoff_m7_*`, `live_e2e_prover_relayer_plan`, `audit/F10-deposit-pipeline-remediation-plan`, `audit/HANDOFF-f10-prover-relayer-ru.txt`, `SUMMARY`, `FIX_TASK_FOR_AGENT` |
| Reviews and partner threads | `reviews/pr27_answers_nb_q1_q11_*`, `reviews/pr20_review_*`, `reviews/deposit_circuit_audit_*`, `reviews/alina_circuit4_single_final_root_*` (+ pdf), `reviews/alina_review_pack_*`, `reviews/an_partner_questions_circuit4_*_audit`, `reviews/an_token_bridge_pr2112_review`, `an_partner_phase0_questions`, `an_partner_questions_2026-05-11.txt`, `aave_integration` |

**No blocker on deletion.** `archive/FIX_TASK_FOR_AGENT.md` described a live user-facing bug — the
frontend advertising a withdrawal flow the contract does not expose, so a user could believe funds
came back when nothing had happened. That fix landed: as of 2026-08-18 the string `withdraw` does not
occur anywhere under `frontend/src/`, and `withdraw_form.rs` is gone. Nothing is lost when the
archive is deleted.
