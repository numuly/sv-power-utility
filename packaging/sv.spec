Name:           sv
Version:        2.1.2
Release:        1%{?dist}
Summary:        Temperature-driven fan and power governor for Panasonic CF-SV1
License:        MIT
URL:            https://github.com/mint/sv
Source0:        %{name}-%{version}.tar.gz
Source1:        vendor.tar.gz
Source2:        sv.sysusers
Source3:        50-sv.preset
Source4:        sv.env
Source5:        sv-acpi_call.conf

ExclusiveArch:  x86_64

# This is a virtual workspace: the declarative cargo buildsystem would call the cargo
# install macro (which cannot install a virtual manifest) before our install body. Keep
# the explicit prep/build/check macros below and disable the auto-selected stages.
%global __buildsystem nil
# The manifest hashes the installed binaries. RPM's debuginfo stripping rewrites them after
# %install, so keep the binaries byte-for-byte as built; unstripped is acceptable for a
# small in-tree Rust stack and keeps `sv doctor` from reporting a false hash mismatch.
%global __strip /bin/true
%global _enable_debug_package 0
%global debug_package %{nil}
# Override the auto-selected declarative install stage: a virtual manifest cannot be
# installed by the cargo install macro, and this spec installs the three binaries by hand.
%define buildsystem_cargo_install() %{nil}

# Hardware contract: ONLY CFSV1* / Panasonic Let's Note CF-SV1. The AML path, command
# bytes, registers and temperature tables are CF-SV1 constants; no other model is supported.
BuildRequires:  cargo-rpm-macros
BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  rustfmt
BuildRequires:  clippy
BuildRequires:  systemd-rpm-macros
BuildRequires:  glibc-langpack-zh

Requires:       systemd
Requires:       python3
Requires:       bash
# acpi_call-dkms is supplied by COPR (rhea/acpi_call), not by Fedora proper. A hard Requires
# would make `dnf install sv` fail before the operator can enable that COPR, so recommend it:
# %post prints the exact COPR + MOK commands (r219 S2). The build stays offline/vendored.
Recommends:     acpi_call-dkms
Requires:       dkms
# The accounts are created by the %pre sysusers scriptlet, so declare them as provided.
Provides:       user(sv) = %{version}-%{release}
Provides:       group(sv) = %{version}-%{release}
Provides:       group(sv-ctl) = %{version}-%{release}
Provides:       user(sv-hw) = %{version}-%{release}
Provides:       group(sv-hw) = %{version}-%{release}
%{?systemd_requires}

%description
SV v2 is a temperature-driven fan and power governor for the Panasonic CF-SV1.
It has an unprivileged governor and a single-writer EC executor.
Only CFSV1* hardware is supported.

On supported CFSV1* hardware a fresh install enables the closed loop so the
governor works out of the box. Set AUTO_ENABLE_CLOSED_LOOP=no in
/etc/sysconfig/sv to keep the firmware in control instead.

# r184 S3: the tray ships in the main package (no subpackage). It is not enabled here.

%prep
%autosetup -n %{name}-%{version}
# Source1 is a cargo vendor tarball containing a top-level vendor/ directory.
tar -xf %{SOURCE1}
%cargo_prep -v vendor

# Relocate every runtime path listed in packaging/README.md. The upstream defaults stay
# untouched in the git repository (the production CF-SV1 keeps /usr/local/...); only this
# build tree is rewritten. Do the manifest first: it lives in datadir, not libexecdir.
sed -i \
  -e 's|/usr/local/lib/sv/manifest.sha256|%{_datadir}/sv/manifest.sha256|g' \
  -e 's|/usr/local/bin|%{_bindir}|g' \
  -e 's|/usr/local/lib/sv|%{_libexecdir}/sv|g' \
  -e 's|/usr/local/share/doc/sv|%{_datadir}/doc/sv|g' \
  -e 's|/root/sv1/ec/evidence|/var/lib/sv/evidence|g' \
  systemd/*.service systemd/*.timer systemd/*.path \
  systemd/sv.service.d/*.conf systemd/sv-sentinel.service.d/*.conf \
  scripts/sv-paths.sh scripts/soak_common.py scripts/check-sandbox-write.sh \
  crates/sv-client/src/paths.rs crates/sv/src/doctor.rs crates/sv-tray/src/main.rs
# The installed helpers import soak_common from the package libexecdir, not from /usr/bin.
sed -i 's|sys.path.insert(0, str(Path(__file__).resolve().parent))|sys.path.insert(0, "%{_libexecdir}/sv")|' \
  scripts/soak-sample.py scripts/soak-verdict.py scripts/soak-drive.py

# These two are libraries that are sourced/imported, not programs. Drop their shebangs so
# rpmlint does not treat a 0644 helper as a broken executable.
sed -i '1{/^#!/d}' scripts/soak_common.py scripts/sv-paths.sh

# Fedora's buildrequire generator resolves crate() dependencies against the distro registry;
# this package vendors its exact lockfile, so per Fedora Rust guidelines that step is skipped.
# The cargo config written by the prep macro with the vendor directory is the only source.

%build
%cargo_build -a

%install
# The cargo install macro cannot install a virtual workspace manifest; install the three
# binaries from the rpm profile explicitly instead. The test suite runs in the check section.
install -d -m 0755 %{buildroot}%{_bindir}
for bin in sv sv-hw sv-tray; do
  install -m 0755 target/rpm/$bin %{buildroot}%{_bindir}/$bin
done

install -d -m 0755 %{buildroot}%{_libexecdir}/sv
install -m 0755 scripts/sv-epp.sh %{buildroot}%{_libexecdir}/sv/sv-epp.sh
install -m 0755 scripts/sv-acpi-guard.sh %{buildroot}%{_libexecdir}/sv/sv-acpi-guard.sh
install -m 0755 scripts/sv-acpi-preflight.sh %{buildroot}%{_libexecdir}/sv/sv-acpi-preflight.sh
install -m 0755 sentinel/sv-sentinel.sh %{buildroot}%{_libexecdir}/sv/sv-sentinel.sh
install -m 0644 scripts/sv-paths.sh %{buildroot}%{_libexecdir}/sv/sv-paths.sh
install -m 0755 scripts/soak-sample.py %{buildroot}%{_bindir}/sv-soak-sample
install -m 0755 scripts/soak-verdict.py %{buildroot}%{_bindir}/sv-soak-verdict
install -m 0755 scripts/soak-drive.py %{buildroot}%{_bindir}/sv-soak-drive
install -m 0644 scripts/soak_common.py %{buildroot}%{_libexecdir}/sv/soak_common.py

install -d -m 0755 %{buildroot}%{_unitdir}
for unit in sv.service sv-hw.service sv-epp.service sv-epp.timer sv-epp.path \
            sv-sentinel.service sv-sentinel.timer sv-soak.service sv-soak.timer \
            sv-acpi-guard.service; do
  install -m 0644 systemd/$unit %{buildroot}%{_unitdir}/$unit
done
install -d -m 0755 %{buildroot}%{_unitdir}/sv.service.d
install -d -m 0755 %{buildroot}%{_unitdir}/sv-sentinel.service.d
install -m 0644 systemd/sv.service.d/*.conf %{buildroot}%{_unitdir}/sv.service.d/
install -m 0644 systemd/sv-sentinel.service.d/*.conf %{buildroot}%{_unitdir}/sv-sentinel.service.d/

install -D -m 0644 systemd/sv.conf.example %{buildroot}%{_sysconfdir}/sv.conf
# r184 S4: the shipped example stays the sim baseline; only the installed config enables
# the measured 0xFF path, with exactly one active line per key.
sed -i \
  -e 's/^# vendor_perf = .*/vendor_perf = true/' \
  -e 's/^# vendor_vr_fallback_c = .*/vendor_vr_fallback_c = 55/' \
  %{buildroot}%{_sysconfdir}/sv.conf
install -D -m 0644 systemd/sv-hw.conf.example %{buildroot}%{_sysconfdir}/sv-hw.conf
install -D -m 0644 systemd/sv-profiles.conf.example %{buildroot}%{_sysconfdir}/sv-profiles.conf
install -D -m 0644 systemd/64-sv-epp-power.rules %{buildroot}%{_udevrulesdir}/64-sv-epp-power.rules
install -D -m 0644 systemd/sv-sentinel.tmpfiles.conf %{buildroot}%{_tmpfilesdir}/sv-sentinel.conf
install -D -m 0644 %{SOURCE3} %{buildroot}%{_presetdir}/50-sv.preset
install -D -m 0644 %{SOURCE4} %{buildroot}%{_sysconfdir}/sysconfig/sv
install -D -m 0644 %{SOURCE5} %{buildroot}%{_sysconfdir}/modules-load.d/sv-acpi_call.conf

install -d -m 0755 %{buildroot}%{_datadir}/sv
( cd %{buildroot}%{_bindir} && sha256sum sv sv-hw sv-tray ) \
  > %{buildroot}%{_datadir}/sv/manifest.sha256
# Ownership is set by %attr below, not at build time (sv is an install-time account).
install -d -m 2775 %{buildroot}/var/lib/sv
install -d -m 0755 %{buildroot}/var/lib/sv/evidence

install -D -m 0644 docs/man/sv.1 %{buildroot}%{_mandir}/man1/sv.1
gzip -n %{buildroot}%{_mandir}/man1/sv.1
%cargo_vendor_manifest
%cargo_license_summary -a
%cargo_license -a

%check
# The menu tests assert the zh_CN wording in several places; the build root defaults to C
# and would pick the English Text table. zh_CN.utf8 is part of glibc-langpack-zh on Fedora.
export LANG=zh_CN.utf8
export LC_ALL=zh_CN.utf8
%{__cargo} test --offline --locked --all-features --profile rpm -- --test-threads=1

%pre
%sysusers_create_package sv %{SOURCE2}

%post
# r224 S7: enable/preset the stack only on the supported hardware, matching debian/sv.postinst
# and the Arch install scriptlet. On an unsupported host sv-hw refuses before any EC write;
# enabling it here only produces failed units, so keep the unit cache fresh and stop there.
product="$(cat /sys/class/dmi/id/product_name 2>/dev/null || true)"
case "$product" in
    CFSV1*)
        %systemd_post sv.service sv-hw.service sv-epp.service sv-epp.timer sv-epp.path sv-sentinel.service sv-sentinel.timer sv-soak.service sv-soak.timer sv-acpi-guard.service
        ;;
    *)
        systemctl daemon-reload >/dev/null 2>&1 || :
        ;;
esac
systemd-tmpfiles --create %{_tmpfilesdir}/sv-sentinel.conf >/dev/null 2>&1 || :
# Out-of-box setup on a fresh install. On CFSV1 the systemd_post macro above
# enabled our units through 50-sv.preset (which wins over Fedora's 99-default
# disable-all).
if [ "$1" -eq 1 ] && [ -d /run/systemd/system ]; then
    AUTO_ENABLE_CLOSED_LOOP=yes
    [ -f %{_sysconfdir}/sysconfig/sv ] && . %{_sysconfdir}/sysconfig/sv
    product="$(cat /sys/class/dmi/id/product_name 2>/dev/null || true)"
    case "$product" in
        CFSV1*)
            for u in $(awk -F: '$3>=1000 && $3<65534 && $7 !~ /(nologin|false)$/ {print $1}' /etc/passwd); do
                case "$u" in sv|sv-hw) continue ;; esac
                if ! id -nG "$u" 2>/dev/null | grep -qw sv-ctl; then
                    usermod -aG sv-ctl "$u" 2>/dev/null || true
                    echo "sv: added $u to sv-ctl (re-login for current sessions)"
                fi
            done
            if [ "$AUTO_ENABLE_CLOSED_LOOP" = "yes" ] && [ ! -e /var/lib/sv/mode ]; then
                printf 'sv\n' > /var/lib/sv/mode 2>/dev/null || true
                chown sv:sv-ctl /var/lib/sv/mode 2>/dev/null || true
                chmod 0664 /var/lib/sv/mode 2>/dev/null || true
                echo "sv: CFSV1* detected -> closed loop enabled (switch: %{_sysconfdir}/sysconfig/sv)"
            fi
            if [ "$AUTO_ENABLE_CLOSED_LOOP" = "yes" ]; then
                systemctl daemon-reload >/dev/null 2>&1 || true
                systemctl restart sv-hw.service >/dev/null 2>&1 || true
                systemctl restart sv.service >/dev/null 2>&1 || true
                # Let the governor write the OS lever before the one-shot applier.
                sleep 2
                systemctl restart sv-epp.service >/dev/null 2>&1 || true
                systemctl start sv-sentinel.timer sv-epp.timer sv-epp.path sv-soak.timer >/dev/null 2>&1 || true
            fi
            ;;
        *)
            echo "sv: unsupported hardware ($product); closed loop left dormant."
            ;;
    esac
fi

# r219 S2: read-only readiness hint (COPR acpi_call module / kernel headers / Secure Boot
# MOK). It never installs, builds or modprobes, and always exits 0, so %post cannot fail.
if [ -x %{_libexecdir}/sv/sv-acpi-preflight.sh ]; then
    %{_libexecdir}/sv/sv-acpi-preflight.sh || :
fi

%preun
%systemd_preun sv.service sv-hw.service sv-epp.service sv-epp.timer sv-epp.path sv-sentinel.service sv-sentinel.timer sv-soak.service sv-soak.timer sv-acpi-guard.service

%postun
%systemd_postun_with_restart sv.service sv-hw.service sv-epp.service sv-epp.timer sv-epp.path sv-sentinel.service sv-sentinel.timer sv-soak.service sv-soak.timer sv-acpi-guard.service

%files
%license LICENSE cargo-vendor.txt
%doc README.md DESIGN.md REPRODUCIBLE.md DEPLOYMENT.md
%doc docs/FINDINGS.md docs/GATES.md docs/GLOSSARY.md docs/OWNERSHIP.md
%doc docs/PLATFORMS.md docs/ROADMAP.md docs/SKIN-THERMAL.md docs/sv-spec.md
%{_bindir}/sv
%{_bindir}/sv-hw
%{_bindir}/sv-tray
%{_bindir}/sv-soak-sample
%{_bindir}/sv-soak-verdict
%{_bindir}/sv-soak-drive
%dir %{_libexecdir}/sv
%{_libexecdir}/sv/soak_common.py
%{_libexecdir}/sv/sv-epp.sh
%{_libexecdir}/sv/sv-sentinel.sh
%{_libexecdir}/sv/sv-acpi-guard.sh
%{_libexecdir}/sv/sv-acpi-preflight.sh
%{_libexecdir}/sv/sv-paths.sh
%{_unitdir}/*.service
%{_unitdir}/*.timer
%{_unitdir}/*.path
%dir %{_unitdir}/sv.service.d
%{_unitdir}/sv.service.d/*.conf
%dir %{_unitdir}/sv-sentinel.service.d
%{_unitdir}/sv-sentinel.service.d/*.conf
%config(noreplace) %{_sysconfdir}/sv.conf
%config(noreplace) %{_sysconfdir}/sv-hw.conf
%config(noreplace) %{_sysconfdir}/sv-profiles.conf
%{_udevrulesdir}/64-sv-epp-power.rules
%{_tmpfilesdir}/sv-sentinel.conf
%{_presetdir}/50-sv.preset
%config(noreplace) %{_sysconfdir}/sysconfig/sv
%{_sysconfdir}/modules-load.d/sv-acpi_call.conf
%{_datadir}/sv/manifest.sha256
%attr(2775,sv,sv-ctl) %dir /var/lib/sv
%dir /var/lib/sv/evidence
%ghost %attr(0755,sv,sv-ctl) /run/sv-sentinel
%ghost %attr(0644,sv,sv-ctl) /run/sv-sentinel/governor.lock
%ghost %attr(0755,root,root) /run/sv-platform
%{_mandir}/man1/sv.1*

%changelog
* Mon Dec 07 2026 sv v2 <sv@example.invalid> - 2.1.2-1
- sv doctor: judge package installs against the packaged manifest (r223).
- Help/man/units: topology-neutral deploy help, man 2.1.2 with no deploy.sh-only
  doc path, Documentation=man:sv(1) (r224).
- RPM: enable the stack only on CFSV1* (DMI gate like deb/Arch) (r224).
- No control-law changes.

* Sun Dec 06 2026 sv v2 <sv@example.invalid> - 2.1.1-1
- Install-and-use: recommend acpi_call-dkms (COPR hint in %post) and run the
  read-only acpi_call preflight; no hard COPR dependency.
- Fan release: clear the PI integral on a landed release (no 1-5% re-acquire).
- Keep the 45/180 bootstrap pair (A-lite reverted after a real-machine A/B).
- sv doctor: 15th pl-heartbeat check.

* Sat Nov 28 2026 sv v2 <sv@example.invalid> - 2.1.0-3
- Out-of-box install: preset enables the unit stack, fresh CFSV1* installs arm
  the closed loop, human users join sv-ctl, and an explicit switch in
  /etc/sysconfig/sv makes the behavior reversible.
- Ship a dedicated modules-load.d snippet for acpi_call.

* Mon Nov 23 2026 sv v2 <sv@example.invalid> - 2.1.0-1
- Initial offline-vendored Fedora package for CF-SV1; no automatic enablement.
