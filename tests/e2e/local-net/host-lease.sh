#!/usr/bin/env bash
# Host-wide pipeline lease for a local-net e2e host. Each local network (i0..i5,
# tests/e2e/local-net/README.md) is a host of its own with a lease of its own. The
# one behind the plain `local-network` label is shared with gosh-sh/dexdo's e2e,
# which arbitrates the SAME guard and lease files with the same protocol
# (tests/e2e/host-lease.sh there): a bridge run and a dexdo run never hold the host
# at once. Bridge ids are `bridge-pr<pull request>-<pipeline>`, or
# `bridge-manual-<pipeline>` for a run started by hand, so they can never collide
# with dexdo's numeric ones; branches from before the networks were numbered use
# `bridge-<pipeline>`.
#
# More than one CI pipeline can reach this host, but only one may hold the
# network at a time: `up.sh` tears down and recreates the whole stand as its
# first step, so a second pipeline starting while a first is still testing
# would wipe the network out from under it. This lease is the arbitration
# between pipelines; it says nothing about processes within a single run.
#
# The guard is a fixed path outside any checkout: /var/lock/dexdo-e2e.lock.
# It is never renamed, replaced, or removed, so every acquire/renew/assert/
# release/takeover always flocks the SAME inode. A lock held on a file that
# gets replaced (e.g. by a config-delivery step overwriting a checkout)
# protects nothing, because the next process just opens a different inode
# and never contends with the first lock at all.
#
# The lease data lives in a separate file, /var/lock/dexdo-e2e.lease, holding
# "pipeline_id timestamp". Keeping the mutable data out of the guard file
# means the guard's own inode never has to be touched to update the lease.
#
# Usage: host-lease.sh acquire|renew|assert|reclaim|release <pipeline_id> [ttl_secs]
set -euo pipefail

GUARD=/var/lock/dexdo-e2e.lock
LEASE=/var/lock/dexdo-e2e.lease

CMD=${1:?usage: host-lease.sh acquire|renew|assert|reclaim|release <pipeline_id> [ttl_secs]}
ID=${2:?pipeline_id is required}
# A whitespace-bearing id corrupts the "id timestamp" line on write: reading
# it back splits on the whitespace, so the id we compare against later is
# only the first token, never matching the id that was actually passed in.
# The lease would then be un-renewable and un-releasable by its own owner
# until it aged out on its own. Reject before it's ever written.
case "$ID" in
  *[[:space:]]*) echo "FATAL: pipeline_id must not contain whitespace: '$ID'"; exit 64 ;;
esac
# TTL only guards against a DEAD pipeline (cancelled, timed out or killed
# without releasing). A LIVE one never hits it: the net-up, network-blocks,
# run-test and arbitrum-e2e steps call `assert` before touching the host,
# dump-logs and net-down call `reclaim` (below), both renew the timestamp as they
# check it, the arbitrum-e2e tests renew it every 300 s (conftest.py), and
# run-test-on-host.sh renews every 300 s in the background while the test
# runs. Two steps reach the host before lease-acquire and do not assert:
# prepare-host (package install, docker group: idempotent) and resolve-acki
# (`docker pull` of branch tags and `docker cp` into the CI user's home);
# neither touches a stand, and both pipelines run their nodes by digest, so a
# moved tag changes nothing for a network another run holds. 5400 s (90 min)
# is dexdo's value, kept identical on purpose: both pipelines must agree on
# when a lease is dead, or one could take over a lease the other still
# considers live. A dead run blocks the host for that long at most.
#
# A lease an earlier run of the SAME pull request holds (a lower pipeline number)
# is taken over at once; a later one's is not: the older run gives up.
# Woodpecker cancels a pull request's running pipeline on a new push, and a
# cancelled run never releases (no step runs after a cancel), so waiting on it
# only ever waits on a run that is gone. If the older run is still alive, its
# next `assert` fails and it stops. net-up then tears down what that run left.
# A live lease of any other run, another pull request's or one started by hand,
# is waited out like dexdo's: runs on different networks go side by side, runs on
# the same network one after the other. A lease in the old form `bridge-<pipeline>`
# (a branch from before the ids named their pull request) is waited out too while
# it is live: it may be another pull request's run. That branch's own copy of this
# script still takes over every bridge lease at once, so such a branch should be
# brought up to date before it runs beside the others on the same network.
#
# /var/lock is a tmpfs: a reboot of the host empties the lease under a live run.
# `reclaim` lets that run's dump-logs and net-down go on (the lease is free, so
# the network on the host is still its own); it refuses when another run holds
# the lease by then. `release` of a lease nobody holds is not an error.
TTL=${3:-5400}

# All state transitions run under this flock. Acquiring, reading the current
# lease, deciding whether it is free/ours/expired, and writing the new owner
# are one atomic unit here — never separate operations a second process could
# interleave with. A naive check-then-write (read lease, decide, THEN flock)
# would let two pipelines both observe the same expired lease and both
# conclude they're allowed to take it.
with_guard() {
  exec 9>"$GUARD"
  flock -w 30 9 || { echo "FATAL: guard busy (flock on $GUARD not acquired within 30s)"; exit 70; }
  "$@"
}

_now() { date +%s; }

_read() {
  # An empty lease file (a write that died before its first byte) reads as
  # free: without `|| true`, `read` hitting EOF would end the script under
  # `set -e` with no message, and the host would stay wedged until the file
  # was removed by hand.
  L_ID=""
  L_TS=0
  if [ -f "$LEASE" ]; then
    read -r L_ID L_TS < "$LEASE" || true
  fi
  # An id with no valid numeric timestamp (e.g. a write torn mid-`echo`, or
  # any other corruption that leaves a bare id on the line) must not be
  # treated as merely "free": bash arithmetic reads an empty or non-numeric
  # L_TS as 0, which would make do_acquire's age computation come out
  # enormous and take it over as if it were simply long expired. That is
  # this lease's one way to fail OPEN instead of closed. Refuse instead of
  # guessing what a malformed record meant.
  if [ -n "$L_ID" ]; then
    case "$L_TS" in
      ''|*[!0-9]*)
        echo "FATAL: malformed lease file $LEASE (id '$L_ID' has no valid timestamp)"
        exit 73
        ;;
    esac
  fi
}

# The pull request a bridge id names: bridge-pr<N>-<pipeline> -> N; nothing otherwise.
_pr_of() {
  case "$1" in
    bridge-pr[0-9]*-[0-9]*) local rest=${1#bridge-pr}; echo "${rest%%-*}" ;;
  esac
}
# The pipeline number of a bridge-pr<N>-<pipeline> id.
_pipeline_of() { echo "${1##*-}"; }

do_acquire() {
  _read
  if [ -n "$L_ID" ] && [ "$L_ID" != "$ID" ]; then
    AGE=$(( $(_now) - L_TS ))
    MINE=$(_pr_of "$ID")
    THEIRS=$(_pr_of "$L_ID")
    if [ -n "$THEIRS" ] && [ "$THEIRS" = "$MINE" ]; then
      if [ "$(_pipeline_of "$L_ID")" -gt "$(_pipeline_of "$ID")" ]; then
        echo "FATAL: a later run of the same pull request holds the lease ($L_ID): this one is superseded"
        exit 74
      fi
      echo "lease of $L_ID (age ${AGE}s) belongs to an earlier run of the same pull request: taking it over"
    else
      if [ "$AGE" -lt "$TTL" ]; then
        echo "FATAL: live lease held by pipeline $L_ID (age ${AGE}s < TTL ${TTL}s)"
        exit 71
      fi
    fi
  fi
  # Reaching here means the lease is ours already, absent, or expired.
  # Takeover of an expired lease happens right here, still under the guard's
  # flock, with the freshness re-checked above after acquiring it (not
  # before) -- so a second pipeline racing to take over the same expired
  # lease cannot also see it as free: whichever one gets the flock first
  # writes and wins, and the second sees the new owner once it gets its turn.
  echo "$ID $(_now)" > "$LEASE"
  echo "lease acquired by $ID"
}

do_renew() {
  _read
  [ "$L_ID" = "$ID" ] || { echo "FATAL: lease is not ours (held by ${L_ID:-nobody})"; exit 72; }
  echo "$ID $(_now)" > "$LEASE"
}

do_assert() {
  _read
  [ "$L_ID" = "$ID" ] || { echo "FATAL: owner check failed ($L_ID != $ID)"; exit 72; }
  # assert IS the heartbeat: every pipeline step that touches the stand calls
  # this before doing anything (see the TTL note above for the two pre-lease
  # steps that do not), and this write is what keeps the lease from aging past
  # TTL while the pipeline that owns it is still alive and taking steps.
  # Without this renew, a long step would let the lease go stale out from
  # under a run that is still very much in progress.
  echo "$ID $(_now)" > "$LEASE"
}

do_reclaim() {
  _read
  if [ -z "$L_ID" ]; then
    echo "lease was free (the host rebooted?): taken back by $ID"
  elif [ "$L_ID" != "$ID" ]; then
    echo "FATAL: owner check failed ($L_ID != $ID)"
    exit 72
  fi
  echo "$ID $(_now)" > "$LEASE"
}

do_release() {
  _read
  if [ -z "$L_ID" ]; then
    echo "lease already free"
    return 0
  fi
  [ "$L_ID" = "$ID" ] || { echo "FATAL: refusing to release a lease this pipeline doesn't own"; exit 72; }
  rm -f "$LEASE"
}

case "$CMD" in
  acquire|renew|assert|reclaim|release) with_guard "do_$CMD" ;;
  *) echo "FATAL: unknown command '$CMD' (want acquire|renew|assert|reclaim|release)"; exit 64 ;;
esac
