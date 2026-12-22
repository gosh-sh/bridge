# Local acki-nacki network e2e (BRI-133)

verified-against: `c7054529ae3bf33839dd0c45119540f4f1196c7a` (PR base) plus
[PR #128](https://github.com/gosh-sh/bridge/pull/128). After merge, replace this
stamp with the merge commit.
covers: `.woodpecker/local-net-e2e.yaml`, `tests/e2e/local-net/`,
`crates/bridge-prover-libraries/python/helper/msig.py`,
`crates/bridge-prover-libraries/python/helper/common.py`,
`crates/bridge-prover-libraries/python/test_deploy_and_withdraw_only.py`,
`crates/bridge-prover-libraries/python/test_refused_deposit_refinalized.py`.

`.woodpecker/local-net-e2e.yaml` brings up a complete acki-nacki network on a
dedicated host, bakes **this PR's** `contracts/an/*` into its zerostate, and runs
`crates/bridge-prover-libraries/python/test_deploy_and_withdraw_only.py` against it
(`setBridgeToken` with a daily limit → multisig deploy → `mintAndSendBridged` →
`initiateWithdrawal` → `WithdrawalInitiated`),
then `test_arbitrum_block_proof.py` (`deployL2Verifier` → `proveBlock` on the bench's
synthetic vector, refused before its parent block is accepted and admitted after),
then `test_refused_deposit_refinalized.py` (two NACKL deposits finalized at the same
moment against a lock that holds one of them: the bridge pays one and refuses the other
with `DepositRefused`, the refused deposit's voucher account is gone, and after more
NACKL is locked the same proof is finalized again and paid once; it configures chain
`REFUSAL_TEST_CHAIN_ID`, 153153 unless set, with a test bridge whose address carries that
chain id, and refuses to start when the bridge already holds a payout bridge, a trusted
source or a token for that chain, or trusts the test bridge's address under any chain;
what it configures cannot all be taken back, so it starts only with `MODE=local` set and
`NETWORK` and `GRAPHQL_URL` on a loopback address, on a network that is thrown away).
It follows the dexdo e2e pattern (gosh-sh/dexdo `.woodpecker/e2e.yml`) and reuses
acki-nacki's `tests/dexdo/up.sh` + `ansible/dexdo-e2e-{prepare,up,down}.yml` as they are.
The network follows a **branch** of acki-nacki (the pipeline's `acki_branch`), not a commit: each run resolves
the branch's latest build on the host and uses that one build for the checkout, the
zerostate helpers and the nodes. There are six such hosts, the local networks i0 … i5
(below); the hosts, their user and the inventory repository are Woodpecker secrets, not
files here.

Trigger: a pull request carrying one of the labels `local-network-i0` … `local-network-i5`
(or the deprecated `local-network`), or a manual run. Woodpecker evaluates the label on the pull-request
events it receives (open, new commits); set the label before opening the PR, or push once
after labelling, and the pipeline runs with the next push either way.

## Local networks

The label picks the network, and each network is a host of its own, so pull requests with
different labels run side by side:

| label | network | host | prover host tunnel ports |
|---|---|---|---|
| `local-network-i0` … `local-network-i4` | i0 … i4 | secret `LOCAL_NET_HOST_I0` … `_I4`, inventory group `bridge_e2e_i0` … `_i4` | 28100 + 10·k … + 6 (i3: 28130–28136) |
| `local-network-i5` | i5, **hardware unstable**: its VPS is reset from the provider's side now and then (seven times from September to December 2026, mostly 14:25–15:55 UTC), which ends a run on it | secret `LOCAL_NET_HOST`, inventory group `bridge_e2e_i5`; dexdo's e2e shares this host | 28150–28156 |
| `local-network`, **deprecated** | i5 | the one network before they were numbered; a branch without this scheme runs only on it, with its own pipeline: merge dev into the branch and use another label | 28150–28156 (28080, 28081, 28600–28604 for a branch without the scheme) |
| a manual run, variable `LOCAL_NETWORK` = `i0` … `i5` (or a label's name; `i5` when unset) | that one | | |

- A pull request carries exactly one of these labels; with two, `pick-network` stops the run.
- Each host has its own lease (`host-lease.sh`). A new run of the same pull request takes
  its earlier run's lease over at once (Woodpecker cancelled that run on the push); a run of
  another pull request on the same network waits for the lease for up to 30 minutes and then
  fails, naming the network: another label takes another one. Leases are
  `bridge-pr<pull request>-<pipeline>` (`bridge-manual-<pipeline>` by hand).
- The runs share the prover host and the Arbitrum Sepolia key, and keep apart there: each
  run's containers, docker network and work directory carry its network
  (`arbitrum-e2e-<network>-<timestamp>`), `ci-entry clean <network>` removes that network's
  earlier runs and any network's dead run (no `heartbeat` from its runner for half an hour; a
  run from a branch before the networks, which sends none, once it started six hours ago), the
  runner's tunnels end on the network's own ports, and each network deploys with a key of its
  own derived from the shared one (see the Arbitrum section).
- A newer pipeline of the same pull request takes the lease over, an older one gives up at once
  (`host-lease.sh` exit 74).
- The prover host takes at most three numbered runs at once (`MAX_RUNS` in `ci-entry`): a
  fourth one's `net-up` answers `busy`, and `test_12` asks again every minute, for up to 90
  minutes, until one of the three is down. Three side by side, measured on 2026-12-08: all
  green in 2 h 15 min to 2 h 22 min (one alone: 1 h 49 min), proofs 2.3 to 3 times slower, the
  host's cores busy on average 40 of 48, and the light-client step proofs up to ~330 s, of the
  runs and of the bridge services on the host alike, against the 384 s epoch they must fit in.
- `/var/lock` is a tmpfs: a reboot of a host empties its lease under a live run. That run's
  `dump-logs` and `net-down` take the lease back (`reclaim`) and tear its network down,
  unless another run holds the lease by then. Both steps touch the host only for a run that
  got its lease (`lease-acquire` leaves `.local-net/leased`): a run that failed before it, or
  gave up waiting, has no network there.
- A run whose lease went to another run while it ran (a reboot and a waiting run, an older
  branch's takeover) stops: `arbitrum-e2e` asserts the lease before its tests, the tests renew
  it every 5 minutes, and once it is no longer theirs they close their tunnels, take their jobs
  on the prover host down and fail before their next call to either host. A call already under
  way (the build, an owner call) finishes first. `run-test` on the host notes a lost lease only
  once its test has ended.
- Until every open branch carries this scheme, a branch from before it runs on
  `local-network` (i5) with the old lease id `bridge-<pipeline>`, deploys with the shared
  Arbitrum key itself and takes over any bridge lease at once. New runs wait for its live
  lease, but it does not wait for theirs; it shares the key's nonce with the top-ups, and a
  top-up that sends USDC from the key while it runs fails its last step, which finds the 2
  USDC back on the key it started from. Bring such a branch up to date before it runs beside
  the others.

The dispatcher on the prover host and the CI key's options there are installed by hand, and
before a branch with numbered networks runs: an older dispatcher would ignore the network in
`clean <network>` and remove every run on the host, so `test_00` asks the dispatcher first
(`ping` answers `… networks`) and stops when it is older.

Adding a network (a seventh host): a CI user with sudo and the docker group, the CI key
(`LOCAL_NET_SSH_KEY`) in its `authorized_keys`, a registry login for docker.gosh.sh and a
`tvm-cli` on `PATH` (host prerequisites below); its host key in the inventory's
`known_hosts` and a group `bridge_e2e_<network>` in the inventory; a Woodpecker secret with
its name, ticked for `pull_request` and `manual`; the label, `pick-network.sh`, the pipeline's
`when` and `pick-network` step; the network patterns `i[0-5]` in `pick-network.sh`,
`conftest.py` (`NET`, `prover_ports`) and `ci-entry` (`run_id`, `net`, `net_of`, `run_epoch`,
`run_key`, `ports`); and its seven ports in the CI key's `permitlisten` on the prover host
(`prover-host/permitlisten.sh`).

Trust boundary: the label decides when a network is built, not who may build one. The
host's ssh key is pinned, so what the runner sources and copies from the host (`.acki/env`,
the zerostate helpers) comes from that host and no other. The
pipeline YAML and the host scripts come from the pull request's own tree, so whoever can
put code on a branch of this repository, or whose fork pipeline a maintainer approves, can
run code with the `pull_request` secrets. The repository's Woodpecker setting is
`require_approval: forks`: a fork's pipeline waits for that approval. The secrets give ssh
as the CI user on six disposable e2e VPS (one of them shared with dexdo) and a fine-grained GitHub token that only
reads two repositories; the same pattern and setting serve the dexdo e2e this follows.

## Flow

| step | where | what |
|---|---|---|
| `pick-network` | runner | `pick-network.sh`: the network from the pull request's label (or `LOCAL_NETWORK`); `.local-net/env` with its host, CI user, inventory group and lease id for every later step |
| `remember-ssh-key` | runner | the CI ssh key from the `LOCAL_NET_SSH_KEY` secret |
| `inventory-clone` | runner | the private infrastructure repository, for the ansible inventory of the host |
| `beacon-trust` | runner / prover host | the installed `beacon-preflight` authenticates a fresh pin from the operator-approved source before any network preparation |
| `prepare-host` | host | the playbooks from the branch head; `dexdo-e2e-prepare.yml` (build-essential, docker group); `install-rust-python.yaml` is NOT needed |
| `resolve-acki` | host | `resolve-acki-on-host.sh`: pulls `ackinacki-{node,gql-server,block-manager,all-bin}:<acki_image_tag>` where the registry login lives, reads the commit each was built from (OCI label `org.opencontainers.image.revision`) and its digest, requires node and all-bin to be one build, copies `node-helper` + `zerostate-helper` out of that all-bin image; the runner keeps the result in `.acki/env` and `.acki/helpers/` |
| `acki-clone` | runner | shallow-fetches private gosh-sh/acki-nacki at the resolved commit |
| `gen-zerostate` | runner | `gen-zerostate.sh`: x86_64 tvm-cli/tvm-debugger/sold (sha256-checked); moves acki-nacki's `BRIDGE_COMMIT` pin (`contracts/scripts/bridge_contracts.py`) to `$CI_COMMIT_SHA` in the disposable checkout and places `contracts/an/*` from `BRIDGE_REPO=$CI_WORKSPACE` (the generator re-places from that pin at import, so the pin is what decides); `make compile_contracts`; `generate_zerostate.py` |
| `lease-acquire` | host | `host-lease.sh acquire bridge-pr<pull request>-<pipeline>`: one network per host at a time, dexdo's runs included; an earlier run of the same pull request is taken over, any other live lease is waited out for up to 30 min |
| `net-up` | host | asserts the lease; tears down what a cancelled or timed-out run left (`dexdo-e2e-down.yml -e full_cleanup=true`, as `net-down`); `checkout-acki-on-host.sh` puts acki-nacki at the resolved commit into `acki_dir` and applies `up.sh.patch` (see below); then `dexdo-e2e-up.yml -e target=bridge_e2e_<network> -e acki_repo= -e acki_dir=… …` ships `config/` + `docker/.env` and runs `up.sh` with the three images by digest (start, wait for finalization, ext-message probe, and with the patch: node0 serving accounts) |
| `run-test` | host | `run-test-on-host.sh` over ssh: clean bridge checkout at `$CI_COMMIT_SHA`, pinned tvm-cli, a bounded wait for nginx0's node to serve the bridge account (belt and braces over the patched hand-over), then `MODE=local` against `http://127.0.0.1:80` with a lease heartbeat while the test runs |
| `dump-logs` | host | on failure: `up.sh` log, compose state, each node's container state and `docker compose logs` (both runs of a node that failed its first start), node0's log, block-manager and gql tails |
| `net-down` | host | after success and after failure, for a run that got its lease: lease owner check (`reclaim`: a lease a reboot emptied is taken back), `dexdo-e2e-down.yml -e full_cleanup=true -e dexdo_deploy_dir=…` (our checkout and data removed, dexdo's deploy dir untouched), `~/.netrc` removed, lease released even when the playbook fails. Not after a cancel or a timeout: no step runs then; the next run of the same pull request takes the lease over, any other waits for it (up to 30 minutes) until it ages out 90 minutes after its last renewal |

The test runs **on the host**: the tvm client follows the block-producer redirect to
`nodeN:8600`, which resolves only there (`up.sh` writes node0..4 into `/etc/hosts`).
`nginx0` must sit on port 80 (tvm-sdk strips non-default ports).

### Why `up.sh` is patched

`up.sh.patch` changes two things in acki-nacki's `tests/dexdo/up.sh` until the change
lands upstream (`checkout-acki-on-host.sh` refuses to proceed when it no longer applies):

- A node whose first run dies at once (`--gossip-seeds node2:10000: Temporary failure in
  name resolution`: docker's DNS does not know its peers yet) is never restarted by docker,
  whose restart policy only covers a container that ran for 10 s. `up.sh` noticed
  (`nodeN not running after 120s`) and went on; the node was started only by the
  full-stack `up -d` minutes later and then had to catch up with a network that had moved
  on. The patched wait starts such a node again after 15 s.
- The hand-over waited for finalization and for one external message to land, both
  network-wide; the node behind `nginx0` (node0) answers account reads from its own state,
  so a late node0 left the test with no accounts for minutes (pipelines 6599, 6602, 6618,
  6623). The patched hand-over also waits for node0 to serve the zerostate giver account.

The other nodes' APIs are no way around this: they want the token `nginx0` adds.

## Arbitrum Sepolia: `arbitrum-e2e`

After `run-test`, the pytest suite in `tests/e2e/local-net/arbitrum/` deploys a fresh
`AckiNackiBridge` on Arbitrum Sepolia (421614) and sends 2 USDC from it to this network with
`ackinacki-bridge deposit send`, then USDC back with `ackinacki-bridge withdraw send`. NACKL
takes the same road beside it: 5 NACKL are withdrawn with `withdraw send` (locked on this
network, minted on 421614) and 3 deposited back with `deposit send` (burned there, unlocked
here). The relayers finalize and pay every transfer; then the CLI proves each one
again (`deposit proof --tx-hash`, `withdraw proof --tx-hash`) and finds it finalized or paid when
it sends: `finalize: already_finalized`, `submit.status: already_paid`. Two more deposits of
0.01 USDC go through `EventBurst` (`contracts/ethereum/test/helpers/EventBurst.sol`), which emits
a burst of logs before it deposits, so the receipt check on Acki Nacki costs more: behind 110 logs
`deposit-relayer` still finalizes by an external message, behind 200 it sends `finalizeDeposit`
from the operator's wallet. The USDC withdrawal takes back all three USDC deposits, 2.02 USDC,
and the two deposits are checked only after it is paid, so a failure in them cannot leave the
run's USDC in its bridge. Each
test is one step and asserts what the step must have produced, from the chains or from the
log of the job that did it; `-x` stops at the first failure, which names the step, what it
waited for and the tail of the log.

| Tests | Step |
|---|---|
| `test_00`–`02` | Clean this network's earlier deployments (their logs stay, and so do other networks' runs); the shared key signs for `ARBITRUM_SEPOLIA_E2E_ADDRESS`, and the network's deployer has gas and ≥ 2.02 USDC or the shared key can top it up; the Sepolia sync committee does not change within the next 2 hours; `test_03` authenticates a fresh pin before the prover build |
| `test_10`–`14` | The zerostate bridge is Active at 1.23.0; the commit is built on the prover host; a history-only GraphQL server is started on the local network (`test_11b`, see below) and serves block 128 from the block manager's history proofs store while its main database holds no block; GraphQL and every node are reachable through the tunnels, and behind `qhistory` the jobs reach that history-only server and not the network's own (`test_12`); the `top-up` job funds the network's deployer from the shared key (`test_13`); the Sepolia committee window still holds for the rest of the run (`test_14`) |
| `test_20`–`23` | Genesis at the network's start, seq_no 0 (L2 anchoring, as the live relayer runs; zero anchor, the BK set at 0 from GraphQL, which has to serve `blockchain.latestBkSet`); the bridge, oracle and four verifiers have code and the bridge's configuration; `deployL2Verifier` records the verifier; `setTrustedL1Bridge(421614, bridge)`, and the bridge holds the genesis anchor |
| `test_30`–`32` | The keys of `daemon-live` and `daemon-withdraw-live` get gas and differ from each other and `owner()`. Only derived keys reach the EVM relayer job. The AN daemons use a fresh sender key; the operator's wallet, an `UpdateCustodianMultisigWallet_v2` of one custodian, is deployed and funded; `daemon-live` (from `BRIDGE_BOOTSTRAP_SEQNO=0`), `daemon-withdraw-live`, `arbitrum-anchors` and `deposit-relayer daemon` with that wallet log their start; three empty multisigs: one for the CLI's deposit and one for each of the two deposits behind a burst of logs, so that every credit shows on a recipient of its own |
| `test_40`–`44` | `deposit send` (job `cli-deposit`): sent, Deposit event, the bridge on the AAVE market of 421614 (`aavePool()`, `aUSDC()`) and part of the 2 USDC supplied to it (`suppliedPrincipal() > 0`) — as soon as the network is up; the two deposits through `EventBurst` (`test_41a` never fails: with the CLI's USDC already in the bridge, what goes wrong there is kept for `test_80`, and the withdrawal takes back what was really deposited); then the withdrawals, alongside them: a second multisig gets the deposited USDC, the bridge's USDC liabilities once `burst-deposit` has ended (2.02 USDC when all three deposits were made), which the owner mints with `mintAndSendBridged` for 421614; `withdraw send` (job `cli-withdraw-send`, logs `cli-withdraw-send-usdc`, `-nackl`) burns that USDC and the 5 NACKL; daemon-withdraw-live finds both |
| `test_50`–`55` | While the deposit waits for its assertion: the light client's step proving key is generated once (`lc-keygen`) and its VK is `EthBeaconLightClient`'s `VK_BLOB`; `eth-lc-relayer prove-one` proves the latest Sepolia finality update; `deployLightClient` deployed the light client without a committee; `bridge-owner` uses separate light-client and bridge owner keys for `set-gloas-fork-slot`, `set-committee` and `flip-owner`; the owner's anchors are off for 11155111 (`flip-owner`) and 421614, and the light client's owner rotation is off; `eth-lc-relayer daemon` gets its first checkpoint accepted |
| `test_60`–`65` | The light client accepts a span (`submitAncestry`). The verifier anchors both the USDC and NACKL blocks, which can fall in different Arbitrum assertions. The 30-minute credit timeout starts once both blocks are accepted. The deposit relayer credits both deposits. For each one, `deposit proof --tx-hash` (job `cli-deposit-proof`, logs `cli-deposit-proof-usdc`, `-nackl`) builds the receipt proof and ends `already_finalized`. The multisig holds 2 USDC. |
| `test_70`–`74` | `verifyBlock` covering both burns (the first bundle, 16384); daemon-withdraw-live proves and pays the USDC burn out of what the USDC deposits brought, pulling what it needs back from AAVE (`WithdrawnFromAave`, nothing left booked as supplied), then the NACKL burn; `withdraw proof --tx-hash` of each (job `cli-withdraw`, logs `cli-withdraw-usdc`, `-nackl`) builds the Circuit 4 proof and ends `already_paid`; 2.02 USDC back on the network's deployer |
| `test_73`, `73a`–`73d` | The USDC proof of `cli-withdraw` reads the blocks of its witness from the history-only server (`HISTORY=usdc`: `--proof-gql-endpoint http://qhistory/graphql`), the NACKL proof from the network's own; the burn is captured from the network's own in both. Each run leaves its proof as `withdraw-proof-<token>.json`, and the file is that run's own and pays what the burn withdrew: the nullifier the run reported, its token, anchor layer 2, the amount, the recipient, chain 421614 and this run's bridge (`73a`). The bridge would pay both but for their spent nullifiers: each names the Acki Nacki bridge it trusts (`bridgeWithdrawalDappFr`, `bridgeWithdrawalAccFr`), ends at a root its layer-2 window holds (`isKnownLayerAnchor`), and its `bridgeWithdrawalVerifier()` accepts it in a direct `verifyWithdrawal` call (`73b`) and answers false to the USDC proof with one bit flipped past its public inputs (`73c`); the CLI's log names `qhistory` for USDC and no proof endpoint for NACKL (`73d`) |
| NACKL (`test_21`, `23`, `42b`, `43`, `45`, `46`, `66`, `71b`, `75`, `76`) | `deploy` adds a test NACKL token minted by the bridge, 1000 NACKL on the deployer, listed under id 1; `setBridgeToken(421614, NACKL, 1)`; a multisig gets 5 NACKL from the giver; `withdraw send` burns them, and the bridge keeps them locked for 421614 and for this bridge (`getNacklLockedTo`); `cli-deposit-nackl` (`deposit send`) deposits 3 NACKL, burned on 421614 and unlocked to the deposit's multisig; daemon-withdraw-live's `withdrawByProof` mints the 5 NACKL at once; the supply, the lock and `nacklState()` reconcile |
| `test_77` | How long each proof took on the prover host, printed from the relayer job's log: the bundle's Circuit 1A/1B and Circuit 2 proofs, every `aggregate-proof` run, the start and end of the withdrawal's proof |
| `test_80`–`81` | Both deposits behind a burst of logs were sent, and each receipt has the bridge's Deposit log behind 110 and 200 others; each is minted to its own recipient, 0.01 USDC and no more (the wait ends at once if `deposit-relayer` exited or gave either up) |
| `test_82`–`84` | The deposit behind 110 logs was never sent from the wallet; the one behind 200 took exactly one `finalizeDeposit` sent from the operator's wallet (both read from the `deposit-relayer` job's log by deposit id); the relayer's own state file keeps neither deposit: no open send in `wallet_attempts`, nothing outstanding, parked or set aside, its cursor past both (`relayer-state` copies the file for the runner) |
| `test_85` | The operator's wallet paid for its one send and nothing else: its balance is down by no more than three times the value the relayer attached; the spend is printed |

`test_00_helpers.py` runs first and needs no host: it checks the helpers that read a job's log
(tracing prints colour codes around every field), a receipt and the relayer's state file.

### The history-only GraphQL server

A block manager rotates its archive away within about a day and a half; what a withdrawal
proof needs of older blocks then lives only in its history proofs store
(`bm-history-proofs.db`). The local network is two hours old, so that state is made instead of
waited for: `history-gql-on-host.sh` starts `q_server_history` next to the network's own
`q_server0`, from the same image, on the block manager's data volume, with an empty copy of
the schema as its main database and no archive beside it. A block it returns can only have
come from the store. It listens on 127.0.0.1:3001 of the local-network host, joins the
network's compose project and is removed with it.

`test_11b` starts it and asks it two things through the runner's tunnel: block 128 with its
history proofs (the first layer-1 root, which the witness of a withdrawal anchored at layer 2
reads; the store has to hold the chain from there), and the latest block of its main
database, which must not exist while the network's own server has one. A connection refused
while the server starts is waited out (up to 300 s); the server itself starts only once the
block manager has written the store, so a block manager that writes none shows here as a
server that never answers. `test_12` asks the same from the prover
host, through `qhistory`: the `probe` job leaves the three raw GraphQL answers in its output
directory and the runner judges them, so a `qhistory` proxy that leads to the network's own
server fails the run there instead of letting the proof below read the wrong server.

The acki-nacki branch has to build a block manager that writes the store from the network's
first blocks and a gql-server that serves `blockByHeight` from the store alone.

The withdrawal proof that reads it is the USDC one of `test_73`. A burn already paid is refused
by the bridge on its nullifier before the proof is looked at, so `already_paid` says nothing of
the proof, nor of anything else the bridge checks before it. `test_73b` therefore asks the
bridge the rest with its own views: the Acki Nacki bridge the proof names, whether the layer-2
root the proof ends at is in the bridge's window (the root the witness blocks led to, read from
the history store for USDC), and its withdrawal verifier itself, an `eth_call` that costs
nothing and changes nothing. `test_73c` shows that call refusing a proof with one flipped bit. Both answers are read as one whole ABI word; a revert, a timeout
or an RPC error fails the step.

Before using the new `lc-bootstrap` job, install these three files from the same
reviewed commit into the prover host's operator-controlled `<CI directory>/bin/`:
`prover-host/ci-entry`, `prover-host/refresh-lc-trust.py` (paths relative to this
README), and `crates/eth-light-client-relayer/src/bin/verify_beacon_anchor.py`
(relative to the repository root). Python 3 and a working HTTPS CA store are required.
The installed files must stay outside candidate-writable mounts. A PR cannot update them.

Provision `trust/lc-beacon-trust.json` once, outside the candidate checkout and writable
parameter/cache trees. This replaces the earlier static `anchor` profile:

```json
{
  "chainId": 11155111,
  "genesisValidatorsRoot": "0x<independently authenticated 32-byte root>",
  "trustedBeaconUrl": "https://operator-approved-beacon.example",
  "independentBeaconUrl": "https://independent-beacon.example"
}
```

`trustedBeaconUrl` is an explicit trust authority for new CI bootstraps: authenticate and
approve its operator independently of the candidate bundle. `independentBeaconUrl` must
have a different hostname and be independently controlled. Both URLs must be public,
credential-free HTTPS origins. Hostname separation alone does not establish independent
control. There is no implicit default authority or fallback to an old static pin.

The installed `refresh-lc-trust.py` obtains the authority's finalized beacon root and
bootstrap fork, then uses the installed checker to verify both providers' network identity,
current-period committee inclusion and finalized, execution-validated header at that root.
The genesis root remains operator-pinned. Requests have a 20-second transport timeout and
bounded responses; redirects are refused. Provider disagreement, unavailable data, a wrong
network or a previous-period finalized root stops the run instead of publishing a new pin.
Immediately after a period boundary, current-period finality must become available before
starting a run; the existing committee-window gates still apply.

The pipeline's `beacon-trust` step calls the installed `beacon-preflight` verb before
`prepare-host`, builds, network provisioning and top-ups. `test_03` repeats that check before
the prover build for direct pytest runs. These checks require no candidate artifacts,
container, owner key or write. `test_14` runs `lc-trust-preflight` before deployments;
`test_39` repeats it immediately before the first deposit. Each preflight obtains a fresh
pin through the installed helper and atomically replaces a public per-run snapshot outside
candidate-writable mounts. The container then corroborates it against the primary and
independent providers. The dispatcher never reads a candidate bundle, output or cache to
establish trust.

Only `lc-trust-preflight` and `lc-bootstrap` receive that snapshot, mounted read-only as
`/run/lc-beacon-trust.json`. Its existing `anchor`/`independentBeaconUrl` format is unchanged.
Bootstrap reuses the successful pre-deposit snapshot even if the source profile
changes later. It passes the anchor, both providers and the matching step prover to the
owner's existing bundle/commitment check. No recurring manual pin refresh is needed.

The one trusted input is the Sepolia light client's committee:
`lc-prove` proves the latest finality update from the beacon chain
(`https://lodestar-sepolia.chainsafe.io`, `BEACON_URL` in `prover-host/jobs/common.sh`), and
`lc-bootstrap` sets the committee that signed it. Once the runner reads it back, `lc-flip`
switches the owner off. From there the
light client accepts one finalized checkpoint per epoch; `eth-lc-relayer arbitrum-anchors` sends it
the blocks of the epoch an assertion landed in (`submitAncestry`) and proves the deposit's Arbitrum
block from that assertion. The light client follows a new sync
committee (every ~27 h) only by a rotate proof, which does not run live yet, so a run must
not cross one: `test_02` refuses to start a run that would.

Owner calls and Acki Nacki reads run on this host (`an-on-host.sh` →
`python/arbitrum_e2e_an.py`).

The provers, daemons and the CLI run on a separate **prover host**, not on this one: bundle
proving peaks at ~23 GB and reads ~40 GB of SRS and keys. One prover host serves every local
network. The runner reaches it with a CI key whose `authorized_keys` entry allows only the
dispatcher (a copy of `tests/e2e/local-net/prover-host/ci-entry` in the CI directory's `bin/`)
and each network's seven tunnel ports (the table above; 127.0.0.1:28080, :28081 and
:28600–28604 for a branch from before the networks were numbered). `prover-host/permitlisten.sh
<CI directory>` prints that entry's options; they also pin local forwarding to a closed port
(`permitopen`), since `port-forwarding` would otherwise let the key reach any port on the host
and, through unix-socket forwarding and the CI user's docker group, the docker socket. One key
permits every network's ports: a run can bind another network's, nothing keeps it from it but
the run's own code. `permitlisten` covers TCP only: the key can still open a unix-socket
remote forward wherever the CI user can write, which `AllowStreamLocalForwarding no` for that
user in the prover host's sshd configuration closes. The copy is installed by hand: a pull request cannot change
what runs, and PR code runs only inside the containers the dispatcher starts, with no docker
socket and capped memory and CPU (40 GB / 12 cores for the build, 64 GB /
32 cores for the provers that have to keep pace: the light client's step prover, which has an
epoch for each proof, `daemon-live` and the withdrawal's Circuit 4; 8 GB / 4 cores for the rest).
Every container the dispatcher starts runs with `--cpu-shares 256`, about a tenth of the
weight of a container that sets none (cpu.weight 10 against 100 on cgroup v2): when runs side by
side want more cores than the host has, they slow each other down before they slow the bridge
services the host also runs. Memory is capped per container only, not across runs; with
`--oom-score-adj 1000` a CI container is what the kernel kills first when it runs out. The docker
build itself runs in the daemon at the default weight and uncapped, one at a time: every stage
of a build that hangs is ended (50 minutes for the binaries, 30 for each image and for forge),
and a build waits at most 90 minutes in all for the build lock (`test_11` gives the build 130
minutes; a branch from before the networks gives it 60, and may run out queued). One run took up
to ~50 GB and ~30 cores at its peaks and ~9 cores on average (cadvisor, six runs of
November–December). Since the queues may take their time, `test_14` checks the Sepolia
committee window again for the rest of the run, before anything is deployed.
It builds each commit once with `docker/Dockerfile`:
the `tools` target gives every binary as plain files (`/bin-ci` in the jobs; `ackinacki-bridge`
with `dev-unfixed-bridge`, since no release has set `MIN_BRIDGE_VERSION` yet), and the
`bridge-relayer`, `bridge-eth-lc-relayer` and `bridge-deposit-relayer` targets give the
service images, so the service jobs (`relayer`, `lc-relayer`, `anchors`, `deposit-relayer`,
`lc-keygen`, `lc-prove`) run from the images a host deploys. `prover-host/build.sh` then
builds the EVM contracts for `deploy.sh`. The jobs run on a docker network of its own where
`nginx0`, `qhistory` and `node0..4` are proxies to the runner's tunnels. The dispatcher's copy on the host
must be updated by hand when `ci-entry` changes.

`qhistory` is the history-only GraphQL server of the local network (see above): port 80 of
that name leads to the network's second tunnel port on the prover host (28101 + 10·k; 28081
for a run without a network number), the runner's tunnel to 127.0.0.1:3001 on the
local-network host. It needs two things done by hand on the prover host, once: the current
`ci-entry` in the CI directory's `bin/`, and that port in the `permitlisten` list of the CI
key's `authorized_keys` entry (`permitlisten.sh`). Each one missing fails the run
at its own step and names itself there. Without the port in `permitlisten` the runner's
tunnel does not come up, and the first step that needs the tunnels, `test_11b`, fails in its
setup with `an ssh tunnel did not come up`. With the port permitted and an older `ci-entry`,
the jobs have no `qhistory`, and `test_12` fails with `the jobs do not reach qhistory`. A
branch whose `ci-entry` has no `qhistory` runs with the new copy as before: the extra proxy
stays idle.

A run is named `arbitrum-e2e-<network>-<UTC timestamp>`. Its work directory is `runs/<run>/` and its
logs `run-logs/<run>/<job>.log` in the CI directory, an external volume every job mounts as
`/logs`: the logs outlive the containers, and the next clean of the same network removes the
rest. A clean also removes the service images of commits no run has used for a day (`build`
and `job` mark a commit used), or beyond the twelve used last, unless a container uses them.

| Secret | Holds |
|---|---|
| `PROVER_HOST`, `PROVER_HOST_PORT`, `PROVER_HOST_USER` | the prover host's ssh address, port and user: three secrets so the log masks each |
| `PROVER_HOST_SSH_KEY` | the private half of its CI key, newline-joined with `@` |
| `ARBITRUM_SEPOLIA_E2E_PRIVATE_KEY` | the shared key on Arbitrum Sepolia. Each network's deployer and depositor is derived from it (keccak256 of the key and `local-network-<network>`, as `jobs/common.sh` `derive_key`), and that one's relayer and burner keys in turn, so runs side by side never share a nonce; the shared key itself sends only the top-ups, one at a time (a branch from before the networks were numbered still deploys with it, see above). Its address, `ARBITRUM_SEPOLIA_E2E_ADDRESS`, is public and set in the pipeline itself; `test_01` checks the key against it |

The shared key needs Arbitrum Sepolia ETH and USDC: the `top-up` job (`test_13`) sends a
network's deployer gas up to 0.009 ETH once it has less than 0.006, and USDC up to the 2.02 the
run moves, one network at a time (a lock
in the prover host's CI cache). A run deploys a bridge (~0.0013 ETH) and `EventBurst`, funds the
two derived senders and moves 2.02 USDC there and back; a run that fails between the deposits and
the payout leaves them in its bridge, and the next run on that network takes 2.02 USDC more.

Where they come from:

- ETH: Ethereum Sepolia ETH (a proof-of-work faucet mines it) crosses to Arbitrum Sepolia through
  the rollup's inbox, `depositEth()` on `0xaAe29B0366299461418F5324a79Afc425BE5ae21`, to the
  same address there in about ten minutes; then a plain transfer to the shared key.
- USDC: Circle's test USDC (`0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d`) trades on Uniswap v3 on
  Arbitrum Sepolia, so testnet ETH buys it; https://faucet.circle.com is the other way, where it
  is reachable. A thousandth of an ETH bought about 160 USDC in December 2026; QuoterV2
  `0x2779a0CC1c3e0E44D2542EC3e79e3864Ae93Ef0B` quotes a swap, and SwapRouter02 makes it:

  ```sh
  cast send 0x101F443B4d1b059569D643917553c771E1b9663E \
    "exactInputSingle((address,address,uint24,address,uint256,uint256,uint160))" \
    "(0x980B62Da83eFf3D4576C647993b0c1D7faf17c73,0x75faf114eafb1BDbe2F0316DF893fd58CE46AA4d,3000,<to>,<wei in>,<least USDC out>,0)" \
    --value <wei in> --rpc-url https://sepolia-rollup.arbitrum.io/rpc --private-key <payer>
  ```

## Knobs (one place each; the future ansible role takes them over)

| knob | where | value / meaning |
|---|---|---|
| hosts, user, port | ansible inventory `ansible/inventory/bridge/e2e/local-net.yml` in the private infrastructure repository (groups `bridge_e2e_i0` … `bridge_e2e_i5`; `bridge_e2e` is i5 for branches from before the networks were numbered; cloned by `inventory-clone` from the `LOCAL_NET_INVENTORY_REPO` secret) and the Woodpecker secrets `LOCAL_NET_HOST_I0` … `_I4`, `LOCAL_NET_HOST` (i5) and `LOCAL_NET_CI_USER` for the plain ssh steps | the hosts are not named in this public tree; i5 is dexdo's e2e host, shared through the lease. A step that names a secret which does not exist makes Woodpecker refuse the whole pipeline |
| `acki_dir`, `dexdo_deploy_dir` on the host | pipeline `variables` `acki_dir_on_host`, `dexdo_deploy_dir_on_host`, passed as `-e` extra vars | `/opt/acki-nacki-bridge`, `/opt/acki-nacki-bridge/.no-dexdo`. The acki-nacki playbooks define both as play vars, which outrank inventory vars; only `-e` wins. `full_cleanup=true` removes both paths |
| ssh private key | Woodpecker secret `LOCAL_NET_SSH_KEY` | newline-joined with `@` (dexdo convention); public key in every host's `authorized_keys` |
| host keys | `ansible/inventory/bridge/e2e/known_hosts` in the private infrastructure repository (`ssh-keyscan -t ed25519` of each host's name and its address) | every ssh/scp step installs it as `~/.ssh/known_hosts` and runs with `StrictHostKeyChecking=yes`; the ansible steps get it through the inventory's `ansible_ssh_common_args`. Refresh a host's lines when its VPS is rebuilt; until then the pipeline stops at `prepare-host` |
| GitHub token | Woodpecker secret `ACKI_NACKI_GH_TOKEN` | read access to private gosh-sh/acki-nacki and to the inventory repository; used through a temporary `~/.netrc` on the runner and, by `dexdo-e2e-up.yml`, on the host |
| acki-nacki branch and build | pipeline `variables` `acki_branch`, `acki_image_tag` (`latest-dev` for a push build of `dev`; `br_<branch>`, with `/` as `_`, is a pull request's source branch), `registry` | the branch must carry `tests/dexdo/up.sh`, `ansible/dexdo-e2e-*.yml` and `contracts/scripts/bridge_contracts.py`, and its gql-server must serve `blockchain.latestBkSet` (gql-server >= 1.5.0); the images must carry the `org.opencontainers.image.revision` label (acki-nacki's CI sets it). node and all-bin of the tag must be one build (`block-manager` is rebuilt on its own cadence and runs as found). The resolved commit and digests are printed by `resolve-acki` in every run. `nginx0` is not pinned: acki-nacki's compose names `docker.gosh.sh/ackinacki-nginx` without a tag and `up.sh` does not pull it |
| tvm-cli / tvm-debugger | `tvm_cli_version`, `tvm_cli_sha256`, `tvm_debugger_sha256` | tvmlabs/tvm-sdk release; acki-nacki's `contracts/compiler/*` are macOS arm64 builds and cannot run in CI. On the host the test uses the host's `tvm-cli` only when `tvm-cli version` reports the pinned version, otherwise the release is fetched and checked |
| sold | `sold_version` + `sold_sha256` | gosh-sh/TVM-Solidity-Compiler release, verified before use |
| trusted L1 bridge baked into the zerostate | `bridge_zs_l1_bridge` | any 20-byte address for a local network |
| lease guard/lease files | `host-lease.sh`, `run-test-on-host.sh` | `/var/lock/dexdo-e2e.{lock,lease}` on each host, the same files and protocol as dexdo's `tests/e2e/host-lease.sh`, TTL 5400 s as there (both sides must agree on when a lease is dead); bridge ids are `bridge-pr<pull request>-<pipeline>` or `bridge-manual-<pipeline>`, and a run of a branch from before the networks were numbered still uses `bridge-<pipeline>` |
| test endpoint | `run-test-on-host.sh` `NETWORK_ENDPOINT` | `http://127.0.0.1:80`, GraphQL `http://127.0.0.1/graphql` |
| withdrawal destination chain | test default `DST_CHAIN_ID` (11155111) | also the `chainId` of `mintAndSendBridged` |
| readiness waits | `run-test-on-host.sh` `API_WAIT_SECS` (default 600); test env `BRIDGE_READY_TIMEOUT_SECS` (default 180), `ACCOUNT_STATUS_TIMEOUT_SECS` (default 60) | the runner waits for nginx0's node to serve the zerostate bridge account (node0 may have come up late and still be syncing; the other nodes' APIs are behind the token nginx0 adds, so they are no alternative), the test then re-checks it; a block must finalize before `deployx` shows up (10 s was too short on the five-node network) |

Host prerequisites (a VPS; 8 cores / 22 GB / 190 GB are plenty): Ubuntu 24.04, docker with
compose v2, a registry login for docker.gosh.sh (pulls by `resolve-acki` and by `up.sh`), a CI
user with passwordless sudo and the docker group, and a `tvm-cli` on `PATH`: `up.sh` runs its
readiness probe with it during `net-up`, before the test's own fetch could help (any working
version does for the probe; the test itself uses the pinned one).

## By hand

Use a throwaway acki-nacki worktree for the generation: `gen-zerostate.sh` rewrites the
`BRIDGE_COMMIT` pin, overwrites the tracked `contracts/compiler/*` binaries and writes
`config/`. Linux x86_64 only.

```sh
# <acki_image_tag>: the pipeline variable of that name in .woodpecker/local-net-e2e.yaml (br_dev is a pull request build, not dev's latest commit)
# on the host: which build of the branch (prints ACKI_SHA, the image digests and the helpers dir)
ssh USER@HOST "REGISTRY=docker.gosh.sh TAG=<acki_image_tag> WORK_ROOT=\$HOME/bridge-e2e bash -s" < tests/e2e/local-net/resolve-acki-on-host.sh
# controller: check out acki-nacki at ACKI_SHA, scp the two helpers into HELPERS_DIR, then
HELPERS_DIR=… ACKI_DIR=/path/to/acki-nacki-worktree BRIDGE_REPO=/path/to/bridge BRIDGE_SHA=$(git rev-parse HEAD) \
BRIDGE_ZS_L1_BRIDGE=0x0000000000000000000000000000000000000001 DISABLE_BLACKLIST=true tests/e2e/local-net/gen-zerostate.sh
ssh USER@HOST "bash -s -- acquire bridge-manual-0" < tests/e2e/local-net/host-lease.sh
# on the host: acki-nacki at ACKI_SHA with up.sh.patch applied (what CI does; the playbook's own clone stays off)
scp tests/e2e/local-net/up.sh.patch USER@HOST:bridge-e2e/up.sh.patch
ssh USER@HOST "ACKI_REPO=https://github.com/gosh-sh/acki-nacki.git ACKI_SHA=<ACKI_SHA> ACKI_DIR=/opt/acki-nacki-bridge GITHUB_TOKEN=… PATCH=\$HOME/bridge-e2e/up.sh.patch bash -s" < tests/e2e/local-net/checkout-acki-on-host.sh
ansible-playbook -i /path/to/infrastructure/ansible/inventory/bridge/e2e/local-net.yml /path/to/acki-nacki/ansible/dexdo-e2e-up.yml \
  -e target=bridge_e2e_<network> -e acki_repo= -e acki_dir=/opt/acki-nacki-bridge \
  -e config_src=/path/to/acki-nacki-worktree/config -e env_src=/path/to/acki-nacki-worktree/docker/.env \
  -e dexdo_net_image_tag=<acki_image_tag> -e dexdo_node_image=<NODE_IMG> -e dexdo_gql_image=<GQL_IMG> -e dexdo_bm_image=<BM_IMG> -e dex_test_notes_cnt=0
ssh USER@HOST "PIPELINE_ID=bridge-manual-0 BRIDGE_SHA=<sha> ACKI_DIR=/opt/acki-nacki-bridge bash -s" < tests/e2e/local-net/run-test-on-host.sh
ansible-playbook -i /path/to/infrastructure/ansible/inventory/bridge/e2e/local-net.yml /path/to/acki-nacki/ansible/dexdo-e2e-down.yml \
  -e target=bridge_e2e_<network> -e acki_dir=/opt/acki-nacki-bridge -e dexdo_deploy_dir=/opt/acki-nacki-bridge/.no-dexdo -e full_cleanup=true
ssh USER@HOST "bash -s -- release bridge-manual-0" < tests/e2e/local-net/host-lease.sh
```

The shared dispatcher supports both current-dev branches and branches with early trust
preflights. A legacy branch that calls `lc-bootstrap` directly gets a fresh authenticated
snapshot from the installed helper if its run has none. Branches with preflights keep
reusing their checked snapshot. Neither path reads candidate output on the host.

For the shared-host cutover, provision the source profile and install the matching helper
and checker first, then replace `ci-entry` before launching the new workflow. The new
dispatcher handles old and new callers together; the old dispatcher cannot run the new
`beacon-preflight` verb. Use the same installed source profile for both caller versions.
