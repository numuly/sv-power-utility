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
/// The deployed path. Hard-coded on purpose: `current_exe()` would bake in
/// `target/release/...` when `autostart on` is run from a development build.
const DEPLOYED_BIN: &str = "/usr/local/bin/sv-tray";

/// UI strings, chosen from the environment so the tray follows the system language (the
/// retired panel did the same; HISTORY gui commits). English is the fallback.
#[derive(Clone, Copy)]
struct Text {
    unreachable_prefix: &'static str,
    manual: &'static str,
    mode: &'static str,
    mode_invalid: &'static str,
    tier_invalid: &'static str,
    power: &'static str,
    tier: &'static str,
    firmware_default: &'static str,
    tier_labels: [&'static str; 4],
    quit: &'static str,
    // ---- r43: one status line, one tier axis, a firmware toggle and a details submenu ----
    smart: &'static str,
    firmware: &'static str,
    invalid: &'static str,
    battery: &'static str,
    details: &'static str,
    firmware_toggle: &'static str,
    recommended: &'static str,
    ppd: &'static str,
    ac: &'static str,
    temp: &'static str,
    fan: &'static str,
    executor: &'static str,
    pl: &'static str,
    source: &'static str,
    skin: &'static str,
    memory: &'static str,
    charger: &'static str,
    load_word: &'static str,
    fan_target: &'static str,
    claim_note: &'static str,
    auto_schedule: &'static str,
    auto_now: &'static str,
    auto_rule: &'static str,
    auto_dwell: &'static str,
    auto_next: &'static str,
    auto_actual: &'static str,
    auto_record: &'static str,
    hold: &'static str,
    manual_first: &'static str,
    no_power: &'static str,
    sensor_lost: &'static str,
    next_manual: &'static str,
    next_battery: &'static str,
    next_hold: &'static str,
    record_stale: &'static str,
}

const EN: Text = Text {
    unreachable_prefix: "executor unreachable",
    manual: "Manual",
    mode: "mode",
    mode_invalid: "mode file invalid",
    tier_invalid: "intent file invalid",
    power: "Power",
    tier: "Tier",
    firmware_default: "firmware default",
    tier_labels: ["Auto", "Power saver", "Balanced", "Performance"],
    quit: "Quit tray",
    smart: "Smart",
    firmware: "Firmware",
    invalid: "invalid",
    battery: "battery",
    details: "Details",
    firmware_toggle: "Firmware control (sv dormant)",
    recommended: "recommended",
    ppd: "PPD",
    ac: "AC",
    temp: "Temperature",
    fan: "Fan",
    executor: "Executor",
    pl: "PL",
    source: "source",
    skin: "skin",
    memory: "memory",
    charger: "charger",
    load_word: "load",
    fan_target: "fan target",
    claim_note: "executor claim",
    auto_schedule: "Auto schedule",
    auto_now: "Now",
    auto_rule: "Rule",
    auto_dwell: "Dwell",
    auto_next: "Next",
    auto_actual: "Effective",
    auto_record: "Record",
    hold: "Hold",
    manual_first: "manual tier wins",
    no_power: "no power reading",
    sensor_lost: "sensor lost",
    next_manual: "switch back to Auto to resume scheduling",
    next_battery: "plug in to return to auto -> balanced",
    next_hold: "resume once the evidence is back (never upgrades)",
    record_stale: "record stale",
};

const ZH: Text = Text {
    unreachable_prefix: "执行器不可达",
    manual: "手动",
    mode: "模式",
    mode_invalid: "mode 文件无效",
    tier_invalid: "档位文件无效",
    power: "电源",
    tier: "档位",
    firmware_default: "固件默认",
    tier_labels: ["自动", "省电", "平衡", "性能"],
    quit: "退出托盘",
    smart: "智能",
    firmware: "固件管理",
    invalid: "无效",
    battery: "电池",
    details: "详情",
    firmware_toggle: "由固件管理（sv 休眠）",
    recommended: "推荐",
    ppd: "PPD",
    ac: "AC",
    temp: "温度",
    fan: "风扇",
    executor: "执行器",
    pl: "功耗上限",
    source: "来源",
    skin: "皮肤",
    memory: "内存",
    charger: "充电",
    load_word: "负载",
    fan_target: "风扇目标",
    claim_note: "执行器声明",
    auto_schedule: "自动调度",
    auto_now: "现在",
    auto_rule: "规则",
    auto_dwell: "驻留",
    auto_next: "下一步",
    auto_actual: "实际",
    auto_record: "记录",
    hold: "保持",
    manual_first: "手动档优先",
    no_power: "无功率读数",
    sensor_lost: "传感器失联",
    next_manual: "切回“自动”后恢复调度",
    next_battery: "插电后回 auto → balanced",
    next_hold: "恢复证据后继续（不升档）",
    record_stale: "记录过期",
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
    /// The auto controller's last measured load and reason (policy snapshot).
    auto_load: Option<f64>,
    auto_reason: Option<String>,
    /// What `sv-epp` last READ back (the OS lever actually in force).
    epp: Option<String>,
    /// The configured fan target for the effective tier (`/etc/sv.conf`).
    fan_target_c: Option<i32>,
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

    /// The effective tier (what the OS lever/PL actually follow), localized; falls back to the
    /// chosen tier when the executor did not report one.
    fn effective_label(&self, t: &Text) -> String {
        let name = if self.effective_tier.is_empty() {
            "balanced"
        } else {
            self.effective_tier.as_str()
        };
        self.tier_label(name, t)
    }

    /// One line that answers "who is controlling the machine, at what tier, how much power".
    ///
    /// The state order is the design's (r43 §5): unreachable > firmware > manual > smart/fixed;
    /// an invalid policy file is named where it changes the answer, never silently defaulted.
    fn status_line(&self, t: &Text) -> String {
        if !self.reachable {
            return t.unreachable_prefix.to_owned();
        }
        if self.control.source == PolicySource::Invalid {
            return format!("{}（{}）", t.firmware, t.mode_invalid);
        }
        let head = if self.control.name() == Some("system") {
            t.firmware.to_owned()
        } else if self.manual {
            let duty = self
                .claim
                .strip_prefix("override:")
                .and_then(|d| d.parse::<u8>().ok())
                .unwrap_or(0);
            return format!("{} · {duty} %", t.manual);
        } else if self.tier.source == PolicySource::Invalid {
            let chosen = self
                .tier
                .name()
                .map_or_else(|| t.invalid.to_owned(), |n| self.tier_label(n, t));
            return format!("{chosen}（{}）", t.tier_invalid);
        } else if self.on_ac == Some(false) {
            format!("{}（{}）", t.tier_labels[1], t.battery)
        } else if self.tier.name() == Some("auto") {
            let effective = self.effective_label(t);
            let effective = if self.auto_source == Some(PolicySource::Invalid) {
                format!("{effective}（{}）", t.record_stale)
            } else {
                effective
            };
            format!("{} · {effective}", t.smart)
        } else {
            self.tier
                .name()
                .map_or_else(|| t.invalid.to_owned(), |n| self.tier_label(n, t))
        };
        let mut parts = vec![head];
        if let Some(watts) = self.power_w {
            parts.push(format!("{watts:.1} W"));
        }
        if let Some(temp) = self.t_max {
            parts.push(format!("{temp:.1} °C"));
        }
        parts.join(" · ")
    }

    /// Whether the machine is at a temperature the user should see a warning icon for
    /// (r43 §4: skin >= 43 C or VR >= 52 C; both are the governor's own lines, not new ones).
    fn hot(&self) -> bool {
        self.t_max.is_some_and(|temp| temp >= 43.0)
            || self
                .temps
                .get("vr")
                .copied()
                .flatten()
                .is_some_and(|vr| vr >= 52.0)
    }

    /// The power-limit line (shared by the tooltip and the details).
    fn pl_line(&self, t: &Text) -> String {
        match (self.limits, self.pl_mode.as_deref()) {
            (Some((a, b)), mode) => {
                format!("{a}/{b} W（{}）", mode.unwrap_or("envelope"))
            }
            (None, Some("vendor")) => "vendor (0xFF)".to_owned(),
            _ => t.firmware_default.to_owned(),
        }
    }

    /// The fan line: the executor's CLAIM (0x79 is write-only, so this is not a read-back).
    fn fan_line(&self, t: &Text) -> String {
        format!(
            "{}（{}；{} {}）",
            self.claim,
            t.claim_note,
            t.source,
            self.fan_source.map_or("-", sv_core::FanSource::as_str)
        )
    }

    /// `皮肤 27.2/25.8 · VR 32.5 · 内存 28.6 · 充电 27.8` (missing registers are `-`).
    fn temps_line(&self, t: &Text) -> String {
        let temp = |key: &str| {
            self.temps
                .get(key)
                .copied()
                .flatten()
                .map_or_else(|| "-".to_owned(), |value| format!("{value:.1}"))
        };
        format!(
            "{} {}/{} · VR {} · {} {} · {} {}",
            t.skin,
            temp("skin1"),
            temp("skin2"),
            temp("vr"),
            t.memory,
            temp("memory"),
            t.charger,
            temp("charger1")
        )
    }

    /// The tier line of the details (`自动 → 平衡（负载 3.8 W） · 来源 file`).
    fn tier_detail(&self, t: &Text) -> String {
        let chosen = self
            .tier
            .name()
            .map_or_else(|| t.invalid.to_owned(), |n| self.tier_label(n, t));
        let mut out = chosen;
        if self.tier.name() == Some("auto") && self.tier.source != PolicySource::Invalid {
            out.push_str(" → ");
            out.push_str(&self.effective_label(t));
            if let Some(load) = self.auto_load {
                out.push_str(&format!("（{} {load:.1} W）", t.load_word));
            }
        }
        out.push_str(&format!(" · {} {}", t.source, self.tier.source.as_str()));
        out
    }

    /// A short hint for the current load against the schedule's thresholds (r43 §8.2).
    fn load_hint(&self) -> String {
        match self.auto_load.or(self.power_w) {
            Some(watts) if watts >= sv_core::policy_state::AUTO_ENTRY_W => {
                format!("≥ entry {}", sv_core::policy_state::AUTO_ENTRY_W)
            }
            Some(watts) if watts < sv_core::policy_state::AUTO_EXIT_W => {
                format!("< exit {}", sv_core::policy_state::AUTO_EXIT_W)
            }
            Some(_) => format!(
                "{}–{} W",
                sv_core::policy_state::AUTO_EXIT_W,
                sv_core::policy_state::AUTO_ENTRY_W
            ),
            None => "--".to_owned(),
        }
    }

    /// The auto-schedule block of the details (r43 §8.2, T1 static form: no elapsed times yet).
    ///
    /// It is ALWAYS present -- when the controller is paused (`system`/manual/battery/no power)
    /// the block says why and what brings it back, instead of disappearing.
    fn auto_lines(&self, t: &Text) -> Vec<String> {
        let exit_w = sv_core::policy_state::AUTO_EXIT_W;
        let entry_w = sv_core::policy_state::AUTO_ENTRY_W;
        let entry_s = sv_core::policy_state::AUTO_ENTRY_S;
        let exit_s = sv_core::policy_state::AUTO_EXIT_S;
        let reason = self.auto_reason.as_deref().unwrap_or("");
        let load = self.auto_load.or(self.power_w);
        let tier = self.effective_label(t);
        // TASKS r43 T3: the dwell progress uses the published clock; an old record has no
        // clock, so it says `--` instead of inventing 0 s.
        let progress = |elapsed: Option<u64>, label: &str, limit: u64| match elapsed {
            Some(seconds) => format!("{label} {}/{} s", seconds.min(limit), limit),
            None => format!("{label} --/{} s", limit),
        };
        let remaining = |elapsed: Option<u64>, limit: u64| match elapsed {
            Some(seconds) => format!("{} s 后", limit.saturating_sub(seconds)),
            None => "--".to_owned(),
        };

        // "Now": the controller's own reason decides the wording (never a guess).
        let now = if self.tier.name() != Some("auto") {
            format!("{} · {}", t.hold, t.manual_first)
        } else if reason == "battery" {
            format!(
                "{}（{}） · auto 的 AC 档保留 balanced",
                t.tier_labels[1], t.battery
            )
        } else if reason.starts_with("hold (mode=system)") {
            format!("{} · mode=system", t.hold)
        } else if reason.starts_with("hold (sensor") {
            format!("{} · {}", t.hold, t.sensor_lost)
        } else if reason.starts_with("hold (no power)") {
            format!("{} · {}", t.hold, t.no_power)
        } else if reason.starts_with("load (entry") {
            format!(
                "{tier} · {} W（{}）",
                load.map_or_else(|| "--".to_owned(), |w| format!("{w:.1}")),
                progress(self.auto_entry_elapsed, "entry", entry_s)
            )
        } else if reason.starts_with("idle (exit") {
            format!(
                "{tier} · {} W（{}）",
                load.map_or_else(|| "--".to_owned(), |w| format!("{w:.1}")),
                progress(self.auto_exit_elapsed, "exit", exit_s)
            )
        } else {
            format!(
                "{tier} · {} W（{}）",
                load.map_or_else(|| "--".to_owned(), |w| format!("{w:.1}")),
                self.load_hint()
            )
        };

        // "Next": a countdown when the dwell is pending, a direction otherwise.
        let next = if self.tier.name() != Some("auto") {
            t.next_manual.to_owned()
        } else if reason == "battery" {
            t.next_battery.to_owned()
        } else if reason.starts_with("hold") {
            t.next_hold.to_owned()
        } else if self.effective_tier == "performance" {
            if reason.starts_with("idle (exit") {
                format!("{} → balanced", remaining(self.auto_exit_elapsed, exit_s))
            } else {
                format!("<{exit_w} W 并保持 {exit_s} s → balanced")
            }
        } else if reason.starts_with("load (entry") {
            format!(
                "{} → performance",
                remaining(self.auto_entry_elapsed, entry_s)
            )
        } else {
            format!("{entry_w} W 并保持 {entry_s} s → performance")
        };

        let actual = format!(
            "{} · EPP {} · PL {} · {} {} °C",
            self.effective_label(t),
            self.epp.as_deref().unwrap_or("--"),
            self.pl_line(t),
            t.fan_target,
            self.fan_target_c
                .map_or_else(|| "--".to_owned(), |c| c.to_string())
        );

        // "Record": where the auto tier came from, and how old the clock is. A stale/invalid
        // record is named -- showing its tier as current would be the "declaration = truth"
        // lie this project keeps closing.
        let source = self.auto_source.map_or("missing", PolicySource::as_str);
        let record = match self.auto_source {
            Some(PolicySource::File) => match self.auto_age {
                Some(seconds) => format!("{}: {source}（{seconds} s 前）", t.auto_record),
                None => format!("{}: {source}", t.auto_record),
            },
            Some(PolicySource::Invalid) => format!(
                "{}: {source}（{}）",
                t.auto_record,
                self.auto_error
                    .clone()
                    .unwrap_or_else(|| t.invalid.to_owned())
            ),
            _ => format!("{}: --", t.auto_record),
        };

        vec![
            t.auto_schedule.to_owned(),
            format!("{}: {now}", t.auto_now),
            format!(
                "{}: ≥{entry_w} W 持续 {entry_s} s → performance；<{exit_w} W 持续 {exit_s} s → balanced",
                t.auto_rule
            ),
            format!(
                "{}: 升 ≥{} s / 降 ≥{} s",
                t.auto_dwell,
                sv_core::policy_state::AUTO_MIN_UP_S,
                sv_core::policy_state::AUTO_MIN_DOWN_S
            ),
            format!("{}: {next}", t.auto_next),
            format!("{}: {actual}", t.auto_actual),
            record,
        ]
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
    view.auto_load = policy.auto_load;
    view.auto_reason = policy.auto_reason.clone();
    view.epp = policy.epp_actual_epp;
    view.fan_target_c = sv_core::Spp::parse(&view.effective_tier)
        .ok()
        .map(|tier| config.fan_target_for(tier));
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
    let watts = view
        .power_w
        .map_or_else(|| "--".to_owned(), |w| format!("{w:.1} W"));
    let supply = if view.on_ac == Some(false) {
        t.battery
    } else {
        t.ac
    };
    let mut items = vec![
        info(format!("{}: {watts}", t.power)),
        info(format!("{}: {}", t.temp, view.temps_line(t))),
        info(format!("{}: {}", t.fan, view.fan_line(t))),
        info(format!("{}: {}", t.pl, view.pl_line(t))),
        info(format!(
            "{}: {} · {} {} · {} {}",
            t.executor, view.mode, t.ppd, view.spp, t.power, supply
        )),
        info(format!("{}: {}", t.tier, view.tier_detail(t))),
    ];
    // An invalid policy file is named with its own reason, never silently replaced.
    if view.control.source == PolicySource::Invalid {
        if let Some(err) = &view.control.error {
            items.push(info(format!("{}: {err}", t.mode)));
        }
    }
    if view.tier.source == PolicySource::Invalid {
        if let Some(err) = &view.tier.error {
            items.push(info(format!("{}: {err}", t.tier)));
        }
    }
    items.push(MenuItem::Separator);
    items.extend(view.auto_lines(t).into_iter().map(info));
    items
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

    /// The five state icons (r43 §4). The names exist in breeze; a host with another theme
    /// falls back to its own generic icon by name, which is why the normal state is the last
    /// arm rather than a lookup that could fail.
    fn icon_name(&self) -> String {
        let view = self.snapshot();
        if !view.reachable || view.hot() {
            return "dialog-warning".to_owned();
        }
        if view.control.source == PolicySource::Invalid || view.control.name() != Some("sv") {
            return "preferences-system".to_owned();
        }
        if view.tier.name() == Some("auto") && view.auto_source == Some(PolicySource::Invalid) {
            return "dialog-warning".to_owned();
        }
        if view.effective_tier == "performance" {
            return "speedometer".to_owned();
        }
        if view.on_ac == Some(false) || view.effective_tier == "power-saver" {
            return "battery-good".to_owned();
        }
        "temperature-normal".to_owned()
    }

    /// Three lines at most: the state line, the fan claim, the PL/PPD line (r43 §3). The claim
    /// is a CLAIM (0x79 is write-only) and the tooltip never presents it as a read-back.
    fn tool_tip(&self) -> ksni::ToolTip {
        let view = self.snapshot();
        let t = text();
        let description = if !view.reachable {
            format!("{}\n{}", t.unreachable_prefix, view.error)
        } else {
            format!(
                "{}\n{}: {}\n{} {} · {} {}",
                view.status_line(&t),
                t.fan,
                view.fan_line(&t),
                t.pl,
                view.pl_line(&t),
                t.ppd,
                view.spp
            )
        };
        ksni::ToolTip {
            title: "SV Power Utility".to_owned(),
            description,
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
                            format!("{label}（{}）", t.recommended)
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
    fn tray_with(view: View, socket: &Path) -> Tray {
        let (signals, _rx) = mpsc::channel();
        Tray {
            view: Arc::new(Mutex::new(view)),
            config: test_config(socket),
            signals,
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
        let labels = top_labels(&tray_with(within.clone(), &path));
        assert!(
            labels.first().is_some_and(|line| line.contains("41.5 °C")),
            "the carried temperature must show in the status line: {labels:?}"
        );
        assert!(
            !details_labels(&tray_with(within, &path))
                .iter()
                .any(|line| line.ends_with(": - - · VR - · 内存 - · 充电 -")),
            "a single failed read must not blank the detail row"
        );

        // > 30 s: the cache expires; the menu shows `-` instead of an old number.
        let stale_at = last + TEMP_STALE_AFTER + Duration::from_secs(1);
        let mut stale = fresh.clone();
        carry_last_temp(&mut stale, cached.t_max, Some(last), stale_at);
        assert_eq!(stale.t_max, None, "a stale value must be dropped");
        let labels = top_labels(&tray_with(stale.clone(), &path));
        assert!(
            labels.first().is_some_and(|line| !line.contains("°C")),
            "a stale temperature must not be shown as current: {labels:?}"
        );
        let rows = details_labels(&tray_with(stale.clone(), &path));
        assert!(
            rows.iter()
                .any(|row| row.starts_with(&format!("{}:", text().temp))),
            "the detail row still names the temperature: {rows:?}"
        );
        assert!(
            !labels.iter().any(|line| line.contains("41.5")),
            "{labels:?}"
        );

        // Recovery: a real reading wins immediately, no waiting for more ticks.
        let recovered_at = stale_at + Duration::from_secs(5);
        let mut recovered = stale;
        recovered.t_max = Some(32.0);
        carry_last_temp(&mut recovered, Some(41.5), Some(recovered_at), recovered_at);
        assert_eq!(recovered.t_max, Some(32.0));
        let labels = top_labels(&tray_with(recovered, &path));
        assert!(
            labels.first().is_some_and(|line| line.contains("32.0 °C")),
            "a real reading wins immediately: {labels:?}"
        );

        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    fn view_at(reachable: bool) -> View {
        View {
            reachable,
            claim: "auto:quiet".to_owned(),
            mode: "live".to_owned(),
            spp: "balanced".to_owned(),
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
        assert!(labels[0].starts_with(text().smart), "{labels:?}");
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

    /// r43 §5/§8.3: six states, one line each. Every branch is named, never a silent default.
    #[test]
    fn the_status_line_covers_the_six_states() {
        let t = text();
        let line = |view: View| view.status_line(&t);

        assert_eq!(
            line(View {
                reachable: false,
                ..view_at(true)
            }),
            t.unreachable_prefix
        );
        assert!(
            line(view_at(true)).starts_with(&format!("{} · {}", t.smart, t.tier_labels[2])),
            "auto + balanced"
        );

        let firmware = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        assert!(line(firmware).starts_with(t.firmware));

        let manual = View {
            manual: true,
            claim: "override:45".to_owned(),
            ..view_at(true)
        };
        assert_eq!(line(manual), format!("{} · 45 %", t.manual));

        let battery = View {
            on_ac: Some(false),
            ..view_at(true)
        };
        assert!(
            line(battery).starts_with(&format!("{}（{}）", t.tier_labels[1], t.battery)),
            "battery folds to power-saver"
        );

        let fixed = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned())),
            effective_tier: "performance".to_owned(),
            ..view_at(true)
        };
        assert!(line(fixed).starts_with(t.tier_labels[3]), "fixed tier");

        let tier_invalid = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("turbo".to_owned())),
            ..view_at(true)
        };
        assert!(line(tier_invalid).contains(t.tier_invalid));

        let mode_invalid = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("s v".to_owned())),
            ..view_at(true)
        };
        assert!(line(mode_invalid).contains(t.mode_invalid));
    }

    /// r43 §3: the tooltip is at most four lines and names the state, the fan CLAIM and PL.
    #[test]
    fn the_tooltip_stays_short_and_names_the_claim() {
        let tray = tray_with(view_at(true), Path::new("/tmp/does-not-matter"));
        let tip = tray.tool_tip();
        let lines: Vec<&str> = tip.description.lines().collect();
        assert!(lines.len() <= 4, "{lines:?}");
        assert!(lines[0].contains(text().smart), "{lines:?}");
        assert!(lines[1].contains("auto:quiet"), "{lines:?}");
        assert!(lines[2].contains(text().pl), "{lines:?}");

        let unreachable = tray_with(
            View {
                reachable: false,
                error: "timeout".to_owned(),
                ..View::default()
            },
            Path::new("/tmp/x"),
        );
        let tip = unreachable.tool_tip();
        let lines: Vec<&str> = tip.description.lines().collect();
        assert!(lines.len() <= 4, "{lines:?}");
        assert_eq!(lines[0], text().unreachable_prefix);
        assert!(lines[1].contains("timeout"), "{lines:?}");

        // The firmware and manual variants keep the same bound and name their state.
        let firmware = tray_with(
            View {
                control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
                ..view_at(true)
            },
            Path::new("/tmp/x"),
        );
        let tip = firmware.tool_tip();
        let lines: Vec<&str> = tip.description.lines().collect();
        assert!(lines.len() <= 4, "{lines:?}");
        assert!(lines[0].starts_with(text().firmware), "{lines:?}");

        let manual = tray_with(
            View {
                manual: true,
                claim: "override:45".to_owned(),
                ..view_at(true)
            },
            Path::new("/tmp/x"),
        );
        let tip = manual.tool_tip();
        let lines: Vec<&str> = tip.description.lines().collect();
        assert!(lines.len() <= 4, "{lines:?}");
        assert_eq!(lines[0], format!("{} · 45 %", text().manual));
    }

    /// r43 §4: five icons, with the normal one as the fallback state.
    #[test]
    fn the_icon_follows_the_state() {
        let icon = |view: View| tray_with(view, Path::new("/tmp/does-not-matter")).icon_name();
        let base = view_at(true);
        assert_eq!(icon(base.clone()), "temperature-normal");
        assert_eq!(
            icon(View {
                effective_tier: "performance".to_owned(),
                ..base.clone()
            }),
            "speedometer"
        );
        assert_eq!(
            icon(View {
                on_ac: Some(false),
                ..base.clone()
            }),
            "battery-good"
        );
        assert_eq!(
            icon(View {
                control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
                ..base.clone()
            }),
            "preferences-system"
        );
        assert_eq!(
            icon(View {
                reachable: false,
                ..base.clone()
            }),
            "dialog-warning"
        );
        assert_eq!(
            icon(View {
                t_max: Some(44.0),
                ..base.clone()
            }),
            "dialog-warning",
            "the skin hard line is a warning state"
        );
        assert_eq!(
            icon(View {
                t_max: Some(27.0),
                temps: [("vr".to_owned(), Some(53.0))].into_iter().collect(),
                ..base
            }),
            "dialog-warning",
            "VR >= 52 is a warning state"
        );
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

    /// r43 §2: `详情` is read-only, and its auto block shows now/rule/dwell/next/effective
    /// even when the schedule is paused (manual/battery/hold are named, not omitted).
    #[test]
    fn the_details_are_read_only_and_show_the_auto_schedule() {
        let tray = tray_with(
            View {
                auto_load: Some(11.2),
                auto_reason: Some("between".to_owned()),
                fan_target_c: Some(28),
                epp: Some("balance_performance".to_owned()),
                ..view_at(true)
            },
            Path::new("/tmp/does-not-matter"),
        );
        let rows = details_labels(&tray);
        assert!(
            rows.iter().all(|row| !row.is_empty()),
            "no empty detail rows"
        );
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

        let t = text();
        let flat = rows.join("\n");
        assert!(flat.contains(t.auto_schedule), "{flat}");
        assert!(flat.contains(&format!("{}:", t.auto_now)), "{flat}");
        assert!(flat.contains("11.2 W"), "{flat}");
        assert!(flat.contains(&format!("{}:", t.auto_rule)), "{flat}");
        assert!(
            flat.contains("13"),
            "the entry threshold is rendered: {flat}"
        );
        assert!(flat.contains(&format!("{}:", t.auto_dwell)), "{flat}");
        assert!(flat.contains(&format!("{}:", t.auto_next)), "{flat}");
        assert!(flat.contains(&format!("{}:", t.auto_actual)), "{flat}");
        assert!(flat.contains("balance_performance"), "{flat}");
        assert!(flat.contains("28 °C"), "the fan target: {flat}");

        // Manual intent: the block says the schedule is paused, it does not disappear.
        let manual = tray_with(
            View {
                tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
                ..view_at(true)
            },
            Path::new("/tmp/does-not-matter"),
        );
        let flat = details_labels(&manual).join("\n");
        assert!(
            flat.contains("manual tier wins") || flat.contains("手动档优先"),
            "{flat}"
        );
        assert!(flat.contains(&format!("{}:", t.auto_next)), "{flat}");
    }

    /// TASKS r43 T3: the auto block counts the dwell from the published clocks, and an OLD
    /// record (no clocks) says `--` instead of inventing zero.
    #[test]
    fn the_auto_details_count_the_dwell_and_the_next_step() {
        let t = text();
        let entry = tray_with(
            View {
                auto_load: Some(13.2),
                auto_reason: Some("load (entry pending)".to_owned()),
                auto_entry_elapsed: Some(3),
                auto_source: Some(PolicySource::File),
                auto_age: Some(20),
                ..view_at(true)
            },
            Path::new("/tmp/does-not-matter"),
        );
        let flat = details_labels(&entry).join("\n");
        assert!(flat.contains("entry 3/5 s"), "{flat}");
        assert!(flat.contains("2 s 后 → performance"), "{flat}");
        assert!(
            flat.contains(&format!("{}: file（20 s 前）", t.auto_record)),
            "the record's age is shown: {flat}"
        );

        let exit = tray_with(
            View {
                auto_load: Some(6.5),
                auto_reason: Some("idle (exit pending)".to_owned()),
                effective_tier: "performance".to_owned(),
                auto_exit_elapsed: Some(45),
                auto_source: Some(PolicySource::File),
                ..view_at(true)
            },
            Path::new("/tmp/does-not-matter"),
        );
        let flat = details_labels(&exit).join("\n");
        assert!(flat.contains("exit 45/60 s"), "{flat}");
        assert!(flat.contains("15 s 后 → balanced"), "{flat}");

        // An old auto-tier file: valid record, unknown clocks -> `--`, never a fake 0/5 s.
        let old = tray_with(
            View {
                auto_load: Some(13.2),
                auto_reason: Some("load (entry pending)".to_owned()),
                auto_source: Some(PolicySource::File),
                ..view_at(true)
            },
            Path::new("/tmp/does-not-matter"),
        );
        let flat = details_labels(&old).join("\n");
        assert!(flat.contains("entry --/5 s"), "{flat}");
        assert!(flat.contains(&format!("{}: --", t.auto_next)), "{flat}");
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
        assert_eq!(
            tray_with(stale.clone(), Path::new("/tmp/x")).icon_name(),
            "dialog-warning"
        );
        let flat = details_labels(&tray_with(stale, Path::new("/tmp/x"))).join("\n");
        assert!(flat.contains("stale (90s old)"), "{flat}");

        // A missing record is `--`, not an error.
        let missing = tray_with(
            View {
                auto_source: Some(PolicySource::Missing),
                ..view_at(true)
            },
            Path::new("/tmp/x"),
        );
        let rows = details_labels(&missing);
        assert!(
            rows.iter()
                .any(|row| row == &format!("{}: --", t.auto_record)),
            "{rows:?}"
        );
        assert!(!missing.snapshot().status_line(&t).contains(t.record_stale));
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
    fn the_detail_rows_say_what_they_are() {
        assert_eq!(EN.temp, "Temperature");
        assert_eq!(ZH.temp, "温度");
        assert_eq!(EN.details, "Details");
        assert_eq!(ZH.details, "详情");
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
