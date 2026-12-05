#!/usr/bin/env bash
# Runtime permission contract for /run/sv-sentinel (TASKS r168/r173, 2026-11-17).
#
# The directory holds the turbo guard, the heartbeat, the manual marker, the fan source and
# the single-governor lock. History: it used to be `0775 sv:sv-ctl`, where any `sv-ctl` member (the desktop
# user is one) could rename over those files -- i.e. forge "turbo allowed", a fresh heartbeat
# or a manual fan -- and bypass the governor lock. The contract is now:
#
#   /run/sv-sentinel                 0755 sv   sv-ctl   (group may read, not write)
#   /run/sv-sentinel/governor.lock   0644 sv   sv-ctl   (owner writes the holder record)
#   /run/sv-sentinel/epp-applied     0644 root root    (diagnostic, not a secret)
#   /run/sv-sentinel/fan-gate        0644 sv   sv-ctl   (gate record, governor-written)
#
# Read-only: no file is created or modified. Needs root for `runuser` and the owner checks.
set -euo pipefail

DIR=/run/sv-sentinel
LOCK="$DIR/governor.lock"
APPLIED="$DIR/epp-applied"
GUARD="$DIR/turbo-guard"
GATE="$DIR/fan-gate"
# TASKS r118 T203: overridable so the negative self-test can use a user that does not exist:
#   SV_PERMS_USER=no-such-user scripts/check-runtime-perms.sh   # must FAIL, not pass
# The desktop user is the first regular account. "fedora" was the old workstation's login
# name, so the default made this check pass only on that one host.
USER="${SV_PERMS_USER:-$(getent passwd | awk -F: '$3 >= 1000 && $3 < 60000 {print $1; exit}')}"
USER="${USER:-nobody}"

[ "$(id -u)" -eq 0 ] || { echo "FAIL: must run as root" >&2; exit 1; }
[ -d "$DIR" ] || { echo "FAIL: $DIR does not exist (run systemd-tmpfiles --create)" >&2; exit 1; }

fail=0

# TASKS r118 T203: `test -z "$(runuser ... 2>/dev/null)"` read a FAILED runuser (unknown user,
# cannot traverse) as empty output -- i.e. "not writable" -- and PASSED. Ask for the exit code
# first: only a successful `find` that printed nothing proves the path is not writable.
not_writable_by() { # <path>
  local out rc
  out=$(runuser -u "$USER" -- find "$1" -maxdepth 0 -writable 2>/dev/null)
  rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "runuser -u $USER failed (rc $rc): cannot prove anything" >&2
    return 1
  fi
  [ -z "$out" ]
}

check() { # <description> <command...>
  local what="$1"
  shift
  if "$@" >/dev/null 2>&1; then
    echo "ok   $what"
  else
    echo "FAIL $what" >&2
    fail=1
  fi
}

read -r dir_mode dir_owner dir_group <<<"$(stat -c '%a %U %G' "$DIR")"
check "directory is 0755 sv sv-ctl (saw $dir_mode $dir_owner $dir_group)" \
  test "$dir_mode $dir_owner $dir_group" = "755 sv sv-ctl"

# The desktop user may READ the directory and the guard, but must not be able to write --
# without this, rename-over of the guard/heartbeat/lock is possible.
check "$USER cannot write $DIR" not_writable_by "$DIR"
check "$USER can read $GUARD" runuser -u "$USER" -- test -r "$GUARD"

read -r lock_mode lock_owner lock_group <<<"$(stat -c '%a %U %G' "$LOCK")"
check "governor.lock is 0644 sv sv-ctl (saw $lock_mode $lock_owner $lock_group)" \
  test "$lock_mode $lock_owner $lock_group" = "644 sv sv-ctl"
check "the sv governor can write governor.lock" runuser -u sv -- test -w "$LOCK"
check "$USER cannot write governor.lock" not_writable_by "$LOCK"

# TASKS r165 S4: the idle/load gate record is published by the governor (atomic write), so it
# has the same contract as the fan source: 0644 sv:sv-ctl, readable by the panel, not writable.
# No tmpfiles entry: an empty file created at boot would only be a stale record.
if [ -f "$GATE" ]; then
  read -r gate_mode gate_owner gate_group <<<"$(stat -c '%a %U %G' "$GATE")"
  check "fan-gate is 0644 sv sv-ctl (saw $gate_mode $gate_owner $gate_group)" \
    test "$gate_mode $gate_owner $gate_group" = "644 sv sv-ctl"
  check "$USER can read fan-gate" runuser -u "$USER" -- test -r "$GATE"
  check "$USER cannot write fan-gate" not_writable_by "$GATE"
else
  echo "FAIL $GATE is missing (the governor has not published a gate yet)" >&2
  fail=1
fi

# TASKS r173: `sv-epp.sh` used to claim 0640 root:sv-ctl and silently fall back to 0644
# (the unit has CAP_DAC_OVERRIDE, not CAP_CHOWN). The file is a diagnostic; assert the real
# contract and that the unprivileged reader can consume it.
if [ -f "$APPLIED" ]; then
  read -r applied_mode applied_owner applied_group <<<"$(stat -c '%a %U %G' "$APPLIED")"
  check "epp-applied is 0644 root root (saw $applied_mode $applied_owner $applied_group)" \
    test "$applied_mode $applied_owner $applied_group" = "644 root root"
  check "$USER can read epp-applied" runuser -u "$USER" -- test -r "$APPLIED"
  if command -v /usr/local/bin/sv >/dev/null 2>&1; then
    policy="$(runuser -u "$USER" -- /usr/local/bin/sv policy --kv 2>/dev/null || true)"
    check "$USER's sv policy reports epp_applied=ok" \
      grep -q '^epp_applied=ok$' <<<"$policy"
  fi
else
  echo "FAIL $APPLIED is missing (sv-epp.timer has not run yet)" >&2
  fail=1
fi

# TASKS r147 S1: the platform record. Its own root-owned directory (sv-hw has no
# CAP_DAC_OVERRIDE), 0644 so the unprivileged CLI/tray can read the decision.
PLATFORM_DIR=/run/sv-platform
PLATFORM="$PLATFORM_DIR/platform"
read -r pdir_mode pdir_owner pdir_group <<<"$(stat -c '%a %U %G' "$PLATFORM_DIR" 2>/dev/null || echo '? ? ?')"
check "platform dir is 0755 root root (saw $pdir_mode $pdir_owner $pdir_group)" \
  test "$pdir_mode $pdir_owner $pdir_group" = "755 root root"
if [ -f "$PLATFORM" ]; then
  read -r p_mode p_owner p_group <<<"$(stat -c '%a %U %G' "$PLATFORM")"
  # The file inherits the process group (sv-ctl); the contract is mode 0644 + root owner.
  check "platform record is 0644 root (saw $p_mode $p_owner:$p_group)" \
    test "$p_mode $p_owner" = "644 root"
  check "$USER can read the platform record" runuser -u "$USER" -- test -r "$PLATFORM"
  check "$USER cannot write the platform record" not_writable_by "$PLATFORM"
else
  # Version skew: an OLD sv-hw has not written it yet. The gate must still pass before the
  # deploy; the post-deploy check in the evidence asserts the real file.
  echo "skip platform record not written yet (old executor; post-deploy check asserts it)" 
fi

if [ "$fail" -ne 0 ]; then
  echo "RUNTIME PERMS FAILED" >&2
  exit 1
fi
echo "runtime permissions OK"
