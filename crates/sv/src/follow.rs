//! `sv overview --follow` (TASKS r47 T29): the same four lines, re-read on an interval.
//!
//! Watch-style, not a TUI: a terminal gets the block redrawn in place (cursor up + clear
//! line, so the screen does not scroll), a pipe gets whole blocks appended with no escape
//! byte at all (`sv overview --follow | tee`), and a closed reader stops the loop quietly.
//! The data path is the menu's: one lean snapshot + the policy snapshot, through the shared
//! presenter.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use sv_client::present::{self, Style};
use sv_core::GovernorConfig;

use crate::cli::{self, CliError};

/// The default interval: the governor's own tick, so a new frame can actually differ.
pub const DEFAULT_INTERVAL_S: u64 = 5;
const MIN_INTERVAL_S: u64 = 1;
const MAX_INTERVAL_S: u64 = 3600;

/// What `sv overview` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// One block, then exit (the r44 behaviour).
    Once,
    /// Re-read every `interval_s` seconds until killed or the reader goes away.
    Follow { interval_s: u64 },
}

/// Parse the overview arguments: nothing, or `--follow [--interval N]`.
///
/// # Errors
/// Usage errors (exit 2): an unknown argument, a missing/duplicate/unparsable interval, an
/// interval outside 1..=3600, or `--interval` without `--follow`.
pub fn parse_args(args: &[String]) -> Result<Mode, CliError> {
    let mut follow = false;
    let mut interval = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--follow" => {
                if follow {
                    return Err(CliError::usage("--follow given twice"));
                }
                follow = true;
                index += 1;
            }
            "--interval" => {
                let raw = args.get(index + 1).ok_or_else(|| {
                    CliError::usage("--interval needs a number of seconds (1-3600)")
                })?;
                if interval.is_some() {
                    return Err(CliError::usage("--interval given twice"));
                }
                interval = Some(parse_interval(raw)?);
                index += 2;
            }
            other if other.starts_with("--interval=") => {
                if interval.is_some() {
                    return Err(CliError::usage("--interval given twice"));
                }
                interval = Some(parse_interval(&other["--interval=".len()..])?);
                index += 1;
            }
            other => {
                return Err(CliError::usage(format!(
                    "overview takes no arguments, or --follow [--interval N], not {other:?}"
                )))
            }
        }
    }
    match (follow, interval) {
        (false, None) => Ok(Mode::Once),
        (false, Some(_)) => Err(CliError::usage("--interval needs --follow")),
        (true, interval) => Ok(Mode::Follow {
            interval_s: interval.unwrap_or(DEFAULT_INTERVAL_S),
        }),
    }
}

fn parse_interval(raw: &str) -> Result<u64, CliError> {
    let seconds = raw.parse::<u64>().map_err(|_| {
        CliError::usage(format!(
            "--interval needs an integer number of seconds (1-3600), got {raw:?}"
        ))
    })?;
    if !(MIN_INTERVAL_S..=MAX_INTERVAL_S).contains(&seconds) {
        return Err(CliError::usage(format!(
            "--interval must be 1..=3600 seconds, got {seconds}"
        )));
    }
    Ok(seconds)
}

/// Draw one frame. A terminal steps back over the previous block and clears each line; a
/// pipe just appends, so a redirected stream never carries an escape byte.
///
/// Returns the block's height, which is what the next frame must step back over (an
/// unreachable executor prints two lines, not four).
///
/// # Errors
/// Returns the writer's error; the caller treats a closed pipe as a normal stop.
pub fn frame<W: Write>(
    out: &mut W,
    lines: &[String],
    tty: bool,
    previous_height: usize,
) -> std::io::Result<usize> {
    if tty && previous_height > 0 {
        for _ in 0..previous_height {
            write!(out, "\x1b[1A\x1b[2K")?;
        }
    }
    for line in lines {
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(lines.len())
}

/// The `--follow` loop. Runs until the reader closes the pipe (then returns quietly) or the
/// process is killed (Ctrl-C, the usual 130). No raw mode, no input handling.
pub fn run<W: Write>(
    config: &GovernorConfig,
    socket: &Path,
    interval_s: u64,
    tty: bool,
    style: Style,
    out: &mut W,
) {
    let text = present::text();
    let mut height = 0;
    loop {
        let view = cli::present_view(config, socket);
        let lines = present::overview_lines(&view, &text, style);
        match frame(out, &lines, tty, height) {
            Ok(printed) => height = printed,
            // `| head` closed the pipe: that is the normal end of a watch-style stream.
            Err(_) => return,
        }
        std::thread::sleep(Duration::from_secs(interval_s));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn the_arguments_default_to_one_block() {
        assert_eq!(parse_args(&[]).expect("no args"), Mode::Once);
        assert_eq!(
            parse_args(&args(&["--follow"])).expect("follow"),
            Mode::Follow {
                interval_s: DEFAULT_INTERVAL_S
            }
        );
        assert_eq!(
            parse_args(&args(&["--follow", "--interval", "30"])).expect("interval"),
            Mode::Follow { interval_s: 30 }
        );
        assert_eq!(
            parse_args(&args(&["--interval=2", "--follow"])).expect("equals form"),
            Mode::Follow { interval_s: 2 }
        );
        assert_eq!(
            parse_args(&args(&["--follow", "--interval", "3600"])).expect("max"),
            Mode::Follow { interval_s: 3600 }
        );
    }

    #[test]
    fn a_bad_interval_is_a_usage_error() {
        for bad in [
            args(&["--follow", "--interval", "0"]),
            args(&["--follow", "--interval", "3601"]),
            args(&["--follow", "--interval", "abc"]),
            args(&["--follow", "--interval", "-1"]),
            args(&["--follow", "--interval"]),
            args(&["--follow", "--interval="]),
            args(&["--interval", "5"]),
            args(&["--follow", "--follow"]),
            args(&["--follow", "--interval", "5", "--interval", "6"]),
            args(&["--json"]),
            args(&["details"]),
        ] {
            let err = parse_args(&bad).expect_err(&format!("{bad:?} must fail"));
            assert_eq!(err.code(), crate::cli::EXIT_USAGE, "{bad:?}: {err}");
        }
    }

    /// §T29: a terminal gets cursor-up + clear-line; a pipe gets the plain block, never an
    /// escape byte, and no blank separators are invented.
    #[test]
    fn a_terminal_redraws_in_place_and_a_pipe_just_appends() {
        let lines: Vec<String> = ["  line one", "  line two"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();

        let mut tty = Vec::new();
        let height = frame(&mut tty, &lines, true, 0).expect("first frame");
        assert_eq!(height, 2);
        assert_eq!(
            String::from_utf8(tty.clone()).expect("utf8"),
            "  line one\n  line two\n"
        );

        let mut tty = Vec::new();
        frame(&mut tty, &lines, true, 2).expect("second frame");
        let text = String::from_utf8(tty).expect("utf8");
        assert_eq!(text.matches("\x1b[1A\x1b[2K").count(), 2, "{text:?}");
        assert!(text.ends_with("  line two\n"), "{text:?}");

        let mut pipe = Vec::new();
        frame(&mut pipe, &lines, false, 2).expect("pipe frame");
        let text = String::from_utf8(pipe).expect("utf8");
        assert!(!text.contains('\x1b'), "a pipe must stay plain: {text:?}");
        assert_eq!(text, "  line one\n  line two\n");
    }

    /// The redraw height is the PREVIOUS block's, so an unreachable two-line frame does not
    /// leave stale lines behind.
    #[test]
    fn the_redraw_height_follows_the_printed_block() {
        let short = vec!["  ● 执行器不可达".to_owned()];
        let mut out = Vec::new();
        let height = frame(&mut out, &short, true, 4).expect("frame");
        assert_eq!(height, 1);
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            format!("{}  ● 执行器不可达\n", "\x1b[1A\x1b[2K".repeat(4))
        );
    }
}
