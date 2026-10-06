#!/usr/bin/env bash
# Isolated sentinel drill (does NOT touch production nagi.service).
#
# Sandbox stubs `nagi` and `systemctl` so the sentinel's fail-safe actions are
# recorded, never executed against the real unit. Cases:
#   1. over-temperature        -> must force cool + stop
#   2. governor failed         -> must force cool + stop
#   3. healthy governor        -> must do NOTHING (false-positive regression)
#   4. hung-but-alive (stale heartbeat) -> must force cool + stop
#   5. fresh heartbeat         -> must do NOTHING
#   6. cooldown                -> a second trip within COOLDOWN is suppressed
set -euo pipefail

SB="$(mktemp -d /tmp/opencode/sentinel-drill.XXXXXX)"
BIN="$SB/bin"
mkdir -p "$BIN" "$SB/state"

cat > "$BIN/nagi" <<'EOF'
#!/usr/bin/env bash
echo "nagi $*" >> "$DRILL_LOG"
EOF
cat > "$BIN/systemctl" <<'EOF'
#!/usr/bin/env bash
# `systemctl is-active <unit>` answers per the case; start/stop are recorded.
if [ "$1" = "is-active" ]; then echo "${DRILL_UNIT_STATE:-active}"; exit 0; fi
echo "systemctl $*" >> "$DRILL_LOG"
EOF
chmod +x "$BIN"/*

export DRILL_LOG="$SB/drill.log"

run_case() {
  local name="$1"; shift
  : > "$DRILL_LOG"
  rm -f "$SB/state/last_trip" "$SB/state/streak" "$SB/state/last_run"   # no bleed between cases
  echo "== case: $name"
  env "$@" \
    NAGI_SENTINEL_STATE="$SB/state" \
    NAGI_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    NAGI_BIN="$BIN/nagi" \
    PATH="$BIN:$PATH" \
    bash /root/sv1/nagi/sentinel/nagi-sentinel.sh
  local n
  n=$(wc -l < "$DRILL_LOG")
  echo "   actions recorded: $n"
  sed 's/^/     /' "$DRILL_LOG" || true
}

now_boot=$(awk '{print int($1)}' /proc/uptime)

# 1. Over-temperature: real sysfs trips with ceiling 0.
run_case "over-temperature" NAGI_SENTINEL_CEIL_C=0 NAGI_SENTINEL_STREAK=1 DRILL_UNIT_STATE=active
# 2. Governor failed (unit state drives the liveness check).
run_case "governor-failed" NAGI_SENTINEL_CEIL_C=999 DRILL_UNIT_STATE=failed
# 3. Healthy governor, cool machine -> no action (regression guard).
run_case "healthy" NAGI_SENTINEL_CEIL_C=999 DRILL_UNIT_STATE=active

# 4. Hung-but-alive: unit active, heartbeat CONTENT (boottime) is old, and the
#    sentinel itself has been running normally (fresh last_run).
printf '%s' "$((now_boot - 3600))" > "$SB/state/heartbeat"
run_case "hung-alive" \
  NAGI_SENTINEL_CEIL_C=999 \
  NAGI_SENTINEL_STALE_SECS=60 \
  NAGI_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
  DRILL_UNIT_STATE=active

# 5. Fresh heartbeat -> must NOT trip (the counterpart guard).
printf '%s' "$now_boot" > "$SB/state/heartbeat"
run_case "heartbeat-fresh" \
  NAGI_SENTINEL_CEIL_C=999 \
  NAGI_SENTINEL_STALE_SECS=60 \
  NAGI_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
  DRILL_UNIT_STATE=active

# 6. Resume grace: heartbeat looks stale (old content) AND the sentinel itself
#    was not scheduled for a long time -> must NOT trip (this is the suspend fix).
printf '%s' "$((now_boot - 3600))" > "$SB/state/heartbeat"
printf '%s' "$((now_boot - 7200))" > "$SB/state/last_run"
echo "== case: resume-grace (must not trip)"
: > "$DRILL_LOG"
env NAGI_SENTINEL_STATE="$SB/state" \
    NAGI_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
    NAGI_SENTINEL_CEIL_C=999 NAGI_SENTINEL_STALE_SECS=60 NAGI_SENTINEL_GRACE_SECS=90 \
    NAGI_SENTINEL_HEARTBEAT="$SB/state/heartbeat" \
    NAGI_BIN="$BIN/nagi" PATH="$BIN:$PATH" DRILL_UNIT_STATE=active \
    bash /root/sv1/nagi/sentinel/nagi-sentinel.sh
echo "   actions recorded: $(wc -l < "$DRILL_LOG") (expected 0)"
sed 's/^/     /' "$DRILL_LOG" || true

# 7. Cooldown: over-temperature twice in a row without clearing state -> one trip.
echo "== case: cooldown (second run suppressed)"
: > "$DRILL_LOG"
rm -f "$SB/state/last_trip" "$SB/state/streak" "$SB/state/last_run"
for i in 1 2; do
  env NAGI_SENTINEL_STATE="$SB/state" \
      NAGI_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
      NAGI_SENTINEL_CEIL_C=0 NAGI_SENTINEL_STREAK=1 NAGI_SENTINEL_COOLDOWN_SECS=300 \
      NAGI_BIN="$BIN/nagi" PATH="$BIN:$PATH" DRILL_UNIT_STATE=active \
      bash /root/sv1/nagi/sentinel/nagi-sentinel.sh
done
n=$(wc -l < "$DRILL_LOG")
echo "   actions recorded: $n (expected 2: one trip only)"
sed 's/^/     /' "$DRILL_LOG" || true

echo
echo "sandbox: $SB"
