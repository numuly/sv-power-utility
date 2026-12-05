#!/usr/bin/env bash
# Run the full acceptance gate (DESIGN.md §6 "验收判据"):
#   1. Rust tests (all features) with warnings denied
#   2. Optional: clippy -D warnings and rustfmt --check, when installed
#   3. offline --locked build
#   4. Ported Python suites (oracle sanity; parameterized + required, §7.1 #5)
#   5. Platform-table drift check against upstream
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# The legacy Python oracle (the pre-migration governor, kept as the rollback reference).
# It is no longer on this box by default: it lives in mint/sv-legacy. An explicit
# PY_ORACLE_DIR always wins; otherwise probe the known locations so a moved clone still works.
ORACLE_CANDIDATES=(
  "$ROOT/../sv-legacy/legacy/nagi"
  "$ROOT/../../sv-legacy/legacy/nagi"
  "/root/sv-legacy/legacy/nagi"
  "/root/sv-backup"
)
if [ -z "${PY_ORACLE_DIR:-}" ]; then
  for cand in "${ORACLE_CANDIDATES[@]}"; do
    if [ -f "$cand/deployed/usr/local/bin/nagi.py" ]; then
      PY_ORACLE_DIR="$cand"
      break
    fi
  done
fi
PY_ORACLE_DIR="${PY_ORACLE_DIR:-/root/sv-backup}"
PY_ORACLE_GOV="${PY_ORACLE_GOV:-$PY_ORACLE_DIR/deployed/usr/local/bin/nagi.py}"

# Deny rustc warnings for the whole gate. (The offline toolchain ships without
# clippy/rustfmt; those are run below only if present.)
export RUSTFLAGS="${RUSTFLAGS:-} -D warnings"

# TASKS r169 S1: edition 2024 made env writes in tests unsafe. Serialising the tests is a
# MITIGATION (libtest still spawns one thread per test -- rust-lang/rust#104053), not a proof.
# Hard-fail if either invocation below loses the flag or this guard is removed.
serial_cmd_count=$(grep -c 'cargo test --offline --locked --all-features -- --test-threads=1' "$0" || true)
if [ "${serial_cmd_count:-0}" -lt 2 ]; then
  echo "FAIL: both gate cargo test suites must use --test-threads=1 (saw $serial_cmd_count commands)" >&2
  exit 1
fi

# r199 A3: a stress run must never be able to hang the gate forever. `timeout` returns
# non-zero on expiry and the helper FAILS the gate -- it never turns a timeout into SKIP.
if [ "${1:-}" = "--stress-self-test" ]; then
  if timeout 1s sleep 3 >/dev/null 2>&1; then
    echo "FAIL: timeout did not expire" >&2
    exit 1
  fi
  echo "STRESS TIMEOUT SELF-TEST OK"
  exit 0
fi

run_stress() { # <name> <runs> <seconds> <cargo test args...>
  local name="$1" runs="$2" seconds="$3"
  shift 3
  local i
  for i in $(seq 1 "$runs"); do
    (cd "$ROOT" && timeout "$seconds" cargo test --offline --locked "$@") || {
      echo "FAIL: $name stress run $i (timeout or test failure)" >&2
      exit 1
    }
  done
}

echo "== Rust tests (--all-features, --test-threads=1)"
(cd "$ROOT" && cargo test --offline --locked --all-features -- --test-threads=1)

# r195 S1: the socket mock used to reset the connection with Shutdown::Both and produce a
# rare "status failed, empty stderr" flake. Replay the real test binary 20x with parallelism
# so a regression shows up in the gate instead of at 3 a.m.
echo "== status_snapshot stress (--test-threads=4, 20 runs, 180s each)"
run_stress status_snapshot 20 180 -p sv --test status_snapshot -- --test-threads=4

# r198 S1: the governor_lock retry was redundant once the env lock landed. Replay its tests
# 50x with parallelism so a real "flock not released" regression is exposed, not retried away.
echo "== governor_lock stress (--test-threads=4, 50 runs, 180s each)"
run_stress governor_lock 50 180 -p sv --lib governor_lock -- --test-threads=4

# TASKS r141 S2: the same suite with a HOSTILE environment -- no acpi_call, a fake battery,
# and throwaway HOME/XDG dirs. This is what catches the "test inherits the host" family
# (T235, r138 S1, r139 S2) instead of relying on the reviewer's machine. TASKS r169 S1:
# the suite now runs SERIALISED (--test-threads=1): combined with the per-crate env locks
# and the static unsafe audit, that covers the env-race family. It is a mitigation, not a
# formal proof of zero concurrent env access by libtest's management threads or C libs.
echo "== hostile env (r141 S2)"
HOSTILE=$(mktemp -d "${TMPDIR:-/tmp}/sv-hostile.XXXXXX")
mkdir -p "$HOSTILE/fakebat/AC" "$HOSTILE/fakebat/BAT0" \
  "$HOSTILE/home" "$HOSTILE/run" "$HOSTILE/config" "$HOSTILE/state"
printf 'Mains\n' > "$HOSTILE/fakebat/AC/type"
printf '0\n' > "$HOSTILE/fakebat/AC/online"
printf 'Battery\n' > "$HOSTILE/fakebat/BAT0/type"
printf 'Discharging\n' > "$HOSTILE/fakebat/BAT0/status"
chmod 700 "$HOSTILE/run"
REAL_CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
# Under rustup the throwaway HOME below would also move RUSTUP_HOME, so the pinned
# toolchain would be re-downloaded into it (and static.rust-lang.org is not reachable
# on every box). Keep the real toolchain, like CARGO_HOME.
REAL_RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
(cd "$ROOT" && \
  SV_ACPI_CALL="$HOSTILE/missing" \
  SV_POWER_SUPPLY_DIR="$HOSTILE/fakebat" \
  HOME="$HOSTILE/home" XDG_RUNTIME_DIR="$HOSTILE/run" \
  XDG_CONFIG_HOME="$HOSTILE/config" XDG_STATE_HOME="$HOSTILE/state" \
  CARGO_HOME="$REAL_CARGO_HOME" \
  RUSTUP_HOME="$REAL_RUSTUP_HOME" \
  cargo test --offline --locked --all-features -- --test-threads=1)
rm -rf "$HOSTILE"
echo "HOSTILE ENV PASSED"

echo "== offline locked build"
(cd "$ROOT" && cargo build --offline --locked --all-features -p sv)

# Round 31 S5: the controller modules must not depend on the orchestrator (no module cycle).
echo "== sv-core layering (controllers must not use crate::engine)"
"$ROOT/scripts/check-core-layering.sh"

# TASKS r141 S1: every hw.<write>( call is registered with its derived effects, so a new
# one cannot be added without deciding who updates the fan claim / the CEFM-EPLE pair.
echo "== write-site registry (r141 S1)"
"$ROOT/scripts/check-write-sites.sh"
"$ROOT/scripts/check-write-sites.sh" --self-test

# Lint/format are hard gates when the tools are present. When absent they are
# skipped, but the final message says so explicitly (we do not claim a gate ran
# if it did not).
CLIPPY_RAN=0
FMT_RAN=0
if cargo clippy --version >/dev/null 2>&1; then
  echo "== clippy -D warnings"
  (cd "$ROOT" && cargo clippy --offline --locked --all-features --all-targets -- -D warnings)
  CLIPPY_RAN=1
else
  echo "== clippy: NOT INSTALLED, SKIPPED (apt install rust-clippy; then it is a hard gate)"
fi
if rustfmt --version >/dev/null 2>&1; then
  echo "== rustfmt --check"
  (cd "$ROOT" && cargo fmt --all -- --check)
  FMT_RAN=1
else
  echo "== rustfmt: NOT INSTALLED, SKIPPED (apt install rustfmt; then it is a hard gate)"
fi

# TASKS C2/C3: the tier -> OS-lever mapping and the one-reader rule.
echo "== epp drill (isolated, 13 cases)"
"$ROOT/scripts/epp-drill.sh"

# TASKS r147 S1: the platform gate's zero-write proof and its counter-test (remove the block
# and the same unsupported record writes, so the drill can see what it is testing).
echo "== platform drill (isolated, 6 cases)"
"$ROOT/scripts/platform-drill.sh"

echo "== policy single source (TASKS C3) + self-test (TASKS S4)"
"$ROOT/scripts/check-policy-single-source.sh"
"$ROOT/scripts/check-policy-single-source.sh" --self-test

echo "== sensor loss drill (isolated, TASKS S3a)"
"$ROOT/scripts/sensor-loss-drill.sh"

# §11.3(a): the sentinel's own regression drill. Isolated (stubbed sv/systemctl), and it
# ASSERTS each one -- it used to only print "(expected N)" and always exit 0. The case count
# is printed by the drill itself; this comment does not repeat it (numbers rot).
#
# TASKS r66 T77: the drill generates shell stubs with heredocs. An UNQUOTED heredoc runs the
# backticks in its own comments, and the drill used to print "status: command not found"
# while still passing. That class of bug is invisible in an exit code, so the output is
# checked: a shell error anywhere in the drill is a gate failure.
echo "== sentinel drill (isolated)"
drill_out="$(mktemp)"
if ! "$ROOT/sentinel/drill.sh" 2>&1 | tee "$drill_out"; then
  echo "FAIL: sentinel drill exited non-zero" >&2
  rm -f "$drill_out"
  exit 1
fi
if grep -qE 'command not found|未找到命令' "$drill_out"; then
  echo "FAIL: the sentinel drill ran a command it should not have (see above)" >&2
  rm -f "$drill_out"
  exit 1
fi
# The drill COUNTED its cases; the banner must equal the number of case headers. A hardcoded
# number is how "25 cases" survived while only 23 ran (TASKS r66 T77).
cases_printed="$(sed -n 's/^SENTINEL DRILL OK (\([0-9]*\) cases).*/\1/p' "$drill_out" | tail -1)"
case_headers="$(grep -cE '^== (case|tick):' "$drill_out" || true)"
if [ -z "$cases_printed" ] || [ "$cases_printed" -ne "$case_headers" ]; then
  echo "FAIL: sentinel drill counted ${cases_printed:-?} cases but printed ${case_headers:-?} headers" >&2
  rm -f "$drill_out"
  exit 1
fi
rm -f "$drill_out"

# TASKS r130 T224: without acpi_call the sentinel must not try to start the executor. The
# drill counts its own cases and fails on any mismatch, like the main one.
echo "== sentinel no-acpi drill (isolated, 3 cases)"
"$ROOT/scripts/sentinel-no-acpi-drill.sh"

# §4.5: the acpi_call repair path. Isolated (stubbed rpm/dkms/modprobe, every path in a temp
# dir); a missing/stale cache must fail loudly, not silently disable the self-heal.
echo "== acpi_call guard drill (isolated, 6 cases)"
"$ROOT/scripts/sv-acpi-guard-drill.sh"

# 4) Legacy Python oracle suites (§7.1 #5). Parameterized and REQUIRED: the old code
#    hard-coded the dir and silently printed PASS whenever the oracle was absent
#    (fallback-as-success). The suites import the governor by its pre-rename name, so the
#    gate resolves it from the snapshot; a missing dir, governor or suite is a hard FAIL.
if [ ! -d "$PY_ORACLE_DIR" ]; then
  echo "FAIL: oracle dir missing: $PY_ORACLE_DIR (set PY_ORACLE_DIR)" >&2
  echo "  The oracle lives in mint/sv-legacy. Clone it and point at legacy/nagi:" >&2
  echo "    git clone http://100.87.227.113:3000/mint/sv-legacy.git /root/sv-legacy" >&2
  echo "    export PY_ORACLE_DIR=/root/sv-legacy/legacy/nagi" >&2
  exit 1
fi
if [ ! -f "$PY_ORACLE_GOV" ]; then
  echo "FAIL: oracle governor missing: $PY_ORACLE_GOV (set PY_ORACLE_GOV)" >&2
  echo "  Did PY_ORACLE_DIR point at the repo root instead of legacy/nagi?" >&2
  exit 1
fi
echo "== ported Python suites (oracle $PY_ORACLE_GOV)"
for t in test_fan_gov test_bootstrap test_preconditions test_robustness test_loop_integration; do
  src="$PY_ORACLE_DIR/$t.py"
  [ -f "$src" ] || { echo "FAIL: oracle suite missing: $src" >&2; exit 1; }
  tmp="$(mktemp)"
  sed "s#/usr/local/bin/nagi.py#$PY_ORACLE_GOV#g" "$src" > "$tmp"
  echo "-- $t"
  python3 "$tmp" || { echo "FAIL: oracle suite $t" >&2; exit 1; }
  rm -f "$tmp"
done

# §7.1: a malformed line in the soak evidence must not crash the verdict (it is skipped and
# counted). Regression for the live soak log (/root/sv1/ec/evidence/soak.jsonl:418, a NUL-prefixed row).
echo "== soak-sample old-executor fallback (refused snapshot -> two requests)"
python3 "$ROOT/scripts/soak-sample-fallback-test.py"

# TASKS r162 S3: the sampler must not pair a policy snapshot with a later claim across a
# transition (`sv fan-speed 0`); changed -> row dropped, real manual/released still kept.
echo "== soak-sample pairing (transition -> dropped)"
python3 "$ROOT/scripts/soak-sample-pairing-test.py"

echo "== soak-verdict self-test (malformed-line tolerance)"
python3 "$ROOT/scripts/soak-verdict.py" --self-test

# r176 S1/S2: one reader per language for the packaging path overrides.
echo "== packaging path overrides (r176 S1/S2)"
python3 "$ROOT/scripts/path-override-test.py"

# §7.2: replay each protected unit's REAL sandbox and prove it can still write its state dir.
# A static `systemd-analyze verify` passed while the empty CapabilityBoundingSet was silently
# breaking those writes, so this check exists precisely because it is NOT static.
# TASKS r149 S1: the audit's unmaintained exemption is pinned. The self-test is inline JSON
# (no network/DB), so it belongs in the offline gate; a new unmaintained must fail.
echo "== audit exemption self-test (r149 S1)"
"$ROOT/scripts/audit.sh" --self-test

echo "== doc truth (r116 T189)"
"$ROOT/scripts/check-doc-truth.sh"

# TASKS r138 S7: the doc-truth checker has a self-test (it injects a stale sentence and
# requires a failure) but the gate never ran it, so a checker that stopped checking looked
# green. `SELF-TEST PASSED` is now part of the gate output on purpose.
echo "== doc truth self-test (r138 S7)"
"$ROOT/scripts/check-doc-truth.sh" --self-test

# §T213: the thermal ladder's ORDER (turbo < PL < sentinel < hard; VR/skin/power/time), with a
# self-test that fails on an inverted ladder. It never merges the layers, only their contract.
echo "== thermal gate lines (r122 T213)"
"$ROOT/scripts/check-gate-lines.sh"

echo "== rollback/backup sandbox drill (r114 T166)"
"$ROOT/scripts/rollback-drill.sh"

echo "== runtime permission contract (/run/sv-sentinel, r114 T168/T173)"
"$ROOT/scripts/check-runtime-perms.sh"

echo "== sandbox runtime write check (§7.2)"
"$ROOT/scripts/check-sandbox-write.sh"
"$ROOT/scripts/check-sandbox-write.sh" --self-test

echo "== no test may write a production path (r200 S1)"
"$ROOT/scripts/check-test-prod-path.sh"
"$ROOT/scripts/check-test-prod-path.sh" --self-test

echo "== stress timeout self-proof (r199 A3)"
"$ROOT/scripts/run-all-tests.sh" --stress-self-test

lint_status="clippy=$([ "$CLIPPY_RAN" = 1 ] && echo ran || echo skipped), rustfmt=$([ "$FMT_RAN" = 1 ] && echo ran || echo skipped)"
echo "ALL GATES PASSED (lint: $lint_status)"
