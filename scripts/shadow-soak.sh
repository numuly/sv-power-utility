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
SOCK="${SOCK:-/run/panafanpwr.sock}"
TICKS="${TICKS:-120}"
INTERVAL="${INTERVAL:-5}"
OUTDIR="${OUTDIR:-$ROOT/tests/shadow}"
OUT="$OUTDIR/samples.jsonl"
mkdir -p "$OUTDIR"

echo "shadow soak: $TICKS ticks @ ${INTERVAL}s (no writes) -> $OUTDIR"

# 1) Record one sample per tick (status claim + temperature), reading only.
for i in $(seq 1 "$TICKS"); do
  now="$(awk '{print int($1)}' /proc/uptime)"
  temp="$(cat /sys/class/hwmon/hwmon*/temp1_input 2>/dev/null | sort -n | tail -1)"
  temp="${temp:-0}"
  status="$("$ROOT/target/release/nagi" status 2>/dev/null || echo '{}')"
  fan="$(printf '%s' "$status" | sed -n 's/.*"fan": *"\([^"]*\)".*/\1/p')"
  spp="$(printf '%s' "$status" | sed -n 's/.*"system_power_profile": *"\([^"]*\)".*/\1/p')"
  printf '{"now":%s,"temp_milli":%s,"fan":"%s","spp":"%s"}\n' \
    "$now" "$temp" "$fan" "$spp" >> "$OUT"
  sleep "$INTERVAL"
done

# 2) Replay the identical samples through both deciders.
python3 "$ROOT/scripts/shadow_python.py" --samples "$OUT" \
  --out "$OUTDIR/decisions_py.jsonl"
"$ROOT/target/release/nagi" replay --samples "$OUT" \
  > "$OUTDIR/decisions.jsonl"

# 3) Compare, and append a committed summary (counts/hashes/timestamp) so the
#    Phase-2 evidence is auditable from the repository rather than ephemeral.
SUMMARY="${SUMMARY:-$ROOT/tests/shadow-summary.jsonl}"
export NAGI_REVISION="${NAGI_REVISION:-$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)}"
mkdir -p "$(dirname "$SUMMARY")"
python3 "$ROOT/scripts/shadow_compare.py" \
  --python "$OUTDIR/decisions_py.jsonl" \
  --rust "$OUTDIR/decisions.jsonl" \
  --summary "$SUMMARY" \
  --note "${NOTE:-ticks=$TICKS interval=${INTERVAL}s}"
