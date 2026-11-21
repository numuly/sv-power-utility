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

use sv_core::{Curve, Intent};
use sv_ipc::typed::{Reply, Request};

use crate::cli::{self, CliError};
use crate::client::unix_client;
use crate::config::GovernorConfig;

/// Units stopped by `sv off`, in order.
///
/// The order is load-bearing. The sentinel is disarmed first (it restarts a dead executor),
/// the governor second (its `ExecStopPost` hands the curve back), then the EPP path trigger,
/// BOTH the timers and their oneshot services, then the executor. Stopping only the timers
/// leaves a sampling run that is already in flight, and that run reaches for a socket that
/// the next step is about to remove; leaving the path armed could trigger the applier after
/// the stack is down.
pub const STOP_UNITS: &[&str] = &[
    "sv-sentinel.timer",
    "sv-sentinel.service",
    "sv.service",
    "sv-epp.path",
    "sv-epp.timer",
    "sv-epp.service",
    "sv-soak.timer",
    "sv-soak.service",
    "sv-hw.service",
];

/// Step 1: disarmed before anything else (the sentinel restarts a dead executor).
const STOP_SENTINEL: &[&str] = &["sv-sentinel.timer", "sv-sentinel.service"];
/// Step 3: the EPP path trigger, then both timers and their oneshot services. They are stopped
/// together because a timer stop does not interrupt an in-flight run, and the path must be
/// disarmed before its service. Named groups instead of slice indices, so adding a unit cannot
/// silently shift what `stop()` stops (`the_stop_groups_are_exactly_stop_units` pins it).
const STOP_TRIGGERS: &[&str] = &[
    "sv-epp.path",
    "sv-epp.timer",
    "sv-epp.service",
    "sv-soak.timer",
    "sv-soak.service",
];

/// Units started by `sv on`, in order: executor first, then its consumer, then the timers
/// and the EPP path trigger.
pub const START_UNITS: &[&str] = &[
    "sv-hw.service",
    "sv.service",
    "sv-sentinel.timer",
    "sv-epp.timer",
    "sv-epp.path",
    "sv-soak.timer",
];

/// The autostart set. It is exactly the start set: enabling six units and starting six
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
    /// `autostart status` only: the tray's XDG login entry (`present` / `absent` / `unknown`).
    ///
    /// Read-only and deliberately separate from `units`: the tray is a desktop-session item,
    /// not one of the system units `on`/`off` toggle (see `START_UNITS`).
    pub tray_login: Option<String>,
    /// TASKS r110 T157: the tray's USER SYSTEMD UNIT (`enabled|installed|not-installed`),
    /// read from `$XDG_CONFIG_HOME/systemd/user/`. This is the real login mechanism; the XDG
    /// `.desktop` entry above is legacy/absent.
    pub tray_unit: Option<String>,
}

/// Stop the stack for this boot.
///
/// # Errors
/// Returns a runtime error when a unit fails to stop or the post-stop verification still
/// finds it active. The caller has already been told what was attempted.
pub fn stop(config: &GovernorConfig, socket: &Path, dry_run: bool) -> Result<Report, CliError> {
    let mut report = Report::default();

    // 1. Disarm the sentinel before anything else: while it is armed it restarts a dead
    //    executor, and a stop/start race here is exactly the bug the ordering avoids.
    for unit in STOP_SENTINEL {
        systemctl(&["stop", unit], dry_run, &mut report)?;
    }

    // 2. The governor. Its ExecStopPost hands the curve back to the firmware.
    systemctl(&["stop", "sv.service"], dry_run, &mut report)?;
    if !dry_run {
        // TASKS S9: the published fan source describes a LIVE governor. Leaving it behind
        // makes `sv status` report the closed loop indefinitely, and the soak sampler records
        // it as if the loop were still running.
        // TASKS S3c: the CONFIGURED path, not the default constant -- otherwise a governor
        // started with `fan_source_file = /tmp/x` leaves its stale file behind.
        remove_fan_source(&config.fan_source_file, &mut report);
    }

    // 3. Stop the EPP path trigger, the timers AND their oneshot services. A timer stop does
    //    not interrupt a run that is already in flight; leaving it running would have it reach
    //    for the socket after step 5 removes it. The path is disarmed before its service.
    for unit in STOP_TRIGGERS {
        systemctl(&["stop", unit], dry_run, &mut report)?;
    }

    // 4. Now that no tick can re-assert them, release the override and the custom PL. The
    //    executor must still be up for these two requests.
    if dry_run {
        report
            .lines
            .push("would release the fan override and clear the custom PL".to_owned());
    } else {
        hand_back(socket, &mut report);
        // The override is gone, so a marker left behind would make the governor (on the next
        // `sv on`) report a manual fan that no longer exists (2026-11-07 H3).
        match cli::clear_manual_fan(&config.manual_fan_file) {
            Ok(true) => report
                .lines
                .push("cleared the manual fan marker".to_owned()),
            Ok(false) => {}
            Err(err) => report.warnings.push(format!(
                "cannot clear the manual fan marker {}: {err}",
                config.manual_fan_file.display()
            )),
        }
    }

    // 5. The executor, last: STOP_UNITS' final entry.
    if let Some(unit) = STOP_UNITS.last() {
        systemctl(&["stop", unit], dry_run, &mut report)?;
    }

    // 6. A stop can catch a timer-triggered oneshot inside its start job; systemd then parks
    //    it in `failed` (result=signal) instead of `inactive`, and the strict check below
    //    would call the stack half-stopped although nothing is running (2026-11-10 r33 S6,
    //    seen live). Clear the failed state of exactly the units we just stopped, so the
    //    post-state is deterministic and the next `sv on` does not start from a stale failure.
    let mut reset = vec!["reset-failed"];
    reset.extend_from_slice(STOP_UNITS);
    match systemctl(&reset, dry_run, &mut report) {
        Ok(()) => {}
        Err(err) if dry_run => return Err(err),
        Err(err) => report
            .warnings
            .push(format!("reset-failed did not run ({err}); continuing")),
    }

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
    if !dry_run && let Err(err) = verify("active", START_UNITS.iter().copied()) {
        failures.push(err.to_string());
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
            // Read-only, and never guessed: an unset XDG_CONFIG_HOME means "we do not know
            // which desktop user's autostart directory to look at", not "root's home".
            let xdg = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|value| !value.is_empty())
                .map(std::path::PathBuf::from);
            let (state, line) = tray_login_state(xdg.as_deref());
            report.lines.push(line);
            report.tray_login = Some(state);
            let (state, line) = tray_unit_state(xdg.as_deref());
            report.lines.push(line);
            report.tray_unit = Some(state);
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
            )));
        }
    }
    Ok(report)
}

/// The tray's XDG autostart entry: its state and the one human line that reports it.
///
/// The path rule is the one `sv-tray autostart` writes:
/// `$XDG_CONFIG_HOME/autostart/sv-tray.desktop`. With no `XDG_CONFIG_HOME` there is no way to
/// name the desktop user's directory, so the answer is `unknown` -- substituting root's
/// `$HOME` would name the wrong user's file, which is worse than saying "I do not know".
fn tray_login_state(xdg_config_home: Option<&Path>) -> (String, String) {
    match xdg_config_home {
        Some(dir) => {
            let path = dir.join("autostart").join("sv-tray.desktop");
            let state = if path.is_file() { "present" } else { "absent" };
            (
                state.to_owned(),
                format!("tray login entry: {state} ({})", path.display()),
            )
        }
        None => (
            "unknown".to_owned(),
            "tray login entry: unknown (XDG_CONFIG_HOME unset; run as the desktop user)".to_owned(),
        ),
    }
}

/// The tray's user systemd unit: `enabled` (unit + default.target.wants link),
/// `installed` (unit without the link) or `not-installed`. Read-only; `XDG_CONFIG_HOME` unset
/// means unknown (we will not guess another user's home).
fn tray_unit_state(xdg_config_home: Option<&Path>) -> (String, String) {
    match xdg_config_home {
        Some(dir) => {
            let unit = dir.join("systemd/user/sv-tray.service");
            let wants = dir.join("systemd/user/default.target.wants/sv-tray.service");
            // TASKS r112 T161: masked = unit symlinked to /dev/null; only a SYMLINK under
            // wants counts as enabled (a plain file there is not systemd's enablement).
            let masked =
                std::fs::read_link(&unit).is_ok_and(|target| target == Path::new("/dev/null"));
            let state = if masked {
                "masked"
            } else if !unit.exists() {
                "not-installed"
            } else if wants.is_symlink() {
                "enabled"
            } else {
                "installed"
            };
            (
                state.to_owned(),
                format!("tray unit: {state} ({})", unit.display()),
            )
        }
        None => (
            "unknown".to_owned(),
            "tray unit: unknown (XDG_CONFIG_HOME unset; run as the desktop user)".to_owned(),
        ),
    }
}

/// Hand every knob back to the firmware, in one idempotent command.
///
/// Five steps, each judged against the executor's own answer: release the fan override,
/// clear the custom PL, select the `cool` curve, write `mode=system`, write `tier=auto`.
/// It never stops a unit and never edits `/etc/sv.conf`.
///
/// Permissions differ per step: the two policy files and the manual-fan marker need no root,
/// but the EC hand-back (steps 1-3) is a WRITE and goes through the same gate as every other
/// write -- root or the `sv` service account (uid 970). A plain `sv-ctl` member gets the
/// policy half and a `Refused` for the EC half.
///
/// TASKS r66 T71: "already released" is only claimed on confirmed evidence
/// (`limits_known`), never from a bare `auto` claim or an unknown PL state.
///
/// The order matters: under `mode=sv` the governor re-asserts its own PL every step, so
/// clearing the PL first would simply be overwritten. `mode=system` is written near the end
/// as the "insurance" step: the governor then goes dormant and releases the fan once more.
///
/// # Errors
/// * `unreachable` when the executor does not answer: with the machine state unknown, **no**
///   policy file is written.
/// * `error` when a step failed. The remaining steps still run and the reasons are already in
///   [`Report::warnings`]; the caller prints the report before surfacing the error.
pub fn restore(config: &GovernorConfig, socket: &Path, dry_run: bool) -> Result<Report, CliError> {
    let mut report = Report::default();
    if dry_run {
        plan_restore(config, &mut report);
        return Ok(report);
    }

    let client = unix_client(socket);
    let Some(reply) = client.send(Request::Status) else {
        return Err(CliError::unreachable(format!(
            "no usable answer from {socket:?} (is sv-hw.service running?)"
        )));
    };
    let Reply::Status {
        fan,
        limits,
        limits_known,
        ..
    } = reply
    else {
        return Err(CliError::error("executor answered with a non-status reply"));
    };

    let mut failures: Vec<String> = Vec::new();

    // 1-2. Fan override + custom PL: ONE hand-back sequence when either half is dirty.
    // `clear_power_limits(Some(Cool))` already releases `_FSL`, re-derives `SEFM`/`SEPL` and
    // re-asserts the cool curve (round 30 S8); the fan half is only sent if it fails.
    //
    // TASKS r66 T71: `limits=None` is NOT the same as "no cap". A freshly restarted executor
    // reports `None` with `limits_known=false` -- it has not written anything yet and cannot
    // see what the EC holds, so an old cap may still be in force. Only a KNOWN none is
    // evidence; the unknown case still hand-backs. A bare `auto` fan claim is the last
    // command's echo (0x79 is write-only), so it cannot prove `_FSL=0` on its own either.
    let fan_auto = fan.starts_with("auto");
    let already = fan_auto && limits.is_none() && limits_known;
    let (fan_released, pl_released);
    if already {
        // TASKS r67 T86: "already" is not "do nothing". `auto:*` is the executor's CLAIM
        // and 0x79 is write-only, so it cannot prove `_FSL=0`; the old branch sent only
        // `Status` and still reported three "already" lines. Send exactly ONE idempotent
        // release (`SetFanProfile` starts with `Fsl(0)`) and let the ACK decide. The known
        // empty PL still needs no clear.
        let outcome = client.apply_profile(Curve::Cool);
        if outcome.ok {
            report.lines.push(
                concat!(
                    "the fan claim says auto; re-sent one release ",
                    "(0x79 is write-only, so the claim is not a read-back)"
                )
                .to_owned(),
            );
            fan_released = true;
        } else {
            fail_step(
                &mut report,
                &mut failures,
                format!(
                    concat!(
                        "the fan release was refused ({}); 0x79 is write-only, so verify ",
                        "via `sv fan-profile`"
                    ),
                    outcome.warnings.join("; ")
                ),
            );
            fan_released = false;
        }
        report
            .lines
            .push("already the firmware owns the PL".to_owned());
        pl_released = true;
    } else {
        if fan_auto {
            report.lines.push(
                "fan claims auto (0x79 is write-only, so that is not a read-back); hand-back attempted"
                    .to_owned(),
            );
        }
        if limits.is_none() && !limits_known {
            report.lines.push(
                "PL state unknown (the executor cannot confirm what the EC holds); hand-back attempted"
                    .to_owned(),
            );
        }
        let handed = hand_back(socket, &mut report);
        fan_released = handed.fan_released;
        pl_released = handed.pl_released;
        if !pl_released {
            // The fan half may have landed while the cap is still in force: the command's
            // name promises a full hand-back, so this is a failed step, not a warning
            // (round 30 S8 keeps the pre-refactor exit code).
            fail_step(
                &mut report,
                &mut failures,
                "custom PL not cleared; the cap stays in force until a profile change or reboot"
                    .to_owned(),
            );
        }
    }

    // H3/TASKS S11: the manual marker is the CLI's claim that a human owns the fan. It may
    // only go once the fan is actually free -- clearing it before a REFUSED release left the
    // human's `_FSL` in place with no marker, and the governor then treated that fan as its
    // own and overwrote it.
    if fan_released {
        match cli::clear_manual_fan(&config.manual_fan_file) {
            Ok(true) => report
                .lines
                .push("cleared the manual fan marker".to_owned()),
            Ok(false) => {}
            Err(err) => report.warnings.push(format!(
                "cannot clear the manual fan marker {}: {err}",
                config.manual_fan_file.display()
            )),
        }
    } else {
        report.warnings.push(format!(
            "kept the manual fan marker {}: the fan is still overridden",
            config.manual_fan_file.display()
        ));
    }

    // 3. Curve: `auto:cool` is the fail-safe baseline already. A hand-back that ran above
    // (or the `already` branch's one release) re-asserted it, so only a still-quiet curve
    // needs an explicit write.
    if already {
        report
            .lines
            .push("the release re-asserted the cool curve".to_owned());
    } else if matches!(curve_of(&fan), Some("cool")) {
        report.lines.push("already the cool curve".to_owned());
    } else if pl_released && !already {
        // The hand-back's `clear_power_limits(Some(Cool))` already re-asserted the curve.
        report
            .lines
            .push(format!("selected the cool curve (was {fan})"));
    } else {
        let outcome = client.apply_profile(Curve::Cool);
        if outcome.ok {
            report
                .lines
                .push(format!("selected the cool curve (was {fan})"));
        } else {
            fail_step(
                &mut report,
                &mut failures,
                format!(
                    "cool curve was not selected ({}); 0x79 is write-only, so verify via \
                     `sv fan-profile`",
                    outcome.warnings.join("; ")
                ),
            );
        }
    }

    // TASKS r114 T178: the policy half is still written when the EC half fails (so the
    // governor can retry the hand-back in `system` mode), but the final error must say so.
    // Count only FAILED policy writes; a refused hand-back leaves the files applied.
    let mut policy_writes_failed = 0usize;

    // 4. Policy mode: hand the fan, PL and EPP back to the firmware / PPD.
    let mode_now =
        sv_core::classify_control(sv_client::paths::read_policy_state(&config.mode_file))
            .effective()
            .name()
            .to_owned();
    if mode_now == "system" {
        report.lines.push("already policy mode=system".to_owned());
    } else {
        let was = mode_now.as_str();
        match cli::write_policy_file(&config.mode_file, "system") {
            Ok(()) => report.lines.push(format!("wrote mode=system (was {was})")),
            Err(err) => {
                policy_writes_failed += 1;
                fail_step(
                    &mut report,
                    &mut failures,
                    format!(
                        "writing the mode file {}: {err}",
                        config.mode_file.display()
                    ),
                );
            }
        }
    }

    // 5. Policy tier: the user-facing preset goes back to the middle.
    let tier_now = sv_core::classify_tier(sv_client::paths::read_policy_state(&config.intent_file))
        .name()
        .map(str::to_owned);
    // Round 33 S3: the neutral default is now `auto` (the governor then picks balanced/
    // performance from the AC load); restoring `balanced` would silently pin a manual tier.
    let tier_is_auto =
        tier_now.as_deref().and_then(|raw| Intent::parse(raw).ok()) == Some(Intent::Auto);
    if tier_is_auto {
        report.lines.push("already tier=auto".to_owned());
    } else {
        let was = tier_now.as_deref().unwrap_or("unset");
        match cli::write_policy_file(&config.intent_file, Intent::Auto.name()) {
            Ok(()) => report.lines.push(format!("wrote tier=auto (was {was})")),
            Err(err) => {
                policy_writes_failed += 1;
                fail_step(
                    &mut report,
                    &mut failures,
                    format!(
                        "writing the intent file {}: {err}",
                        config.intent_file.display()
                    ),
                );
            }
        }
    }

    // 6. Turbo: a user who pinned on/off also gets it back to auto (TASKS r112 T160).
    hand_back_turbo(config, &mut report);

    if failures.is_empty() {
        Ok(report)
    } else {
        let mut message = failures.join("; ");
        // TASKS r114 T178: "failed" alone hid that mode/tier/turbo were already written and
        // that the governor will retry the EC hand-back on its own.
        if !(fan_released && pl_released) {
            let policy_half = if policy_writes_failed == 0 {
                "applied"
            } else {
                "partially applied"
            };
            message.push_str(&format!(
                "; EC half failed; policy half {policy_half} (mode/tier/turbo)"
            ));
        }
        Err(CliError::error(message))
    }
}

/// Step 6 of `sv restore`: write `turbo=auto` (TASKS r112 T160).
///
/// A failure is a WARNING, not a failed step: mode/tier have already been handed back and a
/// read-only turbo file must not make the whole command look broken. The caller keeps the
/// previous exit-code semantics (only mode/tier failures are fatal).
fn hand_back_turbo(config: &GovernorConfig, report: &mut Report) {
    let turbo_now = read_policy_text(&config.turbo_file);
    if turbo_now.as_deref() == Some(sv_core::Turbo::Auto.name()) {
        report.lines.push("already turbo=auto".to_owned());
    } else {
        let was = turbo_now.as_deref().unwrap_or("unset");
        match cli::write_policy_file(&config.turbo_file, sv_core::Turbo::Auto.name()) {
            Ok(()) => report.lines.push(format!("wrote turbo=auto (was {was})")),
            Err(err) => report.warnings.push(format!(
                "writing the turbo file {}: {err}",
                config.turbo_file.display()
            )),
        }
    }
}

/// Remove the published fan source, reporting what happened (TASKS S3c).
///
/// A missing file is the normal case (`sv` already stopped, or a governor that never
/// published); anything else is a warning, because a stale source makes the next `sv status`
/// claim a closed loop that is not running.
fn remove_fan_source(path: &Path, report: &mut Report) {
    match std::fs::remove_file(path) {
        Ok(()) => report
            .lines
            .push(format!("removed the stale fan source {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => report
            .warnings
            .push(format!("cannot remove {}: {err}", path.display())),
    }
}

/// The `--dry-run` plan: no executor connection, no file write.
fn plan_restore(config: &GovernorConfig, report: &mut Report) {
    report
        .lines
        .push("would hand the fan and the custom PL back (clear-power-limits, cool)".to_owned());
    report.lines.push("would select the cool curve".to_owned());
    for (path, value, label) in [
        (&config.mode_file, "system", "policy mode"),
        (&config.intent_file, Intent::Auto.name(), "tier"),
        (&config.turbo_file, sv_core::Turbo::Auto.name(), "turbo"),
    ] {
        if read_policy_text(path).as_deref() == Some(value) {
            report.lines.push(format!("already {label}={value}"));
        } else {
            report.lines.push(format!("would write {label}={value}"));
        }
    }
}

fn fail_step(report: &mut Report, failures: &mut Vec<String>, message: String) {
    report.warnings.push(message.clone());
    failures.push(message);
}

/// The curve named by an `auto:<curve>` claim, when the executor reports one.
fn curve_of(fan: &str) -> Option<&str> {
    fan.strip_prefix("auto:")
}

/// The trimmed text of a policy file, for the `--dry-run` comparison (TASKS D1: this is not
/// a policy DECISION, so it does not need the classifier -- but it is still a read).
fn read_policy_text(path: &Path) -> Option<String> {
    match sv_client::paths::read_policy_state(path) {
        sv_core::PolicyRead::Value(text) => Some(text),
        _ => None,
    }
}

/// What a hand-back actually achieved (the two halves are independent).
#[derive(Clone, Copy, Debug)]
struct HandBack {
    fan_released: bool,
    pl_released: bool,
}

/// Hand the fan and the custom PL back with ONE EC sequence (round 30 S8).
///
/// `clear_power_limits(Some(Cool))` already starts with `Fsl(0)`, re-derives `SEFM`/`SEPL` and
/// re-asserts the cool curve, so a successful call covers both halves. Only when it fails is
/// `set_fan_speed(0)` sent as the fan-half fallback; the PL half then stays pending and is
/// reported (the caller decides whether that is a warning or a failed step).
fn hand_back(socket: &Path, report: &mut Report) -> HandBack {
    let client = unix_client(socket);
    let pl = client.clear_power_limits(Some(Curve::Cool));
    if pl.ok {
        report
            .lines
            .push("handed the fan and the custom PL back to the firmware (cool)".to_owned());
        return HandBack {
            fan_released: true,
            pl_released: true,
        };
    }
    report.warnings.push(format!(
        "hand-back did not land ({}); trying the fan half alone",
        pl.warnings.join("; ")
    ));
    let fan = client.set_fan_speed(0);
    if fan.ok {
        report.lines.push("released the fan override".to_owned());
    } else {
        report.warnings.push(format!(
            "fan release did not land ({}); the ExecStopPost curve is the fallback",
            fan.warnings.join("; ")
        ));
    }
    HandBack {
        fan_released: fan.ok,
        pl_released: false,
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
    // The hint is indented to line up under the error. Build that indent instead of baking a
    // run of spaces into a literal (TASKS r68 T90: the guard greps the file for long runs).
    let hint = if stderr.contains("authentication") || stderr.contains("Access denied") {
        format!("\n{}(this needs root: run it with sudo)", " ".repeat(7))
    } else {
        String::new()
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

    /// A scratch tree that is unique per test *and* per run, plus a drop guard so a failing
    /// assertion does not leave `/tmp/sv-restore-*` behind (TASKS r114 T179).
    struct TempTree(std::path::PathBuf);

    impl TempTree {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "sv-restore-{tag}-{}",
                sv_client::policy::unique_suffix()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every policy path points into `dir`: no test may reach the PRODUCTION files below
    /// `/var/lib/sv` (TASKS r114 T165).
    fn scratch_config(dir: &Path) -> GovernorConfig {
        GovernorConfig {
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            manual_fan_file: dir.join("manual-fan"),
            fan_source_file: dir.join("fan-source"),
            auto_tier_file: dir.join("auto-tier"),
            heartbeat: None,
            ..GovernorConfig::default()
        }
    }

    /// The dry-run plan is five lines (round 30 S8 merged the fan+PL hand-back into one), and
    /// the three policy steps say `already` when the files are already at their defaults.
    #[test]
    fn the_restore_plan_is_five_idempotent_lines() {
        let tree = TempTree::new("plan");
        let config = scratch_config(tree.path());

        let mut report = Report::default();
        plan_restore(&config, &mut report);
        assert_eq!(report.lines.len(), 5);
        assert!(
            report
                .lines
                .iter()
                .all(|line| line.starts_with("would") || line.starts_with("already"))
        );
        assert_eq!(
            report.lines[0],
            "would hand the fan and the custom PL back (clear-power-limits, cool)"
        );
        assert_eq!(report.lines[2], "would write policy mode=system");

        std::fs::write(&config.mode_file, "system\n").expect("mode file");
        std::fs::write(&config.intent_file, "auto\n").expect("intent file");
        std::fs::write(&config.turbo_file, "auto\n").expect("turbo file");
        let mut report = Report::default();
        plan_restore(&config, &mut report);
        assert_eq!(report.lines[2], "already policy mode=system");
        assert_eq!(report.lines[3], "already tier=auto");
        assert_eq!(report.lines[4], "already turbo=auto");
    }

    /// TASKS r114 T165: the plan's turbo half is decided by the scratch file alone -- missing,
    /// `auto` and `on` are the three states a user can actually be in.
    #[test]
    fn the_restore_plan_reads_turbo_three_states() {
        let tree = TempTree::new("turbo-states");
        let config = scratch_config(tree.path());

        let mut report = Report::default();
        plan_restore(&config, &mut report);
        assert_eq!(report.lines[4], "would write turbo=auto");

        std::fs::write(&config.turbo_file, "auto\n").expect("turbo file");
        let mut report = Report::default();
        plan_restore(&config, &mut report);
        assert_eq!(report.lines[4], "already turbo=auto");

        std::fs::write(&config.turbo_file, "on\n").expect("turbo file");
        let mut report = Report::default();
        plan_restore(&config, &mut report);
        assert_eq!(report.lines[4], "would write turbo=auto");
    }

    /// TASKS r112 T160: `sv restore` writes turbo=auto, and a read-only turbo file is a
    /// WARNING that leaves the mode/tier steps alone.
    #[test]
    fn restore_writes_turbo_auto_and_only_warns_when_it_cannot() {
        let tree = TempTree::new("turbo");
        let dir = tree.path();
        let config = scratch_config(dir);

        std::fs::write(&config.turbo_file, "off\n").expect("turbo");
        let mut report = Report::default();
        hand_back_turbo(&config, &mut report);
        assert_eq!(report.lines, vec!["wrote turbo=auto (was off)"]);
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).unwrap(),
            "auto\n"
        );

        let mut report = Report::default();
        hand_back_turbo(&config, &mut report);
        assert_eq!(report.lines, vec!["already turbo=auto"]);

        // A directory cannot be written as a file: the reason becomes a warning, not a failure.
        let bad = dir.join("turbo-dir");
        std::fs::create_dir_all(&bad).expect("dir");
        let config = GovernorConfig {
            turbo_file: bad,
            ..scratch_config(dir)
        };
        let mut report = Report::default();
        hand_back_turbo(&config, &mut report);
        assert!(report.lines.is_empty(), "{:?}", report.lines);
        assert_eq!(report.warnings.len(), 1);
        assert!(
            report.warnings[0].contains("writing the turbo file"),
            "{:?}",
            report.warnings
        );
        // TempTree's Drop removes the tree; no manual cleanup here (TASKS r114 T179).
    }

    /// The tray entry is read-only and never borrowed from root's `$HOME`.
    #[test]
    fn tray_login_state_is_read_only_and_never_guesses() {
        let dir = std::env::temp_dir().join(format!("sv-tray-login-{}", std::process::id()));
        let autostart = dir.join("autostart");
        std::fs::create_dir_all(&autostart).expect("temp dir");

        let (state, line) = tray_login_state(Some(&dir));
        assert_eq!(state, "absent");
        assert!(line.starts_with("tray login entry: absent ("));
        assert!(line.contains("sv-tray.desktop"), "{line}");

        std::fs::write(autostart.join("sv-tray.desktop"), "[Desktop Entry]\n").expect("entry");
        assert_eq!(tray_login_state(Some(&dir)).0, "present");

        let (state, line) = tray_login_state(None);
        assert_eq!(state, "unknown");
        assert!(line.contains("XDG_CONFIG_HOME unset"), "{line}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r110 T157: the tray's real login mechanism is the USER SYSTEMD UNIT, not the
    /// XDG `.desktop` legacy entry.
    #[test]
    fn tray_unit_state_reads_the_user_unit_and_its_wants_link() {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let user = dir.join("systemd/user");
        std::fs::create_dir_all(&user).expect("temp dir");
        assert_eq!(tray_unit_state(Some(&dir)).0, "not-installed");

        let unit = user.join("sv-tray.service");
        std::fs::write(&unit, "[Unit]\n").expect("unit");
        assert_eq!(tray_unit_state(Some(&dir)).0, "installed");

        std::fs::create_dir_all(user.join("default.target.wants")).expect("wants");
        // A plain FILE under wants is not systemd's enablement (TASKS r112 T161).
        std::fs::write(user.join("default.target.wants/sv-tray.service"), "").expect("file");
        assert_eq!(tray_unit_state(Some(&dir)).0, "installed");
        std::fs::remove_file(user.join("default.target.wants/sv-tray.service")).expect("rm");
        std::os::unix::fs::symlink(&unit, user.join("default.target.wants/sv-tray.service"))
            .expect("link");
        let (state, line) = tray_unit_state(Some(&dir));
        assert_eq!(state, "enabled");
        assert!(line.starts_with("tray unit: enabled ("), "{line}");

        // masked: the unit itself is a symlink to /dev/null.
        std::fs::remove_file(&unit).expect("rm unit");
        std::os::unix::fs::symlink("/dev/null", &unit).expect("mask");
        let (state, line) = tray_unit_state(Some(&dir));
        assert_eq!(state, "masked");
        assert!(line.starts_with("tray unit: masked ("), "{line}");

        let (state, line) = tray_unit_state(None);
        assert_eq!(state, "unknown");
        assert!(line.contains("XDG_CONFIG_HOME unset"), "{line}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn position(units: &[&str], unit: &str) -> usize {
        units
            .iter()
            .position(|candidate| *candidate == unit)
            .unwrap_or_else(|| panic!("{unit} is missing"))
    }

    /// The named stop groups, `sv.service` and `sv-hw.service` must assemble exactly
    /// `STOP_UNITS`, in the documented order. Without this, adding a unit to one list and not
    /// the other would silently change what `sv off` stops (the old code used slice indices).
    #[test]
    fn the_stop_groups_are_exactly_stop_units() {
        let assembled: Vec<&str> = STOP_SENTINEL
            .iter()
            .copied()
            .chain(["sv.service"])
            .chain(STOP_TRIGGERS.iter().copied())
            .chain(["sv-hw.service"])
            .collect();
        assert_eq!(assembled, STOP_UNITS);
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

    /// A stop can catch a timer-triggered oneshot inside its start job; systemd then parks
    /// it in `failed` (result=signal), and the strict `inactive` check would call the stack
    /// half-stopped although nothing is running (seen live 2026-11-10 r33 S6). `sv off` must
    /// therefore clear the failed state of exactly the units it stopped, after the last stop.
    #[test]
    fn the_stop_plan_clears_failed_state_after_the_last_stop() {
        let report = stop(
            &GovernorConfig::default(),
            Path::new("/run/sv/control.sock"),
            true,
        )
        .expect("dry-run plan");
        let last_stop = report
            .lines
            .iter()
            .rposition(|line| line == "would run: systemctl stop sv-hw.service")
            .expect("the executor stop is in the plan");
        let reset = report
            .lines
            .iter()
            .position(|line| line.starts_with("would run: systemctl reset-failed"))
            .expect("the plan clears the failed state");
        assert!(
            reset > last_stop,
            "reset-failed must come after every stop: {:?}",
            report.lines
        );
        let line = &report.lines[reset];
        for unit in STOP_UNITS {
            assert!(line.contains(unit), "{unit} missing from {line}");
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

    /// TASKS S3c: `sv off` must remove the CONFIGURED fan source. The old code used the
    /// default constant, so a custom `fan_source_file` was never cleaned up.
    #[test]
    fn stopping_removes_the_configured_fan_source() {
        let dir = std::env::temp_dir().join(format!(
            "sv-off-source-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("custom-fan-source");
        std::fs::write(&path, "source=ec\nboottime=1\nboot_id=x\n").expect("write source");

        let mut report = Report::default();
        remove_fan_source(&path, &mut report);
        assert!(!path.exists(), "the configured file is gone");
        assert!(
            report
                .lines
                .iter()
                .any(|line| line.contains("custom-fan-source"))
        );

        // A missing file is the normal case and must stay silent.
        let mut quiet = Report::default();
        remove_fan_source(&path, &mut quiet);
        assert!(quiet.lines.is_empty());
        assert!(quiet.warnings.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }
}
