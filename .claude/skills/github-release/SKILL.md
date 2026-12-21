---
name: github-release
description: Cut a GitHub release of this repository - the pull request with the next version's changelog section and the README's current addresses, then the tag. Runs after the bridge was rolled out; does not deploy or upgrade it. Use when the rollout on shellnet is done, or when someone asks for a release, a new version, or fresh addresses in the README.
---

# Cut a GitHub release

This is the release on GitHub after the bridge was rolled out: version, `CHANGELOG.md`, `README.md`, pull
request, tag. Operating the bridge is not part of it: read what is deployed, never send a transaction.

The result is one pull request into `main` that changes `CHANGELOG.md` and `README.md`. Follow the
steps without asking; stop only where a step says so. Earlier examples: #196 (0.10.0), #209 (0.11.0).

If a release pull request is already open, update it instead of starting another version.

## 1. Collect

```bash
git fetch origin --tags
git describe --tags --abbrev=0 --match 'v*' origin/main     # previous release
git switch -c release-<version> --no-track origin/main
python3 .claude/skills/github-release/deployment.py         # live addresses, read-only
```

- **Version:** the one the person named, otherwise the next minor (0.11.0 → 0.12.0), or the next patch
  when Unreleased has only fixes. The `version` fields in `Cargo.toml` stay as they are.
- **Addresses** come from the chains through `deployment.py`, never from a message or an old document.
  The block verifier and the light client keep their addresses while their code and chain id stay the
  same; their on-chain code hash differs from the compiled one, because the chain id is salted in.
- **`NOT READY`:** the bridge is not rolled out from `main` yet. Stop, change nothing, and say what the
  script found missing.

## 2. Compare with the previous tag

The new section must describe the difference between the previous tag and `main`. Read the diff itself,
not only the commit titles or what Unreleased already says:

```bash
PREV=<previous>
git log --oneline $PREV..origin/main
git diff --name-status $PREV origin/main -- . ':!*test*' ':!*Cargo.lock'
# contracts, ABI, verification keys, circuits
git diff $PREV origin/main -- contracts/an/exchange 'contracts/an/*.abi.json' contracts/an/place.json \
    contracts/ethereum/src contracts/ethereum/script
git diff --stat $PREV origin/main -- contracts/ethereum/verifiers crates/bridge-circuits params
# Compose, env files, scripts, configs
git diff $PREV origin/main -- docker scripts Makefile .woodpecker/release.yaml '*.env.example' '*/config/*' '*/scripts/*'
# flags, environment variables, metrics, exit codes
git diff $PREV origin/main -- '*.rs' ':!*test*' | grep -E '^[-+].*(#\[arg|env = "|env::var|_total"|_seconds"|ExitCode::)'
# subcommands, state files
git diff $PREV origin/main -- '*/src/bin/*.rs' '*/state.rs' '*/store.rs'
```

Match both ways: every change a reader can observe has an entry, and every entry is still true in
`main`. Put the result in the pull request: which pull requests the range holds, what was added or
corrected, what was left out and why, and the link
`https://github.com/gosh-sh/bridge/compare/<previous>...main`.

## 3. CHANGELOG.md

1. Add what the comparison found missing, by the changelog policy in `AGENTS.md`.
2. Rename `## [Unreleased]` to `## [<version>] – <YYYY-MM-DD>`.
3. Put the deployment first under Breaking Changes, as in 0.10.0 and 0.11.0: the new
   `AckiNackiBridge`, its block, the `eccBridge` version, and what operators set again. A new
   bridge needs the `daemon-live` genesis pins and a fresh state directory for every relayer.
4. Correct entries the rollout made untrue, and give one direct upgrade path from the version
   deployed before.
5. If the script's `trusts for` line no longer lists the previous EVM bridge, and only then, say not to
   deposit to it: its deposits are not minted.

Leave the sections of released versions alone.

## 4. README.md, "The current deployment"

Update the tag, both address tables, the `eccBridge` version and code hash, and the "What to set"
block. Then search the current documents for the previous addresses:

```bash
git grep -n -i '<old bridge address>\|<old deployment block>' -- ':!CHANGELOG.md' ':!docs/archive'
```

## 5. Check, push, open

1. Follow "Docs and self-review" in `AGENTS.md`. Ask the reviewer whether any sentence would mislead
   an operator, and whether the new section misses an observable change since the previous tag.
2. `make english-check`. The repository is public: no host names, users, ports or server paths.
3. Push and open `Release <version>: shellnet on the new AckiNackiBridge`, or a title that says what
   happened. In the body, list every address with the getter or receipt it was read from.
4. See the pipelines through to green, and fix what fails.

## 6. Report

Give the link and the new addresses, and say that the pull request needs a reviewer's approval. Never
merge around it.

## 7. After the merge

Ask before tagging: the tag publishes a release. On a yes, take the version's section of
`CHANGELOG.md` as the notes and tag the merge commit:

```bash
gh release create v<version> --target <merge commit> --latest=false \
    --title "Release <version>" --notes-file <notes>
```

`.woodpecker/release.yaml` then builds and attaches the assets. Once the release has
`ackinacki-bridge-linux-x86_64.tar.gz`, `kzg_bn254_21.srs` and `SHA256SUMS`, and not before, make it
the one `install.sh` downloads:

```bash
gh release edit v<version> --latest
```
