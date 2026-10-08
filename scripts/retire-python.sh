#!/usr/bin/env bash
# Retire the Python executor (ROADMAP §23, E5), or bring it back.
#
#   sudo scripts/retire-python.sh              # retire
#   sudo scripts/retire-python.sh --unretire   # bring it back
#
# "Retired" here means MASKED, not just stopped and disabled. Disabling removes the
# boot/resume symlinks; masking makes the unit impossible to start at all -- so nothing
# (a stale dependency, a resume unit, an operator's muscle memory) can turn it into a
# second EC writer. The soak confirmed it stayed inactive+disabled for 24 h; masking is
# what makes that a property of the system rather than a coincidence.
#
# The FILES stay installed on purpose: they are the rollback. Removing them is a separate,
# later decision, and it is the only part that would make the Python unrecoverable.
set -uo pipefail

PY_UNIT=panafanpwrd-ppd.service
PY_RESUME=panafanpwrd-resume.service
HW_UNIT=nagi-hw.service
GOV_UNIT=nagi.service
SENTINEL=nagi-sentinel.timer
SOCK=/run/nagi-hw/nagi.sock
ARCHIVE=/root/nagi-v2-backup/retired
# `systemctl mask` writes a /dev/null symlink at this path, so a local OVERRIDE file
# sitting there makes masking fail outright -- which is exactly what happened, and the
# executor started when the script then tried to prove it could not. This machine has such
# an override (it carries two documented upstream workarounds), so it is moved into the
# archive first and restored by --unretire.
OVERRIDE=/etc/systemd/system/panafanpwrd-ppd.service

[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }

state() {
  echo "-- units (python / resume / hw / governor / sentinel) --"
  for u in "$PY_UNIT" "$PY_RESUME" "$HW_UNIT" "$GOV_UNIT" "$SENTINEL"; do
    printf '   %-30s %s/%s\n' "$u" "$(systemctl is-enabled "$u" 2>&1)" "$(systemctl is-active "$u" 2>&1)"
  done
}

verify_retired() {
  echo "-- can anything start the Python executor? --"
  if systemctl start "$PY_UNIT" 2>/dev/null; then
    echo "   FAIL: it started -- that is a second writer waiting to happen"
    systemctl stop "$PY_UNIT" 2>/dev/null
    return 1
  fi
  echo "   start refused (masked) OK"
  echo "-- is the taken-over stack still governing? --"
  if ! systemctl is-active --quiet "$HW_UNIT" "$GOV_UNIT"; then
    echo "   FAIL: the Rust stack is not up"
    return 1
  fi
  if [ ! -S "$SOCK" ]; then
    echo "   FAIL: $SOCK is missing"
    return 1
  fi
  /usr/local/bin/nagi --config /etc/nagi.conf status 2>/dev/null \
    | python3 -c 'import json,sys; d=json.load(sys.stdin); print("   mode", d["mode"], "| authoritative", d["authoritative"], "| claim", d["fan"])'
  echo "-- one listener only --"
  ss -xlp 2>/dev/null | grep -c "panafanpwr.sock" | sed 's/^/   old-socket listeners: /'
}

case "${1:-}" in
  "")
    echo "== retire the Python executor =="
    systemctl stop "$PY_UNIT" "$PY_RESUME" 2>/dev/null
    systemctl disable "$PY_UNIT" "$PY_RESUME" 2>/dev/null
    if [ -f "$OVERRIDE" ]; then
      mkdir -p "$ARCHIVE"
      mv "$OVERRIDE" "$ARCHIVE/panafanpwrd-ppd.service"
      echo "   archived the local override -> $ARCHIVE/panafanpwrd-ppd.service"
      systemctl daemon-reload
    fi
    systemctl mask "$PY_UNIT" "$PY_RESUME" 2>&1 | sed 's/^/   /'
    state
    echo
    verify_retired || exit 1
    ;;
  --unretire)
    echo "== unretire the Python executor =="
    systemctl unmask "$PY_UNIT" "$PY_RESUME" 2>/dev/null
    if [ -f "$ARCHIVE/panafanpwrd-ppd.service" ]; then
      mv "$ARCHIVE/panafanpwrd-ppd.service" "$OVERRIDE"
      echo "   restored the local override"
      systemctl daemon-reload
    fi
    echo "   it stays DISABLED (enable it deliberately if you are rolling back)"
    state
    ;;
  *)
    echo "usage: retire-python.sh [--unretire]" >&2
    exit 2
    ;;
esac
