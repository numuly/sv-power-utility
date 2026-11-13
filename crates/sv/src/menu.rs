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

/// The interactive loop. `input`/`output` are injected so the tests never need a terminal.
///
/// * `1`-`4` call [`cli::set_tier`], `f` toggles [`cli::set_firmware`], `d` prints the
///   existing `sv status` block (no new data source), an empty line re-reads and redraws,
///   `q`/EOF leave.
/// * A write failure is printed on the next line and the loop continues (TASKS r44 §7.2: the
///   exit-code contract does not change because a menu key failed).
/// * The whole block is reprinted after every action: no clear, no cursor movement.
///
/// # Errors
/// Only I/O on the terminal itself (a closed pipe): a policy write error is shown, not fatal.
pub fn run<R: BufRead, W: Write>(
    config: &GovernorConfig,
    socket: &Path,
    input: &mut R,
    out: &mut W,
    style: Style,
) -> Result<(), CliError> {
    let text = present::text();
    render(config, socket, &text, out, style)?;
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
            render(config, socket, &text, out, style)?;
            continue;
        }
        match choice {
            "1" | "2" | "3" | "4" => {
                let index = choice.parse::<usize>().unwrap_or(1).saturating_sub(1);
                if let Some(tier) = TIER_CHOICES.get(index) {
                    if let Err(err) = cli::set_tier(config, tier) {
                        writeln!(out, "{err}")?;
                    }
                }
            }
            "f" => {
                // Read the CURRENT switch from the same policy snapshot the page shows; a
                // missing file is the documented default (`system`), so `f` turns it off.
                let view = cli::present_view(config, socket);
                let on = view.control.name() == Some("system");
                if let Err(err) = cli::set_firmware(config, !on) {
                    writeln!(out, "{err}")?;
                }
            }
            "d" => match cli::status_block(config, socket) {
                Ok(block) => {
                    writeln!(out)?;
                    for row in block.lines() {
                        writeln!(out, "  {row}")?;
                    }
                    writeln!(out)?;
                }
                Err(err) => writeln!(out, "{err}")?,
            },
            "q" | "Q" => break,
            other => writeln!(out, "{}", present::bad_choice(other, &text))?,
        }
        render(config, socket, &text, out, style)?;
    }
    // Leave the cursor on a fresh line after the prompt, like any line-oriented tool.
    writeln!(out)?;
    Ok(())
}

/// The page: title, blank, main line + details, blank, menu, blank, prompt.
fn render<W: Write>(
    config: &GovernorConfig,
    socket: &Path,
    text: &Text,
    out: &mut W,
    style: Style,
) -> Result<(), CliError> {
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
        let mut input = keys.as_bytes();
        let mut out = Vec::new();
        // The real page carries the power band; the tests use the same style.
        run(
            config,
            &config.socket,
            &mut input,
            &mut out,
            Style::plain().with_band(),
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

    /// The page's upper block is `sv overview`, byte for byte (TASKS r44 T21 acceptance).
    #[test]
    fn the_page_upper_block_is_the_overview() {
        let (config, dir) = temp_config();
        let text = drive(&config, "q\n");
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
