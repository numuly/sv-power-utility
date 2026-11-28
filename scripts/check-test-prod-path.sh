#!/usr/bin/env bash
# r200 S1: prove a test does not write a PRODUCTION policy path.
#
# The gate runs as root, so a test whose GovernorConfig forgot an override could silently write
# /run/sv-sentinel/auto-tier and pollute `sv policy`/soak rows. The live governor ALSO rewrites
# that file every 60 s with a VALID record, so an exact mtime comparison would be a false alarm.
# The contract checked here is: the test's poison string must never appear, and any change must
# still be a valid governor-authored `tier=...` record.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PROD="${SV_TEST_PROD_PATH:-/run/sv-sentinel/auto-tier}"
POISON='not a record'

guard_path() { # <path> <command...>
  local path="$1"; shift
  local before after rc
  [ -e "$path" ] || { echo "FAIL: guard path missing: $path" >&2; return 1; }
  before="$(sha256sum "$path" | cut -d' ' -f1)"
  "$@"
  rc=$?
  after="$(sha256sum "$path" | cut -d' ' -f1)"
  if grep -qxF "$POISON" "$path"; then
    echo "FAIL: the test wrote '$POISON' into PRODUCTION path $path" >&2
    return 1
  fi
  if [ "$before" != "$after" ] && ! grep -q '^tier=' "$path"; then
    echo "FAIL: PRODUCTION path $path changed to an unrecognised record" >&2
    return 1
  fi
  return "$rc"
}

if [ "${1:-}" = "--self-test" ]; then
  tmp="$(mktemp /tmp/opencode/test-prod-guard.XXXXXX)"
  trap 'rm -f "$tmp"' EXIT
  printf 'tier=balanced\n' > "$tmp"
  if guard_path "$tmp" bash -c 'printf "not a record\\n" > "$1"' -- "$tmp" >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: an injected poison write was not detected" >&2
    exit 1
  fi
  printf 'tier=balanced\n' > "$tmp"
  if ! guard_path "$tmp" true >/dev/null 2>&1; then
    echo "SELF-TEST FAILED: a clean run was rejected" >&2
    exit 1
  fi
  echo "TEST PROD PATH SELF-TEST OK"
  exit 0
fi

fail=0
if ! guard_path "$PROD" cargo test --manifest-path "$ROOT/Cargo.toml" --offline --locked -p sv \
    a_bad_policy_file_is_named_in_the_human_policy_output -- --test-threads=1; then
  fail=1
fi
if [ "$fail" -ne 0 ]; then
  echo "TEST PROD PATH CHECK FAILED" >&2
  exit 1
fi
echo "TEST PROD PATH CHECK OK"
