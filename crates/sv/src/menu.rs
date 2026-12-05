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

/// TASKS r147 S2: the platform decision. Test builds assume an SV1 unless a test explicitly
/// points `SV_PLATFORM_RECORD` at a fake record, so the menu's existing fixtures do not depend
/// on the developer machine's DMI. Production always reads the real chain.
fn platform_state() -> sv_core::platform::PlatformRead {
    #[cfg(test)]
    if std::env::var_os("SV_PLATFORM_RECORD").is_none() {
        return sv_core::platform::PlatformRead::assumed();
    }
    sv_client::platform::read()
}
use crate::service;

/// The menu's `1`-`4`, in the same order as the presenter's `tier_labels`.
const TIER_CHOICES: [&str; 4] = ["auto", "power-saver", "balanced", "performance"];

/// Refresh period: the governor's own tick, like the tray.
pub const REFRESH_S: u64 = 5;

/// TASKS r175 S1: a forgotten interactive menu exits after 5 minutes without a key.
/// `REFRESH_S * 60` = 300 s. Only the interactive menu loop uses this; no other subcommand,
/// no daemon, no `--once`/`--max-ticks` path.
pub const MENU_IDLE_TICKS: u64 = 60;

/// The narrowest terminal the menu draws on: the English tier row is exactly this wide
/// (TASKS r95 T128). Below it, print the READ-ONLY overview instead (r131 T221), not the
/// menu -- the command still answers.
pub const MIN_COLS: usize = 64;

/// Width used for pipes and for a terminal that will not answer `TIOCGWINSZ`.
pub const DEFAULT_COLS: usize = 80;

/// The terminal's columns, or `None` when stdin is not a terminal. `rustix` is a safe
/// wrapper over `ioctl(TIOCGWINSZ)`: this crate forbids `unsafe`.
#[must_use]
pub fn terminal_width() -> Option<usize> {
    rustix::termios::tcgetwinsize(std::io::stdin())
        .ok()
        .map(|size| usize::from(size.ws_col))
        .filter(|cols| *cols > 0)
}

/// The number of PHYSICAL rows a body occupies at `cols` (a long line soft-wraps).
#[must_use]
pub fn physical_height(body: &[String], cols: usize) -> usize {
    let cols = cols.max(1);
    body.iter()
        .map(|line| {
            let width = present::display_width(&present::strip_ansi(line)).max(1);
            width.div_ceil(cols)
        })
        .sum()
}

/// Truncate one line to `cols` cells, with `…` for what was cut. A coloured line that fits
/// is returned untouched; a cut one is returned plain (the escapes cannot be split safely).
fn fit_line(line: &str, cols: usize) -> String {
    let plain = present::strip_ansi(line);
    if present::display_width(&plain) <= cols {
        return line.to_owned();
    }
    let mut out = String::new();
    let mut width = 0;
    for ch in plain.chars() {
        let cell = present::display_width(&ch.to_string());
        if width + cell + 1 > cols {
            break;
        }
        out.push(ch);
        width += cell;
    }
    out.push('…');
    out
}

/// Body height (the prompt is the extra line): title, blank, main, blank, 4 readings
/// (TASKS r95 T129), hint/blank, 3 menu rows (TASKS r98 T134), blank.
const MENU_HEIGHT: usize = 13;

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
#[allow(clippy::too_many_arguments)] // the two probes are parameters on purpose (r132/r134)
pub fn run<W: Write, F: FnMut() -> Event>(
    config: &GovernorConfig,
    socket: &Path,
    out: &mut W,
    style: Style,
    in_place: bool,
    acpi_present: impl Fn() -> bool,
    cpu_c: impl Fn() -> Option<i32>,
    mut next: F,
) -> Result<(), CliError> {
    let text = present::text();
    let mut page = Page::Menu;
    let mut note: Option<String> = None;
    // TASKS r92 T120: the tray's LOGIN autostart, read ONCE here and again after each `t`
    // (the menu must not spawn `sv-tray autostart status` on every 5 s refresh).
    let mut tray_autostart = read_tray_autostart();
    // TASKS r95 T128: the terminal's width is asked once here and again on every tick; a
    // pipe (and a terminal that will not answer) uses 80.
    let mut cols = if in_place {
        terminal_width().unwrap_or(DEFAULT_COLS)
    } else {
        DEFAULT_COLS
    };
    // TASKS r134 T231: the CPU temperature is a REAL sysfs read in `present_view_with`, so
    // the menu takes it from the caller too. Otherwise a test's "unchanged frame" depends on
    // whether the package temperature moved between two reads.
    // TASKS r138 S5: an interactive read must not block the menu for the CLI's 5 s. The tray's
    // menu uses the same 140 ms budget; 250 ms is the same order and still covers a healthy
    // executor (one status + one state). `busctl` keeps its own 2 s cap.
    let read_view = || {
        let mut view = cli::present_view_quick(config, socket, acpi_present());
        view.cpu_c = cpu_c();
        view
    };
    let mut view = read_view();
    view.tray_autostart = tray_autostart;
    // TASKS r147 S2: the same platform decision (and the same sentence) the tray uses.
    let platform_of = || present::platform_notice(&platform_state(), &text);
    let mut platform_note = platform_of();
    let mut platform_blocked = !platform_state().may_drive();
    // TASKS r60 T56: hold the current view. A key acts on THIS view and then re-reads once;
    // the previous code read a second time inside `apply` for the firmware switch.
    let body = page_body(
        &page,
        &view,
        &text,
        style,
        note.as_deref().or(platform_note.as_deref()),
        cols,
        platform_blocked,
    );
    let mut height = physical_height(&body, cols);
    let mut last_body = body.clone();
    // TASKS r175 S1: consecutive refreshes with no key. A `Line` resets it; EOF/`q` exit
    // independently of this count.
    let mut idle_ticks: u64 = 0;
    draw_first(out, &body, present::PROMPT, in_place)?;

    loop {
        match next() {
            Event::Eof => break,
            Event::Timeout => {
                // A refresh shows the page without the hint/error note: it has had its few
                // seconds. The stored note is only ever read while building a key's page.
                view = read_view();
                view.tray_autostart = tray_autostart;
                platform_note = platform_of();
                platform_blocked = !platform_state().may_drive();
                let new_cols = if in_place {
                    terminal_width().unwrap_or(DEFAULT_COLS)
                } else {
                    DEFAULT_COLS
                };
                let body = page_body(
                    &page,
                    &view,
                    &text,
                    style,
                    platform_note.as_deref(),
                    new_cols,
                    platform_blocked,
                );
                if new_cols != cols {
                    // TASKS r95 T128: the old height belongs to the old width. Do not walk
                    // up by it; erase the body from the prompt and redraw.
                    repaint_from_prompt(out, height, &body, present::PROMPT, in_place)?;
                    cols = new_cols;
                    height = physical_height(&body, cols);
                } else if body == last_body {
                    // TASKS r98 T133: identical frame -> write NOTHING. The static title is
                    // not touched, so its dim grey cannot flicker.
                } else {
                    let new_height = physical_height(&body, cols);
                    let one_row_each = body
                        .iter()
                        .all(|line| present::display_width(&present::strip_ansi(line)) <= cols);
                    if new_height == height && one_row_each {
                        refresh_changed(out, &last_body, &body, height, in_place)?;
                        height = new_height;
                    } else {
                        repaint_from_prompt(out, height, &body, present::PROMPT, in_place)?;
                        height = new_height;
                    }
                }
                last_body = body;
                // Count only a refresh that actually ran; a key resets this below.
                idle_ticks += 1;
                if idle_ticks >= MENU_IDLE_TICKS {
                    writeln!(out, "{}", text.menu_idle_exit)?;
                    break;
                }
            }
            Event::Line(line) => {
                idle_ticks = 0;
                // The erase height is the frame that is ON SCREEN (tracked, because the
                // details page can grow a `记录: 已过期` row).
                let on_screen = height;
                match act(
                    config,
                    &view,
                    &mut page,
                    line.trim(),
                    &text,
                    &mut tray_autostart,
                    cols,
                ) {
                    Step::Exit => break,
                    Step::Stay(next_note) => note = next_note,
                }
                // One read per key: the action used the view we already had.
                view = read_view();
                view.tray_autostart = tray_autostart;
                platform_note = platform_of();
                platform_blocked = !platform_state().may_drive();
                let body = page_body(
                    &page,
                    &view,
                    &text,
                    style,
                    note.as_deref().or(platform_note.as_deref()),
                    cols,
                    platform_blocked,
                );
                // TASKS r95 T128: the prompt itself may have soft-wrapped while typing.
                let prompt_width = (present::PROMPT.len() + present::display_width(&line)).max(1);
                let prompt_lines = prompt_width.div_ceil(cols.max(1)).max(1);
                change_page(
                    out,
                    on_screen,
                    prompt_lines,
                    &body,
                    present::PROMPT,
                    in_place,
                )?;
                height = physical_height(&body, cols);
                last_body = body;
            }
        }
    }
    // Leave the cursor on a fresh line after the prompt, like any line-oriented tool.
    writeln!(out)?;
    Ok(())
}

/// Apply one key and switch the page when needed.
fn act(
    config: &GovernorConfig,
    view: &View,
    page: &mut Page,
    key: &str,
    text: &Text,
    tray_autostart: &mut Option<bool>,
    cols: usize,
) -> Step {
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
            // TASKS r92 T120: `t` is ONE toggle -- the tray's login autostart. It runs
            // `sv-tray autostart on|off` (per-user unit), never `sv autostart` (the machine's
            // system units, which need root). Only the menu shows it, so only the menu acts
            // on it; elsewhere it is just another unknown key.
            if key.eq_ignore_ascii_case("t") {
                let (state, note) = toggle_tray_autostart(config, *tray_autostart, text, cols);
                *tray_autostart = state;
                return Step::Stay(Some(note));
            }
            // TASKS r98 T134: `r` toggles the turbo policy, but only when sv owns the lever on
            // AC. The other two states are shown AND explained, never written.
            if key.eq_ignore_ascii_case("r") {
                // TASKS r147 S2: a write action on an unsupported platform is refused with
                // the same sentence; the key stays inert instead of writing a policy file.
                let platform = platform_state();
                if !platform.may_drive() {
                    return Step::Stay(present::platform_notice(&platform, text));
                }
                return Step::Stay(Some(run_turbo(config, view, text)));
            }
            if key.eq_ignore_ascii_case("d") {
                // TASKS r58: the details page is live -- no snapshot, no `数据:` age line;
                // the same refresh timer rebuilds it.
                *page = Page::Details;
                return Step::Stay(None);
            }
            Step::Stay(apply(config, view, key, text, false))
        }
        Page::Details => {
            if key.eq_ignore_ascii_case("d") {
                *page = Page::Menu;
                return Step::Stay(None);
            }
            // Any other key leaves the snapshot (it is stale the moment something changes):
            // apply the action first, so `2` still does what it says, then go back.
            let note = apply(config, view, key, text, true);
            *page = Page::Menu;
            Step::Stay(note)
        }
    }
}

/// TASKS r89 T111: commands the menu will NOT run because they need root. The menu never
/// escalates: it prints the exact `sudo sv …` line instead (a stray keypress must not write).
///
/// TASKS r138 S5: only the WRITE forms need root. `sv pl`, `sv fan-profile`,
/// `sv fan-profile list`, `sv autostart [status]` are ordinary reads that a normal user can
/// run (measured); the old first-word check refused them all.
fn needs_root(verb: &str, args: &[&str]) -> bool {
    match verb {
        "fan-speed" | "restore" | "off" | "on" => true,
        "pl" => !args.is_empty(),
        "fan-profile" => !matches!(args, [] | ["list"]),
        "autostart" => !matches!(args, [] | ["status"]),
        _ => false,
    }
}

/// The one action layer: the same functions the subcommands use.
fn apply(
    config: &GovernorConfig,
    view: &View,
    key: &str,
    text: &Text,
    details_page: bool,
) -> Option<String> {
    let mut parts = key.split_whitespace();
    let verb = parts.next().unwrap_or("");
    let args: Vec<&str> = parts.collect();
    // TASKS r147 S2: the only write keys here are the tier digits, `f` (firmware) and any
    // typed write command; all of them are refused (with the reason) on a platform this
    // build does not drive. `t` (tray login autostart) is not a machine write.
    if matches!(verb, "1" | "2" | "3" | "4" | "f")
        || crate::cli::writes_machine(
            verb,
            &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        )
    {
        let platform = platform_state();
        if !platform.may_drive() {
            return present::platform_notice(&platform, text);
        }
    }
    if needs_root(verb, &args) {
        // The `/etc/sudoers.d` line says `sudo sv …`; keep the typed text verbatim.
        return Some(format!("{}{}sudo sv {key}", text.needs_root, ""));
    }
    // TASKS r138 S5: the read-only forms answer from the view the menu already holds -- no
    // root prompt, no new EC read. `autostart status` is system-manager state, not the view.
    match (verb, args.as_slice()) {
        ("pl", []) => {
            let known = view.limits.is_some() || view.pl_mode.is_some();
            return Some(cli::format_pl(view.limits, view.pl_mode.as_deref(), known));
        }
        ("fan-profile", []) => return Some(cli::format_fan_claim(&view.claim)),
        ("fan-profile", ["list"]) => {
            return Some(format!("{} · {}", text.quiet, text.cool));
        }
        ("autostart", []) | ("autostart", ["status"]) => {
            return Some(match service::autostart(Some("status"), config.dry_run) {
                Ok(report) => report.lines.join(" · "),
                Err(err) => err.to_string(),
            });
        }
        _ => {}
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
            // TASKS r132 T228: with no acpi_call the firmware already owns fan/PL; the switch
            // would only move EPP/turbo ownership, which its label does not say. Explain it
            // and write nothing (the same predicate the tray uses).
            if let Some(note) = present::firmware_inert(view, text) {
                return Some(note.to_owned());
            }
            // TASKS r118 T199: the SAME predicate the tray uses, so the two UIs cannot write
            // opposite modes for the same displayed state. An invalid mode file shows
            // "firmware" and repairs to `system`; a missing file is the default `system`, so
            // `f` opens the closed loop.
            let mode = present::firmware_toggle_write(&view.control);
            cli::set_firmware(config, mode == "system")
                .err()
                .map(|err| err.to_string())
        }
        other => Some(present::bad_choice(other, text, details_page)),
    }
}

/// The current page's body, always exactly its fixed height.
fn page_body(
    page: &Page,
    view: &View,
    text: &Text,
    style: Style,
    note: Option<&str>,
    cols: usize,
    blocked: bool,
) -> Vec<String> {
    match page {
        Page::Menu => menu_page_platform(view, text, style, note, cols, blocked),
        Page::Details => details_page(view, text, style, cols),
    }
}

/// `Menu`: 11 lines (TASKS r57): title, blank, the status SENTENCE, blank, the three
/// readings, blank, the two menu rows, blank. The height never moves; a note (a key hint or
/// an error) takes the blank line before the menu.
#[cfg(test)]
fn menu_page(
    view: &View,
    text: &Text,
    style: Style,
    note: Option<&str>,
    cols: usize,
) -> Vec<String> {
    menu_page_platform(view, text, style, note, cols, false)
}

fn menu_page_platform(
    view: &View,
    text: &Text,
    style: Style,
    note: Option<&str>,
    cols: usize,
    blocked: bool,
) -> Vec<String> {
    // TASKS r102 T140: title, the four readings, then the bold state sentence, the note,
    // then the action rows. `sv overview` and the tray keep status-first (they do not use
    // this page).
    let mut lines = vec![
        present::title_text(env!("CARGO_PKG_VERSION"), style),
        String::new(),
    ];
    for row in present::readings_rows(view, text) {
        lines.push(indent(&row));
    }
    lines.push(String::new());
    lines.push(indent(&fit_line(
        &present::status_row(view, text, style),
        cols - 2,
    )));
    lines.push(note.map_or_else(String::new, |note| indent(&fit_line(note, cols - 2))));
    lines.extend(present::menu_lines_platform(
        view, text, style, cols, blocked,
    ));
    lines.push(String::new());
    debug_assert_eq!(lines.len(), MENU_HEIGHT);
    lines
}

/// `Details` (TASKS r62): title, blank, the status sentence, blank, the labeled rows,
/// blank, the `[D]/[Q]` row, blank. The labeled rows are 8 (9 with a stale record) and 1
/// when the executor is unreachable; the run loop's tracked height handles the erase.
fn details_page(view: &View, text: &Text, style: Style, cols: usize) -> Vec<String> {
    let rows = present::details_page_rows(view, text);
    let mut lines = vec![
        present::title_text(env!("CARGO_PKG_VERSION"), style),
        String::new(),
        indent(&fit_line(&present::status_row(view, text, style), cols - 2)),
        String::new(),
    ];
    for row in &rows {
        lines.push(indent(row));
    }
    lines.push(String::new());
    lines.push(present::details_menu_row(view, text));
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

/// Erase the old body from the prompt row and redraw body + prompt in full. Used when the
/// physical height or the terminal width changed: the old height may not describe the new
/// frame (TASKS r95 T128).
fn repaint_from_prompt<W: Write>(
    out: &mut W,
    old_height: usize,
    body: &[String],
    prompt: &str,
    in_place: bool,
) -> std::io::Result<()> {
    if in_place {
        write!(out, "\x1b[{}F\x1b[J", old_height)?;
    }
    for line in body {
        writeln!(out, "{line}")?;
    }
    write!(out, "{prompt}")?;
    out.flush()
}

/// Rewrite ONLY the logical rows whose text changed (TASKS r98 T133). The caller guarantees
/// one physical row per line; unchanged rows are skipped with a cursor move, not a clear.
fn refresh_changed<W: Write>(
    out: &mut W,
    old: &[String],
    new: &[String],
    height: usize,
    in_place: bool,
) -> std::io::Result<()> {
    if !in_place {
        return Ok(());
    }
    debug_assert_eq!(old.len(), new.len());
    write!(out, "{}", present::SAVE_CURSOR)?;
    write!(out, "\x1b[{}F", height)?;
    for (before, after) in old.iter().zip(new) {
        // `ESC[1B` keeps the column; `\r` resets it so a short changed line cannot leave a
        // tail of the old text to its left (and a skipped row still starts at column 0 next).
        write!(out, "\r")?;
        if before != after {
            write!(out, "\x1b[2K{after}")?;
        }
        write!(out, "\x1b[1B")?;
    }
    write!(out, "{}", present::RESTORE_CURSOR)?;
    out.flush()
}

/// A key redraw: the cursor is on the line below the prompt (Enter was pressed), so clear
/// from the top of the page that is on screen (`old_height` body rows + the prompt's own
/// physical rows) and draw the new page with its prompt.
fn change_page<W: Write>(
    out: &mut W,
    old_height: usize,
    prompt_lines: usize,
    body: &[String],
    prompt: &str,
    in_place: bool,
) -> std::io::Result<()> {
    if in_place {
        write!(out, "\x1b[{}F\x1b[J", old_height + prompt_lines)?;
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

/// The tray binary: `SV_TRAY_BIN` (tests/drills), else the sibling of this executable, else
/// PATH.
pub(crate) fn tray_bin() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("SV_TRAY_BIN") {
        return std::path::PathBuf::from(path);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("sv-tray");
        if sibling.exists() {
            return sibling;
        }
    }
    std::path::PathBuf::from("sv-tray")
}

/// Run a program and return its trimmed stdout, or the first stderr line (one-line notes).
fn run_program(program: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|err| err.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        let err = String::from_utf8_lossy(&output.stderr);
        Err(err.lines().next().map_or_else(
            || format!("exit {}", output.status),
            |line| line.trim().to_owned(),
        ))
    }
}

/// TASKS r92 T120: read the tray's login autostart ONCE. `sv-tray autostart status` prints
/// `unit: enabled|disabled|not-installed …` first; only that word decides 开/关.
/// `None` = the tray could not be asked (the menu then renders `(?)`).
fn read_tray_autostart() -> Option<bool> {
    let out = run_program(&tray_bin(), &["autostart", "status"]).ok()?;
    let first = out.lines().next()?.trim();
    let word = first
        .strip_prefix("unit:")
        .unwrap_or(first)
        .split_whitespace()
        .next()
        .unwrap_or("");
    // `enabled` is 开; every other word the unit reports (`disabled`, `not-installed`, …)
    // is 关. `None` only when the tray itself could not be asked.
    Some(word == "enabled")
}

/// TASKS r98 T134: the `r` key. Refuse with the reason in firmware mode, on the auto tier,
/// on battery outside an sv manual tier, and with an unknown power state; otherwise flip
/// on/off and return its note (r186 battery freedom, r187 keeps this client in sync).
fn run_turbo(config: &GovernorConfig, view: &View, text: &Text) -> String {
    if view.control.source == sv_core::PolicySource::Invalid {
        return text.turbo_note_mode_invalid.to_owned();
    }
    // TASKS r105 T145: the auto tier is sv-managed; a manual request is preserved but not
    // applied until tiers 2-4. Check before battery so the reason names the tier.
    if view.control.name() == Some("sv") && view.tier.name() == Some("auto") {
        return text.turbo_note_auto_tier.to_owned();
    }
    // r186 S1: a manual tier under sv keeps on/off on battery; mode=system still refuses.
    if view.on_ac == Some(false)
        && !(view.control.name() == Some("sv")
            && view.tier.name().is_some_and(|name| name != "auto"))
    {
        return text.turbo_note_battery.to_owned();
    }
    // TASKS r132 T228: turbo is a policy file plus the die-only safety line, so it still
    // works with no acpi_call. Only a SILENT executor (a mailbox that exists) is unknown.
    if (!view.reachable && !view.no_ec_writer) || view.on_ac.is_none() {
        return text.turbo_note_unknown.to_owned();
    }
    // r184 S1: manual tiers only toggle on/off; `auto` is an auto-tier state and never a
    // choice here. Resolve through the effective tier so a stale pin cannot be flipped.
    let next = match view.effective_turbo_onoff() {
        sv_core::Turbo::Off => sv_core::Turbo::On,
        _ => sv_core::Turbo::Off,
    };
    if config.dry_run {
        return turbo_note(next, text).to_owned();
    }
    match sv_client::policy::write_policy_file(&config.turbo_file, next.name()) {
        Ok(()) => turbo_note(next, text).to_owned(),
        Err(err) => format!("{}: {err}", text.turbo_label),
    }
}

fn turbo_note(value: sv_core::Turbo, text: &Text) -> &'static str {
    match value {
        sv_core::Turbo::Auto => text.turbo_note_auto,
        sv_core::Turbo::On => text.turbo_note_on,
        sv_core::Turbo::Off => text.turbo_note_off,
    }
}

/// Flip the tray's login autostart and return the new cached state + the note row.
/// A failed command keeps the old state and shows the reason (TASKS r92 T120).
fn toggle_tray_autostart(
    config: &GovernorConfig,
    current: Option<bool>,
    text: &Text,
    cols: usize,
) -> (Option<bool>, String) {
    let want = !current.unwrap_or(false);
    // TASKS r138 S5: `--dry-run` must cover EVERY key. `f`/`r`/`1-4` obeyed it; `t` ran
    // `sv-tray autostart` for real.
    if config.dry_run {
        let note = if want {
            text.tray_autostart_dry_on
        } else {
            text.tray_autostart_dry_off
        };
        return (current, note.to_owned());
    }
    let verb = if want { "on" } else { "off" };
    match run_program(&tray_bin(), &["autostart", verb]) {
        Ok(_) => {
            let state = read_tray_autostart().or(Some(want));
            let note = if want {
                format!("{}: {}", text.tray_autostart_word, text.on_word)
            } else {
                let full = format!(
                    "{}: {}{}",
                    text.tray_autostart_word, text.off_word, text.tray_autostart_off_note
                );
                // TASKS r95 T128: the full English note is 79 cells, too wide for 64-79;
                // use the short tail rather than letting the line wrap.
                if 2 + present::display_width(&full) <= cols {
                    full
                } else {
                    format!(
                        "{}: {}{}{}",
                        text.tray_autostart_word,
                        text.off_word,
                        text.paren_gap,
                        text.tray_autostart_off_short
                    )
                }
            };
            (state, note)
        }
        Err(err) => (current, format!("{}: {err}", text.tray_autostart_word)),
    }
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
            turbo_file: dir.join("turbo"),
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
        drive_with_probe(config, script, in_place, true)
    }

    fn drive_with_probe(
        config: &GovernorConfig,
        script: Vec<Event>,
        in_place: bool,
        acpi_present: bool,
    ) -> String {
        drive_with_cpu(config, script, in_place, acpi_present, || Some(33))
    }

    fn drive_with_cpu<C: Fn() -> Option<i32>>(
        config: &GovernorConfig,
        script: Vec<Event>,
        in_place: bool,
        acpi_present: bool,
        cpu_c: C,
    ) -> String {
        // Every menu run reads the tray's autostart once, and `SV_TRAY_BIN` is process-global:
        // hold the same lock the tray tests use, and point an unset override at a path that
        // does not exist (the read then answers `None` instead of spawning the real tray).
        // TASKS r141 S2: ONE env lock for the whole test binary (the fake tray binary and
        // the fake AC node are both process-global).
        let _env = crate::test_env::lock();
        let restore = std::env::var_os("SV_TRAY_BIN");
        if restore.is_none() {
            // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            unsafe { std::env::set_var("SV_TRAY_BIN", "/nonexistent/sv-tray") };
        }
        let out = drive_unlocked_with(config, script, in_place, acpi_present, cpu_c);
        if restore.is_none() {
            // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            unsafe { std::env::remove_var("SV_TRAY_BIN") };
        }
        out
    }

    /// The loop itself; the caller already holds [`TRAY_ENV`] and set the env it wants.
    fn drive_unlocked(config: &GovernorConfig, script: Vec<Event>, in_place: bool) -> String {
        drive_unlocked_probe(config, script, in_place, true)
    }

    /// TASKS r132 T228: the acpi probe is a parameter now, so a test can model a Live menu
    /// (`true`, the default) or a dark one (`false`) regardless of the host's module state.
    fn drive_unlocked_probe(
        config: &GovernorConfig,
        script: Vec<Event>,
        in_place: bool,
        acpi_present: bool,
    ) -> String {
        drive_unlocked_with(config, script, in_place, acpi_present, || Some(33))
    }

    /// TASKS r134 T231: the CPU provider is injected, so no menu test reads the real sysfs.
    fn drive_unlocked_with<C: Fn() -> Option<i32>>(
        config: &GovernorConfig,
        script: Vec<Event>,
        in_place: bool,
        acpi_present: bool,
        cpu_c: C,
    ) -> String {
        let mut out = Vec::new();
        let mut script = script.into_iter();
        run(
            config,
            &config.socket,
            &mut out,
            Style::plain(),
            in_place,
            move || acpi_present,
            cpu_c,
            || script.next().unwrap_or(Event::Eof),
        )
        .expect("menu runs");
        String::from_utf8(out).expect("utf8")
    }

    fn drive(config: &GovernorConfig, keys: &str) -> String {
        drive_with(config, events(keys), true)
    }

    /// A fake `sv-tray`: records its argv, keeps the autostart state in a file (so `on` is
    /// visible to the next `status`), and can fail on demand (`FAKE_TRAY_FAIL=1`).
    fn fake_tray(dir: &Path) -> (PathBuf, PathBuf) {
        let log = dir.join("tray.log");
        let state = dir.join("tray-autostart.state");
        let bin = dir.join("sv-tray");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/bash
                 echo \"$*\" >> {log:?}
                 if [ \"$1\" = \"autostart\" ]; then
                   if [ -n \"${{FAKE_TRAY_FAIL:-}}\" ] && [ \"$2\" != \"status\" ]; then
                     echo \"boom\" >&2
                     exit 1
                   fi
                   case \"$2\" in
                     status) echo \"unit: $(cat {state:?} 2>/dev/null || echo not-installed) / inactive (/tmp/x)\" ;;
                     on|off) printf '%s' \"$([ \"$2\" = on ] && echo enabled || echo disabled)\" > {state:?} ;;
                   esac
                   exit 0
                 fi
                 echo ok
",
                log = log.display(),
                state = state.display()
            ),
        )
        .expect("fake tray");
        let mut perms = std::fs::metadata(&bin).expect("stat").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&bin, perms).expect("chmod");
        (bin, log)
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
        let out = drive(&config, "d\nq\n");
        let t = present::text();
        for needle in [t.control_label, t.power_source_label, t.epp_label] {
            assert!(out.contains(needle), "{needle} missing in {out}");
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

    /// TASKS r92 T120: `t` flips ONLY the tray's login autostart (`sv-tray autostart`), with
    /// one note per direction; the menu row follows the state on the next redraw.
    #[test]
    fn t_toggles_the_tray_login_autostart() {
        let _guard = crate::test_env::lock();
        let (config, dir) = temp_config();
        let (tray, tray_log) = fake_tray(&dir);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_TRAY_BIN", &tray) };
        let text = present::text();
        let out = drive_unlocked(&config, events("t\nt\nq\n"), true);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_TRAY_BIN") };

        let calls = std::fs::read_to_string(&tray_log).unwrap_or_default();
        assert!(
            calls.lines().any(|line| line == "autostart on"),
            "the first `t` turns it on: {calls}"
        );
        assert!(
            calls.lines().any(|line| line == "autostart off"),
            "the second `t` turns it off: {calls}"
        );
        assert!(
            !calls.contains("sv autostart") && !calls.contains("--status"),
            "only the tray's own autostart is touched: {calls}"
        );
        assert_eq!(
            calls
                .lines()
                .filter(|line| *line == "autostart status")
                .count(),
            3,
            "once at startup + once after each toggle (never per refresh): {calls}"
        );
        assert!(
            out.contains(&format!("{}: {}", text.tray_autostart_word, text.on_word)),
            "the on note: {out}"
        );
        assert!(
            out.contains(&format!(
                "{}: {}{}",
                text.tray_autostart_word, text.off_word, text.tray_autostart_off_note
            )),
            "the off note: {out}"
        );
        // The first screen says off (not installed), the redraw after `t` says on.
        assert!(out.contains(&format!(
            "[T] {}{}({})",
            text.tray_word_short, text.paren_gap, text.off_word
        )));
        assert!(out.contains(&format!(
            "[T] {}{}({})",
            text.tray_word_short, text.paren_gap, text.on_word
        )));
        assert!(
            !config.intent_file.exists(),
            "the toggle must not write a tier file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r92 T120: `h`, `?` and `tray status` are no longer menu commands. `h`/`?` are
    /// unknown keys and `tray status` is not run (the tray CLI stays, the menu does not call
    /// it).
    #[test]
    fn the_old_help_and_tray_commands_are_gone() {
        let _guard = crate::test_env::lock();
        let (config, dir) = temp_config();
        let (tray, tray_log) = fake_tray(&dir);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_TRAY_BIN", &tray) };
        let text = present::text();
        let out = drive_unlocked(&config, events("h\n?\ntray status\nq\n"), true);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_TRAY_BIN") };
        assert!(
            out.matches(text.bad_choice).count() >= 3,
            "h, ? and `tray status` are all unknown keys: {out}"
        );
        let calls = std::fs::read_to_string(&tray_log).unwrap_or_default();
        assert!(
            !calls.split_whitespace().any(|word| word == "--status"),
            "the menu must not run `tray status` any more: {calls}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r175 S1: sixty refreshes (5 min) without a key close a forgotten menu.
    #[test]
    fn the_interactive_menu_exits_after_five_idle_minutes() {
        let (config, dir) = temp_config();
        let note = present::text().menu_idle_exit;
        let mut short: Vec<Event> = vec![Event::Timeout; MENU_IDLE_TICKS as usize - 1];
        short.push(Event::Eof);
        let out = drive_with(&config, short, true);
        assert!(!out.contains(note), "59 refreshes must not exit: {out}");

        let long: Vec<Event> = vec![Event::Timeout; MENU_IDLE_TICKS as usize];
        let out = drive_with(&config, long, true);
        // `drive_with` unwraps run()'s Result, so a successful exit here is exit code 0.
        assert_eq!(
            out.matches(note).count(),
            1,
            "the 60th refresh prints one plain exit note: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r175 S1: ANY line -- even an unknown key or an empty one -- resets the counter.
    #[test]
    fn any_key_resets_the_idle_counter() {
        let (config, dir) = temp_config();
        let note = present::text().menu_idle_exit;
        for key in ["x", ""] {
            let mut script: Vec<Event> = vec![Event::Timeout; MENU_IDLE_TICKS as usize - 1];
            script.push(Event::Line(key.to_owned()));
            script.extend(vec![Event::Timeout; MENU_IDLE_TICKS as usize - 1]);
            script.push(Event::Eof);
            let out = drive_with(&config, script.clone(), true);
            assert!(
                !out.contains(note),
                "{key:?} must reset the count (59 after it is not enough): {out}"
            );
            // One refresh more does exit -- the counter was really reset, not disabled.
            *script.last_mut().unwrap() = Event::Timeout;
            let out = drive_with(&config, script, true);
            assert!(out.contains(note), "the next refresh exits: {out}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r175 S1: `q` and EOF still win at any idle count, even with more timeouts
    /// queued behind them (those would trigger the note if the loop kept running).
    #[test]
    fn q_and_eof_beat_the_idle_counter() {
        let (config, dir) = temp_config();
        let note = present::text().menu_idle_exit;
        for end in [Event::Line("q".to_owned()), Event::Eof] {
            let mut script: Vec<Event> = vec![Event::Timeout; MENU_IDLE_TICKS as usize - 1];
            script.push(end.clone());
            script.extend(vec![Event::Timeout; MENU_IDLE_TICKS as usize + 1]);
            let out = drive_with(&config, script, true);
            assert!(
                !out.contains(note),
                "{end:?} exits immediately, no idle note: {out}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r92 T120: the autostart state is read at startup and after a `t` only -- a 5 s
    /// refresh must not spawn `sv-tray`.
    #[test]
    fn a_refresh_does_not_spawn_the_tray() {
        let _guard = crate::test_env::lock();
        let (config, dir) = temp_config();
        let (tray, tray_log) = fake_tray(&dir);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_TRAY_BIN", &tray) };
        let out = drive_unlocked(
            &config,
            vec![
                Event::Timeout,
                Event::Timeout,
                Event::Line("q".to_owned()),
                Event::Eof,
            ],
            true,
        );
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_TRAY_BIN") };
        let calls = std::fs::read_to_string(&tray_log).unwrap_or_default();
        assert_eq!(
            calls
                .lines()
                .filter(|line| *line == "autostart status")
                .count(),
            1,
            "one read at startup, none on refresh: {calls}"
        );
        assert!(!out.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r92 T120: the toggle belongs to the menu page; `t` on the details page is just
    /// an unknown key (and writes nothing).
    #[test]
    fn t_on_the_details_page_does_not_toggle() {
        let _guard = crate::test_env::lock();
        let (config, dir) = temp_config();
        let (tray, tray_log) = fake_tray(&dir);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_TRAY_BIN", &tray) };
        let text = present::text();
        let out = drive_unlocked(&config, events("d\nt\nq\n"), true);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_TRAY_BIN") };
        let calls = std::fs::read_to_string(&tray_log).unwrap_or_default();
        assert!(
            !calls
                .lines()
                .any(|line| line == "autostart on" || line == "autostart off"),
            "the details page must not toggle: {calls}"
        );
        assert!(out.contains(text.bad_choice), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r98 T134: `r` toggles only on AC + sv and writes the policy file; the exact
    /// notes are the presenter's copy.
    #[test]
    fn r_toggles_turbo_on_ac_sv() {
        let (config, dir) = temp_config();
        let text = present::text_for("zh_CN.UTF-8");
        let view = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
            on_ac: Some(true),
            reachable: true,
            turbo: sv_core::Turbo::Auto,
            ..View::default()
        };
        // r184 S1: the first press pins the currently effective `on` to `off`; a manual
        // on/off then flips between the two, and `auto` is never written by `r`.
        assert_eq!(run_turbo(&config, &view, &text), text.turbo_note_off);
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).expect("turbo file"),
            "off\n"
        );
        let view = View {
            turbo: sv_core::Turbo::On,
            ..view.clone()
        };
        assert_eq!(run_turbo(&config, &view, &text), text.turbo_note_off);
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).expect("turbo file"),
            "off\n"
        );
        let view = View {
            turbo: sv_core::Turbo::Off,
            ..view
        };
        assert_eq!(run_turbo(&config, &view, &text), text.turbo_note_on);
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).expect("turbo file"),
            "on\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r132 T228: no acpi_call is not "unknown". Turbo is a policy file plus the
    /// die-only safety line, so it still toggles; the firmware key explains and writes nothing.
    #[test]
    fn a_dark_machine_can_toggle_turbo_but_not_the_firmware_switch() {
        let (config, dir) = temp_config();
        let text = present::text_for("zh_CN.UTF-8");
        let dark = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned())),
            on_ac: Some(true),
            reachable: false,
            no_ec_writer: true,
            turbo: sv_core::Turbo::Auto,
            ..View::default()
        };
        // r184 S1: `auto` resolves to the effective on/off and the first press flips it.
        assert_eq!(run_turbo(&config, &dark, &text), text.turbo_note_off);
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).expect("turbo file"),
            "off\n"
        );

        // The auto tier still owns turbo (r105 T145) -- the dark does not change that.
        let auto_tier = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("auto".to_owned())),
            ..dark.clone()
        };
        assert_eq!(
            run_turbo(&config, &auto_tier, &text),
            text.turbo_note_auto_tier
        );

        // `f` explains and does not write the mode file (read it before and after).
        let before = std::fs::read_to_string(&config.mode_file).ok();
        assert_eq!(
            apply(&config, &dark, "f", &text, false).as_deref(),
            Some(text.firmware_inert_note)
        );
        assert_eq!(std::fs::read_to_string(&config.mode_file).ok(), before);

        // A silent executor WITH a mailbox is still the old inert/unknown state.
        let broken = View {
            reachable: false,
            no_ec_writer: false,
            ..dark.clone()
        };
        assert_eq!(run_turbo(&config, &broken, &text), text.turbo_note_unknown);
        // ... and the firmware key still writes (the r118 behaviour is unchanged).
        assert!(apply(&config, &broken, "f", &text, false).is_none());
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).expect("mode file"),
            "system\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r98 T134: firmware mode, battery and an unknown state explain and DO NOT write.
    #[test]
    fn r_never_writes_outside_ac_sv() {
        let (config, dir) = temp_config();
        let text = present::text_for("zh_CN.UTF-8");
        let firmware = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
            on_ac: Some(true),
            reachable: true,
            turbo: sv_core::Turbo::Auto,
            ..View::default()
        };
        // TASKS r110 T156: system mode writes the turbo bit (EPP/fan/PL stay firmware);
        // r184 S1: only on/off, never `auto` from a key press.
        assert_eq!(run_turbo(&config, &firmware, &text), text.turbo_note_off);
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).expect("turbo file"),
            "off\n"
        );
        let _ = std::fs::remove_file(&config.turbo_file);
        // mode=system on battery still refuses (r110); sv manual tiers are covered below.
        let battery = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
            on_ac: Some(false),
            reachable: true,
            turbo: sv_core::Turbo::Auto,
            ..View::default()
        };
        assert_eq!(run_turbo(&config, &battery, &text), text.turbo_note_battery);
        let unknown = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
            on_ac: None,
            reachable: true,
            turbo: sv_core::Turbo::Auto,
            ..View::default()
        };
        let auto_tier = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("auto".to_owned())),
            on_ac: Some(true),
            reachable: true,
            turbo: sv_core::Turbo::Auto,
            ..View::default()
        };
        assert_eq!(
            run_turbo(&config, &auto_tier, &text),
            text.turbo_note_auto_tier
        );
        let invalid = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("s v".to_owned())),
            on_ac: Some(true),
            reachable: true,
            ..View::default()
        };
        assert_eq!(
            run_turbo(&config, &invalid, &text),
            text.turbo_note_mode_invalid
        );
        assert_eq!(run_turbo(&config, &unknown, &text), text.turbo_note_unknown);
        let unreachable = View {
            reachable: false,
            on_ac: Some(true),
            ..unknown.clone()
        };
        assert_eq!(
            run_turbo(&config, &unreachable, &text),
            text.turbo_note_unknown
        );
        assert!(
            !config.turbo_file.exists(),
            "no state outside AC+sv may write the turbo file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// r187 S3: the terminal `r` key follows r186's battery rule for sv manual tiers,
    /// while the auto tier still explains that sv manages turbo.
    #[test]
    fn r_key_flips_turbo_on_battery_for_a_manual_tier() {
        let (config, dir) = temp_config();
        let text = present::text_for("zh_CN.UTF-8");
        let manual = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
            effective_tier: "power-saver".to_owned(),
            on_ac: Some(false),
            reachable: true,
            turbo: sv_core::Turbo::Off,
            ..View::default()
        };
        assert_eq!(run_turbo(&config, &manual, &text), text.turbo_note_on);
        assert_eq!(std::fs::read_to_string(&config.turbo_file).unwrap(), "on\n");
        let auto = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("auto".to_owned())),
            ..manual
        };
        assert_eq!(run_turbo(&config, &auto, &text), text.turbo_note_auto_tier);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r147 S2: unsupported -> the same sentence as status/overview/tray, every write
    /// key refused (files untouched), and the tier row loses its selection marker.
    #[test]
    fn an_unsupported_platform_refuses_the_write_keys() {
        let _env = crate::test_env::lock();
        let (config, dir) = temp_config();
        let record = dir.join("platform");
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .expect("boot id")
            .trim()
            .to_owned();
        std::fs::write(
            &record,
            format!(
                "id=XPS-13
supported=no
forced=no
boot_id={boot}
"
            ),
        )
        .expect("record");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_PLATFORM_RECORD", &record) };

        let text = present::text_for("zh_CN.UTF-8");
        let view = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
            turbo: sv_core::Turbo::Auto,
            ..View::default()
        };
        let before_mode = std::fs::read_to_string(&config.mode_file).ok();
        for key in ["1", "2", "3", "4", "f", "fan-speed 40", "turbo on"] {
            let note = apply(&config, &view, key, &text, false).expect("a refusal note");
            assert!(note.contains("unsupported-platform"), "{key}: {note}");
            assert!(note.contains("XPS-13"), "{key}: {note}");
        }
        let mut page = Page::Menu;
        let mut autostart = None;
        match act(&config, &view, &mut page, "r", &text, &mut autostart, 80) {
            Step::Stay(Some(note)) => assert!(note.contains("unsupported-platform"), "{note}"),
            _ => panic!("r must be refused"),
        }
        assert!(!dir.join("tier").exists(), "no tier write");
        assert!(!dir.join("turbo").exists(), "no turbo write");
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).ok(),
            before_mode,
            "no mode write"
        );

        // The menu page carries the notice; the blocked tier row has no selection marker.
        let notice = present::platform_notice(&platform_state(), &text).expect("notice");
        let normal = menu_page(&view, &text, Style::plain(), None, DEFAULT_COLS).join(
            "
",
        );
        let blocked = menu_page_platform(
            &view,
            &text,
            Style::plain(),
            Some(&notice),
            DEFAULT_COLS,
            true,
        )
        .join(
            "
",
        );
        assert!(blocked.contains("unsupported-platform"), "{blocked}");
        assert!(normal.contains('●'), "{normal}");
        assert!(!blocked.contains('●'), "{blocked}");

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_PLATFORM_RECORD") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r92 T120: a failed toggle keeps the cached state and shows why.
    #[test]
    fn a_failed_tray_toggle_keeps_the_state() {
        let _guard = crate::test_env::lock();
        let (config, dir) = temp_config();
        let (tray, _tray_log) = fake_tray(&dir);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_TRAY_BIN", &tray) };
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("FAKE_TRAY_FAIL", "1") };
        let text = present::text();
        let out = drive_unlocked(&config, events("t\nq\n"), true);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_TRAY_BIN") };
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("FAKE_TRAY_FAIL") };
        assert!(out.contains("boom"), "the reason is shown: {out}");
        let off_row = format!(
            "[T] {}{}({})",
            text.tray_word_short, text.paren_gap, text.off_word
        );
        let on_row = format!(
            "[T] {}{}({})",
            text.tray_word_short, text.paren_gap, text.on_word
        );
        assert!(
            out.matches(&off_row).count() >= 2,
            "the row still says {} after the failure: {out}",
            text.off_word
        );
        assert!(
            !out.contains(&on_row),
            "a failed toggle must not pretend it is on: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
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

    /// TASKS r138 S5: `[T]` obeys `--dry-run` like `f`/`r`/`1-4`. It used to run
    /// `sv-tray autostart on|off` for real.
    #[test]
    fn a_dry_run_t_does_not_touch_the_tray_autostart() {
        let _guard = crate::test_env::lock();
        let (mut config, dir) = temp_config();
        let (tray, tray_log) = fake_tray(&dir);
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_TRAY_BIN", &tray) };
        config.dry_run = true;
        let out = drive_unlocked(
            &config,
            events(
                "t
q
",
            ),
            true,
        );
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_TRAY_BIN") };

        let calls = std::fs::read_to_string(&tray_log).unwrap_or_default();
        assert!(
            !calls
                .lines()
                .any(|line| line == "autostart on" || line == "autostart off"),
            "a dry run must not change the tray autostart: {calls}"
        );
        assert!(out.contains("[dry-run]"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r138 S5: only the WRITE forms need root. `pl`, `fan-profile`,
    /// `fan-profile list` and `autostart status` are ordinary reads.
    #[test]
    fn read_only_forms_are_not_refused_as_root() {
        let root_needed = |key: &str| {
            let mut parts = key.split_whitespace();
            let verb = parts.next().unwrap_or("");
            needs_root(verb, &parts.collect::<Vec<_>>())
        };
        for key in [
            "pl",
            "fan-profile",
            "fan-profile list",
            "autostart",
            "autostart status",
        ] {
            assert!(!root_needed(key), "{key} is a read");
        }
        for key in [
            "pl 10",
            "pl --reset",
            "pl --clear",
            "fan-profile cool",
            "fan-speed 40",
            "autostart on",
            "autostart off",
            "restore",
            "off",
            "on",
        ] {
            assert!(root_needed(key), "{key} writes");
        }

        // The read-only forms answer from the view the menu holds (no root note, no EC read).
        let (config, dir) = temp_config();
        let text = present::text_for("zh_CN.UTF-8");
        let view = View {
            claim: "auto:cool".to_owned(),
            limits: Some((17, 17)),
            pl_mode: Some("envelope".to_owned()),
            ..View::default()
        };
        let pl = apply(&config, &view, "pl", &text, false).expect("a note");
        assert!(pl.contains("17/17 W"), "{pl}");
        let fan = apply(&config, &view, "fan-profile", &text, false).expect("a note");
        assert!(fan.contains("auto:cool"), "{fan}");
        let list = apply(&config, &view, "fan-profile list", &text, false).expect("a note");
        assert!(
            list.contains(text.quiet) && list.contains(text.cool),
            "{list}"
        );
        // The write form still gets the sudo line.
        let write = apply(&config, &view, "fan-profile cool", &text, false).expect("a note");
        assert!(write.contains("sudo sv fan-profile cool"), "{write}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r138 S5: a wedged executor must not freeze a keypress. The menu reads with the
    /// tray's short budget (250 ms) instead of the CLI's 5 s + a 2 s `busctl`.
    #[test]
    fn a_silent_executor_does_not_block_the_menu() {
        let (config, dir) = temp_config();
        // Bound but never accepting: connect() succeeds, the reply never comes.
        let listener = std::os::unix::net::UnixListener::bind(&config.socket).expect("bind");
        let started = std::time::Instant::now();
        let out = drive_with(&config, events("pl\nq\n"), true);
        let elapsed = started.elapsed();
        drop(listener);
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "one page + one key took {elapsed:?}"
        );
        assert!(out.contains("SV Power Utility"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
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
        let view = cli::present_view_with(&config, &config.socket, true);

        assert_eq!(
            menu_page(&view, &text, style, None, DEFAULT_COLS).len(),
            MENU_HEIGHT
        );
        assert_eq!(
            menu_page(
                &view,
                &text,
                style,
                Some("提示: 档位文件无效"),
                DEFAULT_COLS
            )
            .len(),
            MENU_HEIGHT
        );
        let abnormal = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("turbo".to_owned())),
            ..view.clone()
        };
        assert_eq!(
            menu_page(&abnormal, &text, style, None, DEFAULT_COLS).len(),
            MENU_HEIGHT
        );
        // TASKS r62: the page height follows its row count (the loop tracks it).
        let live = View {
            reachable: true,
            ..view.clone()
        };
        let rows = present::details_page_rows(&live, &text).len();
        assert_eq!(
            details_page(&live, &text, style, DEFAULT_COLS).len(),
            4 + rows + 3,
            "title/status/rows/back row, no trend (r92 T120)"
        );
        let dead = View {
            reachable: false,
            ..view.clone()
        };
        let page = details_page(&dead, &text, style, DEFAULT_COLS);
        // TASKS r146 S1: the dead page keeps the LOCAL CPU row next to the note.
        assert_eq!(page.len(), 4 + 2 + 3);
        let flat = page.join("\n");
        assert!(flat.contains(text.unreachable_readings), "{flat}");
        assert!(flat.contains(text.cpu_label), "{flat}");
        assert!(!flat.contains(" s 前"), "{flat}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r102 T140: readings -> bold state sentence -> note -> tiers -> F/T/R -> D/Q.
    #[test]
    fn the_menu_order_is_readings_then_state_then_actions() {
        let (config, dir) = temp_config();
        let text = present::text_for("zh_CN.UTF-8");
        let view = cli::present_view_with(&config, &config.socket, true);
        let page = menu_page(
            &view,
            &text,
            Style::plain(),
            Some("提示: 档位文件无效"),
            DEFAULT_COLS,
        );
        assert_eq!(page.len(), MENU_HEIGHT);
        assert!(page[0].contains("SV Power Utility"));
        assert_eq!(page[1], "");
        assert!(page[2].contains(text.power_label), "{page:?}");
        assert!(page[3].contains(text.cpu_label), "{page:?}");
        assert!(page[4].contains(text.hottest_label), "{page:?}");
        assert!(page[5].contains(text.fan_label), "{page:?}");
        assert_eq!(page[6], "");
        assert_eq!(page[7].trim_start(), view.status_text(&text));
        assert!(page[8].contains("提示"), "{page:?}");
        assert!(page[9].contains("[1]"), "{page:?}");
        assert!(
            page[10].contains("[F]") && page[10].contains("[R]"),
            "{page:?}"
        );
        assert!(
            page[11].contains("[D]") && page[11].contains("[Q]"),
            "{page:?}"
        );
        assert_eq!(page[12], "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r95 T128: the refresh height is PHYSICAL rows (a long line soft-wraps).
    #[test]
    fn physical_height_counts_wrapped_lines() {
        assert_eq!(physical_height(&[String::new()], 80), 1);
        assert_eq!(physical_height(&["x".repeat(80)], 80), 1);
        assert_eq!(physical_height(&["x".repeat(81)], 80), 2);
        assert_eq!(physical_height(&["x".repeat(79)], 80), 1);
        // Two lines, one wrapped: 1 + 2.
        assert_eq!(
            physical_height(&["短".to_owned(), "x".repeat(170)], 80),
            1 + 3
        );
    }

    /// TASKS r95 T128: at 64-80 columns every generated line fits, in both languages.
    #[test]
    fn the_pages_fit_the_supported_widths() {
        let (config, dir) = temp_config();
        let view = cli::present_view_with(&config, &config.socket, true);
        for lang in ["zh_CN.UTF-8", "en_US.UTF-8"] {
            let text = present::text_for(lang);
            let platform = sv_core::platform::PlatformRead::new(
                "XPS-13",
                false,
                sv_core::platform::PlatformSource::Dmi,
            );
            let notice = present::platform_notice(&platform, &text).expect("notice");
            for cols in [64, 70, 76, 79, 80, 83] {
                for page in [
                    menu_page(
                        &view,
                        &text,
                        Style::plain(),
                        Some("提示: 档位文件无效"),
                        cols,
                    ),
                    menu_page(&view, &text, Style::plain(), None, cols),
                    menu_page_platform(&view, &text, Style::plain(), Some(&notice), cols, true),
                    details_page(&view, &text, Style::plain(), cols),
                ] {
                    for line in &page {
                        let width = present::display_width(&present::strip_ansi(line));
                        assert!(width <= cols, "{lang} @ {cols}: {width} > {cols}: {line:?}");
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r98 T133: an unchanged frame writes NOTHING; the prompt (and any typed text)
    /// is untouched, and the title is never rewritten.
    #[test]
    fn a_timeout_with_an_unchanged_frame_writes_nothing() {
        let (config, dir) = temp_config();
        let text = drive_with(&config, vec![Event::Timeout, Event::Eof], true);
        assert_eq!(
            text.matches(present::SAVE_CURSOR).count(),
            1,
            "only the first frame saves the cursor: {text:?}"
        );
        assert!(
            !text.contains(&format!("\x1b[{}F", MENU_HEIGHT)),
            "no refresh walked up the page: {text:?}"
        );
        assert!(text.trim_end().ends_with('>'), "{text:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r134 T231: a CPU change between two frames rewrites ONLY the CPU row; the page
    /// is not cleared and redrawn. The provider is injected, so this no longer depends on
    /// whether the host's package temperature happened to move (the r133 flake).
    #[test]
    fn a_cpu_change_rewrites_only_the_cpu_row() {
        let (config, dir) = temp_config();
        let temps = std::cell::Cell::new(0usize);
        let provider = move || {
            let index = temps.get();
            temps.set(index + 1);
            if index == 0 { Some(33) } else { Some(34) }
        };
        let text = drive_with_cpu(
            &config,
            vec![Event::Timeout, Event::Eof],
            true,
            true,
            provider,
        );
        // The initial frame plus ONE partial refresh.
        assert_eq!(
            text.matches(present::SAVE_CURSOR).count(),
            2,
            "one partial refresh: {text:?}"
        );
        assert!(
            text.contains(&format!("\x1b[{}F", MENU_HEIGHT)),
            "the refresh walks the body: {text:?}"
        );
        assert!(
            !text.contains(&format!("\x1b[{}F\x1b[J", MENU_HEIGHT + 1)),
            "a CPU change must not clear the whole page: {text:?}"
        );
        // Exactly one row is rewritten, and it is the CPU row with the second value.
        assert_eq!(text.matches("\x1b[2K").count(), 1, "{text:?}");
        let refreshed = text.split("\x1b[2K").nth(1).expect("one rewritten row");
        assert!(refreshed.starts_with("  CPU:"), "{refreshed:?}");
        assert!(refreshed.contains("34 °C"), "{refreshed:?}");
        // The title is not redrawn.
        assert_eq!(text.matches("SV Power Utility").count(), 1, "{text:?}");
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
            &cli::present_view_with(&config, &config.socket, true),
            &text,
            Style::plain(),
            DEFAULT_COLS,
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
        assert!(out.contains(text.menu_firmware_short), "{out:?}");
        let details_at = out
            .find(&format!("[D] {}", text.back_word))
            .expect("details page");
        let menu_after = out[details_at..]
            .find(text.menu_firmware_short)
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
        let needle = present::bad_choice("x", &text, false);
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
            cpu_c: Some(33),
            temps: [
                ("vr".to_owned(), Some(30.0)),
                ("skin1".to_owned(), Some(32.0)),
                ("skin2".to_owned(), Some(29.0)),
            ]
            .into_iter()
            .collect(),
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
        let page = menu_page(&view, &text, Style::plain(), None, DEFAULT_COLS).join("\n");
        // r186 S2: the shorter body label also narrows the aligned value column.
        let row = |label: &str, value: &str| {
            page.lines().any(|line| {
                line.trim_start().starts_with(&format!("{label}:")) && line.contains(value)
            })
        };
        assert!(row(text.power_label, "12.3 W"), "{page}");
        assert!(row(text.cpu_label, "33 °C"), "{page}");
        assert!(row(text.hottest_label, "32 °C"), "{page}");
        assert!(
            !page.contains(&format!("{}最热", text.hottest_label)),
            "{page}"
        );
        assert!(!page.contains("最高部件"), "{page}");
        let details = details_page(&view, &text, Style::plain(), DEFAULT_COLS).join("\n");
        assert!(details.contains("12.3 W"), "{details}");
        assert!(details.contains("33 °C"), "{details}");
        assert!(!details.contains("数据"), "{details}");
    }

    /// TASKS r58/r98: the details page is rebuilt from the live read on the timer too; when
    /// nothing changed, the timer emits no bytes (no age line, no title rewrite).
    #[test]
    fn a_timeout_on_the_details_page_keeps_its_content() {
        let (config, dir) = temp_config();
        let text = present::text();
        let out = drive_with(
            &config,
            vec![Event::Line("d".to_owned()), Event::Timeout, Event::Eof],
            true,
        );
        assert!(!out.contains(" s 前"), "no age line: {out:?}");
        let details_height = details_page(
            &cli::present_view_with(&config, &config.socket, true),
            &text,
            Style::plain(),
            DEFAULT_COLS,
        )
        .len();
        assert!(
            !out.contains(&format!("\x1b[{}F", details_height)),
            "an unchanged details page must not be redrawn: {out:?}"
        );
        assert_eq!(out.matches("SV Power Utility").count(), 2, "{out:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r98 T133: only the changed logical rows are rewritten; identical frames emit
    /// no bytes at all.
    #[test]
    fn the_refresh_only_rewrites_changed_lines() {
        let old = vec!["title".to_owned(), "a".to_owned(), "b".to_owned()];
        let new = vec!["title".to_owned(), "a".to_owned(), "c".to_owned()];
        let mut out = Vec::new();
        refresh_changed(&mut out, &old, &new, 3, true).expect("diff");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.starts_with(present::SAVE_CURSOR), "{text:?}");
        assert!(text.contains("\x1b[3F"), "{text:?}");
        assert!(text.contains("c"), "{text:?}");
        assert!(
            !text.contains("title") && !text.contains("\x1b[2Ka"),
            "{text:?}"
        );
        assert_eq!(text.matches("\x1b[2K").count(), 1, "{text:?}");
        assert!(text.ends_with(present::RESTORE_CURSOR), "{text:?}");

        // A pipe never emits an escape byte.
        let mut pipe = Vec::new();
        refresh_changed(&mut pipe, &old, &new, 3, false).expect("pipe");
        assert!(pipe.is_empty(), "{pipe:?}");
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

    /// The menu page's upper block is the same five lines `sv overview` prints.
    #[test]
    fn the_menu_page_carries_the_overview_line() {
        let (config, dir) = temp_config();
        let out = drive_with(&config, events("q\n"), false);
        let mut page = cli::present_view_with(&config, &config.socket, true);
        // TASKS r134 T231: compare with the SAME injected CPU the menu loop used; the real
        // sysfs value is not part of this test.
        page.cpu_c = Some(33);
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
