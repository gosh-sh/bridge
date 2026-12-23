#!/usr/bin/env bash
# Owner release gate for the supplied network endpoints and reviewed target state.
# Usage: bash scripts/production_preflight.sh [--an-evidence-only]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "${ROOT}"
case "${1:-}" in
  ""|--an-evidence-only) ;;
  *) echo "Usage: $0 [--an-evidence-only]" >&2; exit 2 ;;
esac
(( $# <= 1 )) || { echo "Usage: $0 [--an-evidence-only]" >&2; exit 2; }
# These pins come from independent owner/reviewer channels, never from an
# unreviewed download. The acceptance driver uses artifact_preflight.sh.
gate_args=(
  --approval "${AN_RELEASE_APPROVAL:?set AN_RELEASE_APPROVAL}"
  --approval-sha256 "${AN_RELEASE_APPROVAL_SHA256:?set independently approved AN_RELEASE_APPROVAL_SHA256}"
  --evidence "${AN_RELEASE_EVIDENCE:?set AN_RELEASE_EVIDENCE}"
  --evidence-sha256 "${AN_RELEASE_EVIDENCE_SHA256:?set independently reviewed AN_RELEASE_EVIDENCE_SHA256}"
)
if [[ "${1:-}" == --an-evidence-only ]]; then
  exec python3 scripts/production_an_evidence.py "${gate_args[@]}"
fi
python3 scripts/production_an_evidence.py "${gate_args[@]}" --check-network
exec bash scripts/artifact_preflight.sh
