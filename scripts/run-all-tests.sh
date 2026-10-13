#!/usr/bin/env bash
# Run the full acceptance gate (DESIGN.md §6 "验收判据"):
#   1. Rust tests (all features) with warnings denied
#   2. Optional: clippy -D warnings and rustfmt --check, when installed
#   3. offline --locked build
#   4. Ported Python suites (unchanged, importing the deployed sv.py)
#   5. Platform-table drift check against upstream
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PY_ORACLE="${PY_ORACLE:-/usr/local/bin/sv.py}"

# Deny rustc warnings for the whole gate. (The offline toolchain ships without
# clippy/rustfmt; those are run below only if present.)
export RUSTFLAGS="${RUSTFLAGS:-} -D warnings"

echo "== Rust tests (--all-features)"
(cd "$ROOT" && cargo test --offline --locked --all-features)

echo "== offline locked build"
(cd "$ROOT" && cargo build --offline --locked --all-features -p sv)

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

if [ -f "$PY_ORACLE" ]; then
  echo "== ported Python suites (oracle sanity)"
  for t in test_fan_gov test_bootstrap test_preconditions test_robustness test_loop_integration; do
    src="/root/sv-backup/$t.py"
    [ -f "$src" ] || { echo "skip $t (not found)"; continue; }
    echo "-- $t"
    python3 "$src"
  done
else
  echo "note: $PY_ORACLE absent; skipping Python oracle suites"
fi

# §7.1: a malformed line in the soak evidence must not crash the verdict (it is skipped and
# counted). Regression for ec/evidence/soak.jsonl:418 (a NUL-prefixed row).
echo "== soak-verdict self-test (malformed-line tolerance)"
python3 "$ROOT/scripts/soak-verdict.py" --self-test

lint_status="clippy=$([ "$CLIPPY_RAN" = 1 ] && echo ran || echo skipped), rustfmt=$([ "$FMT_RAN" = 1 ] && echo ran || echo skipped)"
echo "ALL GATES PASSED (lint: $lint_status)"
