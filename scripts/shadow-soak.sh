#!/usr/bin/env bash
# Shadow-soak equivalence harness (DESIGN.md §6 Phase 2, erratum B7).
#
# PROBLEM B7: if the Python governor and the Rust governor each sample the
# temperature independently, 40–43 °C sampling noise makes the two decision
# streams diverge at the hysteresis edge, and the comparison is all false
# positives. Both implementations MUST therefore consume the SAME samples.
#
# SOLUTION: this script samples once, per tick, and feeds the identical sample
# to both. It never lets either governor touch the socket (both run --dry-run /
# deciders only), so it is safe to run alongside the production service, which
# keeps owning the actual EC writes.
#
#   * Rust side  : `nagi replay --samples FILE` (deterministic, offline replay).
#   * Python side: `scripts/shadow_python.py` (imports nagi.py, injected clock).
#
# Output: tests/shadow/decisions.jsonl (rust) + tests/shadow/decisions_py.jsonl
# and a diff summary. Exit non-zero if any tick disagrees.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TICKS="${TICKS:-120}"
INTERVAL="${INTERVAL:-5}"
OUTDIR="${OUTDIR:-$ROOT/tests/shadow}"
CONFIG="${NAGI_CONFIG:-/etc/nagi.conf}"
OUT="$OUTDIR/samples.jsonl"
mkdir -p "$OUTDIR"

echo "shadow soak: $TICKS ticks @ ${INTERVAL}s (no writes) -> $OUTDIR (config=$CONFIG)"

# Temperature sampled EXACTLY like the governor (coretemp + TCPU max, F4/F6), so
# the evidence reflects the governor's real input rather than some other sensor.
read_temp_milli() {
  local t="" f v
  for f in /sys/class/hwmon/hwmon*/; do
    [ "$(cat "${f}name" 2>/dev/null)" = coretemp ] || continue
    v=$(cat "${f}temp1_input" 2>/dev/null) || continue
    case "$v" in ''|*[!0-9]*) continue;; esac
    if [ -z "$t" ] || [ "$v" -gt "$t" ]; then t=$v; fi
  done
  for f in /sys/class/thermal/thermal_zone*/; do
    [ "$(cat "${f}type" 2>/dev/null)" = TCPU ] || continue
    v=$(cat "${f}temp" 2>/dev/null) || continue
    case "$v" in ''|*[!0-9]*) continue;; esac
    if [ -z "$t" ] || [ "$v" -gt "$t" ]; then t=$v; fi
  done
  printf '%s' "${t:-0}"
}

# 1) Record one sample per tick (status claim + temperature), reading only.
#    Truncate first so re-running with the same OUTDIR is idempotent.
: > "$OUT"
for i in $(seq 1 "$TICKS"); do
  now="$(awk '{print int($1)}' /proc/uptime)"
  temp="$(read_temp_milli)"
  status="$("$ROOT/target/release/nagi" status 2>/dev/null || echo '{}')"
  fan="$(printf '%s' "$status" | sed -n 's/.*"fan": *"\([^"]*\)".*/\1/p')"
  printf '{"now":%s,"temp_milli":%s,"fan":"%s"}\n' "$now" "$temp" "$fan" >> "$OUT"
  sleep "$INTERVAL"
done

# 2) Replay the identical samples through both deciders, with the SAME tunables
#    (F6): a tuned /etc/nagi.conf must not silently invalidate the comparison.
python3 "$ROOT/scripts/shadow_python.py" --samples "$OUT" \
  --config "$CONFIG" --out "$OUTDIR/decisions_py.jsonl"
"$ROOT/target/release/nagi" replay --samples "$OUT" --config "$CONFIG" \
  > "$OUTDIR/decisions.jsonl"

# 3) Compare, and append a committed summary (counts/hashes/timestamp) so the
#    Phase-2 evidence is auditable from the repository rather than ephemeral.
SUMMARY="${SUMMARY:-$ROOT/tests/shadow-summary.jsonl}"
_rev="$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)"
# Mark a dirty tree, but ignore the summary file itself (writing it is what we
# are doing) and the ignored shadow output dir.
_dirty="$(git -C "$ROOT" status --porcelain 2>/dev/null \
  | grep -v 'tests/shadow-summary.jsonl' || true)"
if [ -n "$_dirty" ]; then
  _rev="${_rev}-dirty"
fi
export NAGI_REVISION="${NAGI_REVISION:-$_rev}"
export NAGI_RUST_BIN="${NAGI_RUST_BIN:-$ROOT/target/release/nagi}"
mkdir -p "$(dirname "$SUMMARY")"
python3 "$ROOT/scripts/shadow_compare.py" \
  --python "$OUTDIR/decisions_py.jsonl" \
  --rust "$OUTDIR/decisions.jsonl" \
  --summary "$SUMMARY" \
  --note "${NOTE:-ticks=$TICKS interval=${INTERVAL}s}"
