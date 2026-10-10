#!/usr/bin/env bash
# sv-epp.sh — the tier's OS lever (EPP + turbo), gated by the control mode (SKIN-THERMAL
# section 12.1-6 + TASKS A/B). The governor runs unprivileged and cannot write these root
# sysfs nodes, so this tiny root oneshot (driven by sv-epp.timer) is the ONE place that does.
#
# Ownership follows /run/sv-sentinel/mode:
#   * `sv`     -- sv OWNS EPP: enforce the tier mapping every run (idempotent, so steady state
#                 writes nothing; if PPD changes it, sv re-asserts).
#   * `system` -- hand EPP back to PPD: set the neutral ONCE on the transition and then never
#                 touch it again, so a later PPD profile change is not fought.
set -u

MODE_FILE="${SV_MODE_FILE:-/run/sv-sentinel/mode}"
INTENT_FILE="${SV_INTENT_FILE:-/run/sv-sentinel/intent}"
STATE_FILE="${SV_EPP_STATE:-/run/sv-sentinel/epp-state}"
NO_TURBO=/sys/devices/system/cpu/intel_pstate/no_turbo

setv() {
  local f="$1" want="$2"
  [ -e "$f" ] || return 0
  [ "$(cat "$f" 2>/dev/null)" = "$want" ] && return 0
  printf '%s' "$want" > "$f" 2>/dev/null || \
    logger -t sv-epp -- "WARN: cannot write $f=$want"
}

set_epp() {
  setv "$NO_TURBO" "$1"
  local p
  for p in /sys/devices/system/cpu/cpu*/cpufreq/energy_performance_preference; do
    setv "$p" "$2"
  done
}

mode="$(tr -d '[:space:]' < "$MODE_FILE" 2>/dev/null || echo)"
[ -n "$mode" ] || mode=sv

if [ "$mode" = system ]; then
  [ "$(cat "$STATE_FILE" 2>/dev/null)" = system ] && exit 0 # already handed back
  set_epp 1 balance_performance
  printf 'system' > "$STATE_FILE" 2>/dev/null || true
  logger -t sv-epp -- "mode=system: EPP handed back to PPD (neutral once)"
  exit 0
fi

# mode=sv: sv owns EPP -- enforce the tier mapping. Clearing the state lets a later switch
# back to `system` hand back again.
rm -f "$STATE_FILE" 2>/dev/null || true
case "$(tr -d '[:space:]' < "$INTENT_FILE" 2>/dev/null || echo)" in
  power-saver|best-power-efficiency) set_epp 1 power ;;
  performance|best-performance)       set_epp 0 performance ;;
  *)                                  set_epp 1 balance_performance ;;
esac
