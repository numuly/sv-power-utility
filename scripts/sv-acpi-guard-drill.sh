#!/usr/bin/env bash
# Isolated drill for scripts/sv-acpi-guard.sh (the acpi_call repair path).
#
# The unit is the only thing that heals a deleted /usr/src/acpi_call-* after an upgrade, and
# its failure mode is silent (a log line, then sv-hw fails). This drill stubs rpm/dkms/modprobe
# and points every path at a temp dir, so the branch logic is tested without touching /usr/src,
# /etc or /proc.
#
# Cases:
#   1. module missing + no cached rpm        -> exit 1, names the missing cache
#   2. module missing + matching cache+src   -> dkms + modprobe, exit 0, loader conf written
#   3. module missing + stale cached rpm     -> exit 1, names both versions (does not build)
#   4. module loaded + loader conf missing   -> restores the conf, exit 0 (no modprobe)
#   5. Debian layout (acpi-call-<ver>) + no rpm cache -> dkms + modprobe, exit 0
#   6. Debian layout, no rpm at all, version from dkms status -> dkms + modprobe, exit 0
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
GUARD="$ROOT/scripts/sv-acpi-guard.sh"
SB="$(mktemp -d /tmp/opencode/sv-acpi-guard-drill.XXXXXX)"
BIN="$SB/bin"
mkdir -p "$BIN"

FAILS=0
fail() { printf '   FAIL: %s\n' "$*" >&2; FAILS=$((FAILS + 1)); }
ok() { printf '   ok: %s\n' "$*"; }

cat > "$BIN/rpm" <<'EOF'
#!/usr/bin/env bash
# -qp queries the cached FILE; plain -q queries the installed package.
[ "${DRILL_NO_RPM:-0}" -eq 1 ] && exit 1
if [[ "$*" == *-qp* ]]; then echo "${DRILL_CACHED_VER:-1.2.2}"; else echo "${DRILL_INSTALLED_VER:-1.2.2}"; fi
EOF
cat > "$BIN/dkms" <<'EOF'
#!/usr/bin/env bash
if [[ "$*" == status* ]]; then echo "${DRILL_DKMS_STATUS:-}"; exit 0; fi
echo "dkms $*" >> "${DRILL_LOG:-/dev/null}"
exit "${DRILL_DKMS_RC:-0}"
EOF
cat > "$BIN/modprobe" <<'EOF'
#!/usr/bin/env bash
echo "modprobe $*" >> "${DRILL_LOG:-/dev/null}"
[ "${DRILL_MODPROBE_OK:-1}" -eq 1 ] || exit 1
[ -n "${DRILL_PROC:-}" ] && : > "$DRILL_PROC"
exit 0
EOF
cat > "$BIN/logger" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "${DRILL_LOG:-/dev/null}"
EOF
chmod +x "$BIN"/*

export DRILL_LOG="$SB/drill.log"
PROC="$SB/call"
CONF="$SB/modules-load.conf"
SRC="$SB/src"
CACHE="$SB/cache.rpm"

reset_case() {
  : > "$DRILL_LOG"
  rm -rf "$PROC" "$CONF" "$SRC" "$CACHE" "$SB/srcroot"
}

# Run the guard with every path redirected into the sandbox. `rc` is captured without `set -e`.
run_guard() {
  local rc=0
  env \
    PATH="$BIN:$PATH" \
    DRILL_LOG="$DRILL_LOG" DRILL_PROC="$PROC" \
    SV_ACPI_PROC="$PROC" SV_ACPI_CONF="$CONF" SV_ACPI_SRC="${DRILL_SRC-$SRC}" \
    SV_ACPI_SRC_ROOT="${DRILL_SRC_ROOT:-}" \
    SV_ACPI_CACHED_RPM="$CACHE" SV_ACPI_EXTRACT_ROOT="$SB/root" \
    DRILL_CACHED_VER="${DRILL_CACHED_VER:-1.2.2}" \
    DRILL_INSTALLED_VER="${DRILL_INSTALLED_VER:-1.2.2}" \
    DRILL_NO_RPM="${DRILL_NO_RPM:-0}" \
    DRILL_DKMS_STATUS="${DRILL_DKMS_STATUS:-}" \
    DRILL_MODPROBE_OK="${DRILL_MODPROBE_OK:-1}" \
    DRILL_DKMS_RC="${DRILL_DKMS_RC:-0}" \
    bash "$GUARD" >"$SB/out" 2>&1 || rc=$?
  return "$rc"
}

expect_rc() {
  local want="$1" label="$2" got="$3"
  if [ "$got" -eq "$want" ]; then
    ok "$label (exit $got)"
  else
    fail "$label: expected exit $want, got $got"
    sed 's/^/     /' "$SB/out" || true
  fi
}

expect_out() {
  if grep -q -- "$1" "$SB/out"; then
    ok "output says: $2"
  else
    fail "output missing '$2'"
    sed 's/^/     /' "$SB/out" || true
  fi
}

echo "== case: missing module and no cached rpm"
reset_case
rc=0; DRILL_MODPROBE_OK=0 run_guard || rc=$?
expect_rc 1 "refuses to claim a repair" "$rc"
expect_out "no cached package" "names the missing cache"
expect_out "still missing" "names the final failure"

echo "== case: matching cache and source restore path"
reset_case
mkdir -p "$SRC"
: > "$CACHE"
rc=0; run_guard || rc=$?
expect_rc 0 "repairs and loads" "$rc"
[ -e "$PROC" ] && ok "modprobe created the mailbox path" || fail "the mailbox was not created"
[ "$(cat "$CONF" 2>/dev/null || true)" = "acpi_call" ] && ok "loader conf written" || fail "loader conf missing"
grep -q "dkms autoinstall" "$DRILL_LOG" && ok "dkms was asked to build" || fail "dkms was not called"

echo "== case: stale cache (must not build the wrong module)"
reset_case
: > "$CACHE"
rc=0
DRILL_CACHED_VER=1.2.1 DRILL_INSTALLED_VER=1.2.2 DRILL_MODPROBE_OK=0 run_guard || rc=$?
expect_rc 1 "refuses the stale cache" "$rc"
expect_out "cache holds 1.2.1" "names the stale version"
expect_out "installed: 1.2.2" "names the installed version"
if grep -q "dkms " "$DRILL_LOG"; then fail "dkms must not run on a version mismatch"; else ok "dkms skipped"; fi

echo "== case: module loaded but loader conf deleted"
reset_case
: > "$PROC"
rc=0; run_guard || rc=$?
expect_rc 0 "restores the conf only" "$rc"
[ "$(cat "$CONF" 2>/dev/null || true)" = "acpi_call" ] && ok "loader conf restored" || fail "loader conf not restored"
if grep -q "modprobe " "$DRILL_LOG"; then fail "a loaded module must not be modprobe'd again"; else ok "modprobe skipped"; fi

echo "== case: Debian source layout (acpi-call-*) and no rpm cache"
reset_case
mkdir -p "$SB/srcroot/acpi-call-1.2.2"
rc=0; DRILL_SRC="" DRILL_SRC_ROOT="$SB/srcroot" DRILL_NO_RPM=1 run_guard || rc=$?
expect_rc 0 "repairs from the Debian source tree" "$rc"
[ -e "$PROC" ] && ok "modprobe created the mailbox path" || fail "the mailbox was not created"
grep -q "dkms autoinstall" "$DRILL_LOG" && ok "dkms was asked to build" || fail "dkms was not called"

echo "== case: Debian layout with no rpm and a version from dkms status"
reset_case
mkdir -p "$SB/srcroot/acpi-call-1.3.0"
rc=0; DRILL_SRC="" DRILL_SRC_ROOT="$SB/srcroot" DRILL_NO_RPM=1 \
  DRILL_DKMS_STATUS="acpi-call/1.3.0, 7.3.4+deb13-amd64, x86_64: installed" \
  run_guard || rc=$?
expect_rc 0 "uses the dkms version" "$rc"
grep -q "dkms autoinstall" "$DRILL_LOG" && ok "dkms was asked to build" || fail "dkms was not called"

if [ "$FAILS" -ne 0 ]; then
  echo "ACPI GUARD DRILL FAILED ($FAILS)" >&2
  exit 1
fi
echo "ACPI GUARD DRILL OK (6 cases); sandbox: $SB"
