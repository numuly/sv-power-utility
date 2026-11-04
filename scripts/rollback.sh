#!/usr/bin/env bash
# Roll back to the Python governor in well under 60s (DESIGN.md §6).
#
# Restores the snapshot taken by deploy.sh (default /root/sv-v2-backup) and
# falls back to the authoritative /root/sv-backup/deployed snapshot if any
# file is missing. Never deletes the v2 binary — it lives at
# /usr/local/bin/sv and the Python unit simply stops using it.
set -euo pipefail

BACKUP="${SV_BACKUP:-/root/sv-v2-backup}"
AUTHORITATIVE="${SV_AUTHORITATIVE:-/root/sv-backup/deployed}"

require_root() { [ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }; }
require_root

# Preflight (2026-11-05). This script used to stop the sentinel and the Rust executor, "restore"
# nothing (the snapshot has no sv.py), restart sv.service on the still-Rust binary and print
# "rolled back to the Python governor" -- leaving the box with no working governor at all.
# Check the snapshot is actually restorable BEFORE touching anything.
pick_src() {
  local rel="$1" cand
  for cand in "$BACKUP/$rel" "$AUTHORITATIVE/$rel"; do
    [ -f "$cand" ] && { printf '%s' "$cand"; return 0; }
  done
  return 1
}
if ! PY_SRC="$(pick_src usr/local/bin/sv.py)"; then
  echo "ERROR: no Python governor snapshot (usr/local/bin/sv.py) in" >&2
  echo "       $BACKUP or $AUTHORITATIVE" >&2
  echo "Refusing to roll back: nothing was changed. Restore the snapshot first, or" >&2
  echo "reinstall the Python governor, then re-run." >&2
  exit 1
fi
if ! UNIT_SRC="$(pick_src etc/systemd/system/sv.service)"; then
  echo "ERROR: no Python-era sv.service snapshot in $BACKUP or $AUTHORITATIVE." >&2
  echo "Refusing to roll back: nothing was changed." >&2
  exit 1
fi
echo "rollback sources: governor=$PY_SRC unit=$UNIT_SRC"

# The thermal sentinel only makes sense for the Rust governor (it is the only
# one that writes the heartbeat). Leaving it armed after rollback would, once
# the heartbeat goes stale, force `fan-profile cool` and stop the freshly
# restored Python governor every cooldown window (F1). Disable it first.
if systemctl is-enabled sv-sentinel.timer >/dev/null 2>&1 \
   || systemctl is-active sv-sentinel.timer >/dev/null 2>&1; then
  echo "disabling thermal sentinel (Rust-only) before restoring Python governor"
  systemctl disable --now sv-sentinel.timer 2>/dev/null || true
  systemctl stop sv-sentinel.service 2>/dev/null || true
fi
rm -rf /run/sv-sentinel

# The Rust executor is a SECOND EC writer: leaving it running after the Python governor is
# restored puts two writers on the same mailbox (the condition DESIGN §1.2-7 forbids), and
# sv-epp.timer keeps writing EPP/turbo. Stop both before handing back (SV-TASKS §7.3 audit).
if systemctl is-enabled sv-hw.service >/dev/null 2>&1 \
   || systemctl is-active sv-hw.service >/dev/null 2>&1; then
  echo "stopping the Rust executor (second EC writer) before restoring Python governor"
  systemctl disable --now sv-hw.service 2>/dev/null || true
fi
systemctl disable --now sv-epp.timer 2>/dev/null || true
# The soak sampler is enabled by deploy.sh; leaving it on after a rollback keeps appending
# `reachable:false` rows for a governor it no longer understands.
systemctl disable --now sv-soak.timer 2>/dev/null || true
rm -f /etc/udev/rules.d/64-sv-epp-power.rules
udevadm control --reload-rules 2>/dev/null || true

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

restore /usr/local/bin/sv.py usr/local/bin/sv.py
restore /etc/systemd/system/sv.service etc/systemd/system/sv.service
restore /etc/systemd/system/sv.service.d/10-hardening.conf etc/systemd/system/sv.service.d/10-hardening.conf
restore /etc/systemd/system/sv.service.d/20-restart-policy.conf etc/systemd/system/sv.service.d/20-restart-policy.conf
restore /etc/systemd/system/sv.service.d/30-log-filter.conf etc/systemd/system/sv.service.d/30-log-filter.conf

# If the authoritative snapshot has the file but the v2 drop-in naming differs,
# drop any extra v2-only drop-ins so the old unit is byte-exact.
for extra in /etc/systemd/system/sv.service.d/*.conf; do
  base="$(basename "$extra")"
  case "$base" in
    10-hardening.conf|20-restart-policy.conf|30-log-filter.conf) ;;
    *) echo "removing v2-only drop-in $extra"; rm -f "$extra" ;;
  esac
done

systemctl daemon-reload
systemctl restart sv.service
sleep 1
systemctl --no-pager --lines=6 status sv.service || true
# Do not claim success we cannot see: the restored unit's ExecStart must exist and the service
# must actually be up.
if ! systemctl is-active --quiet sv.service; then
  echo "ERROR: the rollback installed the Python-era unit but sv.service is NOT running." >&2
  echo "       The fan is ungoverned; sv-hw/sv-sentinel stay disabled. journalctl -u sv.service" >&2
  exit 1
fi
echo "rolled back to the Python governor."
