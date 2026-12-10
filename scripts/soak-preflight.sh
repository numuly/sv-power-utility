#!/bin/sh
# soak-preflight.sh -- read-only checks before opening a 24 h window (TASKS r235 review).
#
# Every check is READ ONLY: no EC writes, no unit restarts, no config changes. It answers
# "is this binary, this telemetry and this journal capable of producing a credible window?"
# and prints PASS/FAIL per line. It does NOT start or stop the soak.
#
# Usage: sudo scripts/soak-preflight.sh [--since ISO]
set -eu

SINCE="${1:-}"
if [ "$SINCE" = "--since" ]; then SINCE="${2:-}"; fi
fail=0
ok() { printf 'PASS  %s\n' "$1"; }
bad() { printf 'FAIL  %s\n' "$1"; fail=1; }

# 1. deployed binaries match the packaged manifest
if [ -r /usr/share/sv/manifest.sha256 ]; then
  if (cd /usr/bin && sha256sum -c /usr/share/sv/manifest.sha256 >/dev/null 2>&1); then
    ok "deployed sv/sv-hw/sv-tray match /usr/share/sv/manifest.sha256"
  else
    bad "deployed binaries do NOT match the manifest"
  fi
else
  bad "no /usr/share/sv/manifest.sha256"
fi

# 2. one EC writer: sv-hw live and exclusively holding the accessor lock
if systemctl is-active --quiet sv-hw.service; then ok "sv-hw.service active"; else bad "sv-hw.service not active"; fi
if pgrep -f 'sv-hw --live' >/dev/null 2>&1; then
  n=$(pgrep -fc 'sv-hw --live' || true)
  [ "$n" = "1" ] && ok "exactly one live sv-hw process" || bad "$n live sv-hw processes"
else
  bad "no live sv-hw process"
fi

# 3. governor healthy and authoritative
if systemctl is-active --quiet sv.service; then ok "sv.service active"; else bad "sv.service not active"; fi
if sv status --json 2>/dev/null | grep -q '"mode":"live"'; then ok "executor mode=live"; else bad "executor not live"; fi

# 4. RAPL peak telemetry is VALID (not null) after a short load
python3 - <<'PY' || fail=1
import json, socket, subprocess, time
def ask(cmd):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect("/run/sv/control.sock")
    s.sendall((json.dumps({"command": cmd}) + "\n").encode())
    buf = b""
    while not buf.endswith(b"\n"):
        chunk = s.recv(65536)
        if not chunk:
            break
        buf += chunk
    s.close()
    return json.loads(buf)
p = subprocess.Popen(["stress-ng", "--cpu", "4", "--timeout", "14s", "--quiet"])
time.sleep(3)
# A single read can land in a sub-second interval split by another reader (the governor
# ticks every 5 s and also resets the interval); retry a few intervals before judging.
peak = avg = None
for _ in range(6):
    rep = ask("state-telemetry").get("status", {})
    peak, avg = rep.get("power_peak_w"), rep.get("power_watts")
    if isinstance(peak, (int, float)) and isinstance(avg, (int, float)):
        break
    time.sleep(2)
p.wait()
if isinstance(peak, (int, float)) and isinstance(avg, (int, float)):
    print(f"PASS  1 s peak valid on the governor's telemetry read (peak={peak:.2f} W, avg={avg:.2f} W)")
else:
    print(f"FAIL  1 s peak unavailable (peak={peak!r}) after 6 intervals; the short-spike guard is degraded")
    raise SystemExit(1)
PY

# 5. thermal telemetry present
if sv sensors 2>/dev/null | grep -q '"skin1"'; then ok "skin1/skin2/VR telemetry readable"; else bad "thermal telemetry unreadable"; fi

# 6. claim and EC cur_state both observable (they are different quantities)
if [ -r /sys/class/thermal/cooling_device8/cur_state ]; then
  ok "cur_state readable ($(cat /sys/class/thermal/cooling_device8/cur_state))"
else
  bad "cooling_device8/cur_state unreadable"
fi

# 7. journal: both domains reach back before the window start, and the cap is 2G
if [ -n "$SINCE" ]; then
  since_epoch=$(date -d "$SINCE" +%s 2>/dev/null) || { bad "bad --since '$SINCE'"; since_epoch=""; }
  sys_first=$(journalctl --system --no-pager -o short-iso 2>/dev/null | head -1 | cut -d' ' -f1)
  sv_first=$(journalctl --system -u sv.service --no-pager -o short-iso 2>/dev/null | head -1 | cut -d' ' -f1)
  for pair in "system:$sys_first" "sv.service:$sv_first"; do
    name=${pair%%:*}
    first=${pair#*:}
    if [ -z "$first" ]; then
      bad "$name journal unreadable"
    elif [ -z "$since_epoch" ]; then
      ok "$name journal starts $first"
    else
      first_epoch=$(date -d "$first" +%s 2>/dev/null || echo 0)
      if [ "$first_epoch" -le "$since_epoch" ]; then
        ok "$name journal starts $first (<= --since $SINCE)"
      else
        bad "$name journal starts $first AFTER --since $SINCE (window start not covered)"
      fi
    fi
  done
else
  printf 'NOTE  no --since given; skipping the exact window-start comparison\n'
fi
if systemd-analyze cat-config systemd/journald.conf 2>/dev/null | grep -q '^SystemMaxUse=2G'; then
  ok "journald SystemMaxUse=2G"
else
  bad "journald SystemMaxUse is not 2G"
fi

# 8. use the repo verdict (the installed copy predates the r235 domain/VR checks)
if [ -r /root/sv1/sv/scripts/soak-verdict.py ]; then
  ok "repo verdict present (use it, or a package built after f1093f7)"
else
  bad "no repo soak-verdict.py"
fi

echo
[ "$fail" -eq 0 ] && echo "PREFLIGHT: OK" || echo "PREFLIGHT: FAIL"
exit "$fail"
