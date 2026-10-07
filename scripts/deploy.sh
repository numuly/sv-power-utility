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
#   /usr/local/bin/panafanpwrd-{state,pl}-patch  (executor telemetry + power-limit patches)
#   /etc/systemd/system/panafanpwrd-ppd.service.d/40-executor-patches.conf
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
  # The telemetry patch exists only for nagi's `sensors`; take it back out too,
  # otherwise an uninstall would leave a patched executor behind with no owner.
  /usr/local/bin/panafanpwrd-state-patch --revert 2>/dev/null || true
  /usr/local/bin/panafanpwrd-pl-patch --revert 2>/dev/null || true
  rm -f /etc/systemd/system/panafanpwrd-ppd.service.d/40-executor-patches.conf \
        /usr/local/bin/panafanpwrd-state-patch /usr/local/bin/panafanpwrd-pl-patch
  rm -f /usr/local/bin/nagi
  systemctl daemon-reload || true
  systemctl restart panafanpwrd-ppd.service 2>/dev/null || true
  echo "uninstalled nagi v2 (sentinel disabled, Python governor restored, binary removed)"
  exit 0
fi

if [ "$BUILD" -eq 1 ]; then
  # nagi-hw's `ppd` feature is off by default (zbus + a runtime are an M4-only cost), so
  # the executor is built with it explicitly — the unit starts it with --ppd.
  ( cd "$ROOT" && cargo build --release --offline --locked --features nagi-hw/ppd )
fi

[ -x "$ROOT/target/release/nagi" ] || { echo "no binary; pass --build" >&2; exit 1; }

require_root
mkdir -p "$BACKUP"

# 1) Binary.
save /usr/local/bin/nagi
install -m 0755 "$ROOT/target/release/nagi" /usr/local/bin/nagi
install -m 0755 "$ROOT/target/release/nagi-hw" /usr/local/bin/nagi-hw

# 2) Governor unit + drop-ins.
save /etc/systemd/system/nagi.service
install -m 0644 "$ROOT/systemd/nagi.service" /etc/systemd/system/nagi.service
install -m 0644 "$ROOT/systemd/nagi-hw.service" /etc/systemd/system/nagi-hw.service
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

# 5) Executor patches: read-only telemetry (A3) + guarded power limits (A4).
#
# `nagi sensors` needs the executor's `state` command and `nagi pl` needs the
# guarded `set-power-limits` command. Install the (idempotent) patch scripts plus
# a drop-in that re-asserts both on every (re)start, so an upstream `make install`
# cannot silently take them away. Applying them here keeps the running daemon in
# sync without waiting for the next boot.
save /usr/local/bin/panafanpwrd-state-patch
install -m 0755 "$ROOT/scripts/panafanpwrd-state-patch" /usr/local/bin/panafanpwrd-state-patch
save /usr/local/bin/panafanpwrd-pl-patch
install -m 0755 "$ROOT/scripts/panafanpwrd-pl-patch" /usr/local/bin/panafanpwrd-pl-patch
rm -f /etc/systemd/system/panafanpwrd-ppd.service.d/40-state-patch-reassert.conf
save /etc/systemd/system/panafanpwrd-ppd.service.d/40-executor-patches.conf
install -D -m 0644 "$ROOT/systemd/panafanpwrd-ppd.service.d/40-executor-patches.conf" \
  /etc/systemd/system/panafanpwrd-ppd.service.d/40-executor-patches.conf
/usr/local/bin/panafanpwrd-state-patch
/usr/local/bin/panafanpwrd-pl-patch

systemctl daemon-reload

if [ "$DRY" -eq 1 ]; then
  echo "dry-run: installed, but services NOT (re)started."
  echo "start them explicitly with: systemctl restart nagi.service && systemctl enable --now nagi-sentinel.timer"
  exit 0
fi

systemctl restart nagi.service
# Reload the executor so it serves the patched `state` command right away.
systemctl restart panafanpwrd-ppd.service || true
systemctl enable --now nagi-sentinel.timer
sleep 1
systemctl --no-pager --lines=8 status nagi.service || true
systemctl --no-pager status nagi-sentinel.timer 2>/dev/null | head -4 || true

echo
echo "roll back with: $ROOT/scripts/rollback.sh"
