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
#                 the tier file is left untouched BY THIS SCRIPT. The governor instead writes
#                 defaults ON A REAL AC EDGE (r187): AC->battery sets tier=power-saver and
#                 turbo=off; battery->AC sets tier=balanced and turbo=on. After the edge the
#                 user may still change either file manually.
#   * `system` -- hand EPP back to PPD: set the neutral ONCE on the transition and then never
#                 touch it again, so a later PPD profile change is not fought. Turbo is still
#                 sv's: `no_turbo` follows the lever (off/on/auto) on every run, independent
#                 of the EPP hand-back.
set -u

STATE_FILE="${SV_EPP_STATE:-/run/sv-sentinel/epp-state}"
# What was ACTUALLY applied (read back after the write), for `sv policy`/`sv doctor` (S7).
APPLIED_FILE="${SV_EPP_APPLIED:-/run/sv-sentinel/epp-applied}"
# Overridable for the isolated drill (scripts/epp-drill.sh); production uses the real nodes.
NO_TURBO="${SV_NO_TURBO_PATH:-/sys/devices/system/cpu/intel_pstate/no_turbo}"
EPP_GLOB="${SV_EPP_GLOB:-/sys/devices/system/cpu/cpu*/cpufreq/energy_performance_preference}"
# TASKS r176 S1: one shell read point for the packaging path overrides.
# shellcheck source=sv-paths.sh
. "$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/sv-paths.sh"
SV_BIN="$(sv_bin)"
# TASKS r147 S1: the executor's platform record (same boot) and the read-only probe used when
# it is missing/stale. Both are overridable for the zero-write drill.
SV_HW_BIN="$(sv_hw_bin)"
PLATFORM_RECORD="${SV_PLATFORM_RECORD:-/run/sv-platform/platform}"
# TASKS r66 T75: the SAME governor config the CLI/tray use. Passing no `--config` made this
# read the default `/etc/sv.conf` even when the stack was configured elsewhere, so the lever
# could be written from a different mode/tier pair than the one governing.
GOVERNOR_CONF="${SV_EPP_GOVERNOR_CONF:-/etc/sv.conf}"
# TASKS r143 S1: the governor publishes the lever every tick it changes (and
# `/run/sv-sentinel/lever-dirty` when the machine disagrees). Reading it replaces a
# `sv policy --kv` spawn on every 5 s run; the old reader stays as the upgrade fallback.
LEVER="${SV_LEVER:-/run/sv-sentinel/lever}"
log() { logger -t sv-epp -- "$*" 2>/dev/null || echo "sv-epp: $*"; }
# TASKS r41.1 S14: a write/confirm failure is a real problem and must reach the soak's
# `journal_errors` (`journalctl -p warning`); a TEXT prefix does not set the priority
# (r41 S1 made the same point for the governor). Routine `applied`/`handback` lines stay
# at notice.
log_warn() { logger -p warning -t sv-epp -- "$*" 2>/dev/null || echo "sv-epp: $*"; }

# A write failure must be VISIBLE (S7): return non-zero so the caller can mark the applied
# state as `error` and exit non-zero (systemd then shows the unit failed, doctor sees it).
setv() {
  local f="$1" want="$2"
  [ -e "$f" ] || return 0
  [ "$(cat "$f" 2>/dev/null)" = "$want" ] && return 0
  { printf '%s' "$want" > "$f"; } 2>/dev/null && return 0
  log_warn "ERROR: cannot write $f=$want"
  return 1
}

# TASKS r160 S3: the glob's `*` is the numeric CPU index. `cpuidle`/`cpufreq` also start
# with `cpu`; they are not CPUs and must never be read or written as one.
is_cpu_epp() {
  local name="${1%/cpufreq/*}"
  name="${name##*/}"
  [[ "$name" =~ ^cpu[0-9]+$ ]]
}

# The EPP consensus across CPUs (`mixed` when they disagree, `missing` when absent).
consensus_epp() {
  local p v first="" mixed=0 n=0
  for p in $EPP_GLOB; do
    [ -e "$p" ] || continue
    is_cpu_epp "$p" || continue
    v="$(cat "$p" 2>/dev/null || printf 'unknown')"
    n=$((n + 1))
    if [ -z "$first" ]; then
      first="$v"
    elif [ "$v" != "$first" ]; then
      mixed=1
    fi
  done
  if [ "$n" -eq 0 ]; then printf 'missing'; elif [ "$mixed" -eq 1 ]; then printf 'mixed'; else printf '%s' "$first"; fi
}

# Record what the nodes actually say after the write (S7).
#
# This is a DIAGNOSTIC file, not a secret: `0644 root:root` is the contract (TASKS r114 T173).
# The old code tried `chown root:sv-ctl` and silently fell back to 0644 because
# `sv-epp.service` has only CAP_DAC_OVERRIDE (no CAP_CHOWN) -- so the documented 0640 owner
# never existed. One explicit mode is better than a fallback nobody can observe.
write_applied() { # <status> <control> <got_turbo> <got_epp> [reason]
  local status="$1" control="$2" got_turbo="$3" got_epp="$4" reason="${5:-}"
  local tmp body
  body="$(
    printf 'applied=%s\n' "$status"
    printf 'control=%s\n' "$control"
    printf 'no_turbo=%s\n' "$got_turbo"
    printf 'epp=%s\n' "$got_epp"
    if [ -n "$reason" ]; then printf 'reason=%s\n' "$reason"; fi
  )"
  # TASKS r143 S1: an unchanged record needs no mktemp/rename (this runs on every applier
  # start; the content is what `sv policy`/`doctor` read).
  if [ "$(cat "$APPLIED_FILE" 2>/dev/null)" = "$body" ]; then
    [ "$status" = ok ] || [ "$status" = delegated ]
    return
  fi
  tmp="$(mktemp "${APPLIED_FILE}.XXXXXX" 2>/dev/null)" || {
    log_warn "ERROR: cannot create $APPLIED_FILE"
    return 1
  }
  printf '%s' "$body" > "$tmp" || {
    rm -f "$tmp"
    log_warn "ERROR: cannot write $APPLIED_FILE"
    return 1
  }
  chmod 0644 "$tmp" 2>/dev/null || true
  mv -f "$tmp" "$APPLIED_FILE" || {
    rm -f "$tmp"
    log_warn "ERROR: cannot install $APPLIED_FILE"
    return 1
  }
  [ "$status" = ok ] || [ "$status" = delegated ]
}

# `sv` mode enforces the lever, so the actual value must match. `system` mode hands EPP back
# to PPD: the hand-back itself succeeding is the contract, and a later PPD change is EXPECTED,
# not a failed write (round 27 S2). The actual values are still recorded for display -- but
# only when the EPP nodes exist and agree: `missing`/`mixed` cannot be confirmed and are
# recorded as `error` (round 28 S6).
record_applied() { # <control> <want_turbo> <want_epp>
  local control="$1" want_turbo="$2" want_epp="$3"
  local got_turbo got_epp
  got_turbo="$(cat "$NO_TURBO" 2>/dev/null || printf 'missing')"
  got_epp="$(consensus_epp)"
  if [ "$control" = system ]; then
    # Round 28 S6: handing EPP back is `delegated` only when the nodes are actually present
    # and agree. `missing`/`mixed`/`unknown` means the hand-back cannot be confirmed, and a
    # cheerful `delegated` would hide a broken lever from `sv doctor` and `sv policy`.
    # Round 29 S4: `no_turbo` must be readable too -- a "successful" hand-back with no
    # turbo node is just as unconfirmed.
    case "$got_turbo" in
      0|1) ;;
      *)
        log_warn "ERROR: EPP hand-back cannot be confirmed: no_turbo is $got_turbo"
        write_applied error "$control" "$got_turbo" "$got_epp" \
          "EPP hand-back cannot be confirmed: no_turbo is $got_turbo"
        return 1
        ;;
    esac
    case "$got_epp" in
      missing|mixed|unknown)
        log_warn "ERROR: EPP hand-back cannot be confirmed: nodes are $got_epp"
        write_applied error "$control" "$got_turbo" "$got_epp" \
          "EPP hand-back cannot be confirmed: nodes are $got_epp"
        return 1
        ;;
    esac
    write_applied delegated "$control" "$got_turbo" "$got_epp"
    return
  fi
  if [ "$got_turbo" != "$want_turbo" ] || [ "$got_epp" != "$want_epp" ]; then
    write_applied error "$control" "$got_turbo" "$got_epp" \
      "want no_turbo=$want_turbo epp=$want_epp, got no_turbo=$got_turbo epp=$got_epp"
    return 1
  fi
  write_applied ok "$control" "$got_turbo" "$got_epp"
}

# A hand-back whose WRITE failed is a real error even in `system` mode.
record_error() { # <control> <reason>
  local control="$1" reason="$2"
  write_applied error "$control" \
    "$(cat "$NO_TURBO" 2>/dev/null || printf 'missing')" "$(consensus_epp)" "$reason"
  return 1
}

# The state file is the applier's memory of what it last set. A silent failure here would let a
# later `system` transition skip the hand-back (or re-enforce needlessly), so it must be VISIBLE:
# log an ERROR and exit non-zero rather than swallow it with `2>/dev/null || true` (v2.0.3).
# Write via a same-directory temp + mv (TASKS S2): /run/sv-sentinel is group-writable, so an
# in-place redirect would follow a planted symlink. `mv` renames over the link instead.
state_write() {
  local tmp
  tmp="$(mktemp "${STATE_FILE}.XXXXXX" 2>/dev/null)" || {
    log_warn "ERROR: cannot create state file next to $STATE_FILE"
    return 1
  }
  printf '%s' "$1" > "$tmp" && mv -f "$tmp" "$STATE_FILE" || {
    rm -f "$tmp"
    log_warn "ERROR: cannot write state file $STATE_FILE"
    return 1
  }
}
state_clear() {
  rm -f "$STATE_FILE" || {
    log_warn "ERROR: cannot remove state file $STATE_FILE"
    return 1
  }
}

set_epp() {
  local rc=0 p
  setv "$NO_TURBO" "$1" || rc=1
  for p in $EPP_GLOB; do
    is_cpu_epp "$p" || continue
    setv "$p" "$2" || rc=1
  done
  return $rc
}

# >>> platform gate (r147 S1) -- scripts/platform-drill.sh removes this block for its
# counter-test; keep the markers.
# TASKS r147 S1: the SAME platform decision the executor and the governor use. A record from
# THIS boot is authoritative; a missing/old-boot record falls back to `sv-hw --check-platform`
# (read-only: no ACPI, no socket, no accessor lock). Prints `<allowed> <id>`.
platform_decision() {
  local id="" supported="" forced="" bid="" cur
  if [ -r "$PLATFORM_RECORD" ]; then
    while IFS='=' read -r key value; do
      case "$key" in
        id) id="$value" ;;
        supported) supported="$value" ;;
        forced) forced="$value" ;;
        boot_id) bid="$value" ;;
      esac
    done < "$PLATFORM_RECORD"
    cur="$(cat /proc/sys/kernel/random/boot_id 2>/dev/null)"
    if [ -n "$bid" ] && [ "$bid" = "$cur" ]; then
      if [ "$forced" = yes ] || [ "$supported" = yes ]; then
        printf 'yes %s\n' "${id:-unknown}"
      else
        printf 'no %s\n' "${id:-unknown}"
      fi
      return 0
    fi
  fi
  if [ -x "$SV_HW_BIN" ]; then
    local out sid ssup
    out="$("$SV_HW_BIN" --check-platform 2>/dev/null)" || {
      printf 'no unknown\n'
      return 0
    }
    while IFS='=' read -r key value; do
      case "$key" in
        id) sid="$value" ;;
        supported) ssup="$value" ;;
      esac
    done <<< "$out"
    if [ "$ssup" = yes ]; then
      printf 'yes %s\n' "${sid:-unknown}"
    else
      printf 'no %s\n' "${sid:-unknown}"
    fi
    return 0
  fi
  printf 'no unknown\n'
}

read -r platform_ok platform_id < <(platform_decision)
if [ "$platform_ok" != yes ]; then
  # ZERO writes (TASKS r147 S1): no sysfs, no applied record, no policy spawn. Exit 0 so the
  # timer does not mark the unit failed for a machine this build never claimed to drive.
  log "skipped: unsupported platform (${platform_id:-unknown})"
  exit 0
fi

# <<< platform gate (r147 S1)
# TASKS C2: the mode, the tier, the AC state and the lever they imply come from `sv policy`,
# the ONE reader of the policy files. The three-case mapping that used to live here moved to
# `sv_core::policy::epp_for`, so sv-epp can no longer disagree with the governor.
control=""
no_turbo_want=""
no_turbo_guarded=""
epp_want=""
# TASKS r143 S1: the governor's lever file wins; a missing file, an OLD BOOT's record or a
# short record falls back to `sv policy --kv` (upgrade compatibility).
read_lever() {
  [ -r "$LEVER" ] || return 1
  local lcontrol="" lno="" lepp="" lboot="" lbid="" cur
  while IFS='=' read -r key value; do
    case "$key" in
      control) lcontrol="$value" ;;
      no_turbo) lno="$value" ;;
      epp) lepp="$value" ;;
      boot_id) lbid="$value" ;;
    esac
  done < "$LEVER"
  cur="$(cat /proc/sys/kernel/random/boot_id 2>/dev/null)"
  [ -n "$lcontrol" ] && [ -n "$lno" ] && [ -n "$lepp" ] && [ -n "$lbid" ] || return 1
  [ "$lbid" = "$cur" ] || return 1
  control="$lcontrol"
  no_turbo_want="$lno"
  epp_want="$lepp"
  return 0
}
if ! read_lever; then
  while IFS='=' read -r key value; do
    case "$key" in
      control) control="$value" ;;
      no_turbo) no_turbo_want="$value" ;;
      no_turbo_guarded) no_turbo_guarded="$value" ;;
      epp) epp_want="$value" ;;
    esac
  done < <("$SV_BIN" --config "$GOVERNOR_CONF" policy --kv 2>/dev/null)
fi

# An unreadable policy snapshot means the governor's state cannot be established. The neutral
# hand-back is the safe direction (EPP affects efficiency, not thermals): apply it once and say
# so, exactly like `mode=system`.
# TASKS r109 T151: the guard's copy wins when present; an older `sv` without it keeps the raw
# lever (upgrade compatibility).
if [ -n "$no_turbo_guarded" ]; then
  no_turbo_want="$no_turbo_guarded"
fi

if [ -z "$control" ] || [ -z "$epp_want" ]; then
  log "policy read failed; assuming system (neutral hand-back)"
  control=system
  no_turbo_want=1
  epp_want=balance_performance
fi

if [ "$control" = system ]; then
  # TASKS r105 T147 (owner's B): handing EPP back does not pin turbo off on AC. The lever
  # from `sv policy` is (AC 0 / battery 1, balance_performance); EPP is written ONCE on the
  # transition, then only `no_turbo` follows the power source so a later PPD profile is not
  # fought.
  if [ -z "$no_turbo_want" ]; then no_turbo_want=1; fi
  if [ "$(cat "$STATE_FILE" 2>/dev/null)" = system ]; then
    if ! setv "$NO_TURBO" "$no_turbo_want"; then
      record_error system "no_turbo write did not take"
      exit 1
    fi
    # Already handed back: do NOT rewrite EPP; record what the nodes actually say (S7).
    record_applied system "$no_turbo_want" balance_performance || exit 1
    exit 0
  fi
  if ! set_epp "$no_turbo_want" balance_performance; then
    record_error system "hand-back write did not take"
    exit 1
  fi
  state_write system || exit 1
  record_applied system "$no_turbo_want" balance_performance || exit 1
  logger -t sv-epp -- "mode=system: EPP handback applied (neutral once)"
  exit 0
fi

# mode=sv: sv owns EPP -- enforce the snapshot's lever. Clearing the state lets a later switch
# back to `system` hand back again.
state_clear || exit 1
if ! set_epp "$no_turbo_want" "$epp_want"; then
  record_error sv "lever write did not take"
  exit 1
fi
record_applied sv "$no_turbo_want" "$epp_want"
