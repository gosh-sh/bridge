# Sourced by the three shellnet withdrawal launchers from the prover workspace.
check_shellnet_owner_key() {
  PYTHONPATH=python python3 -c '
import os
from helper.bridge_e2e import bridge_key_path
bridge_key_path(True, os.getenv("USDC_BRIDGE_KEY_PATH"))
'
}

burn_or_stop_withdraw() {
  local pid=$1 log=$2 status burn
  # The launchers enable pipefail. Handle failure before errexit exits the shell.
  if MODE=shellnet python3 python/test_deploy_and_withdraw_only.py 2>&1 | tee "$log"; then
    return 0
  else
    status=$? burn=${PIPESTATUS[0]}
    if [ "$burn" -eq 78 ]; then
      echo "Burn preparation failed. Stopping withdraw-e2e (PID=$pid)." >&2
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    else
      echo "Burn outcome unknown. Leaving withdraw-e2e running (PID=$pid). Check the event before retrying." >&2
    fi
    return "$status"
  fi
}
