#!/usr/bin/env bash
# Isolated sentinel drill (does NOT touch production sv.service).
#
# Sandbox stubs `sv` and `systemctl` so the sentinel's fail-safe actions are
# recorded, never executed against the real unit. Cases:
#   1. over-temperature        -> must force cool + stop
#   2. governor failed         -> must force cool + stop
#   3. healthy governor        -> must do NOTHING (false-positive regression)
#   4. hung-but-alive (stale heartbeat) -> must force cool + stop
#   5. fresh heartbeat         -> must do NOTHING
#   6. resume grace            -> must do NOTHING
#   7. cooldown                -> a second trip within COOLDOWN is suppressed
#   8. executor dead           -> must start it, not trip
#   9. executor cooldown       -> second start suppressed
#  10. executor crash loop     -> activating/auto-restart counts as dead (2026-11-04)
#  11. crash loop + no acpi_call -> the journal must NAME the missing module
set -euo pipefail

SB="$(mktemp -d /tmp/opencode/sentinel-drill.XXXXXX)"
BIN="$SB/bin"
mkdir -p "$BIN" "$SB/state"

cat > "$BIN/sv" <<'EOF'
#!/usr/bin/env bash
echo "sv $*" >> "$DRILL_LOG"
EOF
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
  case "$2" in
    "${DRILL_EXEC_UNIT:-sv-hw.service}") echo "${DRILL_EXEC_STATE:-active}"; exit 0;;
    *) echo "${DRILL_UNIT_STATE:-active}"; exit 0;;
  esac
fi
echo "systemctl $*" >> "$DRILL_LOG"
EOF
chmod +x "$BIN"/*

export DRILL_LOG="$SB/drill.log"
export DRILL_SENTINEL_LOG="$SB/sentinel.log"

run_case() {
  local name="$1"; shift
  : > "$DRILL_LOG"
  rm -f "$SB/state/last_trip" "$SB/state/streak" "$SB/state/last_run"   # no bleed between cases
  echo "== case: $name"
  env "$@" \
    SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_BIN="$BIN/sv" \
    PATH="$BIN:$PATH" \
    bash /root/sv1/sv/sentinel/sv-sentinel.sh
  local n
  n=$(wc -l < "$DRILL_LOG")
  echo "   actions recorded: $n"
  sed 's/^/     /' "$DRILL_LOG" || true
}

now_boot=$(awk '{print int($1)}' /proc/uptime)

# 1. Over-temperature: real sysfs trips with ceiling 0.
run_case "over-temperature" SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 DRILL_UNIT_STATE=active
# 2. Governor failed (unit state drives the liveness check).
run_case "governor-failed" SV_SENTINEL_CEIL_C=999 DRILL_UNIT_STATE=failed
# 3. Healthy governor, cool machine -> no action (regression guard).
run_case "healthy" SV_SENTINEL_CEIL_C=999 DRILL_UNIT_STATE=active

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

# 5. Fresh heartbeat -> must NOT trip (the counterpart guard).
printf '%s' "$now_boot" > "$SB/state/heartbeat"
run_case "heartbeat-fresh" \
  SV_SENTINEL_CEIL_C=999 \
  SV_SENTINEL_STALE_SECS=60 \
  SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
  DRILL_UNIT_STATE=active

# 6. Resume grace: heartbeat looks stale (old content) AND the sentinel itself
#    was not scheduled for a long time -> must NOT trip (this is the suspend fix).
if [ "$now_boot" -gt 3600 ]; then stale_hb=$((now_boot - 3600)); else stale_hb=1; fi
if [ "$now_boot" -gt 600 ]; then old_run=$((now_boot - 600)); else old_run=1; fi
printf '%s' "$stale_hb" > "$SB/state/heartbeat"
printf '%s' "$old_run" > "$SB/state/last_run"
echo "== case: resume-grace (must not trip)"
: > "$DRILL_LOG"
env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_CEIL_C=999 SV_SENTINEL_STALE_SECS=60 SV_SENTINEL_GRACE_SECS=90 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" DRILL_UNIT_STATE=active \
    bash /root/sv1/sv/sentinel/sv-sentinel.sh
echo "   actions recorded: $(wc -l < "$DRILL_LOG") (expected 0)"
sed 's/^/     /' "$DRILL_LOG" || true

# 7. Cooldown: over-temperature twice in a row without clearing state -> one trip.
echo "== case: cooldown (second run suppressed)"
: > "$DRILL_LOG"
rm -f "$SB/state/last_trip" "$SB/state/streak" "$SB/state/last_run"
for i in 1 2; do
  env SV_SENTINEL_STATE="$SB/state" \
      SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
      SV_SENTINEL_CEIL_C=0 SV_SENTINEL_STREAK=1 SV_SENTINEL_COOLDOWN_SECS=300 \
      SV_BIN="$BIN/sv" PATH="$BIN:$PATH" DRILL_UNIT_STATE=active \
      bash /root/sv1/sv/sentinel/sv-sentinel.sh
done
n=$(wc -l < "$DRILL_LOG")
echo "   actions recorded: $n (expected 2: one trip only)"
sed 's/^/     /' "$DRILL_LOG" || true

echo
echo "== case: executor-dead (must start the executor, not trip)"
: > "$DRILL_LOG"
rm -f "$SB/state/last_trip" "$SB/state/streak" "$SB/state/last_run" "$SB/state/executor_last_start"
printf '%s' "$now_boot" > "$SB/state/heartbeat"
env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=inactive DRILL_EXEC_UNIT="drill-executor.service" \
    bash /root/sv1/sv/sentinel/sv-sentinel.sh
echo "   actions recorded: $(wc -l < "$DRILL_LOG") (expected 2: reset-failed + start)"
sed 's/^/     /' "$DRILL_LOG" || true
# A start-limit-hit unit rejects a bare start, so reset-failed must come FIRST.
if [ "$(head -1 "$DRILL_LOG")" = "systemctl reset-failed drill-executor.service" ]; then
  echo "   reset-failed before start: yes"
else
  echo "   reset-failed before start: NO (FAIL)"
fi

echo "== case: executor-dead-cooldown (must not start again)"
: > "$DRILL_LOG"
env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=inactive DRILL_EXEC_UNIT="drill-executor.service" \
    bash /root/sv1/sv/sentinel/sv-sentinel.sh
echo "   actions recorded: $(wc -l < "$DRILL_LOG") (expected 0)"
sed 's/^/     /' "$DRILL_LOG" || true

echo
echo "== case: executor-crash-loop (activating/auto-restart must count as DEAD, 2026-11-04)"
: > "$DRILL_LOG"
: > "$DRILL_SENTINEL_LOG"
rm -f "$SB/state/last_trip" "$SB/state/streak" "$SB/state/last_run" \
      "$SB/state/executor_last_start" "$SB/state/executor_state"
printf '%s' "$now_boot" > "$SB/state/heartbeat"
env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=activating DRILL_EXEC_SUB=auto-restart \
    DRILL_EXEC_UNIT="drill-executor.service" \
    bash /root/sv1/sv/sentinel/sv-sentinel.sh
echo "   actions recorded: $(wc -l < "$DRILL_LOG") (expected 2: reset-failed + start)"
sed 's/^/     /' "$DRILL_LOG" || true
sed 's/^/     sentinel: /' "$DRILL_SENTINEL_LOG" || true

echo "== case: executor-crash-loop + missing /proc/acpi/call (must name the cause)"
: > "$DRILL_LOG"
: > "$DRILL_SENTINEL_LOG"
rm -f "$SB/state/executor_last_start" "$SB/state/executor_state"
env SV_SENTINEL_STATE="$SB/state" \
    SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
    SV_SENTINEL_CEIL_C=999 \
    SV_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    SV_SENTINEL_ACPI_PROC="$SB/does-not-exist" \
    SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
    DRILL_UNIT_STATE=active DRILL_EXEC_STATE=activating DRILL_EXEC_SUB=auto-restart \
    DRILL_EXEC_UNIT="drill-executor.service" \
    bash /root/sv1/sv/sentinel/sv-sentinel.sh
echo "   actions recorded: $(wc -l < "$DRILL_LOG") (expected 2: reset-failed + start)"
sed 's/^/     /' "$DRILL_LOG" || true
grep -q "acpi_call is not loaded" "$DRILL_SENTINEL_LOG" \
  && echo "   cause named: yes" || echo "   cause named: NO (FAIL)"
sed 's/^/     sentinel: /' "$DRILL_SENTINEL_LOG" || true

echo
echo "sandbox: $SB"
