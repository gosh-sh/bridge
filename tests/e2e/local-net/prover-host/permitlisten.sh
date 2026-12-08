#!/usr/bin/env bash
# Prints the authorized_keys options of the CI key on the prover host: the dispatcher as its
# forced command and the tunnel ports of every local network (ci-entry `ports`: 28100 + 10*k and
# the six after it for network ik, i0..i5), plus 28080, 28081 and 28600-28604 for a branch from
# before the networks were numbered. The key itself follows the options on the same line.
#
# `port-forwarding` turns forwarding back on after `restrict`, local forwarding included, and
# sshd allows unix-socket forwarding by default: without `permitopen` the key would reach any
# port on the host's loopback and network and, through the CI user's docker group, the docker
# socket. The runner only ever forwards remote ports (-R) here, so local forwarding is pinned
# to a closed port (authorized_keys has no `permitopen=none`); checked 2026-12-08 with a test key
# with these options: -L to the docker socket and to a loopback port refused, TCP -R only on the
# listed ports. permitlisten covers TCP only: a unix-socket -R wherever the CI user can write
# stays possible until the host's sshd configuration says, for that user,
#   Match User <CI user>
#       AllowStreamLocalForwarding no
#
#   permitlisten.sh <CI directory>
set -euo pipefail
ci=${1:?usage: permitlisten.sh <CI directory, the one whose bin/ holds ci-entry>}
ports=(28080 28081 28600 28601 28602 28603 28604)
for k in 0 1 2 3 4 5; do
  for i in 0 1 2 3 4 5 6; do ports+=($((28100 + 10 * k + i))); done
done
opts="restrict,port-forwarding,permitopen=\"127.0.0.1:1\""
for p in "${ports[@]}"; do opts+=",permitlisten=\"127.0.0.1:$p\""; done
echo "$opts,command=\"$ci/bin/ci-entry\""
