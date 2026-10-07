//! `nagi` — governor daemon plus a thin CLI (DESIGN.md §4.7).
//!
//! * no subcommand (or `daemon`/`run`): run the governor.
//! * `status`, `fan-profile`, `fan-speed`, `power-modes`, `fan-profiles`,
//!   `ctl ...`: proxy one command to the existing socket and print the reply.

use anyhow::{Context, Result};
use nagi::client::unix_client;
use nagi::config::GovernorConfig;
use nagi::daemon::DaemonError;
use nagi::{init_logging, replay, run, StderrJournal, SysfsTemps, SystemClock};
use nagi_core::{Curve, PowerLimits};
use nagi_ipc::typed::{FanSpeed, Reply, Request};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
nagi — temperature-driven fan quiet/cool governor (CF-SV1)

USAGE:
    nagi [daemon] [OPTIONS]     run the governor
    nagi <COMMAND> [ARGS]       talk to the executor over the control socket

DAEMON OPTIONS:
    --config PATH    INI file to read (default: /etc/panafanpwrd.conf)
    --socket PATH    control socket (default: /run/panafanpwr.sock)
    --heartbeat PATH touch PATH every tick for the thermal sentinel
    --dry-run        shadow mode: decide but never write registers
    --shadow        alias of --dry-run
    --once          run a single tick then exit
    --max-ticks N   stop after N ticks

COMMANDS:
    status                       show executor status
    sensors                      read-only EC telemetry (EC50 temps + AML state)
    pl <3-20>                    set custom power limits (both PL1 and PL2), watts
    pl --reset                   re-apply the system power profile (firmware limits)
    fan-profile <quiet|cool>     select a firmware fan curve
    fan-speed <0-100>            override fan speed (0 releases to auto)
    power-modes                  list available power modes
    fan-profiles                 list available fan profiles
    replay --samples FILE        replay a shadow-soak sample stream (offline)
    version                      print version
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("nagi: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn dispatch(args: &[String]) -> Result<ExitCode> {
    // Split off daemon options from the subcommand.
    let mut config = GovernorConfig::default();
    let mut once = false;
    let mut socket_override: Option<PathBuf> = None;
    let mut heartbeat: Option<PathBuf> = None;
    let mut idx = 0;
    let mut subcommand: Option<String> = None;
    while idx < args.len() {
        let arg = &args[idx];
        match arg.as_str() {
            "daemon" | "run" => {
                subcommand = None;
                idx += 1;
            }
            "--config" => {
                idx += 1;
                let path = args.get(idx).context("--config needs a path")?;
                config = GovernorConfig::load(&PathBuf::from(path));
                idx += 1;
            }
            "--socket" => {
                idx += 1;
                socket_override = Some(PathBuf::from(
                    args.get(idx).context("--socket needs a path")?,
                ));
                idx += 1;
            }
            "--heartbeat" => {
                idx += 1;
                heartbeat = Some(PathBuf::from(
                    args.get(idx).context("--heartbeat needs a path")?,
                ));
                idx += 1;
            }
            "--dry-run" | "--shadow" => {
                config.dry_run = true;
                idx += 1;
            }
            "--once" => {
                once = true;
                idx += 1;
            }
            "--max-ticks" => {
                idx += 1;
                let n = args.get(idx).context("--max-ticks needs a number")?;
                config.max_ticks = Some(n.parse().context("--max-ticks must be an integer")?);
                idx += 1;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            "-V" | "--version" | "version" => {
                println!("nagi {}", env!("CARGO_PKG_VERSION"));
                return Ok(ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                anyhow::bail!("unknown option {other:?}\n\n{USAGE}");
            }
            other => {
                subcommand = Some(other.to_owned());
                idx += 1;
                break;
            }
        }
    }

    if let Some(cmd) = subcommand {
        let extra = &args[idx..];
        if cmd == "replay" {
            return replay_cmd(extra, &config);
        }
        return cli(&cmd, extra, socket_override, config.socket);
    }

    config.apply_cli(false, socket_override, heartbeat, once);
    init_logging();
    // Surface parse problems (typos keep their default) and refuse to start on
    // semantic mistakes that could cause a write storm (DESIGN.md §4.6).
    for warning in &config.warnings {
        eprintln!("nagi: warn: {warning}");
    }
    if let Err(errors) = config.validate() {
        for error in &errors {
            eprintln!("nagi: FATAL: invalid configuration: {error}");
        }
        anyhow::bail!("refusing to start with an invalid [governor] configuration");
    }
    let client = unix_client(&config.socket);
    match run(
        SystemClock::new(),
        SysfsTemps,
        client,
        StderrJournal::new(),
        config,
    ) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(DaemonError::Protocol(_)) => Ok(ExitCode::from(3)),
    }
}

fn cli(
    cmd: &str,
    extra: &[String],
    socket_override: Option<PathBuf>,
    config_socket: PathBuf,
) -> Result<ExitCode> {
    let socket = socket_override.unwrap_or(config_socket);
    let client = unix_client(&socket);
    if cmd == "sensors" {
        return sensors_cmd(&client);
    }
    let command = match cmd {
        "ctl" => {
            let (name, rest) = extra.split_first().context("ctl needs a command")?;
            build_command(name, rest)?
        }
        other => build_command(other, extra)?,
    };
    let response = client
        .send(command)
        .with_context(|| format!("no response from {socket:?} (is the executor running?)"))?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(match response {
        // A refusal is the only "not ok": everything else is an answer, including the
        // shadow reply (which means "decided but deliberately not written").
        Reply::Refused { .. } => ExitCode::from(1),
        _ => ExitCode::SUCCESS,
    })
}

fn build_command(name: &str, rest: &[String]) -> Result<Request> {
    Ok(match name {
        "status" => Request::Status,
        "pl" => {
            let raw = rest
                .first()
                .context("pl needs a wattage (3-20) or --reset")?;
            if raw == "--reset" {
                // Reset is not a PL-specific command: re-applying the system power
                // profile makes the firmware re-derive PL1/PL2 from its own table
                // (REPL), which is exactly the undo we want.
                Request::Reset
            } else {
                let watts: u8 = raw.parse().context("pl wattage must be an integer 3-20")?;
                // Refuse here as well as at the executor, so an out-of-range
                // request never even reaches the privileged side.
                let limits = PowerLimits::new(watts, watts)?;
                Request::SetPowerLimits {
                    pl1: limits.pl1(),
                    pl2: limits.pl2(),
                }
            }
        }
        "fan-profile" => {
            let value = rest.first().context("fan-profile needs quiet|cool")?;
            Request::SetFanProfile {
                name: parse_curve(value)?,
            }
        }
        "fan-speed" => {
            let raw: u8 = rest
                .first()
                .context("fan-speed needs 0-100")?
                .parse()
                .context("fan-speed must be 0-100")?;
            // `FanSpeed` is the contract's own validated type: an out-of-range value cannot
            // be represented, so the bound is structural rather than a check here.
            Request::SetFanSpeed {
                value: FanSpeed::try_from(raw).context("fan-speed must be 0-100")?,
            }
        }
        "power-modes" => Request::PowerModes,
        "fan-profiles" => Request::FanProfiles,
        "reset" => Request::Reset,
        "resume" => Request::Resume,
        other => anyhow::bail!("unknown command {other:?}\n\n{USAGE}"),
    })
}

/// `nagi sensors` — read-only EC telemetry (ROADMAP Stage A3).
///
/// Needs the executor's `state` command (`scripts/panafanpwrd-state-patch`).
/// Temperatures are `EC50` readings; `null` means the register reported
/// invalid, never a guess. The `aml` block is the executor's view of its own
/// state variables — a claim, not EC confirmation (DESIGN.md §4.3/B1).
fn sensors_cmd(client: &nagi::Client<nagi::UnixTransport>) -> Result<ExitCode> {
    match client.state() {
        Some(state) => {
            println!("{}", serde_json::to_string_pretty(&state)?);
            Ok(ExitCode::SUCCESS)
        }
        None => {
            eprintln!(
                "nagi: EC telemetry unavailable — the executor did not answer the `state` \
                 command.\n      Apply scripts/panafanpwrd-state-patch and restart \
                 panafanpwrd-ppd.service."
            );
            Ok(ExitCode::from(1))
        }
    }
}

fn parse_curve(value: &str) -> Result<Curve> {
    match value {
        "quiet" => Ok(Curve::Quiet),
        "cool" => Ok(Curve::Cool),
        other => anyhow::bail!("unknown fan profile {other:?} (expected quiet|cool)"),
    }
}

/// `nagi replay [--samples FILE] [--config PATH]`
///
/// Replays a recorded shadow-soak sample stream through the pure state machine
/// and prints the decision JSONL. Used by `scripts/shadow-soak.sh` so both the
/// Python oracle and nagi consume byte-identical samples (erratum B7).
///
/// `--config` (defaults to the value already parsed by the top level) makes the
/// replay use the SAME tunables as the running governor, so a tuned
/// `/etc/nagi.conf` does not silently invalidate the comparison.
fn replay_cmd(extra: &[String], config: &GovernorConfig) -> Result<ExitCode> {
    let mut path: Option<String> = None;
    let mut cfg = config.clone();
    let mut idx = 0;
    while idx < extra.len() {
        match extra[idx].as_str() {
            "--samples" => {
                idx += 1;
                path = Some(extra.get(idx).context("--samples needs a path")?.clone());
            }
            "--config" => {
                idx += 1;
                let p = extra.get(idx).context("--config needs a path")?;
                cfg = GovernorConfig::load(std::path::Path::new(p));
                for warning in &cfg.warnings {
                    eprintln!("nagi: warn: {warning}");
                }
            }
            other => anyhow::bail!("unknown replay option {other:?}"),
        }
        idx += 1;
    }
    let path = path.context("replay needs --samples FILE")?;
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {path}"))?;
    let mut samples = Vec::new();
    for (lineno, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let sample: nagi::Sample = serde_json::from_str(line)
            .with_context(|| format!("{path}:{}: bad sample line", lineno + 1))?;
        samples.push(sample);
    }
    let results = replay(&samples, &cfg.params);
    let mut stdout = std::io::stdout().lock();
    for decision in &results {
        serde_json::to_writer(&mut stdout, decision)?;
        writeln!(stdout)?;
    }
    Ok(ExitCode::SUCCESS)
}
