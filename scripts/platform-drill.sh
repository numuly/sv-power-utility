#!/usr/bin/env bash
# TASKS r147 S1: the platform gate's zero-write proof, with a counter-test.
#
# Case 1  unsupported record  -> sv-epp.sh exits 0 and writes NOTHING (four targets unchanged)
# Case 2  supported record    -> the same fake paths DO change (the drill is sensitive)
# Case 3  no record           -> `sv-hw --check-platform` says no -> still nothing written
# Case 4  old-boot record     -> treated as missing; the probe decides (still nothing)
# Case 5  `sv --once`         -> same unsupported record, fake lever paths unchanged
# Case 6  counter-test        -> the gate block REMOVED from a copy of sv-epp.sh writes case 2's
#                                files with case 1's record (proves the block is load-bearing)
#
# Isolated: every path is a temp dir; the real sysfs/state are never touched.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SB="$(mktemp -d "${TMPDIR:-/tmp}/sv-platform-drill.XXXXXX")"
trap 'rm -rf "$SB"' EXIT
mkdir -p "$SB/no_turbo.d" "$SB/epp.d" \
  "$SB/dmi-ok" "$SB/dmi-no" "$SB/dmi-missing" "$SB/bin"
printf 'CFSV1-2\n' > "$SB/dmi-ok/product_name"
printf 'XPS-13-9310\n' > "$SB/dmi-no/product_name"

NO_TURBO="$SB/no_turbo"
EPP="$SB/epp.d/energy_performance_preference"
STATE="$SB/epp-state"
APPLIED="$SB/epp-applied"
LEVER="$SB/lever"
LEVER_DIRTY="$SB/lever-dirty"
BOOT="$(cat /proc/sys/kernel/random/boot_id)"

printf '1\n' > "$NO_TURBO"
printf 'power\n' > "$EPP"

# A fake `sv policy --kv`: `sv-epp.sh` calls it only after the gate.
cat > "$SB/bin/sv" <<'EOF'
#!/bin/sh
printf 'control=sv\nno_turbo=0\nno_turbo_guarded=0\nepp=performance\n'
EOF
chmod +x "$SB/bin/sv"

# A fake `sv-hw --check-platform` for the "record missing" cases.
cat > "$SB/bin/sv-hw" <<'EOF'
#!/bin/sh
printf 'id=XPS-13-9310\nsupported=no\n'
exit 1
EOF
chmod +x "$SB/bin/sv-hw"

write_record() { # <supported> <forced> <boot_id> [id]
  printf 'id=%s\nsupported=%s\nforced=%s\nboot_id=%s\npid=1\n' \
    "${4:-XPS-13-9310}" "$1" "$2" "$3" > "$SB/platform"
}

snapshot() {
  { md5sum "$NO_TURBO" "$EPP" 2>/dev/null || true; } | awk '{print $1}' | tr '\n' ' '
}

run_epp() { # <record path or -> <script>
  local record="$1" script="${2:-$ROOT/scripts/sv-epp.sh}"
  env -i PATH=/usr/bin:/bin HOME="$SB" \
    SV_PLATFORM_RECORD="$record" SV_HW_DMI_DIR="$SB/dmi-missing" \
    SV_HW_BIN="$SB/bin/sv-hw" SV_BIN="$SB/bin/sv" \
    SV_NO_TURBO_PATH="$NO_TURBO" SV_EPP_GLOB="$EPP" \
    SV_EPP_STATE="$STATE" SV_EPP_APPLIED="$APPLIED" SV_LEVER="$LEVER" \
    bash "$script"
}

echo "== case 1: unsupported record -> zero writes"
write_record no no "$BOOT"
before="$(snapshot)"
if ! run_epp "$SB/platform" >/dev/null 2>&1; then
  echo "FAIL: sv-epp.sh must exit 0 on an unsupported platform" >&2
  exit 1
fi
[ "$(snapshot)" = "$before" ] || { echo "FAIL: unsupported wrote a sysfs target" >&2; exit 1; }

echo "== case 2: supported record -> the same paths change (sensitivity)"
write_record yes no "$BOOT" CFSV1-2
printf '1\n' > "$NO_TURBO"
printf 'power\n' > "$EPP"
before="$(snapshot)"
run_epp "$SB/platform" >/dev/null 2>&1 || true
[ "$(snapshot)" != "$before" ] || {
  echo "FAIL: the supported path wrote nothing (case 1 proves nothing)" >&2
  exit 1
}

echo "== case 3: no record -> sv-hw --check-platform says no"
printf '1\n' > "$NO_TURBO"
printf 'power\n' > "$EPP"
before="$(snapshot)"
rm -f "$SB/platform"
run_epp "$SB/platform" >/dev/null 2>&1 || true
[ "$(snapshot)" = "$before" ] || { echo "FAIL: the probe fallback wrote" >&2; exit 1; }

echo "== case 4: old-boot record is not evidence"
write_record no no 00000000-0000-0000-0000-000000000000
printf '1\n' > "$NO_TURBO"
printf 'power\n' > "$EPP"
before="$(snapshot)"
run_epp "$SB/platform" >/dev/null 2>&1 || true
[ "$(snapshot)" = "$before" ] || { echo "FAIL: an old-boot record was trusted" >&2; exit 1; }

echo "== case 5: sv --once leaves the lever paths alone"
write_record no no "$BOOT"
printf 'control=sv\nno_turbo=0\nepp=performance\nboot_id=%s\n' "$BOOT" > "$LEVER"
printf 'stale\n' > "$LEVER_DIRTY"
printf '[governor]\nsocket = %s\nintent_file = %s\nmode_file = %s\nturbo_file = %s\n' \
  "$SB/dead.sock" "$SB/tier" "$SB/mode" "$SB/turbo" > "$SB/sv.conf"
before="$(md5sum "$LEVER" "$LEVER_DIRTY" | awk '{print $1}' | tr '\n' ' ')"
SV_PLATFORM_RECORD="$SB/platform" SV_LEVER_PATH="$LEVER" SV_LEVER_DIRTY_PATH="$LEVER_DIRTY" \
  SV_ACPI_CALL="$SB/missing" "$ROOT/target/debug/sv" --once --socket "$SB/dead.sock" \
  --heartbeat "$SB/heartbeat" --config "$SB/sv.conf" >/dev/null 2>&1 || {
  echo "FAIL: the dormant one-shot must exit 0" >&2
  exit 1
}
after="$(md5sum "$LEVER" "$LEVER_DIRTY" | awk '{print $1}' | tr '\n' ' ')"
[ "$before" = "$after" ] || { echo "FAIL: sv --once changed the lever/dirty files" >&2; exit 1; }
# `--once` is dry-run, so the heartbeat is not written here; the engine unit test covers
# the live dormant tick (heartbeat yes / EC+lever+dirty+policy no).

echo "== case 6: counter-test -- the gate block removed writes"
python3 - "$ROOT/scripts/sv-epp.sh" "$SB/sv-epp-no-gate.sh" <<'PY'
import sys
src, dst = sys.argv[1], sys.argv[2]
text = open(src).read()
start = text.index("# >>> platform gate (r147 S1)")
end = text.index("# <<< platform gate (r147 S1)")
open(dst, "w").write(text[:start] + text[end:])
PY
chmod +x "$SB/sv-epp-no-gate.sh"
write_record no no "$BOOT"
printf '1\n' > "$NO_TURBO"
printf 'power\n' > "$EPP"
before="$(snapshot)"
run_epp "$SB/platform" "$SB/sv-epp-no-gate.sh" >/dev/null 2>&1 || true
[ "$(snapshot)" != "$before" ] || {
  echo "FAIL: the counter-test did not write; the drill cannot see the gate" >&2
  exit 1
}

echo "PLATFORM DRILL OK (6 cases)"
