// TASKS S5 (F10): the binaries are where an unsafe block could hide; the lib crates
// already forbid it, so the entry points must not be the exception.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! `sv-hw` — the SV1 privileged EC executor.
//!
//! The single accessor of the EC control registers: one process at a time, live or shadow
//! (TASKS r66 T72 -- `/proc/acpi/call` is a write-then-read mailbox). `--shadow` decides and
//! reads without writing (a safety mode for experiments); the deployed unit runs `--live`,
//! so this binary is the authoritative EC writer.

use std::fs::File;
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use sv_hw::acpi::ProcAcpi;
use sv_hw::config::{self, Config, Overrides};
use sv_hw::executor::RunMode;
use sv_hw::planner::Context;
use sv_hw::server::{FileJournal, Server};

const USAGE: &str = "\
sv-hw — the SV1 privileged EC executor (this build drives CFSV1* only; see docs/PLATFORMS.md)

USAGE:
    sv-hw [OPTIONS]

OPTIONS:
    --socket PATH   unix socket to serve (default /run/sv/control.sock)
    --config PATH   read [daemon] from here (default /etc/sv-hw.conf)
    --profile-config PATH  read the profile -> fan_profile map from here (default /etc/sv-profiles.conf)
    --governor-config PATH read the governor's policy paths from here, for the DISPLAY-only
                         effective_tier field (default /etc/sv.conf)
    --log PATH      append the decision journal here (default: stderr)
    --acpi PATH     acpi_call interface (default /proc/acpi/call)
    --shadow        decide and read, never write (still takes the single-accessor lock:
                    a shadow reader interleaved with a live writer reads its answers)
    --live          perform the planned writes
    --check-platform  read-only platform probe (no config, ACPI, socket or accessor lock):
                    prints `id=...` + `supported=yes|no`; exit 1 when unsupported
    --force-platform  skip the DMI platform check (drills/development; the EC contract is
                    still the CF-SV1 one). With no platform id the `[platform.*]` profile
                    sections are IGNORED (with a warning), never merged
    --other-socket PATH  refuse to start in live mode while this socket still answers
                         (default: /run/panafanpwr.sock; empty disables the guard)
    (PPD is not observed here: TASKS S6 moved it to the unprivileged side, because this
    binary is the EC writer and PPD never feeds a control decision.)
    --log-raw-writes  log the EC's raw reply to every write (diagnostic; TASKS S12)
    --trace-ec      log every EC write ('live: sent ...'); off by default, for diagnosis
                    (SV_HW_TRACE_EC=1 does the same for a unit/drill)
    -h, --help      this text
    -V, --version   print the version

`--live` writes through the held EC mailbox and is what the unit runs; `--shadow` plans
every request, executes the reads, and reports exactly what it would have written. Only ONE
sv-hw may run at a time (live or shadow, any socket): the mailbox is write-then-read, so two
accessors read each other's answers. This binary IS the authoritative EC writer.
";

fn main() -> ExitCode {
    // CLI values are collected as *overrides* rather than as final values, so a flag wins
    // over the config file regardless of the order they appear in.
    let mut overrides = Overrides::default();
    let mut config_path = PathBuf::from(config::DEFAULT_PATH);
    // The profile -> fan-profile map lives where the operator already keeps it; it is read
    // read-only (never written: see ROADMAP §15.5 defect 7).
    let mut profile_config_path = PathBuf::from("/etc/sv-profiles.conf");
    // TASKS r66 T75: the policy-file paths behind the DISPLAY-only `effective_tier` field.
    let mut governor_config_path = PathBuf::from("/etc/sv.conf");
    let mut log_raw_writes = false;
    // TASKS r130 T226: the per-write EC trail is off unless asked for (flag or unit env).
    let mut trace_ec = std::env::var_os("SV_HW_TRACE_EC").is_some_and(|value| value == "1");
    // TASKS r145 S2: the DMI check below refuses an unknown model; this flag is the
    // documented drill/development bypass.
    let mut force_platform = false;
    // TASKS r147 S1: a read-only platform probe for `sv-epp.sh` when the record is missing.
    let mut check_platform = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => match args.next() {
                Some(v) => config_path = PathBuf::from(v),
                None => return usage_error("--config needs a path"),
            },
            "--profile-config" => match args.next() {
                Some(v) => profile_config_path = PathBuf::from(v),
                None => return usage_error("--profile-config needs a path"),
            },
            "--governor-config" => match args.next() {
                Some(v) => governor_config_path = PathBuf::from(v),
                None => return usage_error("--governor-config needs a path"),
            },
            "--socket" => match args.next() {
                Some(v) => overrides.socket = Some(PathBuf::from(v)),
                None => return usage_error("--socket needs a path"),
            },
            "--log" => match args.next() {
                Some(v) => overrides.log = Some(PathBuf::from(v)),
                None => return usage_error("--log needs a path"),
            },
            "--acpi" => match args.next() {
                Some(v) => overrides.acpi = Some(PathBuf::from(v)),
                None => return usage_error("--acpi needs a path"),
            },
            "--log-raw-writes" => log_raw_writes = true,
            "--trace-ec" => trace_ec = true,
            "--force-platform" => force_platform = true,
            "--check-platform" => check_platform = true,
            "--shadow" => overrides.mode = Some(RunMode::Shadow),
            "--live" => overrides.mode = Some(RunMode::Live),
            "--other-socket" => match args.next() {
                Some(v) => overrides.other_socket = Some(PathBuf::from(v)),
                None => return usage_error("--other-socket needs a path"),
            },
            "-h" | "--help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("sv-hw {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            other => return usage_error(&format!("unknown argument {other:?}")),
        }
    }

    // TASKS r147 S1: `--check-platform` is read-only: no config, no ACPI, no socket, no
    // accessor lock. It is the fallback `sv-epp.sh` uses when no record exists.
    if check_platform {
        let dmi = sv_hw::platform::dmi_dir();
        let id = sv_hw::platform::product_name(&dmi).unwrap_or_else(|_| "unknown".to_owned());
        match sv_hw::platform::detect(&dmi) {
            Ok(id) => {
                println!("id={id}\nsupported=yes");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                println!("id={id}\nsupported=no");
                eprintln!("sv-hw: {err}");
                return ExitCode::from(1);
            }
        }
    }
    let cfg = Config::resolve(&config_path, &overrides);
    if let Err(errors) = cfg.validate() {
        for err in &errors {
            eprintln!("sv-hw: {err}");
        }
        return ExitCode::from(2);
    }
    // Warnings are printed, never swallowed: an operator who set an option this slice
    // does not implement must be able to see that it is not in effect.
    for warning in &cfg.warnings {
        eprintln!("sv-hw: warning: {warning}");
    }
    // TASKS r145 S2 / r147 S1: decide the platform BEFORE opening the ACPI mailbox or the
    // accessor lock, and record the decision for EVERY other writer (governor, sv-epp,
    // CLI/tray). The record is written even on refusal (`supported=no`) and is the only
    // thing the other writers need to agree with; `--force-platform` proceeds but is never
    // recorded as supported.
    let dmi = sv_hw::platform::dmi_dir();
    let probe = sv_hw::platform::detect(&dmi);
    let supported = probe.is_ok();
    let detected_platform = probe.as_ref().ok().cloned();
    let platform_id = cfg
        .platform_id_override
        .clone()
        .or_else(|| detected_platform.clone());
    // The RECORD names the model even when it is unsupported (the operator/UI needs the id).
    let record_id = platform_id
        .clone()
        .or_else(|| sv_hw::platform::product_name(&dmi).ok());
    if let Err(err) = sv_hw::platform::write_record(record_id.as_deref(), supported, force_platform)
    {
        eprintln!("sv-hw: warning: {err}");
    }
    if !supported && !force_platform {
        if let Err(err) = probe {
            eprintln!("sv-hw: {err}; use --force-platform to override (drill/development)");
        }
        return ExitCode::from(1);
    }

    // §7.1 #3: `--live` with no `run_as` would silently run the EC writer AS ROOT. Refuse
    // rather than quietly keep privileges; the deployed unit sets `run_as` in sv-hw.conf.
    if cfg.mode == RunMode::Live && cfg.run_as.is_none() {
        eprintln!(
            "sv-hw: refusing to start --live without `run_as`: set `run_as` in {} so the \
             serving process drops privileges (silently running the EC writer as root is \
             what DESIGN §13.4 forbids)",
            config_path.display()
        );
        return ExitCode::from(2);
    }
    let (socket, acpi_path, log, mode, other_socket) = (
        cfg.socket,
        cfg.acpi,
        cfg.log,
        cfg.mode,
        cfg.other_executor_socket,
    );

    // The single-accessor invariant, ENFORCED at startup (DESIGN §1.2-7): live mode writes,
    // so it must be the only writer. The other-executor guard is opt-in now that the Python
    // executor is retired -- with no `--other-socket` there is nothing else to check against.
    if mode == RunMode::Live
        && !other_socket.as_os_str().is_empty()
        && let Err(err) = sv_hw::server::ensure_single_writer(&other_socket)
    {
        eprintln!("sv-hw: {err}");
        return ExitCode::from(3);
    }

    if !acpi_path.exists() {
        eprintln!(
            "sv-hw: {} not found — is the acpi_call module loaded?",
            acpi_path.display()
        );
        return ExitCode::from(1);
    }

    // Open the EC mailbox FIRST, while still privileged: permissions on /proc/acpi/call
    // are checked at open, and the held fd is what lets the process keep using it after the
    // drop below. Opening it later (as this did at first) fails with EACCES -- an
    // unprivileged process cannot open the mailbox at all, which is the whole reason the
    // fd is held instead of reopened per call.
    let acpi = match ProcAcpi::open(&acpi_path) {
        Ok(acpi) => acpi,
        Err(err) => {
            eprintln!("sv-hw: {err}");
            return ExitCode::from(1);
        }
    };

    // Open RAPL here too, while still privileged, for the same reason as the mailbox:
    // energy_uj is 0400 root:root and the drop below is permanent, so a later open would
    // fail with EACCES. (Placing this after the drop is exactly the mistake that broke the
    // mailbox open the first time.)
    //
    // TASKS r239: the powercap attribute is created by the RAPL module later than this unit's
    // default start (measured on the 2026-12-11 19:56 and 2026-12-12 05:46 boots: "No such
    // file or directory"), so a single open lost package power for the whole boot. Wait for
    // it while still privileged; a permanent error still logs and continues with None.
    const RAPL: &str = "/sys/class/powercap/intel-rapl:0/energy_uj";
    let rapl = open_rapl_when_present(
        Path::new(RAPL),
        Duration::from_secs(10),
        Duration::from_millis(100),
    );
    // TASKS r233 S1: a SECOND handle for the 1 s peak sampler, opened HERE -- still privileged,
    // for the same reason as the first (a later open fails with EACCES after the drop).
    let rapl_peak = rapl.as_ref().and_then(|_| File::open(RAPL).ok());

    // TASKS r66 T72: the single-ACCESSOR invariant, ENFORCED at startup for EVERY mode.
    // `/proc/acpi/call` is one write-then-read mailbox, so a live writer and a shadow reader
    // that interleave read each other's answers -- "read-only" does not make a second
    // accessor safe. The lock is taken (non-blocking) before the socket is touched, while
    // still root: a second `sv-hw`, live or shadow, on any socket path, gets exit 3.
    let _accessor_lock = match sv_hw::server::acquire_accessor_lock(std::path::Path::new(
        sv_hw::server::ACCESSOR_LOCK,
    )) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("sv-hw: {err}");
            return ExitCode::from(3);
        }
    };

    if let Err(err) = prepare_socket(&socket) {
        eprintln!("sv-hw: {err}");
        return ExitCode::from(1);
    }

    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("sv-hw: cannot bind {}: {err}", socket.display());
            return ExitCode::from(1);
        }
    };
    // Owner-only would be enough for a root client, but the governor is NOT root: it runs
    // in the socket group (that is how it reached the deployed Python executor). Getting
    // this wrong looks like "daemon unreachable", not like a permission problem, so it
    // is done here rather than left to the operator.
    if let Err(err) = sv_hw::server::publish_socket(&socket, &cfg.socket_group) {
        eprintln!("sv-hw: {err}");
        let _ = std::fs::remove_file(&socket);
        return ExitCode::from(1);
    }

    // Open the journal and read the profile map NOW, while still privileged: the drop below
    // is permanent, and a root-only log/profile path could not otherwise be read (§7.1 #20).
    let journal = match &log {
        Some(path) => match FileJournal::to_file(path) {
            Ok(journal) => journal,
            Err(err) => {
                eprintln!("sv-hw: cannot open {}: {err}", path.display());
                let _ = std::fs::remove_file(&socket);
                return ExitCode::from(1);
            }
        },
        None => FileJournal::to_stderr(),
    };
    // TASKS r146 S3.1: the id selects the profile sections; a KNOWN id with no matching
    // section is a start failure (never a silent merge), and a forced start without an id
    // ignores the sections with a warning.
    let (profile_config, profile_warning) =
        match config::load_profile_config(&profile_config_path, platform_id.as_deref()) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("sv-hw: {err}");
                return ExitCode::from(1);
            }
        };
    if let Some(warning) = profile_warning {
        eprintln!("sv-hw: warning: {warning}");
    }
    // TASKS r66 T75: read these while still privileged (same reason as the profile map): the
    // status field must follow the SAME mode/tier files `sv --config` uses, not the defaults.
    let (governor_tier_file, governor_mode_file) =
        config::governor_policy_paths(&governor_config_path);

    // Everything needing privilege is done: the EC mailbox is open and the control socket
    // is published (bind + chmod inside the runtime directory, which a dropped process
    // could no longer do). Drop now, so the process that actually SERVES is not root.
    if let Some(user) = &cfg.run_as {
        if let Err(err) = sv_hw::acpi::drop_privileges(user) {
            eprintln!("sv-hw: {err}");
            let _ = std::fs::remove_file(&socket);
            return ExitCode::from(1);
        }
        eprintln!("sv-hw: dropped privileges to {user}");
    }

    journal_event_startup(&journal, mode, &socket, &acpi_path, log.as_deref());

    let mut server = Server::new(acpi, Context::default(), mode, journal)
        .with_profile_config(profile_config)
        .with_power_state(sv_hw::server::PowerState {
            tier_file: governor_tier_file,
            mode_file: governor_mode_file,
            power_supply_dir: sv_hw::server::DEFAULT_POWER_SUPPLY_DIR.into(),
            auto_tier_file: Some(sv_core::policy::AUTO_TIER_FILE.into()),
        })
        .with_raw_write_log(log_raw_writes)
        .with_trace_ec(trace_ec);
    if let Some(file) = rapl {
        server = server.with_rapl(file);
        // TASKS r233 S1: the handle opened BEFORE the privilege drop drives the 1 s sampler,
        // so a sub-tick vendor excursion (22-28 W for 1-2 s) is visible to the skin-trust
        // domain guard even though the governor's `power_watts` is a 5 s mean.
        match rapl_peak {
            Some(peak_file) => server = server.with_peak_sampler(peak_file),
            None => eprintln!("sv-hw: no 1 s power peak ({RAPL}); using the average only"),
        }
    }
    // TASKS r125 T217: a restarted executor's first `status` must not say "nothing decided"
    // while the EC is still in 0xFF -- one EPLE read seeds the regime (live only).
    server.prime_from_ec();
    // No signal handler in this slice: SIGTERM ends the process and leaves the
    // socket file behind, which the next start reclaims via the stale check below.
    let stop = Arc::new(AtomicBool::new(false));
    if let Err(err) = server.serve(&listener, &stop) {
        eprintln!("sv-hw: serve failed: {err}");
        let _ = std::fs::remove_file(&socket);
        return ExitCode::from(1);
    }
    let _ = std::fs::remove_file(&socket);
    ExitCode::SUCCESS
}

fn usage_error(msg: &str) -> ExitCode {
    eprintln!("sv-hw: {msg}\n\n{USAGE}");
    ExitCode::from(2)
}

fn journal_event_startup(
    journal: &FileJournal,
    mode: RunMode,
    socket: &Path,
    acpi_path: &Path,
    log: Option<&Path>,
) {
    use sv_hw::server::Journal;
    // This line used to be HARDCODED to `mode=shadow authoritative=false`, which was true
    // only while shadow was the sole mode. A log that lies about whether the executor is
    // writing is worse than no log at all -- it sent a real diagnosis of this system down
    // the wrong path for twenty minutes (ROADMAP §15.6).
    journal.event(&format!(
        "start: mode={} authoritative={} socket={} acpi={} log={}",
        mode.as_str(),
        mode == RunMode::Live,
        socket.display(),
        acpi_path.display(),
        log.map_or("<stderr>".to_owned(), |p| p.display().to_string())
    ));
}

/// Reclaim a **stale** socket left by a previous run, and refuse to touch anything
/// else.
///
/// The check is "does anyone answer on it": a live listener means the path belongs
/// to a running process — possibly the *deployed* executor's socket, which must
/// never be unlinked by a shadow experiment. A refused connection means it is a
/// leftover inode.
fn prepare_socket(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    if UnixStream::connect(path).is_ok() {
        return Err(format!(
            "accessor conflict: {} is a live socket (something is listening) — refusing to \
             replace it",
            path.display()
        ));
    }
    std::fs::remove_file(path)
        .map_err(|err| format!("cannot reclaim stale socket {}: {err}", path.display()))
}

/// Open a sysfs attribute that the kernel/udev may create after this process starts
/// (TASKS r239).
///
/// `sv-hw` is ordered after the acpi_call module (`sv-acpi-guard`), but NOT after the RAPL
/// powercap device: at a cold boot the unit can run before `intel-rapl:0/energy_uj` exists.
/// A single open at startup then left package power `None` for the whole boot (measured
/// 2026-12-11 19:56 and 2026-12-12 05:46: "No such file or directory"). Retry while still
/// privileged: `energy_uj` is 0400 root:root and the drop below is permanent, so the handle
/// must be opened before it. A permanent error is logged once and yields `None` as before.
fn open_rapl_when_present(path: &Path, timeout: Duration, interval: Duration) -> Option<File> {
    let deadline = Instant::now() + timeout;
    loop {
        match File::open(path) {
            Ok(file) => return Some(file),
            Err(err) if err.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                std::thread::sleep(interval);
            }
            Err(err) => {
                eprintln!("sv-hw: no package power ({}: {err})", path.display());
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::open_rapl_when_present;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn unique(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("sv-rapl-{tag}-{}", std::process::id()))
    }

    #[test]
    fn a_late_rapl_attribute_is_opened_after_a_short_wait() {
        let path = unique("late");
        let _ = std::fs::remove_file(&path);
        let writer = {
            let path = path.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                std::fs::write(&path, "1\n").expect("write the test attribute");
            })
        };
        let opened =
            open_rapl_when_present(&path, Duration::from_secs(2), Duration::from_millis(20));
        writer.join().expect("the writer thread");
        let _ = std::fs::remove_file(&path);
        assert!(
            opened.is_some(),
            "a late sysfs attribute must be opened after the retry"
        );
    }

    #[test]
    fn a_missing_rapl_attribute_gives_up_after_the_timeout() {
        let path = unique("missing");
        let _ = std::fs::remove_file(&path);
        let started = Instant::now();
        let opened =
            open_rapl_when_present(&path, Duration::from_millis(120), Duration::from_millis(20));
        assert!(
            opened.is_none(),
            "nothing appeared, so there is nothing to open"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(120),
            "the helper must use the whole timeout before giving up"
        );
    }
}
