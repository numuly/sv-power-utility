//! The interactive menu behind a bare `sv` in a terminal (TASKS r44 T21, r50 T35).
//!
//! Line input only: no raw mode, no termios, no new dependency. Input arrives on its own
//! thread (std's blocking `stdin` cannot be cancelled) and the main loop waits on a channel
//! with a 5 s timeout, so the power/temperature line refreshes on its own -- no keypress.
//!
//! Two pages, each with a FIXED height (`Menu`, `Details`); only a key switches them, a
//! refresh never does, so the erase height is constant:
//!
//! * refresh: `ESC 7`, `ESC [nF` up to the page top, every line rewritten as
//!   `ESC [2K` + text, `ESC 8` back to where the cursor was. The prompt line is never
//!   touched, so a half-typed line survives.
//! * key: `ESC [n+1F ESC [J` (the cursor is one line below the prompt after Enter), then the
//!   new page and the prompt.
//!
//! Non-TTY (`in_place=false`) writes no escape byte at all. A terminal that ignores `ESC 8`
//! degrades to "the cursor stays at the start of the prompt line"; the typed text is still
//! there and Enter still works.

use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use sv_client::present::{self, Style, Text, View};
use sv_core::GovernorConfig;

use crate::cli::{self, CliError};

/// The menu's `1`-`4`, in the same order as the presenter's `tier_labels`.
const TIER_CHOICES: [&str; 4] = ["auto", "power-saver", "balanced", "performance"];

/// Refresh period: the governor's own tick, like the tray.
pub const REFRESH_S: u64 = 5;

/// Body height (the prompt is the extra line): title, blank, main, blank, 3 details,
/// hint/blank, 2 menu rows, blank.
const MENU_HEIGHT: usize = 11;
/// Title, blank, main, blank, 9 status rows, blank, `数据: N s 前`, back hint.
const DETAILS_HEIGHT: usize = 15;

/// One thing the loop can wait for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A complete line from the user (without its newline).
    Line(String),
    /// The refresh period passed with no input.
    Timeout,
    /// stdin closed (EOF) or the reader is gone.
    Eof,
}

/// Read stdin on a thread and deliver complete lines. Dropping the sender (EOF) closes the
/// channel, which the loop reads as [`Event::Eof`].
#[must_use]
pub fn spawn_stdin() -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in std::io::stdin().lines() {
            match line {
                Ok(line) => {
                    if sender.send(line).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });
    receiver
}

/// Wait up to `tick` for a line. Split out so the loop can be driven by injected events in
/// the tests (no real clock).
#[must_use]
pub fn wait_event(receiver: &Receiver<String>, tick: Duration) -> Event {
    match receiver.recv_timeout(tick) {
        Ok(line) => Event::Line(line),
        Err(RecvTimeoutError::Timeout) => Event::Timeout,
        Err(RecvTimeoutError::Disconnected) => Event::Eof,
    }
}

/// Which page is on screen. Only a key changes it; a refresh redraws the same one (both
/// pages are rebuilt from the same live read, TASKS r58).
enum Page {
    Menu,
    Details,
}

/// What a key did.
enum Step {
    Exit,
    Stay(Option<String>),
}

/// The loop. `next()` is the event source: production uses [`wait_event`]; tests hand in a
/// script, so no test waits on a real clock or a real terminal.
///
/// # Errors
/// Only I/O on the terminal itself (a closed pipe): a policy write error is a note line.
pub fn run<W: Write, F: FnMut() -> Event>(
    config: &GovernorConfig,
    socket: &Path,
    out: &mut W,
    style: Style,
    in_place: bool,
    mut next: F,
) -> Result<(), CliError> {
    let text = present::text();
    let mut page = Page::Menu;
    let mut note: Option<String> = None;
    // TASKS r60 T56: hold the current view. A key acts on THIS view and then re-reads once;
    // the previous code read a second time inside `apply` for the firmware switch.
    let mut view = cli::present_view(config, socket);

    let body = page_body(&page, &view, &text, style, note.as_deref());
    let mut height = body.len();
    draw_first(out, &body, present::PROMPT, in_place)?;

    loop {
        match next() {
            Event::Eof => break,
            Event::Timeout => {
                // A refresh shows the page without the hint/error note: it has had its few
                // seconds. The stored note is only ever read while building a key's page.
                view = cli::present_view(config, socket);
                let body = page_body(&page, &view, &text, style, None);
                // TASKS r54: a different height cannot be refreshed in place (it would
                // overwrite the prompt); repaint the whole page instead.
                height = refresh_or_repaint(out, &body, height, in_place, present::PROMPT)?;
            }
            Event::Line(line) => {
                // The erase height is the page that is ON SCREEN, not the one we are about
                // to draw (Menu -> Details would otherwise clear 17 lines instead of 12).
                let on_screen = page_height(&page);
                match act(config, &view, &mut page, line.trim(), &text) {
                    Step::Exit => break,
                    Step::Stay(next_note) => note = next_note,
                }
                // One read per key: the action used the view we already had.
                view = cli::present_view(config, socket);
                let body = page_body(&page, &view, &text, style, note.as_deref());
                change_page(out, on_screen, &body, present::PROMPT, in_place)?;
                height = body.len();
            }
        }
    }
    // Leave the cursor on a fresh line after the prompt, like any line-oriented tool.
    writeln!(out)?;
    Ok(())
}

/// Apply one key and switch the page when needed.
fn act(config: &GovernorConfig, view: &View, page: &mut Page, key: &str, text: &Text) -> Step {
    if key.eq_ignore_ascii_case("q") {
        return Step::Exit;
    }
    if key.is_empty() {
        // TASKS r50 T35: an empty line is a no-op (the timer refreshes now); it still
        // redraws once, so the user sees the page react.
        return Step::Stay(None);
    }
    match page {
        Page::Menu => {
            if key.eq_ignore_ascii_case("d") {
                // TASKS r58: the details page is live -- no snapshot, no `数据:` age line;
                // the same refresh timer rebuilds it.
                *page = Page::Details;
                return Step::Stay(None);
            }
            Step::Stay(apply(config, view, key, text))
        }
        Page::Details => {
            if key.eq_ignore_ascii_case("d") {
                *page = Page::Menu;
                return Step::Stay(None);
            }
            // Any other key leaves the snapshot (it is stale the moment something changes):
            // apply the action first, so `2` still does what it says, then go back.
            let note = apply(config, view, key, text);
            *page = Page::Menu;
            Step::Stay(note)
        }
    }
}

/// The one action layer: the same functions the subcommands use.
fn apply(config: &GovernorConfig, view: &View, key: &str, text: &Text) -> Option<String> {
    match key {
        "1" | "2" | "3" | "4" => {
            // TASKS r51 T37: under firmware the tray's radio is disabled, and so are these
            // keys -- no file write, just the same reason the menu line shows. The explicit
            // `sv tier ...` command still works for anyone who means it.
            if let Some(reason) = present::tier_inert(view, text) {
                return Some(reason.to_owned());
            }
            let index = key.parse::<usize>().unwrap_or(1).saturating_sub(1);
            TIER_CHOICES
                .get(index)
                .and_then(|tier| cli::set_tier(config, tier).err())
                .map(|err| err.to_string())
        }
        "f" | "F" => {
            // The CURRENT switch from the view the page is showing; a missing file is the
            // documented default (`system`), so `f` turns it off.
            let on = view.control.name() == Some("system");
            cli::set_firmware(config, !on)
                .err()
                .map(|err| err.to_string())
        }
        other => Some(present::bad_choice(other, text)),
    }
}

fn page_height(page: &Page) -> usize {
    match page {
        Page::Menu => MENU_HEIGHT,
        Page::Details => DETAILS_HEIGHT,
    }
}

/// The current page's body, always exactly its fixed height.
fn page_body(
    page: &Page,
    view: &View,
    text: &Text,
    style: Style,
    note: Option<&str>,
) -> Vec<String> {
    match page {
        Page::Menu => menu_page(view, text, style, note),
        Page::Details => details_page(view, text, style),
    }
}

/// `Menu`: 11 lines (TASKS r57): title, blank, the status SENTENCE, blank, the three
/// readings, blank, the two menu rows, blank. The height never moves; a note (a key hint or
/// an error) takes the blank line before the menu.
fn menu_page(view: &View, text: &Text, style: Style, note: Option<&str>) -> Vec<String> {
    let mut lines = vec![
        present::title_text(env!("CARGO_PKG_VERSION"), style),
        String::new(),
        indent(&present::status_row(view, text, style)),
        String::new(),
    ];
    for row in present::reading_rows(view, text) {
        lines.push(indent(&row));
    }
    lines.push(note.map_or_else(String::new, indent));
    lines.extend(present::menu_lines(view, text, style));
    lines.push(String::new());
    debug_assert_eq!(lines.len(), MENU_HEIGHT);
    lines
}

/// `Details`: 15 lines (TASKS r58): title, blank, the status sentence, blank, the three
/// readings, blank, the temperature detail, blank, limits, record, blank, the `[D]/[Q]`
/// row, blank. Every row is rebuilt on each refresh (no `数据: N s 前`, no English block).
fn details_page(view: &View, text: &Text, style: Style) -> Vec<String> {
    let [power, temp, fan, temps, limits, record] = present::details_page_rows(view, text);
    let mut lines = vec![
        present::title_text(env!("CARGO_PKG_VERSION"), style),
        String::new(),
        indent(&present::status_row(view, text, style)),
        String::new(),
        indent(&power),
        indent(&temp),
        indent(&fan),
        String::new(),
        indent(&temps),
        String::new(),
        indent(&limits),
        indent(&record),
    ];
    lines.push(String::new());
    lines.push(present::details_menu_row(text));
    lines.push(String::new());
    debug_assert_eq!(lines.len(), DETAILS_HEIGHT);
    lines
}

fn indent(line: &str) -> String {
    if line.is_empty() {
        String::new()
    } else {
        format!("  {line}")
    }
}

/// The first page: one DECSC, the body, then the prompt.
fn draw_first<W: Write>(
    out: &mut W,
    body: &[String],
    prompt: &str,
    in_place: bool,
) -> std::io::Result<()> {
    if in_place {
        write!(out, "{}", present::SAVE_CURSOR)?;
    }
    for line in body {
        writeln!(out, "{line}")?;
    }
    write!(out, "{prompt}")?;
    out.flush()
}

/// Refresh in place: save the cursor (it may be mid-typing), go to the page top, rewrite
/// every body line with a line clear, then restore. The prompt line is not touched.
fn refresh<W: Write>(out: &mut W, body: &[String], in_place: bool) -> std::io::Result<()> {
    if !in_place {
        // No cursor control: appending the page again would only spam. The timer is a
        // no-op for a pipe (which never gets here in production).
        return Ok(());
    }
    write!(out, "{}", present::SAVE_CURSOR)?;
    write!(out, "\x1b[{}F", body.len())?;
    for line in body {
        writeln!(out, "\x1b[2K{line}")?;
    }
    write!(out, "{}", present::RESTORE_CURSOR)?;
    out.flush()
}

/// Refresh in place only when the height is unchanged; otherwise repaint the whole page
/// (the prompt included), because a shorter or taller body would leave stale lines or
/// overwrite the prompt.
fn refresh_or_repaint<W: Write>(
    out: &mut W,
    body: &[String],
    previous_height: usize,
    in_place: bool,
    prompt: &str,
) -> std::io::Result<usize> {
    if body.len() == previous_height {
        refresh(out, body, in_place)?;
    } else {
        change_page(out, previous_height, body, prompt, in_place)?;
    }
    Ok(body.len())
}

/// A key redraw: the cursor is on the line below the prompt (Enter was pressed), so clear
/// from the top of the page that is on screen (`old_height` body lines + the prompt) and
/// draw the new page with its prompt.
fn change_page<W: Write>(
    out: &mut W,
    old_height: usize,
    body: &[String],
    prompt: &str,
    in_place: bool,
) -> std::io::Result<()> {
    if in_place {
        write!(out, "\x1b[{}F\x1b[J", old_height + 1)?;
    }
    for line in body {
        writeln!(out, "{line}")?;
    }
    write!(out, "{prompt}")?;
    out.flush()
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
        // The interesting default is the CLOSED LOOP: with no mode file the governor is
        // dormant (`system`) and the tier keys are inert by design (TASKS r51).
        std::fs::write(&config.mode_file, "sv\n").expect("mode file");
        (config, dir)
    }

    /// The keys of a scripted session, one complete line each, then EOF.
    fn events(keys: &str) -> Vec<Event> {
        keys.lines()
            .map(|line| Event::Line(line.to_owned()))
            .chain(std::iter::once(Event::Eof))
            .collect()
    }

    fn drive_with(config: &GovernorConfig, script: Vec<Event>, in_place: bool) -> String {
        let mut out = Vec::new();
        let mut script = script.into_iter();
        run(
            config,
            &config.socket,
            &mut out,
            Style::plain(),
            in_place,
            || script.next().unwrap_or(Event::Eof),
        )
        .expect("menu runs");
        String::from_utf8(out).expect("utf8")
    }

    fn drive(config: &GovernorConfig, keys: &str) -> String {
        drive_with(config, events(keys), true)
    }

    #[test]
    fn a_tier_key_writes_the_file_and_redraws() {
        let (config, dir) = temp_config();
        let text = drive(&config, "2\nq\n");
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).expect("tier file"),
            "power-saver\n"
        );
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "sv\n",
            "the tier key must not touch the mode file"
        );
        // Initial page + one page change after the key.
        assert_eq!(text.matches("SV Power Utility").count(), 2, "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_firmware_key_toggles_the_mode_file() {
        let (config, dir) = temp_config();
        // sv -> firmware
        drive(&config, "f\nq\n");
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "system\n"
        );
        // firmware -> sv
        drive(&config, "f\nq\n");
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "sv\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r51 T37: under firmware the tier keys write nothing and say why; `f` still
    /// switches back, and then the keys work again.
    #[test]
    fn the_tier_keys_are_inert_under_firmware() {
        let (config, dir) = temp_config();
        std::fs::write(&config.mode_file, "system\n").expect("mode file");
        let text = present::text();
        let out = drive(&config, "2\nq\n");
        assert!(
            std::fs::read_to_string(&config.intent_file).is_err(),
            "a tier key under firmware must not write"
        );
        assert!(out.contains(text.tier_inert), "{out:?}");

        // `f` takes the machine back; the same key now writes.
        drive(&config, "f\nq\n");
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "sv\n"
        );
        drive(&config, "2\nq\n");
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).expect("tier file"),
            "power-saver\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unreadable mode file is its own reason (`mode 文件无效时不生效`), and also inert.
    #[test]
    fn the_tier_keys_are_inert_with_an_invalid_mode_file() {
        let (config, dir) = temp_config();
        std::fs::write(&config.mode_file, "s v\n").expect("mode file");
        let text = present::text();
        let out = drive(&config, "2\nq\n");
        assert!(std::fs::read_to_string(&config.intent_file).is_err());
        assert!(out.contains(text.tier_inert_invalid), "{out:?}");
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

    #[test]
    fn eof_exits_after_one_page() {
        let (config, dir) = temp_config();
        let text = drive_with(&config, vec![Event::Eof], true);
        assert_eq!(text.matches("SV Power Utility").count(), 1, "{text}");
        assert!(std::fs::read_to_string(&config.intent_file).is_err());
        assert!(
            text.ends_with('\n'),
            "a clean exit leaves a newline: {text:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r50 T35: an empty line is a no-op; it must not reach the policy writers.
    #[test]
    fn an_empty_line_does_not_write_anything() {
        let (config, dir) = temp_config();
        let text = drive(&config, "\n\nq\n");
        assert!(std::fs::read_to_string(&config.intent_file).is_err());
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "sv\n"
        );
        // Each empty line still redraws the same page (initial + 2).
        assert_eq!(text.matches("SV Power Utility").count(), 3, "{text}");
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--dry-run` must not write: the menu uses the same action layer, so it inherits it.
    #[test]
    fn a_dry_run_menu_writes_nothing() {
        let (mut config, dir) = temp_config();
        config.dry_run = true;
        let before = std::fs::read_to_string(&config.mode_file).expect("mode file");
        drive(&config, "4\nf\nq\n");
        assert!(std::fs::read_to_string(&config.intent_file).is_err());
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            before,
            "the firmware switch must not be written in a dry run"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Both pages have a fixed height (the erase sequence depends on it).
    #[test]
    fn the_two_pages_have_fixed_heights() {
        let (config, dir) = temp_config();
        let text = present::text();
        let style = Style::plain();
        let view = cli::present_view(&config, &config.socket);

        assert_eq!(menu_page(&view, &text, style, None).len(), MENU_HEIGHT);
        assert_eq!(
            menu_page(&view, &text, style, Some("提示: 档位文件无效")).len(),
            MENU_HEIGHT
        );
        let abnormal = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("turbo".to_owned())),
            ..view.clone()
        };
        assert_eq!(menu_page(&abnormal, &text, style, None).len(), MENU_HEIGHT);
        // The details page is the same six rows whether or not the executor answered.
        assert_eq!(details_page(&view, &text, style).len(), DETAILS_HEIGHT);
        let dead = View {
            reachable: false,
            ..view.clone()
        };
        assert_eq!(details_page(&dead, &text, style).len(), DETAILS_HEIGHT);
        // TASKS r58: no `数据:` age line, and the six rows are all `-` when unreachable.
        let page = details_page(&dead, &text, style).join("\n");
        assert!(!page.contains(text.ago), "{page}");
        for label in [
            text.power_label,
            text.temp_label,
            text.fan_label,
            text.skin,
            text.limit_label,
            text.record_label,
        ] {
            assert!(
                page.contains(&format!("{label}  -")),
                "{label} must be `-`: {page}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r50 T35: a timeout rewrites the page body and nothing else -- the prompt (and
    /// anything typed on it) is not touched.
    #[test]
    fn a_timeout_refreshes_the_page_without_the_prompt() {
        let (config, dir) = temp_config();
        let text = drive_with(&config, vec![Event::Timeout, Event::Eof], true);
        let refresh = text
            .rfind(present::SAVE_CURSOR)
            .map(|at| text[at..].trim_end_matches('\n'))
            .expect("a refresh started with DECSC");
        assert!(
            refresh.starts_with(&format!("{}\x1b[{}F", present::SAVE_CURSOR, MENU_HEIGHT)),
            "{refresh:?}"
        );
        assert_eq!(
            refresh.matches("\x1b[2K").count(),
            MENU_HEIGHT,
            "{refresh:?}"
        );
        assert!(refresh.ends_with(present::RESTORE_CURSOR), "{refresh:?}");
        assert!(
            !refresh.contains(present::PROMPT),
            "prompt redrawn: {refresh:?}"
        );
        assert!(!refresh.contains('>'), "prompt redrawn: {refresh:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A key clears from above the prompt and draws the new page in full.
    #[test]
    fn a_key_clears_the_page_from_above_the_prompt() {
        let (config, dir) = temp_config();
        let text = drive_with(&config, events("d\nq\n"), true);
        assert!(
            text.contains(&format!("\x1b[{}F\x1b[J", MENU_HEIGHT + 1)),
            "{text:?}"
        );
        assert_eq!(text.matches("SV Power Utility").count(), 2, "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `d` twice: details, then back to the menu, each as a clean page change.
    #[test]
    fn d_twice_returns_to_the_menu_page() {
        let (config, dir) = temp_config();
        let text = present::text();
        let out = drive_with(&config, events("d\nd\nq\n"), true);
        assert!(
            out.contains(&format!("\x1b[{}F\x1b[J", MENU_HEIGHT + 1)),
            "{out:?}"
        );
        assert!(
            out.contains(&format!("\x1b[{}F\x1b[J", DETAILS_HEIGHT + 1)),
            "{out:?}"
        );
        // The details page has the `[D]` back row; the menu page has the `[F]` row instead.
        assert!(out.contains(&format!("[D] {}", text.back_word)), "{out:?}");
        assert!(out.contains(text.menu_firmware), "{out:?}");
        let details_at = out
            .find(&format!("[D] {}", text.back_word))
            .expect("details page");
        let menu_after = out[details_at..]
            .find(text.menu_firmware)
            .expect("menu page after the details page");
        assert!(menu_after > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The hint is shown once, and the next refresh (which clears notes) drops it.
    #[test]
    fn a_hint_is_shown_once_and_the_refresh_clears_it() {
        let (config, dir) = temp_config();
        let text = present::text();
        let out = drive_with(
            &config,
            vec![Event::Line("x".to_owned()), Event::Timeout, Event::Eof],
            true,
        );
        let needle = present::bad_choice("x", &text);
        assert_eq!(out.matches(&needle).count(), 1, "{out:?}");
        let refresh = out
            .rfind(present::SAVE_CURSOR)
            .map(|at| &out[at..])
            .expect("refresh");
        assert!(!refresh.contains(&needle), "the refresh must not repeat it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r57: `d`/`D`, `f`/`F` and `q`/`Q` are all accepted.
    #[test]
    fn the_menu_keys_are_case_insensitive() {
        let (config, dir) = temp_config();
        // `F` toggles the firmware switch (sv -> system), `D` opens the details page.
        let out = drive(&config, "F\nD\nD\nQ\n");
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "system\n"
        );
        // The details page opened and closed (its heading is always the status sentence).
        let back = format!("[D] {}", present::text().back_word);
        assert_eq!(out.matches(back.as_str()).count(), 1, "{out:?}");
        assert_eq!(out.matches("SV Power Utility").count(), 4, "{out:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r60 T56: the page is rendered from the view it is given -- no read inside.
    #[test]
    fn rendering_uses_the_view_it_is_given() {
        let text = present::text();
        let view = View {
            reachable: true,
            power_w: Some(12.3),
            t_max: Some(30.0),
            claim: "auto:cool".to_owned(),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Missing),
            effective_tier: "balanced".to_owned(),
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            auto_reason: Some("idle".to_owned()),
            ..View::default()
        };
        let page = menu_page(&view, &text, Style::plain(), None).join("\n");
        assert!(page.contains("功率  12.3 W"), "{page}");
        assert!(page.contains("温度  30 °C"), "{page}");
        let details = details_page(&view, &text, Style::plain()).join("\n");
        assert!(details.contains("功率  12.3 W"), "{details}");
        assert!(!details.contains("数据"), "{details}");
    }

    /// TASKS r58: the details page is rebuilt on the timer too (no snapshot, no
    /// `数据:` line), at the same fixed height.
    #[test]
    fn a_timeout_rebuilds_the_details_page() {
        let (config, dir) = temp_config();
        let text = present::text();
        let out = drive_with(
            &config,
            vec![Event::Line("d".to_owned()), Event::Timeout, Event::Eof],
            true,
        );
        assert!(!out.contains(text.ago), "no age line: {out:?}");
        let refresh = out
            .rfind(present::SAVE_CURSOR)
            .map(|at| &out[at..])
            .expect("a refresh");
        assert!(
            refresh.starts_with(&format!("{}\x1b[{}F", present::SAVE_CURSOR, DETAILS_HEIGHT)),
            "{refresh:?}"
        );
        assert_eq!(
            refresh.matches("\x1b[2K").count(),
            DETAILS_HEIGHT,
            "{refresh:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r54: a refresh whose body height changed must repaint the page (clearing the
    /// old height) instead of writing over the prompt.
    #[test]
    fn a_height_change_repaints_instead_of_refreshing() {
        let same = vec!["a".to_owned(), "b".to_owned()];
        let mut out = Vec::new();
        let height = refresh_or_repaint(&mut out, &same, 2, true, "> ").expect("same height");
        assert_eq!(height, 2);
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.starts_with(present::SAVE_CURSOR), "{text:?}");
        assert!(text.contains("\x1b[2F"), "{text:?}");
        assert!(
            !text.contains('>'),
            "a refresh never touches the prompt: {text:?}"
        );

        let taller = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let mut out = Vec::new();
        let height = refresh_or_repaint(&mut out, &taller, 2, true, "> ").expect("height change");
        assert_eq!(height, 3);
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.starts_with("\x1b[3F\x1b[J"), "{text:?}");
        assert!(
            text.ends_with("> "),
            "the page is repainted with its prompt: {text:?}"
        );
        assert!(text.contains("c\n"), "{text:?}");

        // Non-TTY: still no escape byte.
        let mut out = Vec::new();
        refresh_or_repaint(&mut out, &taller, 2, false, "> ").expect("pipe");
        let text = String::from_utf8(out).expect("utf8");
        assert!(!text.contains('\x1b'), "{text:?}");
    }

    /// Non-TTY: zero escape bytes, and a clean exit on `q`.
    #[test]
    fn a_pipe_session_has_no_escape_bytes() {
        let (config, dir) = temp_config();
        let out = drive_with(&config, events("1\nd\nd\n\nx\nq\n"), false);
        assert!(!out.contains('\x1b'), "{out:?}");
        assert!(out.ends_with('\n'), "{out:?}");
        // The pipe form still redraws (appends) the pages it is asked for.
        assert_eq!(out.matches("SV Power Utility").count(), 6, "{out:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The menu page's upper block is the same four lines `sv overview` prints.
    #[test]
    fn the_menu_page_carries_the_overview_line() {
        let (config, dir) = temp_config();
        let out = drive_with(&config, events("q\n"), false);
        let page = cli::present_view(&config, &config.socket);
        let text = present::text();
        // The test env has no executor, so `overview_lines` is short (main + one hint);
        // the page pads the detail area to its fixed three rows. Every line it does have
        // must appear verbatim.
        let lines = present::overview_lines(&page, &text, Style::plain());
        for line in lines {
            assert!(out.contains(&line), "missing {line:?} in {out:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `d` on the details page then `q` exits immediately (no extra page change).
    #[test]
    fn q_from_the_details_page_exits() {
        let (config, dir) = temp_config();
        let out = drive_with(&config, events("d\nq\n"), true);
        assert_eq!(out.matches("SV Power Utility").count(), 2, "{out:?}");
        assert!(out.ends_with('\n'), "{out:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
