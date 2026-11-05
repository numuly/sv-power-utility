//! The command table behind `sv --help` and the CLI argument parser.
//!
//! One table drives **both** dispatch and help: a command cannot exist in the binary
//! without appearing in the help, and the help cannot advertise a command that the
//! dispatcher does not handle. The old help was a hand-written string next to a hand-written
//! `match`; it had already drifted (`ctl`, `reset` and `resume` were runnable but undocumented),
//! which is exactly what this module makes impossible.
//!
//! Exit codes are a contract for scripts and agents (`main` maps [`CliError`]):
//!
//! | code | meaning |
//! |------|---------|
//! | 0 | success |
//! | 1 | runtime failure (I/O, systemd, write refused by the OS) |
//! | 2 | usage: unknown command, bad argument, invalid value |
//! | 3 | the executor gave no usable answer (not running, wrong socket) |
//! | 4 | the executor refused the request on policy grounds |
//!
//! `Refused` is deliberately distinct from unreachable: one means "I understood you and
//! said no", the other means "nobody answered". A script that cannot tell them apart will
//! retry the wrong one.

use crate::config::{GovernorConfig, Mode};
use sv_core::{Curve, PowerLimits, Spp};
use sv_ipc::typed::{FanSpeed, Request};

/// Success.
pub const EXIT_OK: u8 = 0;
/// Runtime failure: I/O, systemd, or a file the CLI could not write.
pub const EXIT_ERROR: u8 = 1;
/// The invocation itself was wrong.
pub const EXIT_USAGE: u8 = 2;
/// No usable answer from the executor (not running, stale socket, undecodable reply).
pub const EXIT_UNREACHABLE: u8 = 3;
/// The executor understood the request and refused it.
pub const EXIT_REFUSED: u8 = 4;

/// A CLI failure that knows which exit code it deserves.
#[derive(Debug)]
pub struct CliError {
    code: u8,
    message: String,
}

impl CliError {
    /// A usage error: the caller can fix it by typing something else.
    #[must_use]
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_USAGE,
            message: message.into(),
        }
    }

    /// A runtime failure (I/O, systemd, a refused file write).
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_ERROR,
            message: message.into(),
        }
    }

    /// The executor did not answer.
    #[must_use]
    pub fn unreachable(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_UNREACHABLE,
            message: message.into(),
        }
    }

    /// The executor answered `Refused`.
    #[must_use]
    pub fn refused(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_REFUSED,
            message: message.into(),
        }
    }

    /// The process exit code this failure maps to.
    #[must_use]
    pub const fn code(&self) -> u8 {
        self.code
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// Anything else that went wrong is a plain runtime failure (code 1), never a usage error:
/// a broken pipe must not look like a typo.
impl From<anyhow::Error> for CliError {
    fn from(err: anyhow::Error) -> Self {
        Self::error(format!("{err:#}"))
    }
}

impl From<std::io::Error> for CliError {
    fn from(err: std::io::Error) -> Self {
        Self::error(err.to_string())
    }
}

impl From<serde_json::Error> for CliError {
    fn from(err: serde_json::Error) -> Self {
        Self::error(err.to_string())
    }
}

/// What the dispatcher does for a [`Command`].
///
/// The variants are exhaustive: `main` matches on them, so adding one here forces a handler.
#[derive(Debug)]
pub enum Action {
    /// Run the governor in the foreground.
    Daemon,
    /// Send one typed request to the executor.
    Request(fn(&[String]) -> Result<Request, CliError>),
    /// Read-only EC telemetry, printed as the bare `EcState` (not a reply envelope).
    Sensors,
    /// Read or write the user tier (policy intent, not a hardware write).
    Intent,
    /// Read or write the control mode (policy intent, not a hardware write).
    Mode,
    /// Stop the governor and the executor for this boot.
    Stop,
    /// Start them again.
    Start,
    /// Enable, disable or report the boot-time autostart set.
    Autostart,
    /// `sv help [command]`.
    Help,
    /// `sv version`.
    Version,
}

/// One row of the command table. `args` is appended to the name in help; keep it short.
#[derive(Debug)]
pub struct Command {
    pub name: &'static str,
    pub args: &'static str,
    pub summary: &'static str,
    /// Extra prose for `sv help <command>`; empty when the summary says it all.
    pub notes: &'static str,
    pub action: Action,
    /// Aliases and internal verbs stay runnable but out of the main listing.
    pub hidden: bool,
}

/// The single source of truth for the CLI surface.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "status",
        args: "",
        summary: "show the executor's status (mode, fan, limits, power)",
        notes: "This is the executor's view. Temperatures and AML state live in `sv sensors`.",
        action: Action::Request(status_request),
        hidden: false,
    },
    Command {
        name: "sensors",
        args: "",
        summary: "read-only EC telemetry (temperatures + AML state)",
        notes: "Reads EC50 temperature registers and the AML state variables through the \
                executor. `null` means the register reported invalid; it is never a guess.",
        action: Action::Sensors,
        hidden: false,
    },
    Command {
        name: "pl",
        args: "<3-20> | --reset | --clear",
        summary: "set, re-apply or clear the custom power limits (watts)",
        notes: "`<3-20>` sets PL1 and PL2 together. `--reset` re-applies the system power \
                profile, so the firmware re-derives its own limits -- it does NOT drop a \
                custom cap (a re-assert follows the derive). `--clear` is the undo: it hands \
                `0xCA/0xCB` back to the firmware and leaves the loop running. With \
                `pl_per_tier` enabled (the production default) the governor re-asserts its \
                own envelope every step, so a manual cap is transient until the governor stops.",
        action: Action::Request(pl_request),
        hidden: false,
    },
    Command {
        name: "fan-profile",
        args: "<quiet|cool>",
        summary: "select a firmware fan curve",
        notes: "`cool` is the fail-safe baseline. The governor re-asserts its own curve every \
                tick while it owns the fan.",
        action: Action::Request(fan_profile_request),
        hidden: false,
    },
    Command {
        name: "fan-speed",
        args: "<0-100>",
        summary: "override the fan speed; 0 releases it back to the curve",
        notes: "A non-zero value makes the EC ignore the firmware curve until it is released.",
        action: Action::Request(fan_speed_request),
        hidden: false,
    },
    Command {
        name: "power-modes",
        args: "",
        summary: "list the executor's power modes",
        notes: "",
        action: Action::Request(power_modes_request),
        hidden: false,
    },
    Command {
        name: "fan-profiles",
        args: "",
        summary: "list the firmware fan curves",
        notes: "",
        action: Action::Request(fan_profiles_request),
        hidden: false,
    },
    Command {
        name: "reset",
        args: "",
        summary: "re-apply the current system power profile",
        notes: "",
        action: Action::Request(reset_request),
        hidden: false,
    },
    Command {
        name: "resume",
        args: "",
        summary: "re-apply the current profile after a resume",
        notes: "",
        action: Action::Request(resume_request),
        hidden: false,
    },
    Command {
        name: "intent",
        args: "[power-saver|balanced|performance]",
        summary: "read or set the user tier (policy preset)",
        notes: "Writes the intent file the governor reads; it never writes hardware. With no \
                argument it prints what is recorded.",
        action: Action::Intent,
        hidden: false,
    },
    Command {
        name: "mode",
        args: "[system|sv]",
        summary: "read or set the control mode (firmware or closed loop)",
        notes: "`system` hands the fan, PL and EPP back to the firmware / PPD; `sv` runs the \
                closed loop. With no argument it prints what is recorded.",
        action: Action::Mode,
        hidden: false,
    },
    Command {
        name: "off",
        args: "",
        summary: "stop the governor and the executor for this boot",
        notes: "Releases the fan and the custom PL, stops the sentinel first (it restarts a \
                dead executor), then the governor and the executor, then the timers. \
                Autostart is NOT touched: the next boot starts again unless `sv autostart \
                off` was set.",
        action: Action::Stop,
        hidden: false,
    },
    Command {
        name: "on",
        args: "",
        summary: "start the governor and the executor again",
        notes: "Starts the executor before the governor, then the timers. Equivalent to \
                `systemctl start` for the five units, in the order that avoids a second EC \
                writer and a fight with the sentinel.",
        action: Action::Start,
        hidden: false,
    },
    Command {
        name: "autostart",
        args: "[on|off|status]",
        summary: "manage the boot-time autostart set (all five units)",
        notes: "`status` (the default) prints enabled/disabled for every unit. `on`/`off` \
                enable or disable the whole set together: half a set is worse than none. \
                The tray's own login entry is separate (`sv-tray autostart`).",
        action: Action::Autostart,
        hidden: false,
    },
    Command {
        name: "help",
        args: "[command]",
        summary: "show this help, or the help for one command",
        notes: "",
        action: Action::Help,
        hidden: false,
    },
    Command {
        name: "version",
        args: "",
        summary: "print the version",
        notes: "",
        action: Action::Version,
        hidden: false,
    },
    // The foreground daemon. `sv` with no command does the same; the explicit verb exists
    // because the unit file and the docs spell it out.
    Command {
        name: "daemon",
        args: "",
        summary: "run the governor in the foreground (systemd runs this)",
        notes: "",
        action: Action::Daemon,
        hidden: false,
    },
    Command {
        name: "run",
        args: "",
        summary: "alias of `daemon`",
        notes: "",
        action: Action::Daemon,
        hidden: true,
    },
];

/// The help for one command, or the whole listing when `name` is `None`.
///
/// # Errors
/// Returns a usage error for an unknown command name.
pub fn help_for(name: Option<&str>) -> Result<String, CliError> {
    match name {
        None => Ok(full_help()),
        Some(name) => {
            let command =
                find(name).ok_or_else(|| CliError::usage(format!("unknown command {name:?}")))?;
            Ok(command_help(command))
        }
    }
}

/// Find a command by its exact name.
#[must_use]
pub fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.name == name)
}

/// The options section is independent of the command table: these are the daemon/global
/// flags, parsed anywhere on the line (`sv status --socket X` must keep working).
const OPTIONS: &str = "    --config PATH    INI file to read (default /etc/sv.conf)
    --socket PATH    control socket (default: [governor] socket, else /run/sv/control.sock)
    --heartbeat PATH touch PATH every tick for the thermal sentinel
    --dry-run        decide but never write registers (alias: --shadow)
    --once           run a single tick then exit
    --max-ticks N    stop after N ticks";

fn full_help() -> String {
    let mut out = String::new();
    out.push_str("sv ");
    out.push_str(env!("CARGO_PKG_VERSION"));
    out.push_str(" — temperature-driven fan quiet/cool governor (CF-SV1)\n\n");
    out.push_str("USAGE\n");
    out.push_str("    sv [OPTIONS]        run the governor in the foreground\n");
    out.push_str("    sv <COMMAND> [ARGS] talk to the executor, or manage the service\n\n");
    out.push_str("OPTIONS\n");
    out.push_str(OPTIONS);
    out.push_str("\n\nCOMMANDS\n");
    // Keep the two-column layout when it fits; a long invocation goes on its own line so the
    // summary is never pushed off the right edge.
    let width = COMMANDS
        .iter()
        .filter(|command| !command.hidden)
        .map(|command| {
            command.name.len() + command.args.len() + usize::from(!command.args.is_empty())
        })
        .max()
        .unwrap_or(0)
        .min(30)
        + 2;
    for command in COMMANDS.iter().filter(|command| !command.hidden) {
        let invocation = if command.args.is_empty() {
            command.name.to_owned()
        } else {
            format!("{} {}", command.name, command.args)
        };
        if invocation.len() + 2 > width {
            out.push_str(&format!("    {invocation}\n        {}\n", command.summary));
        } else {
            out.push_str(&format!(
                "    {invocation:<width$}{}\n",
                command.summary,
                width = width
            ));
        }
    }
    out.push_str(
        "\nEXIT CODES\n\
         \x20   0 ok   1 error   2 usage   3 executor unreachable   4 refused\n\n\
         `sv ctl <command>` is a legacy alias of `sv <command>`.\n\
         `sv help <command>` explains one command.\n",
    );
    out
}

fn command_help(command: &Command) -> String {
    let invocation = if command.args.is_empty() {
        command.name.to_owned()
    } else {
        format!("{} {}", command.name, command.args)
    };
    let mut out = format!("{invocation}\n\n    {}\n", command.summary);
    if !command.notes.is_empty() {
        out.push_str("\nNOTES\n");
        for line in wrap(command.notes, 76) {
            out.push_str("    ");
            out.push_str(&line);
            out.push('\n');
        }
    }
    out.push_str("\n    sv help            list every command\n");
    out
}

/// Wrap prose at `width` columns without splitting words.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if !current.is_empty() && current.len() + 1 + word.len() > width {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

// ---------------------------------------------------------------------------
// Request builders. Each one validates its own arguments; a bad invocation is a
// usage error and never reaches the executor.
// ---------------------------------------------------------------------------

fn no_args(args: &[String], what: &str) -> Result<(), CliError> {
    match args {
        [] => Ok(()),
        [extra, ..] => Err(CliError::usage(format!(
            "{what} takes no arguments (got {extra:?})"
        ))),
    }
}

fn status_request(args: &[String]) -> Result<Request, CliError> {
    no_args(args, "status")?;
    Ok(Request::Status)
}

fn pl_request(args: &[String]) -> Result<Request, CliError> {
    match args {
        [flag] if flag == "--reset" => Ok(Request::Reset),
        [flag] if flag == "--clear" => Ok(Request::ClearPowerLimits),
        [raw] if !raw.starts_with('-') => {
            let watts: u8 = raw.parse().map_err(|_| {
                CliError::usage(format!("pl wattage must be an integer, got {raw:?}"))
            })?;
            // Refuse here as well as at the executor, so an out-of-range request never even
            // reaches the privileged side.
            let limits =
                PowerLimits::new(watts, watts).map_err(|err| CliError::usage(err.to_string()))?;
            Ok(Request::SetPowerLimits {
                pl1: limits.pl1(),
                pl2: limits.pl2(),
            })
        }
        _ => Err(CliError::usage(
            "pl needs a wattage (3-20), --reset or --clear",
        )),
    }
}

fn fan_profile_request(args: &[String]) -> Result<Request, CliError> {
    let [value] = args else {
        return Err(CliError::usage("fan-profile needs quiet|cool"));
    };
    let name = match value.as_str() {
        "quiet" => Curve::Quiet,
        "cool" => Curve::Cool,
        other => {
            return Err(CliError::usage(format!(
                "unknown fan profile {other:?} (expected quiet|cool)"
            )))
        }
    };
    Ok(Request::SetFanProfile { name })
}

fn fan_speed_request(args: &[String]) -> Result<Request, CliError> {
    let [raw] = args else {
        return Err(CliError::usage("fan-speed needs 0-100"));
    };
    let value: u8 = raw
        .parse()
        .map_err(|_| CliError::usage(format!("fan-speed must be 0-100, got {raw:?}")))?;
    // `FanSpeed` is the contract's own validated type: an out-of-range value cannot be
    // represented, so the bound is structural rather than a check here.
    let value = FanSpeed::try_from(value).map_err(|err| CliError::usage(err.to_string()))?;
    Ok(Request::SetFanSpeed { value })
}

fn power_modes_request(args: &[String]) -> Result<Request, CliError> {
    no_args(args, "power-modes")?;
    Ok(Request::PowerModes)
}

fn fan_profiles_request(args: &[String]) -> Result<Request, CliError> {
    no_args(args, "fan-profiles")?;
    Ok(Request::FanProfiles)
}

fn reset_request(args: &[String]) -> Result<Request, CliError> {
    no_args(args, "reset")?;
    Ok(Request::Reset)
}

fn resume_request(args: &[String]) -> Result<Request, CliError> {
    no_args(args, "resume")?;
    Ok(Request::Resume)
}

// ---------------------------------------------------------------------------
// Local commands: they read or write one policy file, never hardware.
// ---------------------------------------------------------------------------

/// Read or set the control mode (TASKS A).
///
/// # Errors
/// Usage error for a bad value; I/O error when the mode file cannot be written.
pub fn mode(config: &GovernorConfig, args: &[String]) -> Result<String, CliError> {
    match args {
        [] => {
            let mode = std::fs::read_to_string(&config.mode_file)
                .ok()
                .and_then(|raw| Mode::parse(&raw))
                .unwrap_or_default(); // nothing recorded = the default (system)
            Ok(mode.name().to_owned())
        }
        [name] => {
            let mode = Mode::parse(name)
                .ok_or_else(|| CliError::usage(format!("mode must be system|sv, got {name:?}")))?;
            write_policy_file(&config.mode_file, mode.name()).map_err(|err| {
                CliError::error(format!(
                    "writing the mode file {}: {err}",
                    config.mode_file.display()
                ))
            })?;
            Ok(mode.name().to_owned())
        }
        _ => Err(CliError::usage("mode takes at most one value: system|sv")),
    }
}

/// Read or set the user's tier (TASKS T3).
///
/// # Errors
/// Usage error for a bad tier; I/O error when the intent file cannot be written.
pub fn intent(config: &GovernorConfig, args: &[String]) -> Result<String, CliError> {
    match args {
        [] => {
            let tier = std::fs::read_to_string(&config.intent_file)
                .ok()
                .and_then(|raw| Spp::parse(raw.trim()).ok())
                .unwrap_or(Spp::Balanced); // nothing recorded = the governor's own default
            Ok(tier.official_name().to_owned())
        }
        [tier] => {
            let parsed = Spp::parse(tier).map_err(CliError::usage)?;
            write_policy_file(&config.intent_file, parsed.name()).map_err(|err| {
                CliError::error(format!(
                    "writing the intent file {}: {err}",
                    config.intent_file.display()
                ))
            })?;
            Ok(parsed.official_name().to_owned())
        }
        _ => Err(CliError::usage(
            "intent takes at most one tier: power-saver|balanced|performance",
        )),
    }
}

/// Write a policy file via a temp file + rename (TASKS T3).
///
/// The intent file may be owned by root (the soak driver maintains it), so an in-place write
/// needs write permission the desktop user does not have -- the trap that made the tray
/// buttons dead. The DIRECTORY is group-writable (sv-ctl), so writing our own temp file
/// there and renaming over the target needs only directory write, and the rename is atomic
/// for the governor reading it.
fn write_policy_file(path: &std::path::Path, value: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let tmp = dir.join(format!(".sv.{}.tmp", std::process::id()));
    let result =
        std::fs::write(&tmp, format!("{value}\n")).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn every_command_name_is_unique() {
        let mut seen = HashSet::new();
        for command in COMMANDS {
            assert!(seen.insert(command.name), "duplicate {}", command.name);
        }
    }

    /// The table is the only source of help, so a command that is runnable is documented.
    #[test]
    fn the_help_lists_every_visible_command() {
        let help = full_help();
        let lines: Vec<&str> = help.lines().map(str::trim_start).collect();
        for command in COMMANDS.iter().filter(|command| !command.hidden) {
            let invocation = if command.args.is_empty() {
                command.name.to_owned()
            } else {
                format!("{} {}", command.name, command.args)
            };
            // Match a whole command line, not a substring: "on" must not be satisfied by
            // "control" appearing somewhere else in the page.
            assert!(
                lines
                    .iter()
                    .any(|line| *line == invocation || line.starts_with(&format!("{invocation} "))),
                "{} is missing from the help",
                command.name
            );
        }
        assert!(help.contains("3 executor unreachable"));
        assert!(help.contains("4 refused"));
    }

    /// Every `Action` variant has at least one row. If a variant is added without a row this
    /// fails to compile or fails here, instead of producing a command nobody can reach.
    #[test]
    fn every_action_has_a_row() {
        fn has(action: fn(&Action) -> bool) -> bool {
            COMMANDS.iter().any(|command| action(&command.action))
        }
        assert!(has(|action| matches!(action, Action::Daemon)));
        assert!(has(|action| matches!(action, Action::Request(_))));
        assert!(has(|action| matches!(action, Action::Sensors)));
        assert!(has(|action| matches!(action, Action::Intent)));
        assert!(has(|action| matches!(action, Action::Mode)));
        assert!(has(|action| matches!(action, Action::Stop)));
        assert!(has(|action| matches!(action, Action::Start)));
        assert!(has(|action| matches!(action, Action::Autostart)));
        assert!(has(|action| matches!(action, Action::Help)));
        assert!(has(|action| matches!(action, Action::Version)));
    }

    #[test]
    fn help_for_an_unknown_command_is_a_usage_error() {
        let err = help_for(Some("nope")).unwrap_err();
        assert_eq!(err.code(), EXIT_USAGE);
        assert!(err.to_string().contains("unknown command"));
    }

    #[test]
    fn pl_accepts_a_wattage_and_both_undo_forms() {
        assert_eq!(
            pl_request(&args(&["10"])).unwrap(),
            Request::SetPowerLimits { pl1: 10, pl2: 10 }
        );
        assert_eq!(pl_request(&args(&["--reset"])).unwrap(), Request::Reset);
        assert_eq!(
            pl_request(&args(&["--clear"])).unwrap(),
            Request::ClearPowerLimits
        );
    }

    #[test]
    fn pl_rejects_out_of_range_and_ambiguous_input() {
        for bad in ["2", "21", "-5", "abc"] {
            let err = pl_request(&args(&[bad])).unwrap_err();
            assert_eq!(err.code(), EXIT_USAGE, "{bad} must be a usage error");
        }
        assert_eq!(pl_request(&[]).unwrap_err().code(), EXIT_USAGE);
        assert_eq!(
            pl_request(&args(&["--wat"])).unwrap_err().code(),
            EXIT_USAGE
        );
    }

    #[test]
    fn fan_commands_validate_their_arguments() {
        assert_eq!(
            fan_profile_request(&args(&["quiet"])).unwrap(),
            Request::SetFanProfile { name: Curve::Quiet }
        );
        assert_eq!(
            fan_profile_request(&args(&["cool"])).unwrap(),
            Request::SetFanProfile { name: Curve::Cool }
        );
        assert_eq!(
            fan_profile_request(&args(&["loud"])).unwrap_err().code(),
            EXIT_USAGE
        );

        let speed = fan_speed_request(&args(&["0"])).unwrap();
        assert_eq!(
            speed,
            Request::SetFanSpeed {
                value: FanSpeed::try_from(0).unwrap()
            }
        );
        assert_eq!(
            fan_speed_request(&args(&["101"])).unwrap_err().code(),
            EXIT_USAGE
        );
        assert_eq!(fan_speed_request(&[]).unwrap_err().code(), EXIT_USAGE);
    }

    #[test]
    fn read_only_commands_refuse_surplus_arguments() {
        // Silently ignoring a typo (`sv status foo`) would hide it from an agent.
        for build in [
            status_request as fn(&[String]) -> Result<Request, CliError>,
            power_modes_request,
            fan_profiles_request,
            reset_request,
            resume_request,
        ] {
            assert_eq!(build(&args(&["extra"])).unwrap_err().code(), EXIT_USAGE);
        }
    }

    #[test]
    fn wrapping_never_splits_a_word() {
        let lines = wrap("alpha beta gamma delta", 11);
        assert_eq!(lines, vec!["alpha beta", "gamma delta"]);
        assert!(lines.iter().all(|line| line.len() <= 11));
    }
}
