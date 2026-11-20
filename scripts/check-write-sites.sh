#!/usr/bin/env bash
# Write-site registry (TASKS r141 S1).
#
# Every EC/fan write the governor can issue goes through `HwClient`, and each one has
# DERIVED effects the caller must maintain (the executor's claim, the EC's CEFM/EPLE pair,
# the released `_FSL`). Missing one is how r138 S2 (staging's second clear) and r139 S1
# (the pin wildcard) happened. This script pins the inventory: a NEW `hw.<write>(` call
# fails until it is added here WITH its effects documented in the header of this file.
#
# It counts calls per file (not line numbers: those rot). A removed call also fails, so
# deleting a site means updating the list on purpose.
#
# Effects, by callee:
#   set_fan_speed      -> `_FSL` / claim `override:<n>` (0 releases)          | fan.rs owns
#   apply_profile      -> claim `auto:<curve>`, re-derives 0x79               | CurveController
#   pin_durable_curve  -> CEFM=0, claim `auto:cool`, REFM -> 0x79=cool        | FirmwareState
#   clear_power_limits -> SEFM(0)+SEPL(1), pair (0,1), claim `auto:<curve>`   | engine wrapper
#   enter_vendor_perf  -> SEFM(0)+SEPL(0), pair (0,0), claim `auto:cool`      | engine wrapper
#   set_power_limits   -> leaves 0xFF only when asked: (SEFM/SEPL, pair (0,1))| engine wrapper
#                         in the envelope it writes 0xCA/0xCB only
# Per-file notes:
#   * pl.rs:set_fan_speed is the VENDOR ECO-FALLBACK RE-TAKE at 100 % after the cut was not
#     confirmed by measurement -- NOT the staging pre-spin (that is the fan step's
#     `duty_floor`, in engine.rs -> fan.rs). The same tick's fan step rewrites the PI duty
#     (`claim_refresh_pending`/needs_write), and step 15 then publishes `continuous duty=<n>`
#     from the landed write, so the re-take cannot leak into the UI as "manual".
#   * engine.rs:set_fan_speed x3 = the manual/auto re-take path, the mode=system fan-half
#     fallback and the sensor-loss fallback; each of them is followed by `on_system_release`
#     or the next fan step, which owns the published source.
#   * curve.rs:set_fan_speed is TASKS r164 S2's BOOTSTRAP RELEASE: on a cool machine a due
#     bootstrap releases our own continuous `_FSL` (0), then applies the desired curve. The
#     engine makes the fan controller follow in the same tick (`force_idle`), so the next fan
#     step cannot re-acquire; a hot/load-shaped machine keeps the old deferral.
# Usage: scripts/check-write-sites.sh [--self-test] [tree]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SELF=0
TREE="$ROOT"
for arg in "$@"; do
  case "$arg" in
    --self-test) SELF=1 ;;
    *) TREE="$arg" ;;
  esac
done

# file:call -> count. Keep this list in sync with the header's effects table.
MANIFEST=$(cat <<'EOF'
curve.rs:apply_profile 1
curve.rs:pin_durable_curve 1
curve.rs:set_fan_speed 1
engine.rs:apply_profile 1
engine.rs:clear_power_limits 1
engine.rs:enter_vendor_perf 1
engine.rs:set_fan_speed 3
engine.rs:set_power_limits 1
fan.rs:set_fan_speed 1
pl.rs:clear_power_limits 1
pl.rs:set_fan_speed 1
pl.rs:set_power_limits 1
EOF
)

actual() {
  grep -rnoE 'hw\.(set_fan_speed|clear_power_limits|enter_vendor_perf|pin_durable_curve|set_power_limits|apply_profile)\(' \
    "$TREE"/crates/sv-core/src/*.rs 2>/dev/null \
    | sed -E 's#^.*/([a-z_]+\.rs):[0-9]+:hw\.([a-z_]+)\($#\1:\2#' \
    | sort | uniq -c | awk '{print $2" "$1}' | sort
}

check() { # <label>
  local want have
  want=$(printf '%s\n' "$MANIFEST" | sort)
  have=$(actual)
  if [ "$want" = "$have" ]; then
    echo "WRITE SITES OK ($(printf '%s\n' "$have" | wc -l | tr -d ' ') registered)"
    return 0
  fi
  echo "WRITE SITE REGISTRY MISMATCH:" >&2
  diff <(printf '%s\n' "$want") <(printf '%s\n' "$have") >&2 || true
  echo "A new hw.<write>( call must be registered here WITH its derived effects." >&2
  return 1
}

if [ "$SELF" = 1 ]; then
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/sv-write-sites.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  mkdir -p "$tmp/crates/sv-core/src"
  cp "$ROOT"/crates/sv-core/src/*.rs "$tmp/crates/sv-core/src/"
  if ! "$0" "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: the clean copy must pass" >&2
    exit 1
  fi
  printf '\nfn _injected(hw: &dyn HwClient) { let _ = hw.set_fan_speed(1); }\n' \
    >> "$tmp/crates/sv-core/src/curve.rs"
  if "$0" "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: an unregistered write site passed" >&2
    exit 1
  fi
  echo "WRITE SITES SELF-TEST PASSED: clean -> pass, injected write -> fail"
  exit 0
fi

check
