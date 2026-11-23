#!/usr/bin/env bash
# sv thermal sentinel (DESIGN.md §11.3(a), §4.10 layer 6).
#
# An independent, minimal, always-on watchdog. It:
#   * forces the firmware curve back to `cool` and stops the governor when the
#     machine is too hot for too long, or the governor has gone silent;
#   * starts the executor again when the governor is alive but the executor is
#     not (a dead writer is a SILENT failure: the governor just retries and
#     nothing can write the EC).
#
# It is deliberately NOT part of the governor or the executor, and contains no
# policy — its attack surface is ~zero. Run it from a systemd timer:
#
#   sv-sentinel.service + sv-sentinel.timer (see systemd/).
#
# IMPORTANT: the heartbeat check below only makes sense while the unit running
# is the deployed Rust governor (which writes the heartbeat). The historical
# Python governor did not. `scripts/rollback.sh --python` / `--uninstall`
# therefore disables this timer before restoring Python; the DEFAULT `--v2`
# rollback stops it during the restore and re-enables it once sv is back (v2
# units all use this heartbeat). If you restore the Python governor by hand, disable
# sv-sentinel.timer too, or it will kill the restored Python governor after
# STALE_SECS.
#
# The optional canary margin (SV_SENTINEL_ROLLBACK_MARGIN_C / BASELINE_C) is
# retained as a DIAGNOSTIC trip: the baseline is a historical numeric reference,
# not a Python fallback. SV_SENTINEL_FALLBACK now names the deployed executor
# (`sv-hw.service`, see systemd/sv-sentinel.service.d/40-fallback.conf), not a
# Python unit.
#
# Direct EC fallback (the last resort, when `sv fan-profile cool` fails AND the executor is
# confirmed stopped): release `_FSL 0` first, then pin the `cool` curve (`0x79 0x00`). The
# release alone would hand the fan back to whatever curve the executor died on (`quiet` is
# hotter). Both writes happen only after the executor is confirmed inactive.
#
# Time budget (round 29 S1): `sv-sentinel.service` sets TimeoutStartSec=180 because the WHOLE
# trip, not one stop, must fit: fallback start 10 + socket wait 5 + governor stop 30 + cool 5
# + restart 10 + socket wait 5 + cool 5 + executor stop 30 ≈ 100 s. The executor's own
# TimeoutStopSec=10 (sv-hw.service) is what makes the 30 s stop budget realistic: systemd
# SIGKILLs a hung executor at 10 s, so the sentinel sees it inactive well inside its budget.
# A failed direct write is remembered in the state dir and retried on later ticks while the
# executor stays inactive -- a give-up is never silent.
set -uo pipefail

CEIL_C="${SV_SENTINEL_CEIL_C:-90}"          # hard ceiling
STREAK_REQUIRED="${SV_SENTINEL_STREAK:-3}"  # consecutive hot checks
MARGIN_C="${SV_SENTINEL_ROLLBACK_MARGIN_C:-}"  # optional canary margin
BASELINE_C="${SV_SENTINEL_BASELINE_C:-}"
STATE_DIR="${SV_SENTINEL_STATE:-/run/sv-sentinel}"
GOVERNOR_UNIT="${SV_SENTINEL_GOVERNOR_UNIT:-sv.service}"
FALLBACK_UNIT="${SV_SENTINEL_FALLBACK:-}"
# The executor is the only EC writer. A healthy governor with a dead executor just
# logs "daemon unreachable" and retries forever; this check restarts the writer.
EXECUTOR_UNIT="${SV_SENTINEL_EXECUTOR_UNIT:-sv-hw.service}"
EXECUTOR_COOLDOWN_SECS="${SV_SENTINEL_EXECUTOR_COOLDOWN_SECS:-60}"
# TASKS S7 (F8): a unit can be `active/running` and still not answer -- the executor is wedged
# (holding the EC mailbox, not serving the socket). `is-active` cannot see that, the governor
# just logs "daemon unreachable", and the fan sits at the last duty until something else
# notices. Probe it read-only and restart it ONCE after this many consecutive failures.
PROBE_FAILS_REQUIRED="${SV_SENTINEL_PROBE_FAILS:-3}"
PROBE_TIMEOUT_SECS="${SV_SENTINEL_PROBE_TIMEOUT_SECS:-3}"
# The executor's control socket. The sentinel needs it to force cool, and after a
# fallback start it must WAIT for it: `systemctl start` returns before the executor
# has bound its socket, so a cool write issued immediately would silently miss.
EXECUTOR_SOCKET="${SV_SENTINEL_SOCKET:-/run/sv/control.sock}"
SOCKET_WAIT_SECS="${SV_SENTINEL_SOCKET_WAIT_SECS:-5}"
# A bounded stop for the executor (round 28 S3). `systemctl stop` on a hung unit blocks
# until TimeoutStopSec; sv-hw.service sets 10 s (round 29 S1), so 30 s is a generous bound
# that still leaves room inside the sentinel's TimeoutStartSec=180.
STOP_WAIT_SECS="${SV_SENTINEL_STOP_WAIT_SECS:-30}"
# The EC mailbox. Overridable so the drill can prove the direct-_FSL fallback without
# touching the real hardware (round 27 S11).
ACPI_CALL="${SV_SENTINEL_ACPI_CALL:-/proc/acpi/call}"
# DRILL ONLY: a regular-file mailbox keeps only the LAST write (each `>` truncates), so the
# drill records every command here to prove both the release and the cool curve were sent
# (round 28 S2). Unset in production.
ACPI_TRACE="${SV_SENTINEL_ACPI_TRACE:-}"
# TASKS r176 S1: one shell read point for the packaging path overrides. In the checkout this
# lives in ../scripts; installed, both files sit in $SV_LIBEXECDIR.
_here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
if [ -f "$_here/../scripts/sv-paths.sh" ]; then
  # shellcheck source=../scripts/sv-paths.sh
  . "$_here/../scripts/sv-paths.sh"
else
  # shellcheck source=sv-paths.sh
  . "$_here/sv-paths.sh"
fi
SV_BIN="$(sv_bin)"
# The governor's socket is configured in /etc/sv.conf; without passing it the
# fail-safe would force cool through a default socket path (ROADMAP §15.6).
GOV_CONF="${SV_SENTINEL_GOVERNOR_CONF:-/etc/sv.conf}"
# Heartbeat staleness. Must stay BELOW the governor's RestartMaxDelaySec (300s)
# so that a crash-looping governor (which refreshes the heartbeat on every brief
# restart) is still caught. A healthy governor ticks every 5s, so 150s is ~30
# missed ticks — no false positives.
STALE_SECS="${SV_SENTINEL_STALE_SECS:-150}"
# Minimum spacing between trips. Without this, a persistently stale heartbeat
# would rewrite `fan-profile cool` every timer tick (F3).
COOLDOWN_SECS="${SV_SENTINEL_COOLDOWN_SECS:-300}"
# Suspend/starve grace. The heartbeat and this script both measure CLOCK_BOOTTIME
# (which INCLUDES suspend), so a resume makes the heartbeat look stale even
# though the governor is fine. If this script itself was not scheduled for more
# than GRACE_SECS, the system was suspended or heavily starved, and the heartbeat
# check is skipped for that round. GRACE_SECS MUST be < STALE_SECS: any suspend
# long enough to look stale is then always caught by the grace gate.
GRACE_SECS="${SV_SENTINEL_GRACE_SECS:-90}"

# Logging is available from the very first check: the control-mode fallback below may need to
# say why it stayed dormant.
log() { logger -t sv-sentinel -- "$*" 2>/dev/null || echo "sv-sentinel: $*"; }
# TASKS r41.1 S14: only real problems (and a thermal TRIP) carry the syslog warning
# priority, so the soak's `journal_errors` can see them; routine transitions (`hot:`,
# `note:`, `forced cool`, cooldown lines) stay at notice and must not dirty a window.
# `journalctl -p warning` is what the sampler counts -- a prefix in the TEXT is not enough
# (r41 S1 made the same point for the governor).
log_warn() { logger -p warning -t sv-sentinel -- "$*" 2>/dev/null || echo "sv-sentinel: $*"; }

# Control mode (TASKS T5 / C2): while the firmware owns the fan/PL/EPP (`system`) there is
# nothing for this sentinel to release -- the governor is dormant and the EC runs its own
# policy -- so it must NOT trip: a trip would write `cool` and fight the EC. Only `sv` arms it.
#
# The mode and the two windows come from `sv policy`, the ONE reader of the policy files
# (TASKS C1). This used to parse /var/lib/sv/mode with `tr` here, in sv-epp.sh, in deploy.sh
# and in the Python samplers -- four dialects. A failed `sv policy` means the governor's own
# state cannot be established, so the sentinel stays DORMANT (the safe direction: it can only
# write cool, and writing cool while the firmware owns the fan would fight the EC).
CONTROL=""
POLICY_STALE=""
POLICY_GRACE=""
while IFS='=' read -r pkey pvalue; do
  case "$pkey" in
    control) CONTROL="$pvalue" ;;
    heartbeat_stale) POLICY_STALE="$pvalue" ;;
    grace) POLICY_GRACE="$pvalue" ;;
  esac
done < <("$SV_BIN" --config "$GOV_CONF" policy --kv 2>/dev/null)

# TASKS S2: the sentinel must outlive the governor, and now also the CLI it asks about the
# governor. If `sv policy` cannot answer (binary deleted/replaced, CLI regression), fall back
# to the ONE thing the sentinel can still read reliably: the mode file. Only an exact `sv`
# arms it -- anything else stays dormant, so the failure direction is unchanged.
if [ -z "$CONTROL" ]; then
  MODE_FILE="${SV_SENTINEL_MODE_FILE:-/var/lib/sv/mode}"
  FALLBACK_MODE="$(tr -d '[:space:]' < "$MODE_FILE" 2>/dev/null || printf 'system')"  # safety-fallback: sentinel
  if [ "$FALLBACK_MODE" = sv ]; then
    CONTROL=sv
    log "policy read failed; minimal mode fallback -> armed (mode=sv)"
  else
    CONTROL="${FALLBACK_MODE:-system}"
    log "policy read failed; minimal mode fallback -> dormant (mode=${CONTROL})"
  fi
fi
if [ "$CONTROL" != sv ]; then
  exit 0
fi
# The windows are the snapshot's, unless the operator overrode them in the unit. A snapshot
# that failed leaves the built-in defaults (150/90), which is what the governor uses too.
if [ -n "$POLICY_STALE" ] && [ -z "${SV_SENTINEL_STALE_SECS:-}" ]; then
  STALE_SECS="$POLICY_STALE"
fi
if [ -n "$POLICY_GRACE" ] && [ -z "${SV_SENTINEL_GRACE_SECS:-}" ]; then
  GRACE_SECS="$POLICY_GRACE"
fi

mkdir -p "$STATE_DIR" 2>/dev/null || true
STREAK_FILE="$STATE_DIR/streak"
STAMP_FILE="$STATE_DIR/last_trip"
RUN_STAMP="$STATE_DIR/last_run"
EXECUTOR_STAMP="$STATE_DIR/executor_last_start"
# Last executor state signature, so a crash loop does not re-log the same line every tick.
EXECUTOR_SIG_FILE="$STATE_DIR/executor_state"
# Consecutive failed `sv probe` runs against an active/running executor (TASKS S7/F8).
EXECUTOR_PROBE_FILE="$STATE_DIR/executor_probe_fails"
# TASKS r135 T232: the in-progress incomplete trip, so the alert can back off while the
# ACTION keeps retrying every tick. sig=<reason>, n=<attempts>, first=, last_log=, logs=.
TRIP_INCOMPLETE_FILE="$STATE_DIR/trip_incomplete"
# A direct fail-safe write that did not land (round 29 S1): retried on later ticks while the
# executor stays inactive, and logged once per executor state otherwise.
DIRECT_PENDING_FILE="$STATE_DIR/direct_pending"
DIRECT_SIG_FILE="$STATE_DIR/direct_state"
# The module's mailbox. Only read to NAME the cause when the executor crash-loops; the
# sentinel never writes it (that stays sv-hw's job).
ACPI_PROC="${SV_SENTINEL_ACPI_PROC:-/proc/acpi/call}"

# The streak / last_run / last_trip files ARE the watchdog's memory: if a write fails it can no
# longer count toward a trip or latch a cooldown, so it must not read as a healthy tick. Every
# failure is logged AND reflected in the unit's exit code (v2.0.3: an empty CapabilityBoundingSet
# made every one of these writes fail EACCES, and the sustained-overheat trip never fired).
STATE_FAIL=0
# Write via a same-directory temp + mv (TASKS S2): /run/sv-sentinel is group-writable, so a
# redirect would follow a symlink planted at the state path and land root's write elsewhere.
# `mv` renames over the link itself. A failure still counts as a failed tick (STATE_FAIL).
state_write() {
  local tmp
  tmp="$(mktemp "${1}.XXXXXX" 2>/dev/null)" || {
    log_warn "ERROR: cannot create temp for $1 -- the sentinel cannot count or latch"
    STATE_FAIL=1
    return 0
  }
  if printf '%s' "$2" > "$tmp" && mv -f "$tmp" "$1"; then
    return 0
  fi
  rm -f "$tmp"
  log_warn "ERROR: cannot write $1 -- the sentinel cannot count or latch"
  STATE_FAIL=1
  return 0
}

# The SAME temperature sources the governor uses (coretemp + TCPU), so the two
# never disagree about "how hot is it" (F4). Falls back to nothing if absent.
hotest_temp() {
  local t="" f v
  for f in /sys/class/hwmon/hwmon*/; do
    [ "$(cat "${f}name" 2>/dev/null)" = coretemp ] || continue
    v=$(cat "${f}temp1_input" 2>/dev/null) || continue
    case "$v" in ''|*[!0-9]*) continue;; esac
    v=$((v / 1000))
    if [ -z "$t" ] || [ "$v" -gt "$t" ]; then t="$v"; fi
  done
  for f in /sys/class/thermal/thermal_zone*/; do
    [ "$(cat "${f}type" 2>/dev/null)" = TCPU ] || continue
    v=$(cat "${f}temp" 2>/dev/null) || continue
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
    # Bounded like every other systemctl call in the trip path (round 29 S1): a start that
    # blocks would eat the whole TimeoutStartSec before the cool write even begins.
    timeout 10 systemctl start "$FALLBACK_UNIT" 2>/dev/null || true
    # Bringing the unit up is NOT the same as being able to write: the executor binds
    # its socket during startup, and `systemctl start` returns before that. Wait
    # (bounded) for the socket so the cool write below can actually land, and say so
    # loudly when it never appears -- a safety net that silently does nothing is
    # worse than no net, because it reads as protection.
    deadline=$(( $(date +%s) + SOCKET_WAIT_SECS ))
    while [ ! -S "$EXECUTOR_SOCKET" ] && [ "$(date +%s)" -lt "$deadline" ]; do
      sleep 0.2
    done
    if [ ! -S "$EXECUTOR_SOCKET" ]; then
      log_warn "WARN: $FALLBACK_UNIT is active but $EXECUTOR_SOCKET never appeared within ${SOCKET_WAIT_SECS}s; the cool write below cannot land"
    fi
  fi
}

# Cooldown gate: returns 0 (allowed) if enough time has passed since the last
# trip, 1 otherwise. Prevents a persistent condition from re-writing cool every
# timer tick.
trip_allowed() {
  local now last
  now=$(date +%s)
  last=$(cat "$STAMP_FILE" 2>/dev/null || echo 0)
  case "$last" in ''|*[!0-9]*) last=0;; esac
  if [ "$last" -gt 0 ] && [ $((now - last)) -lt "$COOLDOWN_SECS" ]; then
    return 1
  fi
  return 0
}

# Rate limit for the executor restart, independent of the thermal trip cooldown.
executor_start_allowed() {
  local now last
  now=$(date +%s)
  last=$(cat "$EXECUTOR_STAMP" 2>/dev/null || echo 0)
  case "$last" in ''|*[!0-9]*) last=0;; esac
  [ "$last" -eq 0 ] || [ $((now - last)) -ge "$EXECUTOR_COOLDOWN_SECS" ]
}

# One write to the EC mailbox. The trace hook exists only so the drill can see every command
# (a regular-file `$ACPI_CALL` keeps just the last one); production leaves it unset.
mailbox_write() {
  if [ -n "$ACPI_TRACE" ]; then
    printf '%s\n' "$1" >> "$ACPI_TRACE" 2>/dev/null || true
  fi
  # The group keeps a failed redirection (missing /proc/acpi/call) out of the journal: the
  # caller logs the ERROR with the reason.
  { printf '%s' "$1" > "$ACPI_CALL"; } 2>/dev/null
}

# Fail-safe direct writes, legal ONLY when the executor is confirmed NOT running (two writers
# on the write-then-read mailbox interleave; AGENTS §1.2-7).
#
# Round 28 S2: releasing `_FSL` is not enough. If the executor died while the curve was
# `quiet`, the EC falls back to quiet -- hotter than the fail-safe baseline. So the order is
# release, then pin `cool` (`0x79 0x00`). A failed cool write is an ERROR but the release
# still stands: the EC owns the fan again, it may just sit on the previous curve.
#
# Round 29 S1: a release that did NOT land leaves a pending marker, and every later tick
# retries it while the executor is still inactive. A give-up is never silent.
direct_release() {
  # TASKS r135 T232: with no mailbox every write is doomed. Do not attempt it (and do not
  # log per tick here -- the trip's incomplete alert names the cause and backs off).
  [ -e "$ACPI_PROC" ] || return 1
  if ! mailbox_write '\_SB.PC00.LPCB.EC0.TFN1._FSL 0'; then
    log_warn "ERROR: cannot reach $ACPI_CALL -- the fan may stay seized (a direct retry stays pending)"
    state_write "$DIRECT_PENDING_FILE" 1
    return 1
  fi
  if ! cat "$ACPI_CALL" >/dev/null 2>&1; then
    log_warn "ERROR: direct _FSL write issued but the mailbox did not answer (a direct retry stays pending)"
    state_write "$DIRECT_PENDING_FILE" 1
    return 1
  fi
  rm -f "$DIRECT_PENDING_FILE"
  log "released the fan directly (_FSL 0)"
  if mailbox_write '\_SB.PC00.LPCB.EC0.EC88 0xB5 0x79 0x00 0x00' \
     && cat "$ACPI_CALL" >/dev/null 2>&1; then
    log "pinned the cool curve directly (0x79 0x00)"
  else
    log_warn "ERROR: direct cool-curve write failed; the EC may keep the previous curve (the _FSL release stands)"
  fi
  return 0
}

# Retry a direct release left pending by an earlier trip (round 29 S1). Only ever writes when
# the executor is CONFIRMED inactive; a unit that is up again keeps the marker for later.
retry_direct_pending() {
  [ -e "$DIRECT_PENDING_FILE" ] || return 0
  # TASKS r135 T232: no mailbox -> nothing to retry silently; it lands once the module is back.
  [ -e "$ACPI_PROC" ] || return 0
  local state
  state=$(systemctl is-active "$EXECUTOR_UNIT" 2>/dev/null || true)
  case "$state" in
    inactive|failed)
      log "retrying the direct fail-safe write left pending by an earlier trip"
      direct_release || true
      ;;
    *)
      # Log once per state, not every 20 s.
      if [ "$(cat "$DIRECT_SIG_FILE" 2>/dev/null || true)" != "${state:-unknown}" ]; then
        log_warn "ERROR: a direct fail-safe write is still pending; $EXECUTOR_UNIT is '${state:-unknown}', so the EC must not be written"
      fi
      state_write "$DIRECT_SIG_FILE" "${state:-unknown}"
      ;;
  esac
}

# Stop the executor with a hard bound, then poll until it is inactive. Returns 0 only when
# the unit is CONFIRMED stopped; the whole call stays within STOP_WAIT_SECS + 1 s.
stop_executor_bounded() {
  local deadline
  deadline=$(( $(date +%s) + STOP_WAIT_SECS ))
  timeout "$STOP_WAIT_SECS" systemctl stop "$EXECUTOR_UNIT" 2>/dev/null || true
  while systemctl is-active --quiet "$EXECUTOR_UNIT" 2>/dev/null \
    && [ "$(date +%s)" -lt "$deadline" ]; do
    sleep 1
  done
  ! systemctl is-active --quiet "$EXECUTOR_UNIT" 2>/dev/null
}

# TASKS r135 T232: the incomplete-trip alert. The ACTION runs every tick; only the LOG
# backs off (60 s -> 300 s -> 600 s) so a hot machine cannot flood the journal. `n` counts
# attempts, `logs` counts emitted alerts (the ladder is keyed on the latter), `last_log` is
# the last alert's epoch and `first` the first attempt's.
trip_remind_gap() {
  case "$1" in
    1) echo 60 ;;
    2) echo 300 ;;
    *) echo 600 ;;
  esac
}

trip_state_read() {
  TRIP_SIG=""; TRIP_N=0; TRIP_FIRST=0; TRIP_LAST=0; TRIP_LOGS=0
  [ -f "$TRIP_INCOMPLETE_FILE" ] || return 1
  local key value
  while IFS='=' read -r key value; do
    case "$key" in
      sig) TRIP_SIG="$value" ;;
      n) case "$value" in ''|*[!0-9]*) value=0;; esac; TRIP_N="$value" ;;
      first) case "$value" in ''|*[!0-9]*) value=0;; esac; TRIP_FIRST="$value" ;;
      last_log) case "$value" in ''|*[!0-9]*) value=0;; esac; TRIP_LAST="$value" ;;
      logs) case "$value" in ''|*[!0-9]*) value=0;; esac; TRIP_LOGS="$value" ;;
    esac
  done < "$TRIP_INCOMPLETE_FILE"
  # A torn/partial record is treated as the FIRST attempt (full alert), never as a reason to
  # block the safety path.
  [ -n "$TRIP_SIG" ] && [ "$TRIP_N" -ge 1 ] && [ "$TRIP_FIRST" -gt 0 ] && [ "$TRIP_LOGS" -ge 1 ]
}

trip_state_write() {
  # `printf -v` keeps the trailing newline; a command substitution would strip it and the
  # reader's final `read` would fail on the unterminated last line.
  local body
  printf -v body 'sig=%s\nn=%s\nfirst=%s\nlast_log=%s\nlogs=%s\n' "$1" "$2" "$3" "$4" "$5"
  state_write "$TRIP_INCOMPLETE_FILE" "$body"
}

trip_incomplete() {
  local why="$1" trigger="$2" governor_stopped="$3" cooled="$4"
  local now gap next
  now=$(date +%s)
  if trip_state_read && [ "$TRIP_SIG" = "$why" ]; then
    TRIP_N=$((TRIP_N + 1))
    gap=$(trip_remind_gap "$TRIP_LOGS")
    next=$((TRIP_LAST + gap))
    if [ "$now" -ge "$next" ]; then
      TRIP_LOGS=$((TRIP_LOGS + 1))
      trip_state_write "$why" "$TRIP_N" "$TRIP_FIRST" "$now" "$TRIP_LOGS"
      log_warn "ERROR: TRIP still incomplete (${TRIP_N} attempts, next reminder in $(trip_remind_gap "$TRIP_LOGS")s): $trigger: $why; governor_stopped=${governor_stopped} cool_landed=$([ "$cooled" -eq 0 ] && echo yes || echo no)"
    else
      trip_state_write "$why" "$TRIP_N" "$TRIP_FIRST" "$TRIP_LAST" "$TRIP_LOGS"
    fi
  else
    trip_state_write "$why" 1 "$now" "$now" 1
    log_warn "ERROR: TRIP INCOMPLETE ($trigger): $why; governor_stopped=${governor_stopped} cool_landed=$([ "$cooled" -eq 0 ] && echo yes || echo no); the ${COOLDOWN_SECS}s cooldown is NOT consumed, the next tick retries"
  fi
}

trip_clear() {
  [ -f "$TRIP_INCOMPLETE_FILE" ] || return 0
  log "TRIP RECOVERED: $1 (the incomplete-trip alert ends)"
  rm -f "$TRIP_INCOMPLETE_FILE"
}

trip() {
  local reason="$1"
  # TASKS r135 T232: with no mailbox the direct EC write is doomed; skip it and let the
  # incomplete reason say why. `sv fan-profile cool` is still attempted every tick.
  local no_writer=0
  [ -e "$ACPI_PROC" ] || no_writer=1
  if ! trip_allowed; then
    log "cooldown active; skipping trip ($reason)"
    return 0
  fi
  # Order matters, and it is not the obvious one:
  #   * with the executor DEAD the cool write cannot land until the fallback is up,
  #     so the fallback goes FIRST -- it is what makes the write possible at all;
  #   * the governor is stopped BEFORE the write so it cannot re-assert its own curve
  #     afterwards;
  #   * and a failed write is logged instead of being swallowed by `|| true`.
  if [ "$TRIP_QUIET" -eq 0 ]; then
    log_warn "TRIP: $reason -> starting fallback, stopping $GOVERNOR_UNIT, forcing cool"
  fi
  activate_fallback
  # TASKS r118 T198: the stop is CHECKED, not assumed. A timed-out/refused stop used to be
  # swallowed by `|| true`, the trip stamped `last_trip` anyway, and the 300 s cooldown then
  # kept every later tick from retrying -- a "completed" trip that stopped nothing.
  if ! timeout "$STOP_WAIT_SECS" systemctl stop "$GOVERNOR_UNIT" 2>/dev/null; then
    log_warn "WARN: systemctl stop $GOVERNOR_UNIT did not return success (timeout/refusal); checking is-active"
  fi
  governor_stopped=0
  if systemctl is-active --quiet "$GOVERNOR_UNIT" 2>/dev/null; then
    log_warn "ERROR: TRIP: $GOVERNOR_UNIT is STILL ACTIVE after the ${STOP_WAIT_SECS}s stop; it can re-assert its own curve"
  else
    governor_stopped=1
  fi
  cooled=1
  if "$SV_BIN" --config "$GOV_CONF" fan-profile cool >/dev/null 2>&1; then
    log "forced cool via $SV_BIN"
    cooled=0
  elif [ "$no_writer" -eq 1 ]; then
    # TASKS r136 T234: no mailbox -> a bounded restart cannot make writes possible. Keep the
    # `sv fan-profile cool` attempt above and let the incomplete alert name the cause.
    :
  else
    # The direct write is only safe when the executor is NOT running: two writers on the same
    # write-then-read mailbox interleave (AGENTS §1.2-7). A failed `sv fan-profile cool` does
    # NOT prove the executor is dead -- it can also be a timeout or a refusal -- so ask instead
    # of assuming. Measured: the EC HOLDS `_FSL` when the writer dies, so with a dead executor
    # the direct write is the only path left.
    exec_state=$(systemctl is-active "$EXECUTOR_UNIT" 2>/dev/null || true)
    case "$exec_state" in
      active|activating|deactivating)
        # TASKS S8 (round 26): an ACTIVE executor that does not answer is HUNG, not healthy.
        # One bounded restart (the unit is ours to restart), wait for its socket, retry the
        # cool write. Never write _FSL directly while the unit runs: two writers race.
        if [ "$TRIP_QUIET" -eq 0 ]; then
          log_warn "WARN: forcing cool failed but $EXECUTOR_UNIT is $exec_state -- one bounded restart, then retry (NOT writing _FSL directly)"
        fi
        systemctl reset-failed "$EXECUTOR_UNIT" 2>/dev/null || true
        timeout 10 systemctl restart "$EXECUTOR_UNIT" 2>/dev/null || true
        waited=0
        while [ "$waited" -lt "$SOCKET_WAIT_SECS" ] && [ ! -S "$EXECUTOR_SOCKET" ]; do
          sleep 1
          waited=$((waited + 1))
        done
        if "$SV_BIN" --config "$GOV_CONF" fan-profile cool >/dev/null 2>&1; then
          log "forced cool after the bounded restart of $EXECUTOR_UNIT"
          cooled=0
        else
          # Round 27 S11: the bounded restart did not restore the cool path. Stop the unit
          # (bounded, round 28 S3), confirm it is gone, and only then write `_FSL 0` + the
          # cool curve directly. A unit that refuses to stop is left alone: a second writer
          # is worse than a seized fan.
          if [ "$TRIP_QUIET" -eq 0 ]; then
            log_warn "WARN: forcing cool still failed after the bounded restart; stopping $EXECUTOR_UNIT for a direct release"
          fi
          if stop_executor_bounded; then
            # TASKS r118 T198: `direct_release` returning 0 is a CONFIRMED `_FSL 0`; the cool
            # curve may still have failed, and it logs that as an ERROR itself.
            if [ "$no_writer" -eq 0 ]; then
              direct_release && cooled=0
            fi
          else
            if [ "$TRIP_QUIET" -eq 0 ]; then
              log_warn "ERROR: $EXECUTOR_UNIT is still active after the bounded stop (${STOP_WAIT_SECS}s); NOT writing the EC directly (the retry stays pending)"
            fi
            state_write "$DIRECT_PENDING_FILE" 1
          fi
        fi
        ;;
      *)
        case "$exec_state" in
          inactive|failed)
            if [ "$TRIP_QUIET" -eq 0 ]; then
              log_warn "WARN: forcing cool failed and $EXECUTOR_UNIT is $exec_state -- writing _FSL 0 and the cool curve directly"
            fi
            if [ "$no_writer" -eq 0 ]; then
              direct_release && cooled=0
            fi
            ;;
          *)
            # `unknown`/empty means we cannot confirm the writer is gone. A second writer is
            # worse than a seized fan (AGENTS §1.2-7), so leave the EC alone and say so. The
            # pending marker lets a later tick finish once the unit is confirmed inactive.
            if [ "$TRIP_QUIET" -eq 0 ]; then
              log_warn "ERROR: forcing cool failed and $EXECUTOR_UNIT is '${exec_state:-unknown}' -- cannot confirm it stopped; NOT writing the EC directly (the retry stays pending)"
            fi
            state_write "$DIRECT_PENDING_FILE" 1
            ;;
        esac
        ;;
    esac
  fi
  # TASKS r118 T198: `last_trip` is the 300 s COOLDOWN. Writing it after a trip that neither
  # stopped the governor nor landed a cool write claimed "done" and then blocked the retry for
  # five minutes. Only a confirmed trip consumes the cooldown; anything else returns 1 so the
  # caller keeps the hot streak and the next tick retries.
  if [ "$governor_stopped" -ne 1 ] || [ "$cooled" -ne 0 ]; then
    local why=""
    if [ "$governor_stopped" -ne 1 ]; then
      why="governor still active"
    fi
    if [ "$cooled" -ne 0 ]; then
      if [ "$no_writer" -eq 1 ]; then
        why="${why:+$why; }no EC writer (acpi_call not found)"
      else
        why="${why:+$why; }cool refused"
      fi
    fi
    trip_incomplete "$why" "$reason" "$governor_stopped" "$cooled"
    return 1
  fi
  state_write "$STAMP_FILE" "$(date +%s)"
  trip_clear "the retry landed (cool confirmed)"
  return 0
}

# Checks ----------------------------------------------------------------------

# Round 29 S1: finish a direct release that an earlier trip could not land. This runs before
# the temperature/heartbeat checks and is independent of them: after a trip the governor is
# stopped, so no new trigger will fire, but the fan may still be seized.
retry_direct_pending

# TASKS r136 T234: while an incomplete trip is already in the state file, the per-tick
# chatter (`hot:`, the trip preamble, the failed-cool WARNs, the governor `note:`) is
# silenced; the action still runs and `trip_incomplete()` owns the (backed-off) alert. The
# FIRST tick -- no state file yet -- logs exactly as before.
TRIP_QUIET=0
if trip_state_read; then TRIP_QUIET=1; fi

temp="$(hotest_temp)"
if [ -n "$temp" ] && [ "$temp" -ge "$CEIL_C" ]; then
  streak=$(cat "$STREAK_FILE" 2>/dev/null || echo 0)
  # This file is the watchdog's memory: a torn or truncated write must count as 0 rather than
  # abort the script ($(( )) on junk under `set -u` kills it) -- a silently dead watchdog is the
  # exact failure this file is documented to prevent.
  case "$streak" in ''|*[!0-9]*) streak=0;; esac
  streak=$((streak + 1))
  state_write "$STREAK_FILE" "$streak"
  if [ "$TRIP_QUIET" -eq 0 ]; then
    log "hot: ${temp}C >= ${CEIL_C}C (streak $streak/$STREAK_REQUIRED)"
  fi
  if [ "$streak" -ge "$STREAK_REQUIRED" ]; then
    if trip "sustained ${temp}C >= ${CEIL_C}C"; then
      state_write "$STREAK_FILE" 0
    else
      # TASKS r118 T198: keep the streak so the NEXT tick retries instead of waiting for three
      # more hot checks; the trip itself said why it was incomplete.
      # TASKS r136 T234: this tick is now an incomplete trip too -- from here on (including
      # the governor `note:` later in this same tick) the alert is the only log line.
      TRIP_QUIET=1
    fi
  fi
else
  state_write "$STREAK_FILE" 0
  # TASKS r135 T232: the machine cooled below the line without a completed trip.
  trip_clear "the temperature fell below ${CEIL_C}C"
fi

# Governor liveness. Log recency is NOT a liveness signal: a healthy governor
# at steady state (constant temperature) logs nothing for many minutes, so an
# "old last log line" must never trip the sentinel. Two signals are used
# instead:
#   * systemctl is-active — authoritative for "is the unit up at all";
#   * a heartbeat file (written by `sv --heartbeat PATH` every tick) — refines
#     "up but wedged". See the HEARTBEAT_FILE block below.
UNIT_STATE=""
if command -v systemctl >/dev/null 2>&1; then
  UNIT_STATE=$(systemctl is-active "$GOVERNOR_UNIT" 2>/dev/null || true)
  case "$UNIT_STATE" in
    active|activating|"")
      : # running (or unit absent — nothing to watchdog)
      ;;
    failed)
      trip "$GOVERNOR_UNIT is in failed state"
      ;;
    *)
      # inactive/deactivating: the governor is down while we are in the danger
      # window only if the machine is also warm; a stopped governor is itself
      # fail-safe (ExecStopPost pins cool). Only trip if it was expected up.
      if [ "$TRIP_QUIET" -eq 0 ]; then
        log "note: $GOVERNOR_UNIT is $UNIT_STATE (not tripping; fail-safe baseline holds)"
      fi
      ;;
  esac
fi

# Executor liveness (2026-10-27, hardened 2026-11-04). A live governor with a dead
# executor is a SILENT failure: the governor keeps logging "daemon unreachable" and
# retrying, while nothing writes the EC. Start the executor (the only EC writer) so the
# governor can reconnect and re-assert. Never stop the governor or force cool here -- the
# trip path above already owns thermal emergencies, and a just-started executor
# must not race with a forced-cool write.
#
# `is-active` alone is NOT enough. A unit with Restart=on-failure that keeps dying reports
# `activating` (SubState=auto-restart) for the ENTIRE life of the loop, and this check used
# to read that as "starting". On 2026-11-04 sv-hw restart-looped 4291 times because
# /proc/acpi/call was missing (the F44->F45 upgrade deleted the dkms source, so acpi_call
# was never built) and the watchdog stayed silent for six hours. auto-restart now counts as
# dead, and the missing-module case gets its own ERROR line naming the cause.
if [ "$UNIT_STATE" = "active" ] || [ "$UNIT_STATE" = "activating" ]; then
  EXEC_STATE=$(systemctl is-active "$EXECUTOR_UNIT" 2>/dev/null || true)
  EXEC_SUB=$(systemctl show -p SubState --value "$EXECUTOR_UNIT" 2>/dev/null || true)
  EXEC_SIG="$EXEC_STATE/${EXEC_SUB:-?}"
  EXEC_DEAD=0
  case "$EXEC_STATE" in
    active|deactivating|"")
      : # running, stopping, or no systemctl -- do nothing
      ;;
    activating)
      # A genuine start is SubState=start/start-pre/start-post; auto-restart is a crash loop.
      if [ "$EXEC_SUB" = "auto-restart" ]; then EXEC_DEAD=1; fi
      ;;
    *)
      EXEC_DEAD=1 # failed / inactive
      ;;
  esac
  if [ "$EXEC_DEAD" -eq 1 ]; then
    # TASKS r130 T224: with no acpi_call mailbox no executor can start. Do not reset-failed,
    # do not start, and do not consume the start cooldown; say it once per state change via
    # the existing signature file. The module coming back falls through to the normal path
    # on the very next tick, no human intervention.
    if [ ! -e "$ACPI_PROC" ]; then
      if [ "$(cat "$EXECUTOR_SIG_FILE" 2>/dev/null || true)" != "no-acpi" ]; then
        log_warn "executor cannot start: acpi_call not found (not installed or not loaded); fan and power are the firmware's"
      fi
      state_write "$EXECUTOR_SIG_FILE" "no-acpi"
    else
      if executor_start_allowed; then
        log "executor $EXECUTOR_UNIT is $EXEC_SIG; starting it (the governor cannot write the EC)"
        # sv-hw now limits its own restarts (StartLimitBurst), so a crash loop parks the unit
        # in `failed`. systemd rejects a bare `start` then ("start request repeated too
        # quickly") -- reset-failed is the documented remedy and a no-op on a healthy unit.
        systemctl reset-failed "$EXECUTOR_UNIT" 2>/dev/null || true
        if systemctl start "$EXECUTOR_UNIT" 2>/dev/null; then
          log "executor $EXECUTOR_UNIT started"
        else
          log_warn "ERROR: failed to start $EXECUTOR_UNIT; the governor cannot drive the EC"
        fi
        state_write "$EXECUTOR_STAMP" "$(date +%s)"
      else
        # Cooldown: log once per distinct state instead of every 30 s tick. A sustained crash
        # loop used to fill the journal with nothing but "start cooldown active".
        if [ "$(cat "$EXECUTOR_SIG_FILE" 2>/dev/null || true)" != "$EXEC_SIG" ]; then
          log "executor $EXECUTOR_UNIT is $EXEC_SIG; start cooldown active"
        fi
      fi
      state_write "$EXECUTOR_SIG_FILE" "$EXEC_SIG"
    fi
  fi

  # TASKS S7 (F8): the unit answers `is-active`, but is it WORKING? A wedged executor keeps
  # the EC mailbox and serves nothing: `is-active` says fine, and the governor retries
  # forever while the fan stays at the last duty (only a heat trip would notice, ~60 s too
  # late). This is a bounded, read-only probe -- NOT a thermal trip; the trip path above is
  # untouched, and an inactive/failed unit is never probed (that path starts it instead).
  # TASKS r41 S6 / r42 S7: `sv probe` is ONE `status` -- no policy read, no `busctl`, and no
  # EC read (the governor's 5 s telemetry covers that path), so the 3 s timeout measures the
  # executor's ability to answer, not the CLI's display work.
  if [ "$EXEC_DEAD" -eq 0 ] && [ "$EXEC_STATE" = "active" ] && [ "$EXEC_SUB" = "running" ]; then
    if timeout "$PROBE_TIMEOUT_SECS" "$SV_BIN" --config "$GOV_CONF" probe >/dev/null 2>&1; then
      if [ -s "$EXECUTOR_PROBE_FILE" ] && [ "$(cat "$EXECUTOR_PROBE_FILE" 2>/dev/null || echo 0)" != 0 ]; then
        log "executor $EXECUTOR_UNIT answers again; probe failure count cleared"
      fi
      state_write "$EXECUTOR_PROBE_FILE" 0
    else
      probe_fails=$(cat "$EXECUTOR_PROBE_FILE" 2>/dev/null || echo 0)
      case "$probe_fails" in ''|*[!0-9]*) probe_fails=0;; esac
      probe_fails=$((probe_fails + 1))
      state_write "$EXECUTOR_PROBE_FILE" "$probe_fails"
      if [ "$probe_fails" -eq 1 ]; then
        # Once per failure streak: the state file is the dedupe, not a per-tick log.
        log_warn "WARN: executor $EXECUTOR_UNIT is active but not answering a probe (1/${PROBE_FAILS_REQUIRED}; will restart it if this persists)"
      fi
      if [ "$probe_fails" -ge "$PROBE_FAILS_REQUIRED" ]; then
        if executor_start_allowed; then
          log_warn "WARN: executor active but not answering (${probe_fails} consecutive probes); restarting it once"
          # Same remedy as the dead path: sv-hw limits its own restarts, so a parked unit
          # needs reset-failed before systemd will accept the request.
          systemctl reset-failed "$EXECUTOR_UNIT" 2>/dev/null || true
          if systemctl restart "$EXECUTOR_UNIT" 2>/dev/null; then
            state_write "$EXECUTOR_STAMP" "$(date +%s)"
            state_write "$EXECUTOR_PROBE_FILE" 0
            # Probe again after the restart, once the unit has had a moment to bind the
            # socket. A failure here is NOT latched into the count: the cooldown above is
            # what bounds the restart rate (no per-beat storm).
            waited=0
            while [ "$waited" -lt "$SOCKET_WAIT_SECS" ] && [ ! -S "$EXECUTOR_SOCKET" ]; do
              sleep 1
              waited=$((waited + 1))
            done
            if timeout "$PROBE_TIMEOUT_SECS" "$SV_BIN" --config "$GOV_CONF" probe >/dev/null 2>&1; then
              log "executor $EXECUTOR_UNIT answers after the bounded restart"
            else
              log_warn "ERROR: executor $EXECUTOR_UNIT still does not answer after the bounded restart (will not retry for ${EXECUTOR_COOLDOWN_SECS}s)"
            fi
          else
            log_warn "ERROR: failed to restart $EXECUTOR_UNIT; the governor cannot drive the EC"
          fi
        else
          if [ "$probe_fails" -eq "$PROBE_FAILS_REQUIRED" ]; then
            log "executor $EXECUTOR_UNIT is active but not answering; restart cooldown active"
          fi
        fi
      fi
    fi
  fi
fi

# Heartbeat file written by `sv --heartbeat PATH` every tick. Its CONTENT is
# the governor's CLOCK_BOOTTIME (seconds); we compare against our own BOOTTIME
# (/proc/uptime) so the check is immune to wall-clock/NTP steps. A stale value
# means the process is up but wedged, OR a crash loop is spending more than
# STALE_SECS between restarts.
#
# BOOTTIME includes suspend, so a resume would make the heartbeat look stale.
# We therefore detect "this script itself was not scheduled for a long time"
# (suspend or heavy starvation) and skip the heartbeat check for that round;
# GRACE_SECS < STALE_SECS guarantees any suspend long enough to look stale is
# always granted grace.
HEARTBEAT_FILE="${SV_SENTINEL_HEARTBEAT:-$STATE_DIR/heartbeat}"
now_boot=$(awk '{print int($1)}' /proc/uptime 2>/dev/null || echo "")
case "$now_boot" in ''|*[!0-9]*) now_boot=0;; esac
resumed=0
if [ "$now_boot" -gt 0 ]; then
  prev_run=$(cat "$RUN_STAMP" 2>/dev/null || echo 0)
  case "$prev_run" in ''|*[!0-9]*) prev_run=0;; esac
  if [ "$prev_run" -gt 0 ] && [ $((now_boot - prev_run)) -gt "$GRACE_SECS" ]; then
    resumed=1
    log "note: $((now_boot - prev_run))s since last run (> ${GRACE_SECS}s): suspend/starve, skipping heartbeat check this round"
  fi
  state_write "$RUN_STAMP" "$now_boot"
fi

if [ -f "$HEARTBEAT_FILE" ] && [ "$UNIT_STATE" != "failed" ] && [ "$UNIT_STATE" != "inactive" ] && [ "$resumed" -eq 0 ]; then
  hb_file=$(tr -dc '0-9' < "$HEARTBEAT_FILE" 2>/dev/null || echo "")
  if [ -n "$hb_file" ] && [ "$now_boot" -gt 0 ]; then
    age=$((now_boot - hb_file))
  else
    # Legacy/empty file: fall back to mtime (wall clock) — less robust, but only
    # used if the governor has not yet written boottime content.
    mt=$(stat -c %Y "$HEARTBEAT_FILE" 2>/dev/null || echo 0)
    case "$mt" in ''|*[!0-9]*) mt=0;; esac
    age=$(( $(date +%s) - mt ))
  fi
  if [ "$age" -gt "$STALE_SECS" ]; then
    trip "governor heartbeat stale for ${age}s"
  fi
fi

# Optional canary rollback: hotter than the Python baseline by > MARGIN.
if [ -n "$MARGIN_C" ] && [ -n "$BASELINE_C" ] && [ -n "$temp" ]; then
  if [ $((temp - BASELINE_C)) -gt "$MARGIN_C" ]; then
    trip "temp ${temp}C exceeds baseline ${BASELINE_C}C + margin ${MARGIN_C}C"
  fi
fi

exit "$STATE_FAIL"
