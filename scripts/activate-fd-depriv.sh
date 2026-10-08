#!/usr/bin/env bash
# Activate (or deactivate) the executor's fd de-privileging (ROADMAP §20.2, §24).
#
#   sudo scripts/activate-fd-depriv.sh              # run the executor as a dedicated user
#   sudo scripts/activate-fd-depriv.sh --deactivate # back to root
#
# The executor opens /proc/acpi/call ONCE as root, publishes its control socket, and only
# then drops to an unprivileged user -- so the process that actually serves requests is not
# root. This is what makes the privileged window "the open plus the publication" instead of
# the whole process lifetime, and it is a net improvement over upstream, which stays root
# throughout.
#
# The user is dedicated (not the governor's nagi), so a compromise of one identity is not a
# compromise of the other. Reversible in seconds: unset run_as and restart.
set -uo pipefail

USER_NAME=nagi-hw
CONF=/etc/nagi-hw.conf
UNIT=nagi-hw.service
SOCK=/run/nagi-hw/nagi.sock

[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }

ensure_user() {
  if ! id "$USER_NAME" >/dev/null 2>&1; then
    useradd --system --no-create-home --shell /usr/sbin/nologin "$USER_NAME"
    echo "   created system user $USER_NAME"
  else
    echo "   user $USER_NAME already exists"
  fi
}

verify() {
  local pid
  pid=$(systemctl show -p MainPID --value "$UNIT")
  echo "-- executor process identity --"
  ps -o user=,pid=,comm= -p "$pid" 2>/dev/null | sed 's/^/   /'
  echo "-- capabilities (CapEff must be ZERO: the caps exist only so the drop can happen) --"
  grep -E 'Uid|CapEff|CapBnd' /proc/"$pid"/status 2>/dev/null | sed 's/^/   /'
  echo "-- can it still reach the EC through its held fd? --"
  python3 - "$SOCK" <<'PY'
import json, socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(15)
s.connect(sys.argv[1]); s.sendall(b'{"command":"state"}\n'); s.shutdown(socket.SHUT_WR)
d = b""
while True:
    c = s.recv(65536)
    if not c: break
    d += c
r = json.loads(d.decode())
temps = (r.get("state") or {}).get("temperatures_c", {})
print("   state reply:", r.get("reply"), "| temps:", temps if temps else r.get("note"))
PY
  echo "-- is the governor still connected? --"
  journalctl -u nagi.service --since '-2min' --no-pager | grep -iE 'reachable|reconcile' | tail -2 | sed 's/^/   /'
}

case "${1:-}" in
  --deactivate)
    sed -i '/^run_as[[:space:]]*=/d' "$CONF" 2>/dev/null
    systemctl restart "$UNIT"; sleep 3
    echo "== deactivated (executor runs as root again) =="
    verify
    ;;
  "")
    echo "== activate fd de-privileging =="
    ensure_user
    touch "$CONF"
    if grep -qE '^run_as[[:space:]]*=' "$CONF"; then
      sed -i "s|^run_as[[:space:]]*=.*|run_as = $USER_NAME|" "$CONF"
    else
      printf '\n[daemon]\nrun_as = %s\n' "$USER_NAME" >> "$CONF"
    fi
    echo "   $CONF: run_as = $USER_NAME"
    systemctl restart "$UNIT"; sleep 3
    systemctl is-active "$UNIT" | sed 's/^/   unit: /'
    verify
    ;;
  *)
    echo "usage: activate-fd-depriv.sh [--deactivate]" >&2
    exit 2
    ;;
esac
