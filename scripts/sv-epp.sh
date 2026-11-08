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

STATE_FILE="${SV_EPP_STATE:-/run/sv-sentinel/epp-state}"
# Overridable for the isolated drill (scripts/epp-drill.sh); production uses the real nodes.
NO_TURBO="${SV_NO_TURBO_PATH:-/sys/devices/system/cpu/intel_pstate/no_turbo}"
EPP_GLOB="${SV_EPP_GLOB:-/sys/devices/system/cpu/cpu*/cpufreq/energy_performance_preference}"
SV_BIN="${SV_BIN:-/usr/local/bin/sv}"
log() { logger -t sv-epp -- "$*" 2>/dev/null || echo "sv-epp: $*"; }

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
  for p in $EPP_GLOB; do
    setv "$p" "$2"
  done
}

# TASKS C2: the mode, the tier, the AC state and the lever they imply come from `sv policy`,
# the ONE reader of the policy files. The three-case mapping that used to live here moved to
# `sv_core::policy::epp_for`, so sv-epp can no longer disagree with the governor.
control=""
no_turbo_want=""
epp_want=""
while IFS='=' read -r key value; do
  case "$key" in
    control) control="$value" ;;
    no_turbo) no_turbo_want="$value" ;;
    epp) epp_want="$value" ;;
  esac
done < <("$SV_BIN" policy --kv 2>/dev/null)

# An unreadable policy snapshot means the governor's state cannot be established. The neutral
# hand-back is the safe direction (EPP affects efficiency, not thermals): apply it once and say
# so, exactly like `mode=system`.
if [ -z "$control" ] || [ -z "$epp_want" ]; then
  log "policy read failed; assuming system (neutral hand-back)"
  control=system
  no_turbo_want=1
  epp_want=balance_performance
fi

if [ "$control" = system ]; then
  [ "$(cat "$STATE_FILE" 2>/dev/null)" = system ] && exit 0 # already handed back
  set_epp 1 balance_performance
  state_write system || exit 1
  logger -t sv-epp -- "mode=system: EPP handback applied (neutral once)"
  exit 0
fi

# mode=sv: sv owns EPP -- enforce the snapshot's lever. Clearing the state lets a later switch
# back to `system` hand back again.
state_clear || exit 1
set_epp "$no_turbo_want" "$epp_want"
