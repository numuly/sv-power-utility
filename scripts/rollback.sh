#!/usr/bin/env bash
# Roll back the sv stack (TASKS r114 T166).
#
#   rollback.sh                 restore the previous v2 release (default)
#   rollback.sh --v2            same, explicit
#   rollback.sh --python        restore the verified Python governor snapshot
#   rollback.sh --check         validate the chosen source and change NOTHING
#   rollback.sh --dry-run       print the full plan and change NOTHING
#   rollback.sh --release NAME  restore one named v2 release instead of the newest
#
# v2 releases are written by deploy.sh BEFORE it installs anything:
#   $SV_BACKUP/releases/<UTC>/{files.list,release.sha256,<mirrored absolute paths>}
# The newest release is therefore the stack that ran before the last deploy. The last three
# are kept; older ones are deleted as whole generations (the old code rotated one `.bak` per
# file forever and still could not restore sv-hw or a single unit).
#
# The Python rollback is allowed ONLY from a snapshot whose unit really starts `python`; the
# old script checked "a file exists" and then restarted sv.service on the still-Rust binary.
#
# SAFETY: preflight runs before the first stop/rm. `--check`/`--dry-run` are strictly
# read-only. Destructive steps go through run()/remove(), so DRY prints instead of acting.
set -euo pipefail

BACKUP="${SV_BACKUP:-/root/sv-v2-backup}"
AUTHORITATIVE="${SV_AUTHORITATIVE:-/root/sv-backup/deployed}"
RELEASES="$BACKUP/releases"
# Drill-only root prefix (empty in production): lets `rollback-drill.sh` restore into a
# throwaway tree instead of /usr/local and /etc. Never set by the unit or by deploy.sh.
PREFIX="${SV_ROOT_PREFIX:-}"

MODE=v2
CHECK=0
DRY=0
RELEASE=""

for arg in "$@"; do
  case "$arg" in
    --v2) MODE=v2 ;;
    --python) MODE=python ;;
    --check) CHECK=1 ;;
    --dry-run) DRY=1 ;;
    --release=*) RELEASE="${arg#--release=}" ;;
    --release)
      echo "rollback: --release needs a value (--release=NAME)" >&2
      exit 2
      ;;
    -h|--help)
      sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) echo "unknown flag: $arg" >&2; exit 2 ;;
  esac
done

require_root() { [ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }; }
require_root

run() {
  if [ "$DRY" -eq 1 ]; then
    echo "would run: $*"
  else
    "$@"
  fi
}

remove() {
  if [ "$DRY" -eq 1 ]; then
    echo "would remove: $*"
  else
    rm -rf -- "$@"
  fi
}

# ---------------------------------------------------------------------------
# Source selection and preflight
# ---------------------------------------------------------------------------

pick_src() {
  local rel="$1" cand
  for cand in "$BACKUP/$rel" "$AUTHORITATIVE/$rel"; do
    [ -e "$cand" ] && { printf '%s' "$cand"; return 0; }
  done
  return 1
}

# The newest release directory, or the explicitly requested one.
select_release() {
  if [ -n "$RELEASE" ]; then
    local dir="$RELEASES/$RELEASE"
    [ -d "$dir" ] || { echo "no such release: $dir" >&2; return 1; }
    printf '%s' "$dir"
    return 0
  fi
  [ -d "$RELEASES" ] || return 1
  find "$RELEASES" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | sort | tail -1
}

# Validate a v2 release WITHOUT touching the machine.
check_v2() {
  local dir="$1" bad=0 f rel
  [ -f "$dir/files.list" ] || { echo "release has no files.list: $dir" >&2; return 1; }
  [ -f "$dir/release.sha256" ] || { echo "release has no release.sha256: $dir" >&2; return 1; }
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    rel="${f#/}"
    if [ ! -e "$dir/$rel" ]; then
      echo "release is missing $f" >&2
      bad=1
    fi
  done < "$dir/files.list"
  if ! ( cd "$dir" && sha256sum -c --quiet release.sha256 >/dev/null ); then
    echo "release hashes do not match: $dir" >&2
    bad=1
  fi
  if [ -f "$dir/etc/systemd/system/sv.service" ]; then
    grep -q '^ExecStart=/usr/local/bin/sv\b' "$dir/etc/systemd/system/sv.service" || {
      echo "release sv.service does not start /usr/local/bin/sv (not a v2 unit)" >&2
      bad=1
    }
  else
    echo "release has no /etc/systemd/system/sv.service" >&2
    bad=1
  fi
  [ "$bad" -eq 0 ]
}

# Validate the Python snapshot WITHOUT touching the machine.
check_python() {
  local py unit
  if ! py="$(pick_src usr/local/bin/sv.py)"; then
    echo "ERROR: no Python governor snapshot (usr/local/bin/sv.py) in" >&2
    echo "       $BACKUP or $AUTHORITATIVE" >&2
    return 1
  fi
  if ! unit="$(pick_src etc/systemd/system/sv.service)"; then
    echo "ERROR: no Python-era sv.service snapshot in $BACKUP or $AUTHORITATIVE." >&2
    return 1
  fi
  if ! grep -Eq '^ExecStart=.*python' "$unit"; then
    echo "ERROR: the snapshot unit is not the Python governor:" >&2
    echo "       $unit" >&2
    grep -E '^ExecStart=' "$unit" >&2 || true
    return 1
  fi
  echo "python snapshot: governor=$py unit=$unit"
  return 0
}

# ---------------------------------------------------------------------------
# v2 rollback
# ---------------------------------------------------------------------------

restore_release_file() { # <release dir> <absolute path>
  local dir="$1" dest="$2" rel="${2#/}" src="$1/${2#/}"
  if [ ! -e "$src" ]; then
    echo "WARN: release has no $dest" >&2
    return 0
  fi
  if [ "$DRY" -eq 1 ]; then
    echo "would restore $dest <- $src"
  else
    install -D -m "$(stat -c '%a' "$src")" "$src" "$PREFIX$dest"
  fi
}

rollback_v2() {
  local dir="$1" unit pid installed running
  echo "v2 release: $dir"
  check_v2 "$dir" || {
    echo "Refusing to roll back: the release is not restorable; nothing was changed." >&2
    exit 1
  }
  if [ "$CHECK" -eq 1 ]; then
    echo "rollback check: v2 release is restorable ($(wc -l < "$dir/files.list") files, hashes match)."
    exit 0
  fi

  # Timers first: the sentinel would fight a stopped governor, and the EPP/soak writers would
  # keep touching state that belongs to the version being restored.
  for unit in sv-sentinel.timer sv-sentinel.service sv-epp.timer sv-epp.path sv-epp.service \
              sv-soak.timer sv-soak.service; do
    if systemctl is-enabled "$unit" >/dev/null 2>&1 || systemctl is-active "$unit" >/dev/null 2>&1; then
      run systemctl disable --now "$unit" 2>/dev/null || true
    fi
  done
  # Governor before executor: one EC writer at a time (DESIGN §1.2-7).
  if systemctl is-active sv.service >/dev/null 2>&1; then
    run systemctl stop sv.service
  fi
  if systemctl is-active sv-hw.service >/dev/null 2>&1; then
    run systemctl stop sv-hw.service
  fi

  while IFS= read -r dest; do
    [ -n "$dest" ] || continue
    restore_release_file "$dir" "$dest"
  done < "$dir/files.list"

  run systemctl daemon-reload
  if [ "$DRY" -eq 1 ]; then
    echo "would start: systemctl start sv-hw.service && systemctl start sv.service"
    exit 0
  fi
  if ! systemctl start sv-hw.service; then
    echo "ERROR: sv-hw.service did not start after the restore (the EC is not being written)." >&2
    echo "       The release files are restored; fix the cause and start it by hand." >&2
    exit 1
  fi
  if ! systemctl start sv.service; then
    echo "ERROR: sv.service did not start after the restore (files are restored, no EC writer)." >&2
    exit 1
  fi
  if ! systemctl is-active --quiet sv-hw.service || ! systemctl is-active --quiet sv.service; then
    echo "ERROR: the restored stack is not active (files are restored)." >&2
    exit 1
  fi
  # The rollback stops the v2 timers so they cannot fight the restore. A v2 release needs
  # them back: leaving them disabled silently removes the sentinel/EPP/soak safety net
  # (found by the first real production rollback, 2026-11-17 14:14).
  for unit in sv-sentinel.timer sv-epp.timer sv-epp.path sv-soak.timer; do
    if [ -f "/etc/systemd/system/$unit" ]; then
      systemctl enable --now "$unit" >/dev/null 2>&1 || {
        echo "WARN: could not re-enable $unit after the restore" >&2
      }
    fi
  done

  # Give the freshly started governor a moment to exec, then verify the RUNNING hash. The
  # first real rollback read MainPID during that window and produced a false warning.
  # The drill sets SV_SKIP_RUNNING_HASH=1 because its fake systemd has no real process.
  pid=""
  installed="$(sha256sum "$PREFIX/usr/local/bin/sv" | awk '{print $1}')"
  if [ "${SV_SKIP_RUNNING_HASH:-0}" = 1 ]; then
    echo "(drill: running-hash check skipped)"
  else
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      pid="$(systemctl show sv.service -p MainPID --value 2>/dev/null || true)"
      running="$(sha256sum "/proc/${pid:-0}/exe" 2>/dev/null | awk '{print $1}' || true)"
      [ -n "$pid" ] && [ "$pid" != "0" ] && [ "$running" = "$installed" ] && break
      sleep 0.2
    done
    if [ -z "$pid" ] || [ "$pid" = "0" ] || [ "$running" != "$installed" ]; then
      echo "WARN: sv.service pid ${pid:-unknown} is not running the restored binary" >&2
      echo "      (running ${running:-unreadable}, installed $installed)" >&2
    fi
  fi
  echo "rolled back to v2 release $(basename "$dir")."
}

# ---------------------------------------------------------------------------
# Python rollback (legacy; only from a verified snapshot)
# ---------------------------------------------------------------------------

rollback_python() {
  check_python || {
    echo "Refusing to roll back: nothing was changed. Restore the snapshot first, or" >&2
    echo "reinstall the Python governor, then re-run." >&2
    exit 1
  }
  if [ "$CHECK" -eq 1 ]; then
    echo "rollback check: the Python snapshot is restorable (unit starts python)."
    exit 0
  fi

  # The thermal sentinel only understands the Rust heartbeat; left armed it would stop the
  # freshly restored Python governor once the heartbeat goes stale (F1).
  for unit in sv-sentinel.timer sv-sentinel.service sv-hw.service sv-epp.timer sv-epp.path \
              sv-epp.service sv-soak.timer sv-soak.service; do
    if systemctl is-enabled "$unit" >/dev/null 2>&1 || systemctl is-active "$unit" >/dev/null 2>&1; then
      run systemctl disable --now "$unit" 2>/dev/null || true
    fi
  done
  remove /run/sv-sentinel
  remove /etc/udev/rules.d/64-sv-epp-power.rules
  run udevadm control --reload-rules 2>/dev/null || true
  # The deploy manifest describes the Rust binaries this rollback is abandoning.
  remove /usr/local/lib/sv/manifest.sha256

  local dest
  for dest in \
      /usr/local/bin/sv.py \
      /etc/systemd/system/sv.service \
      /etc/systemd/system/sv.service.d/10-hardening.conf \
      /etc/systemd/system/sv.service.d/20-restart-policy.conf \
      /etc/systemd/system/sv.service.d/30-log-filter.conf; do
    local src
    if src="$(pick_src "${dest#/}")"; then
      if [ "$DRY" -eq 1 ]; then
        echo "would restore $dest <- $src"
      else
        install -D -m "$(stat -c '%a' "$src")" "$src" "$PREFIX$dest"
      fi
    else
      echo "WARN: no backup for $dest" >&2
    fi
  done
  # Drop v2-only drop-ins so the restored unit is byte-exact.
  local extra base
  for extra in "$PREFIX"/etc/systemd/system/sv.service.d/*.conf; do
    [ -e "$extra" ] || continue
    base="$(basename "$extra")"
    case "$base" in
      10-hardening.conf|20-restart-policy.conf|30-log-filter.conf) ;;
      *) remove "$extra" ;;
    esac
  done

  run systemctl daemon-reload
  if [ "$DRY" -eq 1 ]; then
    echo "would run: systemctl restart sv.service"
    exit 0
  fi
  systemctl restart sv.service
  sleep 1
  if ! systemctl is-active --quiet sv.service; then
    echo "ERROR: the rollback installed the Python-era unit but sv.service is NOT running." >&2
    echo "       The fan is ungoverned; sv-hw/sv-sentinel stay disabled. journalctl -u sv.service" >&2
    exit 1
  fi
  echo "rolled back to the Python governor."
}

if [ "$MODE" = python ]; then
  rollback_python
else
  if ! dir="$(select_release)"; then
    echo "ERROR: no v2 release under $RELEASES" >&2
    echo "Refusing to roll back: nothing was changed." >&2
    exit 1
  fi
  rollback_v2 "$dir"
fi
