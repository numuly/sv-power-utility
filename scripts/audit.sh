#!/usr/bin/env bash
# On-demand supply-chain audit (NOT part of the offline gate).
#
# The gate (scripts/run-all-tests.sh) is --offline --locked. This wrapper is the separate,
# network-capable check:
#   scripts/audit.sh            # cargo audit + osv-scanner against the local DB
#   scripts/audit.sh --refresh  # refresh the RustSec DB via gh-proxy first
#
# This box blocks GitHub git-over-HTTPS, so `cargo audit` cannot clone the advisory DB.
# --refresh downloads the tarball through gh-proxy.com; the DB lives in ~/.cargo/advisory-db.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DB="${SV_ADVISORY_DB:-$HOME/.cargo/advisory-db}"
REFRESH=0
case "${1:-}" in
  --refresh) REFRESH=1 ;;
  "") ;;
  *) echo "usage: $0 [--refresh]" >&2; exit 2 ;;
esac

for tool in cargo-audit osv-scanner; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "missing $tool; install the official prebuilt release (see the rust-audit skill)" >&2
    exit 1
  }
done

if [ "$REFRESH" -eq 1 ]; then
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  echo "refreshing RustSec advisory DB -> $DB"
  curl -fL --retry 2 -o "$tmp/db.tar.gz" \
    'https://gh-proxy.com/https://github.com/RustSec/advisory-db/archive/refs/heads/main.tar.gz'
  rm -rf "$DB"
  mkdir -p "$DB"
  tar -xzf "$tmp/db.tar.gz" -C "$DB" --strip-components=1
fi

if [ ! -d "$DB/crates" ]; then
  echo "no advisory DB at $DB; rerun with --refresh" >&2
  exit 1
fi

cd "$ROOT"
rc=0
echo "== cargo audit (RustSec, local DB)"
cargo audit --no-fetch --stale || rc=$?
echo "== osv-scanner (OSV.dev)"
# osv-scanner exits 1 for unmaintained-only findings too; the cargo-audit status is the gate.
osv-scanner --lockfile Cargo.lock || true
exit "$rc"
