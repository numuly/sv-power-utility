#!/usr/bin/env bash
# Enforce TASKS C3: the policy files have exactly ONE reader.
#
# Background: `/var/lib/sv/mode`, `/var/lib/sv/tier`, the fan source and the manual marker
# used to be parsed by Rust (three-state), by two shell scripts and by three Python scripts
# with three different fallbacks. That is how "mode=system hands the fan back to quiet" and
# "a corrupt tier reads as power-saver in one place and balanced in another" happen.
#
# Allowed readers:
#   crates/sv-core/src/policy.rs      the classifiers (pure; no I/O)
#   crates/sv-client/src/paths.rs     the shared policy-file reader
#   crates/sv-client/src/state.rs     the ONE snapshot reader (`sv policy`)
#   crates/sv/src/host.rs             the governor's Host port
#   crates/sv-hw/src/server.rs        the DISPLAY-only `effective_tier` field
#
# Everything else -- including `crates/sv/src/cli.rs` -- must call `sv_client` (or run
# `sv policy`), never read these files itself. Exit 0 = "POLICY SINGLE SOURCE OK".
#
# ONE documented exception: the sentinel's safety fallback (TASKS S2). When `sv policy` itself
# cannot run, the watchdog may read the mode file directly -- a sentinel that goes dormant
# because the binary it watches is broken is not a watchdog. The exception is a marker comment
# (`safety-fallback: sentinel`) on the same line, and this script names it here so a second
# one cannot be added quietly.
set -uo pipefail

ROOT="${SPS_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}"
FAILS=0
fail() { printf 'FAIL: %s\n' "$*" >&2; FAILS=$((FAILS + 1)); }

PATHS='/var/lib/sv/mode|/var/lib/sv/tier|/run/sv-sentinel/fan-source|/run/sv-sentinel/manual-fan'
READERS='cat([[:space:]]|$)|tr -d|read_text|read_to_string|open\(|\.read\(\)'

# --- 1. shell and Python must go through `sv policy` --------------------------------
while IFS= read -r hit; do
  [ -n "$hit" ] || continue
  file="${hit%%:*}"
  rest="${hit#*:}"
  text="${rest#*:}"
  # A comment may NAME the file (the docs in these scripts do); it must not READ it.
  case "${text#"${text%%[![:space:]]*}"}" in
    \#*) continue ;;
  esac
  # The single documented safety fallback (see the header).
  case "$text" in
    *"safety-fallback: sentinel"*) continue ;;
  esac
  if printf '%s\n' "$text" | grep -Eq "$READERS"; then
    fail "$file reads a policy file directly: ${text#"${text%%[![:space:]]*}"}"
  fi
done < <(grep -rnE "$PATHS" --include='*.sh' --include='*.py' "$ROOT/scripts" "$ROOT/sentinel" 2>/dev/null || true)

# --- 2. Rust: no reader outside the allowlist --------------------------------------
ALLOWED="crates/sv-core/src/policy.rs
crates/sv-client/src/paths.rs
crates/sv-client/src/state.rs
crates/sv/src/host.rs
crates/sv-hw/src/server.rs"
while IFS= read -r hit; do
  [ -n "$hit" ] || continue
  file="${hit%%:*}"
  rest="${hit#*:}"
  text="${rest#*:}"
  case "${text#"${text%%[![:space:]]*}"}" in
    //*) continue ;;
  esac
  rel="${file#"$ROOT"/}"
  if printf '%s\n' "$ALLOWED" | grep -qxF "$rel"; then
    continue    # an allowed reader, or a constant that is only declared there
  fi
  if printf '%s\n' "$text" | grep -Eq 'read_to_string|read_dir|File::open|std::fs::read'; then
    fail "$rel reads a policy path directly: ${text#"${text%%[![:space:]]*}"}"
  fi
done < <(grep -rnE "$PATHS" --include='*.rs' "$ROOT/crates" 2>/dev/null || true)

# --- 3. the CLI is a client, not a reader ------------------------------------------
# Everything before `#[cfg(test)]` is production code.
if awk '/#\[cfg\(test\)\]/{exit} /fs::read_to_string|fs::read_dir/{print}' \
    "$ROOT/crates/sv/src/cli.rs" | grep -q .; then
  fail "crates/sv/src/cli.rs reads files itself; it must call sv_client::paths/state"
fi

if [ "$FAILS" -ne 0 ]; then
  echo "POLICY SINGLE SOURCE FAILED ($FAILS)" >&2
  exit 1
fi

if [ "${1:-}" = "--self-test" ]; then
  # TASKS S4 (round 24): prove the checker can actually fail. A rule that has never been
  # seen to fail is a rule that may be matching nothing at all.
  TMP="$(mktemp -d /tmp/opencode/policy-self-test.XXXXXX)"
  trap 'rm -rf "$TMP"' EXIT
  mkdir -p "$TMP/crates/sv/src"
  cp -r "$ROOT/scripts" "$ROOT/sentinel" "$TMP"/
  # The planted line is assembled from variables so this script does not itself contain a
  # path and a reader on one line (it would be flagged by its own rule).
  READER=cat
  MODE_PATH=/var/lib/sv/mode
  printf 'PLANTED="$(%s %s)"\n' "$READER" "$MODE_PATH" >> "$TMP/scripts/zz-planted.sh"
  if SPS_ROOT="$TMP" bash "$0" >/dev/null 2>&1; then
    echo "POLICY SINGLE SOURCE SELF-TEST FAILED: a planted read passed" >&2
    exit 1
  fi
  rm -f "$TMP/scripts/zz-planted.sh"
  if ! SPS_ROOT="$TMP" bash "$0" >/dev/null 2>&1; then
    echo "POLICY SINGLE SOURCE SELF-TEST FAILED: the clean copy failed" >&2
    exit 1
  fi
  echo "POLICY SINGLE SOURCE SELF-TEST OK"
  exit 0
fi

echo "POLICY SINGLE SOURCE OK"
