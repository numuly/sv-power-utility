#!/usr/bin/env bash
# Isolated drill for scripts/sv-epp.sh (TASKS C2).
#
# Proves the tier -> OS-lever mapping that used to be three case statements in this script now
# comes from `sv policy`, and that the shell applies the snapshot's `no_turbo`/`epp` verbatim.
# Every path is a temp dir: the stub `no_turbo` file, the stub EPP attributes and the stub
# logger. `sv` is the REAL binary driven by a drill config, so the classifier under test is the
# one production uses -- not a second implementation written for the drill.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/sv-epp.sh"
SB="$(mktemp -d /tmp/opencode/epp-drill.XXXXXX)"
BIN="$SB/bin"
mkdir -p "$BIN" "$SB/sys/cpu0/cpufreq" "$SB/sys/cpu1/cpufreq" "$SB/state"

CASES=0
FAILS=0
fail() { printf '   FAIL: %s\n' "$*" >&2; FAILS=$((FAILS + 1)); }
ok() { printf '   ok: %s\n' "$*"; }

REAL_SV="${DRILL_REAL_SV:-}"
if [ -z "$REAL_SV" ]; then
  for cand in "$ROOT/target/debug/sv" "$ROOT/target/release/sv" /usr/local/bin/sv; do
    if [ -x "$cand" ]; then REAL_SV="$cand"; break; fi
  done
fi
: "${REAL_SV:?no sv binary to drive the policy read (build first)}"

CONFIG="$SB/sv.conf"
cat > "$CONFIG" <<EOF
[governor]
mode_file = $SB/mode
intent_file = $SB/tier
turbo_file = $SB/turbo
EOF
printf 'auto\n' > "$SB/turbo"

cat > "$BIN/logger" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "${DRILL_LOG:-/dev/null}"
EOF
cat > "$BIN/sv" <<'EOF'
#!/usr/bin/env bash
# TASKS r66 T75: sv-epp calls `sv --config <file> policy --kv`, so `policy` is not $1 any
# more. Log the call (the drill asserts --config) and pass the args through unchanged.
for arg in "$@"; do
  if [ "$arg" = "policy" ]; then
    echo "policy $*" >> "${DRILL_POLICY_LOG:-/dev/null}"
    exec "$DRILL_REAL_SV" "$@"
  fi
done
exit 0
EOF
chmod +x "$BIN"/*

export DRILL_REAL_SV="$REAL_SV"
export DRILL_CONFIG="$CONFIG"
export DRILL_LOG="$SB/drill.log"
export DRILL_POLICY_LOG="$SB/policy.log"
export SV_BIN="$BIN/sv"
export PATH="$BIN:$PATH"
export SV_NO_TURBO_PATH="$SB/sys/no_turbo"
export SV_EPP_GLOB="$SB/sys/cpu*/cpufreq/energy_performance_preference"
export SV_EPP_STATE="$SB/state/epp-state"
export SV_EPP_APPLIED="$SB/state/epp-applied"
# TASKS r143 S1: the governor's lever file. Nonexistent by default -> the `sv policy --kv`
# fallback, which is what the existing cases assert; the lever cases write it explicitly.
export SV_LEVER="$SB/state/lever"
# TASKS r66 T75: the script reads the governor config named by this variable; pin it to the
# drill's config so the classifier runs against the temp mode/tier files.
export SV_EPP_GOVERNOR_CONF="$CONFIG"
# TASKS r109 T151: the turbo guard. Every case starts with a fresh allow record; the guard
# cases below overwrite it explicitly.
export SV_TURBO_GUARD="$SB/state/turbo-guard"
DRILL_BOOT_ID="$(cat /proc/sys/kernel/random/boot_id)"
write_guard() { # <allow 0|1> <reason>
  local now
  now="$(awk '{printf "%d", $1}' /proc/uptime)"
  printf 'allow=%s\nreason=%s\nboottime=%s\nboot_id=%s\n' "$1" "$2" "$now" "$DRILL_BOOT_ID" \
    > "$SV_TURBO_GUARD"
}

# The drill must not depend on the HOST's AC state (a laptop may be on battery): every AC
# case reads a stub Mains node with online=1. The battery case overrides it per run.
mkdir -p "$SB/power/AC" "$SB/power-battery/AC"
printf 'Mains\n' > "$SB/power/AC/type"
printf '1\n' > "$SB/power/AC/online"
printf 'Mains\n' > "$SB/power-battery/AC/type"
printf '0\n' > "$SB/power-battery/AC/online"
export SV_POWER_SUPPLY_DIR="$SB/power"

echo 1 > "$SV_NO_TURBO_PATH"
# Create the EPP attributes BEFORE any glob runs: a pattern whose last component does not
# exist yet matches nothing, and `for f in $pattern` would then yield the literal pattern.
for cpu in cpu0 cpu1; do
  echo balance_performance > "$SB/sys/$cpu/cpufreq/energy_performance_preference"
done

reset_case() {
  : > "$DRILL_LOG"
  rm -f "$SV_EPP_STATE" "$SV_EPP_APPLIED"
  write_guard 1 ok
  echo 1 > "$SV_NO_TURBO_PATH"
  for f in $SV_EPP_GLOB; do echo balance_performance > "$f"; done
}

# expect_lever <no_turbo> <epp> <label>
expect_lever() {
  local want_turbo="$1" want_epp="$2" label="$3"
  local got_turbo got_epp
  got_turbo="$(cat "$SV_NO_TURBO_PATH")"
  got_epp="$(cat "$SB/sys/cpu0/cpufreq/energy_performance_preference")"
  if [ "$got_turbo" = "$want_turbo" ] && [ "$got_epp" = "$want_epp" ]; then
    ok "$label -> no_turbo=$got_turbo epp=$got_epp"
  else
    fail "$label: wanted no_turbo=$want_turbo epp=$want_epp, got no_turbo=$got_turbo epp=$got_epp"
  fi
}

run_case() {
  local name="$1"; shift
  reset_case
  CASES=$((CASES + 1))
echo "== case: $name"
  if ! env "$@" bash "$SCRIPT"; then
    fail "sv-epp exited non-zero"
  fi
}

# readable_applied: the unprivileged CLI must be able to read the record (round 27 S1).
readable_applied() {
  [ -f "$SV_EPP_APPLIED" ] || return 1
  local mode group
  mode="$(stat -c '%a' "$SV_EPP_APPLIED" 2>/dev/null)" || return 1
  group="$(stat -c '%G' "$SV_EPP_APPLIED" 2>/dev/null)" || return 1
  if [ "$mode" = "640" ] && [ "$group" = "sv-ctl" ]; then return 0; fi
  [ "$mode" = "644" ]
}

expect_applied_readable() {
  if readable_applied; then
    ok "epp-applied is readable by the service group ($(stat -c '%a %U %G' "$SV_EPP_APPLIED"))"
  else
    fail "epp-applied is not group-readable ($(stat -c '%a %U %G' "$SV_EPP_APPLIED" 2>/dev/null))"
  fi
}

# expect_applied <applied=ok|error|delegated> <epp-or-empty> <label> (S7/S2: the read-back record)
expect_applied() {
  local want_status="$1" want_epp="$2" label="$3"
  if [ ! -f "$SV_EPP_APPLIED" ]; then
    fail "$label: no epp-applied record"
    return
  fi
  local status epp
  status="$(sed -n 's/^applied=//p' "$SV_EPP_APPLIED")"
  epp="$(sed -n 's/^epp=//p' "$SV_EPP_APPLIED")"
  if [ "$status" = "$want_status" ] && { [ -z "$want_epp" ] || [ "$epp" = "$want_epp" ]; }; then
    ok "$label: applied=$status epp=$epp"
  else
    fail "$label: wanted applied=$want_status epp=$want_epp, got applied=$status epp=$epp"
  fi
}

# --- mode=system hands EPP back once ------------------------------------------------
printf 'system\n' > "$SB/mode"
printf 'performance\n' > "$SB/tier"
run_case "system -> neutral hand-back"
expect_lever 0 balance_performance "system + AC lets turbo"
# Round 27 S2: `system` hands EPP back to PPD, so the record is `delegated`, not a strict ok.
expect_applied delegated balance_performance "system hand-back"
expect_applied_readable

# PPD changes the profile AFTER the hand-back: this is expected, not a failed write.
for f in $SV_EPP_GLOB; do echo power-saver > "$f"; done
if env bash "$SCRIPT"; then
  ok "PPD changing the lever after hand-back is not a failure"
else
  fail "a post-hand-back PPD change made sv-epp exit non-zero"
fi
expect_lever 0 power-saver "post-hand-back PPD change leaves EPP alone"
expect_applied delegated power-saver "post-hand-back PPD change"
expect_applied_readable
[ "$(cat "$SV_EPP_STATE")" = system ] && ok "state remembered as system" \
  || fail "state file not written"

# --- TASKS r105 T147: system + ACM/battery follows no_turbo, EPP once ---------------
printf 'system\n' > "$SB/mode"
printf 'performance\n' > "$SB/tier"
reset_case
echo 1 > "$SV_NO_TURBO_PATH"
if ! env bash "$SCRIPT"; then fail "system AC enter failed"; fi
expect_lever 0 balance_performance "system AC -> turbo allowed"
echo power-saver > "$SB/sys/cpu0/cpufreq/energy_performance_preference"
echo power-saver > "$SB/sys/cpu1/cpufreq/energy_performance_preference"
if ! env SV_POWER_SUPPLY_DIR="$SB/power-battery" bash "$SCRIPT"; then
  fail "system battery follow failed"
fi
expect_lever 1 power-saver "system battery -> turbo off, EPP untouched"
if ! env SV_POWER_SUPPLY_DIR="$SB/power" bash "$SCRIPT"; then
  fail "system AC return failed"
fi
expect_lever 0 power-saver "system AC again -> turbo on, EPP untouched"
printf 'sv\n' > "$SB/mode"

# --- TASKS r110 T156: system owns fan/PL/EPP, sv owns turbo ---------------------------
printf 'system\n' > "$SB/mode"
printf 'performance\n' > "$SB/tier"
for turbo in auto on; do
  printf '%s\n' "$turbo" > "$SB/turbo"
  run_case "system + AC + turbo $turbo"
  expect_lever 0 balance_performance "system + AC + turbo=$turbo allows boost"
done
printf 'off\n' > "$SB/turbo"
run_case "system + AC + turbo off"
expect_lever 1 balance_performance "system + AC + turbo=off pins no_turbo=1"
printf 'on\n' > "$SB/turbo"
run_case "system + battery + turbo on" SV_POWER_SUPPLY_DIR="$SB/power-battery"
expect_lever 1 balance_performance "system + battery keeps turbo off"
# PPD/tuned writes no_turbo=0 behind our back: the next run corrects it (5 s timer backstop).
printf 'system\n' > "$SB/mode"
printf 'off\n' > "$SB/turbo"
reset_case
CASES=$((CASES + 1))
echo "== case: PPD writes no_turbo=0 while system+off"
if ! env bash "$SCRIPT"; then fail "system off baseline failed"; fi
echo 0 > "$SV_NO_TURBO_PATH"
if ! env bash "$SCRIPT"; then fail "system off correction failed"; fi
expect_lever 1 balance_performance "next sv-epp corrects PPD's no_turbo=0"
printf 'sv\n' > "$SB/mode"
printf 'auto\n' > "$SB/turbo"

# --- TASKS S6 (round 28): `delegated` needs the nodes to exist and agree -------------
# A split set (one node moved after the hand-back) is not a confirmed hand-back.
printf 'system\n' > "$SB/mode"
printf 'performance\n' > "$SB/tier"
reset_case
CASES=$((CASES + 1))
echo "== case: system hand-back with mixed EPP nodes"
if ! env bash "$SCRIPT"; then
  fail "the first system hand-back should succeed"
fi
echo power-saver > "$SB/sys/cpu1/cpufreq/energy_performance_preference"
if env bash "$SCRIPT"; then
  fail "a mixed EPP set must exit non-zero in system mode"
else
  ok "mixed EPP set exited non-zero"
fi
expect_applied error mixed "mixed EPP set is not delegated"
if grep -q "cannot be confirmed" "$DRILL_LOG"; then
  ok "the unconfirmed hand-back is logged"
else
  fail "the unconfirmed hand-back was not logged"
fi

# No EPP nodes at all is `missing`, also not a confirmed hand-back.
reset_case
CASES=$((CASES + 1))
echo "== case: system hand-back with no EPP nodes"
if ! env bash "$SCRIPT"; then
  fail "the first system hand-back should succeed"
fi
rm -f $SB/sys/cpu*/cpufreq/energy_performance_preference
if env bash "$SCRIPT"; then
  fail "a missing EPP set must exit non-zero in system mode"
else
  ok "missing EPP set exited non-zero"
fi
expect_applied error missing "missing EPP set is not delegated"
for cpu in cpu0 cpu1; do
  echo balance_performance > "$SB/sys/$cpu/cpufreq/energy_performance_preference"
done

# --- TASKS S4 (round 29): a missing no_turbo node is not a confirmed hand-back ---------
reset_case
CASES=$((CASES + 1))
echo "== case: system hand-back with no no_turbo node"
if ! env bash "$SCRIPT"; then
  fail "the first system hand-back should succeed"
fi
rm -f "$SV_NO_TURBO_PATH"
if env bash "$SCRIPT"; then
  fail "a missing no_turbo must exit non-zero in system mode"
else
  ok "missing no_turbo exited non-zero"
fi
expect_applied error balance_performance "missing no_turbo is not delegated"
if grep -q "no_turbo is missing" "$DRILL_LOG"; then
  ok "the missing no_turbo is logged"
else
  fail "the missing no_turbo was not logged"
fi
echo 1 > "$SV_NO_TURBO_PATH"

# --- mode=sv: the tier's lever ------------------------------------------------------
printf 'sv\n' > "$SB/mode"
printf 'performance\n' > "$SB/tier"
run_case "sv + AC + performance"
expect_lever 0 performance "performance tier"
expect_applied ok performance "performance write"
expect_applied_readable
[ -e "$SV_EPP_STATE" ] && fail "state should be cleared while sv owns EPP" \
  || ok "state cleared while sv owns EPP"

printf 'power-saver\n' > "$SB/tier"
run_case "sv + AC + power-saver"
expect_lever 1 power "power-saver tier"

printf 'balanced\n' > "$SB/tier"
run_case "sv + AC + balanced (turbo auto)"
expect_lever 0 balance_performance "balanced tier (r150: auto opens turbo on AC)"

printf 'off\n' > "$SB/turbo"
printf 'balanced\n' > "$SB/tier"
run_case "sv + AC + balanced + turbo off"
expect_lever 1 balance_performance "balanced + manual off pins no_turbo=1"

# --- TASKS r98 T135: the turbo policy only overrides AC + sv -------------------------
# TASKS r156 S2: a CPU hot-added after the previous run must be written on the next run,
# not silently skipped forever.
printf 'auto\n' > "$SB/turbo"
printf 'balanced\n' > "$SB/tier"
reset_case
CASES=$((CASES + 1))
echo "== case: hot-added cpu2"
mkdir -p "$SB/sys/cpu2/cpufreq"
printf 'power\n' > "$SB/sys/cpu2/cpufreq/energy_performance_preference"
if ! env bash "$SCRIPT"; then
  fail "sv-epp exited non-zero after a CPU was added"
elif [ "$(cat "$SB/sys/cpu2/cpufreq/energy_performance_preference")" = balance_performance ]; then
  ok "hot-added cpu2 got the desired EPP"
else
  fail "hot-added cpu2 was left at $(cat "$SB/sys/cpu2/cpufreq/energy_performance_preference")"
fi

# TASKS r160 S3: `cpuidle`/`cpufreq` match the glob but are not CPUs. Readable decoys must
# not enter the consensus and must not be written.
reset_case
CASES=$((CASES + 1))
echo "== case: cpuidle/cpufreq decoys"
mkdir -p "$SB/sys/cpuidle/cpufreq" "$SB/sys/cpufreq/cpufreq"
printf 'power\n' > "$SB/sys/cpuidle/cpufreq/energy_performance_preference"
printf 'power\n' > "$SB/sys/cpufreq/cpufreq/energy_performance_preference"
printf 'performance\n' > "$SB/tier"
printf 'auto\n' > "$SB/turbo"
if ! env bash "$SCRIPT"; then
  fail "sv-epp exited non-zero with cpuidle/cpufreq decoys"
fi
expect_applied ok performance "decoys do not turn consensus mixed"
if [ "$(cat "$SB/sys/cpuidle/cpufreq/energy_performance_preference")" = power ] \
   && [ "$(cat "$SB/sys/cpufreq/cpufreq/energy_performance_preference")" = power ]; then
  ok "decoys were not written"
else
  fail "a cpuidle/cpufreq decoy was written"
fi

printf 'on\n' > "$SB/turbo"
printf 'balanced\n' > "$SB/tier"
run_case "sv + AC + balanced + turbo on"
expect_lever 0 balance_performance "turbo on unlocks no_turbo"

printf 'off\n' > "$SB/turbo"
printf 'performance\n' > "$SB/tier"
run_case "sv + AC + performance + turbo off"
expect_lever 1 performance "turbo off pins no_turbo"

printf 'on\n' > "$SB/turbo"
printf 'performance\n' > "$SB/tier"
# r186 S1: a manual tier under sv keeps the user's turbo choice on battery; EPP stays power.
run_case "sv + battery + performance + turbo on" SV_POWER_SUPPLY_DIR="$SB/power-battery"
expect_lever 0 power "manual tier on battery honors turbo on, EPP stays power"

printf 'on\n' > "$SB/turbo"
printf 'system\n' > "$SB/mode"
printf 'performance\n' > "$SB/tier"
run_case "system + turbo on"
expect_lever 0 balance_performance "system + AC ignores turbo on"
expect_applied delegated balance_performance "system hand-back with turbo on"
printf 'sv\n' > "$SB/mode"
printf 'auto\n' > "$SB/turbo"

# --- on battery the tier is overruled ------------------------------------------------
# `sv policy` reads the power-supply class dir; the drill points it at a stub Mains node that
# reports `online=0`, so a performance tier must still come out as (1, powe
printf 'sv\n' > "$SB/mode"
printf 'performance\n' > "$SB/tier"
run_case "sv + battery + performance" SV_POWER_SUPPLY_DIR="$SB/power-battery"
expect_lever 1 power "performance on battery"

# --- invalid mode file falls back to system (the safe direction) ---------------------
printf 's v\n' > "$SB/mode"
run_case "invalid mode -> system fallback"
expect_lever 1 balance_performance "invalid mode keeps turbo off"

printf '\n' > "$SB/mode"
run_case "empty mode -> system fallback"
expect_lever 1 balance_performance "empty mode keeps turbo off"

# --- TASKS r108 T150: a MISSING mode file is the valid system default (AC 0) ---------
rm -f "$SB/mode"
run_case "missing mode -> system default"
expect_lever 0 balance_performance "missing mode = system default"
printf 'sv\n' > "$SB/mode"

# --- a failed `sv policy` still hands back (never seizes EPP blindly) ---------------
printf 'sv\n' > "$SB/mode"
run_case "policy read failure" SV_BIN=/bin/false
expect_lever 1 balance_performance "policy failure"
if grep -q "policy read failed" "$DRILL_LOG"; then
  ok "the failure is logged"
else
  fail "policy failure was not logged"
fi

# --- the readability check itself must catch a root-only file (S1 self-proof) --------
chmod 0600 "$SV_EPP_APPLIED"
if readable_applied; then
  fail "the readability check does not catch a 0600 file"
else
  ok "0600 is detected as not readable (self-proof)"
fi

# --- TASKS r109 T151: the guard gates every request for no_turbo=0 -------------------
printf 'sv\n' > "$SB/mode"
printf 'performance\n' > "$SB/tier"
reset_case
write_guard 0 "skin 44C >= 43C"
CASES=$((CASES + 1))
echo "== case: sv + AC + performance + guard deny"
if ! env bash "$SCRIPT"; then fail "guard deny run failed"; fi
expect_lever 1 performance "guard deny forces no_turbo=1, EPP still performance"
write_guard 1 ok
reset_case
printf 'allow=1\nreason=ok\nboottime=1\nboot_id=%s\n' "$DRILL_BOOT_ID" > "$SV_TURBO_GUARD"
CASES=$((CASES + 1))
echo "== case: sv + AC + performance + guard stale"
if ! env bash "$SCRIPT"; then fail "guard stale run failed"; fi
expect_lever 1 performance "stale guard forces no_turbo=1"
reset_case
rm -f "$SV_TURBO_GUARD"
CASES=$((CASES + 1))
echo "== case: sv + AC + performance + guard missing"
if ! env bash "$SCRIPT"; then fail "guard missing run failed"; fi
expect_lever 1 performance "missing guard forces no_turbo=1"
write_guard 1 ok
printf 'system\n' > "$SB/mode"
reset_case
rm -f "$SV_TURBO_GUARD"
CASES=$((CASES + 1))
echo "== case: system + AC + guard missing"
if ! env bash "$SCRIPT"; then fail "system guard missing run failed"; fi
expect_lever 1 balance_performance "system AC missing guard -> 1"
reset_case
write_guard 1 ok
CASES=$((CASES + 1))
echo "== case: system + AC + guard allow"
if ! env bash "$SCRIPT"; then fail "system guard allow run failed"; fi
expect_lever 0 balance_performance "system AC allow -> 0"
printf 'sv\n' > "$SB/mode"

# --- an unwritable lever must fail loudly and record it (S7) -------------------------
# A DIRECTORY is unwritable even for root, so this works without chattr magic.
printf 'sv\n' > "$SB/mode"
printf 'balanced\n' > "$SB/tier"
reset_case
CASES=$((CASES + 1))
echo "== case: unwritable lever"
if env SV_NO_TURBO_PATH="$SB/sys" bash "$SCRIPT"; then
  fail "an unwritable lever must exit non-zero"
else
  ok "unwritable lever exited non-zero"
fi
expect_applied error "" "unwritable lever"
if grep -q "cannot write" "$DRILL_LOG"; then
  ok "the write failure is logged"
else
  fail "the write failure was not logged"
fi

# TASKS r66 T75: every policy read carried the drill's config path (the script used to read
# the default /etc/sv.conf no matter what the stack was configured with).
if grep -q -- "--config $CONFIG policy --kv" "$DRILL_POLICY_LOG"; then
  ok "the policy read passes --config"
else
  fail "the policy read does not pass --config"
  sed 's/^/     policy: /' "$DRILL_POLICY_LOG" >&2 || true
fi

# TASKS r143 S1: a matching lever is used DIRECTLY -- no `sv policy --kv` spawn -- and an
# old-boot lever is rejected (fallback must read the policy).
write_lever() { # <boot_id>
  printf 'control=sv\nno_turbo=1\nepp=balance_performance\nboottime=%s\nboot_id=%s\n' \
    "$(awk '{printf "%d", $1}' /proc/uptime)" "$1" > "$SV_LEVER"
}
echo 1 > "$SV_NO_TURBO_PATH"
for f in $SV_EPP_GLOB; do echo balance_performance > "$f"; done
if ! env SV_POWER_SUPPLY_DIR="$SB/power" bash -c : ; then fail "noop"; fi
reset_case
write_lever "$DRILL_BOOT_ID"
CASES=$((CASES + 1))
echo "== case: a matching lever skips sv policy"
: > "$DRILL_POLICY_LOG"
if ! env bash "$SCRIPT"; then fail "lever case exited non-zero"; fi
if [ -s "$DRILL_POLICY_LOG" ]; then fail "a matching lever still spawned sv policy"; fi
if ! grep -q '^applied=ok$' "$SV_EPP_APPLIED"; then fail "lever case did not apply"; fi

reset_case
write_lever "00000000-0000-0000-0000-000000000000"
CASES=$((CASES + 1))
echo "== case: an old-boot lever falls back to sv policy"
: > "$DRILL_POLICY_LOG"
if ! env bash "$SCRIPT"; then fail "old-boot lever case exited non-zero"; fi
if [ ! -s "$DRILL_POLICY_LOG" ]; then fail "an old-boot lever did not fall back"; fi
rm -f "$SV_LEVER"

if [ "$FAILS" -ne 0 ]; then
  echo "EPP DRILL FAILED ($FAILS); sandbox: $SB" >&2
  exit 1
fi
rm -rf "$SB"
echo "EPP DRILL OK ($CASES cases)"
