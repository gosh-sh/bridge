#!/usr/bin/env bash
# deposit-relayer daemon: finalizes the run's deposits. `deposit send` (cli-deposit.sh) only
# makes them; `deposit proof` (cli-deposit-proof.sh) proves them again once this has finalized.
# Runs from the deposit-relayer image, so its binary is the image's. Input, line 1: a tvm keys
# JSON that signs finalizeDeposit sent as an external message (the bridge owner's, the sender
# being the bridge account, as on the stand). With WALLET set (dapp::account), line 2 is the keys
# JSON of that wallet, an UpdateCustodianMultisigWallet_v2 of one custodian: the daemon finalizes
# from it a deposit whose receipt check an external message cannot pay for. Keys never travel as
# a job argument. Runs until the runner stops the run.
. /src/tests/e2e/local-net/prover-host/jobs/common.sh
load evm.env
(umask 077 && sed -n 1p /run/input >"$WORK/deposit-relayer.keys.json")
wallet=()
if [ -n "${WALLET:-}" ]; then
  (umask 077 && sed -n 2p /run/input >"$WORK/deposit-wallet.keys.json")
  [ -s "$WORK/deposit-wallet.keys.json" ] || {
    echo "WALLET is set but the input has no second line with the wallet's keys" >&2
    exit 1
  }
  wallet=(--an-wallet "$WALLET" --an-wallet-keys "$WORK/deposit-wallet.keys.json")
fi
mkdir -p "$OUT/deposit-relayer-state" /logs/deposit-relayer
log "deposit-relayer daemon on bridge $BRIDGE_ADDRESS from block $BRIDGE_DEPLOY_BLOCK${WALLET:+, wallet $WALLET}"
exec deposit-relayer daemon --rpc-url "$ARB_DEPOSIT_RPC" --expect-chain-id 421614 \
  --bridge-address "$BRIDGE_ADDRESS" --from-block "$BRIDGE_DEPLOY_BLOCK" --confirmations "${CONFIRMATIONS:-1}" \
  --state-dir "$OUT/deposit-relayer-state" --log-dir /logs/deposit-relayer \
  --an-graphql-url "$GQL" --an-keys-path "$WORK/deposit-relayer.keys.json" \
  --an-token-bridge "$AN_BRIDGE" --an-sender "$AN_BRIDGE" --allow-insecure-graphql \
  ${wallet[@]+"${wallet[@]}"}
