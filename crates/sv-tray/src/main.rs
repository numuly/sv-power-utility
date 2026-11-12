// TASKS S5 (F10): the binaries are where an unsafe block could hide; the lib crates
// already forbid it, so the entry points must not be the exception.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! sv-tray — the SV Power Utility tray icon.
//!
//! A **policy client** (docs/archive/UI-DESIGN.md §6.4): it READS status/state from the executor's socket to
//! display them, and its only WRITE is the governor's intent file. It never sends the executor
//! a command, so it cannot become a second strategy source -- and it never touches
//! /proc/acpi/call, because the EC has exactly one serialized accessor and a tray poking the
//! mailbox would be a second one (docs/archive/UI-DESIGN.md §0, hard constraint 1).
//!
//! ## Show / hide / quit
//!
//! The tray process exists **only while the icon is showing** (2026-11-07): there is no
//! "hidden but resident" state. Hiding is "remember `hidden=1` and exit"; the remembered flag
//! is what `--at-login` reads, so the next login stays quiet. Showing is the same path as
//! starting: spawn the item. The menu therefore has a single exit item, `Quit tray`.
//!
//! The single-instance token is a unix socket, so a second launch can forward a command to
//! the instance that already owns the icon:
//!
//! * `sv-tray`             — manual launch: show the icon (and remember "visible")
//! * `sv-tray --at-login`  — the autostart entry: exit immediately when hidden was remembered
//! * `sv-tray --show`      — no-op when running, otherwise start visible
//! * `sv-tray --hide`      — remember hidden and stop the running tray (or just remember it)
//! * `sv-tray --quit`      — stop the tray; the remembered state is unchanged
//! * `sv-tray --status`    — running / not running (hidden|visible at next login)
//! * `sv-tray autostart on|off|status` — the per-user login entry (and the app-menu entry)
//!
//! The hidden state lives in `$XDG_STATE_HOME/sv/tray.state` (usually
//! `~/.local/state/sv/tray.state`): per user, no root, and independent of the system units.
//!
//! Degraded path (docs/archive/UI-DESIGN.md §6.4): a desktop with no StatusNotifierItem host cannot show a
//! tray at all. The tray menu is the whole UI (TASKS T7): there is no separate panel window,
//! so no second binary and no GUI toolkit dependency.

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use sv_client::paths::{mode_index, tier_index};

/// Sentinel index for "no radio item is selected" (TASKS S14).
///
/// `ksni::menu::RadioGroup` carries a plain `usize`, so there is no `None`; an index past the
/// end selects nothing, which is what an INVALID policy file must show. Highlighting a
/// fallback while the label says `invalid` claims a state the file does not have.
const NO_SELECTION: usize = usize::MAX;
use sv_client::paths::DEFAULT_GOVERNOR_CONFIG as CONF;
use sv_client::policy::write_policy_file;
use sv_client::{governor_config, TIERS};
use sv_core::{ControlRead, GovernorConfig, PolicySource, TierRead};

/// How often a visible tray refreshes its view. The loop blocks on a channel in between, so
/// this is the only thing that wakes it -- there is no polling tick. 5 s is the documented
/// upper bound: ksni has no hover event, so the tooltip still needs a periodic refresh.
const REFRESH: Duration = Duration::from_secs(5);
/// Per-request deadline for the menu-open refresh (2026-11-07 A1). Two requests at most
/// (status + state), so a silent executor costs <= 280 ms and the menu still opens.
const MENU_REFRESH_TIMEOUT: Duration = Duration::from_millis(140);
/// Deadline for the refresh that runs after a menu CLICK (TASKS r42 S2). The `RadioGroup`
/// callbacks run on the ksni task that serves the handle, so the 8 s `read_view` deadline used
/// to freeze the menu when the executor was wedged. Same budget as the menu-open hook: the
/// point is to notice the change and get out, not to wait for a dead executor.
const CLICK_REFRESH_TIMEOUT: Duration = MENU_REFRESH_TIMEOUT;
/// How long the tray may keep showing the last temperature while `state` keeps failing.
///
/// 30 s is six 5 s refreshes: enough to ride out a single transient, short enough that a
/// permanently broken `state` path stops the temperature from being a status lie (round 18
/// S1). The timestamp lives in the main loop, NOT in [`View`]: `View` equality drives the
/// "no change, no update" A1 optimization and a per-tick timestamp would defeat it.
const TEMP_STALE_AFTER: Duration = Duration::from_secs(30);
/// The deployed path. Hard-coded on purpose: `current_exe()` would bake in
/// `target/release/...` when `autostart on` is run from a development build.
const DEPLOYED_BIN: &str = "/usr/local/bin/sv-tray";

/// UI strings, chosen from the environment so the tray follows the system language (the
/// retired panel did the same; HISTORY gui commits). English is the fallback.
#[derive(Clone, Copy)]
struct Text {
    unreachable: &'static str,
    unreachable_prefix: &'static str,
    governor: &'static str,
    manual: &'static str,
    control: &'static str,
    mode: &'static str,
    control_mode: &'static str,
    mode_invalid: &'static str,
    tier_invalid: &'static str,
    power: &'static str,
    tier: &'static str,
    /// Prefix for the effective tier when it differs from the user's choice (SV-TASKS §7.2).
    effective: &'static str,
    max_temp: &'static str,
    pl_cap: &'static str,
    firmware_default: &'static str,
    tier_labels: [&'static str; 4],
    mode_labels: [&'static str; 2],
    quit: &'static str,
}

const EN: Text = Text {
    unreachable: "unreachable",
    unreachable_prefix: "executor unreachable",
    governor: "governor",
    manual: "manual",
    control: "control",
    mode: "mode",
    control_mode: "Control mode",
    mode_invalid: "mode file invalid",
    tier_invalid: "intent file invalid",
    power: "power",
    tier: "tier",
    effective: "effective",
    max_temp: "max (all)",
    pl_cap: "PL cap",
    firmware_default: "firmware default",
    tier_labels: [
        "Auto",
        "Best power efficiency",
        "Balanced",
        "Best performance",
    ],
    mode_labels: ["System default", "Smart control"],
    quit: "Quit tray",
};

const ZH: Text = Text {
    unreachable: "不可达",
    unreachable_prefix: "执行器不可达",
    governor: "治理器",
    manual: "手动",
    control: "控制",
    mode: "模式",
    control_mode: "控制方式",
    mode_invalid: "mode 文件无效",
    tier_invalid: "tier 文件无效",
    power: "电源",
    tier: "档位",
    effective: "实际",
    max_temp: "最高（全部）",
    pl_cap: "功耗上限",
    firmware_default: "固件默认",
    tier_labels: ["自动", "最佳能效", "平衡", "最佳性能"],
    mode_labels: ["系统默认", "智能调节（推荐）"],
    quit: "退出托盘",
};

fn text_for(lang: &str) -> Text {
    if lang.to_ascii_lowercase().starts_with("zh") {
        ZH
    } else {
        EN
    }
}

fn text() -> Text {
    let lang = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    text_for(&lang)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tray_follows_the_system_language() {
        assert_eq!(text_for("zh_CN.UTF-8").quit, ZH.quit);
        assert_eq!(text_for("zh_TW").quit, ZH.quit);
        assert_eq!(text_for("en_US.UTF-8").quit, EN.quit);
        assert_eq!(
            text_for("").quit,
            EN.quit,
            "unknown language falls back to English"
        );
        assert_ne!(ZH.quit, EN.quit);
        assert_eq!(ZH.tier_labels.len(), 4);
    }

    #[test]
    fn the_control_mode_and_tier_map_to_radio_indices() {
        assert_eq!(mode_index("system"), 0);
        assert_eq!(mode_index("sv"), 1);
        assert_eq!(
            mode_index(""),
            0,
            "no mode file means the safe system default"
        );
        assert_eq!(tier_index("auto"), 0);
        assert_eq!(tier_index("power-saver"), 1);
        assert_eq!(tier_index("balanced"), 2);
        assert_eq!(tier_index("performance"), 3);
        assert_eq!(tier_index(""), 2, "no intent means balanced");
        assert_eq!(text_for("zh_CN").control_mode, ZH.control_mode);
    }

    #[test]
    fn a_live_instance_refuses_a_second_claim_and_releases_on_exit() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sv-tray-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = dir.join("sv-tray.lock");

        // Keep the first listener alive for the duration of the check: dropping it would
        // release the address and make the second claim succeed.
        let first = claim_single_instance(&token);
        assert!(
            matches!(first, Claim::Started(_)),
            "the first claim wins the token"
        );
        assert!(
            matches!(claim_single_instance(&token), Claim::Running),
            "a live holder refuses a second claim"
        );
        // The holder exiting unlinks its socket; the token is then reclaimable, so a crash never
        // wedges the tray permanently.
        std::fs::remove_file(&token).unwrap();
        assert!(
            matches!(claim_single_instance(&token), Claim::Started(_)),
            "a released token is reclaimable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// What the tray displays. One struct, so the tooltip and the menu cannot disagree.
#[derive(Clone, Debug, Default, PartialEq)]
struct View {
    claim: String,
    mode: String,
    spp: String,
    /// TASKS r38 S1: `envelope|vendor|none`, so the tooltip can say `vendor (0xFF)`.
    pl_mode: Option<String>,
    /// The user tier, three-state (round 22): invalid is shown as unknown, not defaulted.
    tier: TierRead,
    /// The tier the OS lever is actually following (SV-TASKS §7.2), read from the status:
    /// the same as `intent` on AC, but `power-saver` on battery. Empty when unreported.
    effective_tier: String,
    /// The control mode, three-state (round 22).
    control: ControlRead,
    t_max: Option<f64>,
    limits: Option<(u8, u8)>,
    reachable: bool,
    error: String,
}

impl View {
    /// The tier line to show: the user's choice, plus the effective tier when they differ
    /// (SV-TASKS §7.2). On battery the tier file still says e.g. `performance` while the OS
    /// lever is forced to `power-saver`, so showing only the choice would be a lie.
    fn tier_line(&self, t: &Text) -> String {
        let chosen = self.tier.name().unwrap_or("unknown");
        if self.tier.source == PolicySource::Invalid {
            return if self.effective_tier.is_empty() {
                format!("{chosen} ({})", t.tier_invalid)
            } else {
                format!("{} ({})", self.effective_tier, t.tier_invalid)
            };
        }
        if self.effective_tier.is_empty() || self.effective_tier == chosen {
            chosen.to_owned()
        } else {
            format!("{chosen} ({}: {})", t.effective, self.effective_tier)
        }
    }

    fn control(&self, t: &Text) -> String {
        if !self.reachable {
            return t.unreachable.to_owned();
        }
        if self.claim.starts_with("auto:") {
            format!("{} ({})", t.governor, self.claim)
        } else if self.claim.starts_with("override") {
            format!("{} ({})", t.manual, self.claim)
        } else {
            self.claim.clone()
        }
    }
}

/// Express the user's tier: write the intent file the governor reads (TASKS T3).
///
/// **Write-then-rename**, not in place: the intent file may be owned by root (the soak driver
/// maintains it), and an in-place write then needs write permission on THAT FILE, which the
/// desktop user does not have -- the buttons silently did nothing. The DIRECTORY is
/// group-writable (sv-ctl), so creating our own temp file there and renaming over the
/// target needs only directory write, and the rename is atomic for the governor reading it.
fn set_intent(config: &GovernorConfig, tier: &str) {
    if let Err(err) = write_policy_file(&config.intent_file, tier) {
        eprintln!(
            "sv-tray: cannot set intent {}: {err}",
            config.intent_file.display()
        );
    }
}

fn read_view(config: &GovernorConfig) -> View {
    let mut view = read_view_with_timeout(config, Duration::from_secs(8));
    // TASKS r41 S7: PPD is a DISPLAY-only value read by spawning `busctl`, which alone can
    // take longer than the menu's 140 ms budget. The slow paths (startup and the 5 s refresh)
    // read it once here; the menu hook merges this cached value instead of calling `busctl`.
    view.spp = sv_client::read_active_profile()
        .profile
        .unwrap_or_else(|| "-".to_owned());
    view
}

/// Read one `Snapshot` with the caller's deadline. The typed decoder (and the fallback for an
/// executor that predates `Snapshot`) lives in `sv-client`, so the tray never parses JSON.
///
/// Deliberately does NOT read PPD (TASKS r41 S7): this is the menu-open path too, and its
/// deadline covers the executor only. `read_view` adds the cached-by-design profile.
fn read_view_with_timeout(config: &GovernorConfig, timeout: Duration) -> View {
    // TASKS C2: the tray reads the policy through the ONE snapshot reader, with the SAME
    // governor config the CLI uses (TASKS r42 S3: socket, intent_file, mode_file, ...).
    let policy = sv_client::read_policy_snapshot(config);
    let mut view = View {
        tier: policy.tier_read(),
        control: policy.control_read(),
        ..View::default()
    };
    // Round 29 E3: full status + the LEAN EC state (7 reads instead of 11). An older executor
    // refuses `snapshot-lean` and the client falls back to `snapshot`.
    let snapshot = match sv_client::snapshot::read_lean(&config.socket, timeout) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            view.error = err;
            return view;
        }
    };
    view.claim = snapshot.claim().to_owned();
    view.mode = snapshot.mode().to_owned();
    view.limits = snapshot.limits();
    view.pl_mode = snapshot.pl_mode().map(str::to_owned);
    view.effective_tier = snapshot.effective_tier().unwrap_or("").to_owned();
    view.t_max = snapshot.max_temp();
    view.reachable = true;
    view
}

/// A complete refresh for the menu-open hook: `None` means "keep the cached view".
///
/// A status answer without a state answer is not enough for the menu (the temperature line
/// would go blank), and a timeout is exactly the "executor wedged" case the hook must survive.
fn read_view_fresh(config: &GovernorConfig, timeout: Duration) -> Option<View> {
    let view = read_view_with_timeout(config, timeout);
    (view.reachable && view.t_max.is_some()).then_some(view)
}

/// Keep the last good temperature for a BOUNDED time when one `state` read fails (TASKS S2
/// round 16; bounded in round 18 S1).
///
/// Only a REACHABLE view with no temperature inherits the cache: an unreachable executor must
/// keep saying so instead of showing a number from before the outage. The cache expires after
/// [`TEMP_STALE_AFTER`] without a successful read, so a permanently broken `state` path ends
/// up rendering `-` rather than an ever-older number. `last_temp_at` is owned by the caller
/// (the main loop) precisely so it never enters the [`View`] equality used by A1.
fn carry_last_temp(
    fresh: &mut View,
    cached: Option<f64>,
    last_temp_at: Option<Instant>,
    now: Instant,
) {
    if fresh.reachable && fresh.t_max.is_none() {
        let still_fresh =
            last_temp_at.is_some_and(|at| now.saturating_duration_since(at) < TEMP_STALE_AFTER);
        if still_fresh {
            fresh.t_max = cached;
        }
    }
}

/// Store `fresh` only when it differs, returning the A1 "should update the SNI" signal.
///
/// [`View`] deliberately carries no timestamp (round 18 S1), so a carried temperature is
/// identical on the next tick and this returns `false`: the "no change, no update" property
/// survives the stale bound.
fn replace_if_changed(cached: &mut View, fresh: View) -> bool {
    if *cached == fresh {
        false
    } else {
        *cached = fresh;
        true
    }
}

/// Cross-thread requests. The menu callback and the IPC listener **send** one of these; the
/// main loop performs the action. Calling `Handle::shutdown()` from inside a menu callback
/// would deadlock -- ksni runs the callback on the same task that serves the handle.
///
/// A channel (not a 100 ms polling tick) is what makes a click immediate and an idle tray
/// completely quiet: the loop blocks in `recv_timeout()`.
///
/// `Quit` is the only signal (2026-11-07): a tray that is not showing the icon has no reason
/// to exist, so "hide" is "remember hidden, then quit" rather than a resident hidden state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Quit,
}

struct Tray {
    view: Arc<Mutex<View>>,
    /// The governor config this tray follows: the executor socket AND the policy-file paths
    /// (TASKS r42 S3 -- a custom `intent_file`/`mode_file` must reach the buttons too).
    config: GovernorConfig,
    signals: Sender<Signal>,
}

impl Tray {
    fn refresh(&self) {
        // TASKS r42 S2: a click runs on the ksni task, so the 8 s `read_view` deadline would
        // freeze the menu. A short deadline + "keep the cached view" is enough; the 5 s loop
        // refreshes everything else. (Same rule as the menu-open hook.)
        let Some(mut fresh) = read_view_fresh(&self.config, CLICK_REFRESH_TIMEOUT) else {
            return;
        };
        match self.view.lock() {
            Ok(mut view) => {
                // Keep the PPD profile the slow path cached (TASKS r41 S7).
                fresh.spp = view.spp.clone();
                *view = fresh;
            }
            // TASKS S16: a poisoned lock (a panic while another thread held it) must not be
            // papered over with a default view -- keep what the guard still holds and say so.
            Err(err) => {
                let mut view = err.into_inner();
                view.reachable = false;
                view.error = "state lock poisoned".to_owned();
            }
        }
    }

    /// The view for rendering. A poisoned lock keeps the last known values and carries the
    /// error, instead of silently turning into an empty "unreachable" panel (TASKS S16).
    fn snapshot(&self) -> View {
        match self.view.lock() {
            Ok(view) => view.clone(),
            Err(err) => {
                let mut view = err.into_inner().clone();
                view.reachable = false;
                view.error = "state lock poisoned".to_owned();
                view
            }
        }
    }

    /// Express a tier (TASKS T3): a policy preset for the governor, not a hardware write.
    fn set_tier(&mut self, tier: &str) {
        set_intent(&self.config, tier);
        self.refresh();
    }

    /// Express the control mode (TASKS A): hand everything back (`system`) or run the loop.
    fn set_mode(&mut self, mode: &str) {
        if let Err(err) = write_policy_file(&self.config.mode_file, mode) {
            eprintln!(
                "sv-tray: cannot set mode {}: {err}",
                self.config.mode_file.display()
            );
        }
        self.refresh();
    }

    /// Ask the main loop to do something. A send error means the loop is gone (shutdown),
    /// which is not worth reporting from a menu callback.
    fn signal(&self, signal: Signal) {
        let _ = self.signals.send(signal);
    }
}

fn item(label: impl Into<String>, enabled: bool, f: fn(&mut Tray)) -> MenuItem<Tray> {
    MenuItem::Standard(StandardItem {
        label: label.into(),
        enabled,
        activate: Box::new(f),
        ..Default::default()
    })
}

fn radio(label: &str, enabled: bool) -> RadioItem {
    RadioItem {
        label: label.to_owned(),
        enabled,
        ..Default::default()
    }
}

impl ksni::Tray for Tray {
    // A left click opens the menu rather than doing something invisible: the tray's whole
    // job is to make the state and the actions reachable in one gesture.
    const MENU_ON_ACTIVATE: bool = true;

    /// Refresh right before the menu opens (2026-11-07 A1), with a deadline short enough that
    /// a wedged executor cannot delay the menu. On any timeout/incomplete answer the cached
    /// view stays, so the menu still opens in <= 300 ms.
    fn menu_about_to_show(&mut self) {
        if let Some(mut fresh) = read_view_fresh(&self.config, MENU_REFRESH_TIMEOUT) {
            if let Ok(mut view) = self.view.lock() {
                // TASKS r41 S7: the refresh covers the executor only. Keep the PPD profile the
                // slow path cached -- reading it here would put a `busctl` spawn inside the
                // menu deadline (measured > 140 ms even on a healthy bus).
                fresh.spp = view.spp.clone();
                *view = fresh;
            }
        }
    }

    fn id(&self) -> String {
        "sv-tray".to_owned()
    }

    fn title(&self) -> String {
        "SV Power Utility".to_owned()
    }

    fn icon_name(&self) -> String {
        "temperature-normal".to_owned()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let view = self.snapshot();
        let t = text();
        let description = if !view.reachable {
            format!("{}: {}", t.unreachable_prefix, view.error)
        } else {
            format!(
                "{}: {}\n{}: {}   {}: {}\n{}: {}\n{}: {}\n{}: {}",
                t.control,
                view.control(&t),
                t.mode,
                view.mode,
                t.power,
                view.spp,
                t.tier,
                view.tier_line(&t),
                t.max_temp,
                view.t_max
                    .map_or_else(|| "-".to_owned(), |x| format!("{x:.1} C")),
                t.pl_cap,
                match (view.limits, view.pl_mode.as_deref()) {
                    (Some((a, b)), _) => format!("{a}/{b} W"),
                    (None, Some("vendor")) => "vendor (0xFF)".to_owned(),
                    _ => t.firmware_default.to_owned(),
                }
            )
        };
        ksni::ToolTip {
            title: "SV Power Utility".to_owned(),
            description,
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let view = self.snapshot();
        let t = text();
        // The tiers are the CLOSED LOOP's knobs: inert while the firmware owns the fan/PL/EPP
        // (`system`), so gray them out rather than let a click look effective (TASKS T3).
        let smart = view.control.source == PolicySource::File && view.control.name() == Some("sv");
        let mut items = vec![
            item(
                format!("{}: {}", t.control, view.control(&t)),
                false,
                |_| {},
            ),
            item(
                format!(
                    "{}: {}",
                    t.max_temp,
                    view.t_max
                        .map_or_else(|| "-".to_owned(), |x| format!("{x:.1} C"))
                ),
                false,
                |_| {},
            ),
            MenuItem::Separator,
            item(
                format!(
                    "{}: {}",
                    t.pl_cap,
                    view.limits.map_or_else(
                        || t.firmware_default.to_owned(),
                        |(a, b)| format!("{a}/{b} W")
                    )
                ),
                false,
                |_| {},
            ),
            MenuItem::Separator,
            // The control mode (TASKS A): a top-level switch, kept apart from the tiers.
            item(t.control_mode, false, |_| {}),
        ];
        if view.control.source == PolicySource::Invalid {
            items.push(item(t.mode_invalid, false, |_| {}));
        }
        let mode_selected = if view.control.source == PolicySource::Invalid {
            NO_SELECTION
        } else {
            mode_index(view.control.name().unwrap_or("system"))
        };
        items.push(
            RadioGroup {
                selected: mode_selected,
                select: Box::new(|tray: &mut Tray, i: usize| {
                    tray.set_mode(if i == 0 { "system" } else { "sv" });
                }),
                options: vec![radio(t.mode_labels[0], true), radio(t.mode_labels[1], true)],
            }
            .into(),
        );
        items.push(MenuItem::Separator);
        // The three tiers are POLICY PRESETS (TASKS T3): each writes the intent the
        // governor reads, so the tray never becomes a second strategy source.
        items.push(item(
            format!("{}: {}", t.tier, view.tier_line(&t)),
            false,
            |_| {},
        ));
        if view.tier.source == PolicySource::Invalid {
            items.push(item(t.tier_invalid, false, |_| {}));
        }
        let tier_selected = if view.tier.source == PolicySource::Invalid {
            NO_SELECTION
        } else {
            tier_index(view.tier.name().unwrap_or("balanced"))
        };
        items.push(
            RadioGroup {
                selected: tier_selected,
                select: Box::new(|tray: &mut Tray, i: usize| {
                    if let Some(tier) = TIERS.get(i) {
                        tray.set_tier(tier);
                    }
                }),
                options: TIERS
                    .iter()
                    .zip(t.tier_labels.iter())
                    .map(|(_, label)| radio(label, smart))
                    .collect(),
            }
            .into(),
        );
        items.push(MenuItem::Separator);
        items.push(item(t.quit, true, |tray| tray.signal(Signal::Quit)));
        items
    }
}

// ---------------------------------------------------------------------------
// Persistent hidden state
// ---------------------------------------------------------------------------

/// One XDG base directory: the variable when set and non-empty, else `$HOME/<fallback>`,
/// else the temp dir (headless fallback).
///
/// Keeping the three bases in one function is deliberate: the app entry once went to
/// `~/.config/applications` because "config" and "data" were confused, and a second copy of
/// this logic would let them drift again.
fn xdg_dir(variable: &str, fallback: &str) -> PathBuf {
    if let Some(value) = std::env::var_os(variable) {
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(fallback);
        }
    }
    std::env::temp_dir()
}

/// `$XDG_STATE_HOME/sv`, else `~/.local/state/sv`, else the temp dir.
fn state_dir() -> PathBuf {
    xdg_dir("XDG_STATE_HOME", ".local/state").join("sv")
}

fn state_path() -> PathBuf {
    state_dir().join("tray.state")
}

/// Read the remembered hidden flag. A missing or unreadable file means visible: the icon
/// appearing is the safe default (hiding is the surprise, not showing).
fn read_hidden(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .any(|line| line.trim() == "hidden=1" || line.trim() == "hidden=true")
        })
        .unwrap_or(false)
}

/// Persist the hidden flag through the shared user-file writer (TASKS S4, round 24):
/// 0644, `create_new` temp, symlink refusal, parent creation. The local temp+rename here was
/// a second implementation of the same thing, and it would follow a symlink planted at the
/// state path (the file lives under the user's own config dir, which other local processes
/// can write).
fn write_hidden(path: &Path, hidden: bool) -> std::io::Result<()> {
    sv_client::policy::write_user_file(path, &format!("hidden={}\n", u8::from(hidden)))
}

fn persist(hidden: bool) {
    persist_at(&state_path(), hidden);
}

fn persist_at(path: &Path, hidden: bool) {
    if let Err(err) = write_hidden(path, hidden) {
        eprintln!(
            "sv-tray: cannot record the hidden state at {}: {err}",
            path.display()
        );
    }
}

// ---------------------------------------------------------------------------
// Single instance + IPC
// ---------------------------------------------------------------------------

/// The result of trying to own the single-instance token.
#[derive(Debug)]
enum Claim {
    /// We own the socket; the listener serves `show`/`hide`/`quit`/`status`.
    Started(UnixListener),
    /// Another instance is alive and answering.
    Running,
    /// The token could not be created; the tray still runs, just without IPC.
    Unavailable(std::io::Error),
}

/// The per-user runtime directory (or the temp dir when `XDG_RUNTIME_DIR` is unset), where the
/// single-instance token lives.
fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Claim the single-instance token at `path` by binding a unix socket. `bind` is atomic, so of
/// two racing starts exactly one wins; the loser gets [`Claim::Running`] and the caller exits 0.
/// A STALE socket left by a crash (bind fails, nothing listening) is reclaimed, so a crash
/// never wedges the tray. Any other bind error still lets the tray run: losing IPC is not worth
/// refusing to show the icon.
fn claim_single_instance(path: &Path) -> Claim {
    match UnixListener::bind(path) {
        Ok(listener) => Claim::Started(listener),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                return Claim::Running;
            }
            let _ = std::fs::remove_file(path);
            match UnixListener::bind(path) {
                Ok(listener) => Claim::Started(listener),
                Err(err) => Claim::Unavailable(err),
            }
        }
        Err(err) => Claim::Unavailable(err),
    }
}

/// Forward one command to the instance that owns the token.
fn send_command(token: &Path, command: &str) -> Option<String> {
    let stream = UnixStream::connect(token).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    {
        let mut writer = stream.try_clone().ok()?;
        writer.write_all(command.as_bytes()).ok()?;
        writer.write_all(b"\n").ok()?;
    }
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    Some(line.trim().to_owned())
}

/// Serve commands on the single-instance socket until the process exits.
///
/// `hide` is the whole hidden state (2026-11-07): remember `hidden=1` here, then ask the main
/// loop to quit. `quit` leaves the remembered state alone. `status` just proves an instance is
/// running. Signals are sent, not performed here: the main loop owns the ksni handle, which
/// keeps this thread free of the deadlock described on [`Signal`].
fn serve(token_listener: UnixListener, signals: Sender<Signal>, hidden_state: PathBuf) {
    for stream in token_listener.incoming() {
        let Ok(stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).is_err() {
            continue;
        }
        let reply = match line.trim() {
            "hide" => {
                persist_at(&hidden_state, true);
                let _ = signals.send(Signal::Quit);
                "ok"
            }
            "quit" => {
                let _ = signals.send(Signal::Quit);
                "ok"
            }
            "status" => "running",
            _ => "unknown",
        };
        let mut writer = stream;
        let _ = writer.write_all(reply.as_bytes());
        let _ = writer.write_all(b"\n");
    }
}

// ---------------------------------------------------------------------------
// Autostart entries (per user)
// ---------------------------------------------------------------------------

fn autostart_path() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("autostart/sv-tray.desktop")
}

/// The application menu is DATA, not CONFIG: `$XDG_DATA_HOME/applications`, never
/// `$XDG_CONFIG_HOME/applications`.
fn app_menu_path() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share").join("applications/sv-tray.desktop")
}

/// A tray has no window and never sends the "startup finished" handshake, so the desktop
/// launcher would keep its busy cursor spinning forever. Both entries declare that they do
/// not participate in startup notification; KDE reads the `X-KDE-` variant.
const NO_STARTUP_NOTIFY: &str = "StartupNotify=false\nX-KDE-StartupNotify=false\n";

fn login_entry() -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=SV Tray\n\
         Comment=SV Power Utility tray (starts hidden if it was hidden before)\n\
         Exec={DEPLOYED_BIN} --at-login\n\
         X-KDE-autostart-after=panel\n\
         {NO_STARTUP_NOTIFY}"
    )
}

fn app_entry() -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=SV Power Utility\n\
         Comment=Show the SV tray icon\n\
         Exec={DEPLOYED_BIN}\n\
         Icon=temperature-normal\n\
         Terminal=false\n\
         {NO_STARTUP_NOTIFY}"
    )
}

/// `sv-tray autostart on|off|status`: the per-user login entry, plus an app-menu entry.
///
/// `off` removes only the login entry; the app-menu entry stays, because starting the tray by
/// hand is exactly how a hidden icon comes back.
fn autostart(verb: Option<&str>) -> Result<(), String> {
    let verb = verb.unwrap_or("status");
    match verb {
        "status" => {
            let login = if autostart_path().is_file() {
                "enabled"
            } else {
                "disabled"
            };
            println!("login entry: {login} ({})", autostart_path().display());
            println!(
                "app entry:   {} ({})",
                if app_menu_path().is_file() {
                    "present"
                } else {
                    "missing"
                },
                app_menu_path().display()
            );
            Ok(())
        }
        "on" => {
            sv_client::policy::write_user_file(&autostart_path(), &login_entry())
                .and_then(|()| sv_client::policy::write_user_file(&app_menu_path(), &app_entry()))
                .map_err(|err| format!("cannot write the autostart entries: {err}"))?;
            println!("autostart enabled ({})", autostart_path().display());
            Ok(())
        }
        "off" => match std::fs::remove_file(autostart_path()) {
            Ok(()) => {
                println!("autostart disabled ({})", autostart_path().display());
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                println!("autostart already disabled");
                Ok(())
            }
            Err(err) => Err(format!(
                "cannot remove {}: {err}",
                autostart_path().display()
            )),
        },
        other => Err(format!("autostart takes on|off|status, got {other:?}")),
    }
}

// ---------------------------------------------------------------------------
// Invocation
// ---------------------------------------------------------------------------

/// How this process was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Launch {
    /// The user launched it (app menu, command line): show the icon.
    Manual,
    /// The login entry: honour the remembered hidden state.
    Login,
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Run(Launch),
    Show,
    Hide,
    Quit,
    Status,
    Autostart(Option<String>),
    Help,
    Version,
}

const USAGE: &str = "\
sv-tray — SV Power Utility tray menu

USAGE
    sv-tray                 start and show the icon
    sv-tray --at-login      start unless the remembered state is hidden (autostart entry)
    sv-tray --show          start and show the icon (no-op if already running)
    sv-tray --hide          remember hidden and stop the tray
    sv-tray --quit          stop the tray (remembered state unchanged)
    sv-tray --status        report running / not running (hidden|visible at next login)
    sv-tray autostart [on|off|status]
                            manage the per-user login and app-menu entries
    sv-tray help            this text
    sv-tray --version       print the version
";

fn parse_args(args: &[String]) -> Result<Invocation, String> {
    match args {
        [] => Ok(Invocation::Run(Launch::Manual)),
        [flag] if flag == "--at-login" => Ok(Invocation::Run(Launch::Login)),
        [flag] if flag == "--show" => Ok(Invocation::Show),
        [flag] if flag == "--hide" => Ok(Invocation::Hide),
        [flag] if flag == "--quit" => Ok(Invocation::Quit),
        [flag] if flag == "--status" => Ok(Invocation::Status),
        [flag] if flag == "-h" || flag == "--help" || flag == "help" => Ok(Invocation::Help),
        [flag] if flag == "-V" || flag == "--version" => Ok(Invocation::Version),
        [verb] if verb == "autostart" => Ok(Invocation::Autostart(None)),
        [verb, action] if verb == "autostart" => {
            if matches!(action.as_str(), "on" | "off" | "status") {
                Ok(Invocation::Autostart(Some(action.clone())))
            } else {
                Err(format!("autostart takes on|off|status, got {action:?}"))
            }
        }
        [other, ..] => Err(format!("unknown argument {other:?}")),
    }
}

/// The visibility a fresh process should start with.
fn start_visible(launch: Launch, persisted_hidden: bool) -> bool {
    match launch {
        // The user just asked for the app: always show it, and forget the hidden state.
        Launch::Manual => true,
        Launch::Login => !persisted_hidden,
    }
}

fn spawn_tray(
    view: Arc<Mutex<View>>,
    config: GovernorConfig,
    signals: Sender<Signal>,
) -> Result<Handle<Tray>, String> {
    Tray {
        view,
        config,
        signals,
    }
    .spawn()
    .map_err(|err| err.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let invocation = match parse_args(&args) {
        Ok(invocation) => invocation,
        Err(err) => {
            eprintln!("sv-tray: {err}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    let token = runtime_dir().join("sv-tray.lock");
    match invocation {
        Invocation::Help => {
            print!("{USAGE}");
        }
        Invocation::Version => {
            println!("sv-tray {}", env!("CARGO_PKG_VERSION"));
        }
        Invocation::Autostart(verb) => {
            if let Err(err) = autostart(verb.as_deref()) {
                eprintln!("sv-tray: {err}");
                std::process::exit(2);
            }
        }
        Invocation::Status => {
            if send_command(&token, "status").is_some() {
                println!("running");
            } else if read_hidden(&state_path()) {
                println!("not running (hidden at next login)");
            } else {
                println!("not running (visible at next login)");
            }
        }
        Invocation::Show => {
            if send_command(&token, "status").is_some() {
                println!("already running");
            } else {
                run(Launch::Manual, &token);
            }
        }
        Invocation::Hide => {
            if send_command(&token, "hide").is_some() {
                println!("hidden; the tray is stopping");
            } else {
                // No instance: remember it, so a later `--at-login` stays quiet.
                persist(true);
                println!("hidden (no running instance)");
            }
        }
        Invocation::Quit => {
            let _ = send_command(&token, "quit");
        }
        Invocation::Run(launch) => run(launch, &token),
    }
}

fn run(launch: Launch, token: &Path) {
    run_at(launch, token, &state_path());
}

fn run_at(launch: Launch, token: &Path, hidden_state: &Path) {
    // The login entry must not keep a hidden tray resident (2026-11-07): hidden means
    // "remember it and stay out of the way", so there is no process at all.
    if !start_visible(launch, read_hidden(hidden_state)) {
        println!("sv-tray: hidden at next login; not starting (use `sv-tray --show`)");
        return;
    }

    let (signals, requests) = mpsc::channel();

    match claim_single_instance(token) {
        Claim::Running => {
            println!("sv-tray: already running");
            return;
        }
        Claim::Started(listener) => {
            let signals = signals.clone();
            let hidden_state = hidden_state.to_path_buf();
            std::thread::spawn(move || serve(listener, signals, hidden_state));
        }
        Claim::Unavailable(err) => {
            eprintln!(
                "sv-tray: warning: no IPC token at {} ({err}); \
                 `sv-tray --show/--hide/--quit` will not reach this instance",
                token.display()
            );
        }
    }

    // TASKS r42 S3: ONE loader for the socket AND the policy-file paths the CLI uses.
    let config = governor_config(Path::new(CONF));
    if launch == Launch::Manual {
        // The user asked for the app: the remembered state must not fight the next login.
        persist_at(hidden_state, false);
    }
    // Read the executor once before registering the icon, so the FIRST menu/tooltip frame is
    // already correct (it used to show the defaults until the first refresh).
    let initial = read_view(&config);
    // The last successful temperature timestamp lives here, not in `View` (round 18 S1).
    let mut last_temp_at = initial.t_max.is_some().then(Instant::now);
    let view = Arc::new(Mutex::new(initial));

    let handle = match spawn_tray(Arc::clone(&view), config.clone(), signals) {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("sv-tray: no StatusNotifierItem host ({err}); the tray menu needs one");
            std::process::exit(1);
        }
    };
    println!(
        "sv-tray: registered on the session bus, following {}",
        config.socket.display()
    );

    loop {
        // The icon is the process: while it is up, keep the view current every REFRESH and
        // act on the one signal that exists. A disconnected channel means the sender (and
        // therefore the tray) is gone, so quit too.
        match requests.recv_timeout(REFRESH) {
            Ok(Signal::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let mut fresh = read_view(&config);
                if fresh.t_max.is_some() {
                    last_temp_at = Some(now);
                }
                // A single silent `state` answer used to blank the temperature (`-`) even
                // though the executor had just answered `status` (TASKS S2, round 16). It is
                // carried only while the last success is younger than TEMP_STALE_AFTER
                // (round 18 S1): a permanently broken `state` must end at `-`, not an old lie.
                let cached_temp = view.lock().ok().and_then(|cached| cached.t_max);
                carry_last_temp(&mut fresh, cached_temp, last_temp_at, now);
                // Recompute/update only when something visible changed (2026-11-07 A1).
                // ksni already diffs the D-Bus signal; this saves the view replacement and
                // the handle call on an idle machine.
                let changed = view
                    .lock()
                    .is_ok_and(|mut cached| replace_if_changed(&mut cached, fresh));
                // The SNI service closing must still end the process even when the view did
                // not change (there would be no `update` call to notice it otherwise).
                if handle.is_closed() {
                    println!("sv-tray: SNI host went away; exiting");
                    break;
                }
                if changed && handle.update(|_tray| {}).is_none() {
                    println!("sv-tray: SNI host went away; exiting");
                    break;
                }
            }
        }
    }

    handle.shutdown().wait();
    let _ = std::fs::remove_file(token);
}

#[cfg(test)]
mod invocation_tests {
    use super::*;
    use sv_client::policy::unique_suffix;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn invocations_parse_without_touching_the_session() {
        assert_eq!(parse_args(&[]).unwrap(), Invocation::Run(Launch::Manual));
        assert_eq!(
            parse_args(&args(&["--at-login"])).unwrap(),
            Invocation::Run(Launch::Login)
        );
        assert_eq!(parse_args(&args(&["--show"])).unwrap(), Invocation::Show);
        assert_eq!(parse_args(&args(&["--hide"])).unwrap(), Invocation::Hide);
        assert_eq!(parse_args(&args(&["--quit"])).unwrap(), Invocation::Quit);
        assert_eq!(
            parse_args(&args(&["--status"])).unwrap(),
            Invocation::Status
        );
        assert_eq!(
            parse_args(&args(&["autostart", "on"])).unwrap(),
            Invocation::Autostart(Some("on".to_owned()))
        );
        assert_eq!(
            parse_args(&args(&["autostart"])).unwrap(),
            Invocation::Autostart(None)
        );
        assert!(parse_args(&args(&["autostart", "maybe"])).is_err());
        assert!(parse_args(&args(&["--nope"])).is_err());
    }

    #[test]
    fn a_manual_launch_always_shows_and_forgets_hidden() {
        assert!(start_visible(Launch::Manual, false));
        assert!(start_visible(Launch::Manual, true));
    }

    #[test]
    fn the_login_entry_honours_the_persisted_state() {
        assert!(start_visible(Launch::Login, false));
        assert!(!start_visible(Launch::Login, true));
    }

    #[test]
    fn the_hidden_state_round_trips() {
        let dir = std::env::temp_dir().join(format!("sv-tray-state-{}", std::process::id()));
        let path = dir.join("tray.state");
        assert!(!read_hidden(&path), "missing state means visible");
        write_hidden(&path, true).unwrap();
        assert!(read_hidden(&path));
        write_hidden(&path, false).unwrap();
        assert!(!read_hidden(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_entries_live_in_their_xdg_bases() {
        assert!(autostart_path().ends_with("autostart/sv-tray.desktop"));
        // DATA, not CONFIG: the app menu must never land in `~/.config/applications`.
        assert!(app_menu_path().ends_with("applications/sv-tray.desktop"));
        assert!(!app_menu_path().to_string_lossy().contains("/.config/"));
    }

    #[test]
    fn the_login_entry_starts_the_deployed_binary() {
        let login = login_entry();
        assert!(login.contains(DEPLOYED_BIN));
        assert!(login.contains("--at-login"));
        assert!(!login.contains("panafanpwr"));
        let app = app_entry();
        assert!(app.contains(DEPLOYED_BIN));
        assert!(!app.contains("--at-login"), "the app entry always shows");
    }

    /// The launcher must not wait for a startup handshake this program never sends: a tray
    /// has no window, so without these two keys KDE spins its busy cursor forever.
    #[test]
    fn both_entries_declare_no_startup_notification() {
        for entry in [login_entry(), app_entry()] {
            let lines: Vec<&str> = entry.lines().collect();
            assert!(lines.contains(&"StartupNotify=false"), "{entry}");
            assert!(lines.contains(&"X-KDE-StartupNotify=false"), "{entry}");
        }
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    /// 2026-11-07: `--hide` remembers hidden and asks the tray to quit; `--quit` must not
    /// touch the remembered state.
    #[test]
    fn hide_remembers_and_quits_while_quit_leaves_state_alone() {
        let dir = scratch_dir("serve");
        let token = dir.join("tray.lock");
        let state = dir.join("tray.state");
        write_hidden(&state, false).unwrap();

        let listener = UnixListener::bind(&token).unwrap();
        let (sender, signals) = mpsc::channel();
        let state_for_serve = state.clone();
        std::thread::spawn(move || serve(listener, sender, state_for_serve));

        assert_eq!(
            send_command(&token, "status").as_deref(),
            Some("running"),
            "status proves an instance is running"
        );
        assert_eq!(send_command(&token, "quit").as_deref(), Some("ok"));
        assert!(
            matches!(
                signals.recv_timeout(Duration::from_secs(2)),
                Ok(Signal::Quit)
            ),
            "quit must ask the loop to stop"
        );
        assert!(!read_hidden(&state), "--quit must not change the state");

        assert_eq!(send_command(&token, "hide").as_deref(), Some("ok"));
        assert!(
            matches!(
                signals.recv_timeout(Duration::from_secs(2)),
                Ok(Signal::Quit)
            ),
            "hide must also ask the loop to stop"
        );
        assert!(read_hidden(&state), "--hide must remember hidden=1");
    }

    /// 2026-11-07: a hidden login start must exit without claiming the token (no process).
    #[test]
    fn a_hidden_login_start_does_not_claim_or_spawn() {
        let dir = scratch_dir("login-hidden");
        let token = dir.join("tray.lock");
        let state = dir.join("tray.state");
        write_hidden(&state, true).unwrap();

        run_at(Launch::Login, &token, &state);

        assert!(!token.exists(), "no token means no process was spawned");
        assert!(read_hidden(&state), "the remembered state is unchanged");
    }
}

#[cfg(test)]
mod menu_refresh_tests {
    use super::*;
    use ksni::Tray as _;
    use sv_client::policy::unique_suffix;

    /// The config the test tray follows: the test listener's socket plus the documented policy
    /// paths (read-only in these tests). TASKS r42 S3 moved these paths INTO the config.
    fn test_config(socket: &Path) -> GovernorConfig {
        GovernorConfig {
            socket: socket.to_path_buf(),
            ..GovernorConfig::default()
        }
    }

    /// A listener that accepts one connection and never answers: the "executor wedged" case.
    fn silent_socket(tag: &str) -> (PathBuf, std::thread::JoinHandle<()>) {
        let path = std::env::temp_dir().join(format!(
            "sv-tray-silent-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let listener = UnixListener::bind(&path).expect("bind the silent socket");
        let server = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_millis(600));
            }
        });
        (path, server)
    }

    /// A listener that answers `status` but never answers `state`: the single failed read that
    /// must not blank the temperature (TASKS S2, round 16).
    fn status_only_socket(tag: &str) -> (PathBuf, std::thread::JoinHandle<()>) {
        let path = std::env::temp_dir().join(format!(
            "sv-tray-status-only-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let listener = UnixListener::bind(&path).expect("bind the status-only socket");
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut line = String::new();
                if let Ok(clone) = stream.try_clone() {
                    let _ = BufReader::new(clone).read_line(&mut line);
                }
                let status = r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,"ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,"power_mode":null,"power_watts":4.0,"effective_tier":null}"#;
                let reply = if line.contains("snapshot") {
                    // The current wire: the status works, the state read leaves no temperature
                    // (every register unknown), which is what this test needs to see.
                    format!(
                        r#"{{"reply":"snapshot","status":{status},"state":{{"temperatures_c":{{}},"aml":{{}},"platform":{{}}}}}}"#
                    )
                } else {
                    status.to_owned()
                };
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(b"\n");
            }
            // A second connection would mean the old two-request path. Give it a moment to
            // show up, without blocking the join when the snapshot path is the one taken.
            let _ = listener.set_nonblocking(true);
            std::thread::sleep(Duration::from_millis(300));
            if let Ok((_stream, _)) = listener.accept() {
                // Nothing to answer: the test only cares that it should not happen.
            }
        });
        (path, server)
    }

    /// A listener that answers one `snapshot-lean` with a full status + a temperature: the
    /// menu hook's happy path (TASKS r41 S7).
    fn snapshot_socket(tag: &str) -> (PathBuf, std::thread::JoinHandle<()>) {
        let path = std::env::temp_dir().join(format!(
            "sv-tray-snapshot-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let listener = UnixListener::bind(&path).expect("bind the snapshot socket");
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut line = String::new();
                if let Ok(clone) = stream.try_clone() {
                    let _ = BufReader::new(clone).read_line(&mut line);
                }
                let status = r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,"ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,"power_mode":null,"power_watts":4.0,"effective_tier":null}"#;
                let reply = format!(
                    r#"{{"reply":"snapshot","status":{status},"state":{{"temperatures_c":{{"skin1":41.5}},"aml":{{}},"platform":{{}}}}}}"#
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(b"\n");
            }
        });
        (path, server)
    }

    /// Menu labels from a view, without needing a session bus (ksni's menu types are plain).
    fn menu_labels(view: View, socket: &Path) -> Vec<String> {
        let (signals, _rx) = mpsc::channel();
        let tray = Tray {
            view: Arc::new(Mutex::new(view)),
            config: test_config(socket),
            signals,
        };
        tray.menu()
            .into_iter()
            .filter_map(|item| match item {
                MenuItem::Standard(item) => Some(item.label),
                _ => None,
            })
            .collect()
    }

    /// Round 16: one failed `state` read keeps the last temperature. Round 18 S1: only for
    /// TEMP_STALE_AFTER (30 s); after that the menu must render `-`, and a recovery shows at
    /// once. The timestamp stays outside `View`, so the A1 no-change suppression still works.
    #[test]
    fn a_missing_state_read_carries_temperature_only_for_a_bounded_time() {
        let (path, server) = status_only_socket("temp");
        let fresh = read_view_with_timeout(&test_config(&path), MENU_REFRESH_TIMEOUT);
        assert!(
            fresh.reachable,
            "status answered, so the executor is reachable"
        );
        assert!(
            fresh.t_max.is_none(),
            "the silent state read leaves no temperature"
        );

        // The last SUCCESSFUL temperature read was 29 s ago.
        let now = Instant::now();
        let last = now - Duration::from_secs(29);
        let mut cached = fresh.clone();
        cached.t_max = Some(41.5);

        // < 30 s: carry the value, and the carried view equals the cache, so the A1
        // "no change -> no handle update" path still sees equality.
        let mut within = fresh.clone();
        carry_last_temp(&mut within, cached.t_max, Some(last), now);
        assert_eq!(
            within, cached,
            "inside the bound the carried view must equal the cache"
        );
        let mut store = cached.clone();
        assert!(
            !replace_if_changed(&mut store, within.clone()),
            "A1: an unchanged view must not trigger a handle update"
        );
        let labels = menu_labels(within, &path);
        assert!(
            labels.iter().any(|label| label.ends_with("41.5 C")),
            "{labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label.ends_with(": -")),
            "a single failed read must not show a dash: {labels:?}"
        );

        // > 30 s: the cache expires; the menu shows `-` instead of an old number.
        let stale_at = last + TEMP_STALE_AFTER + Duration::from_secs(1);
        let mut stale = fresh.clone();
        carry_last_temp(&mut stale, cached.t_max, Some(last), stale_at);
        assert_eq!(stale.t_max, None, "a stale value must be dropped");
        let labels = menu_labels(stale.clone(), &path);
        assert!(
            labels.iter().any(|label| label.ends_with(": -")),
            "a stale temperature must render a dash: {labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label.ends_with("41.5 C")),
            "{labels:?}"
        );

        // Recovery: a real reading wins immediately, no waiting for more ticks.
        let recovered_at = stale_at + Duration::from_secs(5);
        let mut recovered = stale;
        recovered.t_max = Some(32.0);
        carry_last_temp(&mut recovered, Some(41.5), Some(recovered_at), recovered_at);
        assert_eq!(recovered.t_max, Some(32.0));
        let labels = menu_labels(recovered, &path);
        assert!(
            labels.iter().any(|label| label.ends_with("32.0 C")),
            "{labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label.ends_with(": -")),
            "{labels:?}"
        );

        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn invalid_policy_files_warn_in_the_menu_and_select_nothing() {
        let view = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("turbo".to_owned())),
            control: sv_core::classify_control(sv_core::PolicyRead::Value("s v".to_owned())),
            ..View::default()
        };
        let (signals, _rx) = mpsc::channel();
        let tray = Tray {
            view: Arc::new(Mutex::new(view)),
            config: test_config(Path::new("/tmp/does-not-matter")),
            signals,
        };
        let items = tray.menu();
        let labels: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Standard(item) => Some(item.label.clone()),
                _ => None,
            })
            .collect();
        let t = text();
        assert!(labels.contains(&t.mode_invalid.to_owned()), "{labels:?}");
        assert!(labels.contains(&t.tier_invalid.to_owned()), "{labels:?}");
        let selected: Vec<usize> = items
            .iter()
            .filter_map(|item| match item {
                MenuItem::RadioGroup(group) => Some(group.selected),
                _ => None,
            })
            .collect();
        assert_eq!(
            selected,
            vec![NO_SELECTION, NO_SELECTION],
            "an invalid file must not highlight a fallback while the label says invalid"
        );
    }

    /// TASKS S16: a poisoned view lock must keep the last values and say so, not render a
    /// default panel that looks like a dead executor.
    #[test]
    fn a_poisoned_view_keeps_the_last_values_and_says_so() {
        let (signals, _rx) = mpsc::channel();
        let view = Arc::new(Mutex::new(View {
            reachable: true,
            ..View::default()
        }));
        let poison = Arc::clone(&view);
        let _ = std::thread::spawn(move || {
            let _guard = poison.lock().expect("fresh lock");
            panic!("poison the view lock");
        })
        .join();
        let tray = Tray {
            view,
            config: test_config(Path::new("/tmp/does-not-matter")),
            signals,
        };
        let snap = tray.snapshot();
        assert!(!snap.reachable);
        assert!(snap.error.contains("poisoned"), "{}", snap.error);
        // Rendering must still work (no panic, no empty menu).
        assert!(!tray.menu().is_empty());
    }

    /// TASKS S4: the hidden-state write refuses a symlink at the state path. The old local
    /// temp+rename would have followed it and replaced the target.
    #[test]
    fn the_hidden_state_refuses_a_planted_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-hidden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch");
        let target = dir.join("target");
        std::fs::write(&target, "keep me\n").expect("target");
        let path = dir.join("state");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");

        assert!(
            write_hidden(&path, true).is_err(),
            "must refuse the symlink"
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("target"),
            "keep me\n",
            "the symlink target must not be replaced"
        );

        std::fs::remove_file(&path).expect("unlink");
        write_hidden(&path, true).expect("a plain file is written");
        assert_eq!(std::fs::read_to_string(&path).expect("state"), "hidden=1\n");
        assert!(read_hidden(&path));
        write_hidden(&path, false).expect("update");
        assert!(!read_hidden(&path));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_max_temp_label_says_what_it_is() {
        assert_eq!(EN.max_temp, "max (all)");
        assert_eq!(ZH.max_temp, "最高（全部）");
    }

    #[test]
    fn a_silent_executor_costs_at_most_the_menu_deadline() {
        let (path, server) = silent_socket("view");
        let start = Instant::now();
        let view = read_view_with_timeout(&test_config(&path), MENU_REFRESH_TIMEOUT);
        let elapsed = start.elapsed();
        assert!(!view.reachable, "a silent executor is unreachable");
        assert!(
            elapsed < Duration::from_millis(300),
            "read_view took {elapsed:?}, the menu would be delayed"
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    /// TASKS r41 S7: the menu hook refreshes the executor state within its deadline but keeps
    /// the PPD profile from the slow path -- the hook must not spawn `busctl`.
    #[test]
    fn the_menu_hook_keeps_the_cached_ppd_profile() {
        let (path, server) = snapshot_socket("menu-ppd");
        let cached = View {
            claim: "auto:cool".to_owned(),
            mode: "live".to_owned(),
            spp: "performance".to_owned(),
            reachable: true,
            t_max: Some(30.0),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached));
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::clone(&view),
            config: test_config(&path),
            signals,
        };

        tray.menu_about_to_show();

        let refreshed = view.lock().unwrap();
        assert!(refreshed.reachable, "the executor answered");
        assert_eq!(
            refreshed.claim, "auto:quiet",
            "the executor half of the view must refresh"
        );
        assert_eq!(refreshed.t_max, Some(41.5));
        assert_eq!(
            refreshed.spp, "performance",
            "the PPD profile is cached by the slow path, not re-read in the menu"
        );
        drop(refreshed);

        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    /// TASKS r42 S3: a custom `intent_file`/`mode_file` reaches the tray's WRITES and its
    /// DISPLAY. Before this, the buttons wrote the compiled-in `/var/lib/sv/{tier,mode}` while
    /// `sv intent` honoured the config -- the button looked broken.
    #[test]
    fn a_custom_policy_path_reaches_the_trays_writes_and_view() {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-cfg-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            // Nothing listens here: the view must still be built from the policy files.
            socket: dir.join("control.sock"),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            fan_source_file: dir.join("fan-source"),
            auto_tier_file: dir.join("auto-tier"),
            manual_fan_file: dir.join("manual-fan"),
            ..GovernorConfig::default()
        };
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::new(Mutex::new(View::default())),
            config: config.clone(),
            signals,
        };

        tray.set_tier("performance");
        assert_eq!(
            std::fs::read_to_string(dir.join("tier")).unwrap().trim(),
            "performance",
            "the tier button must write the config's intent_file"
        );
        tray.set_mode("system");
        assert_eq!(
            std::fs::read_to_string(dir.join("mode")).unwrap().trim(),
            "system",
            "the mode button must write the config's mode_file"
        );

        // The same paths feed the view (the old code read the compiled-in defaults here).
        let view = read_view_with_timeout(&config, Duration::from_millis(100));
        assert_eq!(view.tier.name(), Some("performance"));
        assert_eq!(view.control.name(), Some("system"));
        assert!(!view.reachable, "no executor listens on the temp socket");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r42 S2: a click must not block the ksni task for the 8 s `read_view` deadline.
    /// With a silent executor both buttons return in one short deadline and the cached
    /// claim/temperature survive; the 5 s loop does the next full refresh.
    #[test]
    fn a_menu_click_does_not_wait_for_a_silent_executor() {
        let (path, server) = silent_socket("click");
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-click-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: path.clone(),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            ..GovernorConfig::default()
        };
        let cached = View {
            claim: "auto:quiet".to_owned(),
            reachable: true,
            t_max: Some(42.0),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached.clone()));
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::clone(&view),
            config,
            signals,
        };

        let start = Instant::now();
        tray.set_tier("performance");
        let tier_elapsed = start.elapsed();
        let start = Instant::now();
        tray.set_mode("system");
        let mode_elapsed = start.elapsed();

        assert!(
            tier_elapsed < Duration::from_millis(300),
            "set_tier blocked the menu for {tier_elapsed:?}"
        );
        assert!(
            mode_elapsed < Duration::from_millis(300),
            "set_mode blocked the menu for {mode_elapsed:?}"
        );
        let kept = view.lock().unwrap();
        assert_eq!(kept.claim, "auto:quiet", "the cached claim must survive");
        assert_eq!(
            kept.t_max,
            Some(42.0),
            "the cached temperature must survive"
        );

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other half of TASKS r42 S2: with a HEALTHY executor the click refresh must update
    /// the view immediately (the short deadline is not a "never refresh" switch).
    #[test]
    fn a_click_refreshes_the_view_when_the_executor_answers() {
        let (path, server) = snapshot_socket("click-ok");
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-click-ok-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: path.clone(),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            ..GovernorConfig::default()
        };
        let cached = View {
            claim: "auto:cool".to_owned(),
            reachable: true,
            t_max: Some(30.0),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached));
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::clone(&view),
            config,
            signals,
        };

        tray.set_tier("performance");
        let refreshed = view.lock().unwrap();
        assert_eq!(
            refreshed.claim, "auto:quiet",
            "the click must pick up the executor's current claim"
        );
        assert_eq!(refreshed.t_max, Some(41.5), "and its current temperature");
        assert_eq!(
            refreshed.tier.name(),
            Some("performance"),
            "and the tier it just wrote (through the config's intent_file)"
        );
        drop(refreshed);

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_menu_hook_keeps_the_cached_view_when_the_refresh_times_out() {
        let (path, server) = silent_socket("menu");
        let cached = View {
            claim: "auto:quiet".to_owned(),
            reachable: true,
            t_max: Some(42.0),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached.clone()));
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::clone(&view),
            config: test_config(&path),
            signals,
        };

        let start = Instant::now();
        tray.menu_about_to_show();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(300),
            "the menu hook took {elapsed:?}"
        );
        assert_eq!(
            *view.lock().unwrap(),
            cached,
            "a timed-out refresh must not replace the cached view"
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
