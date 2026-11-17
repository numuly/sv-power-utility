#!/usr/bin/env bash
# Reproducible build + checksum (DESIGN.md §11.3(c)).
#
# Produces a deterministic `sv` binary and verifies that two independent
# builds hash identically, so the artifact is as auditable as the source.
#
# The builds use their OWN target dir (target/repro by default): the remap
# changes the artifact hash, so writing it into target/release would make
# `sv doctor` report "deployed != built" for a perfectly good deployment.
# The repro hash is deliberately NOT comparable with the deploy hash.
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
# top-level `--remap-path-prefix`, not the `-C` form (the latter is
# rejected as "unknown codegen option").
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$ROOT=/sv"
# TASKS r117 T191: never touch target/release -- that directory is what `sv doctor`
# compares the deployed binary against. Override the dir only if the caller already set
# CARGO_TARGET_DIR (e.g. a CI workspace).
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/repro}"
TARGET="$CARGO_TARGET_DIR/release/sv"

build() {
  cargo build --release --offline --locked -p sv
  sha256sum "$TARGET"
}

echo "== target: $CARGO_TARGET_DIR (target/release is untouched)"
echo "== build 1"
build
sha1="$(sha256sum "$TARGET" | awk '{print $1}')"

if [ "$ONCE" -eq 1 ]; then
  echo "REPRODUCIBLE: $sha1"
  exit 0
fi

# Capture build 1's hash BEFORE cleaning, otherwise the file is gone.
echo "== build 2 (independent clean of the sv crate)"
# TASKS r118 T203: `cargo clean ... || true` let a FAILED clean fall through, so build 2 reused
# build 1's artifacts and the comparison proved nothing. A clean that fails is a failed proof.
if ! cargo clean -p sv --release >/dev/null 2>&1; then
  echo "REPRO BUILD FAILED: cargo clean failed; build 2 would reuse build 1's output" >&2
  exit 1
fi
out2="$(mktemp)"
build > "$out2"
sha2="$(awk '{print $1}' "$out2")"
rm -f "$out2"
if [ "$sha1" = "$sha2" ]; then
  echo "REPRODUCIBLE: $sha1"
else
  echo "NON-DETERMINISTIC: $sha1 != $sha2" >&2
  exit 1
fi
