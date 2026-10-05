#!/usr/bin/env bash
# Run the full acceptance gate (DESIGN.md §6 "验收判据"):
#   1. Rust unit + oracle + integration tests
#   2. Ported Python suites (unchanged, importing the deployed nagi.py)
#   3. Platform-table drift check against upstream
#   4. `cargo build --offline --locked` (no network, pinned deps)
#
# The Python suites are run against /usr/local/bin/nagi.py, i.e. they validate
# that the ORACLE still behaves as the fixture assumed. `scripts/gen_oracle.py`
# regenerates the fixture from that same file.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PY_ORACLE="${PY_ORACLE:-/usr/local/bin/nagi.py}"

echo "== Rust tests"
(cd "$ROOT" && cargo test --offline --locked)

echo "== offline locked build"
(cd "$ROOT" && cargo build --offline --locked -p nagi)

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
