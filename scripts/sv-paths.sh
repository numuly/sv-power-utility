#!/usr/bin/env bash
# r176 S1: the ONE shell read point for the packaging path overrides.
# Sourced by the helper scripts from their own directory (repo scripts/ or installed
# $SV_LIBEXECDIR). A package may sed the defaults here to its %{_bindir}/%{_libexecdir}.
SV_BINDIR="${SV_BINDIR:-/usr/local/bin}"
SV_LIBEXECDIR="${SV_LIBEXECDIR:-/usr/local/lib/sv}"
SV_DOCDIR="${SV_DOCDIR:-/usr/local/share/doc/sv}"

# Explicit drill overrides (SV_BIN / SV_HW_BIN / SV_TRAY_BIN) keep their old priority:
# they win over SV_BINDIR, which wins over the single-node default.
sv_bin() { printf '%s' "${SV_BIN:-$SV_BINDIR/sv}"; }
sv_hw_bin() { printf '%s' "${SV_HW_BIN:-$SV_BINDIR/sv-hw}"; }
sv_tray_bin() { printf '%s' "${SV_TRAY_BIN:-$SV_BINDIR/sv-tray}"; }
