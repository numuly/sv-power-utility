//! `sv doctor` — one read-only pass that answers "is this machine self-consistent?".
//!
//! It automates the five review questions: is the deployed stack the one we built, is there
//! exactly one EC writer, does the state on disk still tell the truth, has a schema/permission
//! drifted, and would the sentinel be satisfied with the governor's heartbeat?
//!
//! Two halves, so the interesting half is testable without a machine:
//!
//! * [`collect`] does every I/O (one `Status` round trip, one `systemctl show`, a few file
//!   reads, two `--version` probes);
//! * [`diagnose`] is pure and turns the [`Snapshot`] into one [`Check`] per line (the list
//!   below is the count; a number written here would rot).
//!
//! The whole command is read-only: it never sends a write request, never starts or stops a
//! unit, and never creates a file. A missing executor is **not** an early exit — that is
//! exactly when the other checks matter.

use std::collections::BTreeMap;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use sv_client::paths;
use sv_core::{ControlRead, TierRead, classify_control, classify_tier};
use sv_ipc::typed::{Reply, Request};

use crate::client::unix_client;
use crate::config::GovernorConfig;
use crate::degrade::WriterState;

/// The sentinel's default heartbeat path (`SV_SENTINEL_HEARTBEAT` in
/// `sentinel/sv-sentinel.sh`). `sv.service` passes `--heartbeat` explicitly; when a one-shot
/// CLI run has neither the flag nor the config key, this is the file the sentinel watches.
pub const DEFAULT_HEARTBEAT: &str = "/run/sv-sentinel/heartbeat";

/// How old (seconds) the heartbeat may be before it is worth a warning.
pub const HEARTBEAT_WARN_SECS: u64 = 30;

/// The sentinel's trip threshold, from the ONE constant `sv policy` also prints (TASKS C5);
/// a doctor that used a different number would report a state the sentinel does not act on.
pub const HEARTBEAT_STALE_SECS: u64 = sv_core::HEARTBEAT_STALE_S;

/// The sentinel's resume grace, same source (TASKS C5).
pub const HEARTBEAT_GRACE_SECS: u64 = sv_core::GRACE_S;

// The manifest `deploy.sh` writes next to the installed binaries (round 28 S1) is read through
// `paths::deploy_manifest` (r176 S3): `SV_DEPLOY_MANIFEST` overrides the default
// `/usr/local/lib/sv/manifest.sha256`, so a package can point it at its own datadir. It stays
// world-readable on purpose: an unprivileged `sv doctor` can verify the deployed set without
// access to a build checkout.

/// Where a root/dev run looks for the binaries it built. `SV_BUILD_DIR` overrides the
/// checkout compiled into this binary (round 28 S5: no hard-coded `/root/...`).
const BUILD_DIR_ENV: &str = "SV_BUILD_DIR";

/// The units `doctor` reports on, in output order.
const UNITS: [&str; 7] = [
    "sv.service",
    "sv-hw.service",
    "sv-sentinel.timer",
    "sv-epp.timer",
    "sv-epp.path",
    "sv-epp.service",
    "sv-soak.timer",
];

/// Severity of one check. Warnings are informational; only a failure changes the exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    /// The word used in the human output and in `--json`.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Fail => "fail",
        }
    }
}

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// Stable identifier (`executor`, `writer`, …), also the `--json` key.
    pub name: &'static str,
    pub level: Level,
    /// The sentence printed after the name.
    pub detail: String,
    /// The rest of a multi-line finding. The human line stays one line (`(+N more)`);
    /// `--json` carries every note so nothing is truncated for a script.
    pub notes: Vec<String>,
}

/// `systemctl show` fields we need for one unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitState {
    pub active: String,
    pub file: String,
    pub load: String,
}

/// Permissions of the control socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketInfo {
    pub path: PathBuf,
    pub is_socket: bool,
    pub uid: u32,
    pub gid: u32,
    /// The permission bits only (`mode & 0o777`).
    pub mode: u32,
}

/// Installed vs reference hashes for one binary (round 28 S1/S5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryHash {
    pub name: &'static str,
    /// sha256 of `/usr/local/bin/<name>`.
    pub installed: Option<String>,
    /// sha256 recorded by `deploy.sh` in the deploy manifest; `None` when the file is missing,
    /// unreadable or has no valid line for this binary.
    pub manifest: Option<String>,
    /// sha256 in the build checkout's `target/release`; `None` when there is no checkout
    /// (a packaged install is not a failure).
    pub built: Option<String>,
}

/// A running binary's identity (TASKS r114 T167). The installed file hash alone cannot tell
/// that the PROCESS still maps the old inode: after a deploy the file is new, the running
/// process is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningBinary {
    /// `sv`, `sv-hw` or `sv-tray`; also names the unit to restart.
    pub name: &'static str,
    pub pid: u32,
    /// `/proc/<pid>/exe`, as read (already contains ` (deleted)` when it was unlinked).
    pub exe: String,
    pub deleted: bool,
    pub hash: Option<String>,
}

/// The verdict for one running binary, kept pure so it can be tested without a machine.
///
/// `Unverified` is the third state (TASKS r115 T182): an unprivileged `sv doctor` cannot read
/// another uid's `/proc/<pid>/exe`, so "no hash" must not be reported as "stale code".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunningVerdict {
    Ok,
    Warn(String),
    Unverified(String),
}

/// Compare a running process with the installed file (TASKS r114 T167).
///
/// `installed`/`running` are sha256 hex strings. A running process whose exe was deleted, or
/// whose hash differs, is running OLD CODE and must be restarted; that is exactly what
/// `sv doctor` used to miss.
#[must_use]
pub fn running_verdict(
    name: &str,
    installed: Option<&str>,
    running: Option<&str>,
    deleted: bool,
) -> RunningVerdict {
    if deleted {
        return RunningVerdict::Warn(format!(
            "the running {name} binary was deleted from the installed path; restart {name}"
        ));
    }
    match (installed, running) {
        (Some(installed), Some(running)) if installed == running => RunningVerdict::Ok,
        (Some(_), Some(_)) => RunningVerdict::Warn(format!(
            "the running {name} is not the installed binary; restart {name}"
        )),
        // A missing INSTALLED hash is a deploy problem, not a permission problem: keep it
        // visible at the deploy check's existing severity.
        (None, _) => RunningVerdict::Warn(format!(
            "cannot verify the running {name} (installed hash unreadable)"
        )),
        // The process exists and the installed file is known, but /proc/<pid>/exe could not
        // be hashed: an unprivileged caller hits this by design. Do not cry "old binary".
        (Some(_), None) => RunningVerdict::Unverified(format!(
            "running {name} hash needs root (/proc/<pid>/exe is not readable)"
        )),
    }
}

/// Everything `diagnose` needs, gathered by [`collect`]. Every field is "None = could not
/// read", never a guess.
#[derive(Debug, Default)]
pub struct Snapshot {
    pub status: Option<Reply>,
    pub units: BTreeMap<String, UnitState>,
    pub socket: Option<SocketInfo>,
    pub socket_path: PathBuf,
    /// Age of the heartbeat in BOOTTIME seconds, when it could be read.
    pub heartbeat_age: Option<u64>,
    /// `None` when the governor was not configured to write one.
    pub heartbeat_path: Option<PathBuf>,
    /// `/var/lib/sv/mode` (policy mode: `sv|system`), three-state (round 22).
    pub control: ControlRead,
    /// `/var/lib/sv/tier`, three-state (round 22).
    pub tier: TierRead,
    pub ppd: Option<String>,
    pub ppd_error: Option<String>,
    /// Version reported by `sv`, `sv-hw` and `sv-tray`.
    pub versions: BTreeMap<&'static str, Option<String>>,
    /// Binaries that could not be executed at all (as opposed to a bad `--version`).
    pub missing_binaries: Vec<&'static str>,
    pub config_warnings: Vec<String>,
    pub config_errors: Vec<String>,
    pub config_path: PathBuf,
    /// The group id of `sv-ctl`, from `/etc/group`.
    pub sv_ctl_gid: Option<u32>,
    /// A `panafanpwr` process alive anywhere on the machine (the retired writer).
    pub legacy_writer: bool,
    /// `sv-hw`'s `(uid, CapEff)` from `/proc/<MainPID>/status` (round 27 S12).
    pub executor_privileges: Option<(u32, String)>,
    /// `sv-hw`'s `NRestarts` (round 27 S12).
    pub executor_restarts: Option<u32>,
    /// How many live (`--live`) `sv-hw` processes exist (single-writer evidence).
    pub executor_processes: usize,
    /// Whether a live `sv-hw` was started with `--ppd` (TASKS S6: it must not be; the
    /// executor no longer observes PPD and the unit no longer passes the flag).
    pub executor_ppd_flag: bool,
    /// How many `sv-hw --shadow` processes exist (round 28 S5). TASKS r66 T72: a shadow is
    /// still a second ACCESSOR of the write-then-read mailbox, so it must never run beside a
    /// live executor -- the pair is a `writer` failure, not a harmless read-only replay.
    pub executor_shadows: usize,
    /// Per-binary installed/manifest/built hashes (round 28 S1/S5).
    pub binary_hashes: Vec<BinaryHash>,
    /// The binaries that are RUNNING, with the hash of what their `/proc/<pid>/exe` maps
    /// (TASKS r114 T167). Empty for a stopped unit or no tray.
    pub running: Vec<RunningBinary>,
    /// The OS-lever applier's own read-back (round 26 S7 / round 27 S2):
    /// `(status, no_turbo, epp)`. `None` = no record yet (the timer has not run).
    pub epp_applied: Option<(sv_core::policy::EppApplied, Option<String>, Option<String>)>,
    /// TASKS r129 T222: whether `/proc/acpi/call` exists (the `Dark` half of the writer
    /// classification; presence, not read permission). `SV_ACPI_CALL` overrides the path.
    pub acpi_writer_present: bool,
    /// TASKS r109 T151/T153: the published turbo guard and its age.
    pub turbo_guard: sv_core::TurboGuard,
    pub turbo_guard_reason: String,
    pub turbo_guard_age: Option<u64>,
    /// TASKS r144 S1: expected vs published vs live OS lever (the `epp` check compares them).
    pub lever: Option<LeverView>,
    /// TASKS r147 S1: the platform decision every writer consumes (executor record -> DMI ->
    /// unknown). Read through the SAME module as the governor and the tray.
    pub platform: sv_core::platform::PlatformRead,
    /// r217 S1: `/run/sv-sentinel/pl-heartbeat` (next to `fan-source`). Read-only.
    pub pl_heartbeat_path: PathBuf,
    /// The `boottime` value in that file; `None` when the file is missing/unreadable.
    pub pl_heartbeat_boottime: Option<u64>,
    /// The `boot_id` value in that file.
    pub pl_heartbeat_boot_id: Option<String>,
    /// `now - boottime` (negative = a record from the future); `None` when unreadable.
    pub pl_heartbeat_age: Option<i64>,
    /// The current kernel boot id; `None` when `/proc/sys/kernel/random/boot_id` is unreadable.
    pub current_boot_id: Option<String>,
    /// `config.params.pl_reassert` (the PL heartbeat period), seconds.
    pub pl_reassert_s: u64,
    /// `config.pl_per_tier || config.pl_watts.is_some()` — the engine's `pl_authority`.
    pub pl_authority: bool,
    /// r219 S1: non-empty output of the read-only `sv-acpi-preflight.sh` (missing module,
    /// kernel headers or Secure Boot MOK), already joined into one line. `None` = healthy
    /// or the script is not installed.
    pub acpi_preflight: Option<String>,
    /// r223 S1: true for the package layout (`bindir` is `/usr/bin`, manifest under
    /// `/usr/share/sv`). A deb/RPM/Arch build is NOT byte-identical to a development build
    /// (the packaging rewrites paths), so the checkout's `target/release` must not be the
    /// reference there: the packaged manifest is the deployment record.
    pub package_install: bool,
    /// r223 S1: the manifest named in the deploy detail (`SV_DEPLOY_MANIFEST` already
    /// applied). Only used to make the human/JSON text say which reference was used.
    pub deploy_manifest: PathBuf,
}

/// TASKS r144 S1: the three values the `epp` check must show side by side.
#[derive(Debug, Clone)]
pub struct LeverView {
    pub expected_no_turbo: u8,
    pub expected_epp: &'static str,
    /// `(no_turbo, epp)` from `/run/sv-sentinel/lever`; `None` = absent/short.
    pub lever: Option<(Option<u8>, Option<String>)>,
    pub actual_no_turbo: Option<u8>,
    pub actual_epp: Option<String>,
    /// `mode=system` hands EPP to PPD: compare `no_turbo` only.
    pub system: bool,
}

/// Gather the snapshot. Read-only: one status request, one `systemctl show`, file reads,
/// and two `--version` probes.
#[must_use]
pub fn collect(config: &GovernorConfig, config_path: &Path, socket: &Path) -> Snapshot {
    let status = unix_client(socket).send(Request::Status);
    // TASKS S6 (F2): the executor no longer observes PPD; the unprivileged side reads it with
    // `busctl` (one call, 2 s timeout). A failure is `unknown` plus the reason, never a
    // remembered profile.
    let ppd_read = sv_client::read_active_profile();
    let mut missing_binaries = Vec::new();
    let heartbeat_path = config.heartbeat.clone().or_else(|| {
        Path::new(DEFAULT_HEARTBEAT)
            .exists()
            .then(|| PathBuf::from(DEFAULT_HEARTBEAT))
    });
    let (executor_processes, executor_shadows) = count_executor_processes();
    let (turbo_guard, turbo_guard_reason, turbo_guard_age) = sv_client::state::read_turbo_guard();
    // TASKS r144 S1: the SAME algorithm `sv policy` uses, plus the governor's published file
    // and the live sysfs nodes. Read-only; the environment overrides are shared with FileHost.
    let policy = sv_client::read_policy_snapshot(config);
    let lever = Some(LeverView {
        expected_no_turbo: policy.no_turbo_guarded(),
        expected_epp: policy.lever().1,
        lever: crate::host::read_lever_file(),
        actual_no_turbo: crate::host::sysfs_no_turbo(),
        actual_epp: crate::host::sysfs_epp(),
        system: policy.control == sv_core::ControlMode::System,
    });
    let executor_ppd_flag = live_executor_asks_for_ppd();
    // r217 S1: the PL heartbeat record is next to fan-source and is written only after a
    // landed re-assert (r214 S3). Read it here so the check is pure.
    // r223 S1: package topology. `deploy.sh` installs into `/usr/local/bin` and builds from
    // this checkout, so its `target/release` is the deployment source. A package installs
    // into `/usr/bin` and records `/usr/share/sv/manifest.sha256`; the checkout build is a
    // different artifact by construction, so the manifest is authoritative there.
    let package_install = sv_client::paths::bindir() == Path::new("/usr/bin");
    let pl_heartbeat_path = config.fan_source_file.with_file_name("pl-heartbeat");
    let now = sv_client::state::uptime_seconds();
    let (pl_heartbeat_boottime, pl_heartbeat_boot_id, pl_heartbeat_age) =
        probe_pl_heartbeat(&pl_heartbeat_path, now);
    Snapshot {
        status,
        units: probe_units(),
        socket: probe_socket(socket),
        socket_path: socket.to_path_buf(),
        heartbeat_age: heartbeat_path.as_deref().and_then(probe_heartbeat),
        heartbeat_path,
        control: classify_control(sv_client::paths::read_policy_state(&config.mode_file)),
        tier: classify_tier(sv_client::paths::read_policy_state(&config.intent_file)),
        ppd: ppd_read.profile,
        ppd_error: ppd_read.error,
        versions: probe_versions(&mut missing_binaries),
        missing_binaries,
        config_warnings: config.warnings.clone(),
        config_errors: config.validate().err().unwrap_or_default(),
        config_path: config_path.to_path_buf(),
        sv_ctl_gid: group_gid("sv-ctl"),
        legacy_writer: legacy_writer_running(),
        executor_privileges: probe_privileges(),
        executor_restarts: probe_restarts(),
        executor_processes,
        executor_shadows,
        executor_ppd_flag,
        binary_hashes: probe_hashes(),
        running: probe_running(),
        epp_applied: std::fs::read_to_string(sv_core::policy::EPP_APPLIED_FILE)
            .ok()
            .and_then(|text| {
                let (status, no_turbo, epp) = sv_core::policy::parse_epp_applied(&text);
                status.map(|status| (status, no_turbo, epp))
            }),
        turbo_guard,
        turbo_guard_reason,
        turbo_guard_age,
        lever,
        acpi_writer_present: sv_client::acpi::writer_present(),
        platform: sv_client::platform::read(),
        pl_heartbeat_path,
        pl_heartbeat_boottime,
        pl_heartbeat_boot_id,
        pl_heartbeat_age,
        current_boot_id: sv_client::state::boot_id(),
        pl_reassert_s: config.params.pl_reassert,
        pl_authority: config.pl_per_tier || config.pl_watts.is_some(),
        acpi_preflight: probe_acpi_preflight(),
        package_install,
        deploy_manifest: sv_client::paths::deploy_manifest(),
    }
}

/// The checks, in their fixed order (this list IS the count).
#[must_use]
pub fn diagnose(snap: &Snapshot) -> Vec<Check> {
    vec![
        check_executor(snap),
        check_writer(snap),
        check_units(snap),
        check_socket(snap),
        check_limits(snap),
        check_heartbeat(snap),
        check_pl_heartbeat(snap),
        check_policy(snap),
        check_epp(snap),
        check_privileges(snap),
        check_deploy(snap),
        check_versions(snap),
        check_config(snap),
        check_turbo_guard(snap),
        check_platform(snap),
        check_power(snap),
    ]
}

/// TASKS r239 S6: package power is an OBSERVATION the governor's guards depend on.
///
/// `sv-hw` opens `intel-rapl:0/energy_uj` before dropping privileges; if the powercap
/// attribute is created later, that boot has no package power (measured 2026-12-11/12). The
/// r239 fix retries for 10 s, but a late/absent attribute is still possible, so say it out
/// loud instead of letting the degraded guards be silent.
fn check_power(snap: &Snapshot) -> Check {
    let Some(reply) = &snap.status else {
        // No executor answer is already reported by the executor check; do not double-report.
        return ok("power", "not checked (no executor reply)");
    };
    let Reply::Status { power_watts, .. } = reply else {
        return ok("power", "not checked (no status reply)");
    };
    match power_watts {
        Some(watts) if watts.is_finite() && *watts >= 0.0 => {
            ok("power", format!("package power {watts:.1} W (RAPL)"))
        }
        _ => warn(
            "power",
            "package power unavailable: intel-rapl:0/energy_uj was not readable at start or \
             the RAPL attribute appeared late; the >21 W domain guard and the 1 s peak guard \
             are inactive this boot",
        ),
    }
}

/// TASKS r147 S1: the platform line. `supported=yes` is ok; a supported model started with
/// `--force-platform` is a warning (it drives, but the UI must say forced); an unsupported or
/// undeterminable machine is a FAILURE, because this build writes nothing there by design.
fn check_platform(snap: &Snapshot) -> Check {
    let read = &snap.platform;
    let core = format!(
        "{} ({}), source={}{}",
        read.id_text(),
        match read.supported {
            Some(true) => "supported",
            Some(false) => "unsupported",
            None => "undetermined",
        },
        read.source.as_str(),
        if read.forced { ", forced" } else { "" }
    );
    // TASKS r148 S1: forced is checked FIRST. A forced start DOES drive (may_drive()), so a
    // `fail`/`nothing is written` line here was the opposite of the machine's behaviour.
    if read.forced {
        let detail = if read.supported == Some(false) {
            format!(
                "{core}; forced start (not a supported model); it drives the CF-SV1 contract \
                 anyway (the {} EC allowlist) -- drill only",
                sv_core::platform::SUPPORTED_PREFIX
            )
        } else {
            format!("{core}; forced start (a drill; no platform check was applied)")
        };
        return warn("platform", detail);
    }
    match read.supported {
        Some(true) => ok("platform", core),
        Some(false) => fail(
            "platform",
            format!(
                "{core}; every writer refuses (this build drives {} only), nothing is written",
                sv_core::platform::SUPPORTED_PREFIX
            ),
        ),
        None => warn(
            "platform",
            format!("{core}; fail-closed: nothing is written"),
        ),
    }
}

/// TASKS r109 T153: the turbo guard is a SAFETY record, not a health verdict. `deny` is the
/// guard doing its job (hot, battery, invalid mode), so it is `ok`; only a missing/stale
/// record is a warning (turbo is being forced off with no fresh evidence).
fn check_turbo_guard(snap: &Snapshot) -> Check {
    let mode = snap.control.name().unwrap_or("invalid");
    let age = snap
        .turbo_guard_age
        .map_or_else(|| "-".to_owned(), |age| format!("{age}s"));
    let core = format!(
        "guard={} ({}), mode={mode}, age={age}",
        snap.turbo_guard.name(),
        snap.turbo_guard_reason
    );
    match snap.turbo_guard {
        sv_core::TurboGuard::Missing | sv_core::TurboGuard::Stale(_) => warn(
            "turbo guard",
            format!("{core}; turbo is forced off, no fresh guard"),
        ),
        sv_core::TurboGuard::Allow | sv_core::TurboGuard::Deny(_) => ok("turbo guard", core),
    }
}

/// TASKS S2 (F3): "the firmware's table governs" and "I was just restarted and do not know"
/// used to be the same `limits: null`. Only the second one is worth a warning: the governor
/// re-sends the cap on the reconnect tick, so a LIVE executor that still does not know is a
/// state to look at, not a failure (the EC keeps whatever it had until then).
fn check_limits(snap: &Snapshot) -> Check {
    let Some(Reply::Status {
        mode,
        authoritative,
        limits_known,
        pl_mode,
        ..
    }) = &snap.status
    else {
        return ok("limits", "not reported (no status reply)");
    };
    // TASKS r38 S1: in vendor mode the EXPECTED state is "no custom cap" (the firmware's
    // 0xFF governs 0xCA/0xCB); that is a decision, not an unconfirmed write.
    if pl_mode.as_deref() == Some("vendor") {
        return ok(
            "limits",
            "vendor 0xFF policy in force (performance tier); the firmware's own table governs",
        );
    }
    // Shadow cannot write, so "not confirmed" is the honest and expected answer there.
    if *limits_known || !(*authoritative && mode == "live") {
        return ok(
            "limits",
            if *limits_known {
                "the executor has confirmed a power limit"
            } else {
                "not applicable (the executor is not the live writer)"
            },
        );
    }
    warn(
        "limits",
        "the executor has not confirmed a power limit since it started; `sv status` says \
         unknown, the EC may still hold the previous cap until the governor re-sends it \
         (one tick after the reconnect)",
    )
}

/// Round 26 S7: the OS lever's applier reports what it ACTUALLY read back. A failed write is
/// visible here instead of only in the journal.
fn check_epp(snap: &Snapshot) -> Check {
    if snap
        .units
        .get("sv-epp.service")
        .is_some_and(|unit| unit.active == "failed")
    {
        return warn(
            "epp",
            "sv-epp.service is failed; the OS lever may be stale (see journalctl -u sv-epp)",
        );
    }
    // TASKS r144 S1: the applied record alone is not enough -- r143 published a lever with
    // `no_turbo=0` while `sv policy` said 1 and doctor stayed green. Compare expected vs the
    // published lever vs the machine's actual values FIRST, and name all three.
    if let Some(view) = &snap.lever {
        let lever = view.lever.as_ref();
        let lever_text = lever.map_or_else(
            || "absent".to_owned(),
            |(no_turbo, epp)| {
                format!(
                    "no_turbo={} epp={}",
                    no_turbo.map_or_else(|| "?".to_owned(), |v| v.to_string()),
                    epp.as_deref().unwrap_or("?")
                )
            },
        );
        let machine_text = format!(
            "no_turbo={} epp={}",
            view.actual_no_turbo
                .map_or_else(|| "?".to_owned(), |v| v.to_string()),
            view.actual_epp.as_deref().unwrap_or("?")
        );
        let bad_no_turbo = view.actual_no_turbo != Some(view.expected_no_turbo);
        let bad_epp = !view.system && view.actual_epp.as_deref() != Some(view.expected_epp);
        let lever_differs = lever.is_some_and(|(no_turbo, epp)| {
            no_turbo.is_some_and(|v| v != view.expected_no_turbo)
                || (!view.system && epp.as_deref().is_some_and(|v| v != view.expected_epp))
        });
        if bad_no_turbo || bad_epp || lever_differs {
            return warn(
                "epp",
                format!(
                    "OS lever mismatch: expected no_turbo={} epp={}; lever file {}; machine {}",
                    view.expected_no_turbo, view.expected_epp, lever_text, machine_text
                ),
            );
        }
    }
    use sv_core::policy::EppApplied;
    let actual = |no_turbo: &Option<String>, epp: &Option<String>| {
        format!(
            "no_turbo={} epp={}",
            no_turbo.as_deref().unwrap_or("?"),
            epp.as_deref().unwrap_or("?")
        )
    };
    match &snap.epp_applied {
        None => warn(
            "epp",
            "no epp-applied record; sv-epp.timer has not run (EPP state unknown)",
        ),
        Some((EppApplied::Ok, no_turbo, epp)) => {
            ok("epp", format!("applied {}", actual(no_turbo, epp)))
        }
        // Round 27 S2: `system` hands EPP back to PPD, so a later PPD change is expected.
        // In `sv` mode a `delegated` record is stale (the mode moved on) and worth a warning.
        Some((EppApplied::Delegated, no_turbo, epp)) => {
            if snap.control.effective() == sv_core::ControlMode::System {
                ok(
                    "epp",
                    format!("delegated to PPD ({})", actual(no_turbo, epp)),
                )
            } else {
                warn(
                    "epp",
                    format!(
                        "applied says delegated but mode=sv; the lever may be stale ({})",
                        actual(no_turbo, epp)
                    ),
                )
            }
        }
        Some((EppApplied::Error, no_turbo, epp)) => warn(
            "epp",
            format!("the lever did not take: {}", actual(no_turbo, epp)),
        ),
    }
}

/// Human output never exceeds this many columns.
const LINE_WIDTH: usize = 80;
/// Where the detail column starts: level (5) + space + name (10) + space.
const DETAIL_COLUMN: usize = 17;

/// The human report.
///
/// `all == false` is the default view: healthy checks are the absence of news, so only
/// problems are printed. The summary line is always printed, so a healthy run is exactly
/// one line. `all == true` is the full table. Every line is wrapped to [`LINE_WIDTH`] with
/// the continuation indented to the detail column; the JSON path is separate and never
/// wraps or truncates.
#[must_use]
pub fn render(checks: &[Check], all: bool) -> String {
    let mut out = String::new();
    for check in checks {
        if !all && check.level == Level::Ok {
            continue;
        }
        let more = if check.notes.is_empty() {
            String::new()
        } else {
            format!(" (+{} more)", check.notes.len())
        };
        let text = format!("{}{more}", check.detail);
        let prefix = format!("{:<5} {:<10} ", check.level.word(), check.name);
        for (index, line) in crate::cli::wrap(&text, LINE_WIDTH - DETAIL_COLUMN)
            .iter()
            .enumerate()
        {
            if index == 0 {
                out.push_str(&prefix);
            } else {
                out.push_str(&" ".repeat(DETAIL_COLUMN));
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    let (ok, warn, fail) = counts(checks);
    out.push_str(&format!("{ok} ok · {warn} warn · {fail} fail\n"));
    out
}

/// The `--json` report: a flat object with the same facts, no truncation.
#[must_use]
pub fn render_json(checks: &[Check]) -> String {
    let (ok, warn, fail) = counts(checks);
    let items: Vec<serde_json::Value> = checks
        .iter()
        .map(|check| {
            let mut item = serde_json::json!({
                "check": check.name,
                "level": check.level.word(),
                "detail": check.detail,
            });
            // Keep the shape unchanged for the common one-line check; only a multi-line
            // finding grows a `notes` array.
            if !check.notes.is_empty() {
                item["notes"] = serde_json::json!(check.notes);
            }
            item
        })
        .collect();
    serde_json::json!({
        "ok": fail == 0,
        "checks": items,
        "summary": { "ok": ok, "warn": warn, "fail": fail },
    })
    .to_string()
}

fn counts(checks: &[Check]) -> (usize, usize, usize) {
    let ok = checks
        .iter()
        .filter(|check| check.level == Level::Ok)
        .count();
    let warn = checks
        .iter()
        .filter(|check| check.level == Level::Warn)
        .count();
    let fail = checks
        .iter()
        .filter(|check| check.level == Level::Fail)
        .count();
    (ok, warn, fail)
}

fn ok(name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        name,
        level: Level::Ok,
        detail: detail.into(),
        notes: Vec::new(),
    }
}

fn warn(name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        name,
        level: Level::Warn,
        detail: detail.into(),
        notes: Vec::new(),
    }
}

fn fail(name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        name,
        level: Level::Fail,
        detail: detail.into(),
        notes: Vec::new(),
    }
}

/// `active` state of one unit, or `unknown` when `systemctl` could not tell us.
fn active<'a>(snap: &'a Snapshot, unit: &str) -> &'a str {
    snap.units
        .get(unit)
        .map_or("unknown", |state| state.active.as_str())
}

fn is_active(snap: &Snapshot, unit: &str) -> bool {
    active(snap, unit) == "active"
}

/// TASKS r129 T222: the one classification shared with `sv status`. A `Some` reply means the
/// socket answered, even when it is not a status reply (the executor exists).
fn writer_state(snap: &Snapshot) -> WriterState {
    WriterState::classify(snap.status.is_some(), snap.acpi_writer_present)
}

fn check_executor(snap: &Snapshot) -> Check {
    let mut check = executor_check(snap);
    if let Some(hint) = snap.acpi_preflight.as_deref() {
        // r219 S1: the SAME commands the package preflight prints, so the operator can fix
        // the module/headers/MOK from one place. A hint is a readiness warning, not a
        // failure: the governor is still safely under firmware control without acpi_call.
        check.detail = format!("{} · {hint}", check.detail);
        if check.level == Level::Ok {
            check.level = Level::Warn;
        }
    }
    check
}

fn executor_check(snap: &Snapshot) -> Check {
    let Some(reply) = &snap.status else {
        // TASKS r129 T222: with no acpi_call there is no EC writer to miss -- fan and PL are
        // the firmware's, so this is the honest `warn`, not a failure.
        if writer_state(snap) == WriterState::Dark {
            return warn(
                "executor",
                format!(
                    "acpi_call not found: {} is missing (not installed or not loaded); fan \
                     and power are the firmware's; turbo follows the CPU temperature",
                    sv_client::acpi::call_path().display()
                ),
            );
        }
        return fail(
            "executor",
            format!(
                "no answer on {} (is sv-hw.service running?)",
                snap.socket_path.display()
            ),
        );
    };
    let Reply::Status {
        mode,
        authoritative,
        ..
    } = reply
    else {
        return warn(
            "executor",
            "the executor answered, but not with a status reply",
        );
    };
    let policy_is_sv = snap.control.effective() == sv_core::ControlMode::Sv;
    if policy_is_sv && (mode != "live" || !authoritative) {
        return warn(
            "executor",
            format!("executor mode={mode}, authoritative={authoritative} while policy mode=sv"),
        );
    }
    ok(
        "executor",
        format!("sv-hw answers, executor mode={mode}, authoritative={authoritative}"),
    )
}

fn check_writer(snap: &Snapshot) -> Check {
    if snap.legacy_writer {
        return fail(
            "writer",
            "a panafanpwr process is running: the EC would have two writers",
        );
    }
    // TASKS r66 T72: `--shadow` reads through the same write-then-read mailbox, so a shadow
    // beside a live executor is two accessors: each can pick up the other's answer. The
    // executor itself refuses this at startup (exit 3), so seeing it means an old binary or a
    // hand-started one -- either way it must be visible, not called "read-only".
    if snap.executor_processes > 0 && snap.executor_shadows > 0 {
        return fail(
            "writer",
            format!(
                "{} live + {} shadow sv-hw processes: /proc/acpi/call is write-then-read, so \
                 the two accessors read each other's answers. Stop one (the executor refuses \
                 this at startup; an old or hand-started binary is the likely cause)",
                snap.executor_processes, snap.executor_shadows
            ),
        );
    }
    // TASKS r129 T222: no mailbox and no executor is not a half-stopped stack -- nothing on
    // this machine writes the EC, which is the firmware's job now.
    if writer_state(snap) == WriterState::Dark {
        return ok("writer", "acpi_call not found: nothing writes the fan");
    }
    if snap.units.is_empty() {
        return warn("writer", "unit state unavailable (systemctl show failed)");
    }
    let sv = is_active(snap, "sv.service");
    let hw = is_active(snap, "sv-hw.service");
    match (sv, hw) {
        (true, true) => ok(
            "writer",
            "no legacy panafanpwr process; sv + sv-hw both active",
        ),
        (false, false) => ok("writer", "the stack is stopped for this boot; no EC writer"),
        _ => fail(
            "writer",
            format!(
                "half-stopped stack: sv={} sv-hw={}",
                active(snap, "sv.service"),
                active(snap, "sv-hw.service")
            ),
        ),
    }
}

fn check_units(snap: &Snapshot) -> Check {
    if snap.units.is_empty() {
        return warn("units", "unit state unavailable (systemctl show failed)");
    }
    let labels = [
        ("sv.service", "sv"),
        ("sv-hw.service", "sv-hw"),
        ("sv-sentinel.timer", "sentinel"),
        ("sv-epp.timer", "epp"),
        ("sv-epp.path", "epp-path"),
        ("sv-soak.timer", "soak"),
    ];
    // A unit whose file vanished cannot be started again: that is a failure, not a warning.
    // A merely DISABLED unit is not an error (a stopped stack is disabled on purpose).
    let missing: Vec<&str> = labels
        .iter()
        .filter(|(unit, _)| {
            snap.units
                .get(*unit)
                .is_some_and(|state| state.load == "not-found")
        })
        .map(|(_, label)| *label)
        .collect();
    if !missing.is_empty() {
        return fail("units", format!("unit file missing: {}", missing.join(" ")));
    }
    if !is_active(snap, "sv.service") && !is_active(snap, "sv-hw.service") {
        return ok("units", "stack stopped for this boot");
    }
    let states: Vec<String> = labels
        .iter()
        .map(|(unit, label)| format!("{label}={}", active(snap, unit)))
        .collect();
    let disabled: Vec<&str> = labels
        .iter()
        .filter(|(unit, _)| {
            snap.units
                .get(*unit)
                .is_some_and(|state| state.file == "disabled")
        })
        .map(|(_, label)| *label)
        .collect();
    let broken: Vec<&str> = labels
        .iter()
        .filter(|(unit, _)| !is_active(snap, unit))
        .map(|(_, label)| *label)
        .collect();
    let mut detail = states.join(" ");
    if !disabled.is_empty() {
        detail.push_str(&format!("; disabled: {}", disabled.join(" ")));
    }
    if broken.is_empty() {
        ok("units", detail)
    } else {
        warn(
            "units",
            format!("{} not active; {detail}", broken.join(" ")),
        )
    }
}

fn check_socket(snap: &Snapshot) -> Check {
    // TASKS r129 T222: the socket is part of the executor stack that cannot exist without a
    // mailbox; with no EC writer at all its absence is expected, not a second failure.
    if writer_state(snap) == WriterState::Dark {
        return ok("socket", "acpi_call not found: nothing writes the fan");
    }
    let Some(socket) = &snap.socket else {
        return fail(
            "socket",
            format!("no socket at {}", snap.socket_path.display()),
        );
    };
    if !socket.is_socket {
        return fail(
            "socket",
            format!("{} exists but is not a unix socket", socket.path.display()),
        );
    }
    let mut problems = Vec::new();
    if socket.mode != 0o660 {
        problems.push(format!("mode {:04o} (want 0660)", socket.mode));
    }
    if socket.uid != 0 {
        problems.push(format!("owner uid {} (want 0)", socket.uid));
    }
    match snap.sv_ctl_gid {
        Some(gid) if socket.gid == gid => {}
        Some(gid) => problems.push(format!("group gid {} (want sv-ctl={gid})", socket.gid)),
        None => problems.push("group sv-ctl is missing from /etc/group".to_owned()),
    }
    if problems.is_empty() {
        ok(
            "socket",
            format!("{} root:sv-ctl 0660", socket.path.display()),
        )
    } else {
        warn("socket", problems.join("; "))
    }
}

fn check_heartbeat(snap: &Snapshot) -> Check {
    let applicable =
        snap.control.effective() == sv_core::ControlMode::Sv && is_active(snap, "sv.service");
    if !applicable {
        return ok(
            "heartbeat",
            "not applicable (policy mode is not sv, or the governor is stopped)",
        );
    }
    let Some(path) = &snap.heartbeat_path else {
        return ok("heartbeat", "not configured (sv runs without --heartbeat)");
    };
    match snap.heartbeat_age {
        None => fail(
            "heartbeat",
            format!(
                "{} is missing or unreadable; the sentinel would restart the governor",
                path.display()
            ),
        ),
        Some(age) if age > HEARTBEAT_STALE_SECS => fail(
            "heartbeat",
            format!("{age} s old (the sentinel restarts after {HEARTBEAT_STALE_SECS} s)"),
        ),
        Some(age) if age > HEARTBEAT_WARN_SECS => warn(
            "heartbeat",
            format!("{age} s old (warn {HEARTBEAT_WARN_SECS} s, fail {HEARTBEAT_STALE_SECS} s)"),
        ),
        Some(age) => ok(
            "heartbeat",
            format!("{age} s old (warn {HEARTBEAT_WARN_SECS} s, fail {HEARTBEAT_STALE_SECS} s)"),
        ),
    }
}

/// r217 S1: the PL re-assert record (`/run/sv-sentinel/pl-heartbeat`, r214 S3). The journal
/// filter drops the routine `pl=... (heartbeat)` line, so this file is the low-frequency
/// proof. Applicable only when the engine would actually write it: sv mode, an active
/// governor, a live/authoritative status with a known non-vendor PL, and PL authority.
fn check_pl_heartbeat(snap: &Snapshot) -> Check {
    let status = match &snap.status {
        Some(Reply::Status {
            mode,
            authoritative,
            limits_known,
            pl_mode,
            ..
        }) => Some((
            mode.as_str(),
            *authoritative,
            *limits_known,
            pl_mode.as_deref(),
        )),
        _ => None,
    };
    let live = status.is_some_and(|(mode, authoritative, limits_known, pl_mode)| {
        mode == "live" && authoritative && limits_known && pl_mode != Some("vendor")
    });
    if !(snap.control.effective() == sv_core::ControlMode::Sv
        && is_active(snap, "sv.service")
        && snap.pl_authority
        && live)
    {
        let why = if !snap.pl_authority {
            "PL control is off (pl_per_tier=false and no pl_watts)".to_owned()
        } else if snap.control.effective() != sv_core::ControlMode::Sv {
            "policy mode is not sv".to_owned()
        } else if !is_active(snap, "sv.service") {
            "sv.service is not active".to_owned()
        } else {
            "the status is not a live/authoritative snapshot with a known, non-vendor PL".to_owned()
        };
        return ok("pl-heartbeat", format!("not applicable ({why})"));
    }
    let Some(boottime) = snap.pl_heartbeat_boottime else {
        return fail(
            "pl-heartbeat",
            format!(
                "{} is missing or unreadable; a landed PL re-assert writes it",
                snap.pl_heartbeat_path.display()
            ),
        );
    };
    let warn_at = 2 * snap.pl_reassert_s as i64;
    let fail_at = 4 * snap.pl_reassert_s as i64;
    if let Some(current) = &snap.current_boot_id
        && snap.pl_heartbeat_boot_id.as_deref() != Some(current.as_str())
    {
        return fail(
            "pl-heartbeat",
            format!(
                "record boot_id={:?} != current {current}; the record is from another boot",
                snap.pl_heartbeat_boot_id
            ),
        );
    }
    let Some(age) = snap.pl_heartbeat_age else {
        return warn(
            "pl-heartbeat",
            format!("record boottime={boottime} but the current BOOTTIME is unreadable"),
        );
    };
    if age < 0 {
        return fail(
            "pl-heartbeat",
            format!("record boottime={boottime} is {}s in the future", -age),
        );
    }
    if age > fail_at {
        return fail(
            "pl-heartbeat",
            format!(
                "{age}s old (> {fail_at}s = 4 x pl_reassert {}s) at boottime={boottime}",
                snap.pl_reassert_s
            ),
        );
    }
    if snap.current_boot_id.is_none() {
        return warn(
            "pl-heartbeat",
            format!(
                "{age}s old; current boot_id unreadable, age-only check (warn {warn_at}s, \
                 fail {fail_at}s)"
            ),
        );
    }
    if age > warn_at {
        return warn(
            "pl-heartbeat",
            format!(
                "{age}s old (> {warn_at}s = 2 x pl_reassert {}s; fail {fail_at}s)",
                snap.pl_reassert_s
            ),
        );
    }
    ok(
        "pl-heartbeat",
        format!("{age}s old (warn {warn_at}s, fail {fail_at}s)"),
    )
}

fn check_policy(snap: &Snapshot) -> Check {
    let intent = snap.tier.name();
    let effective = match &snap.status {
        Some(Reply::Status { effective_tier, .. }) => effective_tier.as_deref(),
        _ => None,
    };
    let mut problems = Vec::new();
    // Round 22: missing is the normal default; only an invalid file is a warning. The reason
    // carries the file name and the parse/I/O error.
    if snap.control.source == sv_core::PolicySource::Invalid
        && let Some(error) = &snap.control.error
    {
        problems.push(error.clone());
    }
    if snap.tier.source == sv_core::PolicySource::Invalid
        && let Some(error) = &snap.tier.error
    {
        problems.push(error.clone());
    }
    if snap.tier.source == sv_core::PolicySource::File {
        match (intent, effective) {
            // Round 33 S3: with `auto` the effective tier is chosen from the load, so a
            // difference is the feature, not a drift.
            (Some("auto"), _) => {}
            (Some(intent), Some(effective)) if intent != effective => problems.push(format!(
                "intent={intent} effective={effective} (battery: the OS lever is forced)"
            )),
            (Some(_), None) => {
                problems.push("effective tier unknown (the executor did not report it)".to_owned());
            }
            _ => {}
        }
    }
    if let Some(error) = &snap.ppd_error
        && !error.is_empty()
    {
        problems.push(format!("ppd: {error}"));
    }
    if !problems.is_empty() {
        return warn("policy", problems.join("; "));
    }
    ok(
        "policy",
        format!(
            "intent={} effective={}; ppd={} (busctl)",
            intent.unwrap_or("unknown"),
            effective.unwrap_or("unknown"),
            snap.ppd.as_deref().unwrap_or("unknown")
        ),
    )
}

/// Round 27 S12: the executor must be unprivileged (`Uid != 0`, `CapEff=0`) and must not be
/// crash-looping. `/proc` is read-only inspection, never a control path.
fn check_privileges(snap: &Snapshot) -> Check {
    let Some((uid, cap_eff)) = &snap.executor_privileges else {
        return warn(
            "privileges",
            "cannot read sv-hw /proc status (is it running?)",
        );
    };
    let mut problems = Vec::new();
    if *uid == 0 {
        problems.push("Uid 0".to_owned());
    }
    if cap_eff != "0000000000000000" {
        problems.push(format!("CapEff={cap_eff}"));
    }
    if !problems.is_empty() {
        return fail(
            "privileges",
            format!("executor is privileged: {}", problems.join(", ")),
        );
    }
    match snap.executor_restarts {
        Some(0) => ok("privileges", format!("Uid {uid}, CapEff=0, NRestarts=0")),
        Some(restarts) => warn(
            "privileges",
            format!("Uid {uid}, CapEff=0, but NRestarts={restarts}"),
        ),
        None => warn(
            "privileges",
            "cannot read NRestarts (systemctl show failed)",
        ),
    }
}

/// Round 27 S12 / round 28 S1/S5 / round 29 S2/S5: the deployed set matches what was built
/// or what `deploy.sh` recorded in the manifest, and the detail names the ACTUAL number of
/// live writers.
///
/// The truth rules: a comparison that did not happen is never reported as `ok`. With no
/// checkout and no readable manifest the check is a `warn`, so the default (problems-only)
/// view shows it instead of hiding an unverified deploy behind `11 ok`. A checkout and a
/// manifest that disagree are never silent either (round 29 S5).
fn check_deploy(snap: &Snapshot) -> Check {
    let mut problems = Vec::new();
    let mut unverified = Vec::new();
    let mut manifest_notes = Vec::new();
    // TASKS r114 T167: a deployed file is not a running process. A deleted/old exe is a
    // warning about the RUNTIME, separate from the on-disk comparison above.
    // TASKS r115 T182: an UNREADABLE /proc hash is only "unverified" -- in an unprivileged
    // `sv doctor` that is the normal case, not evidence of stale code.
    let mut running_notes = Vec::new();
    let mut running_unverified = Vec::new();
    let mut checked = 0usize;
    // TASKS r138 S7: WHICH reference the installed hash was compared with. A manifest proves
    // "unchanged since deploy.sh wrote it", not "equals the current build"; calling both
    // "deployed == built" is the over-claim this counter removes.
    let mut checked_built = 0usize;
    let mut checked_manifest = 0usize;
    for bin in &snap.binary_hashes {
        let Some(installed) = &bin.installed else {
            problems.push(format!("{} not installed", bin.name));
            continue;
        };
        // r223 S1: a package install is judged against its own manifest. The packaged build
        // and a dev `target/release` are different artifacts (debian/rules rewrites the
        // embedded paths), so comparing the checkout there is a false negative. A manifest
        // that no longer matches the installed file stays a FAILURE (r29 S5/S6).
        if snap.package_install
            && let Some(manifest) = &bin.manifest
        {
            if installed != manifest {
                problems.push(format!(
                    "{} deployed != manifest ({})",
                    bin.name,
                    snap.deploy_manifest.display()
                ));
            } else {
                checked += 1;
                checked_manifest += 1;
            }
            continue;
        }
        match (&bin.built, &bin.manifest) {
            // Round 29 S5: a checkout and a manifest that disagree mean one of them is
            // stale. The installed binary decides the severity: a real deployed!=built is a
            // failure, otherwise it is a warning ("re-run deploy.sh") -- never silent.
            (Some(built), Some(manifest)) if built != manifest => {
                if installed != built {
                    problems.push(format!("{} deployed != built", bin.name));
                } else {
                    manifest_notes.push(format!(
                        "{}: manifest records a different build (re-run deploy.sh)",
                        bin.name
                    ));
                }
            }
            // A checkout is the strongest reference (root/dev): it catches a manifest that
            // was written for a different build.
            (Some(built), _) => {
                if installed != built {
                    problems.push(format!("{} deployed != built", bin.name));
                } else {
                    checked += 1;
                    checked_built += 1;
                }
            }
            (None, Some(manifest)) => {
                if installed != manifest {
                    problems.push(format!("{} deployed != manifest", bin.name));
                } else {
                    checked += 1;
                    checked_manifest += 1;
                }
            }
            (None, None) => unverified.push(format!(
                "{}: hash not checked (no readable manifest or build)",
                bin.name
            )),
        }
    }
    for process in &snap.running {
        let installed = snap
            .binary_hashes
            .iter()
            .find(|bin| bin.name == process.name)
            .and_then(|bin| bin.installed.as_deref());
        match running_verdict(
            process.name,
            installed,
            process.hash.as_deref(),
            process.deleted,
        ) {
            RunningVerdict::Warn(reason) => {
                running_notes.push(format!("{reason} (pid {})", process.pid));
            }
            RunningVerdict::Unverified(reason) => {
                running_unverified.push(format!("{reason} (pid {})", process.pid));
            }
            RunningVerdict::Ok => {}
        }
    }
    if snap.executor_processes > 1 {
        problems.push(format!(
            "{} live sv-hw processes (single writer broken)",
            snap.executor_processes
        ));
    }
    // TASKS S6 (F2): the deployed shape is "the EC writer has no D-Bus/async runtime and does
    // not observe PPD". A leftover `--ppd` means an old unit or an old binary is running.
    let mut shape_notes = Vec::new();
    if snap.executor_ppd_flag {
        shape_notes.push(
            "a live sv-hw was started with --ppd (the executor must not observe PPD; re-run deploy.sh and restart sv-hw)"
                .to_owned(),
        );
    }
    if !problems.is_empty() {
        return fail("deploy", problems.join("; "));
    }
    if !unverified.is_empty() {
        return warn(
            "deploy",
            format!(
                "cannot verify the deployed set ({} of {} checked); {}",
                checked,
                snap.binary_hashes.len(),
                unverified.join("; ")
            ),
        );
    }
    if !manifest_notes.is_empty() || !shape_notes.is_empty() || !running_notes.is_empty() {
        manifest_notes.extend(shape_notes);
        manifest_notes.extend(running_notes);
        return warn("deploy", manifest_notes.join("; "));
    }
    // Round 29 S2: describe the ACTUAL number of live writers; "one executor process" was a
    // lie when the executor was stopped and only a shadow was running.
    let basis = if snap.package_install && checked > 0 && checked_manifest == checked {
        format!(
            "deployed == package manifest ({})",
            snap.deploy_manifest.display()
        )
    } else if checked_built == 0 {
        "deployed == manifest (build not compared)".to_owned()
    } else if checked_manifest == 0 {
        "deployed == built".to_owned()
    } else {
        "deployed == built (some binaries only match the manifest)".to_owned()
    };
    let mut detail = format!("{basis} ({checked} binaries); ");
    match snap.executor_processes {
        0 => detail.push_str("no live executor"),
        1 => detail.push_str("1 live executor process"),
        n => detail.push_str(&format!("{n} live executor processes")),
    }
    if snap.executor_shadows > 0 {
        detail.push_str(&format!(
            ", {} shadow accessor (no live executor)",
            snap.executor_shadows
        ));
    }
    // Only visible with `--all`/`--json`; the level stays `ok` (TASKS r115 T182).
    if !running_unverified.is_empty() {
        detail.push_str(&format!("; {}", running_unverified.join("; ")));
    }
    ok("deploy", detail)
}

fn check_versions(snap: &Snapshot) -> Check {
    let own = env!("CARGO_PKG_VERSION");
    let missing: Vec<&str> = snap.missing_binaries.clone();
    if !missing.is_empty() {
        return fail(
            "versions",
            format!("binary not found: {} (want {own})", missing.join(", ")),
        );
    }
    let mut problems = Vec::new();
    let mut parts = vec![format!("sv={own}")];
    for name in ["sv-hw", "sv-tray"] {
        match snap.versions.get(name) {
            Some(Some(version)) if version == own => {
                parts.push(format!("{name}={version}"));
            }
            Some(Some(version)) => {
                problems.push(format!("{name}={version} != {own}"));
                parts.push(format!("{name}={version}"));
            }
            _ => {
                problems.push(format!("{name}: version unavailable"));
                parts.push(format!("{name}=unknown"));
            }
        }
    }
    if problems.is_empty() {
        ok("versions", parts.join(" "))
    } else {
        warn("versions", problems.join("; "))
    }
}

fn check_config(snap: &Snapshot) -> Check {
    if let Some(error) = snap.config_errors.first() {
        let mut check = fail("config", format!("{}: {error}", snap.config_path.display()));
        check.notes = snap.config_errors.iter().skip(1).cloned().collect();
        return check;
    }
    if let Some(warning) = snap.config_warnings.first() {
        let mut check = warn(
            "config",
            format!("{}: {warning}", snap.config_path.display()),
        );
        check.notes = snap.config_warnings.iter().skip(1).cloned().collect();
        return check;
    }
    ok(
        "config",
        format!("{} parses, no warnings", snap.config_path.display()),
    )
}

/// `/proc/<sv-hw MainPID>/status`'s `(Uid, CapEff)` (round 27 S12).
fn probe_privileges() -> Option<(u32, String)> {
    let pid = Command::new("systemctl")
        .args(["show", "sv-hw.service", "-p", "MainPID", "--value"])
        .output()
        .ok()?;
    let pid = String::from_utf8_lossy(&pid.stdout)
        .trim()
        .parse::<u32>()
        .ok()?;
    if pid == 0 {
        return None;
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let (mut uid, mut cap) = (None, None);
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            uid = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        } else if let Some(rest) = line.strip_prefix("CapEff:") {
            cap = Some(rest.trim().to_owned());
        }
    }
    Some((uid?, cap?))
}

/// `NRestarts` of `sv-hw.service` (round 27 S12).
fn probe_restarts() -> Option<u32> {
    let out = Command::new("systemctl")
        .args(["show", "sv-hw.service", "-p", "NRestarts", "--value"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Live (`--live`) and shadow (`--shadow` / no flag) `sv-hw` processes.
///
/// Round 28 S5 / round 29 S3: only an EXPLICIT `--live` writes the EC. `sv-hw` defaults to
/// shadow when neither flag is given, so a bare `sv-hw` (or `--shadow`) is counted as shadow.
/// TASKS r66 T72: shadow is still an ACCESSOR -- `check_writer` fails the live+shadow pair --
/// so the count is "who may touch the mailbox", not "who writes". An unreadable/empty cmdline
/// falls back to "live": over-counting an accessor is a warning, under-counting one is the lie
/// that matters.
/// Whether a LIVE `sv-hw` process still carries `--ppd` (TASKS S6/F2).
fn live_executor_asks_for_ppd() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|entry| {
        if !std::fs::read_to_string(entry.path().join("comm")).is_ok_and(|c| c.trim() == "sv-hw") {
            return false;
        }
        let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        is_live_executor(&cmdline) && asks_for_ppd(&cmdline)
    })
}

/// Whether a `sv-hw` cmdline carries the retired `--ppd` flag.
fn asks_for_ppd(cmdline: &[u8]) -> bool {
    cmdline.split(|byte| *byte == 0).any(|arg| arg == b"--ppd")
}

fn count_executor_processes() -> (usize, usize) {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return (0, 0);
    };
    let (mut live, mut shadow) = (0, 0);
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        if !std::fs::read_to_string(entry.path().join("comm")).is_ok_and(|c| c.trim() == "sv-hw") {
            continue;
        }
        let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        if is_live_executor(&cmdline) {
            live += 1;
        } else {
            shadow += 1;
        }
    }
    (live, shadow)
}

/// Whether a `sv-hw` cmdline is the EC-writing (`--live`) instance (round 29 S3).
///
/// `sv-hw` defaults to shadow, so only an explicit `--live` counts. An empty cmdline is
/// treated as live (we cannot tell; over-counting is the safe direction).
fn is_live_executor(cmdline: &[u8]) -> bool {
    let args: Vec<&[u8]> = cmdline
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .collect();
    args.is_empty() || args.iter().any(|arg| *arg == b"--live")
}

/// Installed vs manifest vs `target/release` sha256 for the three binaries.
fn probe_hashes() -> Vec<BinaryHash> {
    let manifest = read_deploy_manifest();
    let build_dir = build_dir();
    let bindir = paths::bindir();
    ["sv", "sv-hw", "sv-tray"]
        .into_iter()
        .map(|name| {
            let installed = sha256(&bindir.join(name));
            let built = build_dir.as_ref().and_then(|dir| sha256(&dir.join(name)));
            BinaryHash {
                name,
                installed,
                manifest: manifest.get(name).cloned(),
                built,
            }
        })
        .collect()
}

/// sha256 of a file (or of `/proc/<pid>/exe`, which works even after unlink).
fn sha256(path: &Path) -> Option<String> {
    let out = Command::new("sha256sum").arg(path).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .map(str::to_owned)
}

/// The `MainPID` of a unit, or `None` when it is stopped/unreadable.
fn main_pid(unit: &str) -> Option<u32> {
    let out = Command::new("systemctl")
        .args(["show", unit, "-p", "MainPID", "--value"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let pid = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u32>()
        .ok()?;
    (pid > 0).then_some(pid)
}

/// One running process, from its `/proc/<pid>/exe`.
fn running_binary(name: &'static str, pid: u32) -> RunningBinary {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map_or_else(|_| String::new(), |path| path.display().to_string());
    let deleted = exe.ends_with(" (deleted)");
    let hash = sha256(Path::new(&format!("/proc/{pid}/exe")));
    RunningBinary {
        name,
        pid,
        exe,
        deleted,
        hash,
    }
}

/// The PIDs of `sv-tray` processes, the desktop user's first (TASKS r114 T167).
///
/// Scans `/proc/*/comm`, not `pgrep -f sv-tray`: a full command line would match the
/// diagnostic process itself. A missing tray is normal (it is optional), so `None`.
fn tray_pids() -> Vec<(u32, u32)> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        if comm.trim() != "sv-tray" {
            continue;
        }
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        found.push((pid, meta.uid()));
    }
    // Prefer the desktop user's process (uid 1000), then any.
    found.sort_by_key(|(_, uid)| u32::from(*uid != 1000));
    found
}

/// The running set the deploy check compares against the installed files.
fn probe_running() -> Vec<RunningBinary> {
    let mut running = Vec::new();
    for (name, unit) in [("sv", "sv.service"), ("sv-hw", "sv-hw.service")] {
        if let Some(pid) = main_pid(unit) {
            running.push(running_binary(name, pid));
        }
    }
    if let Some((pid, _)) = tray_pids().first() {
        running.push(running_binary("sv-tray", *pid));
    }
    running
}

/// The build checkout root's `target/release`, or `None`.
///
/// `SV_BUILD_DIR` wins; otherwise the checkout this binary was compiled in (not a literal
/// `/root/...`, so a moved checkout only needs a rebuild or the env var).
fn build_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(BUILD_DIR_ENV) {
        return Some(PathBuf::from(dir).join("target/release"));
    }
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    Some(checkout.join("target/release"))
}

/// Parse `deploy.sh`'s manifest: `<sha256>  <name>` lines, `#` comments and `key=value`
/// header lines ignored. A torn or corrupt line is skipped, never guessed.
fn read_deploy_manifest() -> BTreeMap<String, String> {
    let Ok(text) = std::fs::read_to_string(paths::deploy_manifest()) else {
        return BTreeMap::new();
    };
    let mut hashes = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.contains('=') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (Some(hash), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        if fields.next().is_some()
            || hash.len() != 64
            || !hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            continue;
        }
        hashes.insert(name.to_owned(), hash.to_ascii_lowercase());
    }
    hashes
}

fn probe_units() -> BTreeMap<String, UnitState> {
    let mut units = BTreeMap::new();
    let Ok(output) = Command::new("systemctl")
        .args([
            "show",
            "-p",
            "Id",
            "-p",
            "ActiveState",
            "-p",
            "UnitFileState",
            "-p",
            "LoadState",
            "--",
        ])
        .args(UNITS)
        .output()
    else {
        return units;
    };
    if !output.status.success() {
        return units;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut current: Option<(String, UnitState)> = None;
    for line in text.lines() {
        if let Some(id) = line.strip_prefix("Id=") {
            if let Some((name, state)) = current.take() {
                units.insert(name, state);
            }
            current = Some((id.to_owned(), UnitState::default()));
            continue;
        }
        let (Some((_, state)), Some((key, value))) = (current.as_mut(), line.split_once('='))
        else {
            continue;
        };
        match key {
            "ActiveState" => state.active = value.to_owned(),
            "UnitFileState" => state.file = value.to_owned(),
            "LoadState" => state.load = value.to_owned(),
            _ => {}
        }
    }
    if let Some((name, state)) = current.take() {
        units.insert(name, state);
    }
    units
}

fn probe_socket(path: &Path) -> Option<SocketInfo> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some(SocketInfo {
        path: path.to_path_buf(),
        is_socket: metadata.file_type().is_socket(),
        uid: metadata.uid(),
        gid: metadata.gid(),
        mode: metadata.mode() & 0o777,
    })
}

fn probe_heartbeat(path: &Path) -> Option<u64> {
    let beat: u64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    let now = boot_seconds()?;
    Some(now.saturating_sub(beat))
}

/// r219 S1: run the installed read-only acpi_call preflight and return its output as one
/// line. It prints nothing on a healthy machine, so `sv doctor` stays silent; it never
/// installs, builds or loads anything, and a missing script is simply `None`.
fn probe_acpi_preflight() -> Option<String> {
    let script = sv_client::paths::libexecdir().join("sv-acpi-preflight.sh");
    if !script.is_file() {
        return None;
    }
    let output = Command::new(&script).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    (!joined.is_empty()).then_some(joined)
}

fn boot_seconds() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds: f64 = raw.split_whitespace().next()?.parse().ok()?;
    Some(seconds as u64)
}

/// r217 S1: parse `boottime=`/`boot_id=` from `/run/sv-sentinel/pl-heartbeat`.
///
/// Returns `(boottime, boot_id, age)`. A missing or unparseable file yields `(None, _, _)`;
/// the check treats that as a failure. `age` is signed so a record from the future is visible.
fn probe_pl_heartbeat(path: &Path, now: Option<u64>) -> (Option<u64>, Option<String>, Option<i64>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (None, None, None);
    };
    let mut boottime = None;
    let mut boot_id = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("boottime=") {
            boottime = value.trim().parse::<u64>().ok();
        } else if let Some(value) = line.strip_prefix("boot_id=") {
            let value = value.trim();
            if !value.is_empty() {
                boot_id = Some(value.to_owned());
            }
        }
    }
    let age = now
        .zip(boottime)
        .map(|(now, boot)| now as i64 - boot as i64);
    (boottime, boot_id, age)
}

/// Where one `--version` probe landed. Missing (nothing to execute) is a failure; a binary
/// that ran but did not answer recognisably is only a warning.
enum VersionProbe {
    Found(String),
    Unreadable,
    Missing,
}

fn probe_versions(missing: &mut Vec<&'static str>) -> BTreeMap<&'static str, Option<String>> {
    let mut versions = BTreeMap::new();
    versions.insert("sv", Some(env!("CARGO_PKG_VERSION").to_owned()));
    // Resolve next to the running binary first: an absolute path does not depend on the
    // caller's PATH, and a `sv` copied out of /usr/local/bin must not silently pick up a
    // different `sv-hw` from somewhere else.
    let dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    for name in ["sv-hw", "sv-tray"] {
        let sibling = dir.as_deref().and_then(|dir| sibling(dir, name));
        match probe_version(sibling.as_deref(), name) {
            VersionProbe::Found(version) => {
                versions.insert(name, Some(version));
            }
            VersionProbe::Unreadable => {
                versions.insert(name, None);
            }
            VersionProbe::Missing => {
                missing.push(name);
                versions.insert(name, None);
            }
        }
    }
    versions
}

/// A binary with this name in `dir`, when it exists and is a regular file.
fn sibling(dir: &Path, name: &str) -> Option<PathBuf> {
    let candidate = dir.join(name);
    candidate.is_file().then_some(candidate)
}

fn probe_version(sibling: Option<&Path>, name: &str) -> VersionProbe {
    let output = match sibling {
        Some(path) => Command::new(path).arg("--version").output(),
        None => Command::new(name).arg("--version").output(),
    };
    match output {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let version = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .map(str::to_owned);
            version.map_or(VersionProbe::Unreadable, VersionProbe::Found)
        }
        Ok(_) => VersionProbe::Unreadable,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => VersionProbe::Missing,
        Err(_) => VersionProbe::Unreadable,
    }
}

fn group_gid(name: &str) -> Option<u32> {
    let raw = std::fs::read_to_string("/etc/group").ok()?;
    for line in raw.lines() {
        let mut fields = line.split(':');
        if fields.next() != Some(name) {
            continue;
        }
        let _password = fields.next();
        return fields.next()?.parse().ok();
    }
    None
}

/// Is this argv the retired Python writer?
///
/// Only the executable identity counts: `panafanpwrd` itself, or a `python*` interpreter
/// whose arguments name the `panafanpwrd` script. A command line that merely *mentions* the
/// word (grep, tail, an editor) is not a writer, and treating it as one made doctor lie.
///
/// The script is looked for anywhere after `argv[0]` rather than only at `argv[1]`: a
/// `python3 -c ...` or `bash -c` wrapper pushes the real name further along.
fn is_legacy_writer(argv: &[&[u8]]) -> bool {
    let Some(argv0) = argv.first() else {
        return false;
    };
    let exe = basename(argv0);
    if exe == b"panafanpwrd" {
        return true;
    }
    if !exe.starts_with(b"python") {
        return false;
    }
    argv.iter()
        .skip(1)
        .any(|argument| basename(argument) == b"panafanpwrd")
}

/// The last path component of an argv entry (`/usr/bin/x` -> `x`).
fn basename(argument: &[u8]) -> &[u8] {
    argument
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or(argument)
}

fn legacy_writer_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str() else {
            continue;
        };
        if !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let argv: Vec<&[u8]> = cmdline
            .split(|byte| *byte == 0)
            .filter(|argument| !argument.is_empty())
            .collect();
        if is_legacy_writer(&argv) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(mode: &str, authoritative: bool, effective: Option<&str>) -> Reply {
        let raw = serde_json::json!({
            "reply": "status",
            "mode": mode,
            "authoritative": authoritative,
            "ppd": "balanced",
            "ppd_error": null,
            "fan": "auto:quiet",
            "profile_config": {},
            "limits": null,
            "limits_known": true,
            "power_mode": null,
            "power_watts": 3.5,
            "effective_tier": effective,
        })
        .to_string();
        serde_json::from_str(&raw).expect("a status reply")
    }

    /// r217 S1: a live/authoritative status with the PL regime the heartbeat check needs.
    fn status_with_pl(limits_known: bool, pl_mode: Option<&str>) -> Reply {
        let raw = serde_json::json!({
            "reply": "status",
            "mode": "live",
            "authoritative": true,
            "ppd": "balanced",
            "ppd_error": null,
            "fan": "auto:quiet",
            "profile_config": {},
            "limits": null,
            "limits_known": limits_known,
            "pl_mode": pl_mode,
            "power_mode": null,
            "power_watts": null,
            "effective_tier": "power-saver",
        })
        .to_string();
        serde_json::from_str(&raw).expect("a status reply")
    }

    /// TASKS r176 S3: the deploy check follows SV_DEPLOY_MANIFEST, and the hash check follows
    /// SV_BINDIR, while the defaults still describe this machine.
    #[test]
    fn deploy_paths_follow_the_packaging_overrides() {
        let _env = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!("sv-doctor-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let manifest = dir.join("manifest.sha256");
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        std::fs::write(&manifest, format!("{hash}  sv\n")).expect("manifest");

        let saved_manifest = std::env::var_os("SV_DEPLOY_MANIFEST");
        let saved_bindir = std::env::var_os("SV_BINDIR");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe {
            std::env::set_var("SV_DEPLOY_MANIFEST", &manifest);
            std::env::set_var("SV_BINDIR", &dir);
        }
        assert_eq!(paths::deploy_manifest(), manifest);
        assert_eq!(paths::bindir(), dir);
        assert_eq!(
            read_deploy_manifest().get("sv").map(String::as_str),
            Some(hash)
        );

        // SAFETY: same lock and mitigation as above.
        unsafe {
            match saved_manifest {
                Some(value) => std::env::set_var("SV_DEPLOY_MANIFEST", value),
                None => std::env::remove_var("SV_DEPLOY_MANIFEST"),
            }
            match saved_bindir {
                Some(value) => std::env::set_var("SV_BINDIR", value),
                None => std::env::remove_var("SV_BINDIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hash(
        name: &'static str,
        installed: &str,
        manifest: Option<&str>,
        built: Option<&str>,
    ) -> BinaryHash {
        BinaryHash {
            name,
            installed: Some(installed.to_owned()),
            manifest: manifest.map(str::to_owned),
            built: built.map(str::to_owned),
        }
    }

    fn healthy() -> Snapshot {
        let mut units = BTreeMap::new();
        for unit in UNITS {
            units.insert(
                unit.to_owned(),
                UnitState {
                    active: "active".to_owned(),
                    file: "enabled".to_owned(),
                    load: "loaded".to_owned(),
                },
            );
        }
        Snapshot {
            status: Some(status("live", true, Some("power-saver"))),
            units,
            socket: Some(SocketInfo {
                path: PathBuf::from("/run/sv/control.sock"),
                is_socket: true,
                uid: 0,
                gid: 1001,
                mode: 0o660,
            }),
            socket_path: PathBuf::from("/run/sv/control.sock"),
            heartbeat_age: Some(2),
            heartbeat_path: Some(PathBuf::from("/run/sv-sentinel/heartbeat")),
            control: classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: classify_tier(sv_core::PolicyRead::Value("power-saver".to_owned())),
            ppd: Some("balanced".to_owned()),
            ppd_error: None,
            versions: [
                ("sv", Some(env!("CARGO_PKG_VERSION").to_owned())),
                ("sv-hw", Some(env!("CARGO_PKG_VERSION").to_owned())),
                ("sv-tray", Some(env!("CARGO_PKG_VERSION").to_owned())),
            ]
            .into_iter()
            .collect(),
            missing_binaries: Vec::new(),
            config_warnings: Vec::new(),
            config_errors: Vec::new(),
            config_path: PathBuf::from("/etc/sv.conf"),
            sv_ctl_gid: Some(1001),
            legacy_writer: false,
            executor_privileges: Some((969, "0000000000000000".to_owned())),
            executor_restarts: Some(0),
            executor_processes: 1,
            executor_shadows: 0,
            executor_ppd_flag: false,
            binary_hashes: vec![
                hash("sv", "a", Some("a"), Some("a")),
                hash("sv-hw", "b", Some("b"), Some("b")),
                hash("sv-tray", "c", Some("c"), Some("c")),
            ],
            // The running processes match the installed hashes in the healthy fixture.
            running: vec![
                RunningBinary {
                    name: "sv",
                    pid: 100,
                    exe: "/usr/local/bin/sv".to_owned(),
                    deleted: false,
                    hash: Some("a".to_owned()),
                },
                RunningBinary {
                    name: "sv-hw",
                    pid: 101,
                    exe: "/usr/local/bin/sv-hw".to_owned(),
                    deleted: false,
                    hash: Some("b".to_owned()),
                },
                RunningBinary {
                    name: "sv-tray",
                    pid: 200,
                    exe: "/usr/local/bin/sv-tray".to_owned(),
                    deleted: false,
                    hash: Some("c".to_owned()),
                },
            ],
            epp_applied: Some((
                sv_core::policy::EppApplied::Ok,
                Some("1".to_owned()),
                Some("power-saver".to_owned()),
            )),
            turbo_guard: sv_core::TurboGuard::Allow,
            turbo_guard_reason: "ok".to_owned(),
            turbo_guard_age: Some(1),
            lever: None,
            acpi_writer_present: true,
            platform: sv_core::platform::PlatformRead::assumed(),
            pl_heartbeat_path: PathBuf::from("/run/sv-sentinel/pl-heartbeat"),
            pl_heartbeat_boottime: Some(120),
            pl_heartbeat_boot_id: Some("boot-a".to_owned()),
            pl_heartbeat_age: Some(2),
            current_boot_id: Some("boot-a".to_owned()),
            pl_reassert_s: 60,
            pl_authority: true,
            acpi_preflight: None,
            package_install: false,
            deploy_manifest: PathBuf::from("/usr/local/lib/sv/manifest.sha256"),
        }
    }

    /// TASKS r148 S1: forced is decided FIRST. A forced start drives (may_drive()), so the
    /// line must not claim "every writer refuses / nothing is written"; an unforced mismatch
    /// still must.
    #[test]
    fn the_platform_line_is_honest_about_forced_and_unsupported() {
        use sv_core::platform::{PlatformRead, PlatformSource};
        let mut snap = healthy();

        snap.platform = PlatformRead::assumed();
        assert_eq!(level(&snap, "platform"), Level::Ok);

        snap.platform = PlatformRead::new("CFSV1-2", true, PlatformSource::Record);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "platform")
            .expect("platform");
        assert_eq!(check.level, Level::Warn, "{}", check.detail);
        assert!(check.detail.contains("forced start"), "{}", check.detail);

        snap.platform = PlatformRead::new("XPS-13-9310", false, PlatformSource::Record);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "platform")
            .expect("platform");
        assert_eq!(check.level, Level::Fail);
        assert!(
            check.detail.contains("nothing is written"),
            "{}",
            check.detail
        );

        // The r148 defect: this used to be a FAIL saying "nothing is written".
        snap.platform = PlatformRead::new("XPS-13-9310", true, PlatformSource::Record);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "platform")
            .expect("platform");
        assert_eq!(check.level, Level::Warn, "{}", check.detail);
        assert!(
            !check.detail.contains("nothing is written"),
            "{}",
            check.detail
        );
        assert!(
            !check.detail.contains("every writer refuses"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("not a supported model"),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("CF-SV1"), "{}", check.detail);
        assert!(check.detail.contains("forced start"), "{}", check.detail);

        snap.platform = PlatformRead::unknown();
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "platform")
            .expect("platform");
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("fail-closed"), "{}", check.detail);
    }

    fn level(snap: &Snapshot, name: &str) -> Level {
        diagnose(snap)
            .into_iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("{name} is missing"))
            .level
    }

    #[test]
    fn a_healthy_machine_is_all_ok() {
        let checks = diagnose(&healthy());
        assert_eq!(checks.len(), 16);
        assert!(checks.iter().all(|check| check.level == Level::Ok));
        assert_eq!(counts(&checks), (16, 0, 0));
        assert!(render(&checks, true).ends_with("16 ok · 0 warn · 0 fail\n"));
    }

    #[test]
    fn an_unreachable_executor_fails_only_that_check() {
        let mut snap = healthy();
        snap.status = None;
        let checks = diagnose(&snap);
        assert_eq!(checks.len(), 16);
        assert_eq!(level(&snap, "executor"), Level::Fail);
        // The rest still runs: that is the point of doctor.
        assert_eq!(level(&snap, "socket"), Level::Ok);
        assert_eq!(level(&snap, "config"), Level::Ok);
    }

    /// TASKS r129 T222: no mailbox at all is a WORKING machine, not a broken one. The
    /// executor line says why, the writer/socket lines are covered by the missing writer,
    /// and nothing fails (0 fail, exit 0) while the unit warnings stay factual.
    /// r219 S1: the preflight's commands must be visible in the executor detail, and a
    /// readiness hint turns an otherwise-ok executor into a warning (never a failure).
    #[test]
    fn the_executor_detail_carries_the_acpi_preflight_commands() {
        let mut snap = healthy();
        snap.acpi_preflight = Some(
            "sv: /proc/acpi/call is missing · dkms: acpi_call is not registered ·              -> sudo apt install acpi-call-dkms dkms"
                .to_owned(),
        );
        let executor = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "executor")
            .expect("executor");
        assert_eq!(executor.level, Level::Warn);
        assert!(
            executor
                .detail
                .contains("sudo apt install acpi-call-dkms dkms"),
            "{}",
            executor.detail
        );
        assert!(
            executor.detail.contains("sv-hw answers"),
            "{}",
            executor.detail
        );
        // Still 15 items, 0 fail: the hint is guidance, not a broken stack.
        let checks = diagnose(&snap);
        assert_eq!(checks.len(), 16);
        assert_eq!(counts(&checks).2, 0);
    }

    #[test]
    fn a_dark_machine_has_no_failures() {
        let mut snap = healthy();
        snap.status = None;
        snap.acpi_writer_present = false;
        snap.units.get_mut("sv-hw.service").expect("sv-hw").active = "inactive".to_owned();
        let checks = diagnose(&snap);
        assert_eq!(checks.len(), 16);
        assert_eq!(level(&snap, "executor"), Level::Warn);
        assert_eq!(level(&snap, "writer"), Level::Ok);
        assert_eq!(level(&snap, "socket"), Level::Ok);
        assert_eq!(counts(&checks).2, 0, "dark is not a failure: {checks:?}");
        assert_eq!(level(&snap, "units"), Level::Warn);
        let executor = checks
            .iter()
            .find(|check| check.name == "executor")
            .expect("executor");
        assert!(
            executor.detail.contains("acpi_call not found")
                && executor.detail.contains("fan and power"),
            "{}",
            executor.detail
        );
    }

    /// The same silence WITH the mailbox present stays `Broken`: the executor should be
    /// there, so the existing failures are untouched.
    #[test]
    fn a_broken_machine_keeps_the_existing_failures() {
        let mut snap = healthy();
        snap.status = None;
        snap.socket = None;
        snap.units.get_mut("sv-hw.service").expect("sv-hw").active = "inactive".to_owned();
        let checks = diagnose(&snap);
        let fails: Vec<&str> = checks
            .iter()
            .filter(|check| check.level == Level::Fail)
            .map(|check| check.name)
            .collect();
        assert_eq!(fails, ["executor", "writer", "socket"], "{checks:?}");
        let executor = checks
            .iter()
            .find(|check| check.name == "executor")
            .expect("executor");
        assert!(
            executor.detail.contains("no answer on"),
            "{}",
            executor.detail
        );
    }

    #[test]
    fn a_shadow_executor_under_policy_sv_is_a_warning() {
        let mut snap = healthy();
        snap.status = Some(status("shadow", false, Some("power-saver")));
        assert_eq!(level(&snap, "executor"), Level::Warn);
    }

    #[test]
    fn a_half_stopped_stack_fails_the_writer_check() {
        let mut snap = healthy();
        snap.units.get_mut("sv-hw.service").expect("sv-hw").active = "inactive".to_owned();
        assert_eq!(level(&snap, "writer"), Level::Fail);
        assert_eq!(level(&snap, "units"), Level::Warn);
    }

    #[test]
    fn a_legacy_writer_is_a_failure() {
        let mut snap = healthy();
        snap.legacy_writer = true;
        assert_eq!(level(&snap, "writer"), Level::Fail);
    }

    #[test]
    fn a_world_writable_socket_is_a_warning() {
        let mut snap = healthy();
        snap.socket.as_mut().expect("socket").mode = 0o666;
        assert_eq!(level(&snap, "socket"), Level::Warn);

        snap.socket.as_mut().expect("socket").mode = 0o660;
        snap.socket.as_mut().expect("socket").gid = 0;
        assert_eq!(level(&snap, "socket"), Level::Warn);
    }

    #[test]
    fn a_missing_socket_is_a_failure() {
        let mut snap = healthy();
        snap.socket = None;
        assert_eq!(level(&snap, "socket"), Level::Fail);
    }

    #[test]
    fn heartbeat_ages_map_to_warn_and_fail() {
        let mut snap = healthy();
        snap.heartbeat_age = Some(40);
        assert_eq!(level(&snap, "heartbeat"), Level::Warn);
        snap.heartbeat_age = Some(200);
        assert_eq!(level(&snap, "heartbeat"), Level::Fail);
    }

    /// r217 S1: the PL heartbeat record is judged by boot identity and age (2x/4x pl_reassert).
    #[test]
    fn the_pl_heartbeat_line_covers_fresh_missing_boot_future_and_old() {
        let snap = healthy();
        assert_eq!(level(&snap, "pl-heartbeat"), Level::Ok);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "pl-heartbeat")
            .expect("pl-heartbeat");
        assert!(check.detail.contains("2s old"), "{}", check.detail);

        // Missing/unreadable record -> fail.
        let mut snap = healthy();
        snap.pl_heartbeat_boottime = None;
        snap.pl_heartbeat_boot_id = None;
        snap.pl_heartbeat_age = None;
        assert_eq!(level(&snap, "pl-heartbeat"), Level::Fail);

        // A record from another boot -> fail.
        let mut snap = healthy();
        snap.pl_heartbeat_boot_id = Some("boot-b".to_owned());
        assert_eq!(level(&snap, "pl-heartbeat"), Level::Fail);

        // A record from the future -> fail.
        let mut snap = healthy();
        snap.pl_heartbeat_age = Some(-5);
        assert_eq!(level(&snap, "pl-heartbeat"), Level::Fail);

        // > 2x pl_reassert -> warn; > 4x -> fail.
        let mut snap = healthy();
        snap.pl_heartbeat_age = Some(121);
        assert_eq!(level(&snap, "pl-heartbeat"), Level::Warn);
        let mut snap = healthy();
        snap.pl_heartbeat_age = Some(241);
        assert_eq!(level(&snap, "pl-heartbeat"), Level::Fail);

        // The current boot id is unreadable: degrade to warn with an age-only check.
        let mut snap = healthy();
        snap.current_boot_id = None;
        assert_eq!(level(&snap, "pl-heartbeat"), Level::Warn);
    }

    /// r217 S1: no PL authority / an unknown or vendor PL regime means the engine would NOT
    /// write the file, so the check must say "not applicable" instead of failing.
    #[test]
    fn the_pl_heartbeat_line_is_not_applicable_without_a_live_pl_regime() {
        for snap in {
            let mut no_authority = healthy();
            no_authority.pl_authority = false;
            let mut unknown_limits = healthy();
            unknown_limits.status = Some(status_with_pl(false, None));
            let mut vendor = healthy();
            vendor.status = Some(status_with_pl(true, Some("vendor")));
            [no_authority, unknown_limits, vendor]
        } {
            let check = diagnose(&snap)
                .into_iter()
                .find(|check| check.name == "pl-heartbeat")
                .expect("pl-heartbeat");
            assert_eq!(check.level, Level::Ok, "{}", check.detail);
            assert!(check.detail.contains("not applicable"), "{}", check.detail);
        }
    }

    #[test]
    fn a_stopped_stack_does_not_judge_the_heartbeat() {
        let mut snap = healthy();
        for unit in ["sv.service", "sv-hw.service"] {
            snap.units.get_mut(unit).expect("unit").active = "inactive".to_owned();
        }
        snap.heartbeat_age = None;
        assert_eq!(level(&snap, "heartbeat"), Level::Ok);
        assert_eq!(level(&snap, "units"), Level::Ok);
        assert_eq!(level(&snap, "writer"), Level::Ok);
    }

    #[test]
    fn missing_policy_files_are_the_normal_default_not_a_warning() {
        let mut snap = healthy();
        snap.control = ControlRead::default();
        snap.tier = TierRead::default();
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "policy")
            .expect("policy");
        assert_eq!(check.level, Level::Ok);
        assert!(check.detail.contains("intent=auto"), "{}", check.detail);
    }

    #[test]
    fn invalid_policy_files_are_warnings_naming_the_file_and_reason() {
        let mut snap = healthy();
        snap.control = classify_control(sv_core::PolicyRead::Value("s v".to_owned()));
        snap.tier = classify_tier(sv_core::PolicyRead::Value("turbo".to_owned()));
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "policy")
            .expect("policy");
        assert_eq!(check.level, Level::Warn);
        assert!(
            check.detail.contains("mode file invalid"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("intent file invalid"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn a_battery_tier_override_is_a_warning_not_a_failure() {
        let mut snap = healthy();
        snap.tier = classify_tier(sv_core::PolicyRead::Value("performance".to_owned()));
        snap.status = Some(status("live", true, Some("power-saver")));
        assert_eq!(level(&snap, "policy"), Level::Warn);
        assert!(
            diagnose(&snap)
                .iter()
                .find(|check| check.name == "policy")
                .expect("policy")
                .detail
                .contains("battery")
        );
    }

    #[test]
    fn version_drift_warns_and_a_missing_binary_fails() {
        let mut snap = healthy();
        snap.versions.insert("sv-hw", Some("2.0.1".to_owned()));
        assert_eq!(level(&snap, "versions"), Level::Warn);

        let mut snap = healthy();
        snap.missing_binaries = vec!["sv-tray"];
        assert_eq!(level(&snap, "versions"), Level::Fail);
    }

    #[test]
    fn a_config_error_fails_and_a_warning_warns() {
        let mut snap = healthy();
        snap.config_errors = vec!["gap_reset must be >= interval".to_owned()];
        assert_eq!(level(&snap, "config"), Level::Fail);

        let mut snap = healthy();
        snap.config_warnings = vec!["unknown key `high`".to_owned()];
        assert_eq!(level(&snap, "config"), Level::Warn);
    }

    #[test]
    fn the_json_report_is_a_flat_contract() {
        let checks = diagnose(&healthy());
        let value: serde_json::Value =
            serde_json::from_str(&render_json(&checks)).expect("valid json");
        assert_eq!(value["ok"], serde_json::json!(true));
        assert_eq!(value["summary"]["fail"], serde_json::json!(0));
        assert_eq!(value["checks"].as_array().expect("array").len(), 16);
        assert_eq!(value["checks"][0]["check"], serde_json::json!("executor"));
    }

    #[test]
    fn a_failure_makes_the_json_not_ok() {
        let mut snap = healthy();
        snap.socket = None;
        let value: serde_json::Value =
            serde_json::from_str(&render_json(&diagnose(&snap))).expect("valid json");
        assert_eq!(value["ok"], serde_json::json!(false));
        assert_eq!(value["summary"]["fail"], serde_json::json!(1));
    }

    fn argv<'a>(parts: &'a [&'a str]) -> Vec<&'a [u8]> {
        parts.iter().map(|part| part.as_bytes()).collect()
    }

    /// A command line that merely mentions the retired name is not the retired writer.
    #[test]
    fn only_the_executable_identity_makes_a_legacy_writer() {
        assert!(!is_legacy_writer(&argv(&[
            "grep",
            "panafanpwr",
            "/var/log/x"
        ])));
        assert!(!is_legacy_writer(&argv(&["sv"])));
        assert!(!is_legacy_writer(&argv(&[
            "python3",
            "tool.py",
            "panafanpwr"
        ])));
        assert!(is_legacy_writer(&argv(&["/usr/bin/panafanpwrd"])));
        assert!(is_legacy_writer(&argv(&[
            "python3",
            "/usr/local/bin/panafanpwrd"
        ])));
        // A `-c` / `bash -c` wrapper pushes the script name past argv[1].
        assert!(is_legacy_writer(&argv(&[
            "python3",
            "-c",
            "sleep 5",
            "panafanpwrd",
            "/dev/null"
        ])));
    }

    #[test]
    fn a_sibling_binary_is_found_next_to_the_running_one() {
        let dir = std::env::temp_dir().join(format!("sv-doctor-sibling-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("sv-hw"), b"#!/bin/sh\n").expect("probe file");
        assert_eq!(sibling(&dir, "sv-hw"), Some(dir.join("sv-hw")));
        assert_eq!(sibling(&dir, "sv-tray"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The human line says `(+N more)`; `--json` carries every note.
    #[test]
    fn a_multi_note_finding_is_truncated_on_screen_but_not_in_json() {
        let mut snap = healthy();
        snap.config_warnings = vec![
            "one is retired".to_owned(),
            "two is retired".to_owned(),
            "three is retired".to_owned(),
        ];
        let checks = diagnose(&snap);
        let config = checks
            .iter()
            .find(|check| check.name == "config")
            .expect("config");
        assert_eq!(config.detail, "/etc/sv.conf: one is retired");
        assert_eq!(config.notes.len(), 2);

        let human = render(&checks, true);
        assert_eq!(
            human
                .lines()
                .filter(|line| line.starts_with("warn  config") && line.contains("(+2 more)"))
                .count(),
            1
        );
        assert!(!human.contains("three is retired"));

        let value: serde_json::Value =
            serde_json::from_str(&render_json(&checks)).expect("valid json");
        let config = value["checks"]
            .as_array()
            .expect("array")
            .iter()
            .find(|item| item["check"] == serde_json::json!("config"))
            .expect("config in json");
        assert_eq!(config["notes"].as_array().expect("notes").len(), 2);
        assert!(
            config["notes"]
                .as_array()
                .expect("notes")
                .iter()
                .any(|note| note == "three is retired")
        );

        // A one-line check keeps the old shape: no `notes` key at all.
        assert!(value["checks"][0].get("notes").is_none());
    }

    /// A vanished unit file is a failure; `disabled` is a legitimate state, not an error.
    #[test]
    fn a_missing_unit_file_fails_but_a_disabled_unit_does_not() {
        let mut snap = healthy();
        snap.units.get_mut("sv-epp.timer").expect("epp").load = "not-found".to_owned();
        assert_eq!(level(&snap, "units"), Level::Fail);
        assert!(
            diagnose(&snap)
                .iter()
                .find(|check| check.name == "units")
                .expect("units")
                .detail
                .contains("unit file missing: epp")
        );

        let mut snap = healthy();
        snap.units.get_mut("sv-soak.timer").expect("soak").file = "disabled".to_owned();
        assert_eq!(level(&snap, "units"), Level::Ok);
        assert!(
            diagnose(&snap)
                .iter()
                .find(|check| check.name == "units")
                .expect("units")
                .detail
                .contains("disabled: soak")
        );
    }

    /// TASKS r109 T153: deny is the guard working (ok); only missing/stale is a warning.
    #[test]
    fn the_turbo_guard_warns_only_when_the_record_is_missing_or_stale() {
        let mut snap = healthy();
        snap.control = classify_control(sv_core::PolicyRead::Value("system".to_owned()));
        snap.turbo_guard = sv_core::TurboGuard::Missing;
        assert_eq!(level(&snap, "turbo guard"), Level::Warn);
        snap.turbo_guard = sv_core::TurboGuard::Deny("battery".to_owned());
        assert_eq!(level(&snap, "turbo guard"), Level::Ok);
        snap.control = classify_control(sv_core::PolicyRead::Value("sv".to_owned()));
        snap.turbo_guard = sv_core::TurboGuard::Deny("skin 44C >= 43C".to_owned());
        assert_eq!(level(&snap, "turbo guard"), Level::Ok);
        snap.turbo_guard = sv_core::TurboGuard::Stale("stale".to_owned());
        assert_eq!(level(&snap, "turbo guard"), Level::Warn);
        snap.turbo_guard = sv_core::TurboGuard::Allow;
        assert_eq!(level(&snap, "turbo guard"), Level::Ok);
    }

    /// TASKS r239 S6: the RAPL race must be visible in `sv doctor`, not silent.
    #[test]
    fn a_missing_package_power_is_a_warning() {
        let mut snap = healthy();
        let raw = serde_json::json!({
            "reply": "status",
            "mode": "live",
            "authoritative": true,
            "ppd": "balanced",
            "ppd_error": null,
            "fan": "auto:quiet",
            "profile_config": {},
            "limits": null,
            "limits_known": true,
            "power_mode": null,
            "power_watts": null,
            "effective_tier": serde_json::Value::Null,
        })
        .to_string();
        snap.status = Some(serde_json::from_str(&raw).expect("a status reply"));
        let checks = diagnose(&snap);
        let power = checks
            .iter()
            .find(|check| check.name == "power")
            .expect("a power check");
        assert_eq!(power.level, Level::Warn, "{}", power.detail);
        assert!(power.detail.contains("package power unavailable"));
        let human = render(&checks, false);
        assert!(human.contains("warn  power"), "{human}");
    }

    /// The default view is "what is wrong", not "what exists": a healthy machine is one line.
    #[test]
    fn the_default_view_only_shows_problems_and_always_the_summary() {
        let checks = diagnose(&healthy());
        let quiet = render(&checks, false);
        assert_eq!(quiet, "16 ok · 0 warn · 0 fail\n");
        assert_eq!(quiet.lines().count(), 1);
        // Round 33.2: the units detail now also names the EPP path trigger, so the --all
        // view wraps it to one more line.
        assert_eq!(render(&checks, true).lines().count(), 18);

        let mut snap = healthy();
        snap.socket = None;
        snap.config_warnings = vec!["unknown key `high`".to_owned()];
        let checks = diagnose(&snap);
        assert_eq!(counts(&checks), (14, 1, 1));
        let human = render(&checks, false);
        assert_eq!(human.lines().count(), 3, "{human}");
        assert!(human.contains("warn  config"));
        assert!(human.contains("fail  socket"));
        assert!(!human.contains("ok    executor"));
        assert!(human.ends_with("14 ok · 1 warn · 1 fail\n"));
    }

    /// A 200-column detail is wrapped, never cut: continuation lines start at the detail
    /// column and joining the pieces back restores the sentence exactly.
    #[test]
    fn a_long_detail_wraps_to_80_columns_without_losing_text() {
        let detail: String = (0..30)
            .map(|index| format!("word{index:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(detail.len() > 200);
        let out = render(&[warn("config", detail.clone())], true);
        assert!(out.lines().all(|line| line.chars().count() <= 80), "{out}");
        let lines: Vec<&str> = out.lines().collect();
        let body = &lines[..lines.len() - 1];
        assert!(body.len() > 1, "the detail should have wrapped");
        assert!(body[0].starts_with("warn  config     "));
        assert!(
            body[1..]
                .iter()
                .all(|line| line.starts_with(&" ".repeat(DETAIL_COLUMN)))
        );
        let rejoined = body
            .iter()
            .map(|line| line[DETAIL_COLUMN..].to_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(rejoined, detail);
    }

    /// Round 27 S12: a privileged or crash-looping executor fails the `privileges` check.
    #[test]
    fn privileged_or_restarting_executors_fail() {
        let mut snap = healthy();
        snap.executor_privileges = Some((0, "000001ffffffffff".to_owned()));
        assert_eq!(level(&snap, "privileges"), Level::Fail);
        snap.executor_privileges = Some((969, "0000000000000000".to_owned()));
        assert_eq!(level(&snap, "privileges"), Level::Ok);
        snap.executor_restarts = Some(2);
        assert_eq!(level(&snap, "privileges"), Level::Warn);
    }

    /// Round 27 S12 / round 28 S1: hash drift and a second executor process fail `deploy`; a
    /// comparison that did not happen is a WARN (visible in the default view), never an `ok`.
    #[test]
    fn deploy_mismatch_and_second_writer_fail() {
        let mut snap = healthy();
        snap.binary_hashes[1] = hash("sv-hw", "installed", Some("installed"), Some("built"));
        assert_eq!(level(&snap, "deploy"), Level::Fail);
        snap.binary_hashes[1] = hash("sv-hw", "b", Some("b"), Some("b"));
        snap.executor_processes = 2;
        assert_eq!(level(&snap, "deploy"), Level::Fail);
        snap.executor_processes = 1;

        // TASKS r66 T72: a shadow alone (no live executor) is still a legitimate inspection
        // state, and the detail must say it is alone.
        snap.executor_processes = 0;
        snap.executor_shadows = 1;
        assert_eq!(level(&snap, "deploy"), Level::Ok);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert!(
            check.detail.contains("1 shadow accessor"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("no live executor"),
            "{}",
            check.detail
        );

        // ...but a live + shadow pair is TWO ACCESSORS of the write-then-read mailbox: the
        // `writer` check must fail, and `deploy` must not call the pair harmless.
        snap.executor_processes = 1;
        assert_eq!(level(&snap, "writer"), Level::Fail);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "writer")
            .expect("writer check");
        assert!(check.detail.contains("live + 1 shadow"), "{}", check.detail);
        snap.executor_shadows = 0;
        assert_eq!(level(&snap, "writer"), Level::Ok);
    }

    /// TASKS r114 T167: the deploy check must notice a RUNNING process that is not the
    /// installed file (the 07:26 tray whose exe was deleted by the 10:46 deploy).
    #[test]
    fn deploy_warns_about_a_running_binary_that_was_replaced_or_deleted() {
        let mut snap = healthy();
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert_eq!(check.level, Level::Ok, "{}", check.detail);

        snap.running[2] = RunningBinary {
            name: "sv-tray",
            pid: 15811,
            exe: "/usr/local/bin/sv-tray (deleted)".to_owned(),
            deleted: true,
            hash: Some("47feef".to_owned()),
        };
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert_eq!(check.level, Level::Warn, "{}", check.detail);
        assert!(check.detail.contains("sv-tray"), "{}", check.detail);
        assert!(check.detail.contains("deleted"), "{}", check.detail);

        snap.running[2].deleted = false;
        snap.running[2].hash = Some("deadbeef".to_owned());
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert_eq!(check.level, Level::Warn, "{}", check.detail);
        assert!(
            check.detail.contains("not the installed binary"),
            "{}",
            check.detail
        );
    }

    /// TASKS r114 T167: the pure verdict matrix, including the unknown-hash cases that must
    /// never be reported as `ok`.
    #[test]
    fn running_verdict_is_ok_only_for_a_known_match() {
        assert_eq!(
            running_verdict("sv", Some("abc"), Some("abc"), false),
            RunningVerdict::Ok
        );
        assert!(matches!(
            running_verdict("sv", Some("abc"), Some("def"), false),
            RunningVerdict::Warn(_)
        ));
        assert!(matches!(
            running_verdict("sv", Some("abc"), Some("abc"), true),
            RunningVerdict::Warn(_)
        ));
        assert!(matches!(
            running_verdict("sv", None, Some("abc"), false),
            RunningVerdict::Warn(_)
        ));
        // TASKS r115 T182: an unreadable /proc hash (unprivileged doctor) is UNVERIFIED,
        // not a stale-binary warning.
        assert!(matches!(
            running_verdict("sv", Some("abc"), None, false),
            RunningVerdict::Unverified(_)
        ));
        // A deleted exe stays a warning even when the hash could not be read.
        assert!(matches!(
            running_verdict("sv", None, None, true),
            RunningVerdict::Warn(_)
        ));
    }

    /// TASKS r115 T182: a non-root doctor cannot hash another uid's `/proc/<pid>/exe`.
    /// That must leave the deploy check at `ok` with the reason only in the detail/--all
    /// view, while a real deleted/old binary (root) still warns (test above).
    #[test]
    fn an_unreadable_running_hash_keeps_deploy_ok() {
        let mut snap = healthy();
        for process in &mut snap.running {
            process.hash = None;
        }
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert_eq!(check.level, Level::Ok, "{}", check.detail);
        assert!(
            check.detail.contains("needs root"),
            "the reason belongs in the detail: {}",
            check.detail
        );
        // The default (problems-only) view stays empty apart from the summary.
        let out = render(&diagnose(&snap), false);
        assert!(!out.lines().any(|line| line.starts_with("warn ")), "{out}");
        assert!(out.contains("16 ok · 0 warn · 0 fail"), "{out}");
    }

    /// Round 29 S2: the detail must describe the actual live count, including zero.
    #[test]
    fn deploy_detail_names_the_live_executor_count() {
        let mut snap = healthy();
        snap.executor_processes = 0;
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert_eq!(check.level, Level::Ok, "{}", check.detail);
        assert!(
            check.detail.contains("no live executor"),
            "{}",
            check.detail
        );
        assert!(
            !check.detail.contains("one executor process"),
            "{}",
            check.detail
        );
        snap.executor_processes = 1;
        snap.executor_shadows = 2;
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert!(
            check.detail.contains("1 live executor process") && check.detail.contains("2 shadow"),
            "{}",
            check.detail
        );
    }

    /// Round 29 S3: only an explicit `--live` writes the EC; a bare `sv-hw` is shadow.
    #[test]
    fn only_an_explicit_live_flag_counts_as_a_writer() {
        assert!(!is_live_executor(b"sv-hw\0"));
        assert!(!is_live_executor(b"/usr/local/bin/sv-hw\0--shadow\0"));
        assert!(!is_live_executor(
            b"/usr/local/bin/sv-hw\0--config\0/etc/sv-hw.conf\0"
        ));
        // TASKS S6: the deployed shape has no `--ppd` (the executor does not observe PPD).
        assert!(is_live_executor(
            b"/usr/local/bin/sv-hw\0--live\0--config\0/etc/sv-hw.conf\0"
        ));
        assert!(!is_live_executor(
            b"/usr/local/bin/sv-hw\0--shadow\0--ppd\0"
        ));
        // Cannot tell (empty) -> live, the safe over-count.
        assert!(is_live_executor(b""));
    }

    /// `sv status` and `sv doctor` must say "unknown", not "the firmware default governs",
    /// when the executor has not confirmed a cap since it started (TASKS S2/F3). Shadow is
    /// the expected place for `false`, so it must not warn.
    #[test]
    fn an_unconfirmed_power_limit_is_a_warning_only_for_the_live_executor() {
        let with = |mode: &str, authoritative: bool, known: bool| -> Option<Reply> {
            let raw = serde_json::json!({
                "reply": "status",
                "mode": mode,
                "authoritative": authoritative,
                "ppd": null,
                "ppd_error": null,
                "fan": "auto:quiet",
                "profile_config": {},
                "limits": null,
                "limits_known": known,
                "power_mode": null,
                "power_watts": null,
                "effective_tier": null,
            })
            .to_string();
            Some(serde_json::from_str(&raw).expect("a status reply"))
        };

        let mut snap = healthy();
        assert_eq!(level(&snap, "limits"), Level::Ok);

        snap.status = with("live", true, false);
        assert_eq!(level(&snap, "limits"), Level::Warn);
        assert!(
            diagnose(&snap)
                .iter()
                .find(|check| check.name == "limits")
                .expect("limits")
                .detail
                .contains("has not confirmed a power limit")
        );

        // Shadow cannot write, so it never confirms: honest, not a warning.
        snap.status = with("shadow", false, false);
        assert_eq!(level(&snap, "limits"), Level::Ok);
        // Dormant (`system`): the executor is not the writer either.
        snap.status = with("live", false, false);
        assert_eq!(level(&snap, "limits"), Level::Ok);
    }

    /// TASKS S6 (F2): the deployed shape is "the EC writer does not observe PPD". A live
    /// executor still carrying `--ppd` means a stale unit/binary, and must be named.
    #[test]
    fn a_leftover_ppd_flag_on_the_live_executor_is_named() {
        let mut snap = healthy();
        assert_eq!(level(&snap, "deploy"), Level::Ok);
        snap.executor_ppd_flag = true;
        assert_eq!(level(&snap, "deploy"), Level::Warn);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert!(check.detail.contains("--ppd"), "{}", check.detail);
        assert!(
            check.detail.contains("must not observe PPD"),
            "{}",
            check.detail
        );
        // The cmdline scanner itself: only the flag counts, not a path that contains it.
        assert!(asks_for_ppd(b"sv-hw\0--live\0--ppd\0"));
        assert!(!asks_for_ppd(b"sv-hw\0--live\0--config\0/etc/sv-hw.conf\0"));
    }

    /// Round 29 S5: a checkout and a manifest that disagree are never silent. If the
    /// installed binary still matches the build, it is a warning; if it does not, it fails.
    #[test]
    fn a_manifest_that_disagrees_with_the_build_warns() {
        let mut snap = healthy();
        snap.binary_hashes[1] = hash("sv-hw", "a", Some("b"), Some("a"));
        snap.running[1].hash = Some("a".to_owned());
        assert_eq!(level(&snap, "deploy"), Level::Warn);
        let out = render(&diagnose(&snap), false);
        assert!(out.contains("warn  deploy"), "{out}");
        assert!(out.contains("re-run deploy.sh"), "{out}");
        // installed does NOT match the checkout: the deploy itself is wrong -> fail.
        snap.binary_hashes[1] = hash("sv-hw", "a", Some("a"), Some("b"));
        assert_eq!(level(&snap, "deploy"), Level::Fail);
        // All three agree -> ok.
        snap.binary_hashes[1] = hash("sv-hw", "a", Some("a"), Some("a"));
        assert_eq!(level(&snap, "deploy"), Level::Ok);
    }

    /// r223 S1: a package install (`/usr/bin` + packaged manifest) is judged against the
    /// manifest. The checkout holds a DIFFERENT artifact by construction, so it must not
    /// produce a false `deployed != built`; a stale manifest is still a failure.
    #[test]
    fn a_package_install_is_judged_against_its_manifest_not_the_checkout() {
        let mut snap = healthy();
        snap.package_install = true;
        snap.deploy_manifest = PathBuf::from("/usr/share/sv/manifest.sha256");
        // Package values ('pkg') in the manifest/installed; the old dev build differs.
        snap.binary_hashes = vec![
            hash("sv", "pkg", Some("pkg"), Some("dev")),
            hash("sv-hw", "pkg", Some("pkg"), Some("dev")),
            hash("sv-tray", "pkg", Some("pkg"), Some("dev")),
        ];
        snap.running[0].hash = Some("pkg".to_owned());
        snap.running[1].hash = Some("pkg".to_owned());
        snap.running[2].hash = Some("pkg".to_owned());
        assert_eq!(level(&snap, "deploy"), Level::Ok);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert!(
            check.detail.contains("/usr/share/sv/manifest.sha256"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("package manifest"),
            "{}",
            check.detail
        );

        // A manifest that no longer matches the installed file is still a real failure.
        snap.binary_hashes[1] = hash("sv-hw", "pkg", Some("other"), Some("dev"));
        assert_eq!(level(&snap, "deploy"), Level::Fail);
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy check");
        assert!(
            check.detail.contains("deployed != manifest"),
            "{}",
            check.detail
        );

        // No packaged manifest: fall back to the build comparison, which fails here.
        snap.binary_hashes[1] = hash("sv-hw", "pkg", None, Some("dev"));
        assert_eq!(level(&snap, "deploy"), Level::Fail);

        // The same disagreement WITHOUT package_install is the dev layout: fail (r29 S5).
        snap.package_install = false;
        snap.binary_hashes[1] = hash("sv-hw", "pkg", Some("pkg"), Some("dev"));
        assert_eq!(level(&snap, "deploy"), Level::Fail);
    }

    /// Round 28 S1: with no checkout, the manifest is a real comparison; with neither, the
    /// check warns instead of claiming `deployed == built`.
    #[test]
    fn deploy_uses_the_manifest_and_warns_when_it_cannot_compare() {
        let mut snap = healthy();
        // Non-root without a checkout: the manifest is the only readable reference.
        snap.binary_hashes = vec![
            hash("sv", "a", Some("a"), None),
            hash("sv-hw", "b", Some("b"), None),
            hash("sv-tray", "c", Some("c"), None),
        ];
        assert_eq!(level(&snap, "deploy"), Level::Ok);
        // A manifest that disagrees with the installed binary is a real failure.
        snap.binary_hashes[1] = hash("sv-hw", "b", Some("other"), None);
        assert_eq!(level(&snap, "deploy"), Level::Fail);
        // No manifest and no checkout: warn, and the default view must show it.
        snap.binary_hashes = vec![hash("sv", "a", None, None)];
        assert_eq!(level(&snap, "deploy"), Level::Warn);
        let out = render(&diagnose(&snap), false);
        assert!(out.contains("warn  deploy"), "{out}");
        assert!(!out.contains("deployed == built"), "{out}");
        // A partial comparison is not "deployed == built" either.
        snap.binary_hashes = vec![
            hash("sv", "a", Some("a"), None),
            hash("sv-hw", "b", None, None),
        ];
        assert_eq!(level(&snap, "deploy"), Level::Warn);
    }

    /// TASKS r144 S1: the epp check names expected vs lever file vs machine, and warns when
    /// the governor published a lever that contradicts `sv policy` (the r143 live bug).
    #[test]
    fn the_epp_check_names_a_lever_mismatch() {
        let mut snap = healthy();
        snap.lever = Some(LeverView {
            expected_no_turbo: 1,
            expected_epp: "balance_performance",
            lever: Some((Some(0), Some("balance_performance".to_owned()))),
            actual_no_turbo: Some(0),
            actual_epp: Some("balance_performance".to_owned()),
            system: false,
        });
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "epp")
            .expect("epp row");
        assert_eq!(check.level, Level::Warn);
        assert!(
            check.detail.contains("expected no_turbo=1"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("lever file no_turbo=0"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("machine no_turbo=0"),
            "{}",
            check.detail
        );
        // The machine fixed -> ok again (the applied record is already ok in `healthy`).
        snap.lever.as_mut().expect("lever").actual_no_turbo = Some(1);
        snap.lever.as_mut().expect("lever").lever =
            Some((Some(1), Some("balance_performance".to_owned())));
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "epp")
            .expect("epp row");
        assert_eq!(check.level, Level::Ok, "{}", check.detail);
        // `mode=system` compares no_turbo only.
        snap.lever = Some(LeverView {
            expected_no_turbo: 0,
            expected_epp: "balance_performance",
            lever: Some((Some(0), Some("balance_performance".to_owned()))),
            actual_no_turbo: Some(0),
            actual_epp: Some("power".to_owned()),
            system: true,
        });
        let check = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "epp")
            .expect("epp row");
        assert_eq!(check.level, Level::Ok, "{}", check.detail);
    }

    /// TASKS r138 S7: a manifest-only comparison says exactly what it proves. The manifest
    /// records "the file deploy.sh installed is still there"; it says nothing about the
    /// current checkout, so "deployed == built" was an over-claim for an unprivileged run.
    #[test]
    fn a_manifest_only_deploy_does_not_claim_deployed_equals_built() {
        let mut snap = healthy();
        snap.binary_hashes = vec![
            hash("sv", "a", Some("a"), None),
            hash("sv-hw", "b", Some("b"), None),
            hash("sv-tray", "c", Some("c"), None),
        ];
        let deploy = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy row");
        assert_eq!(deploy.level, Level::Ok);
        assert!(
            !deploy.detail.contains("deployed == built"),
            "{}",
            deploy.detail
        );
        assert!(
            deploy
                .detail
                .contains("deployed == manifest (build not compared)"),
            "{}",
            deploy.detail
        );
        // A real checkout comparison keeps the stronger wording.
        snap.binary_hashes = vec![
            hash("sv", "a", Some("a"), Some("a")),
            hash("sv-hw", "b", Some("b"), Some("b")),
            hash("sv-tray", "c", Some("c"), Some("c")),
        ];
        let deploy = diagnose(&snap)
            .into_iter()
            .find(|check| check.name == "deploy")
            .expect("deploy row");
        assert!(
            deploy.detail.contains("deployed == built"),
            "{}",
            deploy.detail
        );
    }
}
