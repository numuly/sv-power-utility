#!/usr/bin/env bash
# Deploy nagi v2 (M1–M3) over the running stack, with rollback safety.
#
# Safe by design: the Python nagi.py stays at /usr/local/bin/nagi.py, the old
# unit is preserved, and `rollback.sh` restores the whole stack in seconds
# (DESIGN.md §6).
#
#   ./deploy.sh --build              build and install, then reload/restart
#   ./deploy.sh --build --dry-run    build + install, but leave the OLD unit running
#   ./deploy.sh --uninstall          stop the sentinel, roll back to Python, remove the v2 binary
#
# What it touches:
#   /usr/local/bin/nagi                       (new Rust governor + CLI)
#   /etc/systemd/system/nagi.service          (replaced; original saved)
#   /etc/systemd/system/nagi.service.d/*.conf (replaced; originals saved)
#   /etc/nagi.conf                            (only if absent)
#   /usr/local/lib/nagi/nagi-sentinel.sh      (thermal sentinel)
#   /etc/systemd/system/nagi-sentinel.{service,timer}
#   /etc/tmpfiles.d/nagi-sentinel.conf        (heartbeat dir)
#
# The sentinel is installed AND enabled here (F2): without it a fresh deploy
# would silently lack the §11.5 safety net. `rollback.sh` reverses it.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BACKUP="${NAGI_BACKUP:-/root/nagi-v2-backup}"
DRY=0
BUILD=0
UNINSTALL=0

for arg in "$@"; do
  case "$arg" in
    --build) BUILD=1 ;;
    --dry-run) DRY=1 ;;
    --uninstall) UNINSTALL=1 ;;
    *) echo "unknown flag: $arg" >&2; exit 2 ;;
  esac
done

require_root() { [ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }; }

save() {
  local from="$1" to="$BACKUP$1"
  if [ -e "$from" ] && [ ! -e "$to" ]; then
    mkdir -p "$(dirname "$to")"
    cp -a "$from" "$to"
    echo "saved $from -> $to"
  fi
}

if [ "$UNINSTALL" -eq 1 ]; then
  require_root
  # Disable the sentinel FIRST: it is only meaningful for the Rust governor,
  # and leaving it armed would kill the Python governor we are restoring (F1).
  systemctl disable --now nagi-sentinel.timer 2>/dev/null || true
  systemctl stop nagi-sentinel.service 2>/dev/null || true
  rm -f /etc/systemd/system/nagi-sentinel.service \
        /etc/systemd/system/nagi-sentinel.timer \
        /etc/tmpfiles.d/nagi-sentinel.conf \
        /usr/local/lib/nagi/nagi-sentinel.sh
  rm -rf /run/nagi-sentinel
  "$ROOT/scripts/rollback.sh"
  rm -f /usr/local/bin/nagi
  systemctl daemon-reload || true
  echo "uninstalled nagi v2 (sentinel disabled, Python governor restored, binary removed)"
  exit 0
fi

if [ "$BUILD" -eq 1 ]; then
  ( cd "$ROOT" && cargo build --release --offline --locked )
fi

[ -x "$ROOT/target/release/nagi" ] || { echo "no binary; pass --build" >&2; exit 1; }

require_root
mkdir -p "$BACKUP"

# 1) Binary.
save /usr/local/bin/nagi
install -m 0755 "$ROOT/target/release/nagi" /usr/local/bin/nagi

# 2) Governor unit + drop-ins.
save /etc/systemd/system/nagi.service
install -m 0644 "$ROOT/systemd/nagi.service" /etc/systemd/system/nagi.service
for conf in "$ROOT"/systemd/nagi.service.d/*.conf; do
  save "/etc/systemd/system/nagi.service.d/$(basename "$conf")"
  install -D -m 0644 "$conf" "/etc/systemd/system/nagi.service.d/$(basename "$conf")"
done

# 3) Governor tunables (only if absent, so an operator edit is never clobbered).
if [ ! -e /etc/nagi.conf ]; then
  install -m 0644 "$ROOT/systemd/nagi.conf.example" /etc/nagi.conf
  echo "installed /etc/nagi.conf (defaults; edit [governor] to tune)"
fi

# 4) Thermal sentinel (script + units + heartbeat dir), installed AND enabled.
install -D -m 0755 "$ROOT/sentinel/nagi-sentinel.sh" /usr/local/lib/nagi/nagi-sentinel.sh
install -m 0644 "$ROOT/systemd/nagi-sentinel.service" /etc/systemd/system/nagi-sentinel.service
install -m 0644 "$ROOT/systemd/nagi-sentinel.timer" /etc/systemd/system/nagi-sentinel.timer
install -m 0644 "$ROOT/systemd/nagi-sentinel.tmpfiles.conf" /etc/tmpfiles.d/nagi-sentinel.conf
systemd-tmpfiles --create /etc/tmpfiles.d/nagi-sentinel.conf 2>/dev/null || true

systemctl daemon-reload

if [ "$DRY" -eq 1 ]; then
  echo "dry-run: installed, but services NOT (re)started."
  echo "start them explicitly with: systemctl restart nagi.service && systemctl enable --now nagi-sentinel.timer"
  exit 0
fi

systemctl restart nagi.service
systemctl enable --now nagi-sentinel.timer
sleep 1
systemctl --no-pager --lines=8 status nagi.service || true
systemctl --no-pager status nagi-sentinel.timer 2>/dev/null | head -4 || true

echo
echo "roll back with: $ROOT/scripts/rollback.sh"
