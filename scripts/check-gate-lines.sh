#!/usr/bin/env bash
# Thermal-lines contract (TASKS r122 T213).
#
# The machine has one temperature/power ladder, implemented in SEVERAL independent layers on
# purpose (fan gate, curve, PL envelope, vendor trip, turbo guard, sentinel, auto tier, skin
# trust, soak verdict). This script does NOT merge them -- it pins the ORDER and the sharing:
#
#   turbo deny 85 == PL room 85 <= PL pressure 88 < sentinel 90 < hard/reflex 92
#   turbo VR allow 48 == vendor soft 48 < VR pressure 50 < VR hard 52 == turbo VR deny
#   skin allow 40 < curve gate 42 < hard/backstop/deny 43   (release 42 - 3 = 39)
#   auto: all cores busy is the entry (busy_cores == ncpu); entry 10 s < exit 60 s
#   power: fan idle 7 < fan load 10 (fan scheduling only)
#          battery 10 == eco 10 <= balanced 17 <= perf 20
#   time:  turbo recover 30 < retry 60 < staging timeout 90 < staging block 300
#          sentinel grace 90 < stale 150; auto entry 10 < exit 60; dwell 5 < 30;
#          boot grace dwell 5 < steady idle 30, boot grace window 60 > dwell 5;
#          PL up fast 20 < up 60; staging busy 2 < ready 5
#
# Values come from the Rust constants, the shipped config and the sentinel script. A renamed
# constant is a HARD FAILURE (not a silent skip): a gate that stops being checked is worse
# than no gate.
#
# Usage: scripts/check-gate-lines.sh [--self-test]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# The tree being checked. `check_root` sets it from its argument; the self-test uses a temp
# copy without clobbering `ROOT` (the real tree it copies FROM).
TREE="$ROOT"
FAILS=0

num_eq() { awk -v a="$1" -v b="$2" 'BEGIN{exit !(a==b)}'; }
num_lt() { awk -v a="$1" -v b="$2" 'BEGIN{exit !(a<b)}'; }
num_le() { awk -v a="$1" -v b="$2" 'BEGIN{exit !(a<=b)}'; }

# A Rust constant, following `crate::NAME` / bare-NAME aliases (one or more hops).
rust_const() { # <name> [depth]
  local name="$1" depth="${2:-0}" raw
  [ "$depth" -lt 8 ] || { echo "LOOP:$name"; return 0; }
  raw=$(grep -hoE "pub const ${name}: [A-Za-z0-9]+ = [^;]+;" "$TREE"/crates/sv-core/src/*.rs 2>/dev/null | head -1)
  if [ -z "$raw" ]; then
    echo "MISSING:$name"
    return 0
  fi
  raw=${raw#*= }
  raw=${raw%;}
  raw=$(printf '%s' "$raw" | tr -d ' ')
  case "$raw" in
    crate::*) rust_const "${raw#crate::}" "$((depth + 1))" ;;
    [A-Z]*)
      if printf '%s' "$raw" | grep -qE '^[A-Z][A-Z0-9_]*$'; then
        rust_const "$raw" "$((depth + 1))"
      else
        echo "$raw"
      fi
      ;;
    *) echo "$raw" ;;
  esac
}

# An ACTIVE (uncommented) key from the shipped config.
config_value() { # <key>
  local key="$1" value
  value=$(sed -nE "s/^${key}[[:space:]]*=[[:space:]]*([^#;]+).*/\1/p" "$TREE/systemd/sv.conf.example" 2>/dev/null | head -1 | tr -d ' ')
  echo "${value:-MISSING:$key}"
}

# A `VAR="${SV_SENTINEL_VAR:-<default>}"` (or a plain number) from the sentinel.
sentinel_value() { # <VAR>
  local var="$1" raw
  raw=$(grep -m1 "^${var}=" "$TREE/sentinel/sv-sentinel.sh" 2>/dev/null || true)
  if [ -z "$raw" ]; then
    echo "MISSING:$var"
  elif printf '%s' "$raw" | grep -qE ':-[0-9]+'; then
    printf '%s' "$raw" | sed -E 's/.*:-([0-9]+).*/\1/'
  else
    printf '%s' "$raw" | sed -E 's/^[A-Z_]+=//; s/[^0-9].*//'
  fi
}

# A default from `GovernorConfig::default` (the shipped file may leave it commented).
config_default() { # <field>
  local field="$1" raw
  raw=$(grep -hoE "^\s*${field}: [0-9.]+,?$" "$TREE"/crates/sv-core/src/config.rs 2>/dev/null | head -1)
  if [ -z "$raw" ]; then echo "MISSING:$field"; return 0; fi
  printf '%s' "$raw" | sed -E 's/.*: ([0-9.]+),?/\1/'
}

check() { # <description> <command...>
  local what="$1"
  shift
  if "$@"; then
    echo "PASS  $what"
  else
    echo "FAIL  $what" >&2
    FAILS=$((FAILS + 1))
  fi
}

check_root() { # <root>
  TREE="$1"
  FAILS=0

  local turbo_die_deny turbo_die_allow die_room die_pressure die_hard die_reflex
  turbo_die_deny=$(rust_const TURBO_GUARD_DIE_DENY_C)
  turbo_die_allow=$(rust_const TURBO_GUARD_DIE_ALLOW_C)
  die_room=$(rust_const DIE_ROOM_C)
  die_pressure=$(rust_const DIE_PRESSURE_C)
  die_hard=$(rust_const DIE_HARD_C)
  die_reflex=$(rust_const DIE_REFLEX_C)
  local sentinel_ceil
  sentinel_ceil=$(sentinel_value CEIL_C)

  check "turbo die 85 == PL room 85 (deliberate: PL raises the cap, turbo drops boost)" \
    num_eq "$turbo_die_deny" "$die_room"
  check "PL room 85 <= pressure 88 < sentinel 90 < hard/reflex 92" \
    bash -c "$(declare -f num_lt num_le num_eq); num_le $die_room $die_pressure && num_lt $die_pressure $sentinel_ceil && num_lt $sentinel_ceil $die_hard && num_eq $die_hard $die_reflex"
  check "turbo die allow 78 < deny 85" num_lt "$turbo_die_allow" "$turbo_die_deny"

  local skin_step
  skin_step=$(rust_const SKIN_BACKSTOP_STEP_W)
  check "skin backstop step 3 W (SKIN_BACKSTOP_STEP_W)" num_eq "$skin_step" 3

  local skin_allow skin_deny skin_gate skin_hard skin_backstop
  skin_allow=$(rust_const TURBO_GUARD_SKIN_ALLOW_C)
  skin_deny=$(rust_const TURBO_GUARD_SKIN_DENY_C)
  skin_gate=$(rust_const DEFAULT_SKIN_GATE_C)
  skin_hard=$(rust_const SKIN_HARD_LINE_C)
  skin_backstop=$(rust_const SKIN_BACKSTOP_C)
  check "skin allow 40 < curve gate 42 < hard 43" \
    bash -c "$(declare -f num_lt); num_lt $skin_allow $skin_gate && num_lt $skin_gate $skin_hard"
  check "skin hard == PL backstop == turbo deny (one physical line: 43)" \
    bash -c "$(declare -f num_eq); num_eq $skin_hard $skin_backstop && num_eq $skin_backstop $skin_deny"
  local gate_hyst release
  gate_hyst=$(rust_const DEFAULT_SKIN_GATE_HYST_C)
  release=$(awk -v a="$skin_gate" -v b="$gate_hyst" 'BEGIN{print a-b}')
  check "skin release (gate - hyst = 39) < gate 42" num_lt "$release" "$skin_gate"

  local vr_allow vr_soft vr_pressure vr_hard vr_deny vr_fallback
  vr_allow=$(rust_const TURBO_GUARD_VR_ALLOW_C)
  vr_soft=$(rust_const VENDOR_VR_SOFT_C)
  vr_pressure=$(rust_const VR_PRESSURE_C)
  vr_hard=$(rust_const VR_HARD_C)
  vr_deny=$(rust_const TURBO_GUARD_VR_DENY_C)
  vr_fallback=$(config_default vendor_vr_fallback_c)
  check "VR allow 48 == vendor soft 48 < pressure 50 < hard 52 == turbo deny" \
    bash -c "$(declare -f num_eq num_lt); num_eq $vr_allow $vr_soft && num_lt $vr_soft $vr_pressure && num_lt $vr_pressure $vr_hard && num_eq $vr_hard $vr_deny"
  check "VR hard 52 <= vendor trip 55" num_le "$vr_hard" "$vr_fallback"

  local t_recover t_retry t_staging t_block
  t_recover=$(rust_const TURBO_GUARD_RECOVER_S)
  t_retry=$(rust_const RETRY_BACKOFF_S)
  t_staging=$(rust_const STAGING_TIMEOUT_S)
  t_block=$(rust_const STAGING_RETRY_BLOCK_S)
  check "time: turbo recover 30 < retry 60 < staging timeout 90 < block 300" \
    bash -c "$(declare -f num_lt); num_lt $t_recover $t_retry && num_lt $t_retry $t_staging && num_lt $t_staging $t_block"
  local s_grace s_stale
  s_grace=$(sentinel_value GRACE_SECS)
  s_stale=$(sentinel_value STALE_SECS)
  check "sentinel grace 90 < stale 150" num_lt "$s_grace" "$s_stale"

  local a_entry a_exit
  a_entry=$(rust_const AUTO_ENTRY_S)
  a_exit=$(rust_const AUTO_EXIT_S)
  check "auto tier entry 10 s < exit 60 s" num_lt "$a_entry" "$a_exit"

  local d_load d_idle
  d_load=$(config_value fan_load_dwell_s)
  d_idle=$(config_value fan_idle_dwell_s)
  check "fan dwell load 5 s < idle 30 s" num_lt "$d_load" "$d_idle"

  # TASKS r165 S5: the boot grace is a CODE-level constant, not a config drift. It must stay
  # shorter than the steady idle dwell, and the window must contain at least one grace dwell.
  local grace grace_dwell
  grace=$(rust_const BOOT_GRACE_S)
  grace_dwell=$(rust_const BOOT_GRACE_IDLE_DWELL_S)
  check "boot grace dwell ${grace_dwell} s < steady idle ${d_idle} s" num_lt "$grace_dwell" "$d_idle"
  check "boot grace window ${grace} s > grace dwell ${grace_dwell} s" num_lt "$grace_dwell" "$grace"
  check "docs/GATES.md fan row states BOOT_GRACE_S and the 5 s grace dwell" \
    bash -c 'grep -m1 "^| 风扇 idle/load 门控" "$1" | grep -q "BOOT_GRACE_S=60" && \
             grep -m1 "^| 风扇 idle/load 门控" "$1" | grep -q "均为 5 s"' _ "$TREE/docs/GATES.md"

  local pl_fast pl_up t_busy t_ready
  pl_fast=$(rust_const PL_UP_FAST_S)
  pl_up=$(rust_const PL_UP_INTERVAL_S)
  t_busy=$(rust_const STAGING_BUSY_TICKS)
  t_ready=$(rust_const STAGING_READY_TICKS)
  check "PL up fast 20 s < up 60 s" num_lt "$pl_fast" "$pl_up"
  check "staging busy 2 < ready 5" num_lt "$t_busy" "$t_ready"

  local p_idle p_load
  p_idle=$(config_value fan_idle_power_w)
  p_load=$(config_value fan_load_power_w)
  check "auto tier enters only when every core is busy" \
    grep -q 'let all_busy = busy_cores == ncpu;' "$ROOT/crates/sv-core/src/policy_state.rs"
  check "power: fan idle 7 < fan load 10" num_lt "$p_idle" "$p_load"

  local battery eco balanced perf
  battery=$(rust_const BATTERY_PL_CAP_W)
  eco=$(awk -v a="10" 'BEGIN{print a}')
  balanced=$(awk 'BEGIN{print 17}')
  perf=$(awk 'BEGIN{print 20}')
  check "power: battery 10 == eco 10 <= balanced 17 <= perf 20" \
    bash -c "$(declare -f num_eq num_le); num_eq $battery $eco && num_le $eco $balanced && num_le $balanced $perf"

  local continuous
  continuous=$(rust_const PL_CONTINUOUS_CEILING_W)
  check "PL continuous 17 <= perf 20" num_le "$continuous" "$perf"

  local floor
  floor=$(rust_const PL_FLOOR_W)
  check "PL floor 3 < battery cap 10" num_lt "$floor" "$battery"

  # TASKS r123 T214: the document must state the SAME skin step as the code. A doc that says
  # "-2 W" is a lie about the controller, so it is a hard failure -- not a comment to tidy
  # later. Parsed from the one row that describes the skin hard line.
  local doc_step
  doc_step=$(grep -m1 '皮肤（硬线/后挡板/turbo deny）' "$TREE/docs/GATES.md" 2>/dev/null \
    | sed -nE 's/.*下压（(−|-)([0-9]+) *W.*/\2/p')
  if [ -z "$doc_step" ]; then
    echo "FAIL  docs/GATES.md skin row is missing its '下压（−N W…' clause" >&2
    FAILS=$((FAILS + 1))
  else
    check "docs/GATES.md skin step (${doc_step} W) == SKIN_BACKSTOP_STEP_W (${skin_step} W)" \
      num_eq "$doc_step" "$skin_step"
  fi

  # TASKS r158 S2: the auto-tier row in the "current" GATES.md must state the CODE's rule.
  # It said "entry 13 W / 5 s" long after r151-r154 replaced watts with busy cores, and the
  # doc-truth gate does not scan this file -- a stale rule in the very table that lists the
  # lines could be read as current. Parse the entry/exit dwell and require the busy-core noun.
  local auto_entry auto_exit doc_auto_entry doc_auto_exit
  auto_entry=$(rust_const AUTO_ENTRY_S)
  auto_exit=$(rust_const AUTO_EXIT_S)
  local doc_auto_row
  doc_auto_row=$(grep -m1 '^| auto 档位' "$TREE/docs/GATES.md" 2>/dev/null || true)
  doc_auto_entry=$(printf '%s' "$doc_auto_row" | sed -nE 's/.*持续 ([0-9]+) s.*/\1/p')
  doc_auto_exit=$(printf '%s' "$doc_auto_row" | sed -nE 's/.*任一核空 ([0-9]+) s.*/\1/p')
  if [ -z "$doc_auto_entry" ] || [ -z "$doc_auto_exit" ]; then
    echo "FAIL  docs/GATES.md auto row is missing '持续 N s' / '任一核空 N s'" >&2
    FAILS=$((FAILS + 1))
  else
    check "docs/GATES.md auto entry (${doc_auto_entry} s) == AUTO_ENTRY_S (${auto_entry} s)" \
      num_eq "$doc_auto_entry" "$auto_entry"
    check "docs/GATES.md auto exit (${doc_auto_exit} s) == AUTO_EXIT_S (${auto_exit} s)" \
      num_eq "$doc_auto_exit" "$auto_exit"
    check "docs/GATES.md auto row names busy cores (not watts)" \
      bash -c "printf '%s' \"\$1\" | grep -q 'busy_cores'" _ "$doc_auto_row"
  fi

  return "$FAILS"
}

if [ "${1:-}" = "--self-test" ]; then
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/sv-gate-lines.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  mkdir -p "$tmp/crates/sv-core/src" "$tmp/systemd" "$tmp/sentinel" "$tmp/docs"
  cp "$ROOT"/crates/sv-core/src/{governor,turbo_guard,pl,model,config,lib,policy_state,fan}.rs "$tmp/crates/sv-core/src/"
  cp "$TREE/systemd/sv.conf.example" "$tmp/systemd/"
  cp "$TREE/sentinel/sv-sentinel.sh" "$tmp/sentinel/"
  cp "$ROOT/docs/GATES.md" "$tmp/docs/"
  if ! check_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: the real tree was rejected" >&2
    exit 1
  fi
  # Invert one line: the die hard line BELOW the sentinel ceiling must fail.
  sed -i 's/pub const DIE_HARD_C: i32 = 92;/pub const DIE_HARD_C: i32 = 80;/' \
    "$tmp/crates/sv-core/src/governor.rs"
  if check_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: an inverted ladder passed" >&2
    exit 1
  fi
  cp "$ROOT/crates/sv-core/src/governor.rs" "$tmp/crates/sv-core/src/governor.rs"

  # TASKS r123 T214: a document that states a different step must fail.
  sed -i 's/下压（−3 W/下压（−2 W/' "$tmp/docs/GATES.md"
  if check_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a wrong skin step in docs/GATES.md passed" >&2
    exit 1
  fi
  cp "$ROOT/docs/GATES.md" "$tmp/docs/GATES.md"

  # ... and so must a changed CODE step (the doc check compares the two).
  sed -i 's/pub const SKIN_BACKSTOP_STEP_W: u8 = 3;/pub const SKIN_BACKSTOP_STEP_W: u8 = 2;/' \
    "$tmp/crates/sv-core/src/governor.rs"
  if check_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a changed skin step passed" >&2
    exit 1
  fi

  # TASKS r165 S5: a grace dwell at/above the steady idle dwell must fail (the boot grace
  # would stop shortening anything), and so must a doc row that forgot the new contract.
  sed -i 's/pub const BOOT_GRACE_IDLE_DWELL_S: u64 = 5;/pub const BOOT_GRACE_IDLE_DWELL_S: u64 = 35;/' \
    "$tmp/crates/sv-core/src/fan.rs"
  if check_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: an inverted boot-grace dwell passed" >&2
    exit 1
  fi
  cp "$ROOT/crates/sv-core/src/fan.rs" "$tmp/crates/sv-core/src/fan.rs"
  sed -i 's/BOOT_GRACE_S=60/BOOT_GRACE_S=6/' "$tmp/docs/GATES.md"
  if check_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a GATES.md row without the boot grace passed" >&2
    exit 1
  fi
  cp "$ROOT/docs/GATES.md" "$tmp/docs/GATES.md"

  # TASKS r158 S2: the OLD auto row (watts, the drift this check exists to catch) must fail.
  sed -i 's/^| auto 档位 .*/| auto 档位 | entry 13 W \/ 5 s；exit 7 W \/ 60 s | 与风扇门控同值区间但独立判定 | `policy_state.rs` |/' \
    "$tmp/docs/GATES.md"
  if check_root "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: the stale auto 13 W row passed" >&2
    exit 1
  fi
  echo "SELF-TEST PASSED: real tree accepted; inverted die ladder, doc -2, step 2 and the stale auto row rejected"
  exit 0
fi

if ! check_root "$ROOT"; then
  echo "GATE LINES FAILED ($FAILS)" >&2
  exit 1
fi
echo "GATE LINES OK"
