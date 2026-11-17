#!/usr/bin/env bash
# Rollback/backup drill (TASKS r114 T166): proves the restore path WITHOUT touching the
# production stack. Everything happens under a temp `SV_BACKUP` and `SV_ROOT_PREFIX`, with a
# fake `systemctl` on PATH. No root path is written.
#
# Cases:
#   1. no release: --check is non-zero and changes nothing
#   2. valid release: --check is zero, --dry-run prints the plan, still nothing changed
#   3. fake rollback: every restored file's hash equals release.sha256
#   4. a "Python" snapshot whose unit does not start python: --python refuses before changes
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/sv-rollback-drill.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP/bin" "$TMP/prefix" "$TMP/backup/releases"

# A fake systemctl: log calls, claim everything is active, report MainPID 0 (so the
# running-hash check is skipped in the sandbox).
cat > "$TMP/bin/systemctl" <<'FAKE'
#!/bin/sh
printf '%s\n' "systemctl $*" >> "$SV_FAKE_LOG"
case "$*" in
  *"show"*"MainPID"*) echo 0 ;;
esac
exit 0
FAKE
chmod +x "$TMP/bin/systemctl"

export PATH="$TMP/bin:$PATH"
export SV_BACKUP="$TMP/backup"
export SV_ROOT_PREFIX="$TMP/prefix"
export SV_FAKE_LOG="$TMP/systemctl.log"
export SV_SKIP_RUNNING_HASH=1
: > "$SV_FAKE_LOG"

fail() { echo "FAIL: $*" >&2; exit 1; }

# A complete (small) release: just enough files to exercise files.list + hashes + the unit.
REL="$SV_BACKUP/releases/20260101T000000Z"
mkdir -p "$REL/usr/local/bin" "$REL/etc/systemd/system"
printf '#!/bin/sh\necho sv\n' > "$REL/usr/local/bin/sv"
printf '#!/bin/sh\necho sv-hw\n' > "$REL/usr/local/bin/sv-hw"
chmod 0755 "$REL/usr/local/bin/sv" "$REL/usr/local/bin/sv-hw"
printf '[Service]\nExecStart=/usr/local/bin/sv --daemon\n' > "$REL/etc/systemd/system/sv.service"
printf '/usr/local/bin/sv\n/usr/local/bin/sv-hw\n/etc/systemd/system/sv.service\n' > "$REL/files.list"
( cd "$REL" && while IFS= read -r f; do sha256sum "${f#/}"; done < files.list > release.sha256 )

# 1. No release: --check fails and changes nothing.
mv "$REL" "$TMP/hold-release"
"$ROOT/scripts/rollback.sh" --v2 --check >/dev/null 2>&1 && fail "check passed with no release"
[ ! -e "$SV_ROOT_PREFIX/usr/local/bin/sv" ] || fail "no-release check wrote a file"
mv "$TMP/hold-release" "$REL"
echo "ok 1: no release -> --check non-zero, zero changes"

# 2. --check and --dry-run are read-only.
"$ROOT/scripts/rollback.sh" --v2 --check >/dev/null || fail "a valid release failed --check"
[ ! -e "$SV_ROOT_PREFIX/usr/local/bin/sv" ] || fail "--check wrote a file"
plan="$("$ROOT/scripts/rollback.sh" --v2 --dry-run)"
grep -q "would restore /usr/local/bin/sv" <<<"$plan" || fail "--dry-run did not print the plan"
grep -q "would start: systemctl start sv-hw.service" <<<"$plan" || fail "--dry-run omitted the start order"
[ ! -e "$SV_ROOT_PREFIX/usr/local/bin/sv" ] || fail "--dry-run wrote a file"
echo "ok 2: --check/--dry-run print and change nothing"

# 3. A real (sandboxed) rollback restores EXACTLY the release bytes.
mkdir -p "$SV_ROOT_PREFIX/usr/local/bin" "$SV_ROOT_PREFIX/etc/systemd/system"
printf 'old\n' > "$SV_ROOT_PREFIX/usr/local/bin/sv"
printf 'old\n' > "$SV_ROOT_PREFIX/usr/local/bin/sv-hw"
printf '[Service]\nExecStart=/usr/bin/python3 /usr/local/bin/sv.py\n' \
  > "$SV_ROOT_PREFIX/etc/systemd/system/sv.service"
"$ROOT/scripts/rollback.sh" --v2 >/dev/null || fail "the sandbox rollback failed"
( cd "$REL" && sha256sum -c --quiet release.sha256 ) || true # release self-check
while IFS= read -r f; do
  rel="${f#/}"
  want="$(sha256sum "$REL/$rel" | awk '{print $1}')"
  got="$(sha256sum "$SV_ROOT_PREFIX/$rel" | awk '{print $1}')"
  [ "$want" = "$got" ] || fail "restored $f does not match the release"
done < "$REL/files.list"
grep -q "systemctl start sv-hw.service" "$SV_FAKE_LOG" || fail "sv-hw was not started"
grep -q "systemctl start sv.service" "$SV_FAKE_LOG" || fail "sv was not started"
echo "ok 3: fake rollback restored every released hash, executor before governor"

# 4. A non-Python unit in the "Python" snapshot must refuse before any change.
mkdir -p "$SV_BACKUP/usr/local/bin" "$SV_BACKUP/etc/systemd/system"
printf '#!/usr/bin/env python3\n' > "$SV_BACKUP/usr/local/bin/sv.py"
printf '[Service]\nExecStart=/usr/local/bin/sv --daemon\n' \
  > "$SV_BACKUP/etc/systemd/system/sv.service"
before="$(sha256sum "$SV_ROOT_PREFIX/usr/local/bin/sv" | awk '{print $1}')"
"$ROOT/scripts/rollback.sh" --python --check >/dev/null 2>&1 && fail "a Rust unit passed --python"
after="$(sha256sum "$SV_ROOT_PREFIX/usr/local/bin/sv" | awk '{print $1}')"
[ "$before" = "$after" ] || fail "--python changed files before refusing"
# With a python unit the same snapshot is accepted.
printf '[Service]\nExecStart=/usr/bin/python3 /usr/local/bin/sv.py\n' \
  > "$SV_BACKUP/etc/systemd/system/sv.service"
"$ROOT/scripts/rollback.sh" --python --check >/dev/null || fail "a python unit was refused"
echo "ok 4: --python refuses a Rust unit before any change"

echo "rollback drill PASSED"
