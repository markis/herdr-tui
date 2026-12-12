#!/usr/bin/env bash
# Run the test suite with panes on herdr-core, then stop the cores the tests started.
# Usage: scripts/test-core-backend.sh [nextest filter args...]
set -euo pipefail

# Test servers without an isolated runtime dir, and in-process unit tests, share this core session.
scratch_session=herdr-test

hc_bin="$(command -v hc)" || {
  echo "hc is not on PATH" >&2
  exit 1
}

# Each isolated test server starts its own core under <XDG_RUNTIME_DIR>/hc-state.
# Only cores holding files there are ours to stop.
test_core_pids() {
  local pid socket
  for pid in $(pgrep -f 'hc-launchd|herdr-core hold|(hc|herdr-core) serve' || true); do
    # A holder may have no state file open, so its socket location decides too.
    socket="$(ps -o command= -p "$pid" 2>/dev/null | sed -n 's/.*--socket \([^ ]*\).*/\1/p')"
    if [ -n "$socket" ] && [ -d "$(dirname "$(dirname "$socket")")/hc-state" ]; then
      echo "$pid"
    elif [[ "$socket" == */herdr-core/t.holder.* ]]; then
      # Session "t" exists only for isolated test servers; its directory may already be gone.
      echo "$pid"
    elif lsof -p "$pid" 2>/dev/null | grep -q '/hc-state/'; then
      echo "$pid"
    fi
  done
}

stop_test_cores() {
  local pids
  pids="$(test_core_pids)"
  [ -n "$pids" ] && echo "$pids" | xargs kill 2>/dev/null || true
  sleep 1
  # A surviving holder restarts its core, so anything left is ended outright.
  pids="$(test_core_pids)"
  [ -n "$pids" ] && echo "$pids" | xargs kill -9 2>/dev/null || true
  # The scratch session lives in the real state directory, so it is stopped by name.
  HC_SESSION="$scratch_session" "$hc_bin" server stop >/dev/null 2>&1 || true
}
trap stop_test_cores EXIT

# Test servers must not add saved machines to a core; tests that check the sync turn it on.
status=0
env -u HERDR_SOCKET_PATH -u HERDR_CLIENT_SOCKET_PATH -u HERDR_ENV \
  -u HERDR_PANE_ID -u HERDR_TAB_ID -u HERDR_WORKSPACE_ID \
  HERDR_CORE_BACKEND=1 \
  HERDR_CORE_STATE_FROM_RUNTIME_DIR=1 \
  HERDR_CORE_BIN="$hc_bin" \
  HERDR_CORE_SESSION="$scratch_session" \
  HERDR_MACHINE_SYNC=0 \
  cargo nextest run --locked --no-fail-fast \
  --status-level fail --final-status-level fail \
  --failure-output final --success-output never "$@" || status=$?
exit "$status"
