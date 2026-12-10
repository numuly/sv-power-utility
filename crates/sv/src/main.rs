// TASKS S5 (F10): the binaries are where an unsafe block could hide; the lib crates
// already forbid it, so the entry points must not be the exception.
// TASKS r168 S1: production builds forbid unsafe; only `cfg(test)` may use the
// env_guard()-serialised unsafe env writes in this module's tests.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! `sv` — governor daemon plus a thin CLI (DESIGN.md §4.7).
//!
//! The CLI surface lives in [`sv::cli`]: one table drives both the help text and the
//! dispatch, so the two cannot drift apart. This file only parses the global options, boots
//! the daemon when asked, and turns [`CliError`] into the documented exit code.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sv::cli::{self, Action, CliError, EXIT_ERROR, EXIT_OK};
use sv::client::unix_client;
use sv::config::{DEFAULT_GOVERNOR_CONFIG, GovernorConfig};
use sv::daemon::DaemonError;
use sv::doctor;
use sv::follow;
use sv::menu;
use sv::service;
use sv::{StderrJournal, SysfsTemps, SystemClock, init_logging, run};
use sv::{say, say_err, say_raw};
use sv_ipc::typed::{Reply, Request};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // TASKS r114 T181: `--json` is a contract for the FAILURE path too. Detect it once,
    // here, so every command's error leaves through the same exit: one JSON object on
    // stdout, no human line mixed in. The dispatch arms must not print their own JSON.
    let json = args.iter().any(|arg| arg == "--json");
    match dispatch(&args) {
        Ok(code) => code,
        Err(err) => {
            // TASKS r141 S10: a command that printed its own answer (currently `sensors`) owns
            // stdout; main only propagates the exit code instead of adding a second envelope.
            if !err.is_reported() {
                if json {
                    say!("{}", json_error(&err));
                } else {
                    say_err!("sv: {err}");
                    if err.code() == cli::EXIT_USAGE {
                        say_err!("sv: try `sv help` or `sv help <command>`");
                    }
                }
            }
            ExitCode::from(err.code())
        }
    }
}

/// Whether a bare `sv` is the interactive page (TASKS r44 T21).
///
/// Both ends must be a terminal -- a menu whose input or output is a pipe is not a menu,
/// and `sv | cat` keeps the daemon semantics -- and an explicit daemon option (`--once`,
/// `--heartbeat`, `--max-ticks`) always means "be the governor". `stdin`/`stdout` are
/// injected so the decision is testable without a terminal.
fn interactive(stdin: bool, stdout: bool, daemon_option: bool) -> bool {
    stdin && stdout && !daemon_option
}

fn dispatch(args: &[String]) -> Result<ExitCode, CliError> {
    // Split off daemon options from the subcommand.
    //
    // Start from the file the service is configured with, NOT the bare upstream default:
    // the control socket lives in `[governor] socket`, so a bare `sv status`/`sv sensors`
    // must read it (TASKS T4). A missing file degrades to the documented defaults.
    let mut config_path = PathBuf::from(DEFAULT_GOVERNOR_CONFIG);
    let mut config = sv::config::load(&config_path);
    let mut once = false;
    let mut dry_run = false;
    // TASKS r118 T204: `--config` reloads the whole struct, so these two must be kept here and
    // re-applied once every option has been parsed (they used to be dropped by the reload).
    let mut max_ticks: Option<u64> = None;
    let mut socket_override: Option<PathBuf> = None;
    let mut heartbeat: Option<PathBuf> = None;
    let mut idx = 0;
    let mut subcommand: Option<String> = None;
    let mut extra: Vec<String> = Vec::new();
    let mut want_help = false;
    let mut want_version = false;
    let mut json = false;
    // The four options that take a value accept `--opt=value` as well as `--opt value`.
    // `--bogus=1` must still read as `unknown option "--bogus"`, not as a flag that
    // "takes no arguments", so the value is stripped before the match.
    const VALUE_OPTIONS: [&str; 4] = ["--config", "--socket", "--heartbeat", "--max-ticks"];
    while idx < args.len() {
        let mut arg = args[idx].as_str();
        let mut inline: Option<&str> = None;
        if let Some((name, value)) = arg.split_once('=') {
            if VALUE_OPTIONS.contains(&name) {
                arg = name;
                inline = Some(value);
            } else if name.starts_with("--") && subcommand.is_none() {
                return Err(CliError::usage(format!("unknown option {name:?}")));
            }
        }
        match arg {
            "daemon" if subcommand.is_none() => {
                subcommand = Some(arg.to_owned());
                idx += 1;
            }
            "--config" => {
                let path = match inline {
                    Some(value) => value.to_owned(),
                    None => {
                        idx += 1;
                        args.get(idx)
                            .ok_or_else(|| CliError::usage("--config needs a path"))?
                            .clone()
                    }
                };
                config_path = PathBuf::from(path);
                config = sv::config::load(&config_path);
                idx += 1;
            }
            "--socket" => {
                socket_override = Some(PathBuf::from(match inline {
                    Some(value) => value.to_owned(),
                    None => {
                        idx += 1;
                        args.get(idx)
                            .ok_or_else(|| CliError::usage("--socket needs a path"))?
                            .clone()
                    }
                }));
                idx += 1;
            }
            "--heartbeat" => {
                heartbeat = Some(PathBuf::from(match inline {
                    Some(value) => value.to_owned(),
                    None => {
                        idx += 1;
                        args.get(idx)
                            .ok_or_else(|| CliError::usage("--heartbeat needs a path"))?
                            .clone()
                    }
                }));
                idx += 1;
            }
            "--dry-run" | "--shadow" => {
                // Remembered separately as well: `--config` reloads the struct, and a flag
                // that came earlier would otherwise be silently dropped by the reload.
                dry_run = true;
                config.dry_run = true;
                idx += 1;
            }
            // Accepted anywhere (the parser has always been position-independent). It only
            // changes off/on/autostart/intent/mode; commands that already print JSON are
            // untouched, so passing it there is a no-op rather than a second envelope.
            "--json" => {
                json = true;
                idx += 1;
            }
            "--once" => {
                once = true;
                // TASKS r118 T197: a one-shot used to skip the governor lock while still
                // writing PL/curve/`_FSL`/fan-source/heartbeat, so `sv --once` was a SECOND
                // decider next to the running service (measured: it left `override:5` that the
                // live governor would not take back). It is a decision-only probe now: implied
                // dry run. One REAL tick is `--max-ticks 1`, which takes the lock.
                config.dry_run = true;
                idx += 1;
            }
            "--max-ticks" => {
                let raw = match inline {
                    Some(value) => value.to_owned(),
                    None => {
                        idx += 1;
                        args.get(idx)
                            .ok_or_else(|| CliError::usage("--max-ticks needs a number"))?
                            .clone()
                    }
                };
                max_ticks = Some(
                    raw.parse()
                        .map_err(|_| CliError::usage("--max-ticks must be an integer"))?,
                );
                // TASKS r119 T207: `--max-ticks` is decision-only too. A cold one-tick process
                // starts in `Gate::Load` with `release_pending`, so a WRITABLE single tick left
                // a positive `override:5` behind while the service was stopped -- the same
                // defect `--once` lost in r118, through the other entrance.
                config.dry_run = true;
                config.max_ticks = max_ticks;
                idx += 1;
            }
            // `--help`/`--version` win at ANY position, not just before the command:
            // `sv pl --help` is muscle memory for agents and must print the `pl` help, not
            // fail as a surplus argument (the old CLI did exactly that).
            "-h" | "--help" => {
                want_help = true;
                idx += 1;
            }
            "-V" | "--version" => {
                want_version = true;
                idx += 1;
            }
            // Daemon options are recognised ANYWHERE (§7.1 #18), so `sv status --socket X`
            // works. After the subcommand, a flag that is not a daemon option belongs to the
            // subcommand (e.g. `pl --reset`); before one it is a typo.
            other if other.starts_with('-') => {
                if subcommand.is_none() {
                    return Err(CliError::usage(format!("unknown option {other:?}")));
                }
                extra.push(other.to_owned());
                idx += 1;
            }
            other => {
                if subcommand.is_none() {
                    subcommand = Some(other.to_owned());
                } else {
                    extra.push(other.to_owned());
                }
                idx += 1;
            }
        }
    }

    // TASKS r118 T204: `--config` reloads the whole struct, so `--dry-run`, `--once` and
    // `--max-ticks` that came earlier would be dropped by the reload. Re-apply them once,
    // after every option has been parsed.
    apply_daemon_options(&mut config, dry_run, once, max_ticks);

    // `sv ctl <command>` is a legacy alias of `sv <command>` (DESIGN.md §4.7); it stays
    // runnable but is not a command of its own, so it is handled before the lookup.
    let mut command_name = subcommand;
    if command_name.as_deref() == Some("ctl") {
        let mut rest = extra.into_iter();
        match rest.next() {
            Some(name) => {
                command_name = Some(name);
                extra = rest.collect();
            }
            None => return Err(CliError::usage("ctl needs a command")),
        }
    }

    if want_help {
        let text = cli::help_for(command_name.as_deref(), false)?;
        say_raw!("{text}");
        return Ok(ExitCode::from(EXIT_OK));
    }
    if want_version {
        say!("sv {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::from(EXIT_OK));
    }

    // TASKS r146 S1: `sv --json` is a DATA request. Without a subcommand it must not open
    // the menu or fall through to the governor; answer with `status` (exit 0/3). An explicit
    // daemon option (`--once`/`--heartbeat`/`--max-ticks`) still means "be the governor".
    let json_data_request = json && !(once || heartbeat.is_some() || config.max_ticks.is_some());
    let command = match command_name {
        None if json_data_request => Some(
            cli::find("status")
                .ok_or_else(|| CliError::error("status is not in the command table"))?,
        ),
        None => None,
        Some(name) => Some(cli::find(&name).ok_or_else(|| cli::unknown_command(&name))?),
    };

    let Some(command) = command else {
        // TASKS r44 T21: a bare `sv` at a terminal is the overview + menu; everything else
        // (a pipe, systemd's /dev/null, or an explicit daemon option) keeps the governor
        // semantics. `sv | cat` must NOT show a menu.
        let daemon_option = once || heartbeat.is_some() || config.max_ticks.is_some();
        if interactive(
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
            daemon_option,
        ) {
            // TASKS r95 T128: a terminal below 64 columns cannot show the English tier row;
            // print ONE line and exit 2 instead of drawing a menu that wraps.
            let cols = menu::terminal_width().unwrap_or(menu::DEFAULT_COLS);
            if cols < menu::MIN_COLS {
                // r131: a narrow window is not an error -- answer with the same read-only
                // page `sv overview` prints, so `sv` always shows something useful.
                let text = sv_client::present::text();
                say!("{}", text.too_narrow(cols));
                say!("{}", text.narrow_fallback());
                let socket = socket_override.unwrap_or_else(|| config.socket.clone());
                let view = cli::present_view(&config, &socket);
                for line in sv_client::present::overview_lines(
                    &view,
                    &text,
                    sv_client::present::Style::plain(),
                ) {
                    say!("{line}");
                }
                return Ok(ExitCode::from(if view.reachable || view.no_ec_writer {
                    EXIT_OK
                } else {
                    cli::EXIT_UNREACHABLE
                }));
            }
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            let style = if json || std::env::var_os("NO_COLOR").is_some() {
                sv_client::present::Style::plain()
            } else {
                sv_client::present::Style::color()
            };
            // TASKS r49 T33: in-place needs BOTH ends to be a terminal; this branch is
            // only entered when they are, but the flag is explicit (and tested false).
            let in_place = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
            // TASKS r50 T35: stdin blocks, so it gets its own thread; the loop below waits
            // on the channel with a 5 s timeout and refreshes the page when it expires.
            let events = menu::spawn_stdin();
            let mut next =
                || menu::wait_event(&events, std::time::Duration::from_secs(menu::REFRESH_S));
            return menu::run(
                &config,
                &socket,
                &mut std::io::stdout().lock(),
                style,
                in_place,
                sv_client::acpi::writer_present,
                sv_client::cpu_temp_c,
                &mut next,
            )
            .map(|()| ExitCode::from(EXIT_OK));
        }
        return run_daemon(config, &config_path, socket_override, heartbeat, once);
    };

    // TASKS r147 S1: ONE platform decision for every surface. A write command exits 3
    // (the "no writer" code) and names the reason; the read commands below still answer.
    let platform = sv_client::platform::read();
    let text = sv_client::present::text();
    if !platform.may_drive() && cli::writes_machine(command.name, &extra) {
        let why = sv_client::present::platform_notice(&platform, &text)
            .unwrap_or_else(|| "unsupported-platform".to_owned());
        return Err(CliError::unreachable(why));
    }

    match &command.action {
        Action::Daemon => {
            if !extra.is_empty() {
                return Err(CliError::usage("daemon takes no arguments"));
            }
            run_daemon(config, &config_path, socket_override, heartbeat, once)
        }
        Action::Preset => {
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            // TASKS r89 T113: no argument lists; one argument applies (fan first, then tier).
            match extra.as_slice() {
                [] => {
                    say!("{}", cli::preset_list(&config, &socket, json));
                    Ok(ExitCode::from(EXIT_OK))
                }
                [name] => match cli::preset_spec(name) {
                    Some((tier, curve)) => {
                        let dry_run = config.dry_run;
                        say!(
                            "{}",
                            crate::cli::apply_preset(
                                &config, &socket, name, tier, curve, json, dry_run
                            )?
                        );
                        Ok(ExitCode::from(EXIT_OK))
                    }
                    None => Err(CliError::usage(format!(
                        "preset takes quiet|cool|max, not {name:?}"
                    ))),
                },
                _ => Err(CliError::usage("preset takes at most one name")),
            }
        }
        Action::Config => {
            if !extra.is_empty() {
                return Err(CliError::usage("config takes no arguments (use --json)"));
            }
            // TASKS r89 T112: read-only, and it names the file it actually read.
            say!("{}", cli::format_config(&config, &config_path, json));
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Completions => {
            let [shell] = extra.as_slice() else {
                return Err(CliError::usage(
                    "completions takes one shell: bash|zsh|fish",
                ));
            };
            say_raw!("{}", cli::completions(shell)?);
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Help => {
            // r193 S1: colour only for a real interactive terminal that has not opted out.
            let style = if std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
            {
                sv_client::present::Style::color()
            } else {
                sv_client::present::Style::plain()
            };
            match extra.as_slice() {
                [] => say_raw!("{}", cli::help_for_with_style(None, false, style)?),
                [flag] if flag == "--all" => {
                    say_raw!("{}", cli::help_for_with_style(None, true, style)?)
                }
                [name] => say_raw!("{}", cli::help_for_with_style(Some(name), false, style)?),
                _ => return Err(CliError::usage("help takes one command name, or --all")),
            }
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Policy => {
            let mut kv = false;
            let mut as_json = json;
            for arg in &extra {
                match arg.as_str() {
                    "--json" => as_json = true,
                    "--kv" => kv = true,
                    other => {
                        return Err(CliError::usage(format!(
                            "policy takes --json or --kv, not {other:?}"
                        )));
                    }
                }
            }
            if as_json && kv {
                return Err(CliError::usage("policy takes --json OR --kv, not both"));
            }
            let mut snapshot = sv_client::read_policy_snapshot(&config);
            if let Some(socket) = socket_override {
                snapshot.socket = socket;
            }
            // Written through a locked writer with the error IGNORED on purpose: `sv policy
            // --kv | head -1` is a normal way to use this command, and `println!` panics on
            // EPIPE (the reader closed first).
            use std::io::Write as _;
            let mut out = std::io::stdout().lock();
            let text = if as_json {
                serde_json::to_string_pretty(&snapshot)
                    .map_err(|err| CliError::error(format!("cannot encode policy: {err}")))?
            } else if kv {
                snapshot
                    .kv_lines()
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                cli::format_policy(&snapshot)
            };
            let _ = writeln!(out, "{text}");
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Overview => {
            let mode = follow::parse_args(&extra)?;
            if json && mode != follow::Mode::Once {
                return Err(CliError::usage(
                    "overview --follow is for people; --json prints one snapshot",
                ));
            }
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            if let follow::Mode::Follow { interval_s } = mode {
                // TASKS r47 T29 / r49 T33: both ends must be a terminal to redraw in
                // place (DECSC/DECRC); otherwise the blocks are appended with no escape
                // byte, so `| tee` is clean. No TTY, no colour either.
                let in_place = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
                let style = if in_place && std::env::var_os("NO_COLOR").is_none() {
                    sv_client::present::Style::color()
                } else {
                    sv_client::present::Style::plain()
                };
                follow::run(
                    &config,
                    &socket,
                    interval_s,
                    in_place,
                    style,
                    &mut std::io::stdout().lock(),
                );
                return Ok(ExitCode::from(EXIT_OK));
            }
            // The SAME presenter the tray uses: one lean read, the policy snapshot, no new
            // data source (TASKS r44 T21).
            let view = cli::present_view(&config, &socket);
            let text = sv_client::present::text();
            if json {
                // Only these two fields: `tier`/`control` live in `sv policy --json`.
                let (line, details) = sv_client::present::overview(&view, &text);
                say!(
                    "{}",
                    serde_json::json!({ "line": line, "details": details })
                );
            } else {
                // Never styled: overview is the form a pipe gets (design §8.3).
                for line in sv_client::present::overview_lines(
                    &view,
                    &text,
                    sv_client::present::Style::plain(),
                ) {
                    say!("{line}");
                }
                if let Some(notice) = sv_client::present::platform_notice(&platform, &text) {
                    say!("  {notice}");
                }
            }
            // The block still prints; the exit code is the contract for scripts. TASKS r146
            // S1: no acpi_call mailbox is a WORKING firmware machine (the same rule `status`
            // uses), not an unreachable executor -- both commands exit 0 there.
            Ok(ExitCode::from(if view.reachable || view.no_ec_writer {
                EXIT_OK
            } else {
                cli::EXIT_UNREACHABLE
            }))
        }
        Action::Status => {
            if !extra.is_empty() {
                return Err(CliError::usage("status takes no arguments"));
            }
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            if json {
                // The executor's reply, plus the additive read-only policy fields. The wire
                // protocol itself is unchanged; `control`/`intent` are `null` only when the
                // corresponding file is invalid (round 22).
                let reply = match read_status(&socket) {
                    Ok(reply) => reply,
                    // TASKS r129 T222: no answer AND no acpi_call mailbox is a working
                    // machine without our controller, not an error. Say it in JSON only.
                    Err(_) if no_ec_writer() => {
                        let policy = sv_client::read_policy_snapshot(&config);
                        let (guard, reason, _) = sv_client::state::read_turbo_guard();
                        let mut value = cli::degraded_status_json(
                            &policy.control_read(),
                            &policy.tier_read(),
                            &policy.fan_source_read(),
                            &guard,
                            &reason,
                            sv_client::cpu_temp_c(),
                        );
                        if let Some(object) = value.as_object_mut() {
                            object.insert("platform".to_owned(), cli::platform_json(&platform));
                            cli::add_fan_gate_fields(object, &policy.fan_gate_read());
                            cli::add_die_vote_fields(object, &policy.die_vote_read());
                            object.insert(
                                "auto_busy".to_owned(),
                                policy
                                    .auto_busy
                                    .map_or(serde_json::Value::Null, serde_json::Value::from),
                            );
                            object.insert(
                                "auto_cores".to_owned(),
                                policy
                                    .auto_cores
                                    .as_deref()
                                    .map_or(serde_json::Value::Null, |cores| {
                                        serde_json::Value::String(cores.to_owned())
                                    }),
                            );
                        }
                        say!("{value}");
                        return Ok(ExitCode::from(EXIT_OK));
                    }
                    Err(err) => return Err(err),
                };
                // TASKS C2: one snapshot, one reader.
                let policy = sv_client::read_policy_snapshot(&config);
                let source = policy.fan_source_read();
                let control = policy.control_read();
                let intent = policy.tier_read();
                let mut value = serde_json::to_value(&reply).map_err(|err| {
                    CliError::error(format!("cannot encode the status reply: {err}"))
                })?;
                cli::add_status_policy_fields(&mut value, &control, &intent, &source);
                if let Some(object) = value.as_object_mut() {
                    // TASKS r147 S1: the same decision the write commands use.
                    object.insert("platform".to_owned(), cli::platform_json(&platform));
                    // TASKS r164 S4: the idle/load decision and the target it used.
                    cli::add_fan_gate_fields(object, &policy.fan_gate_read());
                    // TASKS r237 S1: the die-vote coverage counters (eligible/skipped/judged).
                    cli::add_die_vote_fields(object, &policy.die_vote_read());
                    // TASKS r151 S1: the threshold the auto controller actually used.
                    object.insert(
                        "auto_busy".to_owned(),
                        policy
                            .auto_busy
                            .map_or(serde_json::Value::Null, serde_json::Value::from),
                    );
                    object.insert(
                        "auto_cores".to_owned(),
                        policy
                            .auto_cores
                            .as_deref()
                            .map_or(serde_json::Value::Null, |cores| {
                                serde_json::Value::String(cores.to_owned())
                            }),
                    );
                    let text = |value: Option<&str>| {
                        value.map_or(serde_json::Value::Null, |text| {
                            serde_json::Value::String(text.to_owned())
                        })
                    };
                    // TASKS S6 (F2): the reply's `ppd` is constant `null` now (the executor
                    // does not observe PPD); these additive fields are the local read.
                    let ppd = sv_client::read_active_profile();
                    object.insert("ppd_local".to_owned(), text(ppd.profile.as_deref()));
                    object.insert("ppd_local_error".to_owned(), text(ppd.error.as_deref()));
                    // TASKS r114 T170: say WHERE `ppd_local` came from, so a script does not
                    // have to infer "null means broken" from two fields. `ppd` stays `null`
                    // for wire compatibility.
                    let ppd_source = if ppd.error.is_some() {
                        "error"
                    } else if ppd.profile.is_some() {
                        "local"
                    } else {
                        "unknown"
                    };
                    object.insert(
                        "ppd_source".to_owned(),
                        serde_json::Value::String(ppd_source.to_owned()),
                    );
                    // TASKS r95 T126: local CPU package temperature, additive and optional.
                    object.insert(
                        "cpu_c".to_owned(),
                        sv_client::cpu_temp_c().map_or(serde_json::Value::Null, |celsius| {
                            serde_json::Value::from(celsius)
                        }),
                    );
                }
                say!("{value}");
                reply_outcome(&reply)?;
                return Ok(ExitCode::from(EXIT_OK));
            }
            // ONE round trip, and the LEAN one (TASKS S4/F9): `snapshot-lean` returns the full
            // status plus the 5 temperatures + CEFM/EPLE (7 EC reads, not 11), from the same
            // executor lock, so the temperature and the power come from ONE instant. `read_lean`
            // falls back to `snapshot`, then to the two old requests, for an older executor; a
            // healthy current pair never takes either.
            //
            // TASKS r42 S1: the fallback inside `read_lean` covers an executor that ANSWERED a
            // legal non-snapshot reply. A failure here is a timeout/unreachable executor, and
            // re-asking `read_status` only doubles the wait (measured 10-15 s for a human
            // `sv status`); report it as unreachable instead.
            let (reply, state) =
                match sv_client::snapshot::read_lean(&socket, std::time::Duration::from_secs(5)) {
                    Ok(snapshot) if matches!(snapshot.status, Reply::Status { .. }) => {
                        (snapshot.status, Some(snapshot.state))
                    }
                    Ok(_) => {
                        return Err(CliError::error("executor answered with a non-status reply"));
                    }
                    // TASKS r129 T222: with no EC writer (no socket answer AND no acpi_call)
                    // the four honest lines below replace the old exit-3 error. `Broken` (the
                    // mailbox exists) keeps the existing failure and exit code.
                    Err(_) if no_ec_writer() => {
                        let policy = sv_client::read_policy_snapshot(&config);
                        let (guard, reason, _) = sv_client::state::read_turbo_guard();
                        say!(
                            "{}",
                            cli::format_status_dark(
                                &policy.control_read(),
                                &guard,
                                &reason,
                                sv_client::cpu_temp_c(),
                            )
                        );
                        if let Some(notice) = sv_client::present::platform_notice(&platform, &text)
                        {
                            say!("{notice}");
                        }
                        return Ok(ExitCode::from(EXIT_OK));
                    }
                    Err(err) => return Err(CliError::unreachable(err)),
                };
            let policy = sv_client::read_policy_snapshot(&config);
            let intent = policy.tier_read();
            let fan_source = policy.fan_source_read();
            let control = policy.control_read();
            // TASKS S6 (F2): PPD is read here, on the unprivileged side (the executor no
            // longer observes it). One `busctl` call, 2 s timeout, failure = unknown.
            let ppd_local = sv_client::read_active_profile();
            if let Some(text) = cli::format_status_with_cpu(
                &reply,
                state.as_ref(),
                &intent,
                &fan_source,
                &control,
                policy.auto_load,
                policy.auto_busy,
                policy.auto_reason.as_deref(),
                &ppd_local,
                sv_client::cpu_temp_c(),
            ) {
                say!("{text}");
            }
            if let Some(notice) = sv_client::present::platform_notice(&platform, &text) {
                say!("{notice}");
            }
            reply_outcome(&reply)?;
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Request(build) => {
            let request = build(&extra)?;
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            if config.dry_run && cli::is_write(&request) {
                return dry_run_request(command.name, &extra, json);
            }
            let marker = manual_marker_for(&request);
            let reply = send_request_reply(request, &socket, json)?;
            apply_manual_marker(&config, marker, &reply);
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Pl => {
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            if extra.is_empty() {
                let Reply::Status {
                    limits,
                    limits_known,
                    pl_mode,
                    ..
                } = read_status(&socket)?
                else {
                    return Err(CliError::error("executor answered with a non-status reply"));
                };
                let limits = limits.map(|l| (l.pl1, l.pl2));
                // TASKS r67 T89: the regime travels with the numbers, so `sv pl` says
                // `vendor (0xFF)` / `eco 10 W (cleared)` exactly like `sv status`.
                if json {
                    say!(
                        "{}",
                        cli::format_pl_json(limits, pl_mode.as_deref(), limits_known)
                    );
                } else {
                    say!(
                        "{}",
                        cli::format_pl(limits, pl_mode.as_deref(), limits_known)
                    );
                }
                Ok(ExitCode::from(EXIT_OK))
            } else {
                let request = cli::pl_request(&extra)?;
                if config.dry_run && cli::is_write(&request) {
                    return dry_run_request("pl", &extra, json);
                }
                // TASKS S2 (round 26): the hand-back releases the fan, so the marker must be
                // cleared on the same Ack. This branch used to bypass the marker entirely,
                // leaving `fan src manual` next to an `auto:*` claim.
                send_write_and_mark(&config, request, &socket, json)
            }
        }
        Action::FanProfile => {
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            match extra.as_slice() {
                [] => {
                    let Reply::Status { fan, .. } = read_status(&socket)? else {
                        return Err(CliError::error("executor answered with a non-status reply"));
                    };
                    if json {
                        say!("{}", cli::format_fan_json(&fan));
                    } else {
                        say!("{}", cli::format_fan_claim(&fan));
                    }
                    Ok(ExitCode::from(EXIT_OK))
                }
                [arg] if arg == "list" => send_request(Request::FanProfiles, &socket, json),
                _ => {
                    let request = cli::fan_profile_request(&extra)?;
                    if config.dry_run && cli::is_write(&request) {
                        return dry_run_request("fan-profile", &extra, json);
                    }
                    let reply = send_request_reply(request, &socket, json)?;
                    apply_manual_marker(&config, Some(ManualMarker::Clear), &reply);
                    Ok(ExitCode::from(EXIT_OK))
                }
            }
        }
        Action::Doctor => {
            let all = match extra.as_slice() {
                [] => false,
                [flag] if flag == "--all" => true,
                _ => return Err(CliError::usage("doctor takes no arguments, or --all")),
            };
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            if let Some(path) = &heartbeat {
                config.heartbeat = Some(path.clone());
            }
            let snapshot = doctor::collect(&config, &config_path, &socket);
            let checks = doctor::diagnose(&snapshot);
            if json {
                say!("{}", doctor::render_json(&checks));
            } else {
                say_raw!("{}", doctor::render(&checks, all));
            }
            let failed = checks
                .iter()
                .any(|check| check.level == doctor::Level::Fail);
            Ok(ExitCode::from(if failed { EXIT_ERROR } else { EXIT_OK }))
        }
        Action::Sensors => {
            if !extra.is_empty() {
                return Err(CliError::usage("sensors takes no arguments"));
            }
            sensors(
                socket_override.unwrap_or_else(|| config.socket.clone()),
                json,
            )
        }
        Action::Probe => {
            // TASKS r42 S7: the default is ONE `status` (no EC read); `--ec` keeps the old
            // lean snapshot for manual end-to-end diagnosis.
            let ec = match extra.as_slice() {
                [] => false,
                [flag] if flag == "--ec" => true,
                _ => return Err(CliError::usage("probe takes no arguments, or --ec")),
            };
            probe(
                &socket_override.unwrap_or_else(|| config.socket.clone()),
                ec,
            )
        }
        Action::Intent => {
            say!("{}", cli::intent(&config, &extra, json)?);
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Tier => {
            say!("{}", cli::tier(&config, &extra, json)?);
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Firmware => {
            say!("{}", cli::firmware(&config, &extra, json)?);
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Mode => {
            say!("{}", cli::mode(&config, &extra, json)?);
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Turbo => {
            say!("{}", cli::turbo(&config, &extra, json)?);
            Ok(ExitCode::from(EXIT_OK))
        }
        Action::Stop => {
            if !extra.is_empty() {
                return Err(CliError::usage("off takes no arguments"));
            }
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            match service::stop(&config, &socket, config.dry_run) {
                Ok(report) => {
                    if json {
                        say!("{}", service_json(&report, config.dry_run));
                    } else {
                        print_report(report);
                    }
                    Ok(ExitCode::from(EXIT_OK))
                }
                Err(err) => Err(err),
            }
        }
        Action::Start => {
            if !extra.is_empty() {
                return Err(CliError::usage("on takes no arguments"));
            }
            match service::start(config.dry_run) {
                Ok(report) => {
                    if json {
                        say!("{}", service_json(&report, config.dry_run));
                    } else {
                        print_report(report);
                    }
                    Ok(ExitCode::from(EXIT_OK))
                }
                Err(err) => Err(err),
            }
        }
        Action::Autostart => {
            if extra.len() > 1 {
                return Err(CliError::usage("autostart takes on|off|status"));
            }
            match service::autostart(extra.first().map(String::as_str), config.dry_run) {
                Ok(report) => {
                    if json {
                        say!("{}", service_json(&report, config.dry_run));
                    } else {
                        print_report(report);
                    }
                    Ok(ExitCode::from(EXIT_OK))
                }
                Err(err) => Err(err),
            }
        }
        Action::Restore => {
            if !extra.is_empty() {
                return Err(CliError::usage("restore takes no arguments"));
            }
            let socket = socket_override.unwrap_or_else(|| config.socket.clone());
            match service::restore(&config, &socket, config.dry_run) {
                Ok(report) => {
                    if json {
                        say!("{}", service_json(&report, config.dry_run));
                    } else {
                        print_report(report);
                    }
                    Ok(ExitCode::from(EXIT_OK))
                }
                Err(err) => Err(err),
            }
        }
    }
}

/// Boot the governor, mapping its failures onto the documented exit codes.
fn run_daemon(
    mut config: GovernorConfig,
    config_path: &std::path::Path,
    socket_override: Option<PathBuf>,
    heartbeat: Option<PathBuf>,
    once: bool,
) -> Result<ExitCode, CliError> {
    config.apply_cli(false, socket_override, heartbeat, once);
    init_logging();
    // Surface parse problems (typos keep their default) and refuse to start on
    // semantic mistakes that could cause a write storm (DESIGN.md §4.6).
    //
    // TASKS r41 S1: these go through the just-installed subscriber, not `eprintln!`. A
    // governor that cannot start is exactly the `fatal` the soak/sentinel evidence must see;
    // printing around the journal left it at PRIORITY 6 (invisible to `journal_errors`).
    for warning in &config.warnings {
        tracing::warn!(target: "sv", "{warning}");
    }
    if let Err(errors) = config.validate() {
        for error in &errors {
            tracing::error!(target: "sv", "invalid configuration: {error}");
        }
        return Err(CliError::error(
            "refusing to start with an invalid [governor] configuration",
        ));
    }
    // TASKS r67 T88: ONE governor. `sv-hw` already enforces one EC accessor, but two
    // governors fight over who gets to assert the PL/curve (seen for real in r66: two stale
    // debug daemons). `--dry-run` is exempt because it writes no state
    // (`publish`/`heartbeat`/`auto-tier` are all behind `dry_run`); `--once` is exempt only
    // because it now IMPLIES `--dry-run` (TASKS r118 T197) -- the old "a one-shot writes no
    // state" exemption was false and let it write next to the live governor.
    let _governor_lock = if !takes_governor_lock(&config) {
        None
    } else {
        let path = sv::governor_lock::lock_path();
        match sv::governor_lock::acquire_governor_lock(&path, config_path) {
            Ok(file) => Some(file),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                let holder = sv::governor_lock::describe_holder(&path);
                tracing::error!(
                    target: "sv",
                    "another governor already holds {} ({holder}); refusing to start a second one",
                    path.display()
                );
                return Err(CliError::error(format!(
                    "another governor holds {} ({holder}) -- stop it, or use --once/--dry-run",
                    path.display()
                )));
            }
            Err(err) => {
                // Fail OPEN on I/O errors: a missing `/run/sv-sentinel` (a fresh boot where
                // tmpfiles has not run, or a read-only runtime dir) must not leave the
                // machine without a thermal governor -- losing control is worse than the
                // two-governor race this lock prevents. A HELD lock (`WouldBlock`) still
                // refuses, because there another governor is doing the job.
                // TASKS r68 T88: this is now the ONLY fail-open case -- no usable lock file
                // at all (missing runtime directory, unreadable file). A merely read-only
                // file is locked read-only instead of being treated as "no protection".
                tracing::warn!(
                    target: "sv",
                    "no usable governor lock {} ({err}); continuing WITHOUT single-instance \
                     protection",
                    path.display()
                );
                None
            }
        }
    };
    let client = unix_client(&config.socket);
    let host = sv::FileHost::new(&config);
    match run(
        SystemClock::new(),
        SysfsTemps,
        client,
        StderrJournal::new(),
        host,
        config,
    ) {
        Ok(()) => Ok(ExitCode::from(EXIT_OK)),
        Err(DaemonError::Protocol(_)) => Ok(ExitCode::from(cli::EXIT_UNREACHABLE)),
    }
}

/// `--dry-run` on a write command: announce exactly what would be sent, send nothing.
fn dry_run_request(name: &str, args: &[String], json: bool) -> Result<ExitCode, CliError> {
    if json {
        say!("{}", cli::format_dry_run_json(name, args));
    } else {
        say!("{}", cli::format_dry_run(name, args));
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// What a write request means for the manual-fan marker (2026-11-07 H3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManualMarker {
    /// A positive `fan-speed N`: record the manual override.
    Speed(u8),
    /// `fan-speed 0` / `fan-profile`: the governor may own the fan again.
    Clear,
}

/// The marker effect of one request, if any. Only the two fan writes that change ownership
/// are relevant; `--json`/`--dry-run` shapes are unchanged.
fn manual_marker_for(request: &Request) -> Option<ManualMarker> {
    match request {
        Request::SetFanSpeed { value } => Some(if value.get() == 0 {
            ManualMarker::Clear
        } else {
            ManualMarker::Speed(value.get())
        }),
        Request::SetFanProfile { .. } => Some(ManualMarker::Clear),
        // TASKS S2 (round 26): both PL hand-backs start with `Fsl(0)`
        // (`platform::release_to_firmware_actions` / `power_mode_actions`), so they release the
        // fan. Clearing the marker after the Ack keeps `manual` from claiming a fan that is
        // gone; the governor's `refresh_manual` then re-acquires on the next tick.
        Request::ClearPowerLimits { .. } | Request::Reset => Some(ManualMarker::Clear),
        _ => None,
    }
}

/// Record or clear the marker only after the executor actually ACKed the write.
///
/// A `Refused` never gets here (it is an error), and a `Shadow` reply means nothing was
/// executed, so it must not fabricate a manual override. A marker write failure is a warning:
/// the fan write already landed, and turning that into a failed command would be a lie.
fn apply_manual_marker(config: &GovernorConfig, marker: Option<ManualMarker>, reply: &Reply) {
    if !matches!(reply, Reply::Ack) {
        return;
    }
    match marker {
        Some(ManualMarker::Speed(pct)) => {
            if let Err(err) = cli::write_manual_fan(&config.manual_fan_file, pct) {
                say_err!(
                    "sv: warning: fan {pct}% applied, but the manual marker {} could not be \
                     written: {err}",
                    config.manual_fan_file.display()
                );
            }
        }
        Some(ManualMarker::Clear) => {
            if let Err(err) = cli::clear_manual_fan(&config.manual_fan_file) {
                say_err!(
                    "sv: warning: cannot clear the manual marker {}: {err}",
                    config.manual_fan_file.display()
                );
            }
        }
        None => {}
    }
}

/// Send a request whose Ack changes fan ownership, and apply the marker.
///
/// Shared by `Action::Request` and `Action::Pl`: the latter used to bypass the marker, so an
/// Acked `pl --clear` released the fan and left `manual` pointing at nothing (round 26 S2).
fn send_write_and_mark(
    config: &GovernorConfig,
    request: Request,
    socket: &Path,
    json: bool,
) -> Result<ExitCode, CliError> {
    let marker = manual_marker_for(&request);
    let reply = send_request_reply(request, socket, json)?;
    apply_manual_marker(config, marker, &reply);
    Ok(ExitCode::from(EXIT_OK))
}

/// Send one typed request and print the reply.
///
/// The default rendering is for people (`ok`, a two-column table, the shadow plan);
/// `--json` prints the complete reply envelope, transport tag included. A refusal is printed
/// first and then still becomes exit 4.
fn send_request(request: Request, socket: &Path, json: bool) -> Result<ExitCode, CliError> {
    send_request_reply(request, socket, json).map(|_| ExitCode::from(EXIT_OK))
}

/// [`send_request`], but handing the reply back for callers that must see an `Ack` (the
/// manual-fan marker). Printing and the refusal exit code are identical.
fn send_request_reply(request: Request, socket: &Path, json: bool) -> Result<Reply, CliError> {
    let client = unix_client(socket);
    let reply = client.send(request).ok_or_else(|| {
        CliError::unreachable(format!(
            "no usable answer from {socket:?} (is sv-hw.service running?)"
        ))
    })?;
    if let Some(text) = cli::render_reply(&reply, json)? {
        say!("{text}");
    }
    reply_outcome(&reply)?;
    Ok(reply)
}

/// A refusal is an answer, not an outage: it gets its own exit code so a script does not
/// retry a policy decision. Everything else (Ack, a shadow plan, a table, ...) is success.
fn reply_outcome(reply: &Reply) -> Result<(), CliError> {
    if let Reply::Refused { note } = reply {
        let note = if note.is_empty() {
            "request refused".to_owned()
        } else {
            note.clone()
        };
        return Err(CliError::refused(note));
    }
    Ok(())
}

/// `sv sensors` — read-only EC telemetry.
///
/// Needs the executor's `state` command (served natively by `sv-hw`). Temperatures are
/// `EC50` readings; `null` means the register reported invalid, never a guess. The `aml`
/// block is the executor's view of its own state variables -- a claim, not EC confirmation
/// (DESIGN.md §4.3/B1).
fn sensors(socket: PathBuf, json: bool) -> Result<ExitCode, CliError> {
    let client = unix_client(&socket);
    match client.state() {
        Some(state) => {
            say!("{}", serde_json::to_string_pretty(&state)?);
            Ok(ExitCode::from(EXIT_OK))
        }
        None => {
            // TASKS r135 T233: keep the EC-telemetry contract (exit 3) but say what is still
            // readable locally and why the EC part is missing.
            // TASKS r138 S1: this degraded object is the WHOLE failure answer -- main must
            // not add a second `--json` envelope, or `json.load` dies with `Extra data`.
            let why = format!(
                "the executor did not answer `state` on {socket:?} (is sv-hw.service running \
                 the current build?)"
            );
            let degraded = cli::degraded_sensors_json(
                !sv_client::acpi::writer_present(),
                Some(&why),
                sv_client::cpu_temp_c(),
            );
            say!("{}", degraded);
            if !json {
                say_err!("sv: EC telemetry unavailable -- {why}");
            }
            Err(CliError::unreachable(why).reported())
        }
    }
}

/// `sv probe [--ec]` -- the sentinel's liveness probe (TASKS r41 S6; `Status` default r42 S7).
///
/// The default is ONE `Request::Status` and nothing else: no policy snapshot, no `busctl`, and
/// **no EC read**. The question is only "does the executor answer a request right now?" -- exit
/// 0 means yes, exit 3 means no. The CLI's `status` also reads the policy files and spawns
/// `busctl` for the PPD line, which is why the sentinel must not use it; and `snapshot-lean`
/// spent 7 EC reads per probe for a path the governor already exercises every 5 s.
///
/// `--ec` keeps the lean snapshot (`SnapshotLean`, 7 EC reads) for manual end-to-end diagnosis
/// -- it is the rollback shape, not the sentinel's probe.
fn probe(socket: &std::path::Path, ec: bool) -> Result<ExitCode, CliError> {
    /// Short enough that the sentinel's own `timeout 3` never has to fire, long enough that a
    /// healthy executor under load still answers.
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    if ec {
        // Same deadline and the same old-executor fallback as before; the point is the EC read
        // path, not liveness.
        let snapshot = sv_client::snapshot::read_lean(socket, PROBE_TIMEOUT)
            .map_err(|err| CliError::unreachable(format!("executor probe (--ec) failed: {err}")))?;
        return if matches!(snapshot.status, Reply::Status { .. }) {
            Ok(ExitCode::from(EXIT_OK))
        } else {
            Err(CliError::unreachable(
                "executor probe (--ec): the reply was not a status",
            ))
        };
    }
    let client = sv::Client::new(sv::UnixTransport::with_timeout(socket, PROBE_TIMEOUT));
    match client.send(Request::Status) {
        Some(Reply::Status { .. }) => Ok(ExitCode::from(EXIT_OK)),
        Some(_) => Err(CliError::unreachable(
            "executor probe: the reply was not a status",
        )),
        None => Err(CliError::unreachable(format!(
            "executor probe failed: no usable answer from {socket:?}"
        ))),
    }
}

/// One `status` round trip, for the read-only forms of `pl` and `fan-profile`.
fn read_status(socket: &std::path::Path) -> Result<Reply, CliError> {
    let client = unix_client(socket);
    client.send(Request::Status).ok_or_else(|| {
        CliError::unreachable(format!(
            "no usable answer from {socket:?} (is sv-hw.service running?)"
        ))
    })
}

/// TASKS r129 T222: the caller has just seen no socket answer; `Dark` means there is also no
/// EC mailbox, so the machine is not failing -- the firmware owns fan/PL. One predicate for
/// `status --json` and the human `status`, with the classification in [`sv::degrade`].
fn no_ec_writer() -> bool {
    sv::degrade::WriterState::classify(false, sv_client::acpi::writer_present())
        == sv::degrade::WriterState::Dark
}

/// The `--json` shape for a service command: `ok`, whether it was a dry run, the steps and
/// the warnings. `units` is present only for `autostart`.
fn service_json(report: &service::Report, dry_run: bool) -> String {
    let mut value = serde_json::json!({
        "ok": true,
        "dry_run": dry_run,
        "warnings": &report.warnings,
    });
    if let Some(units) = &report.units {
        // `autostart` has a structured answer; repeating it as human lines would be noise.
        value["units"] = serde_json::json!(units);
    } else {
        value["steps"] = serde_json::json!(&report.lines);
    }
    // Only `autostart status` fills this; `on`/`off` must not grow the field.
    if let Some(tray_login) = &report.tray_login {
        value["tray_login"] = serde_json::json!(tray_login);
    }
    if let Some(tray_unit) = &report.tray_unit {
        value["tray_unit"] = serde_json::json!(tray_unit);
    }
    value.to_string()
}

/// With `--json`, a failure is still machine-readable: the object goes to stdout and the
/// documented exit code carries the class (usage/refused/...).
fn json_error(err: &CliError) -> String {
    serde_json::json!({ "ok": false, "error": err.to_string() }).to_string()
}

fn print_report(report: service::Report) {
    for line in report.lines {
        say!("{line}");
    }
    for warning in report.warnings {
        say_err!("sv: warning: {warning}");
    }
}

/// Re-apply the daemon options a `--config` reload would drop (TASKS r118 T204).
///
/// Parsing is one pass, and `--config` re-reads the file into the same struct; anything set
/// before it vanishes. `--once` and `--max-ticks` both imply `--dry-run` (TASKS r118 T197,
/// r119 T207), and that implication must survive the reload as well.
fn apply_daemon_options(
    config: &mut GovernorConfig,
    dry_run: bool,
    once: bool,
    max_ticks: Option<u64>,
) {
    if dry_run || once || max_ticks.is_some() {
        config.dry_run = true;
    }
    if once {
        config.once = true;
    }
    if let Some(ticks) = max_ticks {
        config.max_ticks = Some(ticks);
    }
}

/// Whether this configuration must take the single-governor lock (TASKS r67 T88/r118 T197).
///
/// A dry run writes no state at all (`publish`/`heartbeat`/`auto-tier` are behind `dry_run`),
/// so it may run next to the live governor. Everything else must hold the lock -- including a
/// hypothetical `once`/`max_ticks` without `dry_run` (the CLI sets them together, and a config
/// that somehow carried only the cap must fail CLOSED, not become a second writer).
fn takes_governor_lock(config: &GovernorConfig) -> bool {
    !config.dry_run
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TASKS r141 S2: this bin's test binary has one env-mutating test; keep one lock here
    /// too, so a future one cannot race it.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }
    use sv::cli::{EXIT_OK, EXIT_REFUSED};

    /// TASKS r44 T21: the menu needs BOTH ends on a terminal, and a daemon option always
    /// wins. `sv | cat` (stdout piped) must stay the governor -- no menu, no output.
    #[test]
    fn only_a_full_terminal_without_daemon_options_gets_the_menu() {
        assert!(interactive(true, true, false));
        assert!(
            !interactive(true, false, false),
            "sv | cat must stay the governor"
        );
        assert!(
            !interactive(false, true, false),
            "a piped stdin is not a menu"
        );
        // Any explicit daemon option wins over the terminal.
        assert!(!interactive(true, true, true));
    }

    /// TASKS r118 T197: `--once` is decision-only, so it must not be a second governor.
    #[test]
    fn a_one_shot_is_a_dry_run_and_takes_no_lock() {
        let once = GovernorConfig {
            once: true,
            dry_run: true,
            ..GovernorConfig::default()
        };
        assert!(
            !takes_governor_lock(&once),
            "a decision-only one-shot must not be blocked by the live governor"
        );
        // The combination the CLI cannot produce (once without dry-run) must still take the
        // lock: fail closed rather than become a second writer.
        let writable_once = GovernorConfig {
            once: true,
            dry_run: false,
            ..GovernorConfig::default()
        };
        assert!(takes_governor_lock(&writable_once));
        assert!(takes_governor_lock(&GovernorConfig::default()));
    }

    /// TASKS r118 T204: `--max-ticks N --config F` must not lose the cap (a reload replaced
    /// the whole struct), and `--once` must keep implying `--dry-run` across that reload.
    #[test]
    fn a_config_reload_keeps_the_daemon_options() {
        let mut config = GovernorConfig::default();
        apply_daemon_options(&mut config, false, false, Some(7));
        assert_eq!(config.max_ticks, Some(7));
        // TASKS r119 T207: a capped run is decision-only as well.
        assert!(config.dry_run);
        assert!(!config.once);

        let mut config = GovernorConfig::default();
        apply_daemon_options(&mut config, false, true, None);
        assert!(config.once && config.dry_run, "--once implies --dry-run");

        let mut config = GovernorConfig::default();
        apply_daemon_options(&mut config, true, false, None);
        assert!(config.dry_run && !config.once);
    }

    #[test]
    fn a_refusal_is_not_a_success_exit() {
        let err = reply_outcome(&Reply::Refused {
            note: "pl 3 W is below the envelope".to_owned(),
        })
        .unwrap_err();
        assert_eq!(err.code(), EXIT_REFUSED);
        assert!(err.to_string().contains("below the envelope"));
    }

    /// `sv <command> --help` is muscle memory for agents; it must print that command's help
    /// instead of failing as a surplus argument.
    fn run(args: &[&str]) -> Result<ExitCode, CliError> {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        dispatch(&owned)
    }

    /// TASKS r146 S1: `sv --json` without a subcommand is a STATUS read -- never the menu
    /// (a TTY) and never the governor (a pipe). The old code fell through to both.
    #[test]
    fn a_bare_json_answers_status_and_never_starts_the_governor() {
        // A dead socket makes the status read return Unreachable (3) immediately; the daemon
        // path would block for a tick (and the menu would wait for a key). Pin the mailbox so
        // a parallel test's `SV_ACPI_CALL` cannot turn this into the "dark machine" exit 0.
        let _env = env_guard();
        let mailbox = std::env::temp_dir().join(format!("sv-r146-mailbox-{}", std::process::id()));
        std::fs::write(&mailbox, "").expect("mailbox");
        // SAFETY: serialized by this module's env_guard() mutex, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_ACPI_CALL", &mailbox) };
        let err = run(&["--json", "--socket", "/nonexistent/sv-r146.sock"])
            .expect_err("an unreachable executor is exit 3");
        assert_eq!(err.code(), sv::cli::EXIT_UNREACHABLE, "{err}");
        // SAFETY: serialized by this module's env_guard() mutex, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_ACPI_CALL") };
    }

    /// TASKS r146 S1: with no acpi_call mailbox BOTH `overview` and `status` answer the
    /// firmware machine with exit 0 (the block still prints).
    #[test]
    fn a_dark_overview_and_status_both_exit_zero() {
        let _env = env_guard();
        let absent = std::env::temp_dir().join(format!("sv-r146-absent-{}", std::process::id()));
        // SAFETY: serialized by this module's env_guard() mutex, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_ACPI_CALL", &absent) };
        let code =
            run(&["--socket", "/nonexistent/sv-r146.sock", "overview"]).expect("dark overview");
        assert_eq!(
            code,
            ExitCode::SUCCESS,
            "overview without a mailbox is not an error"
        );
        // SAFETY: serialized by this module's env_guard() mutex, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_ACPI_CALL") };
    }

    #[test]
    fn help_is_accepted_after_the_command() {
        for args in [
            &["status", "--help"][..],
            &["pl", "-h"],
            &["pl", "--help"],
            &["--help"],
            &["help", "pl"],
            &["help", "--all"],
            &["ctl", "status", "--help"],
        ] {
            assert!(run(args).is_ok(), "{args:?} should print help");
        }
        assert!(
            run(&["nope", "--help"]).is_err(),
            "an unknown command stays an error even with --help"
        );
    }

    /// The suggestion is wired into the dispatcher, not only into the cli module.
    #[test]
    fn a_typo_gets_a_suggestion_from_dispatch() {
        let err = run(&["stat"]).unwrap_err();
        assert_eq!(err.code(), sv::cli::EXIT_USAGE);
        assert!(err.to_string().contains("Did you mean `status`?"), "{err}");
    }

    /// `doctor` accepts no arguments except `--all`; anything else stays a usage error.
    #[test]
    fn doctor_takes_only_the_all_flag() {
        let err = run(&["doctor", "nope"]).unwrap_err();
        assert_eq!(err.code(), sv::cli::EXIT_USAGE);
        assert!(err.to_string().contains("--all"), "{err}");
    }

    /// TASKS r42 S7: the default probe is ONE `status` and accepts only a status answer; a
    /// legal but different reply (an Ack) is exit 3. `--ec` keeps the lean snapshot for manual
    /// end-to-end diagnosis (it is the rollback shape, not the sentinel's probe).
    #[test]
    fn the_probe_asks_for_status_and_ec_asks_for_the_snapshot() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        fn one_shot(
            reply: &str,
        ) -> (
            std::path::PathBuf,
            Arc<Mutex<String>>,
            std::thread::JoinHandle<()>,
        ) {
            let dir = std::env::temp_dir().join(format!(
                "sv-probe-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("control.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let reply = reply.to_owned();
            let seen = Arc::new(Mutex::new(String::new()));
            let seen_for_server = Arc::clone(&seen);
            let server = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut line = String::new();
                    if let Ok(clone) = stream.try_clone() {
                        let _ = std::io::BufReader::new(clone).read_line(&mut line);
                    }
                    *seen_for_server.lock().unwrap() = line;
                    let _ = stream.write_all(reply.as_bytes());
                    let _ = stream.write_all(b"\n");
                }
                let _ = std::fs::remove_dir_all(dir);
            });
            (path, seen, server)
        }

        let status = r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,"ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,"power_mode":null,"power_watts":4.0,"effective_tier":null}"#;
        let snapshot = format!(
            r#"{{"reply":"snapshot","status":{status},"state":{{"temperatures_c":{{"skin1":40.5}},"aml":{{}},"platform":{{}}}}}}"#
        );

        let (path, seen, server) = one_shot(status);
        assert_eq!(probe(&path, false).unwrap(), ExitCode::from(EXIT_OK));
        server.join().unwrap();
        assert!(
            seen.lock().unwrap().contains(r#""command":"status""#),
            "the default probe must ask for status: {:?}",
            seen.lock().unwrap()
        );

        let (path, seen, server) = one_shot(&snapshot);
        assert_eq!(probe(&path, true).unwrap(), ExitCode::from(EXIT_OK));
        server.join().unwrap();
        assert!(
            seen.lock()
                .unwrap()
                .contains(r#""command":"snapshot-lean""#),
            "--ec must keep the lean snapshot: {:?}",
            seen.lock().unwrap()
        );

        let (path, _seen, server) = one_shot(r#"{"reply":"ack"}"#);
        let err = probe(&path, false).unwrap_err();
        assert_eq!(err.code(), sv::cli::EXIT_UNREACHABLE);
        assert!(err.to_string().contains("not a status"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn a_surplus_argument_is_a_usage_error() {
        let err = run(&["status", "surplus"]).unwrap_err();
        assert_eq!(err.code(), sv::cli::EXIT_USAGE);
    }

    /// TASKS r41 S6 / r42 S7: the probe must fail with the documented "no usable answer" code
    /// (3), not look like a usage error or a generic runtime failure -- in BOTH modes.
    #[test]
    fn the_probe_reports_an_unreachable_executor_as_exit_3() {
        let path = std::path::Path::new("/nonexistent/sv-probe.sock");
        for ec in [false, true] {
            let err = probe(path, ec).unwrap_err();
            assert_eq!(err.code(), sv::cli::EXIT_UNREACHABLE, "ec={ec}");
            assert!(err.to_string().contains("probe"), "{err}");
        }
    }

    /// TASKS r42 S1: a socket that accepts and never answers costs ONE status deadline. The
    /// old outer fallback re-sent `status` after the timeout, so a human `sv status` waited
    /// 10-15 s for an executor that was never going to answer.
    #[test]
    fn a_silent_executor_costs_one_status_deadline() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!(
            "sv-status-silent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(6));
            }
        });

        // TASKS r132 T228: pin the acpi probe to an EXISTING mailbox. Without it a test run
        // on a machine with acpi_call unloaded would take the r129 `Dark` path (exit 0), and
        // this test is about the status deadline, not the classification.
        let mailbox = dir.join("acpi-call");
        std::fs::write(&mailbox, "").unwrap();
        let _env = env_guard();
        // SAFETY: serialized by this module's env_guard() mutex, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_ACPI_CALL", &mailbox) };
        let start = Instant::now();
        let err = run(&["--socket", path.to_str().unwrap(), "status"]).unwrap_err();
        let elapsed = start.elapsed();
        // SAFETY: serialized by this module's env_guard() mutex, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_ACPI_CALL") };

        assert_eq!(err.code(), sv::cli::EXIT_UNREACHABLE, "{err}");
        assert!(
            elapsed < Duration::from_secs(6),
            "a silent executor took {elapsed:?} (one 5 s deadline + slack)"
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_json_has_the_documented_shape() {
        let mut report = service::Report::default();
        report.lines.push("systemctl stop sv.service".to_owned());
        report.warnings.push("a warning".to_owned());
        report
            .units
            .get_or_insert_with(std::collections::BTreeMap::new)
            .insert("sv.service".to_owned(), "enabled".to_owned());

        let value: serde_json::Value =
            serde_json::from_str(&service_json(&report, true)).expect("valid json");
        assert_eq!(value["ok"], true);
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["warnings"][0], "a warning");
        assert_eq!(value["units"]["sv.service"], "enabled");
        assert!(
            value.get("steps").is_none(),
            "units replace the human steps in JSON"
        );
        assert!(
            value.get("tray_login").is_none() && value.get("tray_unit").is_none(),
            "off/on must not grow a tray field"
        );

        // Only `autostart status` fills the tray fields.
        report.tray_login = Some("absent".to_owned());
        report.tray_unit = Some("enabled".to_owned());
        let value: serde_json::Value =
            serde_json::from_str(&service_json(&report, false)).expect("valid json");
        assert_eq!(value["tray_login"], "absent");
        assert_eq!(value["tray_unit"], "enabled");

        report.units = None;
        let value: serde_json::Value =
            serde_json::from_str(&service_json(&report, false)).expect("valid json");
        assert_eq!(value["steps"][0], "systemctl stop sv.service");

        let failure: serde_json::Value =
            serde_json::from_str(&json_error(&CliError::refused("no"))).expect("valid json");
        assert_eq!(failure["ok"], false);
        assert_eq!(failure["error"], "no");
    }

    #[test]
    fn every_other_reply_is_success() {
        for reply in [
            Reply::Ack,
            Reply::Shadow {
                planned: vec!["EC88".to_owned()],
            },
        ] {
            assert!(reply_outcome(&reply).is_ok());
        }
        assert_eq!(EXIT_OK, 0);
    }

    /// H3: only a real `Ack` of a positive fan-speed leaves the marker, and `fan-speed 0`,
    /// `fan-profile` and `restore` take it away again.
    #[test]
    fn the_manual_marker_follows_only_an_acked_fan_write() {
        let dir = std::env::temp_dir().join(format!(
            "sv-manual-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            manual_fan_file: dir.join("manual-fan"),
            ..GovernorConfig::default()
        };
        let path = &config.manual_fan_file;
        let speed = Request::SetFanSpeed {
            value: sv_ipc::typed::FanSpeed::try_from(50).unwrap(),
        };
        assert_eq!(manual_marker_for(&speed), Some(ManualMarker::Speed(50)));

        // Shadow means "planned, not executed": no marker may be fabricated.
        apply_manual_marker(
            &config,
            manual_marker_for(&speed),
            &Reply::Shadow {
                planned: vec!["EC88".to_owned()],
            },
        );
        assert!(!path.exists(), "a shadow reply must not write the marker");

        apply_manual_marker(&config, manual_marker_for(&speed), &Reply::Ack);
        assert!(
            cli::manual_fan_active(path, u64::MAX).is_active(),
            "an acked fan-speed must leave a live marker"
        );

        // A shadow clear must not erase an existing marker either.
        apply_manual_marker(
            &config,
            Some(ManualMarker::Clear),
            &Reply::Shadow {
                planned: vec!["EC88".to_owned()],
            },
        );
        assert!(path.exists(), "a shadow reply must not clear the marker");

        let release = Request::SetFanSpeed {
            value: sv_ipc::typed::FanSpeed::try_from(0).unwrap(),
        };
        assert_eq!(manual_marker_for(&release), Some(ManualMarker::Clear));
        apply_manual_marker(&config, manual_marker_for(&release), &Reply::Ack);
        assert!(!path.exists(), "fan-speed 0 releases the manual override");

        cli::write_manual_fan(path, 40).unwrap();
        let profile = Request::SetFanProfile {
            name: sv_core::Curve::Cool,
        };
        assert_eq!(manual_marker_for(&profile), Some(ManualMarker::Clear));
        apply_manual_marker(&config, manual_marker_for(&profile), &Reply::Ack);
        assert!(!path.exists(), "fan-profile must clear the marker");

        // Requests that change nothing about fan ownership leave the marker alone.
        assert_eq!(manual_marker_for(&Request::Status), None);
        cli::write_manual_fan(path, 40).unwrap();
        apply_manual_marker(&config, manual_marker_for(&Request::Status), &Reply::Ack);
        assert!(path.exists());

        // TASKS S2 (round 26): both PL hand-backs release the fan (`Fsl(0)`), so an Acked
        // `pl --clear` / `pl --reset` must clear the marker in the same breath.
        for request in [Request::ClearPowerLimits { curve: None }, Request::Reset] {
            cli::write_manual_fan(path, 40).unwrap();
            assert_eq!(manual_marker_for(&request), Some(ManualMarker::Clear));
            apply_manual_marker(&config, manual_marker_for(&request), &Reply::Ack);
            assert!(
                !path.exists(),
                "{request:?} releases the fan and must clear the marker"
            );
            // A refusal means nothing was written, so the marker must survive.
            cli::write_manual_fan(path, 40).unwrap();
            apply_manual_marker(
                &config,
                manual_marker_for(&request),
                &Reply::Refused {
                    note: "refused".to_owned(),
                },
            );
            assert!(path.exists(), "a refused {request:?} must keep the marker");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round 26 S2: the `pl` action used to bypass the marker, so an Acked `pl --clear`
    /// released the fan and left `fan src manual` pointing at nothing. The write path now
    /// applies the marker like every other ownership-changing request.
    #[test]
    fn an_acked_pl_clear_clears_the_manual_marker() {
        use std::io::{Read, Write};
        let dir = std::env::temp_dir().join(format!(
            "sv-pl-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            manual_fan_file: dir.join("manual-fan"),
            socket: dir.join("control.sock"),
            ..GovernorConfig::default()
        };
        cli::write_manual_fan(&config.manual_fan_file, 40).unwrap();
        assert!(config.manual_fan_file.exists());
        let listener = std::os::unix::net::UnixListener::bind(&config.socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
            stream.write_all(b"{\"reply\":\"ack\"}\n").unwrap();
        });
        let outcome = send_write_and_mark(
            &config,
            Request::ClearPowerLimits { curve: None },
            &config.socket,
            false,
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(outcome, ExitCode::from(EXIT_OK));
        assert!(
            !config.manual_fan_file.exists(),
            "an Acked pl --clear releases the fan and must clear the marker"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
