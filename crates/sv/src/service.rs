//! Service lifecycle: `sv off`, `sv on`, `sv autostart`.
//!
//! These are the only CLI paths that touch systemd, and they are deliberately blunt: no
//! per-unit switches, no "stop the governor but leave the executor" mode. A half-stopped
//! stack is the failure this module exists to prevent -- an executor without a governor is
//! an EC writer nobody is watching, and a governor without an executor logs "unreachable"
//! forever while the sentinel keeps restarting the writer.
//!
//! The stop order is load-bearing:
//!
//! 1. `sv-sentinel.timer` / `.service` FIRST. The sentinel restarts a dead executor while
//!    the governor is alive; stopping the executor with the sentinel armed is a race the
//!    sentinel wins.
//! 2. `sv` (the governor). Its `ExecStopPost` pulls the firmware curve back to `cool` while
//!    the executor is still there to accept the write.
//! 3. Release the override and the custom PL through the executor (the governor is gone, so
//!    nothing re-asserts them behind our back).
//! 4. `sv-hw`, the only EC writer.
//! 5. The timers (`sv-epp`, `sv-soak`), which would otherwise keep writing EPP / sampling.
//!
//! Start is the exact reverse minus the release, and the executor must come up before the
//! governor so the first tick has a socket to talk to.
//!
//! `--dry-run` prints the plan and changes nothing; it is the only way to exercise this on a
//! production box without stopping the thermal governor.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use crate::cli::CliError;
use crate::client::unix_client;

/// Units stopped by `sv off`, in order.
///
/// The order is load-bearing. The sentinel is disarmed first (it restarts a dead executor),
/// the governor second (its `ExecStopPost` hands the curve back), then BOTH the timers and
/// their oneshot services, then the executor. Stopping only the timers leaves a sampling
/// run that is already in flight, and that run reaches for a socket that the next step is
/// about to remove.
pub const STOP_UNITS: &[&str] = &[
    "sv-sentinel.timer",
    "sv-sentinel.service",
    "sv.service",
    "sv-epp.timer",
    "sv-epp.service",
    "sv-soak.timer",
    "sv-soak.service",
    "sv-hw.service",
];

/// Units started by `sv on`, in order: executor first, then its consumer, then the timers.
pub const START_UNITS: &[&str] = &[
    "sv-hw.service",
    "sv.service",
    "sv-sentinel.timer",
    "sv-epp.timer",
    "sv-soak.timer",
];

/// The autostart set. It is exactly the start set: enabling five units and starting five
/// units cannot disagree, or a reboot would come back with a different stack than `sv on`.
pub const AUTOSTART_UNITS: &[&str] = START_UNITS;

/// What `sv off`/`sv on`/`sv autostart` should produce.
#[derive(Debug, Default)]
pub struct Report {
    /// Lines for stdout (what was done, or would be done under `--dry-run`).
    pub lines: Vec<String>,
    /// Non-fatal problems for stderr: a release that did not land, a unit that may come back.
    pub warnings: Vec<String>,
    /// `autostart` only: unit -> enablement, for `--json` (`{"units":{...}}`).
    pub units: Option<BTreeMap<String, String>>,
}

/// Stop the stack for this boot.
///
/// # Errors
/// Returns a runtime error when a unit fails to stop or the post-stop verification still
/// finds it active. The caller has already been told what was attempted.
pub fn stop(socket: &Path, dry_run: bool) -> Result<Report, CliError> {
    let mut report = Report::default();

    // 1. Disarm the sentinel before anything else: while it is armed it restarts a dead
    //    executor, and a stop/start race here is exactly the bug the ordering avoids.
    for unit in ["sv-sentinel.timer", "sv-sentinel.service"] {
        systemctl(&["stop", unit], dry_run, &mut report)?;
    }

    // 2. The governor. Its ExecStopPost hands the curve back to the firmware.
    systemctl(&["stop", "sv.service"], dry_run, &mut report)?;

    // 3. Stop the timers AND their oneshot services. A timer stop does not interrupt a run
    //    that is already in flight; leaving it running would have it reach for the socket
    //    after step 5 removes it.
    for unit in [
        "sv-epp.timer",
        "sv-epp.service",
        "sv-soak.timer",
        "sv-soak.service",
    ] {
        systemctl(&["stop", unit], dry_run, &mut report)?;
    }

    // 4. Now that no tick can re-assert them, release the override and the custom PL. The
    //    executor must still be up for these two requests.
    if dry_run {
        report
            .lines
            .push("would release the fan override and clear the custom PL".to_owned());
    } else {
        release(socket, &mut report);
    }

    // 5. The executor, last.
    systemctl(&["stop", "sv-hw.service"], dry_run, &mut report)?;

    if !dry_run {
        verify("inactive", STOP_UNITS.iter().copied())?;
    }
    Ok(report)
}

/// Start the stack again.
///
/// # Errors
/// Runtime error when a unit fails to start or the verification finds it inactive.
pub fn start(dry_run: bool) -> Result<Report, CliError> {
    let mut report = Report::default();

    // `sv-hw` limits its own restarts (StartLimitBurst=3/60s); after a crash loop systemd
    // parks it in `failed` and rejects a bare `start` with "start request repeated too
    // quickly". reset-failed is the documented remedy, a no-op on a healthy unit, and the
    // sentinel has done the same before every restart since 2026-11-05.
    let mut reset = vec!["reset-failed"];
    reset.extend_from_slice(START_UNITS);
    if let Err(err) = systemctl(&reset, dry_run, &mut report) {
        report
            .warnings
            .push(format!("reset-failed did not run ({err}); continuing"));
    }

    // Do not abort at the first failure: starting the rest leaves the machine with a
    // recoverable stack (the governor retries, the sentinel restarts the executor) instead
    // of a half-stopped one. Every failure is reported at the end.
    let mut failures = Vec::new();
    for unit in START_UNITS {
        if let Err(err) = systemctl(&["start", unit], dry_run, &mut report) {
            failures.push(err.to_string());
        }
    }
    if !dry_run {
        if let Err(err) = verify("active", START_UNITS.iter().copied()) {
            failures.push(err.to_string());
        }
    }
    if failures.is_empty() {
        Ok(report)
    } else {
        Err(CliError::error(failures.join("; ")))
    }
}

/// Enable, disable, or report the autostart set.
///
/// # Errors
/// Usage error for an unknown verb; runtime error when systemd refuses the change or the
/// resulting state is not the one asked for.
pub fn autostart(verb: Option<&str>, dry_run: bool) -> Result<Report, CliError> {
    let mut report = Report::default();
    match verb.unwrap_or("status") {
        "status" => {
            let mut units = BTreeMap::new();
            for unit in AUTOSTART_UNITS {
                let state = enabled_state(unit)?;
                report.lines.push(format!("{unit}: {state}"));
                units.insert((*unit).to_owned(), state);
            }
            report.units = Some(units);
        }
        "on" | "off" => {
            let action = if verb == Some("on") {
                "enable"
            } else {
                "disable"
            };
            let mut args = vec![action];
            args.extend_from_slice(AUTOSTART_UNITS);
            systemctl(&args, dry_run, &mut report)?;
            if !dry_run {
                let expected = if action == "enable" {
                    "enabled"
                } else {
                    "disabled"
                };
                let mut units = BTreeMap::new();
                for unit in AUTOSTART_UNITS {
                    let state = enabled_state(unit)?;
                    if state != expected {
                        report.warnings.push(format!(
                            "{unit} is {state}, expected {expected}: systemd kept a \
                             different enablement (masked or preset override?)"
                        ));
                    }
                    units.insert((*unit).to_owned(), state);
                }
                report.units = Some(units);
            }
        }
        other => {
            return Err(CliError::usage(format!(
                "autostart takes on|off|status, got {other:?}"
            )))
        }
    }
    Ok(report)
}

/// Release the fan override and the custom PL through the executor.
///
/// Both are best-effort and reported: the fan has a second safety net (`ExecStopPost` asks
/// for the `cool` curve), and a custom PL that survives is a *cap*, not a hazard -- but the
/// operator must hear about either, because the machine would not be in the state the
/// command's name promises.
fn release(socket: &Path, report: &mut Report) {
    let client = unix_client(socket);
    let fan = client.set_fan_speed(0);
    if fan.ok {
        report.lines.push("released the fan override".to_owned());
    } else {
        report.warnings.push(format!(
            "fan release did not land ({}); the ExecStopPost curve is the fallback",
            fan.warnings.join("; ")
        ));
    }
    let pl = client.clear_power_limits();
    if pl.ok {
        report
            .lines
            .push("cleared the custom power limits".to_owned());
    } else {
        report.warnings.push(format!(
            "custom PL not cleared ({}); the cap stays in force until the next \
             profile change or reboot",
            pl.warnings.join("; ")
        ));
    }
}

/// Run one `systemctl` invocation, or print it under `--dry-run`.
fn systemctl(args: &[&str], dry_run: bool, report: &mut Report) -> Result<(), CliError> {
    let rendered = format!("systemctl {}", args.join(" "));
    if dry_run {
        report.lines.push(format!("would run: {rendered}"));
        return Ok(());
    }
    let output = Command::new("systemctl")
        // Never block on a polkit prompt: the CLI is aimed at agents and headless use.
        // A non-root caller gets a fast, explicit failure instead of a hung terminal.
        .arg("--no-ask-password")
        .args(args)
        .output()
        .map_err(|err| CliError::error(format!("cannot run {rendered}: {err}")))?;
    if output.status.success() {
        report.lines.push(rendered);
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    let hint = if stderr.contains("authentication") || stderr.contains("Access denied") {
        "\n       (this needs root: run it with sudo)"
    } else {
        ""
    };
    Err(CliError::error(format!(
        "{rendered} failed ({}): {stderr}{hint}",
        output.status
    )))
}

/// `systemctl is-enabled <unit>`, as systemd prints it (`enabled`, `disabled`, `static`, ...).
fn enabled_state(unit: &str) -> Result<String, CliError> {
    let output = Command::new("systemctl")
        .arg("--no-ask-password")
        .args(["is-enabled", unit])
        .output()
        .map_err(|err| CliError::error(format!("cannot run systemctl is-enabled: {err}")))?;
    // `is-enabled` exits non-zero for disabled units; the text is the answer either way.
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CliError::error(format!(
            "cannot read the enablement of {unit}: {}",
            stderr.trim()
        )));
    }
    Ok(text)
}

/// Check that every unit is in the expected state, and report the ones that are not.
fn verify<'a>(expected: &str, units: impl Iterator<Item = &'a str>) -> Result<(), CliError> {
    let mut wrong = Vec::new();
    for unit in units {
        let output = Command::new("systemctl")
            .arg("--no-ask-password")
            .args(["is-active", unit])
            .output()
            .map_err(|err| CliError::error(format!("cannot run systemctl is-active: {err}")))?;
        let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if state != expected {
            wrong.push(format!("{unit} is {state}"));
        }
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(CliError::error(format!(
            "stack is not {expected}: {} (run `sv status` and `journalctl -u sv -u sv-hw`)",
            wrong.join(", ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(units: &[&str], unit: &str) -> usize {
        units
            .iter()
            .position(|candidate| *candidate == unit)
            .unwrap_or_else(|| panic!("{unit} is missing"))
    }

    /// The sentinel restarts a dead executor; stopping the executor first would race it.
    #[test]
    fn stop_disarms_the_sentinel_before_the_executor() {
        assert!(position(STOP_UNITS, "sv-sentinel.timer") < position(STOP_UNITS, "sv-hw.service"));
        assert!(
            position(STOP_UNITS, "sv-sentinel.service") < position(STOP_UNITS, "sv-hw.service")
        );
        assert!(position(STOP_UNITS, "sv.service") < position(STOP_UNITS, "sv-hw.service"));
    }

    /// The governor's ExecStopPost needs a live executor to hand the curve back.
    #[test]
    fn stop_stops_the_governor_before_the_executor() {
        assert!(position(STOP_UNITS, "sv.service") < position(STOP_UNITS, "sv-hw.service"));
    }

    /// A timer stop does not interrupt a run already in flight, and that run needs the
    /// socket: both timers and both oneshot services must be done before `sv-hw` goes.
    #[test]
    fn stop_stops_the_timers_and_their_services_before_the_executor() {
        for unit in [
            "sv-epp.timer",
            "sv-epp.service",
            "sv-soak.timer",
            "sv-soak.service",
        ] {
            assert!(
                position(STOP_UNITS, unit) < position(STOP_UNITS, "sv-hw.service"),
                "{unit} must stop before sv-hw"
            );
        }
    }

    #[test]
    fn start_brings_the_executor_up_before_the_governor() {
        assert!(position(START_UNITS, "sv-hw.service") < position(START_UNITS, "sv.service"));
    }

    /// A reboot must come back with the same stack `sv on` produces.
    #[test]
    fn autostart_is_exactly_the_start_set() {
        let mut started = START_UNITS.to_vec();
        let mut enabled = AUTOSTART_UNITS.to_vec();
        started.sort_unstable();
        enabled.sort_unstable();
        assert_eq!(started, enabled);
    }

    /// Unit names are spelled out here; a rename in `systemd/` must not silently leave the
    /// CLI pointing at a unit that no longer exists.
    #[test]
    fn every_unit_in_the_table_exists_in_the_repository() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../systemd");
        for unit in STOP_UNITS.iter().chain(START_UNITS) {
            let path = dir.join(unit);
            assert!(path.is_file(), "{} has no unit file", path.display());
        }
    }

    /// The stop set must cover everything the start set brings up, or `sv off` leaves a
    /// writer behind.
    #[test]
    fn every_started_unit_is_also_stopped() {
        for unit in START_UNITS {
            assert!(
                STOP_UNITS.contains(unit),
                "{unit} is started but never stopped"
            );
        }
    }
}
