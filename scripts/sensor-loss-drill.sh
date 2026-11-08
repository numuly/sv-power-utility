#!/usr/bin/env bash
# Isolated sensor-loss drill (TASKS S3a).
#
# Proves the S4 fail-safe against a machine that has NO temperature sensor, without touching
# the production stack: a private mount namespace (`unshare -m`) binds an empty directory over
# /sys, so both sources the governor reads (hwmon `coretemp` and the `TCPU` thermal zone)
# disappear. The governor runs with `--dry-run --once` against a scratch config, so it writes
# no EC register and no heartbeat.
#
# Why not just stop coretemp on the live machine: the kernel module is also the sentinel's own
# temperature source, and a long test there would leave the machine unmonitored.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SV_BIN="${DRILL_SV_BIN:-$ROOT/target/debug/sv}"
[ -x "$SV_BIN" ] || SV_BIN="$ROOT/target/release/sv"
[ -x "$SV_BIN" ] || { echo "sensor-loss drill: no sv binary (build first)" >&2; exit 1; }

SB="$(mktemp -d /tmp/opencode/sv-sensor-loss.XXXXXX)"
trap 'rm -rf "$SB"' EXIT
mkdir -p "$SB/empty" "$SB/state"

# A scratch policy set: `sv` mode (so the sv-side fail-safe runs) and no real paths.
printf 'sv\n' > "$SB/mode"
printf 'balanced\n' > "$SB/tier"
cat > "$SB/sv.conf" <<EOF
[governor]
mode_file = $SB/mode
intent_file = $SB/tier
heartbeat = $SB/heartbeat
EOF

FAILS=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILS=$((FAILS + 1)); }
ok() { printf '   ok: %s\n' "$*"; }

run_governor() {
  # `--propagation private` keeps the bind out of the parent namespace; the bind itself is
  # only visible to this unshared process tree.
  unshare -m --propagation private bash -c "
    mount --bind '$SB/empty' /sys &&
    exec '$SV_BIN' --config '$SB/sv.conf' --dry-run --once
  "
}

echo "== case: no temperature sensor at all"
if run_governor > "$SB/out.log" 2>&1; then
  ok "the governor exited 0"
else
  fail "the governor exited non-zero: $(tail -2 "$SB/out.log")"
fi

if grep -q "sensor lost: fail-safe cool + release" "$SB/out.log"; then
  ok "the fail-safe is journalled"
else
  fail "the fail-safe line is missing"
  sed 's/^/     /' "$SB/out.log"
fi

if grep -q "no temperature sensor; fail-safe cool + release" "$SB/out.log"; then
  ok "the loss is named"
else
  fail "the loss line is missing"
fi

if [ -e "$SB/heartbeat" ]; then
  fail "a dry run wrote the heartbeat"
else
  ok "a dry run wrote no heartbeat"
fi

if grep -q "would release\|would apply\|would set" "$SB/out.log"; then
  ok "the intended writes are announced, not performed"
else
  ok "no write was even announced (nothing to write on the first tick)"
fi

if [ "$FAILS" -ne 0 ]; then
  echo "SENSOR LOSS DRILL FAILED ($FAILS)" >&2
  exit 1
fi
echo "SENSOR LOSS DRILL OK (1 case)"
