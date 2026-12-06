#!/bin/sh
# sv-acpi-preflight.sh -- read-only acpi_call readiness check (DEB/RPM/Arch share it).
#
# Prints the exact repair commands when the acpi_call device, the kernel headers or the
# Secure Boot MOK are missing. It NEVER installs, builds, modprobes or writes anything,
# and always exits 0: a package maintainer script must not fail because of it.
#
# Overrides (drills/tests):
#   SV_ACPI_PROC         device to test            (default /proc/acpi/call)
#   SV_ACPI_HEADERS      kernel build directory    (default /lib/modules/$(uname -r)/build)
#   SV_ACPI_MOKUTIL      mokutil command           (empty = skip the Secure Boot check)
#   SV_ACPI_DKMS         dkms command              (empty = skip the DKMS status check)
#   SV_ACPI_OS_RELEASE   os-release file           (default /etc/os-release)
set -u

proc=${SV_ACPI_PROC:-/proc/acpi/call}
krel=$(uname -r)
headers=${SV_ACPI_HEADERS:-/lib/modules/$krel/build}
mokutil=${SV_ACPI_MOKUTIL-mokutil}
dkms=${SV_ACPI_DKMS-dkms}
osrel=${SV_ACPI_OS_RELEASE:-/etc/os-release}

id=${ID:-}
id_like=${ID_LIKE:-}
if [ -r "$osrel" ]; then
    # shellcheck disable=SC1090
    . "$osrel" 2>/dev/null || true
    id=${ID:-$id}
    id_like=${ID_LIKE:-$id_like}
fi

# Distro-specific commands. Arch's headers package follows the running kernel flavour.
arch_headers=linux-headers
case "$krel" in
    *-lts) arch_headers=linux-lts-headers ;;
    *-zen) arch_headers=linux-zen-headers ;;
    *-hardened) arch_headers=linux-hardened-headers ;;
esac
case "${id} ${id_like}" in
    *debian* | *ubuntu*)
        module_cmd='sudo apt install acpi-call-dkms dkms'
        headers_cmd="sudo apt install linux-headers-$krel"
        ;;
    *fedora* | *rhel* | *centos*)
        module_cmd='sudo dnf copr enable rhea/acpi_call && sudo dnf install acpi_call-dkms'
        headers_cmd="sudo dnf install kernel-devel-$krel"
        ;;
    *arch*)
        module_cmd='sudo pacman -S acpi-call-dkms dkms'
        headers_cmd="sudo pacman -S $arch_headers"
        ;;
    *)
        module_cmd='install acpi_call-dkms and dkms from your distribution'
        headers_cmd="install the kernel headers for $krel"
        ;;
esac

say() { printf '%s\n' "$*"; }
problems=0

if [ ! -e "$proc" ]; then
    problems=1
    say "sv: $proc is missing: the acpi_call module is not installed or not loaded."
    say "    without it the fan and power limits stay under firmware control."

    if [ -n "$dkms" ] && command -v "$dkms" >/dev/null 2>&1; then
        status=$("$dkms" status 2>/dev/null | grep -E '^acpi[_-]call/' || true)
        if [ -z "$status" ]; then
            say "    dkms: acpi_call is not registered."
            say "    -> $module_cmd"
        else
            printf '%s\n' "$status" | while IFS= read -r line; do
                printf '    dkms: %s\n' "$line"
            done
            if ! printf '%s\n' "$status" | grep -F ", $krel," | grep -q 'installed'; then
                say "    dkms: acpi_call is not built for the running kernel $krel."
                say "    -> sudo dkms autoinstall"
            fi
        fi
    else
        say "    dkms is not installed."
        say "    -> $module_cmd"
    fi

    if [ ! -d "$headers" ]; then
        say "    headers: $headers is missing."
        say "    -> $headers_cmd"
    fi

    if [ -n "$mokutil" ] && command -v "$mokutil" >/dev/null 2>&1; then
        if "$mokutil" --sb-state 2>/dev/null | grep -qi 'SecureBoot enabled'; then
            say "    Secure Boot is on: the DKMS module needs a one-time MOK enrolment."
            say "    -> sudo dkms generate_mok && sudo mokutil --import /var/lib/dkms/mok.pub"
            say "    -> reboot, then enrol the key in the blue MOK screen"
        fi
    else
        say "    Secure Boot: mokutil is not installed; install it (recommended) to check/enrol the MOK."
    fi
elif [ ! -d "$headers" ]; then
    # The module is loaded now, but DKMS cannot rebuild it after the next kernel update.
    problems=1
    say "sv: $headers is missing; the acpi_call module cannot be rebuilt after a kernel update."
    say "    -> $headers_cmd"
fi

[ "$problems" -eq 0 ] || say "    (diagnostic only: nothing was installed, built or loaded)"
exit 0
