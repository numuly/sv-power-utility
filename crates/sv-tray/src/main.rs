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
use sv_client::paths::tier_index;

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
/// TASKS r43.3 T10: how long a missing power READING may reuse the last measured watts.
///
/// Three refresh periods: the executor can legitimately return `null` for one frame (two
/// display reads closer than its 0.5 s RAPL window), so a single empty frame must not blank the
/// header; a permanently broken RAPL path ends at no `W` instead of an old number.
const POWER_STALE_AFTER: Duration = Duration::from_secs(15);
/// The deployed path. Hard-coded on purpose: `current_exe()` would bake in
/// `target/release/...` when `autostart on` is run from a development build.
const DEPLOYED_BIN: &str = "/usr/local/bin/sv-tray";

/// UI strings, chosen from the environment so the tray follows the system language (the
/// retired panel did the same; HISTORY gui commits). English is the fallback.
///
/// r43.2 terms come from the design's §12.2 table: user-facing words only (`供电`, `风扇 21 %`,
/// `sv 自动`, `EC 曲线`); the technical vocabulary stays in `sv status`/`sv policy`.
#[derive(Clone, Copy)]
struct Text {
    unreachable_prefix: &'static str,
    manual: &'static str,
    firmware: &'static str,
    mode_invalid: &'static str,
    tier_invalid: &'static str,
    invalid: &'static str,
    battery: &'static str,
    tier_labels: [&'static str; 4],
    quit: &'static str,
    details: &'static str,
    firmware_toggle: &'static str,
    recommended: &'static str,
    /// `自动`/`Auto`: the status line's intent word (the old `智能` overlapped with the tier).
    auto_word: &'static str,
    hot_word: &'static str,
    hold: &'static str,
    manual_first: &'static str,
    no_power: &'static str,
    sensor_lost: &'static str,
    record_stale: &'static str,
    /// Labels (the full-width `：`/`: ` goes in `colon`).
    temp_label: &'static str,
    fan_label: &'static str,
    hint: &'static str,
    colon: &'static str,
    skin: &'static str,
    /// `vr` is the processor supply temperature; the user word is `供电`.
    supply: &'static str,
    fan_sv: &'static str,
    fan_ec: &'static str,
    fan_released: &'static str,
    unknown: &'static str,
    quiet: &'static str,
    cool: &'static str,
}

const EN: Text = Text {
    unreachable_prefix: "executor unreachable",
    manual: "Manual",
    firmware: "Firmware",
    mode_invalid: "mode file invalid",
    tier_invalid: "intent file invalid",
    invalid: "invalid",
    battery: "battery",
    tier_labels: ["Auto", "Power saver", "Balanced", "Performance"],
    quit: "Quit tray",
    details: "Details",
    firmware_toggle: "Firmware control (sv dormant)",
    recommended: "recommended",
    auto_word: "Auto",
    hot_word: "hot",
    hold: "Hold",
    manual_first: "manual tier wins",
    no_power: "no power reading",
    sensor_lost: "sensor lost",
    record_stale: "record stale",
    temp_label: "Temp",
    fan_label: "Fan",
    hint: "Notice",
    colon: ": ",
    skin: "skin",
    supply: "supply",
    fan_sv: "sv auto",
    fan_ec: "EC curve",
    fan_released: "EC curve (released)",
    unknown: "unknown",
    quiet: "quiet",
    cool: "cool",
};

const ZH: Text = Text {
    unreachable_prefix: "执行器不可达",
    manual: "手动",
    firmware: "固件管理",
    mode_invalid: "mode 文件无效",
    tier_invalid: "档位文件无效",
    invalid: "无效",
    battery: "电池",
    tier_labels: ["自动", "省电", "平衡", "性能"],
    quit: "退出托盘",
    details: "详情",
    firmware_toggle: "由固件管理(sv 休眠)",
    recommended: "推荐",
    auto_word: "自动",
    hot_word: "热",
    hold: "保持",
    manual_first: "手动档优先",
    no_power: "无功率读数",
    sensor_lost: "传感器失联",
    record_stale: "记录过期",
    temp_label: "温度",
    fan_label: "风扇",
    hint: "提示",
    colon: ":",
    skin: "皮肤",
    supply: "供电",
    fan_sv: "sv 自动",
    fan_ec: "EC 曲线",
    fan_released: "EC 曲线(已释放)",
    unknown: "未知",
    quiet: "静音",
    cool: "散热",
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

    /// The tier radio's index order is `TIERS` (r43: the only radio axis left).
    #[test]
    fn the_tiers_map_to_the_radio_indices() {
        assert_eq!(tier_index("auto"), 0);
        assert_eq!(tier_index("power-saver"), 1);
        assert_eq!(tier_index("balanced"), 2);
        assert_eq!(tier_index("performance"), 3);
        assert_eq!(tier_index(""), 2, "no intent means balanced");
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
    /// The user tier, three-state (round 22): invalid is shown as unknown, not defaulted.
    tier: TierRead,
    /// The tier the OS lever is actually following (SV-TASKS §7.2), read from the status:
    /// the same as `intent` on AC, but `power-saver` on battery. Empty when unreported.
    effective_tier: String,
    /// The control mode, three-state (round 22).
    control: ControlRead,
    t_max: Option<f64>,
    reachable: bool,
    error: String,
    // ---- r43 T1: everything below comes from the SAME snapshot + policy read ----
    /// Package power from the executor's RAPL sample (display value).
    power_w: Option<f64>,
    /// The EC temperature map (`skin1`/`skin2`/`vr`/`memory`/`charger1`), for the details and
    /// the hot-state icon.
    temps: std::collections::BTreeMap<String, Option<f64>>,
    /// `None` = unknown (treated as AC for display, but the battery icon needs the truth).
    on_ac: Option<bool>,
    /// A live manual-fan marker owns the fan (TASKS S1b).
    manual: bool,
    /// Where the fan speed came from last (`continuous|manual|released|ec`).
    fan_source: Option<sv_core::FanSource>,
    /// The PROVENANCE of that value (TASKS r43.4 T14): a missing/stale/invalid file is
    /// `unknown`, never "the EC curve" by default.
    fan_source_source: Option<PolicySource>,
    /// The auto controller's last measured load and reason (policy snapshot).
    auto_load: Option<f64>,
    auto_reason: Option<String>,
    // ---- r43 T3: the auto scheduler's published clocks (elapsed, computed at read time) ----
    auto_source: Option<PolicySource>,
    auto_error: Option<String>,
    auto_since_elapsed: Option<u64>,
    auto_entry_elapsed: Option<u64>,
    auto_exit_elapsed: Option<u64>,
    /// How old the published record is (its own `boottime`), for `记录: file（3 s 前）`.
    auto_age: Option<u64>,
}

impl View {
    /// The localized tier label for a wire name.
    fn tier_label(&self, name: &str, t: &Text) -> String {
        match name {
            "auto" | "power-saver" | "balanced" | "performance" => {
                t.tier_labels[tier_index(name)].to_owned()
            }
            _ => t.invalid.to_owned(),
        }
    }

    /// The effective tier (what the OS lever/PL actually follow), localized.
    fn effective_label(&self, t: &Text) -> String {
        let name = if self.effective_tier.is_empty() {
            "balanced"
        } else {
            self.effective_tier.as_str()
        };
        self.tier_label(name, t)
    }

    /// The top gray row (r43.2 §13): `intent → effective · W · °C`.
    ///
    /// `●` appears ONLY for the two states that need attention (hot, unreachable), so it never
    /// doubles. The temperature is an integer here; the tooltip/details keep one decimal.
    fn status_line(&self, t: &Text) -> String {
        let base = self.status_base(t);
        if !self.reachable {
            return format!("● {base}");
        }
        if self.hot() {
            return format!("● {} · {base}", t.hot_word);
        }
        base
    }

    /// Who controls the machine and at which tier, WITHOUT the numeric suffix. The tooltip
    /// (r43.2, owner: one line) uses exactly this; the status line adds power/temperature.
    fn status_head(&self, t: &Text) -> String {
        self.status_parts(t).0
    }

    /// `(head, show_power, show_temperature)` for the state. One classification, so the header
    /// and the tooltip cannot disagree.
    fn status_parts(&self, t: &Text) -> (String, bool, bool) {
        if !self.reachable {
            return (t.unreachable_prefix.to_owned(), false, false);
        }
        if self.control.source == PolicySource::Invalid {
            return (format!("{}({})", t.firmware, t.mode_invalid), false, false);
        }
        if self.control.name() == Some("system") {
            return (t.firmware.to_owned(), false, true);
        }
        if self.manual {
            let duty = self
                .claim
                .strip_prefix("override:")
                .and_then(|d| d.parse::<u8>().ok())
                .unwrap_or(0);
            return (format!("{} · {duty} %", t.manual), false, false);
        }
        if self.tier.source == PolicySource::Invalid {
            let chosen = self
                .tier
                .name()
                .map_or_else(|| t.invalid.to_owned(), |n| self.tier_label(n, t));
            return (format!("{chosen}({})", t.tier_invalid), false, false);
        }
        if self.on_ac == Some(false) {
            return (format!("{}({})", t.tier_labels[1], t.battery), true, true);
        }
        if self.tier.name() == Some("auto") {
            let effective = self.effective_label(t);
            let effective = if self.auto_source == Some(PolicySource::Invalid) {
                format!("{effective}({})", t.record_stale)
            } else {
                effective
            };
            return (format!("{} → {effective}", t.auto_word), true, true);
        }
        (
            self.tier
                .name()
                .map_or_else(|| t.invalid.to_owned(), |n| self.tier_label(n, t)),
            true,
            true,
        )
    }

    /// The status line: head + power + an integer °C, per the state's flags.
    fn status_base(&self, t: &Text) -> String {
        let (head, show_power, show_temperature) = self.status_parts(t);
        let mut parts = vec![head];
        if show_power {
            if let Some(watts) = self.power_w {
                parts.push(format!("{watts:.1} W"));
            }
        }
        if show_temperature {
            if let Some(temp) = self.t_max {
                parts.push(format!("{temp:.0} °C"));
            }
        }
        parts.join(" · ")
    }

    /// Whether the machine is hot (skin >= 43 C or VR >= 52 C: the governor's own lines).
    fn hot(&self) -> bool {
        self.t_max.is_some_and(|temp| temp >= 43.0)
            || self
                .temps
                .get("vr")
                .copied()
                .flatten()
                .is_some_and(|vr| vr >= 52.0)
    }

    /// The five EC temperatures in ONE line with a single `°C` at the end.
    fn temps_line(&self, t: &Text) -> String {
        let temp = |key: &str| {
            self.temps
                .get(key)
                .copied()
                .flatten()
                .map_or_else(|| "-".to_owned(), |value| format!("{value:.1}"))
        };
        format!(
            "{} {}/{} · {} {} °C",
            t.skin,
            temp("skin1"),
            temp("skin2"),
            t.supply,
            temp("vr")
        )
    }

    /// The fan in user words: `21 %（sv 自动）`, or `EC 曲线（静音）` when the EC owns it.
    fn fan_summary(&self, t: &Text) -> String {
        if let Some(duty) = self.claim.strip_prefix("override:") {
            return format!("{duty} %({})", self.source_word(t));
        }
        if let Some(curve) = self.claim.strip_prefix("auto:") {
            let curve = if curve == "quiet" { t.quiet } else { t.cool };
            return format!("{}({curve})", t.fan_ec);
        }
        t.fan_ec.to_owned()
    }

    fn source_word(&self, t: &Text) -> &'static str {
        // TASKS r43.4 T14: a missing/stale/invalid fan-source file means UNKNOWN, not "the EC
        // curve" -- the governor may still be pinning a curve, and claiming `EC` there is the
        // same "default value pretending to be a fact" this project keeps fixing.
        if self.fan_source_source != Some(PolicySource::File) {
            return t.unknown;
        }
        match self.fan_source {
            Some(sv_core::FanSource::Continuous) => t.fan_sv,
            Some(sv_core::FanSource::Manual) => t.manual,
            Some(sv_core::FanSource::Released) => t.fan_released,
            Some(sv_core::FanSource::Ec) | None => t.fan_ec,
        }
    }

    /// The auto word for a paused controller (`保持（原因）`), or `None` when it is scheduling.
    fn auto_paused(&self, t: &Text) -> Option<String> {
        let reason = self.auto_reason.as_deref().unwrap_or("");
        if self.tier.name() != Some("auto") {
            return Some(format!("{}({})", t.hold, t.manual_first));
        }
        if reason == "battery" {
            return Some(format!("{}({})", t.hold, t.battery));
        }
        if reason.starts_with("hold (mode=system)") {
            return Some(format!("{}(mode=system)", t.hold));
        }
        if reason.starts_with("hold (sensor") {
            return Some(format!("{}({})", t.hold, t.sensor_lost));
        }
        if reason.starts_with("hold (no power)") {
            return Some(format!("{}({})", t.hold, t.no_power));
        }
        None
    }

    /// The details' auto row: `平衡 → 13 W/5 s 后 性能` (the rule lives here; the tooltip only
    /// carries the next step, so the two never repeat the same sentence).
    fn auto_detail(&self, t: &Text) -> String {
        if let Some(paused) = self.auto_paused(t) {
            return paused;
        }
        let reason = self.auto_reason.as_deref().unwrap_or("");
        let (perf, balanced) = (t.tier_labels[3], t.tier_labels[2]);
        let next = if reason.starts_with("load (entry") {
            match self.auto_entry_elapsed {
                Some(seconds) => format!(
                    "{} s 后 {perf}",
                    sv_core::policy_state::AUTO_ENTRY_S.saturating_sub(seconds)
                ),
                None => "--".to_owned(),
            }
        } else if reason.starts_with("idle (exit") {
            match self.auto_exit_elapsed {
                Some(seconds) => format!(
                    "{} s 后 {balanced}",
                    sv_core::policy_state::AUTO_EXIT_S.saturating_sub(seconds)
                ),
                None => "--".to_owned(),
            }
        } else if self.effective_tier == "performance" {
            format!(
                "<{} W/{} s 后 {balanced}",
                sv_core::policy_state::AUTO_EXIT_W,
                sv_core::policy_state::AUTO_EXIT_S
            )
        } else {
            format!(
                "{} W/{} s 后 {perf}",
                sv_core::policy_state::AUTO_ENTRY_W,
                sv_core::policy_state::AUTO_ENTRY_S
            )
        };
        format!("{} → {next}", self.effective_label(t))
    }

    /// At most ONE abnormal row, in words (`提示：档位文件无效`); the raw error stays in
    /// `sv policy`/`sv status`.
    fn abnormal(&self, t: &Text) -> Option<String> {
        let reason = if self.tier.source == PolicySource::Invalid {
            Some(t.tier_invalid)
        } else if self.control.source == PolicySource::Invalid {
            Some(t.mode_invalid)
        } else if self.tier.name() == Some("auto")
            && self.auto_source == Some(PolicySource::Invalid)
        {
            Some(t.record_stale)
        } else {
            None
        };
        reason.map(|reason| format!("{}{}{reason}", t.hint, t.colon))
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
    read_view_with_timeout(config, Duration::from_secs(8))
}

/// Read one `Snapshot` with the caller's deadline. The typed decoder (and the fallback for an
/// executor that predates `Snapshot`) lives in `sv-client`, so the tray never parses JSON.
///
/// TASKS r43.2 T7: the tray does NOT read PPD any more (no `busctl` child every 5 s); the
/// system power profile lives in `sv status`.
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
    // The executor reports the lever's tier; when it does not, the policy snapshot's own
    // computation (battery/system rules) is the truthful fallback -- never the chosen tier.
    view.effective_tier = snapshot
        .effective_tier()
        .map_or_else(|| policy.effective_tier.name().to_owned(), str::to_owned);
    view.t_max = snapshot.max_temp();
    // r43 T1: the same snapshot and the same policy read feed the new header/details --
    // no extra request, no second strategy source.
    view.power_w = snapshot.power_w();
    view.temps = snapshot.temperatures().clone();
    view.on_ac = policy.on_ac;
    view.manual = matches!(policy.manual_fan, sv_core::ManualFanState::Active);
    view.fan_source = policy.fan_source;
    view.fan_source_source = Some(policy.fan_source_source);
    view.auto_load = policy.auto_load;
    view.auto_reason = policy.auto_reason.clone();
    view.auto_source = Some(policy.auto_source);
    view.auto_error = policy.auto_error.clone();
    view.auto_since_elapsed = policy.auto_since_elapsed;
    view.auto_entry_elapsed = policy.auto_entry_elapsed;
    view.auto_exit_elapsed = policy.auto_exit_elapsed;
    view.auto_age = policy.auto_age;
    view.reachable = true;
    view
}

/// A complete refresh for the menu-open hook: `None` means "keep the cached view".
///
/// A status answer without a state answer is not enough for the menu (the temperature line
/// would go blank), and a timeout is exactly the "executor wedged" case the hook must survive.
fn read_view_fresh(config: &GovernorConfig, timeout: Duration) -> Option<View> {
    let view = read_view_with_timeout(config, timeout);
    // TASKS r43.4 T13: reachable is enough. A missing temperature/power is filled by the
    // shared carry merge (30 s / 15 s); requiring `t_max.is_some()` here made a single failed
    // `state` read (or a fresh RAPL baseline) skip the merge entirely.
    view.reachable.then_some(view)
}

/// When the last successful temperature/power read happened (TASKS r43.4 T13).
///
/// Kept OUTSIDE [`View`] on purpose: [`View`] equality drives the A1 "no change, no update"
/// rule, and a per-tick timestamp would defeat it.
#[derive(Clone, Copy, Debug, Default)]
struct CarryStamps {
    temp: Option<Instant>,
    power: Option<Instant>,
}

/// Note which display values a FRESH read actually carried (never the merged ones).
///
/// An unreachable read clears both stamps: an outage must not let old values come back.
fn note_fresh(stamps: &mut CarryStamps, fresh: &View, now: Instant) {
    if !fresh.reachable {
        *stamps = CarryStamps::default();
        return;
    }
    if fresh.t_max.is_some() {
        stamps.temp = Some(now);
    }
    if fresh.power_w.is_some() {
        stamps.power = Some(now);
    }
}

/// Fill a REACHABLE fresh view's missing display values from the cache, within the bounds.
///
/// TASKS r43.4 T13: ONE merge for all three read paths (the 5 s tick, the menu-open hook and a
/// menu click). They used to diverge: the menu/click path replaced the view outright and could
/// drop the watts for a tick even though the 5 s path carried them. A missing temperature is
/// filled for 30 s (one failed `state` read), a missing power for 15 s (the executor's RAPL
/// window) -- and a permanently broken path ends at `-`/no `W`, not an old number.
fn merge_carry(fresh: &mut View, cached: &View, stamps: &CarryStamps, now: Instant) {
    if !fresh.reachable {
        return;
    }
    if fresh.t_max.is_none()
        && stamps
            .temp
            .is_some_and(|at| now.saturating_duration_since(at) < TEMP_STALE_AFTER)
    {
        fresh.t_max = cached.t_max;
    }
    if fresh.power_w.is_none()
        && stamps
            .power
            .is_some_and(|at| now.saturating_duration_since(at) < POWER_STALE_AFTER)
    {
        fresh.power_w = cached.power_w;
    }
}

/// Store `fresh` only when it differs, returning the A1 "should update the SNI" signal./// Store `fresh` only when it differs, returning the A1 "should update the SNI" signal.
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
    /// Shared with the main loop (TASKS r43.4 T13): the menu-open/click paths must carry the
    /// same display values as the 5 s tick instead of replacing the view outright.
    stamps: Arc<Mutex<CarryStamps>>,
}

impl Tray {
    /// Note what a fresh read carried, then fill what it lacked from the cache (T13).
    fn absorb(&self, mut fresh: View) -> View {
        let now = Instant::now();
        let stamps = {
            let mut stamps = self
                .stamps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            note_fresh(&mut stamps, &fresh, now);
            *stamps
        };
        let cached = self.snapshot();
        merge_carry(&mut fresh, &cached, &stamps, now);
        fresh
    }

    fn refresh(&self) {
        // TASKS r42 S2: a click runs on the ksni task, so the 8 s `read_view` deadline would
        // freeze the menu. A short deadline + "keep the cached view" is enough; the 5 s loop
        // refreshes everything else. (Same rule as the menu-open hook.)
        let Some(fresh) = read_view_fresh(&self.config, CLICK_REFRESH_TIMEOUT) else {
            return;
        };
        let fresh = self.absorb(fresh);
        match self.view.lock() {
            Ok(mut view) => *view = fresh,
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

    /// The firmware toggle (r43 §2): checked means `mode=system`; clicking flips it.
    ///
    /// It is a POLICY write like `sv mode`, so it stays available when the executor is
    /// unreachable -- the file takes effect when the executor/the loop is back.
    fn toggle_firmware(&mut self) {
        let system = self.snapshot().control.name() == Some("system");
        self.set_mode(if system { "sv" } else { "system" });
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

/// A read-only, informative row (the header and every details row).
///
/// `Disposition::Informative` is what tells the host "this is a state, not an action"; the
/// starred TASKS r43 layout keeps exactly one such row at the top and the rest in the submenu.
fn info(label: impl Into<String>) -> MenuItem<Tray> {
    MenuItem::Standard(StandardItem {
        label: label.into(),
        enabled: false,
        disposition: ksni::menu::Disposition::Informative,
        ..Default::default()
    })
}

fn radio(label: impl Into<String>, enabled: bool) -> RadioItem {
    RadioItem {
        label: label.into(),
        enabled,
        ..Default::default()
    }
}

/// The firmware toggle: checked = `mode=system`; clicking writes the mode file (a policy write,
/// never hardware -- the same file `sv mode` writes).
fn check(label: impl Into<String>, checked: bool) -> MenuItem<Tray> {
    MenuItem::Checkmark(ksni::menu::CheckmarkItem {
        label: label.into(),
        checked,
        activate: Box::new(Tray::toggle_firmware),
        ..Default::default()
    })
}

fn submenu(label: impl Into<String>, submenu: Vec<MenuItem<Tray>>) -> MenuItem<Tray> {
    MenuItem::SubMenu(ksni::menu::SubMenu {
        label: label.into(),
        submenu,
        ..Default::default()
    })
}

/// The `详情` submenu: diagnostics only. Nothing here is actionable (r43 §2).
fn details(view: &View, t: &Text) -> Vec<MenuItem<Tray>> {
    if !view.reachable {
        return vec![info(format!("{}{}{}", t.hint, t.colon, view.error))];
    }
    // TASKS r43.2 T7: THREE rows, in user words. Power/state is in the header; memory/charger,
    // the executor, AC and PPD are in the tooltip / `sv status`; the rule lives here, the
    // next step in the tooltip (they must not repeat each other).
    let mut rows = vec![
        info(format!("{}{}{}", t.temp_label, t.colon, view.temps_line(t))),
        info(format!("{}{}{}", t.fan_label, t.colon, view.fan_summary(t))),
        info(format!("{}{}{}", t.auto_word, t.colon, view.auto_detail(t))),
    ];
    if let Some(row) = view.abnormal(t) {
        rows.push(info(row));
    }
    rows
}

impl ksni::Tray for Tray {
    // A left click opens the menu rather than doing something invisible: the tray's whole
    // job is to make the state and the actions reachable in one gesture.
    const MENU_ON_ACTIVATE: bool = true;

    /// Refresh right before the menu opens (2026-11-07 A1), with a deadline short enough that
    /// a wedged executor cannot delay the menu. On any timeout/incomplete answer the cached
    /// view stays, so the menu still opens in <= 300 ms.
    fn menu_about_to_show(&mut self) {
        if let Some(fresh) = read_view_fresh(&self.config, MENU_REFRESH_TIMEOUT) {
            // TASKS r43.4 T13: the menu path goes through the same carry merge as the 5 s
            // tick, so a just-restarted executor (no RAPL baseline yet) cannot drop the `W`.
            let fresh = self.absorb(fresh);
            if let Ok(mut view) = self.view.lock() {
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

    /// The five state icons (r43 §4). The names exist in breeze; a host with another theme
    /// falls back to its own generic icon by name, which is why the normal state is the last
    /// arm rather than a lookup that could fail.
    /// r43.1 (owner): the icon is FIXED. The state is text (header/tooltip), so the icon does
    /// not flicker between five glyphs as the machine moves between tiers.
    fn icon_name(&self) -> String {
        "temperature-normal".to_owned()
    }

    /// Three lines at most: the state line, the fan claim, the PL/PPD line (r43 §3). The claim
    /// is a CLAIM (0x79 is write-only) and the tooltip never presents it as a read-back.
    /// ONE line (r43.2, owner's final call): the current tier only (`自动 → 平衡`, `性能`,
    /// `省电（电池）`, `固件管理`, `手动 · 45 %`, `执行器不可达`, `自动 → 平衡（记录过期）`).
    /// Power/temperature/fan/PL/PPD/rules/next live in the header, the details or the CLI.
    fn tool_tip(&self) -> ksni::ToolTip {
        let view = self.snapshot();
        ksni::ToolTip {
            title: "SV Power Utility".to_owned(),
            description: view.status_head(&text()),
            ..Default::default()
        }
    }

    /// The r43 layout: one status line, ONE tier axis, the firmware toggle, the details
    /// submenu and quit. Diagnostics live in `详情`; the tiers are inert while the firmware
    /// owns the machine (the same rule as before, just one axis instead of two).
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let view = self.snapshot();
        let t = text();
        let smart = view.control.source == PolicySource::File && view.control.name() == Some("sv");
        let firmware =
            view.control.name() == Some("system") || view.control.source == PolicySource::Invalid;
        let selected = if view.tier.source == PolicySource::Invalid {
            NO_SELECTION
        } else {
            tier_index(view.tier.name().unwrap_or("balanced"))
        };
        vec![
            info(view.status_line(&t)),
            MenuItem::Separator,
            RadioGroup {
                selected,
                select: Box::new(|tray: &mut Tray, i: usize| {
                    if let Some(tier) = TIERS.get(i) {
                        tray.set_tier(tier);
                    }
                }),
                options: TIERS
                    .iter()
                    .zip(t.tier_labels.iter())
                    .enumerate()
                    .map(|(i, (_, label))| {
                        let text = if i == 0 {
                            format!("{label}({})", t.recommended)
                        } else {
                            (*label).to_owned()
                        };
                        radio(text, smart)
                    })
                    .collect(),
            }
            .into(),
            check(t.firmware_toggle, firmware),
            MenuItem::Separator,
            submenu(t.details, details(&view, &t)),
            item(t.quit, true, |tray| tray.signal(Signal::Quit)),
        ]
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
    stamps: Arc<Mutex<CarryStamps>>,
) -> Result<Handle<Tray>, String> {
    Tray {
        view,
        config,
        signals,
        stamps,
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
    // TASKS r43.4 T13: the carry stamps are SHARED with the menu-open/click callbacks, so all
    // three read paths agree on how old the displayed values are.
    let stamps = Arc::new(Mutex::new(CarryStamps::default()));
    {
        let mut stamps = stamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        note_fresh(&mut stamps, &initial, Instant::now());
    }
    let view = Arc::new(Mutex::new(initial));

    let handle = match spawn_tray(
        Arc::clone(&view),
        config.clone(),
        signals,
        Arc::clone(&stamps),
    ) {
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
                // One merge for every read path (T13): note what this read carried, then fill
                // a missing temperature/power from the cache within its bound. An unreachable
                // read clears the stamps, so an outage never shows old values.
                let stamps_now = {
                    let mut stamps = stamps
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    note_fresh(&mut stamps, &fresh, now);
                    *stamps
                };
                let cached = view.lock().ok().map(|cached| cached.clone());
                if let Some(cached) = &cached {
                    merge_carry(&mut fresh, cached, &stamps_now, now);
                }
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

    /// A listener that answers one `snapshot-lean`: a status with NO `power_watts` (the
    /// just-restarted-executor frame) plus one skin temperature.
    fn snapshot_without_power(tag: &str) -> (PathBuf, std::thread::JoinHandle<()>) {
        let path = std::env::temp_dir().join(format!(
            "sv-tray-nopower-{tag}-{}-{}",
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
                let status = r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,"ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,"power_mode":null,"power_watts":null,"effective_tier":null}"#;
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
    fn tray_with(view: View, socket: &Path) -> Tray {
        let (signals, _rx) = mpsc::channel();
        Tray {
            view: Arc::new(Mutex::new(view)),
            config: test_config(socket),
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
        }
    }

    /// Every visible TOP-LEVEL label, with the radio options flattened (r43: the menu is now a
    /// tree; the old helper only saw `Standard` rows and would miss the whole action block).
    fn top_labels(tray: &Tray) -> Vec<String> {
        let mut out = Vec::new();
        for item in tray.menu() {
            match item {
                MenuItem::Standard(item) => out.push(item.label),
                MenuItem::Checkmark(item) => out.push(item.label),
                MenuItem::SubMenu(item) => out.push(item.label),
                MenuItem::RadioGroup(group) => {
                    out.extend(group.options.into_iter().map(|option| option.label));
                }
                MenuItem::Separator => {}
            }
        }
        out
    }

    /// The labels of the `详情` submenu's read-only rows.
    fn details_labels(tray: &Tray) -> Vec<String> {
        let details = text().details;
        tray.menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::SubMenu(sub) if sub.label == details => Some(
                    sub.submenu
                        .into_iter()
                        .filter_map(|child| match child {
                            MenuItem::Standard(row) => Some(row.label),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .unwrap_or_default()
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
        let stamps = CarryStamps {
            temp: Some(last),
            power: None,
        };
        let mut within = fresh.clone();
        merge_carry(&mut within, &cached, &stamps, now);
        assert_eq!(
            within, cached,
            "inside the bound the carried view must equal the cache"
        );
        let mut store = cached.clone();
        assert!(
            !replace_if_changed(&mut store, within.clone()),
            "A1: an unchanged view must not trigger a handle update"
        );
        let labels = top_labels(&tray_with(within.clone(), &path));
        // r43.2 §13 rounds the status-line temperature (`41.5` -> `42 °C`); the exact value
        // lives in the tooltip/details.
        assert!(
            labels.first().is_some_and(|line| line.contains("42 °C")),
            "the carried temperature must show in the status line: {labels:?}"
        );

        // > 30 s: the cache expires; the menu shows `-` instead of an old number.
        let stale_at = last + TEMP_STALE_AFTER + Duration::from_secs(1);
        let mut stale = fresh.clone();
        merge_carry(&mut stale, &cached, &stamps, stale_at);
        assert_eq!(stale.t_max, None, "a stale value must be dropped");
        let labels = top_labels(&tray_with(stale.clone(), &path));
        assert!(
            labels.first().is_some_and(|line| !line.contains("°C")),
            "a stale temperature must not be shown as current: {labels:?}"
        );
        assert!(
            !labels.iter().any(|line| line.contains("41.5")),
            "{labels:?}"
        );

        // Recovery: a real reading wins immediately, no waiting for more ticks.
        let recovered_at = stale_at + Duration::from_secs(5);
        let mut recovered = stale;
        recovered.t_max = Some(32.0);
        merge_carry(&mut recovered, &cached, &stamps, recovered_at);
        assert_eq!(recovered.t_max, Some(32.0));
        let labels = top_labels(&tray_with(recovered, &path));
        assert!(
            labels.first().is_some_and(|line| line.contains("32 °C")),
            "a real reading wins immediately: {labels:?}"
        );

        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    fn view_at(reachable: bool) -> View {
        View {
            reachable,
            claim: "auto:quiet".to_owned(),
            effective_tier: "balanced".to_owned(),
            t_max: Some(27.0),
            power_w: Some(3.0),
            on_ac: Some(true),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Missing),
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            ..View::default()
        }
    }

    /// r43 T1: the top level is the header + FOUR tiers + the firmware toggle + details + quit.
    /// Diagnostics moved into the submenu, so the label count is bounded (design: 8).
    #[test]
    fn the_top_level_menu_has_one_axis_and_at_most_eight_labels() {
        let tray = tray_with(view_at(true), Path::new("/tmp/does-not-matter"));
        let labels = top_labels(&tray);
        assert_eq!(
            labels.len(),
            8,
            "1 status + 4 tiers + 1 firmware + 1 details + 1 quit: {labels:?}"
        );
        assert!(labels[0].starts_with(text().auto_word), "{labels:?}");
        assert!(
            labels[1].starts_with(text().tier_labels[0]),
            "the auto tier is the first choice: {labels:?}"
        );
        assert_eq!(&labels[2..5], &text().tier_labels[1..], "one tier axis");
        assert!(labels[1].contains(text().recommended), "{labels:?}");
        assert_eq!(labels[5], text().firmware_toggle);
        assert_eq!(labels[6], text().details);
        assert_eq!(labels[7], text().quit);
        // The menu ITEM count (separators included) also stays inside the design's bound.
        assert!(tray.menu().len() <= 8, "{} items", tray.menu().len());
    }

    /// r43.2 §13: six states, one integer-°C line each, `●` only for hot/unreachable, and
    /// `intent → effective` with an arrow (no two equal "tiers" side by side).
    #[test]
    fn the_status_line_covers_the_six_states() {
        let t = text();
        let line = |view: View| view.status_line(&t);

        let auto = line(view_at(true));
        assert_eq!(
            auto,
            format!("{} → {} · 3.0 W · 27 °C", t.auto_word, t.tier_labels[2])
        );
        assert!(!auto.contains('●'), "a normal state has no marker: {auto}");

        let fixed = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned())),
            effective_tier: "performance".to_owned(),
            ..view_at(true)
        };
        assert_eq!(
            line(fixed),
            format!("{} · 3.0 W · 27 °C", t.tier_labels[3]),
            "a fixed tier has no arrow"
        );

        let battery = View {
            on_ac: Some(false),
            ..view_at(true)
        };
        let battery_line = line(battery);
        assert!(
            battery_line.starts_with(&format!(
                "{}({}) · 3.0 W · 27 °C",
                t.tier_labels[1], t.battery
            )),
            "{battery_line}"
        );

        let firmware = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        assert_eq!(line(firmware), format!("{} · 27 °C", t.firmware));

        let manual = View {
            manual: true,
            claim: "override:45".to_owned(),
            ..view_at(true)
        };
        assert_eq!(line(manual), format!("{} · 45 %", t.manual));

        assert_eq!(
            line(View {
                reachable: false,
                ..view_at(true)
            }),
            format!("● {}", t.unreachable_prefix),
            "unreachable is the only other marker"
        );

        // A stale auto record is named in place, not shown as a current tier.
        let stale = View {
            auto_source: Some(PolicySource::Invalid),
            ..view_at(true)
        };
        let stale_line = line(stale);
        assert!(
            stale_line.starts_with(&format!(
                "{} → {}({})",
                t.auto_word, t.tier_labels[2], t.record_stale
            )),
            "{stale_line}"
        );

        // Hot: `● 热`, and never a second marker.
        let hot = View {
            t_max: Some(44.0),
            ..view_at(true)
        };
        let hot_line = line(hot);
        assert!(
            hot_line.starts_with(&format!("● {} · ", t.hot_word)),
            "{hot_line}"
        );

        // `●` is exclusive: an unreachable hot machine shows only the unreachable marker.
        let dead_hot = View {
            reachable: false,
            t_max: Some(44.0),
            ..view_at(true)
        };
        assert_eq!(line(dead_hot), format!("● {}", t.unreachable_prefix));

        // Invalid files keep their own words.
        assert!(line(View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("turbo".to_owned())),
            ..view_at(true)
        })
        .contains(t.tier_invalid));
        assert!(line(View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("s v".to_owned())),
            ..view_at(true)
        })
        .contains(t.mode_invalid));
    }

    /// r43.2 (owner's final call): the tooltip is ONE line -- the current tier only. Power,
    /// temperature, fan, PL, PPD, the rule/next step and `●` are elsewhere.
    #[test]
    fn the_tooltip_is_one_line_with_the_tier_only() {
        let t = text();
        let tip = tray_with(view_at(true), Path::new("/tmp/does-not-matter")).tool_tip();
        assert_eq!(
            tip.description,
            format!("{} → {}", t.auto_word, t.tier_labels[2])
        );
        assert!(
            !tip.description.contains('●')
                && !tip.description.contains(" W")
                && !tip.description.contains("°C")
                && !tip.description.contains('%'),
            "{}",
            tip.description
        );

        let variants = [
            (
                View {
                    reachable: false,
                    ..view_at(true)
                },
                t.unreachable_prefix.to_owned(),
            ),
            (
                View {
                    control: sv_core::classify_control(sv_core::PolicyRead::Value(
                        "system".to_owned(),
                    )),
                    ..view_at(true)
                },
                t.firmware.to_owned(),
            ),
            (
                View {
                    manual: true,
                    claim: "override:45".to_owned(),
                    ..view_at(true)
                },
                format!("{} · 45 %", t.manual),
            ),
            (
                View {
                    on_ac: Some(false),
                    ..view_at(true)
                },
                format!("{}({})", t.tier_labels[1], t.battery),
            ),
            (
                View {
                    tier: sv_core::classify_tier(sv_core::PolicyRead::Value(
                        "performance".to_owned(),
                    )),
                    effective_tier: "performance".to_owned(),
                    ..view_at(true)
                },
                t.tier_labels[3].to_owned(),
            ),
            (
                View {
                    auto_source: Some(PolicySource::Invalid),
                    ..view_at(true)
                },
                format!("{} → {}({})", t.auto_word, t.tier_labels[2], t.record_stale),
            ),
        ];
        for (view, want) in variants {
            assert_eq!(
                tray_with(view, Path::new("/tmp/x")).tool_tip().description,
                want
            );
        }
    }

    /// r43.1 (owner): the icon NEVER changes. Every state returns the same name -- the state
    /// is text in the header/tooltip, so the tray does not flicker as the tiers move.
    #[test]
    fn the_icon_is_stable() {
        let base = view_at(true);
        let states = [
            base.clone(),
            View {
                reachable: false,
                ..base.clone()
            },
            View {
                control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
                ..base.clone()
            },
            View {
                manual: true,
                ..base.clone()
            },
            View {
                effective_tier: "performance".to_owned(),
                ..base.clone()
            },
            View {
                on_ac: Some(false),
                ..base.clone()
            },
            View {
                t_max: Some(44.0),
                ..base.clone()
            },
            View {
                temps: [("vr".to_owned(), Some(53.0))].into_iter().collect(),
                ..base.clone()
            },
        ];
        for state in states {
            assert_eq!(
                tray_with(state, Path::new("/tmp/x")).icon_name(),
                "temperature-normal"
            );
        }
    }

    /// r43 §2: the tier radio writes the intent and is inert in firmware mode; the firmware
    /// toggle writes the mode. Both are the two policy files -- nothing else.
    #[test]
    fn the_tier_radio_and_the_firmware_toggle_write_the_policy_files() {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-r43-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: dir.join("control.sock"),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            ..GovernorConfig::default()
        };
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::new(Mutex::new(view_at(false))),
            config,
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
        };

        let groups: Vec<RadioGroup<Tray>> = tray
            .menu()
            .into_iter()
            .filter_map(|item| match item {
                MenuItem::RadioGroup(group) => Some(group),
                _ => None,
            })
            .collect();
        assert_eq!(groups.len(), 1, "ONE radio axis (the tiers)");
        assert_eq!(groups[0].selected, 0, "auto is selected");
        assert!(groups[0].options.iter().all(|option| option.enabled));
        (groups[0].select)(&mut tray, 3);
        assert_eq!(
            std::fs::read_to_string(dir.join("tier")).unwrap().trim(),
            "performance"
        );

        // The firmware toggle reflects `mode=system` and flips it.
        let firmware = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        let mut tray = Tray {
            view: Arc::new(Mutex::new(firmware)),
            config: tray.config.clone(),
            signals: tray.signals.clone(),
            stamps: Arc::clone(&tray.stamps),
        };
        let checked = |tray: &Tray| {
            tray.menu()
                .into_iter()
                .find_map(|item| match item {
                    MenuItem::Checkmark(item) => Some(item.checked),
                    _ => None,
                })
                .unwrap()
        };
        assert!(checked(&tray));
        let activate = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Checkmark(item) => Some(item.activate),
                _ => None,
            })
            .unwrap();
        (activate)(&mut tray);
        assert_eq!(
            std::fs::read_to_string(dir.join("mode")).unwrap().trim(),
            "sv",
            "unchecking the firmware toggle writes mode=sv"
        );

        // In firmware mode the tier radio is disabled (the closed loop is not running).
        let smart = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::RadioGroup(group) => Some(group.options),
                _ => None,
            })
            .unwrap();
        assert!(
            smart.iter().all(|option| !option.enabled),
            "firmware mode grays the tiers out"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// r43.2 §12: the details are THREE labelled rows in user words (温度/风扇/自动); power is
    /// in the header, the rule is here, the next step is in the tooltip. One abnormal row max.
    #[test]
    fn the_details_are_read_only_and_short() {
        let t = text();
        let tray = tray_with(
            View {
                temps: [
                    ("skin1".to_owned(), Some(33.0)),
                    ("skin2".to_owned(), Some(31.1)),
                    ("vr".to_owned(), Some(38.6)),
                ]
                .into_iter()
                .collect(),
                auto_load: Some(3.5),
                auto_reason: Some("idle".to_owned()),
                ..view_at(true)
            },
            Path::new("/tmp/does-not-matter"),
        );
        let rows = details_labels(&tray);
        assert_eq!(rows.len(), 3, "three rows in the normal state: {rows:?}");
        assert_eq!(
            rows[0],
            format!(
                "{}{}{} {}/{} · {} {} °C",
                t.temp_label, t.colon, t.skin, "33.0", "31.1", t.supply, "38.6"
            )
        );
        assert_eq!(
            rows[1],
            format!("{}{}{}", t.fan_label, t.colon, t.fan_ec).to_string()
                + &format!("({})", t.quiet),
            "the EC curve owns the released fan: {rows:?}"
        );
        assert!(
            rows[2].starts_with(&format!("{}{}", t.auto_word, t.colon)),
            "{rows:?}"
        );
        assert!(
            rows[2].contains('→'),
            "the rule is in the details: {rows:?}"
        );

        // No technical words or removed diagnostics leak into the three rows.
        let flat = rows.join("\n");
        for gone in [
            "VR",
            "PL",
            "PPD",
            "override:",
            "内存",
            "充电",
            "执行器",
            "AC",
            "规则",
            "驻留",
            "实际",
            "记录",
            "自动调度",
        ] {
            assert!(
                !flat.contains(gone),
                "{gone} must not be in the details: {flat}"
            );
        }

        // Every child is an informative, non-clickable Standard row.
        let sub = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::SubMenu(sub) => Some(sub),
                _ => None,
            })
            .expect("a details submenu");
        assert!(
            sub.submenu.iter().all(|child| match child {
                MenuItem::Separator => true,
                MenuItem::Standard(row) =>
                    !row.enabled && row.disposition == ksni::menu::Disposition::Informative,
                _ => false,
            }),
            "details are read-only (a separator is the only non-row child allowed)"
        );

        // An abnormal policy file adds exactly ONE row (the fourth), in words.
        let invalid = tray_with(
            View {
                tier: sv_core::classify_tier(sv_core::PolicyRead::Value("turbo".to_owned())),
                ..view_at(true)
            },
            Path::new("/tmp/x"),
        );
        let rows = details_labels(&invalid);
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(
            rows[3].starts_with(&format!("{}{}", t.hint, t.colon)),
            "the abnormal row is a hint: {rows:?}"
        );
        assert!(rows[3].contains(t.tier_invalid), "{rows:?}");
    }

    /// r43.2: the details' auto row is `平衡 → 13 W/5 s 后 性能`; entry/exit pending become
    /// `2 s 后 …` / `15 s 后 …`; an old record says `--`; paused states say why. The tooltip
    /// is the tier only, so the next step cannot leak into it.
    #[test]
    fn the_auto_row_counts_the_dwell_and_the_next_step() {
        let t = text();
        let rows = |view: View| details_labels(&tray_with(view, Path::new("/tmp/x"))).join("\n");

        let entry = View {
            auto_load: Some(13.2),
            auto_reason: Some("load (entry pending)".to_owned()),
            auto_entry_elapsed: Some(3),
            ..view_at(true)
        };
        assert!(
            rows(entry.clone()).contains(&format!("→ 2 s 后 {}", t.tier_labels[3])),
            "{}",
            rows(entry.clone())
        );
        assert_eq!(
            tray_with(entry, Path::new("/tmp/x")).tool_tip().description,
            format!("{} → {}", t.auto_word, t.tier_labels[2]),
            "the tooltip is the tier only, even while a dwell is pending"
        );

        let exit = View {
            auto_load: Some(6.5),
            auto_reason: Some("idle (exit pending)".to_owned()),
            effective_tier: "performance".to_owned(),
            auto_exit_elapsed: Some(45),
            ..view_at(true)
        };
        assert!(
            rows(exit.clone()).contains(&format!("→ 15 s 后 {}", t.tier_labels[2])),
            "{}",
            rows(exit.clone())
        );

        // An old auto-tier file: valid record, unknown clocks -> `--`.
        let old = View {
            auto_load: Some(13.2),
            auto_reason: Some("load (entry pending)".to_owned()),
            auto_source: Some(PolicySource::File),
            ..view_at(true)
        };
        let old_rows = rows(old);
        assert!(old_rows.contains("→ --"), "{old_rows}");

        // Paused states name the reason instead of a countdown.
        for (view, needle) in [
            (
                View {
                    auto_reason: Some("battery".to_owned()),
                    on_ac: Some(false),
                    ..view_at(true)
                },
                t.battery.to_owned(),
            ),
            (
                View {
                    auto_reason: Some("hold (mode=system)".to_owned()),
                    ..view_at(true)
                },
                "mode=system".to_owned(),
            ),
            (
                View {
                    tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
                    ..view_at(true)
                },
                t.manual_first.to_owned(),
            ),
        ] {
            let flat = rows(view.clone());
            assert!(flat.contains(&needle), "{needle} missing: {flat}");
            assert!(flat.contains(t.hold), "{flat}");
        }
    }

    /// TASKS r43 §8.3: a stale/invalid auto record is named in the header and warns with the
    /// icon; it is not shown as a current tier.
    #[test]
    fn a_stale_auto_record_is_named_not_shown_as_current() {
        let t = text();
        let stale = View {
            auto_source: Some(PolicySource::Invalid),
            auto_error: Some("auto-tier file invalid: stale (90s old)".to_owned()),
            ..view_at(true)
        };
        assert!(
            stale.status_line(&t).contains(t.record_stale),
            "{}",
            stale.status_line(&t)
        );
        let tray = tray_with(stale, Path::new("/tmp/x"));
        assert_eq!(
            tray.icon_name(),
            "temperature-normal",
            "the icon never warns"
        );
        let flat = details_labels(&tray).join("\n");
        assert!(
            flat.contains(&format!("{}{}{}", t.hint, t.colon, t.record_stale)),
            "the abnormal row is a localized hint: {flat}"
        );
        assert!(
            !flat.contains("stale (90s old)"),
            "the raw error belongs in `sv policy`: {flat}"
        );

        // A missing record is not an error: the header stays clean and the details stay at
        // three rows (no abnormal row is added).
        let missing = tray_with(
            View {
                auto_source: Some(PolicySource::Missing),
                ..view_at(true)
            },
            Path::new("/tmp/x"),
        );
        assert!(!missing.snapshot().status_line(&t).contains(t.record_stale));
        assert_eq!(details_labels(&missing).len(), 3);
    }

    /// TASKS r43.4 T13: the menu-open path must go through the same carry as the 5 s tick. A
    /// fresh executor (no RAPL baseline yet) answers without `power_watts`; the cached watts
    /// must survive, and an expired stamp or an outage must not resurrect them.
    #[test]
    fn the_menu_hook_carries_the_power_across_a_fresh_read() {
        let (path, server) = snapshot_without_power("menu-power");
        let cached = View {
            claim: "auto:quiet".to_owned(),
            reachable: true,
            t_max: Some(30.0),
            power_w: Some(3.8),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached.clone()));
        let (signals, _rx) = mpsc::channel();
        let now = Instant::now();
        let stamps = Arc::new(Mutex::new(CarryStamps {
            temp: Some(now),
            power: Some(now),
        }));
        let mut tray = Tray {
            view: Arc::clone(&view),
            config: test_config(&path),
            signals,
            stamps,
        };
        tray.menu_about_to_show();
        {
            let refreshed = view.lock().unwrap();
            assert!(refreshed.reachable);
            assert_eq!(refreshed.t_max, Some(41.5), "the fresh temperature wins");
            assert_eq!(
                refreshed.power_w,
                Some(3.8),
                "a fresh read without RAPL power must keep the cached watts"
            );
        }
        server.join().unwrap();

        // The same helper with an EXPIRED power stamp does not carry.
        let (path, server) = snapshot_without_power("menu-power-old");
        let mut tray = Tray {
            view: Arc::new(Mutex::new(cached.clone())),
            config: test_config(&path),
            signals: mpsc::channel().0,
            stamps: Arc::new(Mutex::new(CarryStamps {
                temp: Some(Instant::now()),
                power: Some(Instant::now() - POWER_STALE_AFTER - Duration::from_secs(1)),
            })),
        };
        let stale_view = Arc::clone(&tray.view);
        tray.menu_about_to_show();
        assert_eq!(
            stale_view.lock().unwrap().power_w,
            None,
            "an expired power stamp must not carry"
        );
        server.join().unwrap();
    }

    /// TASKS r43.4 T13: the click path has the same merge as the menu hook.
    #[test]
    fn a_click_carries_the_power_across_a_fresh_read() {
        let (path, server) = snapshot_without_power("click-power");
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-click-power-{}-{}",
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
            t_max: Some(30.0),
            power_w: Some(3.8),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached));
        let (signals, _rx) = mpsc::channel();
        let now = Instant::now();
        let mut tray = Tray {
            view: Arc::clone(&view),
            config,
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps {
                temp: Some(now),
                power: Some(now),
            })),
        };
        tray.set_tier("performance");
        assert_eq!(
            view.lock().unwrap().power_w,
            Some(3.8),
            "a click must not drop the watts either"
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r43.4 T14: a missing/stale/invalid fan-source record is `未知`, never "the EC
    /// curve" by default. A valid record keeps the three user words.
    #[test]
    fn an_unknown_fan_source_is_not_called_the_ec_curve() {
        let t = text();
        let rows = |view: View| details_labels(&tray_with(view, Path::new("/tmp/x"))).join("\n");

        for source in [
            None,
            Some(PolicySource::Missing),
            Some(PolicySource::Invalid),
        ] {
            let view = View {
                claim: "override:45".to_owned(),
                fan_source: None,
                fan_source_source: source,
                ..view_at(true)
            };
            let flat = rows(view);
            assert!(
                flat.contains(&format!("45 %({})", t.unknown)),
                "unknown must be named: {flat}"
            );
            assert!(!flat.contains(t.fan_ec), "{flat}");
        }
        for (source, word) in [
            (sv_core::FanSource::Continuous, t.fan_sv),
            (sv_core::FanSource::Manual, t.manual),
            (sv_core::FanSource::Released, t.fan_released),
            (sv_core::FanSource::Ec, t.fan_ec),
        ] {
            let view = View {
                claim: "override:45".to_owned(),
                fan_source: Some(source),
                fan_source_source: Some(PolicySource::File),
                ..view_at(true)
            };
            let flat = rows(view);
            assert!(flat.contains(&format!("45 %({word})")), "{flat}");
        }
    }

    /// TASKS r43.4 T12: the tray's visible text is half-width punctuation only. `·`, `→` and
    /// `●` stay (they are the layout, not punctuation); Chinese words are unchanged.
    #[test]
    fn the_tray_text_uses_half_width_punctuation() {
        const BANNED: [char; 5] = ['（', '）', '：', '，', '；'];
        let check = |text: &str| {
            assert!(
                !text.chars().any(|c| BANNED.contains(&c)),
                "full-width punctuation in {text:?}"
            );
        };
        let t = ZH;
        for field in [
            t.unreachable_prefix,
            t.manual,
            t.firmware,
            t.mode_invalid,
            t.tier_invalid,
            t.invalid,
            t.battery,
            t.quit,
            t.details,
            t.firmware_toggle,
            t.recommended,
            t.auto_word,
            t.hot_word,
            t.hold,
            t.manual_first,
            t.no_power,
            t.sensor_lost,
            t.record_stale,
            t.temp_label,
            t.fan_label,
            t.hint,
            t.colon,
            t.skin,
            t.supply,
            t.fan_sv,
            t.fan_ec,
            t.fan_released,
            t.unknown,
            t.quiet,
            t.cool,
        ] {
            check(field);
        }
        for label in t.tier_labels {
            check(label);
        }
        // And every GENERATED string: header, tooltip, details, menu labels, in all states.
        let states = [
            view_at(true),
            View {
                tier: sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned())),
                effective_tier: "performance".to_owned(),
                ..view_at(true)
            },
            View {
                on_ac: Some(false),
                ..view_at(true)
            },
            View {
                control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
                ..view_at(true)
            },
            View {
                manual: true,
                claim: "override:45".to_owned(),
                ..view_at(true)
            },
            View {
                reachable: false,
                ..view_at(true)
            },
            View {
                auto_source: Some(PolicySource::Invalid),
                auto_reason: Some("load (entry pending)".to_owned()),
                auto_entry_elapsed: Some(3),
                ..view_at(true)
            },
            View {
                tier: sv_core::classify_tier(sv_core::PolicyRead::Value("turbo".to_owned())),
                ..view_at(true)
            },
        ];
        for state in states {
            check(&state.status_line(&t));
            let tray = tray_with(state, Path::new("/tmp/x"));
            check(&tray.tool_tip().description);
            for label in top_labels(&tray) {
                check(&label);
            }
            for row in details_labels(&tray) {
                check(&row);
            }
        }
    }

    /// TASKS S16: a poisoned view lock must keep the last values and say so, not render a
    /// default panel that looks like a dead executor.
    /// TASKS r43.3 T10: one `null` power frame (two display reads inside the executor's 0.5 s
    /// RAPL window) reuses the last measured watts for 15 s; an outage clears it. The header
    /// keeps its `W` for that bounded time and drops it afterwards, and the carried value is
    /// identical to the cache, so the A1 "no change, no update" rule still holds.
    #[test]
    fn a_missing_power_read_carries_the_last_watts_for_a_bounded_time() {
        let t = text();
        let no_power = View {
            power_w: None,
            ..view_at(true)
        };
        let cached = 3.8;
        let now = Instant::now();
        let last = now - Duration::from_secs(14);

        let cached_view = View {
            power_w: Some(cached),
            ..no_power.clone()
        };
        let stamps = CarryStamps {
            temp: None,
            power: Some(last),
        };
        let mut within = no_power.clone();
        merge_carry(&mut within, &cached_view, &stamps, now);
        assert_eq!(within.power_w, Some(cached));
        assert!(
            within.status_line(&t).contains("3.8 W"),
            "the header keeps the watts: {}",
            within.status_line(&t)
        );
        let mut store = within.clone();
        assert!(
            !replace_if_changed(&mut store, within.clone()),
            "a carried value must not trigger an SNI update"
        );

        let mut stale = no_power.clone();
        let at = last + POWER_STALE_AFTER + Duration::from_secs(1);
        merge_carry(&mut stale, &cached_view, &stamps, at);
        assert_eq!(stale.power_w, None, "an old value must not be repeated");
        assert!(
            !stale.status_line(&t).contains(" W"),
            "no stale watts: {}",
            stale.status_line(&t)
        );

        let mut down = View {
            reachable: false,
            ..no_power
        };
        merge_carry(&mut down, &cached_view, &stamps, now);
        assert_eq!(down.power_w, None, "an outage never shows old watts");
        assert!(
            !down.status_line(&t).contains(" W"),
            "{}",
            down.status_line(&t)
        );
    }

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
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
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
    fn the_detail_rows_say_what_they_are() {
        assert_eq!(EN.details, "Details");
        assert_eq!(ZH.details, "详情");
        assert_eq!(EN.skin, "skin");
        assert_eq!(ZH.skin, "皮肤");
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
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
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
