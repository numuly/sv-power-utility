#!/usr/bin/env bash
# sv-acpi-guard -- keep /proc/acpi/call available for the EC executor (DESIGN.md §4.5).
#
# WHY THIS EXISTS (measured 2026-11-04). The COPR acpi_call-dkms package ships
#
#   %preuninstall:  rm /etc/modules-load.d/acpi_call.conf; dkms remove --all
#   %postuninstall: rm -rfv /usr/src/acpi_call-1.2.2
#
# On an UPGRADE dnf installs the new package first and then runs the OLD package's
# %postuninstall, which deletes the source tree the new package just laid down. The
# F44 -> F45 offline upgrade did exactly that at 17:32: dkms could no longer build
# the module for the new kernel, /proc/acpi/call never appeared, and sv-hw died in
# systemd's mount-namespace step (ReadWritePaths=/proc/acpi/call -> 226/NAMESPACE),
# restart-looping 4291 times over six hours.
#
# Debian's package is acpi-call-dkms: its dkms kernel hook rebuilds the module and the
# source tree is /usr/src/acpi-call-<ver> (Fedora uses acpi_call-<ver>). The repair path
# accepts both spellings; the cached RPM is a Fedora-only fallback.
#
# This script repairs that failure locally, with no network: the package copy is kept
# at $CACHED_RPM (12 KiB), so the source can be restored, rebuilt and loaded even when
# the upgrade deleted it. It is ordered Before=sv-hw.service and is a no-op when the
# module is already loaded, so a healthy boot pays nothing.
#
# Refresh the cached package after every acpi_call-dkms upgrade (deploy.sh warns when the
# cache is missing or stale; the exact commands are in DEPLOYMENT.md).
#
# Exit codes: 0 = module loaded (or already was), 1 = could not repair (sv-hw will fail;
# the journal says why instead of a bare 226/NAMESPACE).
set -uo pipefail

MODULE=acpi_call
PKG="${MODULE}-dkms"
PKG_HINT="${MODULE//_/-}-dkms"   # Debian's package name (acpi-call-dkms)
CACHED_RPM="${SV_ACPI_CACHED_RPM:-/var/lib/sv/packages/acpi_call-dkms.rpm}"
PROC="${SV_ACPI_PROC:-/proc/acpi/call}"
CONF="${SV_ACPI_CONF:-/etc/modules-load.d/${MODULE}.conf}"
# Test hooks (the drill sets these to a temp dir). Production uses the defaults.
EXTRACT_ROOT="${SV_ACPI_EXTRACT_ROOT:-/}"

log() { logger -t sv-acpi-guard -- "$*" 2>/dev/null; echo "sv-acpi-guard: $*" >&2; }

# Already good: only make sure the boot-time load config survives the package's %preun.
#
# This check comes BEFORE any rpm call on purpose. `rpm -q` from this unlabeled script runs
# as initrc_t and SELinux denies its nnp_transition to rpm_t (audit 2026-11-05) -- harmless,
# but every healthy boot produced a setroubleshoot popup for a script that only had to stat
# /proc/acpi/call. The version lookup belongs on the repair path, not the fast path.
if [ -e "$PROC" ]; then
  if [ ! -e "$CONF" ]; then
    if printf '%s\n' "$MODULE" > "$CONF" 2>/dev/null; then
      log "restored $CONF (module already loaded, but the package deleted the loader config)"
    else
      log "WARN: $MODULE is loaded but $CONF is missing and could not be written"
    fi
  fi
  exit 0
fi

# The version is the INSTALLED package's, never a constant: after an acpi_call-dkms upgrade a
# hard-coded 1.2.2 path would build the wrong module against an rpm database that says
# otherwise. The cached package is only used when it carries the same version.
INSTALLED_VER=$(rpm -q --qf '%{VERSION}' "$PKG" 2>/dev/null || true)
DKMS_NAME="$MODULE"              # Fedora's DKMS name (acpi_call)
DKMS_VER=""
# Debian's package is acpi-call-dkms and has no rpm: ask dkms for the registered
# name/version so the source-dir search stays version-agnostic.
if [ -z "$INSTALLED_VER" ] && command -v dkms >/dev/null 2>&1; then
  DKMS_NAME="${MODULE//_/-}"     # Debian's DKMS name (acpi-call)
  DKMS_STATUS=$(dkms status 2>/dev/null \
    | sed -n 's#^\(acpi[_-]call\)/\([^,]*\),.*#\1 \2#p' | head -1)
  if [ -n "$DKMS_STATUS" ]; then
    DKMS_NAME="${DKMS_STATUS%% *}"
    DKMS_VER="${DKMS_STATUS#* }"
  fi
fi
[ -n "$INSTALLED_VER" ] || INSTALLED_VER="${DKMS_VER:-${SV_ACPI_VERSION:-1.2.2}}"
[ -n "$DKMS_VER" ] || DKMS_VER="$INSTALLED_VER"

# dkms source layouts differ: Fedora's COPR ships acpi_call-<ver>, Debian's
# acpi-call-dkms ships acpi-call-<ver>. Accept both; the drill can override the path.
SRC_ROOT="${SV_ACPI_SRC_ROOT:-/usr/src}"
if [ -n "${SV_ACPI_SRC:-}" ]; then
  SRC="$SV_ACPI_SRC"
else
  SRC=""
  for candidate in \
    "$SRC_ROOT/${MODULE}-${INSTALLED_VER}" \
    "$SRC_ROOT/${DKMS_NAME}-${INSTALLED_VER}"; do
    if [ -d "$candidate" ]; then SRC="$candidate"; break; fi
  done
fi

log "WARN: $PROC is missing -- the $MODULE module is not loaded"

# dkms cannot build without its source tree. Restore it from the local package copy, but only
# if that copy is the version the rpm database has installed.
if [ ! -d "$SRC" ]; then
  CACHED_VER=""
  if [ -f "$CACHED_RPM" ]; then
    CACHED_VER=$(rpm -qp --qf '%{VERSION}' "$CACHED_RPM" 2>/dev/null || true)
  fi
  if [ -n "$CACHED_VER" ] && [ "$CACHED_VER" = "$INSTALLED_VER" ]; then
    log "restoring $SRC from $CACHED_RPM"
    rpm2cpio "$CACHED_RPM" | cpio -idm -D "$EXTRACT_ROOT" >/dev/null 2>&1 \
      || log "ERROR: could not extract $CACHED_RPM"
  elif [ -n "$CACHED_VER" ]; then
    log "ERROR: $SRC is missing and the cache holds $CACHED_VER (installed: $INSTALLED_VER) -- refresh $CACHED_RPM or reinstall $PKG_HINT"
  else
    log "ERROR: $SRC is missing and no cached package at $CACHED_RPM (reinstall $PKG_HINT)"
  fi
fi

# Build + install for the RUNNING kernel. `autoinstall` also clears the stale
# "is broken" registration an interrupted upgrade leaves behind.
if [ -d "$SRC" ]; then
  if ! DKMS_OUT=$(dkms autoinstall -k "$(uname -r)" 2>&1); then
    log "ERROR: dkms autoinstall failed: $(printf '%s\n' "$DKMS_OUT" | tail -n 1)"
    DKMS_OUT=$(dkms install "$DKMS_NAME/$DKMS_VER" -k "$(uname -r)" 2>&1) \
      || log "ERROR: dkms install $DKMS_NAME/$DKMS_VER failed: $(printf '%s\n' "$DKMS_OUT" | tail -n 1)"
  fi
fi

if ! MODPROBE_OUT=$(modprobe "$MODULE" 2>&1); then
  log "ERROR: modprobe $MODULE failed: ${MODPROBE_OUT:-unknown}"
fi

if [ ! -e "$PROC" ]; then
  log "ERROR: $PROC is still missing -- the EC executor will fail; reinstall $PKG_HINT"
  exit 1
fi

printf '%s\n' "$MODULE" > "$CONF" || log "WARN: could not write $CONF"
log "repaired: $MODULE loaded, $PROC present"
exit 0
