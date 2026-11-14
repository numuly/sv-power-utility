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
#
# TASKS r66 T74: the audit USED to report success while missing advisories, in two ways:
#   * the DB was refreshed into $SV_ADVISORY_DB but `cargo audit` was called without `--db`,
#     so it read the DEFAULT database (1403 advisories) instead of the fresh one (1516);
#   * `osv-scanner ... || true` threw its exit code away.
# The rule now: a vulnerability / unsound / yanked finding is NON-ZERO; only `unmaintained`
# advisories may be recorded as an exemption (they are not CVEs and, here, they live in the
# unprivileged tray's ksni -> zbus chain). Nothing is allowed to fail silently.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DB="${SV_ADVISORY_DB:-$HOME/.cargo/advisory-db}"
REFRESH=0
case "${1:-}" in
  --refresh) REFRESH=1 ;;
  "") ;;
  *) echo "usage: $0 [--refresh]" >&2; exit 2 ;;
esac

for tool in cargo-audit osv-scanner python3; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "missing $tool; install the official prebuilt release (see the rust-audit skill)" >&2
    exit 1
  }
done

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

if [ "$REFRESH" -eq 1 ]; then
  echo "refreshing RustSec advisory DB -> $DB"
  curl -fsSL --retry 2 -o "$tmp/db.tar.gz" \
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

# Classify one scanner's JSON. Both scanners are asked for machine-readable output so the
# exit code reflects the CATEGORY of the finding, not "did it print anything".
#   red     = vulnerability / unsound / yanked : must be fixed (or the risk accepted in the
#             task book) before this script may return 0
#   exempt  = unmaintained                     : recorded, not a CVE
classify() {
  python3 - "$1" "$2" <<'PY'
import json
import sys

kind = sys.argv[1]
try:
    with open(sys.argv[2], encoding="utf-8") as handle:
        data = json.load(handle)
except (OSError, ValueError) as err:
    print(f"{kind}: cannot parse its JSON: {err}")
    raise SystemExit(2)

red = []
exempt = []


def add(kind_name, package, version, advisory, note):
    line = f"{package} {version} {advisory}"
    if note:
        line += f" ({note})"
    (exempt if kind_name == "unmaintained" else red).append(line)


if kind == "cargo-audit":
    for entry in data.get("vulnerabilities", {}).get("list", []):
        advisory = entry.get("advisory", {})
        add(
            "vulnerability",
            entry.get("package", {}).get("name", "?"),
            entry.get("package", {}).get("version", "?"),
            advisory.get("id", "?"),
            entry.get("versions", {}).get("patched", [{}])[0].get("version", "")
            if entry.get("versions", {}).get("patched")
            else "no patched version",
        )
    for group, entries in data.get("warnings", {}).items():
        for entry in entries:
            advisory = entry.get("advisory", {})
            add(
                group,
                entry.get("package", {}).get("name", "?"),
                entry.get("package", {}).get("version", "?"),
                advisory.get("id", "?"),
                advisory.get("informational", "") or group,
            )
elif kind == "osv":
    for result in data.get("results", []):
        for package in result.get("packages", []):
            pkg = package.get("package", {})
            for vuln in package.get("vulnerabilities", []):
                marks = {
                    affected.get("database_specific", {}).get("informational")
                    for affected in vuln.get("affected", [])
                }
                # Every source must agree it is unmaintained; anything else is a red flag.
                informational = marks == {"unmaintained"}
                add(
                    "unmaintained" if informational else "vulnerability",
                    pkg.get("name", "?"),
                    pkg.get("version", "?"),
                    vuln.get("id", "?"),
                    vuln.get("summary", "")[:70],
                )
else:
    print(f"{kind}: unknown scanner")
    raise SystemExit(2)

for line in exempt:
    print(f"exempt (unmaintained, recorded): {line}")
for line in red:
    print(f"RED: {line}")
if not red:
    print(f"{kind}: no vulnerability/unsound/yanked finding ({len(exempt)} unmaintained exempt)")
raise SystemExit(1 if red else 0)
PY
}

rc=0

echo "== cargo audit (RustSec, db=$DB)"
if ! cargo audit --db "$DB" --no-fetch --stale --json > "$tmp/audit.json" 2>"$tmp/audit.err"; then
  # Exit 1 normally means "findings"; the JSON still parses and is the authority on the
  # category. Anything else (bad DB, lockfile problem) leaves no JSON: that is a failure too.
  if [ ! -s "$tmp/audit.json" ]; then
    echo "cargo audit failed without a report:" >&2
    sed -n '1,20p' "$tmp/audit.err" >&2
    rc=1
  fi
fi
[ -s "$tmp/audit.json" ] && { classify cargo-audit "$tmp/audit.json" || rc=1; }

echo "== osv-scanner (OSV.dev)"
osv_status=0
osv-scanner scan --lockfile Cargo.lock --format json > "$tmp/osv.json" 2>"$tmp/osv.err" || osv_status=$?
# 0/1 = scan ran (1 means findings); >=2 = the tool itself failed or had no network.
if [ "$osv_status" -ge 2 ] || [ ! -s "$tmp/osv.json" ]; then
  echo "osv-scanner did not complete (exit $osv_status):" >&2
  sed -n '1,20p' "$tmp/osv.err" >&2
  rc=1
else
  classify osv "$tmp/osv.json" || rc=1
fi

if [ "$rc" -eq 0 ]; then
  echo "AUDIT OK (no vulnerability/unsound/yanked; unmaintained recorded above)"
else
  echo "AUDIT RED (see the RED lines above)" >&2
fi
exit "$rc"
