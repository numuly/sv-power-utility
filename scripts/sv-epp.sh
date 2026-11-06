#!/usr/bin/env bash
# sv-epp.sh — the tier's OS lever (EPP + turbo), gated by the control mode (SKIN-THERMAL
# section 12.1-6 + TASKS A/B). The governor runs unprivileged and cannot write these root
# sysfs nodes, so this tiny root oneshot (driven by sv-epp.timer) is the ONE place that does.
#
# Ownership follows /var/lib/sv/mode:
#   * `sv`     -- sv OWNS EPP: enforce the mapping every run (idempotent, so steady state
#                 writes nothing; if PPD changes it, sv re-asserts). The mapping is
#                 POWER-AWARE (SV-TASKS §7.2): on battery the machine takes the power-saver
#                 personality (no_turbo=1 + epp=power) whatever tier is on file, so a
#                 perf/balanced tier never runs flat out against the 10 W battery cap; the
#                 tier FILE is left untouched, so plugging back in restores the user's tier.
#   * `system` -- hand EPP back to PPD: set the neutral ONCE on the transition and then never
#                 touch it again, so a later PPD profile change is not fought.
set -u

MODE_FILE="${SV_MODE_FILE:-/var/lib/sv/mode}"
INTENT_FILE="${SV_INTENT_FILE:-/var/lib/sv/tier}"
STATE_FILE="${SV_EPP_STATE:-/run/sv-sentinel/epp-state}"
AC_FILE="${SV_AC_FILE:-/sys/class/power_supply/AC/online}"
NO_TURBO=/sys/devices/system/cpu/intel_pstate/no_turbo

setv() {
  local f="$1" want="$2"
  [ -e "$f" ] || return 0
  [ "$(cat "$f" 2>/dev/null)" = "$want" ] && return 0
  printf '%s' "$want" > "$f" 2>/dev/null || \
    logger -t sv-epp -- "WARN: cannot write $f=$want"
}

# The state file is the applier's memory of what it last set. A silent failure here would let a
# later `system` transition skip the hand-back (or re-enforce needlessly), so it must be VISIBLE:
# log an ERROR and exit non-zero rather than swallow it with `2>/dev/null || true` (v2.0.3).
# Write via a same-directory temp + mv (TASKS S2): /run/sv-sentinel is group-writable, so an
# in-place redirect would follow a planted symlink. `mv` renames over the link instead.
state_write() {
  local tmp
  tmp="$(mktemp "${STATE_FILE}.XXXXXX" 2>/dev/null)" || {
    logger -t sv-epp -- "ERROR: cannot create state file next to $STATE_FILE"
    return 1
  }
  printf '%s' "$1" > "$tmp" && mv -f "$tmp" "$STATE_FILE" || {
    rm -f "$tmp"
    logger -t sv-epp -- "ERROR: cannot write state file $STATE_FILE"
    return 1
  }
}
state_clear() {
  rm -f "$STATE_FILE" || {
    logger -t sv-epp -- "ERROR: cannot remove state file $STATE_FILE"
    return 1
  }
}

set_epp() {
  setv "$NO_TURBO" "$1"
  local p
  for p in /sys/devices/system/cpu/cpu*/cpufreq/energy_performance_preference; do
    setv "$p" "$2"
  done
}

mode="$(tr -d '[:space:]' < "$MODE_FILE" 2>/dev/null || echo)"
# An absent/unreadable mode file means the governor is DORMANT (its default is `system`,
# config.rs), so the OS lever must default to `system` too -- otherwise sv-epp seizes EPP/turbo
# while nothing is governing (SV-TASKS §7.3 audit).
[ -n "$mode" ] || mode=system

if [ "$mode" = system ]; then
  [ "$(cat "$STATE_FILE" 2>/dev/null)" = system ] && exit 0 # already handed back
  set_epp 1 balance_performance
  state_write system || exit 1
  logger -t sv-epp -- "mode=system: EPP handed back to PPD (neutral once)"
  exit 0
fi

# mode=sv: sv owns EPP -- enforce the mapping. Clearing the state lets a later switch
# back to `system` hand back again.
state_clear || exit 1

# Power-state awareness (SV-TASKS §7.2). On battery the machine takes the power-saver
# personality whatever the tier file says; an unreadable AC node is treated as AC (the safe
# default, matching the governor's on_battery()). The tier file itself is never rewritten.
ac=1
if [ -r "$AC_FILE" ]; then
  ac="$(tr -d '[:space:]' < "$AC_FILE" 2>/dev/null || echo 1)"
  [ -n "$ac" ] || ac=1
fi

if [ "$ac" = 0 ]; then
  set_epp 1 power
  exit 0
fi

case "$(tr -d '[:space:]' < "$INTENT_FILE" 2>/dev/null || echo)" in
  power-saver|best-power-efficiency) set_epp 1 power ;;
  performance|best-performance)       set_epp 0 performance ;;
  *)                                  set_epp 1 balance_performance ;;
esac
