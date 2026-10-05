#!/usr/bin/env bash
# Run the full acceptance gate (DESIGN.md §6 "验收判据"):
#   1. Rust tests (all features) with warnings denied
#   2. Optional: clippy -D warnings and rustfmt --check, when installed
#   3. offline --locked build
#   4. Ported Python suites (unchanged, importing the deployed nagi.py)
#   5. Platform-table drift check against upstream
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PY_ORACLE="${PY_ORACLE:-/usr/local/bin/nagi.py}"

# Deny rustc warnings for the whole gate. (The offline toolchain ships without
# clippy/rustfmt; those are run below only if present.)
export RUSTFLAGS="${RUSTFLAGS:-} -D warnings"

echo "== Rust tests (--all-features)"
(cd "$ROOT" && cargo test --offline --locked --all-features)

echo "== offline locked build"
(cd "$ROOT" && cargo build --offline --locked --all-features -p nagi)

# Lint/format are optional because the pinned offline toolchain may not include
# them. When present they are hard gates.
if cargo clippy --version >/dev/null 2>&1; then
  echo "== clippy -D warnings"
  (cd "$ROOT" && cargo clippy --offline --locked --all-features --all-targets -- -D warnings)
else
  echo "== clippy: not installed, skipped (run 'cargo clippy --all-targets --all-features -- -D warnings' when available)"
fi
if rustfmt --version >/dev/null 2>&1; then
  echo "== rustfmt --check"
  (cd "$ROOT" && cargo fmt --all -- --check)
else
  echo "== rustfmt: not installed, skipped (run 'cargo fmt --all -- --check' when available)"
fi

echo "== platform table drift"
python3 "$ROOT/scripts/gen_platforms.py" --check

if [ -f "$PY_ORACLE" ]; then
  echo "== ported Python suites (oracle sanity)"
  for t in test_fan_gov test_bootstrap test_preconditions test_robustness test_loop_integration; do
    src="/root/nagi-backup/$t.py"
    [ -f "$src" ] || { echo "skip $t (not found)"; continue; }
    echo "-- $t"
    python3 "$src"
  done
else
  echo "note: $PY_ORACLE absent; skipping Python oracle suites"
fi

echo "ALL GATES PASSED"
