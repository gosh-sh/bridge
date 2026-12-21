# Owner trust requirements and acceptance

This document makes the requirements of audit tasks **198** and **202**, in the private
repository **gosh-sh/bridge-audit**, available with the implementation. It records the
task scope and acceptance contract, not a claim that the current branch has passed it.
Results for a particular SHA belong in its pull request and retained test evidence.

## Task 198: established verifier ceremony parameters

The EVM verifier source check must compare the generated verifier's ceremony operands
with the established trusted reference. Source/bytecode equality alone is insufficient.
The existing proof system, circuits and cryptographic parameters are unchanged.

Enforcement is in `scripts/check_verifier_ceremony.py` and
`scripts/check_verifier_sources.sh`. Acceptance requires:

- All four committed verifier sources pass the ceremony-operand check.
- Required source/binary pairs cannot be omitted from that check.
- A failed compiler, empty result or empty committed bytecode cannot be reported as a match.
- Each source compiled with the pinned solc 0.8.19 matches its committed binary byte for byte,
  and the existing EIP-170 size check remains active.
- Regression tests distinguish compiler failure and artifact mismatch from success.

This gate checks the supported operand layout and reference parameters. It is not a
semantic audit of arbitrary Yul and does not establish a new cryptographic security claim.

## Task 202: independently authenticated owner writes

Before an initial committee installation or owner recovery write, `bridge-owner` must
authenticate the exact proposed committee/checkpoint against independently trusted inputs.
The submitted bundle cannot serve as its own trust anchor.

The three operations are `set-committee`, `re-anchor-committee` and `re-anchor-checkpoint`.
Their inputs and trust model are documented in
[`Owner operations`](../crates/eth-light-client-relayer/README.md#owner-operations).
Enforcement is in `bridge-owner.rs` and its embedded `verify_beacon_anchor.py`.
Acceptance requires:

- An independently authenticated network/genesis identity and beacon root are mandatory.
- Two independently controlled providers corroborate the pinned committee. Different
  hostname spellings alone do not prove independent ownership or trust.
- Finality, committee inclusion, the native prover's commitment and the applicable
  signing-period or recovery window match the bound proposal.
- The destination light client's network is checked with an unsigned getter before owner-key access.
- Rejected or incomplete preflight performs no signing and no owner write.
- Verified proposal values are retained for signing; input files are not reread to replace them.
- Credentialed provider URLs stay out of child-process arguments and transport error output.
- Bootstrap's optional fork-slot write follows the same successful preflight and stops
  the sequence if that transaction is not confirmed as accepted.

## Automated local-network integration

The E2E caller must pass the same mandatory trust inputs as a real owner operation.
The installed dispatcher, outside candidate code, obtains a fresh public pin from an
operator-approved independent consensus source. A committee-period change must not require
editing a static root by hand. Untrusted peer agreement or candidate output is not a substitute
for that approved source. The immutable network/genesis identity stays operator-authenticated.
If proving crosses a committee-period boundary, the proposal slot may select a finalized
header from the approved source within the existing owner grace window. The candidate
does not supply the trusted root, and expired, future or unfinalized selections fail.

Only a public snapshot may be exposed to a candidate job, read-only and outside its shared
writable parameter/cache volumes. Provider credentials and the original operator profile
must not be mounted into candidate code. See the
[local-network trust workflow](../tests/e2e/local-net/README.md#independent-trust-input-for-committee-installation).

## Evidence boundaries

Source review and unit fixtures cover their declared checks. A stub compiler does not
prove real compilation; a synthetic commitment oracle does not prove native prover
interoperability; fake owner/Docker commands do not prove ABI execution, mount isolation or
transaction outcomes. Native owner tests, a genuine committee/prover comparison, real pinned
compiler output and the applicable isolated-network execution gates must be recorded separately.
Live deployment, upgrade and privileged keys always retain their separate authorization rules.
