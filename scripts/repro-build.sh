#!/usr/bin/env bash
# Reproducible build + checksum (DESIGN.md §11.3(c)).
#
# Produces a deterministic `nagi` binary and verifies that two independent
# builds hash identically, so the artifact is as auditable as the source.
#
#   ./repro-build.sh            build, checksum, double-build, compare
#   ./repro-build.sh --once     build + checksum only
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ONCE=0
for arg in "$@"; do case "$arg" in --once) ONCE=1 ;; esac; done

cd "$ROOT"

export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-0}"
# Strip machine-specific paths from the artifact. NOTE: this rustc wants the
# top-level `--remap-path-prefix`, not `-C remap-path-prefix` (the latter is
# rejected as "unknown codegen option").
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$ROOT=/nagi"

build() {
  cargo build --release --offline --locked -p nagi
  sha256sum target/release/nagi
}

echo "== build 1"
build

if [ "$ONCE" -eq 0 ]; then
  # Capture build 1's hash BEFORE cleaning, otherwise the file is gone.
  sha1="$(sha256sum target/release/nagi | awk '{print $1}')"
  echo "== build 2 (independent clean of the nagi crate)"
  cargo clean -p nagi --release >/dev/null 2>&1 || true
  build > /tmp/opencode/repro-build2.txt
  sha2="$(awk '{print $1}' /tmp/opencode/repro-build2.txt)"
  if [ "$sha1" = "$sha2" ]; then
    echo "REPRODUCIBLE: $sha1"
  else
    echo "NON-DETERMINISTIC: $sha1 != $sha2" >&2
    exit 1
  fi
fi
