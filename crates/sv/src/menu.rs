//! The interactive menu behind a bare `sv` in a terminal (TASKS r44 T21).
//!
//! Line input only: no raw mode, no termios, no new dependency. The words and the layout are
//! the shared presenter's (`sv_client::present`), the writes go through the CLI's one action
//! layer (`cli::set_tier`/`cli::set_firmware`), so this file owns nothing but the loop.
//!
//! Systemd runs bare `sv` with stdin/stdout on `/dev/null`, so it never gets here: the
//! caller decides with [`std::io::IsTerminal`] and a plain `[1-4]/f/d/q` menu is only for a
//! human at a terminal.

use std::io::{BufRead, Write};
use std::path::Path;

use sv_client::present::{self, Style, Text};
use sv_core::GovernorConfig;

use crate::cli::{self, CliError};

/// The menu's `1`-`4`, in the same order as the presenter's `tier_labels`.
const TIER_CHOICES: [&str; 4] = ["auto", "power-saver", "balanced", "performance"];

/// One extra line below the menu: a hint, a write error, or the `d` details block.
enum Note {
    /// A single line, no indent (`未知键 ...`, a write error).
    Line(String),
    /// The `sv status` block, indented two spaces (the `d` key).
    Block(String),
}

/// The interactive loop. `input`/`output` are injected so the tests never need a terminal.
///
/// * `1`-`4` call [`cli::set_tier`], `f` toggles [`cli::set_firmware`], `d` shows the
///   existing `sv status` block (no new data source), an empty line re-reads and redraws,
///   `q`/EOF leave.
/// * A write failure is shown on the next line and the loop continues (TASKS r44 §7.2: the
///   exit-code contract does not change because a menu key failed).
/// * When `in_place` (both ends are a terminal) the page is redrawn where it was: DECSC
///   before the first block, DECRC + erase-to-end-of-screen before every later one (TASKS
///   r49 T33). No line counting, so a wrapped or resized line cannot desync it, and the
///   `d` block or a hint is wiped by the next redraw. With a pipe/redirect it writes no
///   escape at all and simply appends.
///
/// # Errors
/// Only I/O on the terminal itself (a closed pipe): a policy write error is shown, not fatal.
pub fn run<R: BufRead, W: Write>(
    config: &GovernorConfig,
    socket: &Path,
    input: &mut R,
    out: &mut W,
    style: Style,
    in_place: bool,
) -> Result<(), CliError> {
    let text = present::text();
    draw(
        config,
        socket,
        out,
        Frame {
            text: &text,
            style,
            in_place,
            first: true,
            note: None,
        },
    )?;
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let choice = line.trim();
        if choice.is_empty() {
            // TASKS r47 T29: an empty line re-reads and redraws once (it never changes a
            // setting and never exits). `q`/EOF leave; no timed redraw -- it would eat the
            // half-typed line.
            draw(
                config,
                socket,
                out,
                Frame {
                    text: &text,
                    style,
                    in_place,
                    first: false,
                    note: None,
                },
            )?;
            continue;
        }
        let mut note = None;
        match choice {
            "1" | "2" | "3" | "4" => {
                let index = choice.parse::<usize>().unwrap_or(1).saturating_sub(1);
                if let Some(tier) = TIER_CHOICES.get(index) {
                    if let Err(err) = cli::set_tier(config, tier) {
                        note = Some(Note::Line(err.to_string()));
                    }
                }
            }
            "f" => {
                // Read the CURRENT switch from the same policy snapshot the page shows; a
                // missing file is the documented default (`system`), so `f` turns it off.
                let view = cli::present_view(config, socket);
                let on = view.control.name() == Some("system");
                if let Err(err) = cli::set_firmware(config, !on) {
                    note = Some(Note::Line(err.to_string()));
                }
            }
            "d" => {
                note = Some(match cli::status_block(config, socket) {
                    Ok(block) => Note::Block(block),
                    Err(err) => Note::Line(err.to_string()),
                });
            }
            "q" | "Q" => break,
            other => note = Some(Note::Line(present::bad_choice(other, &text))),
        }
        draw(
            config,
            socket,
            out,
            Frame {
                text: &text,
                style,
                in_place,
                first: false,
                note: note.as_ref(),
            },
        )?;
    }
    // Leave the cursor on a fresh line after the prompt, like any line-oriented tool.
    writeln!(out)?;
    Ok(())
}

/// One page's options. `first` distinguishes the single DECSC from every later DECRC: the
/// saved position is the page's top-left corner, so there is nothing to remember ourselves.
struct Frame<'a> {
    text: &'a Text,
    style: Style,
    in_place: bool,
    first: bool,
    note: Option<&'a Note>,
}

/// The page: title, blank, main line + details, blank, menu, blank, [note,] prompt.
fn draw<W: Write>(
    config: &GovernorConfig,
    socket: &Path,
    out: &mut W,
    frame: Frame<'_>,
) -> Result<(), CliError> {
    let Frame {
        text,
        style,
        in_place,
        first,
        note,
    } = frame;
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
    let view = cli::present_view(config, socket);
    writeln!(out, "{}", present::title_line(env!("CARGO_PKG_VERSION")))?;
    writeln!(out)?;
    for line in present::overview_lines(&view, text, style) {
        writeln!(out, "{line}")?;
    }
    writeln!(out)?;
    for line in present::menu_lines(&view, text, style) {
        writeln!(out, "{line}")?;
    }
    writeln!(out)?;
    if let Some(note) = note {
        match note {
            Note::Line(line) => writeln!(out, "{line}")?,
            Note::Block(block) => {
                for row in block.lines() {
                    writeln!(out, "  {row}")?;
                }
                writeln!(out)?;
            }
        }
    }
    write!(out, "{}  {}", text.enter_refresh, present::PROMPT)?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A config whose policy files and socket live in a throwaway directory: a test must
    /// never touch `/var/lib/sv` or the production socket.
    fn temp_config() -> (GovernorConfig, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("sv-menu-{}", sv_client::policy::unique_suffix()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let config = GovernorConfig {
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            fan_source_file: dir.join("fan-source"),
            auto_tier_file: dir.join("auto-tier"),
            manual_fan_file: dir.join("manual-fan"),
            socket: dir.join("control.sock"),
            ..GovernorConfig::default()
        };
        (config, dir)
    }

    fn drive(config: &GovernorConfig, keys: &str) -> String {
        drive_with(config, keys, true)
    }

    /// `in_place=false` is the pipe/redirect shape: the page is appended, no escape byte.
    fn drive_with(config: &GovernorConfig, keys: &str, in_place: bool) -> String {
        let mut input = keys.as_bytes();
        let mut out = Vec::new();
        // The real page carries the power band; the tests use the same style.
        run(
            config,
            &config.socket,
            &mut input,
            &mut out,
            Style::plain().with_band(),
            in_place,
        )
        .expect("menu runs");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn a_tier_key_writes_the_file_and_redraws() {
        let (config, dir) = temp_config();
        let text = drive(&config, "2\nq\n");
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).expect("tier file"),
            "power-saver\n"
        );
        assert!(
            std::fs::read_to_string(&config.mode_file).is_err(),
            "the tier key must not touch the mode file"
        );
        // Two pages: the first, then the redraw with the new tier.
        assert_eq!(text.matches("SV Power Utility").count(), 2, "{text}");
        assert!(
            text.contains("省电") || text.contains("Power saver"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_firmware_key_toggles_the_mode_file() {
        let (config, dir) = temp_config();
        // Missing mode = the documented default `system`, so `f` turns the firmware off.
        drive(&config, "f\nq\n");
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "sv\n"
        );
        // And back on.
        drive(&config, "f\nq\n");
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "system\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eof_exits_after_one_page() {
        let (config, dir) = temp_config();
        let text = drive(&config, "");
        assert_eq!(text.matches("SV Power Utility").count(), 1, "{text}");
        assert!(std::fs::read_to_string(&config.intent_file).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r47 T29: an empty line is a refresh, not an exit, and it writes nothing.
    #[test]
    fn an_empty_line_refreshes_once_without_writing() {
        let (config, dir) = temp_config();
        let text = drive(&config, "\n\nq\n");
        assert_eq!(text.matches("SV Power Utility").count(), 3, "{text}");
        assert!(std::fs::read_to_string(&config.intent_file).is_err());
        assert!(std::fs::read_to_string(&config.mode_file).is_err());
        assert!(
            text.contains("回车=刷新") || text.contains("Enter=refresh"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_key_hints_and_keeps_going() {
        let (config, dir) = temp_config();
        let text = drive(&config, "x\nq\n");
        assert!(
            text.contains("未知键") || text.contains("unknown key"),
            "{text}"
        );
        assert_eq!(text.matches("SV Power Utility").count(), 2, "{text}");
        assert!(std::fs::read_to_string(&config.intent_file).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_tier_key_maps_to_its_choice() {
        for (key, want) in TIER_CHOICES.iter().enumerate() {
            let (config, dir) = temp_config();
            drive(&config, &format!("{}\nq\n", key + 1));
            assert_eq!(
                std::fs::read_to_string(&config.intent_file).expect("tier file"),
                format!("{want}\n")
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// `--dry-run` must not write: the menu uses the same action layer, so it inherits that.
    #[test]
    fn a_dry_run_menu_writes_nothing() {
        let (mut config, dir) = temp_config();
        config.dry_run = true;
        drive(&config, "4\nf\nq\n");
        assert!(std::fs::read_to_string(&config.intent_file).is_err());
        assert!(std::fs::read_to_string(&config.mode_file).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `d` reuses `sv status`; with no executor it reports that and keeps the menu alive.
    #[test]
    fn the_details_key_does_not_abort_when_the_executor_is_absent() {
        let (config, dir) = temp_config();
        let text = drive(&config, "d\nq\n");
        assert_eq!(text.matches("SV Power Utility").count(), 2, "{text}");
        assert_eq!(text.matches(present::PROMPT).count(), 2, "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r49 T33: one DECSC before the first page, one DECRC+erase per redraw, and the
    /// redrawn frame still has exactly one title.
    #[test]
    fn a_redraw_saves_once_and_restores_once() {
        let (config, dir) = temp_config();
        let text = drive(&config, "2\nq\n");
        assert_eq!(text.matches(present::SAVE_CURSOR).count(), 1, "{text:?}");
        assert_eq!(
            text.matches(present::RESTORE_AND_CLEAR).count(),
            1,
            "{text:?}"
        );
        let after = text
            .split_once(present::RESTORE_AND_CLEAR)
            .expect("a redraw")
            .1;
        assert_eq!(
            after.matches("SV Power Utility").count(),
            1,
            "the redrawn frame has one title: {after:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pipe/redirect must never see an escape byte (TASKS r49 T33).
    #[test]
    fn a_pipe_page_has_no_escape_bytes() {
        let (config, dir) = temp_config();
        let text = drive_with(&config, "2\nd\n\nq\n", false);
        assert!(!text.contains('\x1b'), "{text:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `d` block is part of its own frame (visible), and the NEXT redraw starts with
    /// DECRC+erase and carries no note -- so the expansion is wiped (TASKS r49 T33).
    #[test]
    fn the_details_block_lives_in_its_frame_and_is_wiped_by_the_next_redraw() {
        let (config, dir) = temp_config();
        let text = present::text();
        let style = Style::plain().with_band();

        let mut first = Vec::new();
        draw(
            &config,
            &config.socket,
            &mut first,
            Frame {
                text: &text,
                style,
                in_place: true,
                first: true,
                note: None,
            },
        )
        .expect("first page");
        let first = String::from_utf8(first).expect("utf8");
        assert!(first.starts_with(present::SAVE_CURSOR), "{first:?}");

        let mut details = Vec::new();
        let note = Note::Block("executor live\ncontrol sv".to_owned());
        draw(
            &config,
            &config.socket,
            &mut details,
            Frame {
                text: &text,
                style,
                in_place: true,
                first: false,
                note: Some(&note),
            },
        )
        .expect("details frame");
        let details = String::from_utf8(details).expect("utf8");
        assert!(
            details.starts_with(present::RESTORE_AND_CLEAR),
            "{details:?}"
        );
        assert!(
            details.contains("  executor live\n  control sv\n"),
            "the block is indented under the menu: {details:?}"
        );
        assert!(
            details.trim_end().ends_with(present::PROMPT.trim_end()),
            "the prompt is still the last line: {details:?}"
        );

        // The next redraw: same command, no note -> the rows are gone.
        let mut next = Vec::new();
        draw(
            &config,
            &config.socket,
            &mut next,
            Frame {
                text: &text,
                style,
                in_place: true,
                first: false,
                note: None,
            },
        )
        .expect("next page");
        let next = String::from_utf8(next).expect("utf8");
        assert!(next.starts_with(present::RESTORE_AND_CLEAR), "{next:?}");
        assert!(!next.contains("executor live"), "{next:?}");

        // End to end through the loop: `d` then `q` is exactly one save + one redraw.
        let text = drive(&config, "d\nq\n");
        assert_eq!(text.matches(present::SAVE_CURSOR).count(), 1, "{text:?}");
        assert_eq!(
            text.matches(present::RESTORE_AND_CLEAR).count(),
            1,
            "{text:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hint (unknown key) follows the same rule: in its frame, gone on the next redraw.
    #[test]
    fn a_hint_is_wiped_by_the_next_redraw() {
        let (config, dir) = temp_config();
        let text = drive(&config, "x\n\nq\n");
        let frames: Vec<&str> = text.split(present::RESTORE_AND_CLEAR).collect();
        assert_eq!(frames.len(), 3, "{text:?}");
        assert!(frames[1].contains("未知键"), "{:?}", frames[1]);
        assert!(!frames[2].contains("未知键"), "{:?}", frames[2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The page's upper block is `sv overview`, byte for byte (TASKS r44 T21 acceptance).
    #[test]
    fn the_page_upper_block_is_the_overview() {
        let (config, dir) = temp_config();
        // The pipe shape: no DECSC prefix, so the lines are exactly the printed block.
        let text = drive_with(&config, "q\n", false);
        let lines: Vec<&str> = text.lines().collect();
        let overview = present::overview_lines(
            &cli::present_view(&config, &config.socket),
            &present::text(),
            Style::plain().with_band(),
        );
        assert_eq!(&lines[2..2 + overview.len()], overview.as_slice());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
