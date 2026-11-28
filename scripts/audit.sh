#!/usr/bin/env bash
# On-demand supply-chain audit (NOT part of the offline gate).
#
# The gate (scripts/run-all-tests.sh) is --offline --locked. This wrapper is the separate,
# network-capable check:
#   scripts/audit.sh             # cargo audit + osv-scanner against the local DB
#   scripts/audit.sh --refresh   # refresh the RustSec DB via gh-proxy first
#   scripts/audit.sh --self-test # inline fake JSON: known exemptions pass, new/vuln fail
#
# This box blocks GitHub git-over-HTTPS, so `cargo audit` cannot clone the advisory DB.
# --refresh downloads the tarball through gh-proxy.com; the DB lives in ~/.cargo/advisory-db.
#
# TASKS r66 T74: the audit USED to report success while missing advisories, in two ways:
#   * the DB was refreshed into $SV_ADVISORY_DB but `cargo audit` was called without `--db`,
#     so it read the DEFAULT database (1403 advisories) instead of the fresh one (1516);
#   * `osv-scanner ... || true` threw its exit code away.
#
# TASKS r149 S1: `unmaintained` is NOT a blanket exemption. Exactly three advisory IDs are
# pinned below (they are the 2026-11-19 zbus/ksni tray chain, no CVE). A new unmaintained
# finding is RED until someone reviews it and adds it here with a reason; a known ID on a
# DIFFERENT crate is RED too. vulnerability/unsound/yanked is always RED.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DB="${SV_ADVISORY_DB:-$HOME/.cargo/advisory-db}"
REFRESH=0
SELFTEST=0
case "${1:-}" in
  --refresh) REFRESH=1 ;;
  --self-test) SELFTEST=1 ;;
  "") ;;
  *) echo "usage: $0 [--refresh|--self-test]" >&2; exit 2 ;;
esac

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# The pinned exemptions: `<advisory id>|<crate>|<reason>`. Keep this list literal: it is the
# contract. Re-review only when a new audit finding appears.
KNOWN_UNMAINTAINED='RUSTSEC-2026-0371|zbus_names|unmaintained; tray chain ksni->zbus 5; no CVE
RUSTSEC-2026-0370|zvariant|unmaintained; tray chain ksni->zbus 5; no CVE
RUSTSEC-2026-0372|zvariant_derive|unmaintained; tray chain ksni->zbus 5; no CVE'
printf '%s\n' "$KNOWN_UNMAINTAINED" > "$tmp/known-unmaintained.txt"

# Classify one scanner's JSON. Both scanners are asked for machine-readable output so the
# exit code reflects the CATEGORY of the finding, not "did it print anything".
#   red     = vulnerability / unsound / yanked, OR an unmaintained advisory not pinned above
#   exempt  = a pinned unmaintained advisory (recorded)
classify() { # <cargo-audit|osv> <json file> <known file>
  python3 - "$1" "$2" "$3" <<'PY'
import json
import sys

kind, json_path, known_path = sys.argv[1], sys.argv[2], sys.argv[3]
try:
    with open(json_path, encoding="utf-8") as handle:
        data = json.load(handle)
except (OSError, ValueError) as err:
    print(f"{kind}: cannot parse its JSON: {err}")
    raise SystemExit(2)

known = {}
with open(known_path, encoding="utf-8") as handle:
    for line in handle:
        parts = line.rstrip("\n").split("|", 2)
        if len(parts) >= 2:
            known[parts[0]] = parts[1]

red = []
exempt = []


def add(kind_name, package, version, advisory, note):
    line = f"{package} {version} {advisory}"
    if note:
        line += f" ({note})"
    if kind_name != "unmaintained":
        red.append(line)
    elif known.get(advisory) == package:
        exempt.append(line)
    else:
        # TASKS r149 S1: a NEW unmaintained is not silently accepted.
        red.append(
            f"UNMAINTAINED-NOT-KNOWN: {line} -- review it, then pin it in "
            f"scripts/audit.sh KNOWN_UNMAINTAINED with a reason"
        )


if kind == "cargo-audit":
    for entry in data.get("vulnerabilities", {}).get("list", []):
        advisory = entry.get("advisory", {})
        patched = entry.get("versions", {}).get("patched") or []
        add(
            "vulnerability",
            entry.get("package", {}).get("name", "?"),
            entry.get("package", {}).get("version", "?"),
            advisory.get("id", "?"),
            patched[0].get("version", "") if patched else "no patched version",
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
    print(f"exempt (pinned unmaintained): {line}")
for line in red:
    print(f"RED: {line}")
if not red:
    print(f"{kind}: no vulnerability/unsound/yanked finding ({len(exempt)} pinned unmaintained)")
raise SystemExit(1 if red else 0)
PY
}

run_self_test() {
  local fail=0
  # 1) exactly the three pinned advisories -> pass.
  cat > "$tmp/known3.json" <<'JSON'
{"vulnerabilities":{"list":[]},"warnings":{"unmaintained":[
 {"package":{"name":"zbus_names","version":"4.3.4"},"advisory":{"id":"RUSTSEC-2026-0371","informational":"unmaintained"}},
 {"package":{"name":"zvariant","version":"5.15.0"},"advisory":{"id":"RUSTSEC-2026-0370","informational":"unmaintained"}},
 {"package":{"name":"zvariant_derive","version":"5.15.0"},"advisory":{"id":"RUSTSEC-2026-0372","informational":"unmaintained"}}
]}}
JSON
  if ! classify cargo-audit "$tmp/known3.json" "$tmp/known-unmaintained.txt" > "$tmp/known3.out" 2>&1; then
    echo "SELF-TEST FAILED: the three pinned advisories were rejected" >&2
    sed -n '1,20p' "$tmp/known3.out" >&2
    fail=1
  fi
  if ! grep -q "3 pinned unmaintained" "$tmp/known3.out"; then
    echo "SELF-TEST FAILED: the pinned-three report is wrong" >&2
    sed -n '1,20p' "$tmp/known3.out" >&2
    fail=1
  fi

  # 2) a fourth, unknown unmaintained -> must fail.
  cat > "$tmp/known4.json" <<'JSON'
{"vulnerabilities":{"list":[]},"warnings":{"unmaintained":[
 {"package":{"name":"zbus_names","version":"4.3.4"},"advisory":{"id":"RUSTSEC-2026-0371","informational":"unmaintained"}},
 {"package":{"name":"zvariant","version":"5.15.0"},"advisory":{"id":"RUSTSEC-2026-0370","informational":"unmaintained"}},
 {"package":{"name":"zvariant_derive","version":"5.15.0"},"advisory":{"id":"RUSTSEC-2026-0372","informational":"unmaintained"}},
 {"package":{"name":"newdep","version":"1.0.0"},"advisory":{"id":"RUSTSEC-2026-9999","informational":"unmaintained"}}
]}}
JSON
  if classify cargo-audit "$tmp/known4.json" "$tmp/known-unmaintained.txt" > "$tmp/known4.out" 2>&1; then
    echo "SELF-TEST FAILED: a fourth unmaintained passed" >&2
    fail=1
  fi
  if ! grep -q "UNMAINTAINED-NOT-KNOWN: newdep 1.0.0 RUSTSEC-2026-9999" "$tmp/known4.out"; then
    echo "SELF-TEST FAILED: the fourth unmaintained was not named" >&2
    sed -n '1,20p' "$tmp/known4.out" >&2
    fail=1
  fi

  # 3) a vulnerability -> must fail.
  cat > "$tmp/vuln.json" <<'JSON'
{"vulnerabilities":{"list":[
 {"package":{"name":"badcrate","version":"0.1.0"},"advisory":{"id":"RUSTSEC-2026-0001"},
  "versions":{"patched":[{"version":"0.1.1"}]}}
]},"warnings":{}}
JSON
  if classify cargo-audit "$tmp/vuln.json" "$tmp/known-unmaintained.txt" > "$tmp/vuln.out" 2>&1; then
    echo "SELF-TEST FAILED: a vulnerability passed" >&2
    fail=1
  fi
  if ! grep -q "RED: badcrate 0.1.0 RUSTSEC-2026-0001" "$tmp/vuln.out"; then
    echo "SELF-TEST FAILED: the vulnerability was not named" >&2
    sed -n '1,20p' "$tmp/vuln.out" >&2
    fail=1
  fi

  # 4) osv: the same three pinned advisories pass, an unknown one fails.
  cat > "$tmp/osv3.json" <<'JSON'
{"results":[{"packages":[{"package":{"name":"zvariant","version":"5.15.0"},
 "vulnerabilities":[{"id":"RUSTSEC-2026-0370","affected":[{"database_specific":{"informational":"unmaintained"}}]}]}]}]}
JSON
  if ! classify osv "$tmp/osv3.json" "$tmp/known-unmaintained.txt" > "$tmp/osv3.out" 2>&1; then
    echo "SELF-TEST FAILED: osv pinned unmaintained was rejected" >&2
    sed -n '1,20p' "$tmp/osv3.out" >&2
    fail=1
  fi
  cat > "$tmp/osv4.json" <<'JSON'
{"results":[{"packages":[{"package":{"name":"newdep","version":"1.0.0"},
 "vulnerabilities":[{"id":"RUSTSEC-2026-9999","affected":[{"database_specific":{"informational":"unmaintained"}}]}]}]}]}
JSON
  if classify osv "$tmp/osv4.json" "$tmp/known-unmaintained.txt" > "$tmp/osv4.out" 2>&1; then
    echo "SELF-TEST FAILED: osv accepted a new unmaintained" >&2
    fail=1
  fi

  if [ "$fail" -ne 0 ]; then
    echo "AUDIT SELF-TEST FAILED" >&2
    exit 1
  fi
  echo "AUDIT SELF-TEST PASSED (3 pinned pass; 4th unmaintained and vulnerability fail; osv too)"
}

if [ "$SELFTEST" -eq 1 ]; then
  run_self_test
  exit 0
fi

for tool in cargo-audit osv-scanner python3; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "missing $tool; install the official prebuilt release (see the rust-audit skill)" >&2
    exit 1
  }
done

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
[ -s "$tmp/audit.json" ] && { classify cargo-audit "$tmp/audit.json" "$tmp/known-unmaintained.txt" || rc=1; }

echo "== osv-scanner (OSV.dev)"
osv_status=0
osv-scanner scan --lockfile Cargo.lock --format json > "$tmp/osv.json" 2>"$tmp/osv.err" || osv_status=$?
# 0/1 = scan ran (1 means findings); >=2 = the tool itself failed or had no network.
if [ "$osv_status" -ge 2 ] || [ ! -s "$tmp/osv.json" ]; then
  echo "osv-scanner did not complete (exit $osv_status):" >&2
  sed -n '1,20p' "$tmp/osv.err" >&2
  rc=1
else
  classify osv "$tmp/osv.json" "$tmp/known-unmaintained.txt" || rc=1
fi

if [ "$rc" -eq 0 ]; then
  echo "AUDIT OK (no vulnerability/unsound/yanked; pinned unmaintained recorded above)"
else
  echo "AUDIT RED (see the RED lines above)" >&2
fi
exit "$rc"
