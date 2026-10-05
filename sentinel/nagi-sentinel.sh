#!/usr/bin/env bash
# nagi thermal sentinel (DESIGN.md §11.3(a), §4.10 layer 6).
#
# An independent, minimal, always-on watchdog that does exactly two things when
# the machine is too hot for too long, or the governor has gone silent:
#   1. force the firmware curve back to `cool`,
#   2. stop the (Rust) governor so it cannot counteract that.
#
# It is deliberately NOT part of the governor or the executor, and contains no
# policy — its attack surface is ~zero. Run it from a systemd timer:
#
#   nagi-sentinel.service + nagi-sentinel.timer (see systemd/).
#
# In canary mode it additionally fails closed: if the governor keeps the machine
# hotter than the Python baseline by more than NAGI_SENTINEL_ROLLBACK_MARGIN_C
# for ROLLBACK_STREAK consecutive checks, it stops the governor and (if
# NAGI_SENTINEL_FALLBACK is set) starts the fallback Python unit.
set -uo pipefail

CEIL_C="${NAGI_SENTINEL_CEIL_C:-90}"          # hard ceiling
STREAK_REQUIRED="${NAGI_SENTINEL_STREAK:-3}"  # consecutive hot checks
MARGIN_C="${NAGI_SENTINEL_ROLLBACK_MARGIN_C:-}"  # optional canary margin
BASELINE_C="${NAGI_SENTINEL_BASELINE_C:-}"
STATE_DIR="${NAGI_SENTINEL_STATE:-/run/nagi-sentinel}"
GOVERNOR_UNIT="${NAGI_SENTINEL_GOVERNOR_UNIT:-nagi.service}"
FALLBACK_UNIT="${NAGI_SENTINEL_FALLBACK:-}"
NAGI_BIN="${NAGI_BIN:-/usr/local/bin/nagi}"
STALE_SECS="${NAGI_SENTINEL_STALE_SECS:-600}"  # governor silent this long -> trip

mkdir -p "$STATE_DIR"
STREAK_FILE="$STATE_DIR/streak"
STAMP_FILE="$STATE_DIR/last_trip"

log() { logger -t nagi-sentinel -- "$*" 2>/dev/null || echo "nagi-sentinel: $*"; }

hotest_temp() {
  local t="" f=""
  for f in /sys/class/hwmon/hwmon*/temp1_input /sys/class/thermal/thermal_zone*/temp; do
    [ -r "$f" ] || continue
    local v
    v=$(cat "$f" 2>/dev/null) || continue
    case "$v" in ''|*[!0-9]*) continue;; esac
    v=$((v / 1000))
    if [ -z "$t" ] || [ "$v" -gt "$t" ]; then t="$v"; fi
  done
  printf '%s' "${t:-}"
}

# Fail-safe actions -----------------------------------------------------------

activate_fallback() {
  if [ -n "$FALLBACK_UNIT" ]; then
    log "starting fallback unit $FALLBACK_UNIT"
    systemctl start "$FALLBACK_UNIT" 2>/dev/null || true
  fi
}

trip() {
  local reason="$1"
  log "TRIP: $reason -> forcing cool and stopping $GOVERNOR_UNIT"
  "$NAGI_BIN" fan-profile cool >/dev/null 2>&1 || true
  systemctl stop "$GOVERNOR_UNIT" 2>/dev/null || true
  activate_fallback
  date +%s > "$STAMP_FILE"
}

# Checks ----------------------------------------------------------------------

temp="$(hotest_temp)"
if [ -n "$temp" ] && [ "$temp" -ge "$CEIL_C" ]; then
  streak=$(( $(cat "$STREAK_FILE" 2>/dev/null || echo 0) + 1 ))
  echo "$streak" > "$STREAK_FILE"
  log "hot: ${temp}C >= ${CEIL_C}C (streak $streak/$STREAK_REQUIRED)"
  if [ "$streak" -ge "$STREAK_REQUIRED" ]; then
    trip "sustained ${temp}C >= ${CEIL_C}C"
    echo 0 > "$STREAK_FILE"
  fi
else
  echo 0 > "$STREAK_FILE"
fi

# Governor liveness. Log recency is NOT a liveness signal: a healthy governor
# at steady state (constant temperature) logs nothing for many minutes, so an
# "old last log line" must never trip the sentinel. Two signals are used
# instead:
#   * systemctl is-active — authoritative for "is the unit up at all";
#   * a heartbeat file (written by `nagi --heartbeat PATH` every tick) — refines
#     "up but wedged". See the HEARTBEAT_FILE block below.
if command -v systemctl >/dev/null 2>&1; then
  state=$(systemctl is-active "$GOVERNOR_UNIT" 2>/dev/null || true)
  case "$state" in
    active|activating|"")
      : # running (or unit absent — nothing to watchdog)
      ;;
    failed)
      trip "$GOVERNOR_UNIT is in failed state"
      ;;
    *)
      # inactive/deactivating: the governor is down while we are in the danger
      # window only if the machine is also warm; a stopped governor is itself
      # fail-safe (ExecutorStartPost pins cool). Only trip if it was expected up.
      log "note: $GOVERNOR_UNIT is $state (not tripping; fail-safe baseline holds)"
      ;;
  esac
fi

# Heartbeat file written by `nagi --heartbeat PATH` every tick. A stale *mtime*
# (not contents — the governor writes an empty file) means the process is up but
# wedged. Only meaningful while the unit is active; a stopped unit is covered by
# the unit-state check above.
HEARTBEAT_FILE="${NAGI_SENTINEL_HEARTBEAT:-$STATE_DIR/heartbeat}"
if [ -f "$HEARTBEAT_FILE" ]; then
  hb=$(stat -c %Y "$HEARTBEAT_FILE" 2>/dev/null || echo 0)
  case "$hb" in ''|*[!0-9]*) hb=0;; esac
  if [ "$hb" -gt 0 ]; then
    now=$(date +%s)
    if [ $((now - hb)) -gt "$STALE_SECS" ]; then
      trip "governor heartbeat stale for $((now - hb))s"
    fi
  fi
fi

# Optional canary rollback: hotter than the Python baseline by > MARGIN.
if [ -n "$MARGIN_C" ] && [ -n "$BASELINE_C" ] && [ -n "$temp" ]; then
  if [ $((temp - BASELINE_C)) -gt "$MARGIN_C" ]; then
    trip "temp ${temp}C exceeds baseline ${BASELINE_C}C + margin ${MARGIN_C}C"
  fi
fi

exit 0
