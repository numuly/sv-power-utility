#!/usr/bin/env bash
# Isolated drill for TASKS r130 T224: the sentinel must NOT try to start the executor when
# there is no acpi_call mailbox at all (nothing could start), and must resume the normal
# start path the moment the mailbox is back.
#
# Stubs `sv`/`systemctl`/`logger`, so the production units are never touched. The ACPI
# mailbox is a plain file in the sandbox; `SV_SENTINEL_ACPI_PROC` is what the watchdog reads.
#
# Cases (counted as they run):
#   1. mailbox absent + executor failed -> 3 ticks, ZERO systemctl start/reset-failed, one log
#   2. mailbox present + executor failed -> the existing reset-failed + start
#   3. mailbox absent -> present -> the very next tick starts it (no cooldown consumed)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SENTINEL="$ROOT/sentinel/sv-sentinel.sh"
SB="$(mktemp -d /tmp/opencode/sentinel-no-acpi.XXXXXX)"
BIN="$SB/bin"
STATE="$SB/state"
MAILBOX="$SB/acpi-call"
mkdir -p "$BIN" "$STATE"

FAILS=0
CASES=0
fail() { printf '   FAIL: %s\n' "$*" >&2; FAILS=$((FAILS + 1)); }
case_header() { CASES=$((CASES + 1)); printf '== case: %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }

export DRILL_LOG="$SB/actions.log"
export DRILL_SENTINEL_LOG="$SB/sentinel.log"

# --- stubs -----------------------------------------------------------------
cat > "$BIN/sv" <<'EOF'
#!/usr/bin/env bash
# The one thing this drill needs from the CLI: an armed mode (the sentinel exits otherwise).
printf 'control=sv\nheartbeat_stale=150\ngrace=90\n'
EOF
cat > "$BIN/logger" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$DRILL_SENTINEL_LOG"
EOF
cat > "$BIN/systemctl" <<'EOF'
#!/usr/bin/env bash
# Only MUTATING verbs are recorded: the drill's question is "did the sentinel try to start
# anything", not how often it asked whether the unit is alive.
case "$1" in
  is-active)
    shift
    [ "${1:-}" = "--quiet" ] && shift
    case "${1:-}" in
      "$DRILL_EXECUTOR_UNIT") echo failed; exit 3;;
      *) echo active; exit 0;;
    esac;;
  show)
    echo failed
    exit 0;;
  start|restart|stop|reset-failed)
    echo "systemctl $*" >> "$DRILL_LOG"
    exit 0;;
esac
exit 0
EOF
chmod +x "$BIN"/*

# A fresh heartbeat keeps the trip path out of the picture; the executor is the only subject.
awk '{printf "%d", $1}' /proc/uptime > "$STATE/heartbeat"

reset_case() {
  : > "$DRILL_LOG"
  : > "$DRILL_SENTINEL_LOG"
  rm -f "$STATE"/streak "$STATE"/last_trip "$STATE"/last_run "$STATE"/executor_last_start \
        "$STATE"/executor_state "$STATE"/direct_pending "$STATE"/direct_state
}

run_sentinel() {
  env SV_SENTINEL_STATE="$STATE" \
      SV_SENTINEL_GOVERNOR_UNIT="drill-governor.service" \
      SV_SENTINEL_EXECUTOR_UNIT="drill-executor.service" \
      SV_SENTINEL_GOVERNOR_CONF="$SB/sv.conf" \
      SV_SENTINEL_HEARTBEAT="$STATE/heartbeat" \
      SV_SENTINEL_CEIL_C=999 \
      SV_SENTINEL_ACPI_PROC="$MAILBOX" \
      SV_SENTINEL_ACPI_CALL="$MAILBOX" \
      SV_BIN="$BIN/sv" PATH="$BIN:$PATH" \
      DRILL_EXECUTOR_UNIT="drill-executor.service" \
      bash "$SENTINEL"
}

count_log() { grep -c -- "$1" "$DRILL_SENTINEL_LOG" 2>/dev/null || true; }
count_action() { grep -c -- "$1" "$DRILL_LOG" 2>/dev/null || true; }

# --- case 1: no mailbox, three ticks ---------------------------------------
case_header "no acpi_call: three ticks, zero start attempts, one log line"
reset_case
rm -f "$MAILBOX"
for _ in 1 2 3; do
  if ! run_sentinel; then fail "sentinel exited non-zero (no mailbox)"; fi
done
if [ "$(count_action 'systemctl start')" -eq 0 ]; then
  ok "no 'systemctl start' in three ticks"
else
  fail "the sentinel tried to start the executor without a mailbox"
  sed 's/^/     /' "$DRILL_LOG" >&2
fi
if [ "$(count_action 'reset-failed')" -eq 0 ]; then
  ok "no 'reset-failed' either"
else
  fail "reset-failed must not run without a mailbox"
fi
if [ -e "$STATE/executor_last_start" ]; then
  fail "EXECUTOR_STAMP was written: the start cooldown must not be consumed"
else
  ok "EXECUTOR_STAMP untouched"
fi
if [ "$(count_log 'executor cannot start: acpi_call not found')" -eq 1 ]; then
  ok "the cause is logged exactly once"
else
  fail "expected one 'executor cannot start' line, got $(count_log 'executor cannot start')"
  sed 's/^/     /' "$DRILL_SENTINEL_LOG" >&2
fi
if [ "$(cat "$STATE/executor_state" 2>/dev/null || true)" = "no-acpi" ]; then
  ok "the dedupe signature is 'no-acpi'"
else
  fail "the executor signature file does not record the missing module"
fi

# --- case 2: mailbox present, the OLD behaviour must be unchanged ----------
case_header "mailbox present: reset-failed + start as before"
reset_case
: > "$MAILBOX"
if ! run_sentinel; then fail "sentinel exited non-zero (mailbox present)"; fi
if [ "$(count_action 'reset-failed')" -eq 1 ] && [ "$(count_action 'systemctl start')" -eq 1 ]; then
  ok "reset-failed + start recorded"
else
  fail "expected reset-failed + start; got:"
  sed 's/^/     /' "$DRILL_LOG" >&2
fi
if [ "$(count_log 'acpi_call not found')" -eq 0 ]; then
  ok "no 'acpi_call not found' line with the module present"
else
  fail "the missing-module line was logged although the mailbox exists"
fi

# --- case 3: the module comes back -----------------------------------------
case_header "mailbox absent then present: the next tick starts it"
reset_case
rm -f "$MAILBOX"
if ! run_sentinel; then fail "sentinel exited non-zero (first tick)"; fi
: > "$DRILL_LOG"
: > "$MAILBOX"
if ! run_sentinel; then fail "sentinel exited non-zero (module back)"; fi
if [ "$(count_action 'systemctl start')" -eq 1 ]; then
  ok "the executor is started on the first tick after the mailbox appears"
else
  fail "no start after the mailbox reappeared:"
  sed 's/^/     /' "$DRILL_LOG" >&2
fi

# --- verdict ---------------------------------------------------------------
if [ "$FAILS" -ne 0 ]; then
  echo "SENTINEL NO-ACPI DRILL FAILED ($FAILS failure(s), $CASES cases)" >&2
  exit 1
fi
echo "SENTINEL NO-ACPI DRILL OK ($CASES cases)"
