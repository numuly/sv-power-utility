#!/usr/bin/env bash
# Roll back to the Python governor in well under 60s (DESIGN.md §6).
#
# Restores the snapshot taken by deploy.sh (default /root/nagi-v2-backup) and
# falls back to the authoritative /root/nagi-backup/deployed snapshot if any
# file is missing. Never deletes the v2 binary — it lives at
# /usr/local/bin/nagi and the Python unit simply stops using it.
set -euo pipefail

BACKUP="${NAGI_BACKUP:-/root/nagi-v2-backup}"
AUTHORITATIVE="${NAGI_AUTHORITATIVE:-/root/nagi-backup/deployed}"

require_root() { [ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }; }
require_root

# The thermal sentinel only makes sense for the Rust governor (it is the only
# one that writes the heartbeat). Leaving it armed after rollback would, once
# the heartbeat goes stale, force `fan-profile cool` and stop the freshly
# restored Python governor every cooldown window (F1). Disable it first.
if systemctl is-enabled nagi-sentinel.timer >/dev/null 2>&1 \
   || systemctl is-active nagi-sentinel.timer >/dev/null 2>&1; then
  echo "disabling thermal sentinel (Rust-only) before restoring Python governor"
  systemctl disable --now nagi-sentinel.timer 2>/dev/null || true
  systemctl stop nagi-sentinel.service 2>/dev/null || true
fi
rm -rf /run/nagi-sentinel

restore() {
  local dest="$1" rel="$2"
  local src="$BACKUP$dest"
  [ -e "$src" ] || src="$AUTHORITATIVE/${dest#/}"
  if [ -e "$src" ]; then
    install -D -m "$(stat -c '%a' "$src")" "$src" "$dest"
    echo "restored $dest <- $src"
  else
    echo "WARN: no backup for $dest" >&2
  fi
}

restore /usr/local/bin/nagi.py usr/local/bin/nagi.py
restore /etc/systemd/system/nagi.service etc/systemd/system/nagi.service
restore /etc/systemd/system/nagi.service.d/10-hardening.conf etc/systemd/system/nagi.service.d/10-hardening.conf
restore /etc/systemd/system/nagi.service.d/20-restart-policy.conf etc/systemd/system/nagi.service.d/20-restart-policy.conf
restore /etc/systemd/system/nagi.service.d/30-log-filter.conf etc/systemd/system/nagi.service.d/30-log-filter.conf

# If the authoritative snapshot has the file but the v2 drop-in naming differs,
# drop any extra v2-only drop-ins so the old unit is byte-exact.
for extra in /etc/systemd/system/nagi.service.d/*.conf; do
  base="$(basename "$extra")"
  case "$base" in
    10-hardening.conf|20-restart-policy.conf|30-log-filter.conf) ;;
    *) echo "removing v2-only drop-in $extra"; rm -f "$extra" ;;
  esac
done

systemctl daemon-reload
systemctl restart nagi.service
sleep 1
systemctl --no-pager --lines=6 status nagi.service || true
echo "rolled back to the Python governor."
