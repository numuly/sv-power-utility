#!/usr/bin/env bash
# Round 31 S5: the controllers must not depend on the orchestrator.
#
# `sv-core` is split into an orchestrator (`engine::Daemon`, 14 ordered steps) and independent
# controllers (`fan`, `pl`, `curve`, `policy_state`, `publish_state`, `sensor_runtime`). A
# controller that reaches back into `engine` re-creates the module cycle the split removed, so
# the gate fails on any `crate::engine` reference in those files.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CONTROLLERS=(fan pl curve policy_state publish_state sensor_runtime)
fail=0
for name in "${CONTROLLERS[@]}"; do
  file="$ROOT/crates/sv-core/src/$name.rs"
  if [ ! -f "$file" ]; then
    echo "ERROR: missing controller $file" >&2
    fail=1
    continue
  fi
  if grep -n "crate::engine" "$file"; then
    echo "ERROR: $name.rs references crate::engine (controllers must not depend on the orchestrator)" >&2
    fail=1
  fi
done
if [ "$fail" -ne 0 ]; then
  exit 1
fi
echo "CORE LAYERING OK"
