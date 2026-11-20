#!/usr/bin/env bash
# Isolated sentinel drill (does NOT touch production sv.service).
#
# Sandbox stubs `sv` and `systemctl` so the sentinel's fail-safe actions are
# recorded, never executed against the real unit. Every case ASSERTS and the
# script exits non-zero on any mismatch: the previous version only printed
# "(expected N)" and always exited 0, so it could not regress anything.
#
# Cases:
#   1. over-temperature        -> must force cool + stop
#   2. governor failed         -> must force cool + stop
#   3. healthy governor        -> must do NOTHING (false-positive regression)
#   4. hung-but-alive (stale heartbeat) -> must force cool + stop
#   5. fresh heartbeat         -> must do NOTHING
#   6. resume grace            -> must do NOTHING
#   7. cooldown                -> a second trip within COOLDOWN is suppressed
#   8. executor dead           -> must reset-failed + start it, not trip
#   9. executor cooldown       -> second start suppressed
#  10. executor crash loop     -> activating/auto-restart counts as dead (2026-11-04)
#  11. crash loop + no acpi_call -> the journal must NAME it and NOT try to start
#  12. trip + live executor + refused cool -> must NOT write _FSL directly (two-writer race)
#  13. torn streak file        -> must not abort the watchdog (counts as 0)
#  14. planted symlink         -> state writes must not follow it (TASKS S2)
#  15. direct fallback         -> release `_FSL` THEN pin the cool curve (round 28 S2)
#  16. slow stop (3 s)         -> still lands inside STOP_WAIT_SECS (round 28 S3)
#  17. stop never succeeds     -> bounded give-up, NO direct write (round 28 S3)
#  18. executor wedged (active/running, `sv probe` times out) -> ONE bounded restart after 3 probes
#  19. a successful probe      -> clears the counter, no restart
#  20. still failing after the restart -> no storm (cooldown), no trip
#  21. custom governor config -> the policy read passes `--config` (TASKS r66 T75)
#  22. governor stop times out (124) -> no `last_trip`, ERROR, the next tick retries (r118 T198)
#  23. the governor stops but cool never lands -> no `last_trip`, ERROR, the next tick retries
#
# The number of cases is COUNTED as they run (TASKS r66 T77: the banner used to say 25 while
# the drill executed 23 -- a number nobody checked). `run-all-tests.sh` cross-checks the
# printed count against the number of "== case:"/"== tick:" headers, so it cannot drift.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SENTINEL="$ROOT/sentinel/sv-sentinel.sh"
SB="$(mktemp -d /tmp/opencode/sentinel-drill.XXXXXX)"
BIN="$SB/bin"
mkdir -p "$BIN" "$SB/state"

FAILS=0
CASES=0
fail() { printf '   FAIL: %s\n' "$*" >&2; FAILS=$((FAILS + 1)); }
# Every case goes through this, so the printed count is what actually ran (TASKS r66 T77).
case_header() { CASES=$((CASES + 1)); printf '== case: %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }

# The stub records write requests (the sentinel's fail-safe) but answers `policy` with the
# REAL binary against a drill config, so the drill exercises the actual classifier instead of
# a hand-written two-state guess (TASKS C2).
REAL_SV="${DRILL_REAL_SV:-}"
if [ -z "$REAL_SV" ]; then
  for cand in "$ROOT/target/debug/sv" "$ROOT/target/release/sv" /usr/local/bin/sv; do
    if [ -x "$cand" ]; then REAL_SV="$cand"; break; fi
  done
fi
: "${REAL_SV:?no sv binary to drive the policy read (build first)}"
DRILL_CONFIG="$SB/sv.conf"
cat > "$DRILL_CONFIG" <<EOF
[governor]
mode_file = $SB/mode
intent_file = $SB/tier
EOF
printf 'power-saver\n' > "$SB/tier"
# TASKS r66 T77: a QUOTED heredoc. Unquoted, the shell ran the backticks in these comments
# (`status`, `--ec`, ...) while writing the stub -- the drill printed "command not found" and
# still passed. Nothing here needs generation-time expansion: the stub reads its values from
# the environment at RUN time, and every drill variable it uses is exported.
{
  cat > "$BIN/sv" <<'STUB'
#!/usr/bin/env bash
# The sentinel calls `sv --config <file> policy --kv`, so `policy` is not $1. Log the call
# (the drill asserts --config was passed) and hand the args through unchanged: the point of
# this stub is to run the REAL classifier.
for arg in "$@"; do
  if [ "$arg" = "policy" ]; then
    echo "policy $*" >> "${DRILL_POLICY_LOG:-/dev/null}"
    [ -n "${DRILL_SV_FAIL:-}" ] && exit 1
    exec "$DRILL_REAL_SV" "$@"
  fi
done
# TASKS S7/r42 S7: the sentinel probes an ACTIVE/running executor with
# `sv --config ... probe` (default one `status`, no EC read; `--ec` = the lean snapshot,
# kept for manual diagnosis). The probe is recorded in its OWN log so it cannot disturb an
# action count, and DRILL_STATUS_FAIL models a wedged executor (the CLI exits non-zero, or
# times out).
for arg in "$@"; do
  if [ "$arg" = "probe" ]; then
    echo "probe $*" >> "${DRILL_PROBE_LOG:-/dev/null}"
    [ -n "${DRILL_STATUS_FAIL:-}" ] && exit 4
    exit 0
  fi
done
# TASKS r118 T198: model a cool write that is REFUSED while `policy` still works.
for arg in "$@"; do
  if [ "$arg" = "fan-profile" ] && [ -n "${DRILL_COOL_FAIL:-}" ]; then
    echo "sv $*" >> "$DRILL_LOG"
    exit 1
  fi
done
echo "sv $*" >> "$DRILL_LOG"
[ -n "${DRILL_SV_FAIL:-}" ] && exit 1
exit 0
STUB
} 2>"$SB/stub-gen.err"
# A heredoc that executes something prints to this file; the drill must never be "noisy but
# green" (TASKS r66 T77).
if [ -s "$SB/stub-gen.err" ]; then
  echo "FAIL: writing the sv stub ran commands:" >&2
  sed 's/^/     /' "$SB/stub-gen.err" >&2
  FAILS=$((FAILS + 1))
fi
# Keep the sentinel's own log() out of the production journal during a drill.
cat > "$BIN/logger" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "${DRILL_SENTINEL_LOG:-/dev/null}"
EOF
cat > "$BIN/systemctl" <<'EOF'
#!/usr/bin/env bash
# `systemctl is-active <unit>` answers per the case; start/stop are recorded.
# `systemctl show -p SubState --value <unit>` answers DRILL_EXEC_SUB, so the drill can
# reproduce a crash loop (activating/auto-restart) instead of a real start.
if [ "$1" = "show" ]; then
  echo "${DRILL_EXEC_SUB:-dead}"
  exit 0
fi
if [ "$1" = "is-active" ]; then
  shift
  quiet=0
  if [ "${1:-}" = "--quiet" ]; then quiet=1; shift; fi
  # `is-active` is judged by its EXIT CODE, not its output: inactive exits 3.
  case "$1" in
    "${DRILL_EXEC_UNIT:-sv-hw.service}")
      if [ -n "${DRILL_EXEC_STOPPED:-}" ] && [ -e "$DRILL_EXEC_STOPPED" ]; then
        [ "$quiet" -eq 0 ] && echo inactive
        exit 3
      fi
      [ "$quiet" -eq 0 ] && echo "${DRILL_EXEC_STATE:-active}"
      exit 0;;
    *)
      # TASKS r118 T198: a SUCCESSFUL stop must actually change `is-active`, or the sentinel
      # (rightly) keeps reporting "the governor is still active".
      if [ -e "${DRILL_GOV_STOPPED:-${SV_SENTINEL_STATE:-/nonexistent}/gov_stopped}" ]; then
        [ "$quiet" -eq 0 ] && echo inactive
        exit 3
      fi
      # TASKS r118 T198: the EXIT CODE must follow the state (`is-active --quiet` is judged by
      # it). The old stub always exited 0, so "the governor did not stop" was unrepresentable.
      governor_state="${DRILL_UNIT_STATE:-active}"
      [ "$quiet" -eq 0 ] && echo "$governor_state"
      case "$governor_state" in inactive|failed) exit 3;; esac
      exit 0;;
  esac
fi
# TASKS r118 T198: a governor stop that TIMES OUT (124) or is refused, and a unit that stays
# active afterwards. Both were swallowed by `|| true` before; the drill has to be able to
# reproduce them.
if [ "$1" = "stop" ] && [ "$2" = "drill-governor.service" ]; then
  echo "systemctl $*" >> "$DRILL_LOG"
  if [ -n "${DRILL_GOV_STOP_FAIL:-}" ]; then
    exit "$DRILL_GOV_STOP_FAIL"
  fi
  : > "${DRILL_GOV_STOPPED:-${SV_SENTINEL_STATE:-/nonexistent}/gov_stopped}"
  exit 0
fi
# A successful `stop <executor>` is recorded, so the fallback's direct write is reachable in
# the drill without touching /proc/acpi/call (round 27 S11). DRILL_STOP_DELAY models a stop
# that needs a few seconds; DRILL_STOP_NEVER models a unit that refuses to stop (round 28 S3).
if [ "$1" = "stop" ] && [ "$2" = "${DRILL_EXEC_UNIT:-sv-hw.service}" ] && [ -n "${DRILL_EXEC_STOPPED:-}" ]; then
  if [ -n "${DRILL_STOP_NEVER:-}" ]; then
    : # the unit stays active; the sentinel must give up within STOP_WAIT_SECS
  else
    [ -n "${DRILL_STOP_DELAY:-}" ] && sleep "$DRILL_STOP_DELAY"
    : > "$DRILL_EXEC_STOPPED"
  fi
fi
echo "systemctl $*" >> "$DRILL_LOG"
EOF
chmod +x "$BIN"/*

export DRILL_LOG="$SB/drill.log"
export DRILL_PROBE_LOG="$SB/probe.log"
export DRILL_POLICY_LOG="$SB/policy.log"
export DRILL_SENTINEL_LOG="$SB/sentinel.log"
# Pin the control mode. The sentinel exits immediately unless the mode file says `sv`, so on a
# host left in `system` mode every case used to "pass" with zero actions.
export SV_MODE_FILE="$SB/mode"
# TASKS S2: the sentinel's minimal fallback reads this path when `sv policy` fails.
export SV_SENTINEL_MODE_FILE="$SB/mode"
# TASKS r66 T75: the policy read must use the DRILL config, not the host's /etc/sv.conf --
# otherwise every case would classify the production mode/tier.
export SV_SENTINEL_GOVERNOR_CONF="$DRILL_CONFIG"
printf 'sv\n' > "$SB/mode"
# TASKS r133 T230: the executor watchdog reads `/proc/acpi/call`, so an inherited host module
# made "the executor should be started" cases fail on a machine with acpi_call unloaded.
# Pin an EXISTING sandbox mailbox for every case; case 11 overrides it with a missing path.
: > "$SB/acpi-proc"
export SV_SENTINEL_ACPI_PROC="$SB/acpi-proc"

reset_case() {
  : > "$DRILL_LOG"
  : > "$DRILL_SENTINEL_LOG"
  rm -f "$SB/state/last_trip" "$SB/state/streak" "$SB/state/last_run" "$SB/state/gov_stopped" \
        "$SB/state/executor_last_start" "$SB/state/executor_state" \
        "$SB/state/executor_probe_fails" "$SB/state/trip_incomplete" \
        "$SB/state/direct_pending" "$SB/state/direct_state"
  : > "$DRILL_PROBE_LOG"
  : > "$DRILL_POLICY_LOG"
}

expect_actions() {
  local want="$1" label="$2" got
  got=$(wc -l < "$DRILL_LOG")
  if [ "$got" -eq "$want" ]; then
    ok "$got action(s): $label"
  else
    fail "$label: expected $want action(s), got $got"
    sed 's/^/     /' "$DRILL_LOG" || true
  fi
}

expect_no_stamp() {
  if [ -e "$SB/state/last_trip" ]; then
    fail "$1: last_trip was written (the 300 s cooldown must NOT be consumed)"
  else
    ok "$1: no last_trip"
  fi
}

expect_stamp() {
  if [ -e "$SB/state/last_trip" ]; then
    ok "$1: last_trip written"
  else
    fail "$1: no last_trip after a completed trip"
  fi
}

expect_log() {
  if grep -q -- "$1" "$DRILL_SENTINEL_LOG"; then
    ok "log says: $2"
  else
    fail "log missing '$2'"
    sed 's/^/     sentinel: /' "$DRILL_SENTINEL_LOG" || true
  fi
}

run_case() {
  local name="$1"; shift
  case_header "$name"
  reset_case
  if ! env "$@" \
      SV_SENTINEL_STATE="$SB/state" \
      SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
      SV_BIN="$BIN/sv" \
      PATH="$BIN:$PATH" \
      bash "$SENTINEL"; then
    fail "sentinel exited non-zero"
  fi
}

# One more tick of the SAME sandbox (no reset): the probe counter is the sentinel's memory,
# so the S7 cases must invoke it repeatedly without clearing state.
run_tick() {
  local name="$1"; shift
  CASES=$((CASES + 1))
  echo "== tick: $name"
  if ! env "$@" \
      SV_SENTINEL_STATE="$SB/state" \
      SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
      SV_BIN="$BIN/sv" \
      PATH="$BIN:$PATH" \
      bash "$SENTINEL"; then
    fail "sentinel exited non-zero ($name)"
  fi
}

now_boot=$(awk '{print int($1)}' /proc/uptime)

# 1. Over-temperature: real sysfs trips with ceiling 0.
run_case "over-temperature" SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 DRILL_UNIT_STATE=active
expect_actions 2 "force cool + stop the governor"
expect_log "forced cool via" "trip went through sv"

# 2. Governor failed (unit state drives the liveness check).
run_case "governor-failed" SV_SENTINEL_CEIL_C=999 DRILL_UNIT_STATE=failed
expect_actions 2 "force cool + stop the governor"

# 3. Healthy governor, cool machine -> no action (regression guard).
run_case "healthy" SV_SENTINEL_CEIL_C=999 DRILL_UNIT_STATE=active
expect_actions 0 "no action"

# 3b. TASKS r156 S2: a failed state write must be a FAILED tick (STATE_FAIL/non-zero), not
# a healthy one. `/proc/1/...` cannot be created even by root.
case_header "state-write-failure (must exit non-zero)"
: > "$DRILL_SENTINEL_LOG"
if env SV_SENTINEL_STATE="/proc/1/sv-sentinel-drill-nope" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_CEIL_C=999 SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active \
    bash "$SENTINEL"; then
  fail "a failed state write exited zero"
else
  ok "a failed state write exits non-zero"
fi
if grep -q "cannot create temp" "$DRILL_SENTINEL_LOG"; then
  ok "the state write failure is logged"
else
  fail "the state write failure is not logged"
fi

# 4. Hung-but-alive: unit active, heartbeat CONTENT (boottime) is old, and the
#    sentinel itself has been running normally (fresh last_run).
#    Keep the stale value non-negative: a negative number is stripped to its
#    digits by the sentinel and can look like a FUTURE boottime (caught 2026-10-27
#    when the machine had been up for less than an hour).
if [ "$now_boot" -gt 3600 ]; then stale_hb=$((now_boot - 3600)); else stale_hb=1; fi
printf '%s' "$stale_hb" > "$SB/state/heartbeat"
run_case "hung-alive" \
  SV_SENTINEL_CEIL_C=999 \
  SV_SENTINEL_STALE_SECS=60 \
  SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
  DRILL_UNIT_STATE=active
expect_actions 2 "force cool + stop the governor"
expect_log "heartbeat" "stale heartbeat named as the cause"

# 5. Fresh heartbeat -> must NOT trip (the counterpart guard).
printf '%s' "$now_boot" > "$SB/state/heartbeat"
run_case "heartbeat-fresh" \
  SV_SENTINEL_CEIL_C=999 \
  SV_SENTINEL_STALE_SECS=60 \
  SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
  DRILL_UNIT_STATE=active
expect_actions 0 "no action"

# 6. Resume grace: heartbeat looks stale (old content) AND the sentinel itself
#    was not scheduled for a long time -> must NOT trip (this is the suspend fix).
if [ "$now_boot" -gt 3600 ]; then stale_hb=$((now_boot - 3600)); else stale_hb=1; fi
if [ "$now_boot" -gt 600 ]; then old_run=$((now_boot - 600)); else old_run=1; fi
printf '%s' "$stale_hb" > "$SB/state/heartbeat"
printf '%s' "$old_run" > "$SB/state/last_run"
case_header "resume-grace (must not trip)"
: > "$DRILL_LOG"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_CEIL_C=999 SV_SENTINEL_STALE_SECS=60 SV_SENTINEL_GRACE_SECS=90 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" DRILL_UNIT_STATE=active \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero"
fi
expect_actions 0 "no action (grace)"

# 7. Cooldown: over-temperature twice in a row without clearing state -> one trip.
case_header "cooldown (second run suppressed)"
: > "$DRILL_LOG"
rm -f "$SB/state/last_trip" "$SB/state/streak" "$SB/state/last_run"
for _ in 1 2; do
  if ! env SV_SENTINEL_STATE="$SB/state" \
      SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
      SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 SV_SENTINEL_COOLDOWN_SECS=300 \
      SV_BIN="$BIN/sv" PATH="$BIN:$PATH" DRILL_UNIT_STATE=active \
      bash "$SENTINEL"; then
    fail "sentinel exited non-zero"
  fi
done
expect_actions 2 "exactly one trip across two rounds"

case_header "executor-dead (must start the executor, not trip)"
reset_case
printf '%s' "$now_boot" > "$SB/state/heartbeat"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=inactive DRILL_EXEC_UNIT="drill-executor.service" \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero"
fi
expect_actions 2 "reset-failed + start the executor"
# A start-limit-hit unit rejects a bare start, so reset-failed must come FIRST.
if [ "$(head -1 "$DRILL_LOG")" = "systemctl reset-failed drill-executor.service" ]; then
  ok "reset-failed before start"
else
  fail "reset-failed did not come before start"
fi

case_header "executor-dead-cooldown (must not start again)"
: > "$DRILL_LOG"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=inactive DRILL_EXEC_UNIT="drill-executor.service" \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero"
fi
expect_actions 0 "no second start inside the cooldown"

case_header "executor-crash-loop (activating/auto-restart must count as DEAD, 2026-11-04)"
reset_case
printf '%s' "$now_boot" > "$SB/state/heartbeat"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=activating DRILL_EXEC_SUB=auto-restart \
    DRILL_EXEC_UNIT="drill-executor.service" \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero"
fi
expect_actions 2 "reset-failed + start the executor"
expect_log "activating/auto-restart" "the crash loop is named"

case_header "executor-crash-loop + missing /proc/acpi/call (must name it, not start)"
: > "$DRILL_LOG"
: > "$DRILL_SENTINEL_LOG"
rm -f "$SB/state/executor_last_start" "$SB/state/executor_state"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_SENTINEL_ACPI_PROC="$SB/does-not-exist" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=activating DRILL_EXEC_SUB=auto-restart \
    DRILL_EXEC_UNIT="drill-executor.service" \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero"
fi
# TASKS r130 T224: nothing can start without the mailbox, so the old reset-failed+start is
# gone; the cause is named once instead.
expect_actions 0 "no reset-failed, no start without a mailbox"
expect_log "acpi_call not found" "the missing module is named"

case_header "trip with the executor ALIVE and a refused cool write (no direct _FSL write)"
reset_case
rm -f "$SB/state/streak"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active DRILL_EXEC_UNIT="drill-executor.service" \
    DRILL_SV_FAIL=1 SV_SENTINEL_SOCKET_WAIT_SECS=0 SV_SENTINEL_STOP_WAIT_SECS=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero"
fi
# TASKS S8 (round 26): an ACTIVE executor that will not answer gets ONE bounded restart and a
# retry; the direct _FSL write stays forbidden while the unit runs.
expect_actions 6 "stop + refused cool + reset-failed + restart + retry + bounded stop"
expect_log "one bounded restart" "the hung executor is restarted"
if grep -q "systemctl restart drill-executor.service" "$DRILL_LOG"; then
  ok "the restart went to the executor unit"
else
  fail "no bounded restart recorded"
fi
expect_log "still active after the bounded stop" "the second writer is still refused"

case_header "torn streak file (a corrupt counter must not abort the watchdog)"
reset_case
printf 'garbage' > "$SB/state/streak"
if env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=2 \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active \
    bash "$SENTINEL"; then
  ok "survived a corrupt streak file"
else
  fail "aborted on a corrupt streak file"
fi
expect_log "hot: .*streak 1/2" "the corrupt counter was reset to 0 and incremented"

case_header "planted symlink at a state file (must not write through it, TASKS S2)"
reset_case
: > "$SB/outside"
ln -s "$SB/outside" "$SB/state/streak"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero"
fi
expect_actions 2 "force cool + stop the governor"
if [ -s "$SB/outside" ]; then
  fail "the planted symlink target was written: $(cat "$SB/outside")"
else
  ok "symlink target stayed empty"
fi


# --- TASKS S2: the sentinel must still arm when `sv policy` cannot run ------------
run_case "policy CLI broken, mode=sv (must still arm)" \
  SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 DRILL_UNIT_STATE=active DRILL_SV_FAIL=1 \
  SV_SENTINEL_STOP_WAIT_SECS=1
# Round 26 S8: the cool attempt fails while the executor is ACTIVE, so the bounded restart
# path runs too (stop + refused cool + reset-failed + restart + retry).
expect_actions 6 "forced cool + stop + restart + retry + bounded stop (the watchdog outlives its own CLI)"
expect_log "minimal mode fallback -> armed" "the fallback is named"

printf 'system\n' > "$SB/mode"
run_case "policy CLI broken, mode=system (must stay dormant)" \
  SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 DRILL_UNIT_STATE=active DRILL_SV_FAIL=1
expect_actions 0 "no action: the firmware owns the fan"
expect_log "minimal mode fallback -> dormant" "the fallback is named"
printf 'sv\n' > "$SB/mode"

# --- TASKS S8 (round 26): a HUNG executor (active, socket silent, stale heartbeat) -----
# The selected path is one bounded restart + retry; the direct _FSL write stays forbidden
# while the unit runs, and no "second writer" wording is allowed to appear.
reset_case
printf '0' > "$SB/state/heartbeat"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_SOCKET_WAIT_SECS=0 \
    SV_SENTINEL_STOP_WAIT_SECS=1 \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_SV_FAIL=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (hung executor)"
fi
expect_log "governor heartbeat stale" "the stale heartbeat trips"
expect_log "one bounded restart" "the hung executor is restarted"
if grep -q "systemctl restart drill-executor.service" "$DRILL_LOG"; then
  ok "the bounded restart targets the executor unit"
else
  fail "no bounded restart recorded for the hung executor"
fi
if grep -q "second writer" "$DRILL_SENTINEL_LOG"; then
  fail "the hung path must not fall back to a second writer"
else
  ok "no second-writer path was taken"
fi

# --- TASKS S11 (round 27) + S2/S3 (round 28): restart + retry fail, stop succeeds ---
# The direct fallback must release `_FSL` AND pin the cool curve, in that order.
reset_case
printf '0' > "$SB/state/heartbeat"
rm -f "$SB/state/exec-stopped" "$SB/acpi-call" "$SB/acpi-trace"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_SOCKET_WAIT_SECS=1 \
    SV_SENTINEL_ACPI_CALL="$SB/acpi-call" \
    SV_SENTINEL_ACPI_TRACE="$SB/acpi-trace" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_SV_FAIL=1 \
    DRILL_EXEC_STOPPED="$SB/state/exec-stopped" \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (fallback path)"
fi
expect_log "stopping drill-executor.service for a direct release" "the fallback stops the executor"
expect_log "released the fan directly" "the direct _FSL release happened"
expect_log "pinned the cool curve directly" "the cool curve was pinned after the release"
if grep -q "_FSL 0" "$SB/acpi-trace" 2>/dev/null; then
  ok "the direct _FSL write reached the mailbox"
else
  fail "the direct _FSL write did not happen"
fi
if grep -q "EC88 0xB5 0x79 0x00 0x00" "$SB/acpi-trace" 2>/dev/null; then
  ok "the direct cool-curve write reached the mailbox"
else
  fail "the direct cool-curve write did not happen"
fi
# Order matters: releasing `_FSL` first is what lets the EC accept `0x79`.
if [ "$(sed -n 1p "$SB/acpi-trace")" = '\_SB.PC00.LPCB.EC0.TFN1._FSL 0' ] \
   && [ "$(sed -n 2p "$SB/acpi-trace")" = '\_SB.PC00.LPCB.EC0.EC88 0xB5 0x79 0x00 0x00' ]; then
  ok "release came before the cool curve"
else
  fail "the direct writes were not release-then-cool"
fi

# --- TASKS S3 (round 28) + S1 (round 29): a stop that needs 6 s still lands inside a 10 s
# budget (sv-hw.service's own TimeoutStopSec is 10 s, so this is the realistic worst case) ---
reset_case
printf '0' > "$SB/state/heartbeat"
rm -f "$SB/state/exec-stopped" "$SB/acpi-call" "$SB/acpi-trace"
started=$(date +%s)
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_SOCKET_WAIT_SECS=1 \
    SV_SENTINEL_STOP_WAIT_SECS=10 \
    SV_SENTINEL_ACPI_CALL="$SB/acpi-call" \
    SV_SENTINEL_ACPI_TRACE="$SB/acpi-trace" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_SV_FAIL=1 \
    DRILL_EXEC_STOPPED="$SB/state/exec-stopped" \
    DRILL_STOP_DELAY=6 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (slow stop)"
fi
elapsed=$(( $(date +%s) - started ))
if [ "$elapsed" -le 10 ]; then
  ok "a 6 s stop still finished inside the 10 s budget (${elapsed}s)"
else
  fail "the slow stop took ${elapsed}s, past the 10 s budget"
fi
expect_log "released the fan directly" "a slow stop still reaches the direct release"

# --- TASKS S3 (round 28): a unit that NEVER stops -> bounded give-up, no direct write ----
reset_case
printf '0' > "$SB/state/heartbeat"
rm -f "$SB/state/exec-stopped" "$SB/acpi-call" "$SB/acpi-trace"
started=$(date +%s)
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_SOCKET_WAIT_SECS=1 \
    SV_SENTINEL_STOP_WAIT_SECS=3 \
    SV_SENTINEL_ACPI_CALL="$SB/acpi-call" \
    SV_SENTINEL_ACPI_TRACE="$SB/acpi-trace" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_SV_FAIL=1 \
    DRILL_EXEC_STOPPED="$SB/state/exec-stopped" \
    DRILL_STOP_NEVER=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (never-stopping unit)"
fi
elapsed=$(( $(date +%s) - started ))
expect_log "still active after the bounded stop (3s); NOT writing the EC directly" "the give-up is named"
if [ -s "$SB/acpi-trace" ]; then
  fail "the direct write happened while the executor was still active"
else
  ok "no direct write while the unit stayed active"
fi
if [ "$elapsed" -le 6 ]; then
  ok "the give-up stayed bounded (${elapsed}s for a 3 s budget)"
else
  fail "the give-up took ${elapsed}s, past STOP_WAIT_SECS"
fi

# --- TASKS S1 (round 29): a direct write that did not land is retried on a later tick ---
# Tick 1: trip, executor already inactive, mailbox unreachable -> the release stays pending.
reset_case
printf '0' > "$SB/state/heartbeat"
rm -f "$SB/acpi-call" "$SB/acpi-trace" "$SB/state/direct_pending"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
    SV_SENTINEL_ACPI_CALL="$SB/no-such-dir/call" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=inactive \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_SV_FAIL=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (pending direct write)"
fi
expect_log "a direct retry stays pending" "the failed direct write is remembered"
if [ -f "$SB/state/direct_pending" ]; then
  ok "the pending marker survived the failed tick"
else
  fail "no pending marker after a failed direct write"
fi

# Tick 2: no trigger at all (cool machine, fresh heartbeat); the pending retry must finish.
: > "$DRILL_LOG"
: > "$DRILL_SENTINEL_LOG"
printf '%s' "$now_boot" > "$SB/state/heartbeat"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_ACPI_CALL="$SB/acpi-call" \
    SV_SENTINEL_ACPI_TRACE="$SB/acpi-trace" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=inactive \
    DRILL_EXEC_UNIT="drill-executor.service" \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (pending retry)"
fi
expect_log "retrying the direct fail-safe write" "the later tick retries"
expect_log "released the fan directly" "the retry lands the release"
expect_log "pinned the cool curve directly" "the retry lands the cool curve"
if [ -e "$SB/state/direct_pending" ]; then
  fail "the pending marker was not cleared after a successful retry"
else
  ok "the pending marker is cleared after the retry"
fi
if grep -q "_FSL 0" "$SB/acpi-trace" && grep -q "EC88 0xB5 0x79 0x00 0x00" "$SB/acpi-trace"; then
  ok "the retry wrote release + cool"
else
  fail "the retry did not write both commands"
fi

# --- TASKS S7 (F8): "active/running" is not the same as "working" -----------------------
# A wedged executor keeps the unit up and the socket silent: `is-active` says fine, the
# governor retries forever, and the fan sits at the last duty. The probe is read-only and
# needs THREE consecutive failures (~60 s) before ONE bounded restart -- and it is never a
# thermal trip.
reset_case
printf '%s' "$now_boot" > "$SB/state/heartbeat"
probe_env=(SV_SENTINEL_CEIL_C=999 SV_SENTINEL_STALE_SECS=60
           SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat"
           DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active DRILL_EXEC_SUB=running)

run_tick "executor-wedged-1" "${probe_env[@]}" DRILL_STATUS_FAIL=1
expect_actions 0 "one failed probe restarts nothing"
expect_log "active but not answering" "the first failed probe is named once"
probes=$(cat "$SB/state/executor_probe_fails" 2>/dev/null || echo missing)
if [ "$probes" = 1 ]; then ok "the failure counter is 1"; else fail "counter is $probes, expected 1"; fi
# The same log line must not repeat every tick.
run_tick "executor-wedged-2" "${probe_env[@]}" DRILL_STATUS_FAIL=1
if [ "$(grep -c 'active but not answering' "$DRILL_SENTINEL_LOG")" -eq 1 ]; then
  ok "the failure log stays deduplicated"
else
  fail "the failure log repeated"
fi
run_tick "executor-wedged-3" "${probe_env[@]}" DRILL_STATUS_FAIL=1
expect_actions 2 "reset-failed + exactly one restart"
expect_log "restarting it once" "the restart is named"
expect_log "still does not answer after the bounded restart" "the post-restart probe is reported"
if [ "$(grep -c 'systemctl restart sv-hw.service' "$DRILL_LOG")" -eq 1 ]; then
  ok "exactly one restart"
else
  fail "expected exactly one restart"
fi
if [ "$(cat "$SB/state/executor_probe_fails" 2>/dev/null || echo x)" = 0 ]; then
  ok "the counter reset after the restart"
else
  fail "the counter did not reset after the restart"
fi

# 19. Still failing after the restart: the cooldown bounds the rate, no storm, no trip.
: > "$DRILL_LOG"
: > "$DRILL_SENTINEL_LOG"
for n in 1 2 3; do run_tick "still-wedged-$n" "${probe_env[@]}" DRILL_STATUS_FAIL=1; done
expect_actions 0 "no second restart inside the cooldown"
expect_log "restart cooldown active" "the cooldown block is named once"
if grep -q "systemctl stop" "$DRILL_LOG"; then
  fail "a probe failure must never trip the governor"
else
  ok "a probe failure is not a thermal trip"
fi

# 20. A successful probe clears the count and restarts nothing.
: > "$DRILL_LOG"
: > "$DRILL_SENTINEL_LOG"
printf '2' > "$SB/state/executor_probe_fails"
run_tick "wedged-recovered" "${probe_env[@]}"
expect_actions 0 "a successful probe restarts nothing"
expect_log "answers again" "recovery is logged"
if [ "$(cat "$SB/state/executor_probe_fails" 2>/dev/null || echo x)" = 0 ]; then
  ok "the counter cleared on recovery"
else
  fail "the counter did not clear on recovery"
fi

# 21. TASKS r118 T198: the governor STOP times out (124) and the unit stays active. The trip
# must say so, must NOT consume the cooldown, and the NEXT tick must retry.
run_case "governor-stop-timeout" \
  SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
  DRILL_GOV_STOP_FAIL=124 DRILL_UNIT_STATE=active
expect_log "did not return success" "the failed stop is named"
expect_log "STILL ACTIVE" "the still-active governor is named"
expect_log "TRIP INCOMPLETE" "the trip is reported incomplete"
expect_no_stamp "a stop that did not land"
: > "$DRILL_LOG"
run_tick "governor-stop-retry" \
  SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 DRILL_UNIT_STATE=inactive
expect_stamp "the retry after the stop landed"
expect_actions 2 "the retry still stops and cools"

# 22. TASKS r118 T198: the governor stops, but no cool write lands (the socket refuses and the
# direct write cannot reach the mailbox). No `last_trip`, an ERROR, and the next tick retries.
run_case "cool-never-lands" \
  SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 DRILL_UNIT_STATE=inactive \
  DRILL_EXEC_STATE=inactive DRILL_COOL_FAIL=1 \
  SV_SENTINEL_ACPI_CALL="$SB/no-such-dir/call"
expect_log "TRIP INCOMPLETE" "the incomplete trip is named"
expect_log "cannot reach" "the failed direct write is named"
expect_no_stamp "a cool write that never landed"
run_tick "cool-retry" \
  SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 DRILL_UNIT_STATE=inactive
expect_stamp "the retry after cool landed"
expect_log "forced cool via" "the retry wrote cool through sv"

# --- TASKS r135 T232: the incomplete-trip alert backs off; the ACTION does not ----------
case_header "incomplete trip: one alert in 3 ticks, backoff reminder, then recovery"
reset_case
rm -f "$SB/state/streak" "$SB/state/gov_stopped"
for tick in 1 2 3; do
  : > "$DRILL_LOG"
  : > "$DRILL_SENTINEL_LOG"
  if ! env SV_SENTINEL_STATE="$SB/state" \
      SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
      SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
      SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
      SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
      DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
      DRILL_EXEC_UNIT="drill-executor.service" DRILL_COOL_FAIL=1 \
      SV_SENTINEL_SOCKET_WAIT_SECS=0 SV_SENTINEL_STOP_WAIT_SECS=1 \
      bash "$SENTINEL"; then
    fail "sentinel exited non-zero (incomplete tick $tick)"
  fi
  cp "$DRILL_SENTINEL_LOG" "$SB/state/sentinel-tick$tick.log"
done
cat "$SB/state/sentinel-tick1.log" "$SB/state/sentinel-tick2.log" \
    "$SB/state/sentinel-tick3.log" > "$SB/state/sentinel-all.log"
if [ "$(grep -c 'TRIP INCOMPLETE' "$SB/state/sentinel-all.log")" -eq 1 ]; then
  ok "three incomplete ticks produced ONE alert"
else
  fail "expected one TRIP INCOMPLETE, got $(grep -c 'TRIP INCOMPLETE' "$SB/state/sentinel-all.log")"
  sed 's/^/     /' "$SB/state/sentinel-all.log" >&2
fi
if grep -q '^n=3$' "$SB/state/trip_incomplete" 2>/dev/null \
   && grep -q '^logs=1$' "$SB/state/trip_incomplete" 2>/dev/null; then
  ok "the state file counts 3 attempts and 1 alert"
else
  fail "unexpected trip_incomplete state: $(cat "$SB/state/trip_incomplete" 2>/dev/null)"
fi
if grep -q "fan-profile cool" "$DRILL_LOG"; then
  ok "the LAST tick still attempted the cool write (actions never back off)"
else
  fail "the last tick did not attempt a cool write"
fi
# TASKS r136 T234: only the FIRST tick may carry the normal chatter (`hot:` and the trip
# preamble happen before the first attempt can know it will be incomplete); the post-trip
# line and the governor note are already silenced on that same tick.
for needle in "hot:" "TRIP: sustained" "forcing cool failed"; do
  if [ "$(grep -c -- "$needle" "$SB/state/sentinel-all.log")" -eq 1 ]; then
    ok "\"$needle\" appears once (first tick only)"
  else
    fail "\"$needle\" appeared $(grep -c -- "$needle" "$SB/state/sentinel-all.log") times in 3 ticks"
  fi
done
for needle in "did not complete" "note: drill-governor.service is inactive"; do
  if grep -q -- "$needle" "$SB/state/sentinel-all.log"; then
    fail "\"$needle\" printed during the incomplete trip"
  else
    ok "\"$needle\" stayed silent"
  fi
done
for tick in 2 3; do
  bad=$(grep -cE 'hot:|TRIP:|forcing cool failed|did not complete|note: .*is inactive' \
        "$SB/state/sentinel-tick$tick.log" || true)
  if [ "$bad" -eq 0 ]; then
    ok "tick $tick stayed silent (no hot/preamble/WARN/note)"
  else
    fail "tick $tick printed $bad per-tick line(s): $(cat "$SB/state/sentinel-tick$tick.log")"
  fi
done

now=$(date +%s)
sed -i "s/^last_log=.*/last_log=$((now - 600))/" "$SB/state/trip_incomplete"
: > "$DRILL_LOG"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_COOL_FAIL=1 \
    SV_SENTINEL_SOCKET_WAIT_SECS=0 SV_SENTINEL_STOP_WAIT_SECS=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (backoff tick)"
fi
if [ "$(grep -c 'still incomplete' "$DRILL_SENTINEL_LOG")" -eq 1 ] \
   && grep -q 'next reminder in 300s' "$DRILL_SENTINEL_LOG"; then
  ok "an aged last_log produced exactly one reminder (next in 300s)"
else
  fail "no backoff reminder: $(tail -3 "$DRILL_SENTINEL_LOG")"
fi

: > "$DRILL_LOG"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" \
    SV_SENTINEL_SOCKET_WAIT_SECS=0 SV_SENTINEL_STOP_WAIT_SECS=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (recovery tick)"
fi
if [ "$(grep -c 'TRIP RECOVERED' "$DRILL_SENTINEL_LOG")" -eq 1 ] \
   && [ ! -e "$SB/state/trip_incomplete" ]; then
  ok "the landed retry logged one TRIP RECOVERED and removed the state file"
else
  fail "no recovery: $(tail -3 "$DRILL_SENTINEL_LOG")"
fi
expect_stamp "the recovered trip consumed the cooldown"

case_header "incomplete trip cleared when the temperature falls below the line"
reset_case
now=$(date +%s)
printf 'sig=cool refused\nn=2\nfirst=%s\nlast_log=%s\nlogs=1\n' "$now" "$now" \
  > "$SB/state/trip_incomplete"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (cool machine)"
fi
if [ "$(grep -c 'TRIP RECOVERED' "$DRILL_SENTINEL_LOG")" -eq 1 ] \
   && [ ! -e "$SB/state/trip_incomplete" ]; then
  ok "a cool machine logs one TRIP RECOVERED and clears the state"
else
  fail "the temperature-fall recovery did not happen"
fi

case_header "incomplete reason change: a NEW full alert, not a backoff reminder"
reset_case
rm -f "$SB/state/streak" "$SB/state/gov_stopped"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_COOL_FAIL=1 \
    SV_SENTINEL_SOCKET_WAIT_SECS=0 SV_SENTINEL_STOP_WAIT_SECS=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (refused tick)"
fi
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
    SV_SENTINEL_ACPI_PROC="$SB/does-not-exist" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_COOL_FAIL=1 \
    SV_SENTINEL_SOCKET_WAIT_SECS=0 SV_SENTINEL_STOP_WAIT_SECS=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (no-writer tick)"
fi
if [ "$(grep -c 'TRIP INCOMPLETE' "$DRILL_SENTINEL_LOG")" -eq 2 ]; then
  ok "the changed reason logged a second FULL alert"
else
  fail "expected two full alerts, got $(grep -c 'TRIP INCOMPLETE' "$DRILL_SENTINEL_LOG")"
fi
if grep -q "no EC writer (acpi_call not found)" "$DRILL_SENTINEL_LOG"; then
  ok "the new reason names the missing EC writer"
else
  fail "the no-writer reason is missing: $(tail -2 "$DRILL_SENTINEL_LOG")"
fi
if grep -q "still incomplete" "$DRILL_SENTINEL_LOG"; then
  fail "a changed reason was reported as a backoff reminder"
else
  ok "the changed reason was a FULL alert, not a reminder"
fi
if [ "$(grep -c "TRIP: sustained" "$DRILL_SENTINEL_LOG")" -eq 1 ]; then
  ok "the second tick's preamble stayed silent"
else
  fail "the trip preamble printed on the changed-reason tick"
fi

case_header "no mailbox: no direct writes, no per-tick chatter, cool still tried"
reset_case
rm -f "$SB/state/streak" "$SB/state/gov_stopped" "$SB/acpi-call" "$SB/acpi-trace"
: > "$SB/acpi-trace"
: > "$SB/state/sentinel-all.log"
for tick in 1 2 3; do
  : > "$DRILL_LOG"
  : > "$DRILL_SENTINEL_LOG"
  if ! env SV_SENTINEL_STATE="$SB/state" \
      SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
      SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
      SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
      SV_SENTINEL_ACPI_PROC="$SB/does-not-exist" \
      SV_SENTINEL_ACPI_CALL="$SB/acpi-call" \
      SV_SENTINEL_ACPI_TRACE="$SB/acpi-trace" \
      SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
      DRILL_UNIT_STATE=active DRILL_EXEC_STATE=inactive \
      DRILL_EXEC_UNIT="drill-executor.service" DRILL_COOL_FAIL=1 \
      SV_SENTINEL_SOCKET_WAIT_SECS=0 SV_SENTINEL_STOP_WAIT_SECS=1 \
      bash "$SENTINEL"; then
    fail "sentinel exited non-zero (no-mailbox tick $tick)"
  fi
  cp "$DRILL_SENTINEL_LOG" "$SB/state/sentinel-tick$tick.log"
  cat "$DRILL_SENTINEL_LOG" >> "$SB/state/sentinel-all.log"
  if grep -q "fan-profile cool" "$DRILL_LOG"; then
    ok "tick $tick still attempted sv fan-profile cool"
  else
    fail "tick $tick skipped the cool attempt"
  fi
done
if [ "$(grep -c 'TRIP INCOMPLETE' "$SB/state/sentinel-all.log")" -eq 1 ]; then
  ok "three no-mailbox ticks produced ONE TRIP alert"
else
  fail "expected one TRIP alert, got $(grep -c 'TRIP INCOMPLETE' "$SB/state/sentinel-all.log")"
fi
for tick in 2 3; do
  bad=$(grep -cE 'hot:|TRIP:|forcing cool failed|did not complete|note: .*is inactive' \
        "$SB/state/sentinel-tick$tick.log" || true)
  if [ "$bad" -eq 0 ]; then
    ok "tick $tick stayed silent (no hot/preamble/WARN/note)"
  else
    fail "tick $tick printed $bad per-tick line(s): $(cat "$SB/state/sentinel-tick$tick.log")"
  fi
done
if grep -q "hot:" "$SB/state/sentinel-tick1.log"; then
  ok "the FIRST tick kept the normal hot line"
else
  fail "the first tick lost its normal hot line"
fi
if [ -s "$SB/acpi-trace" ] || [ -e "$SB/acpi-call" ]; then
  fail "a direct mailbox write was attempted without a mailbox"
else
  ok "no direct mailbox write was attempted"
fi
if grep -q "no EC writer (acpi_call not found)" "$SB/state/sentinel-all.log"; then
  ok "the incomplete reason names the missing EC writer"
else
  fail "no 'no EC writer' reason"
fi
if grep -q "fan-profile cool" "$DRILL_LOG"; then
  ok "the last tick still tried sv fan-profile cool"
else
  fail "the cool attempt was skipped too"
fi
# TASKS r136 T234: an ACTIVE executor must not get a bounded restart without a mailbox.
: > "$DRILL_LOG"
if ! env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 \
    SV_SENTINEL_ACPI_PROC="$SB/does-not-exist" \
    SV_SENTINEL_ACPI_CALL="$SB/acpi-call" \
    SV_SENTINEL_ACPI_TRACE="$SB/acpi-trace" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=active \
    DRILL_EXEC_UNIT="drill-executor.service" DRILL_COOL_FAIL=1 \
    SV_SENTINEL_SOCKET_WAIT_SECS=0 SV_SENTINEL_STOP_WAIT_SECS=1 \
    bash "$SENTINEL"; then
  fail "sentinel exited non-zero (active executor, no mailbox)"
fi
if grep -qE "reset-failed drill-executor|systemctl restart drill-executor|systemctl stop drill-executor" "$DRILL_LOG"; then
  fail "a bounded restart/stop ran although no mailbox exists"
  sed 's/^/     /' "$DRILL_LOG" >&2
else
  ok "no executor restart/stop without a mailbox"
fi
if ! grep -q "fan-profile cool" "$DRILL_LOG"; then
  fail "the active-executor tick skipped the cool attempt"
fi

# TASKS r66 T75: every policy read carried the sentinel's OWN config path (the sentinel used
# to read /etc/sv.conf no matter what `SV_SENTINEL_GOVERNOR_CONF` said).
if grep -q -- "policy --config $DRILL_CONFIG policy --kv" "$DRILL_POLICY_LOG"; then
  ok "the policy read passes --config"
else
  fail "the policy read does not pass --config"
  sed 's/^/     policy: /' "$DRILL_POLICY_LOG" >&2 || true
fi

echo
if [ "$FAILS" -ne 0 ]; then
  echo "SENTINEL DRILL FAILED ($FAILS failure(s)); sandbox: $SB" >&2
  exit 1
fi
echo "SENTINEL DRILL OK ($CASES cases); sandbox: $SB"
