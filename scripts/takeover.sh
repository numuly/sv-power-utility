#!/usr/bin/env bash
# Take the EC write path over to the Rust executor, or hand it back (ROADMAP §15).
#
#   sudo scripts/takeover.sh              # take over: stop the Python executor, start nagi-hw
#   sudo scripts/takeover.sh --rollback   # hand back: stop nagi-hw, start the Python executor
#
# The two directions are symmetric on purpose: the design's acceptance is that the Python
# executor can be brought back in SECONDS (DESIGN §13.5 step 3), so the rollback is a
# first-class path, not an afterthought.
#
# Both directions also retarget the SENTINEL's fallback, which is the subtle part:
#   * while the Python executor is authoritative, a sentinel trip must bring IT back;
#   * after the takeover it must bring back *the* executor, which is now nagi-hw.
# Leaving the fallback on the Python unit after a takeover would make a trip start a
# SECOND writer while nagi-hw is running -- the one thing this design forbids.
set -euo pipefail

ROOT=/root/sv1/nagi
PY_UNIT=panafanpwrd-ppd.service
HW_UNIT=nagi-hw.service
GOV_UNIT=nagi.service
CONF=/etc/nagi.conf
# NOTE (2026-10-07): this script must NOT write to /etc/panafanpwrd.conf. It did, to make
# the CLI (and therefore the sentinel's fail-safe) follow the new socket — and the UPSTREAM
# DAEMON REFUSED TO START with that section present, leaving the machine with no executor
# at all. The right fix is on the sentinel side: give its `nagi` call an explicit
# `--config /etc/nagi.conf` (the CLI already accepts it). Never write into another
# program's config file to make your own tooling find you.
HW_SOCK=/run/nagi-hw/nagi.sock
PY_SOCK=/run/panafanpwr.sock
DROPIN=/etc/systemd/system/nagi-sentinel.service.d/40-fallback.conf

[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }

# If anything fails while one executor is stopped, the OTHER one must come back: the
# machine must never be left without an EC writer. (The first version of this script did
# exactly that: nagi-hw.service failed to start and the script aborted under `set -e`,
# leaving no executor at all.)
restore_on_failure=""
on_error() {
  local rc=$?
  if [ -n "$restore_on_failure" ]; then
    echo "!! failed while $restore_on_failure was stopped -- bringing it back" >&2
    systemctl start "$restore_on_failure" 2>/dev/null || true
  fi
  exit "$rc"
}
trap on_error ERR

point_the_governor_at() {   # the governor's config only -- see the note above
  local path=$1 f
  for f in "$CONF"; do
    # Rewrite EVERY socket line in place. Appending a second [governor] block used to
    # look equivalent (the parser keeps the last value), but it left a DUPLICATE key:
    # anything editing the first occurrence then silently leaves a stale override -- which
    # is exactly how stack-ab.py's old arm ended up pointed at the wrong socket.
    if grep -qE '^[[:space:]]*socket[[:space:]]*=' "$f" 2>/dev/null; then
      sed -i -E "s|^[[:space:]]*socket[[:space:]]*=.*|socket = $path|" "$f"
      sed -i "/^# set by scripts\/takeover.sh (ROADMAP §15): the socket the executor serves\./,+4d" "$f"
    else
      printf '\n[governor]\nsocket = %s\n' "$path" >> "$f"
    fi
    echo "   $f: socket = $path"
  done
}

retarget_sentinel_fallback() {
  mkdir -p "$(dirname "$DROPIN")"
  cat > "$DROPIN" <<EOF
# Written by scripts/takeover.sh (ROADMAP §15). The sentinel's trip must bring back
# whichever executor is authoritative; pointing it at the other one would start a
# SECOND writer while the current one is running.
[Service]
Environment=NAGI_SENTINEL_FALLBACK=$1
EOF
  systemctl daemon-reload
  echo "   sentinel fallback -> $1"
}

verify() {
  echo "-- units (python/hw/governor/sentinel) --"
  systemctl is-active "$PY_UNIT" "$HW_UNIT" "$GOV_UNIT" nagi-sentinel.timer || true
  local sock
  sock=$(awk -F'=' '/^[[:space:]]*socket[[:space:]]*=/{gsub(/ /,"",$2); print $2}' "$CONF" | tail -1)
  echo "-- socket in force: $sock --"
  ls -l "$sock" 2>/dev/null || echo "   (absent)"
  echo "-- who answers: nagi status --"
  /usr/local/bin/nagi status 2>&1 | head -3 || true
  echo "-- a write lands: set-fan-speed 60 then read PEN1 --"
  if /usr/local/bin/nagi fan-speed 60 >/dev/null 2>&1; then
    /usr/local/bin/nagi sensors 2>/dev/null | python3 -c 'import json,sys; print("   PEN1 =", json.load(sys.stdin)["aml"]["PEN1"])' || true
    /usr/local/bin/nagi fan-speed 0 >/dev/null 2>&1 || true
  else
    echo "   write FAILED"
  fi
}

case "${1:-}" in
  --rollback)
    echo "== rollback: $HW_UNIT -> $PY_UNIT =="
    systemctl disable --now "$HW_UNIT"
    restore_on_failure="$HW_UNIT"
    retarget_sentinel_fallback "$PY_UNIT"
    systemctl start "$PY_UNIT"
    systemctl is-active --quiet "$PY_UNIT" || { echo "!! $PY_UNIT did not come up" >&2; false; }
    restore_on_failure=""
    point_the_governor_at "$PY_SOCK"
    systemctl restart "$GOV_UNIT"
    sleep 3
    verify
    ;;
  "")
    echo "== takeover: $PY_UNIT -> $HW_UNIT =="
    systemctl stop "$PY_UNIT"
    restore_on_failure="$PY_UNIT"
    point_the_governor_at "$HW_SOCK"
    retarget_sentinel_fallback "$HW_UNIT"
    systemctl enable --now "$HW_UNIT"
    systemctl is-active --quiet "$HW_UNIT" || { echo "!! $HW_UNIT did not come up" >&2; false; }
    restore_on_failure=""
    systemctl restart "$GOV_UNIT"
    sleep 3
    verify
    ;;
  *)
    echo "usage: takeover.sh [--rollback]" >&2
    exit 2
    ;;
esac
