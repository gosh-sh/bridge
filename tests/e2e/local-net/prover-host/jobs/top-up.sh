#!/usr/bin/env bash
# Funds this local network's deployer (conftest.py `Deployer`: derived from the shared Arbitrum
# Sepolia key, one per network) from the shared key: gas up to ETH_TARGET once it has less than
# ETH_MIN, and USDC up to USDC_MIN. Runs on other local networks fund theirs from the same key at
# the same time: the sends of every run of this version happen under one lock in /cache, which the
# jobs of every run mount, so they never race the key's nonce (a branch from before the networks
# were numbered still deploys with the shared key itself, without the lock).
# Input: the shared key. Arguments: TO, ETH_MIN and ETH_TARGET (wei), USDC_MIN (base units).
# Writes top-up.env.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
key=$(sed -n 1p /run/input | tr -d '[:space:]')
shared=$(cast wallet address --private-key "$key")
below() { python3 -c 'import sys; sys.exit(0 if int(sys.argv[1]) < int(sys.argv[2]) else 1)' "$1" "$2"; }
minus() { python3 -c 'import sys; print(int(sys.argv[1]) - int(sys.argv[2]))' "$1" "$2"; }
eth_of() { timeout 60 cast balance "$1" --rpc-url "$ARB_RPC"; }
usdc_of() { timeout 60 cast call "$ARB_USDC" "balanceOf(address)(uint256)" "$1" --rpc-url "$ARB_RPC" | awk '{print $1}'; }

eth=$(eth_of "$TO")
usdc=$(usdc_of "$TO")
if below "$eth" "$ETH_MIN" || below "$usdc" "$USDC_MIN"; then
  # Only a run that sends takes the lock, and each of its two sends ends within five minutes:
  # a cancelled pipeline does not stop this job, but the job lets the lock go within ten.
  exec 9>/cache/arbitrum-sepolia-shared-key.lock
  log "waiting for the shared key's lock"
  flock -w 1800 9 || { log "the shared key was busy for 30 minutes"; exit 75; }
  log "lock taken; shared key $shared, deployer $TO"
  # A send cut short (its timeout, or its run removed while it waited) may have left a
  # transaction of the shared key pending: wait for it, so the next one takes a new nonce.
  for _ in $(seq 1 24); do
    pending=$(timeout 60 cast nonce "$shared" --block pending --rpc-url "$ARB_RPC" || echo x)
    latest=$(timeout 60 cast nonce "$shared" --block latest --rpc-url "$ARB_RPC" || echo y)
    [ "$pending" = "$latest" ] && break
    log "the shared key has a pending transaction (nonce $latest, pending $pending): waiting"
    sleep 5
  done
  if below "$eth" "$ETH_MIN"; then
    top=$(minus "$ETH_TARGET" "$eth")
    log "deployer has $eth wei, less than $ETH_MIN: sending $top"
    timeout 300 cast send --rpc-url "$ARB_RPC" --private-key "$key" --json "$TO" --value "$top" >/dev/null
  fi
  if below "$usdc" "$USDC_MIN"; then
    top=$(minus "$USDC_MIN" "$usdc")
    log "deployer has $usdc USDC base units, less than $USDC_MIN: sending $top"
    timeout 300 cast send --rpc-url "$ARB_RPC" --private-key "$key" --json "$ARB_USDC" "transfer(address,uint256)" "$TO" "$top" >/dev/null
  fi
  exec 9>&-
  # The public RPC answers from more than one node: read until the one answering shows the sends.
  for _ in $(seq 1 60); do
    eth=$(eth_of "$TO") && usdc=$(usdc_of "$TO") || { sleep 2; continue; }
    below "$eth" "$ETH_MIN" || below "$usdc" "$USDC_MIN" || break
    sleep 2
  done
else
  log "deployer $TO has $eth wei and $usdc USDC base units: nothing to send"
fi

emit top-up.env "DEPLOYER=$TO" "DEPLOYER_ETH_WEI=$eth" "DEPLOYER_USDC=$usdc" \
  "SHARED_ETH_WEI=$(eth_of "$shared")" "SHARED_USDC=$(usdc_of "$shared")"
cat "$OUT/top-up.env"
