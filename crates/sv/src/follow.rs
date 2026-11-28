//! `sv overview --follow` (TASKS r47 T29): the same five lines, re-read on an interval.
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
                )));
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

/// Draw one frame. In place (both ends a terminal), the first frame saves the cursor and
/// every later one restores it and erases to the end of the screen; with a pipe or a
/// redirect nothing but the five overview lines (status sentence + four readings) is written
/// (TASKS r49 T33).
///
/// # Errors
/// Returns the writer's error; the caller treats a closed pipe as a normal stop.
pub fn frame<W: Write>(
    out: &mut W,
    lines: &[String],
    in_place: bool,
    first: bool,
) -> std::io::Result<()> {
    if in_place {
        write!(
            out,
            "{}",
            if first {
                present::SAVE_CURSOR
            } else {
                present::RESTORE_AND_CLEAR
            }
        )?;
    }
    for line in lines {
        writeln!(out, "{line}")?;
    }
    out.flush()
}

/// The `--follow` loop. Runs until the reader closes the pipe (then returns quietly) or the
/// process is killed (Ctrl-C, the usual 130). No raw mode, no input handling.
pub fn run<W: Write>(
    config: &GovernorConfig,
    socket: &Path,
    interval_s: u64,
    in_place: bool,
    style: Style,
    out: &mut W,
) {
    let text = present::text();
    let mut first = true;
    loop {
        let view = cli::present_view(config, socket);
        let lines = present::overview_lines(&view, &text, style);
        if frame(out, &lines, in_place, first).is_err() {
            // `| head` closed the pipe: that is the normal end of a watch-style stream.
            return;
        }
        first = false;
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

    /// §T29/§T33: a terminal gets DECSC/DECRC + erase-to-end; a pipe gets the plain block
    /// and never an escape byte, and each redraw costs at most 8 bytes of control codes.
    #[test]
    fn a_terminal_redraws_in_place_and_a_pipe_just_appends() {
        let lines: Vec<String> = ["  line one", "  line two"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();

        let mut tty = Vec::new();
        frame(&mut tty, &lines, true, true).expect("first frame");
        let first = String::from_utf8(tty).expect("utf8");
        assert!(first.starts_with("\x1b7"), "{first:?}");
        assert_eq!(first, "\x1b7  line one\n  line two\n");
        assert!(!first.contains("\x1b[1A"), "no line counting any more");

        let mut tty = Vec::new();
        frame(&mut tty, &lines, true, false).expect("redraw");
        let again = String::from_utf8(tty).expect("utf8");
        assert!(again.starts_with("\x1b8\x1b[J"), "{again:?}");
        assert!(again.len() - again.trim_start_matches('\x1b').len() <= 8);
        assert_eq!(
            again, "\x1b8\x1b[J  line one\n  line two\n",
            "one 5-byte prefix, no per-line clears"
        );

        let mut pipe = Vec::new();
        frame(&mut pipe, &lines, false, false).expect("pipe frame");
        let text = String::from_utf8(pipe).expect("utf8");
        assert!(!text.contains('\x1b'), "a pipe must stay plain: {text:?}");
        assert_eq!(text, "  line one\n  line two\n");
    }

    /// A short (unreachable) frame needs no special height: the DECRC + erase-to-end wipes
    /// whatever the previous, taller block left behind (TASKS r49 T33).
    #[test]
    fn a_short_frame_erases_a_taller_one() {
        let short = vec!["  ● 执行器不可达".to_owned()];
        let mut out = Vec::new();
        frame(&mut out, &short, true, false).expect("frame");
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "\x1b8\x1b[J  ● 执行器不可达\n"
        );
    }
}
