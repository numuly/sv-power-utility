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
    /// TASKS r89 T111 / r90 T117: the `h` page. Fixed height, never scrolls; every key but
    /// `q` returns to the menu WITHOUT running an action (a help page must not be a write
    /// surface).
    Help,
    /// TASKS r90 T117: the tray page -- status, show/hide/quit/autostart, all non-blocking.
    Tray,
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
    // TASKS r89 T115: the last 60 samples (5 s x 60 = 5 min) of the hottest reading. In
    // memory only: no file, and the tray has no text row for it.
    let mut trend: Vec<f32> = Vec::with_capacity(TREND_SAMPLES);
    let mut view = cli::present_view(config, socket);
    push_trend(&mut trend, &view);
    // TASKS r60 T56: hold the current view. A key acts on THIS view and then re-reads once;
    // the previous code read a second time inside `apply` for the firmware switch.
    let body = page_body(&page, &view, &text, style, note.as_deref(), &trend);
    let mut height = body.len();
    draw_first(out, &body, present::PROMPT, in_place)?;

    loop {
        match next() {
            Event::Eof => break,
            Event::Timeout => {
                // A refresh shows the page without the hint/error note: it has had its few
                // seconds. The stored note is only ever read while building a key's page.
                view = cli::present_view(config, socket);
                push_trend(&mut trend, &view);
                let body = page_body(&page, &view, &text, style, None, &trend);
                // TASKS r54: a different height cannot be refreshed in place (it would
                // overwrite the prompt); repaint the whole page instead.
                height = refresh_or_repaint(out, &body, height, in_place, present::PROMPT)?;
            }
            Event::Line(line) => {
                // The erase height is the frame that is ON SCREEN (tracked, because the
                // details page can grow a `记录: 已过期` row).
                let on_screen = height;
                match act(config, &view, &mut page, line.trim(), &text) {
                    Step::Exit => break,
                    Step::Stay(next_note) => note = next_note,
                }
                // One read per key: the action used the view we already had.
                view = cli::present_view(config, socket);
                push_trend(&mut trend, &view);
                let body = page_body(&page, &view, &text, style, note.as_deref(), &trend);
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
    if matches!(page, Page::Help) {
        // TASKS r89 T111: the help page is read-only. EVERY key goes back and does nothing --
        // a stray `2` here must not write a tier file.
        *page = Page::Menu;
        return Step::Stay(None);
    }
    // TASKS r90 T117: `h` (or the old `?`) opens the help page from ANY page, and only ever
    // opens help -- it never runs an action.
    if key.eq_ignore_ascii_case("h") || key == "?" {
        *page = Page::Help;
        return Step::Stay(None);
    }
    match page {
        Page::Tray => {
            let note = match key.to_ascii_lowercase().as_str() {
                // `d` returns, like the details page.
                "d" => {
                    *page = Page::Menu;
                    None
                }
                // `s` re-reads the two status lines; the redraw does that anyway.
                "s" => None,
                "o" => Some(run_tray_line("tray show", text)),
                "x" => Some(run_tray_line("tray hide", text)),
                "u" => Some(run_tray_line("tray quit", text)),
                // `a` only SHOWS autostart; on/off are typed (`tray autostart on|off`), the
                // menu does not guess which one you want.
                "a" => None,
                // Everything else on this page is a no-op (防误触).
                _ => None,
            };
            Step::Stay(note)
        }
        Page::Menu => {
            if key.eq_ignore_ascii_case("t") {
                *page = Page::Tray;
                return Step::Stay(None);
            }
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
        // Handled above (it always returns to the menu).
        Page::Help => Step::Stay(None),
    }
}

/// TASKS r89 T111: commands the menu will NOT run. They need root, and the menu never
/// escalates: it prints the exact `sudo sv …` line instead (a stray keypress must not write).
const ROOT_COMMANDS: &[&str] = &[
    "pl",
    "fan-profile",
    "fan-speed",
    "restore",
    "off",
    "on",
    "autostart",
];

/// The one action layer: the same functions the subcommands use.
fn apply(config: &GovernorConfig, view: &View, key: &str, text: &Text) -> Option<String> {
    let verb = key.split_whitespace().next().unwrap_or("");
    if verb == "tray" {
        return Some(run_tray_line(key, text));
    }
    if ROOT_COMMANDS.contains(&verb) {
        // The `/etc/sudoers.d` line says `sudo sv …`; keep the typed text verbatim.
        return Some(format!("{}{}sudo sv {key}", text.needs_root, ""));
    }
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

/// The current page's body, always exactly its fixed height.
fn page_body(
    page: &Page,
    view: &View,
    text: &Text,
    style: Style,
    note: Option<&str>,
    trend: &[f32],
) -> Vec<String> {
    match page {
        Page::Menu => menu_page(view, text, style, note),
        Page::Details => details_page(view, text, style, trend),
        Page::Help => help_page(text, style),
        Page::Tray => tray_page(text, style, note),
    }
}

/// TASKS r90 T117: the `[T]` tray page. Fixed height (<= 12 lines): the tray's own status, its
/// autostart state, one key row, one navigation row. Every action is non-blocking.
fn tray_page(text: &Text, style: Style, note: Option<&str>) -> Vec<String> {
    let status = match run_program(&tray_bin(), &["--status"]) {
        Ok(out) => compact(&out, 62),
        Err(err) => format!("{}{err}", text.failed),
    };
    // `sv-tray autostart status` prints three lines (unit / login entry / app entry). The
    // page has ONE cell for it, so join them and cut them to the width of the cell (T117).
    let autostart = match run_program(&tray_bin(), &["autostart", "status"]) {
        // `autostart status` prints the file paths too; the cell keeps the STATES only.
        Ok(out) => {
            let states = out
                .lines()
                .map(|line| line.split(" (").next().unwrap_or(line).to_owned())
                .map(|line| {
                    line.replace("login entry:", "login")
                        .replace("app entry:", "app")
                        .replace("unit:", "unit")
                })
                .collect::<Vec<_>>()
                .join("\n");
            compact(&states, 62)
        }
        Err(err) => format!("{}{err}", text.failed),
    };
    let lines = vec![
        present::title_text(env!("CARGO_PKG_VERSION"), style),
        String::new(),
        indent(text.tray_word),
        String::new(),
        indent(&format!("[S] {}: {status}", text.tray_status_label)),
        indent(&format!("[A] {}: {autostart}", text.tray_autostart_label)),
        note.map_or_else(String::new, indent),
        indent("[S] 状态  [O] 显示  [X] 隐藏  [U] 退出托盘  [A] 自启"),
        indent(&format!(
            "[D] {}  [H] {}  [Q] {}",
            text.back_word, text.help_title, text.quit_short
        )),
        String::new(),
    ];
    debug_assert!(lines.len() <= TRAY_HEIGHT);
    lines
}

/// The tray page's fixed budget (TASKS r90 T117).
const TRAY_HEIGHT: usize = 12;

/// TASKS r89 T115: the number of samples behind the trend row (5 s x 60 = 5 minutes).
const TREND_SAMPLES: usize = 60;

/// Record this read's hottest temperature (only when the executor answered).
fn push_trend(trend: &mut Vec<f32>, view: &View) {
    if !view.reachable {
        return;
    }
    if let Some(temp) = view.t_max {
        if trend.len() == TREND_SAMPLES {
            trend.remove(0);
        }
        trend.push(temp as f32);
    }
}

/// TASKS r89 T111: the `?` page -- fixed height, <= 80 columns, never scrolls. The body comes
/// from `Text` so both languages describe the same keys.
fn help_page(text: &Text, style: Style) -> Vec<String> {
    let mut lines = vec![
        present::title_text(env!("CARGO_PKG_VERSION"), style),
        String::new(),
        indent(text.help_title),
        String::new(),
    ];
    for line in text.help_lines {
        lines.push(indent(line));
    }
    lines.push(String::new());
    lines.push(indent(&format!(
        "{}    [Q] {}",
        text.help_footer, text.quit_short
    )));
    debug_assert!(lines.len() <= HELP_HEIGHT);
    lines
}

/// The help page's fixed budget (`?` page, TASKS r89 T111): it must fit one screen.
const HELP_HEIGHT: usize = 20;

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
    for row in present::readings_rows(view, text) {
        lines.push(indent(&row));
    }
    lines.push(note.map_or_else(String::new, indent));
    lines.extend(present::menu_lines(view, text, style));
    lines.push(String::new());
    debug_assert_eq!(lines.len(), MENU_HEIGHT);
    lines
}

/// `Details` (TASKS r62): title, blank, the status sentence, blank, the labeled rows,
/// blank, the `[D]/[Q]` row, blank. The row count varies (6 normally, 7 with a stale
/// record, 1 when unreachable), and the run loop's tracked height handles the erase.
fn details_page(view: &View, text: &Text, style: Style, trend: &[f32]) -> Vec<String> {
    let rows = present::details_page_rows_with_trend(view, text, Some(trend));
    let mut lines = vec![
        present::title_text(env!("CARGO_PKG_VERSION"), style),
        String::new(),
        indent(&present::status_row(view, text, style)),
        String::new(),
    ];
    for row in &rows {
        lines.push(indent(row));
    }
    lines.push(String::new());
    lines.push(present::details_menu_row(text));
    lines.push(String::new());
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

// ---------------------------------------------------------------------------
// TASKS r89 T111: the tray, driven without blocking
// ---------------------------------------------------------------------------

/// Which way `tray show` should start the tray. Pure so the three paths are testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayShow {
    /// `sv-tray --status` already says running: do nothing.
    AlreadyRunning,
    /// A persistent user unit exists: run `sv-tray --show` (it clears the remembered hide
    /// and calls `systemctl --user start`; it returns immediately).
    ShowViaTray,
    /// No unit: start a TRANSIENT user unit, so nothing is written to the user's config and
    /// the menu never spawns the blocking foreground form.
    SystemdRun,
}

fn tray_show_plan(running: bool, unit_exists: bool) -> TrayShow {
    if running {
        TrayShow::AlreadyRunning
    } else if unit_exists {
        TrayShow::ShowViaTray
    } else {
        TrayShow::SystemdRun
    }
}

/// The tray binary: `SV_TRAY_BIN` (tests/drills), else the sibling of this executable, else
/// PATH.
fn tray_bin() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("SV_TRAY_BIN") {
        return std::path::PathBuf::from(path);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("sv-tray");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    std::path::PathBuf::from("sv-tray")
}

/// `SV_SYSTEMD_RUN` overrides the binary for tests/drills; production uses `systemd-run`.
fn systemd_run_bin() -> String {
    std::env::var("SV_SYSTEMD_RUN").unwrap_or_else(|_| "systemd-run".to_owned())
}

/// The per-user unit `sv-tray` installs for autostart (`$XDG_CONFIG_HOME`, else `~/.config`).
fn user_unit_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| std::path::PathBuf::from(home).join(".config"))
        })
        .unwrap_or_default();
    base.join("systemd/user/sv-tray.service")
}

/// Run a program and return its trimmed stdout, or the first stderr line (one-line notes).
fn run_program(program: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|err| err.to_string())?;
    if output.status.success() {
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&output.stderr);
        Err(err.lines().next().map_or_else(
            || format!("exit {}", output.status),
            |line| line.trim().to_owned(),
        ))
    }
}

/// One line for the note row: `; ` between parts, truncated so it cannot wrap the page.
fn one_line(parts: &[String]) -> String {
    let joined = parts
        .iter()
        .filter(|part| !part.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    const MAX: usize = 100;
    if joined.chars().count() <= MAX {
        joined
    } else {
        let mut out: String = joined.chars().take(MAX - 1).collect();
        out.push('…');
        out
    }
}

/// One line for a tray-page cell: `; ` between the output's lines, whitespace collapsed,
/// then cut to `max` (TASKS r90 T117).
fn compact(text: &str, max: usize) -> String {
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("; ");
    if joined.is_empty() {
        return "-".to_owned();
    }
    if joined.chars().count() <= max {
        return joined;
    }
    let mut out: String = joined.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn tray_running() -> bool {
    run_program(&tray_bin(), &["--status"]).is_ok_and(|line| line.starts_with("running"))
}

/// Parse and run one `tray …` line (TASKS r89 T111). Never blocks: `show` either calls the
/// non-blocking `sv-tray --show` (a unit exists) or starts a transient user unit.
fn run_tray_line(line: &str, text: &Text) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    let bin = tray_bin();
    let note = match words.get(1).copied() {
        None => one_line(&["tray status|show|hide|quit|autostart on|off|status".to_owned()]),
        Some("status") => match run_program(&bin, &["--status"]) {
            Ok(out) if !out.is_empty() => out,
            Ok(_) => text.unknown.to_owned(),
            Err(err) => format!("{}{err}", text.failed),
        },
        Some("show") => match tray_show_plan(tray_running(), user_unit_path().exists()) {
            TrayShow::AlreadyRunning => text.tray_already.to_owned(),
            TrayShow::ShowViaTray => match run_program(&bin, &["--show"]) {
                Ok(out) if !out.is_empty() => out,
                Ok(_) => "sv-tray --show".to_owned(),
                Err(err) => format!("{}{err}", text.failed),
            },
            TrayShow::SystemdRun => {
                let args = [
                    "--user".to_owned(),
                    "--collect".to_owned(),
                    "--unit=sv-tray-show".to_owned(),
                    bin.display().to_string(),
                    "--show".to_owned(),
                ];
                let program = systemd_run_bin();
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                match run_program(std::path::Path::new(&program), &refs) {
                    Ok(_) => {
                        "systemd-run --user --collect --unit=sv-tray-show sv-tray --show".to_owned()
                    }
                    Err(err) => format!("{}{err}", text.failed),
                }
            }
        },
        Some("hide") => match run_program(&bin, &["--hide"]) {
            Ok(_) => "sv-tray --hide".to_owned(),
            Err(err) => format!("{}{err}", text.failed),
        },
        Some("quit") => match run_program(&bin, &["--quit"]) {
            Ok(_) => "sv-tray --quit".to_owned(),
            Err(err) => format!("{}{err}", text.failed),
        },
        Some("autostart") => match words.get(2).copied() {
            Some(sub @ ("on" | "off" | "status")) => match run_program(&bin, &["autostart", sub]) {
                Ok(out) if !out.is_empty() => out,
                Ok(_) => format!("sv-tray autostart {sub}"),
                Err(err) => format!("{}{err}", text.failed),
            },
            _ => format!("{}sv-tray autostart on|off|status", text.failed),
        },
        Some(other) => format!("{}tray {other}", text.failed),
    };
    one_line(&[note])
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

    /// `SV_TRAY_BIN`/`SV_SYSTEMD_RUN`/`XDG_CONFIG_HOME` are process-global: serialize every
    /// test that touches them.
    static TRAY_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A fake `sv-tray` that records its argv and answers `--status` from `FAKE_TRAY_STATUS`.
    fn fake_tray(dir: &Path) -> (PathBuf, PathBuf) {
        let log = dir.join("tray.log");
        let bin = dir.join("sv-tray");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/bash\necho \"$*\" >> {log:?}\n\nfor a in \"$@\"; do\n  if [ \"$a\" = \"--status\" ]; then echo \"${{FAKE_TRAY_STATUS:-not running (visible at next login)}}\"; exit 0; fi\ndone\necho ok\n",
                log = log.display()
            ),
        )
        .expect("fake tray");
        let mut perms = std::fs::metadata(&bin).expect("stat").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&bin, perms).expect("chmod");
        (bin, log)
    }

    fn fake_systemd_run(dir: &Path) -> (PathBuf, PathBuf) {
        let log = dir.join("systemd-run.log");
        let bin = dir.join("systemd-run");
        std::fs::write(
            &bin,
            format!("#!/bin/bash\necho \"$*\" >> {log:?}\n", log = log.display()),
        )
        .expect("fake systemd-run");
        let mut perms = std::fs::metadata(&bin).expect("stat").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&bin, perms).expect("chmod");
        (bin, log)
    }

    /// TASKS r89 T111: `?` opens the help page, and a stray tier key on it only goes back.
    #[test]
    fn the_help_page_never_writes_and_returns_on_any_key() {
        let (config, dir) = temp_config();
        let text = drive(&config, "?\n2\nq\n");
        assert!(text.contains("Help") || text.contains("帮助"), "{text}");
        assert!(
            !config.intent_file.exists(),
            "a key on the help page must not write the tier file"
        );
        // `?` (one page change) + `2` (one more) + the initial page.
        assert_eq!(text.matches("SV Power Utility").count(), 3, "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fake executor that answers every request with one `Status` reply, so the menu sees a
    /// REACHABLE view (the details page then renders its rows).
    fn serve_status(path: &Path) -> std::thread::JoinHandle<()> {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::os::unix::net::UnixListener::bind(path).expect("bind fake socket");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let Ok(reader) = stream.try_clone() else {
                    continue;
                };
                let mut line = String::new();
                let _ = BufReader::new(reader).read_line(&mut line);
                // `read_lean` asks for `snapshot-lean`; answer with a full Snapshot so the
                // view is reachable without exercising the old-executor fallback. Built with
                // serde_json: the protocol is ONE line, and a raw string with newlines would
                // be truncated by the client's line read (that is how this test first failed).
                let status = serde_json::json!({
                    "reply": "status", "mode": "live", "authoritative": true,
                    "ppd": null, "ppd_error": null, "fan": "auto:quiet",
                    "profile_config": {}, "limits": {"pl1": 17, "pl2": 17},
                    "limits_known": true, "pl_mode": "envelope", "power_mode": null,
                    "power_watts": 3.0, "power_window_s": null, "effective_tier": "balanced"
                });
                let state = serde_json::json!({
                    "temperatures_c": {"skin1": 30.0, "skin2": 29.0, "vr": 33.0,
                                       "memory": 31.0, "charger1": 30.0},
                    "aml": {}, "platform": {}
                });
                let reply = if line.contains(r#""command":"snapshot-lean""#) {
                    serde_json::json!({"reply": "snapshot", "status": status, "state": state})
                } else if line.contains(r#""command":"state""#) {
                    serde_json::json!({"reply": "state", "state": state})
                } else {
                    status
                }
                .to_string();
                let _ = writeln!(stream, "{}", reply);
            }
        })
    }

    /// The details page carries the three T111 rows.
    #[test]
    fn the_details_page_shows_control_power_and_epp() {
        let (config, dir) = temp_config();
        let server = serve_status(&config.socket);
        let text = drive(&config, "d\nq\n");
        for needle in ["控制", "电源", "EPP"] {
            assert!(text.contains(needle), "{needle} missing in {text}");
        }
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Root commands are answered with the sudo line and write nothing.
    #[test]
    fn a_root_command_only_prints_the_sudo_line() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("mode"), "sv\n").expect("mode");
        let before = std::fs::read_to_string(&config.mode_file).expect("mode");
        let text = drive(&config, "restore\npl 10\nfan-speed 40\nq\n");
        assert!(text.contains("sudo sv restore"), "{text}");
        assert!(text.contains("sudo sv pl 10"), "{text}");
        assert!(text.contains("sudo sv fan-speed 40"), "{text}");
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode"),
            before,
            "the menu must not write for a root command"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `tray show` with NO user unit must start a transient unit, never the blocking form.
    #[test]
    fn tray_show_without_a_unit_uses_systemd_run() {
        let _guard = TRAY_ENV.lock().unwrap_or_else(|err| err.into_inner());
        let (config, dir) = temp_config();
        let (tray, tray_log) = fake_tray(&dir);
        let (systemd_run, systemd_log) = fake_systemd_run(&dir);
        std::env::set_var("SV_TRAY_BIN", &tray);
        std::env::set_var("SV_SYSTEMD_RUN", &systemd_run);
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let text = drive(&config, "tray show\nq\n");
        std::env::remove_var("SV_TRAY_BIN");
        std::env::remove_var("SV_SYSTEMD_RUN");
        std::env::remove_var("XDG_CONFIG_HOME");
        let ran = std::fs::read_to_string(&systemd_log).unwrap_or_default();
        assert!(ran.contains("--unit=sv-tray-show"), "{ran}");
        let tray_calls = std::fs::read_to_string(&tray_log).unwrap_or_default();
        assert!(
            !tray_calls.lines().any(|line| line == "--show"),
            "the blocking `sv-tray --show` must not be spawned without a unit: {tray_calls}"
        );
        assert!(text.contains("sv-tray-show"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With a user unit, `sv-tray --show` is the path (it is non-blocking).
    #[test]
    fn tray_show_with_a_unit_calls_sv_tray_show() {
        let _guard = TRAY_ENV.lock().unwrap_or_else(|err| err.into_inner());
        let (config, dir) = temp_config();
        let (tray, tray_log) = fake_tray(&dir);
        let (systemd_run, systemd_log) = fake_systemd_run(&dir);
        let unit = dir.join("systemd/user/sv-tray.service");
        std::fs::create_dir_all(unit.parent().expect("parent")).expect("unit dir");
        std::fs::write(&unit, "[Unit]\n").expect("unit");
        std::env::set_var("SV_TRAY_BIN", &tray);
        std::env::set_var("SV_SYSTEMD_RUN", &systemd_run);
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let _text = drive(&config, "tray show\nq\n");
        std::env::remove_var("SV_TRAY_BIN");
        std::env::remove_var("SV_SYSTEMD_RUN");
        std::env::remove_var("XDG_CONFIG_HOME");
        let tray_calls = std::fs::read_to_string(&tray_log).unwrap_or_default();
        assert!(
            tray_calls.lines().any(|line| line == "--show"),
            "with a unit the non-blocking `sv-tray --show` is used: {tray_calls}"
        );
        assert!(
            !std::fs::read_to_string(&systemd_log)
                .unwrap_or_default()
                .contains("sv-tray-show"),
            "a transient unit must NOT be used when the user unit exists"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `tray status` reports the tray's own line, and `already running` short-circuits show.
    #[test]
    fn tray_status_and_already_running() {
        let _guard = TRAY_ENV.lock().unwrap_or_else(|err| err.into_inner());
        let (config, dir) = temp_config();
        let (tray, _tray_log) = fake_tray(&dir);
        std::env::set_var("SV_TRAY_BIN", &tray);
        std::env::set_var("FAKE_TRAY_STATUS", "running");
        let text = drive(&config, "tray status\ntray show\nq\n");
        std::env::remove_var("SV_TRAY_BIN");
        std::env::remove_var("FAKE_TRAY_STATUS");
        assert!(text.contains("running"), "{text}");
        assert!(
            text.contains("already running") || text.contains("已在运行"),
            "show must not start a second tray: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r89 T115: the details page carries the in-memory trend after a few refreshes.
    #[test]
    fn the_details_page_grows_a_trend_row() {
        let (config, dir) = temp_config();
        let server = serve_status(&config.socket);
        let text = present::text();
        let out = drive_with(
            &config,
            vec![
                Event::Timeout,
                Event::Timeout,
                Event::Line("d".to_owned()),
                Event::Line("q".to_owned()),
                Event::Eof,
            ],
            true,
        );
        assert!(out.contains(&format!("{}:", text.trend_label)), "{out}");
        assert!(
            out.chars().any(|c| ('▁'..='█').contains(&c)),
            "a sparkline block must be drawn: {out}"
        );
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r89 T115: the ring keeps the last 60 samples (5 min at the 5 s refresh).
    #[test]
    fn the_trend_keeps_the_last_sixty_samples() {
        let mut trend: Vec<f32> = Vec::new();
        for value in 0..100 {
            let mut view = View {
                reachable: true,
                t_max: Some(f64::from(value)),
                ..View::default()
            };
            view.t_max = Some(f64::from(value));
            push_trend(&mut trend, &view);
        }
        assert_eq!(trend.len(), TREND_SAMPLES, "the ring is capped at 60");
        assert_eq!(trend.first(), Some(&40.0), "the oldest samples are dropped");
        assert_eq!(trend.last(), Some(&99.0));
    }

    /// TASKS r90 T117: `h` (not just `?`) opens the help page, and any key there returns.
    #[test]
    fn the_help_key_is_h_on_every_page() {
        let (config, dir) = temp_config();
        let text = drive(&config, "h\n2\nq\n");
        assert!(text.contains("Help") || text.contains("帮助"), "{text}");
        assert!(
            !config.intent_file.exists(),
            "a key on the help page must not write the tier file"
        );
        // `h` opens it even from the details page.
        let text = drive(&config, "d\nh\nq\n");
        assert!(text.contains("Help") || text.contains("帮助"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r90 T117: `t` opens the tray page; its keys are the tray verbs, non-blocking;
    /// `d` returns and any other key does nothing.
    #[test]
    fn the_tray_page_drives_the_tray_and_does_nothing_else() {
        let _guard = TRAY_ENV.lock().unwrap_or_else(|err| err.into_inner());
        let (config, dir) = temp_config();
        let (tray, tray_log) = fake_tray(&dir);
        std::env::set_var("SV_TRAY_BIN", &tray);
        std::env::set_var("FAKE_TRAY_STATUS", "running");
        let text = drive(&config, "t\ns\no\nx\nu\nz\nd\nq\n");
        std::env::remove_var("SV_TRAY_BIN");
        std::env::remove_var("FAKE_TRAY_STATUS");
        assert!(text.contains("状态: running"), "the status line: {text}");
        let calls = std::fs::read_to_string(&tray_log).unwrap_or_default();
        for verb in ["--status", "--hide", "--quit"] {
            assert!(
                calls.lines().any(|line| line == verb),
                "{verb} was not sent: {calls}"
            );
        }
        // The fake says `running`, so `o` short-circuits instead of starting a second tray.
        assert!(
            text.contains("已在运行") || text.contains("already running"),
            "{text}"
        );
        assert!(
            !calls.lines().any(|line| line == "--show"),
            "a running tray must not be started twice: {calls}"
        );
        assert!(
            !calls
                .lines()
                .any(|line| line.starts_with("autostart on") || line.starts_with("autostart off")),
            "the tray page must not guess autostart on/off: {calls}"
        );
        assert!(
            !config.intent_file.exists(),
            "nothing on the tray page may write a tier file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The pure three-way plan.
    #[test]
    fn tray_show_plan_is_three_way() {
        assert_eq!(tray_show_plan(true, true), TrayShow::AlreadyRunning);
        assert_eq!(tray_show_plan(true, false), TrayShow::AlreadyRunning);
        assert_eq!(tray_show_plan(false, true), TrayShow::ShowViaTray);
        assert_eq!(tray_show_plan(false, false), TrayShow::SystemdRun);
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
        // TASKS r62: the page height follows its row count (the loop tracks it).
        // TASKS r89 T115: a REACHABLE view gets one more row, the trend.
        let live = View {
            reachable: true,
            ..view.clone()
        };
        let rows = present::details_page_rows(&live, &text).len();
        assert_eq!(
            details_page(&live, &text, style, &[]).len(),
            4 + rows + 1 + 3,
            "one extra trend row (r89 T115)"
        );
        let dead = View {
            reachable: false,
            ..view.clone()
        };
        let page = details_page(&dead, &text, style, &[]);
        assert_eq!(page.len(), 4 + 1 + 3);
        let flat = page.join("\n");
        assert!(flat.contains(text.unreachable_readings), "{flat}");
        assert!(!flat.contains(" s 前"), "{flat}");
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
        let details_height = details_page(
            &cli::present_view(&config, &config.socket),
            &text,
            Style::plain(),
            &[],
        )
        .len();
        let out = drive_with(&config, events("d\nd\nq\n"), true);
        assert!(
            out.contains(&format!("\x1b[{}F\x1b[J", MENU_HEIGHT + 1)),
            "{out:?}"
        );
        assert!(
            out.contains(&format!("\x1b[{}F\x1b[J", details_height + 1)),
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
            // TASKS r81: an `auto:` claim alone no longer prints as the EC curve.
            fan_source: Some(sv_core::FanSource::Released),
            fan_source_source: Some(sv_core::PolicySource::File),
            ..View::default()
        };
        let page = menu_page(&view, &text, Style::plain(), None).join("\n");
        assert!(page.contains("功率:     12.3 W"), "{page}");
        // TASKS r66 T81: the reading is the hottest EC part, and says so.
        assert!(page.contains("最高部件: 30 °C"), "{page}");
        let details = details_page(&view, &text, Style::plain(), &[]).join("\n");
        assert!(details.contains("功率: 12.3 W"), "{details}");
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
        assert!(!out.contains(" s 前"), "no age line: {out:?}");
        let details_height = details_page(
            &cli::present_view(&config, &config.socket),
            &text,
            Style::plain(),
            &[],
        )
        .len();
        let refresh = out
            .rfind(present::SAVE_CURSOR)
            .map(|at| &out[at..])
            .expect("a refresh");
        assert!(
            refresh.starts_with(&format!("{}\x1b[{}F", present::SAVE_CURSOR, details_height)),
            "{refresh:?}"
        );
        assert_eq!(
            refresh.matches("\x1b[2K").count(),
            details_height,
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
