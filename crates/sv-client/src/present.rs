//! The shared PRESENTATION layer (TASKS r44 T19).
//!
//! The tray and the CLI must say the same thing the same way. This module owns the words and
//! the layout -- `View`, `Text`, the status line, the details rows and the tooltip line -- and
//! both surfaces render it. It is pure: no time, no I/O, no socket, no ksni.
//!
//! The tray keeps its timing (5 s tick, carry stamps), menu structure, icon and D-Bus; the CLI
//! keeps its dispatch and writers. Only "what to say" lives here.

use crate::paths::tier_index;
use crate::Snapshot;
use sv_core::{ControlRead, PolicySnapshot, PolicySource, TierRead};

/// UI strings, chosen from the environment so the tray follows the system language (the
/// retired panel did the same; HISTORY gui commits). English is the fallback.
///
/// r43.2 terms come from the design's §12.2 table: user-facing words only (`供电`, `风扇 21 %`,
/// `sv 自动`, `EC 曲线`); the technical vocabulary stays in `sv status`/`sv policy`.
#[derive(Clone, Copy, Debug)]
pub struct Text {
    /// True for Chinese. The status SENTENCES (TASKS r57) need word order, so they are
    /// built per language rather than concatenated from fragments.
    pub zh: bool,
    pub unreachable_prefix: &'static str,
    pub manual: &'static str,
    pub firmware: &'static str,
    pub mode_invalid: &'static str,
    pub tier_invalid: &'static str,
    pub invalid: &'static str,
    pub battery: &'static str,
    pub tier_labels: [&'static str; 4],
    pub quit: &'static str,
    pub details: &'static str,
    pub firmware_toggle: &'static str,
    pub recommended: &'static str,
    /// `自动`/`Auto`: the status line's intent word (the old `智能` overlapped with the tier).
    pub auto_word: &'static str,
    pub hot_word: &'static str,
    pub record_stale: &'static str,
    /// Labels; the separator printed after a label lives in `colon` (`: `).
    pub power_label: &'static str,
    pub temp_label: &'static str,
    pub fan_label: &'static str,
    pub status_label: &'static str,
    /// `，` after a clause (`负载 13.2 W，即将升档`) / `, ` in English.
    pub comma: &'static str,
    pub load_label: &'static str,
    pub idle_hold: &'static str,
    pub load_up: &'static str,
    pub load_down: &'static str,
    pub load_hold: &'static str,
    pub firmware_sleep: &'static str,
    pub manual_fan_inert: &'static str,
    pub manual_paused: &'static str,
    pub battery_saver: &'static str,
    pub no_power_hold: &'static str,
    pub sensor_lost_hold: &'static str,
    pub waiting: &'static str,
    /// `sv 休眠` / `sv dormant`: the terminal's `固件管理 · sv 休眠`.
    pub sv_dormant: &'static str,
    /// `手动风扇` / `manual fan` (the terminal composes `手动风扇 · 45 %`).
    pub manual_fan: &'static str,
    /// `手动档` / `manual tier`.
    pub manual_tier: &'static str,
    /// `空闲` / `idle`: the short form in `自动 → 平衡 · 空闲`.
    pub idle_word: &'static str,
    /// `无功率读数` / `no power reading`.
    pub no_power_word: &'static str,
    /// `传感器失联` / `sensor lost`.
    pub sensor_lost_word: &'static str,
    pub hint: &'static str,
    pub colon: &'static str,
    pub skin: &'static str,
    /// `vr` is the processor supply temperature; the user word is `供电`.
    pub supply: &'static str,
    pub fan_sv: &'static str,
    pub fan_ec: &'static str,
    pub fan_released: &'static str,
    pub unknown: &'static str,
    pub quiet: &'static str,
    pub cool: &'static str,
    // ---- r44 T21: the terminal menu (the tray's own labels are unchanged) ----
    /// `由固件管理` / `Firmware control`: the menu's `[F]` row.
    pub menu_firmware: &'static str,
    /// Empty in Chinese (`由固件管理(现在是 关)`), a space in English (`control (now off)`).
    pub paren_gap: &'static str,
    pub on_word: &'static str,
    pub off_word: &'static str,
    /// The terminal menu's `[Q]`: just quit `sv`, not the tray.
    pub quit_short: &'static str,
    /// The one-line hint for a key the menu does not know.
    pub bad_choice: &'static str,
    /// `前` / `ago`: `文件(2 s 前)`.
    pub ago: &'static str,
    /// `上限` / `Limit` (the PL pair).
    pub limit_label: &'static str,
    /// `系统电源档` / `System profile` (PPD).
    pub spp_label: &'static str,
    /// `记录` / `Record`.
    pub record_label: &'static str,
    /// `执行器` / `Executor`.
    pub executor_label: &'static str,
    /// `正常` / `normal` (the executor is `live`).
    pub normal: &'static str,
    /// `影子` / `shadow` (the executor is in shadow mode).
    pub shadow: &'static str,
    /// `内存` / `memory` (the EC memory sensor).
    pub memory_label: &'static str,
    /// `充电` / `charger`.
    pub charger_label: &'static str,
    /// `文件` / `file` (the auto-tier record's source).
    pub file_word: &'static str,
    /// `返回` / `Back` (the details page's `[D]` row).
    pub back_word: &'static str,
    /// `由固件管理时不生效` / `takes no effect under firmware` (TASKS r51).
    pub tier_inert: &'static str,
    /// `mode 文件无效时不生效` / `takes no effect while the mode file is invalid`.
    pub tier_inert_invalid: &'static str,
}

const EN: Text = Text {
    zh: false,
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
    record_stale: "record stale",
    power_label: "Power",
    temp_label: "Temp",
    fan_label: "Fan",
    status_label: "Status",
    comma: ", ",
    load_label: "load",
    idle_hold: "idle, auto hold",
    load_up: "stepping up",
    load_down: "stepping down",
    load_hold: "auto hold",
    firmware_sleep: "firmware, sv dormant",
    manual_fan_inert: "manual fan, tier ignored",
    manual_paused: "manual tier, auto paused",
    battery_saver: "battery, saver",
    no_power_hold: "no power reading, hold",
    sensor_lost_hold: "sensor lost, hold",
    waiting: "waiting for a reading",
    sv_dormant: "sv dormant",
    manual_fan: "manual fan",
    manual_tier: "manual tier",
    idle_word: "idle",
    no_power_word: "no power reading",
    sensor_lost_word: "sensor lost",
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
    menu_firmware: "Firmware control",
    paren_gap: " ",
    on_word: "on",
    off_word: "off",
    quit_short: "Quit",
    bad_choice: "unknown key",
    ago: "ago",
    limit_label: "Limit",
    spp_label: "System profile",
    record_label: "Record",
    executor_label: "Executor",
    normal: "normal",
    shadow: "shadow",
    memory_label: "memory",
    charger_label: "charger",
    file_word: "file",
    back_word: "Back",
    tier_inert: "takes no effect under firmware",
    tier_inert_invalid: "takes no effect while the mode file is invalid",
};

const ZH: Text = Text {
    zh: true,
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
    record_stale: "记录过期",
    power_label: "功率",
    temp_label: "温度",
    fan_label: "风扇",
    status_label: "状态",
    comma: "，",
    load_label: "负载",
    idle_hold: "空闲，自动保持",
    load_up: "即将升档",
    load_down: "即将降档",
    load_hold: "自动保持",
    firmware_sleep: "固件管理，sv 休眠",
    manual_fan_inert: "手动风扇，档位不生效",
    manual_paused: "手动档，自动暂停",
    battery_saver: "电池供电，省电",
    no_power_hold: "无功率读数，保持",
    sensor_lost_hold: "传感器失联，保持",
    waiting: "等待读数",
    sv_dormant: "sv 休眠",
    manual_fan: "手动风扇",
    manual_tier: "手动档",
    idle_word: "空闲",
    no_power_word: "无功率读数",
    sensor_lost_word: "传感器失联",
    hint: "提示",
    colon: ": ",
    skin: "皮肤",
    supply: "供电",
    fan_sv: "sv 自动",
    fan_ec: "EC 曲线",
    fan_released: "EC 曲线(已释放)",
    unknown: "未知",
    quiet: "静音",
    cool: "散热",
    menu_firmware: "由固件管理",
    paren_gap: "",
    on_word: "开",
    off_word: "关",
    quit_short: "退出",
    bad_choice: "未知键",
    ago: "前",
    limit_label: "上限",
    spp_label: "系统电源档",
    record_label: "记录",
    executor_label: "执行器",
    normal: "正常",
    shadow: "影子",
    memory_label: "内存",
    charger_label: "充电",
    file_word: "文件",
    back_word: "返回",
    tier_inert: "由固件管理时不生效",
    tier_inert_invalid: "mode 文件无效时不生效",
};

impl Text {
    /// TASKS r57: the terminal status is one complete sentence, not a chain of words.
    fn tier_word(&self, label: &str) -> String {
        if self.zh {
            format!("{label}档")
        } else {
            format!("{} tier", label.to_ascii_lowercase())
        }
    }

    fn auto_hold(&self, label: &str) -> String {
        if self.zh {
            format!("自动保持{}", self.tier_word(label))
        } else {
            format!("auto-holding the {}", self.tier_word(label))
        }
    }

    fn auto_idle(&self, label: &str) -> String {
        if self.zh {
            format!("{}，现在空闲", self.auto_hold(label))
        } else {
            format!("{}, now idle", self.auto_hold(label))
        }
    }

    fn auto_load(&self, label: &str, load: &str) -> String {
        if self.zh {
            format!("{}，负载 {load} W", self.auto_hold(label))
        } else {
            format!("{}, load {load} W", self.auto_hold(label))
        }
    }

    fn auto_up(&self, load: &str, target: &str) -> String {
        if self.zh {
            format!("负载 {load} W 已够高，即将升到{}", self.tier_word(target))
        } else {
            format!(
                "load {load} W is high enough, stepping up to the {}",
                self.tier_word(target)
            )
        }
    }

    fn auto_down(&self, load: &str, target: &str) -> String {
        if self.zh {
            format!("负载 {load} W 已够低，即将回到{}", self.tier_word(target))
        } else {
            format!(
                "load {load} W is low enough, going back to the {}",
                self.tier_word(target)
            )
        }
    }

    fn battery_hold(&self, label: &str) -> String {
        if self.zh {
            format!("电池供电，自动保持{}", self.tier_word(label))
        } else {
            format!("on battery, auto-holding the {}", self.tier_word(label))
        }
    }

    fn fixed_manual(&self, label: &str) -> String {
        if self.zh {
            format!("手动选了{}，自动调度已暂停", self.tier_word(label))
        } else {
            format!(
                "the {} was chosen manually, auto scheduling paused",
                self.tier_word(label)
            )
        }
    }

    fn manual_fan(&self, duty: u8) -> String {
        if self.zh {
            format!("风扇手动钉在 {duty} %，档位暂不生效")
        } else {
            format!("fan pinned at {duty} %, the tier is on hold")
        }
    }

    fn hold_no_power(&self, label: &str) -> String {
        if self.zh {
            format!("没有功率读数，先保持{}", self.tier_word(label))
        } else {
            format!("no power reading, holding the {}", self.tier_word(label))
        }
    }

    fn hold_sensor(&self, label: &str) -> String {
        if self.zh {
            format!("温度传感器失联，先保持{}", self.tier_word(label))
        } else {
            format!(
                "temperature sensor lost, holding the {}",
                self.tier_word(label)
            )
        }
    }

    fn firmware_sleep_sentence(&self) -> &'static str {
        if self.zh {
            "由固件管理，sv 已休眠"
        } else {
            "firmware in control, sv is dormant"
        }
    }

    fn executor_silent(&self) -> &'static str {
        if self.zh {
            "执行器没有响应"
        } else {
            "the executor is not responding"
        }
    }

    fn tier_invalid_sentence(&self) -> &'static str {
        if self.zh {
            "档位文件无效，需要重新选一档"
        } else {
            "tier file invalid, pick a tier again"
        }
    }

    fn mode_invalid_sentence(&self) -> &'static str {
        if self.zh {
            "mode 文件无效，需要重新设置"
        } else {
            "mode file invalid, set it again"
        }
    }

    fn waiting_sentence(&self) -> &'static str {
        if self.zh {
            "正在读取状态，请稍等"
        } else {
            "reading the state, one moment"
        }
    }

    fn overheated(&self) -> &'static str {
        if self.zh {
            "，注意过热"
        } else {
            ", watch the heat"
        }
    }
}

pub fn text_for(lang: &str) -> Text {
    if lang.to_ascii_lowercase().starts_with("zh") {
        ZH
    } else {
        EN
    }
}

pub fn text() -> Text {
    let lang = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    text_for(&lang)
}

/// What the tray displays. One struct, so the tooltip and the menu cannot disagree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    pub claim: String,
    /// The user tier, three-state (round 22): invalid is shown as unknown, not defaulted.
    pub tier: TierRead,
    /// The tier the OS lever is actually following (SV-TASKS §7.2), read from the status:
    /// the same as `intent` on AC, but `power-saver` on battery. Empty when unreported.
    pub effective_tier: String,
    /// The control mode, three-state (round 22).
    pub control: ControlRead,
    pub t_max: Option<f64>,
    pub reachable: bool,
    pub error: String,
    // ---- r43 T1: everything below comes from the SAME snapshot + policy read ----
    /// Package power from the executor's RAPL sample (display value).
    pub power_w: Option<f64>,
    /// The EC temperature map (`skin1`/`skin2`/`vr`/`memory`/`charger1`), for the details and
    /// the hot-state icon.
    pub temps: std::collections::BTreeMap<String, Option<f64>>,
    /// `None` = unknown (treated as AC for display, but the battery icon needs the truth).
    pub on_ac: Option<bool>,
    /// A live manual-fan marker owns the fan (TASKS S1b).
    pub manual: bool,
    /// Where the fan speed came from last (`continuous|manual|released|ec`).
    pub fan_source: Option<sv_core::FanSource>,
    /// The PROVENANCE of that value (TASKS r43.4 T14): a missing/stale/invalid file is
    /// `unknown`, never "the EC curve" by default.
    pub fan_source_source: Option<PolicySource>,
    /// The auto controller's last measured load and reason (policy snapshot).
    pub auto_load: Option<f64>,
    pub auto_reason: Option<String>,
    // ---- r43 T3: the auto scheduler's published clocks (elapsed, computed at read time) ----
    pub auto_source: Option<PolicySource>,
    pub auto_error: Option<String>,
    pub auto_since_elapsed: Option<u64>,
    pub auto_entry_elapsed: Option<u64>,
    pub auto_exit_elapsed: Option<u64>,
    /// How old the published record is (its own `boottime`), for `文件(3 s 前)`.
    pub auto_age: Option<u64>,
    // ---- r58: the details page's second half (same two reads, no new request) ----
    /// The PL pair in force (`None` = the firmware table).
    pub limits: Option<(u8, u8)>,
    /// The executor's PL regime (`envelope|vendor|none`).
    pub pl_mode: Option<String>,
    /// The PPD profile read locally (`balanced`/`performance`/`power-saver`).
    pub spp: Option<String>,
    /// The executor mode: `live` or `shadow`.
    pub exec_mode: String,
}

impl View {
    /// The localized tier label for a wire name.
    pub fn tier_label(&self, name: &str, t: &Text) -> String {
        match name {
            "auto" | "power-saver" | "balanced" | "performance" => {
                t.tier_labels[tier_index(name)].to_owned()
            }
            _ => t.invalid.to_owned(),
        }
    }

    /// The effective tier (what the OS lever/PL actually follow), localized.
    pub fn effective_label(&self, t: &Text) -> String {
        let name = if self.effective_tier.is_empty() {
            "balanced"
        } else {
            self.effective_tier.as_str()
        };
        self.tier_label(name, t)
    }

    /// Who controls the machine and at which tier, WITHOUT the numeric suffix. The tooltip
    /// (r43.2, owner: one line) uses exactly this; the status line adds power/temperature.
    ///
    /// TASKS r51 T37: the head no longer decides whether the readings are shown -- `1.9 W`
    /// and `29 °C` are facts about the machine, not about who owns the fan.
    pub fn status_head(&self, t: &Text) -> String {
        if !self.reachable {
            return t.unreachable_prefix.to_owned();
        }
        if self.control.source == PolicySource::Invalid {
            return format!("{}({})", t.firmware, t.mode_invalid);
        }
        if self.control.name() == Some("system") {
            return t.firmware.to_owned();
        }
        if self.manual {
            let duty = self
                .claim
                .strip_prefix("override:")
                .and_then(|d| d.parse::<u8>().ok())
                .unwrap_or(0);
            return format!("{} · {duty} %", t.manual);
        }
        if self.tier.source == PolicySource::Invalid {
            // The governor is using the effective tier (balanced by default); name THAT and
            // say the file is broken, instead of showing `无效` and no tier at all.
            return format!("{}({})", self.effective_label(t), t.tier_invalid);
        }
        if self.on_ac == Some(false) {
            return format!("{}({})", t.tier_labels[1], t.battery);
        }
        if self.tier.name() == Some("auto") {
            let effective = self.effective_label(t);
            let effective = if self.auto_source == Some(PolicySource::Invalid) {
                format!("{effective}({})", t.record_stale)
            } else {
                effective
            };
            return format!("{} → {effective}", t.auto_word);
        }
        self.tier
            .name()
            .map_or_else(|| t.invalid.to_owned(), |n| self.tier_label(n, t))
    }

    /// Whether the machine is hot (skin >= 43 C or VR >= 52 C: the governor's own lines).
    pub fn hot(&self) -> bool {
        self.t_max.is_some_and(|temp| temp >= 43.0)
            || self
                .temps
                .get("vr")
                .copied()
                .flatten()
                .is_some_and(|vr| vr >= 52.0)
    }

    /// The five EC temperatures in ONE line with a single `°C` at the end.
    pub fn temps_line(&self, t: &Text) -> String {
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

    /// The fan in user words: `21 % · sv 自动`, or `EC 曲线(静音)` when the EC owns it.
    pub fn fan_summary(&self, t: &Text) -> String {
        if let Some(duty) = self.claim.strip_prefix("override:") {
            return format!("{duty} % · {}", self.source_word(t));
        }
        if let Some(curve) = self.claim.strip_prefix("auto:") {
            let curve = if curve == "quiet" { t.quiet } else { t.cool };
            return format!("{}({curve})", t.fan_ec);
        }
        t.fan_ec.to_owned()
    }

    pub fn source_word(&self, t: &Text) -> &'static str {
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

    /// The state classification behind the `状态:` row: one answer, two wordings (the
    /// terminal composes the tier into it, the tray keeps its r54 sentence).
    fn state(&self) -> State {
        if !self.reachable {
            return State::Unreachable;
        }
        if self.control.source == PolicySource::Invalid {
            return State::ModeInvalid;
        }
        if self.control.name() == Some("system") {
            return State::Firmware;
        }
        if self.manual {
            let duty = self
                .claim
                .strip_prefix("override:")
                .and_then(|d| d.parse::<u8>().ok())
                .unwrap_or(0);
            return State::ManualFan(duty);
        }
        if self.tier.source == PolicySource::Invalid {
            return State::TierInvalid;
        }
        if self.on_ac == Some(false) {
            return State::Battery;
        }
        if self.tier.name() != Some("auto") {
            return State::Fixed(self.tier.name().unwrap_or_default().to_owned());
        }
        State::Auto {
            reason: self.auto_reason.clone().unwrap_or_default(),
            load: self.auto_load,
        }
    }

    /// The tray's r54 sentence (`状态: 手动档，自动暂停`). Unchanged this round.
    #[must_use]
    pub fn status_reason(&self, t: &Text) -> String {
        match self.state() {
            State::Unreachable => t.unreachable_prefix.to_owned(),
            State::ModeInvalid => t.mode_invalid.to_owned(),
            State::Firmware => t.firmware_sleep.to_owned(),
            State::ManualFan(_) => t.manual_fan_inert.to_owned(),
            State::TierInvalid => t.tier_invalid.to_owned(),
            State::Battery => t.battery_saver.to_owned(),
            State::Fixed(_) => t.manual_paused.to_owned(),
            State::Auto { reason, load } => {
                let load = load.map_or_else(|| "-".to_owned(), |w| format!("{w:.1}"));
                match reason.as_str() {
                    "load (entry pending)" => {
                        format!("{} {load} W{}{}", t.load_label, t.comma, t.load_up)
                    }
                    "idle (exit pending)" => {
                        format!("{} {load} W{}{}", t.load_label, t.comma, t.load_down)
                    }
                    "load" => format!("{} {load} W{}{}", t.load_label, t.comma, t.load_hold),
                    "idle" => t.idle_hold.to_owned(),
                    "hold (no power)" => t.no_power_hold.to_owned(),
                    "hold (sensor lost)" => t.sensor_lost_hold.to_owned(),
                    _ => t.waiting.to_owned(),
                }
            }
        }
    }

    /// The terminal's status SENTENCE (TASKS r57): one complete sentence, no `·`, no
    /// parentheses, no arrow -- `自动保持平衡档，现在空闲`.
    #[must_use]
    pub fn status_sentence(&self, t: &Text) -> String {
        match self.state() {
            State::Unreachable => t.executor_silent().to_owned(),
            State::ModeInvalid => t.mode_invalid_sentence().to_owned(),
            State::Firmware => t.firmware_sleep_sentence().to_owned(),
            State::ManualFan(duty) => t.manual_fan(duty),
            State::TierInvalid => t.tier_invalid_sentence().to_owned(),
            State::Battery => t.battery_hold(t.tier_labels[1]),
            State::Fixed(name) => t.fixed_manual(&self.tier_label(&name, t)),
            State::Auto { reason, load } => {
                let label = self.effective_label(t);
                let load = load.map_or_else(|| "-".to_owned(), |w| format!("{w:.1}"));
                match reason.as_str() {
                    "load (entry pending)" => t.auto_up(&load, t.tier_labels[3]),
                    "idle (exit pending)" => t.auto_down(&load, t.tier_labels[2]),
                    "load" => t.auto_load(&label, &load),
                    "idle" => t.auto_idle(&label),
                    "hold (no power)" => t.hold_no_power(&label),
                    "hold (sensor lost)" => t.hold_sensor(&label),
                    _ => t.waiting_sentence().to_owned(),
                }
            }
        }
    }

    /// The five EC temperatures grouped for the details page (TASKS r58):
    /// `皮肤  27.8/27.2 · 供电 30.1 · 内存 28.6 · 充电 26.8 °C`.
    #[must_use]
    pub fn temps_row(&self, t: &Text) -> String {
        if !self.reachable {
            return format!("{}  -", t.skin);
        }
        let value = |key: &str| {
            self.temps
                .get(key)
                .copied()
                .flatten()
                .map_or_else(|| "-".to_owned(), |celsius| format!("{celsius:.1}"))
        };
        format!(
            "{}  {}/{} · {} {} · {} {} · {} {} °C",
            t.skin,
            value("skin1"),
            value("skin2"),
            t.supply,
            value("vr"),
            t.memory_label,
            value("memory"),
            t.charger_label,
            value("charger1")
        )
    }

    /// `上限  17/17 W · 系统电源档 平衡` (TASKS r58).
    #[must_use]
    pub fn limits_row(&self, t: &Text) -> String {
        if !self.reachable {
            return format!("{}  -", t.limit_label);
        }
        let limits = self
            .limits
            .map_or_else(|| "-".to_owned(), |(pl1, pl2)| format!("{pl1}/{pl2} W"));
        let spp = self
            .spp
            .as_deref()
            .map(|name| match name {
                "power-saver" | "balanced" | "performance" => self.tier_label(name, t),
                other => other.to_owned(),
            })
            .unwrap_or_else(|| t.invalid.to_owned());
        format!("{}  {limits} · {} {spp}", t.limit_label, t.spp_label)
    }

    /// `记录  文件(2 s 前) · 执行器 正常` (TASKS r58).
    #[must_use]
    pub fn record_row(&self, t: &Text) -> String {
        if !self.reachable {
            return format!("{}  -", t.record_label);
        }
        let record = match self.auto_source {
            Some(PolicySource::File) => {
                let age = self.auto_age.map_or_else(
                    || "-".to_owned(),
                    |seconds| format!("{seconds} s {}", t.ago),
                );
                format!("{}({age})", t.file_word)
            }
            Some(PolicySource::Invalid) => t.invalid.to_owned(),
            _ => "-".to_owned(),
        };
        let exec = match self.exec_mode.as_str() {
            "live" => t.normal,
            "shadow" => t.shadow,
            _ => t.invalid,
        };
        format!("{}  {record} · {} {exec}", t.record_label, t.executor_label)
    }

    /// The plain status text: the sentence plus `，注意过热` when hot (TASKS r57/r59). The
    /// tooltip and the plain terminal row both use this, so they can never disagree.
    #[must_use]
    pub fn status_text(&self, t: &Text) -> String {
        let mut text = self.status_sentence(t);
        if let Some(suffix) = self.hot_suffix(t) {
            text.push_str(suffix);
        }
        text
    }

    /// `，注意过热`, only when the machine is reachable and hot (TASKS r57).
    fn hot_suffix(&self, t: &Text) -> Option<&'static str> {
        (self.reachable && self.hot()).then(|| t.overheated())
    }
}

/// The state behind the `状态:` row (see [`View::status_reason`]).
enum State {
    Unreachable,
    ModeInvalid,
    Firmware,
    ManualFan(u8),
    TierInvalid,
    Battery,
    Fixed(String),
    Auto { reason: String, load: Option<f64> },
}

/// The three reading VALUES (power, temperature, fan). `-` when the executor is unreachable
/// or a value is missing; the band only with an effective tier.
fn readings(view: &View, t: &Text) -> [String; 3] {
    let power = if view.reachable {
        view.power_w.map_or_else(
            || "-".to_owned(),
            |watts| match view.power_band() {
                Some((low, high)) => format!("{watts:.1} W ({low}-{high} W)"),
                None => format!("{watts:.1} W"),
            },
        )
    } else {
        "-".to_owned()
    };
    let temp = if view.reachable {
        view.t_max
            .map_or_else(|| "-".to_owned(), |celsius| format!("{celsius:.0} °C"))
    } else {
        "-".to_owned()
    };
    let fan = if view.reachable {
        view.fan_summary(t)
    } else {
        "-".to_owned()
    };
    [power, temp, fan]
}

/// The terminal's three rows: `功率  4.7 W (3-17 W)` -- label, TWO spaces, value, no colon
/// (TASKS r57). Both labels are two characters, so they line up by construction.
#[must_use]
pub fn reading_rows(view: &View, t: &Text) -> Vec<String> {
    let [power, temp, fan] = readings(view, t);
    vec![
        format!("{}  {power}", t.power_label),
        format!("{}  {temp}", t.temp_label),
        format!("{}  {fan}", t.fan_label),
    ]
}

/// The tray's four rows (TASKS r54): the readings with colons plus the r54 status sentence.
/// Unchanged this round -- the tray has no page to redesign.
#[must_use]
pub fn details_rows(view: &View, t: &Text) -> Vec<String> {
    let [power, temp, fan] = readings(view, t);
    vec![
        format!("{}{}{power}", t.power_label, t.colon),
        format!("{}{}{temp}", t.temp_label, t.colon),
        format!("{}{}{fan}", t.fan_label, t.colon),
        format!("{}{}{}", t.status_label, t.colon, view.status_reason(t)),
    ]
}

/// The terminal page's four rows (TASKS r57): the status SENTENCE first, then the three
/// readings. Plain text; [`status_row`] paints the status.
#[must_use]
pub fn details_rows_terminal(view: &View, t: &Text) -> Vec<String> {
    let mut rows = vec![view.status_text(t)];
    rows.extend(reading_rows(view, t));
    rows
}

/// The terminal's status sentence, with the danger ink on an unreachable value or the
/// `，注意过热` tail (TASKS r57). `strip_ansi(styled)` is the plain sentence.
#[must_use]
pub fn status_row(view: &View, t: &Text, style: Style) -> String {
    if !style.color {
        return view.status_text(t);
    }
    let value = view.status_sentence(t);
    if !view.reachable {
        return Ink::Danger.paint(&value);
    }
    match view.hot_suffix(t) {
        Some(suffix) => format!("{value}{}", Ink::Danger.paint(suffix)),
        None => value,
    }
}

/// The tooltip: the SAME plain sentence the terminal's status row shows (TASKS r59),
/// including `，注意过热`; the tooltip cannot carry colour, so this is always plain.
#[must_use]
pub fn tooltip_line(view: &View, t: &Text) -> String {
    view.status_text(t)
}

/// Build the display view from the TWO existing reads (the same `Snapshot` + policy snapshot
/// the tray already takes), plus the locally-read PPD profile (the CLI reads it; the tray
/// passes `None` -- it never shows that row). Pure: no clock, no I/O.
#[must_use]
pub fn view(snapshot: &Snapshot, policy: &PolicySnapshot, spp: Option<String>) -> View {
    View {
        limits: snapshot.limits(),
        pl_mode: snapshot.pl_mode().map(str::to_owned),
        spp,
        exec_mode: snapshot.mode().to_owned(),
        claim: snapshot.claim().to_owned(),
        tier: policy.tier_read(),
        effective_tier: snapshot
            .effective_tier()
            .map_or_else(|| policy.effective_tier.name().to_owned(), str::to_owned),
        control: policy.control_read(),
        t_max: snapshot.max_temp(),
        reachable: true,
        error: String::new(),
        power_w: snapshot.power_w(),
        temps: snapshot.temperatures().clone(),
        on_ac: policy.on_ac,
        manual: matches!(policy.manual_fan, sv_core::ManualFanState::Active),
        fan_source: policy.fan_source,
        fan_source_source: Some(policy.fan_source_source),
        auto_load: policy.auto_load,
        auto_reason: policy.auto_reason.clone(),
        auto_source: Some(policy.auto_source),
        auto_error: policy.auto_error.clone(),
        auto_since_elapsed: policy.auto_since_elapsed,
        auto_entry_elapsed: policy.auto_entry_elapsed,
        auto_exit_elapsed: policy.auto_exit_elapsed,
        auto_age: policy.auto_age,
    }
}

// ---------------------------------------------------------------------------
// r44 T21: the terminal page (design §8). No box-drawing characters: the hierarchy is
// blank lines and a two-space indent. The tray never calls any of this.
// ---------------------------------------------------------------------------

/// `SV Power Utility · 2.0.0` -- the terminal title. The tray's tooltip title stays the bare
/// product name, so this is CLI-only words.
#[must_use]
pub fn title_line(version: &str) -> String {
    format!("SV Power Utility · {version}")
}

/// The terminal's title, dimmed when the caller asked for colour (TASKS r51: the eye should
/// land on the tier line). The tray has its own tooltip title and never calls this.
#[must_use]
pub fn title_text(version: &str, style: Style) -> String {
    let title = title_line(version);
    if style.color {
        Ink::Dim.paint(&title)
    } else {
        title
    }
}

/// The menu prompt. Plain `> `: line input only, no raw mode (TASKS r44 T21).
pub const PROMPT: &str = "> ";

/// Save the cursor (DECSC) before a block that will be redrawn in place.
///
/// TASKS r49 T33: the pair is deliberately tiny and counts nothing. A terminal that ignores
/// DECRC simply appends, which is exactly the old behaviour -- no worse.
pub const SAVE_CURSOR: &str = "\x1b7";

/// Restore the cursor (DECRC). The menu's refresh uses this alone, so the prompt line
/// (where the user may be typing) is left exactly as it is -- TASKS r50 T35.
pub const RESTORE_CURSOR: &str = "\x1b8";

/// Restore the cursor and erase from there to the end of the screen (`\x1b[J`).
/// Five bytes per page change, no line counter, so a wrapped line or a resized window cannot
/// leave stale rows or drift downward.
pub const RESTORE_AND_CLEAR: &str = "\x1b8\x1b[J";

/// ANSI styling is the caller's decision (TASKS r44 §8.2): the tray, `--json`, a pipe and
/// `NO_COLOR` are always [`Style::plain`]. The rendering below stays a pure function.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub color: bool,
}

impl Style {
    /// Pipes, files, `--json`, `NO_COLOR`, the tray.
    #[must_use]
    pub const fn plain() -> Self {
        Self { color: false }
    }

    /// An interactive terminal whose caller has already honoured `NO_COLOR`.
    #[must_use]
    pub const fn color() -> Self {
        Self { color: true }
    }
}

/// The three inks (TASKS r46 T26): the current state in ONE accent, danger for the two
/// states that need attention, and dim for numbers. Colouring each tier differently was too
/// busy; the tier is already named in words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ink {
    /// The current state: the tier, the selected menu cell, the firmware switch when on.
    Accent,
    /// Hot or unreachable -- nothing else.
    Danger,
    /// Numbers, so the accent stays the thing the eye lands on.
    Dim,
}

impl Ink {
    fn code(self) -> &'static str {
        match self {
            // Bright cyan + bold (TASKS r46, brightened in r47 T28).
            Ink::Accent => "96;1",
            // Bright red + bold, the only two states that need attention (r47 T28).
            Ink::Danger => "91;1",
            Ink::Dim => "2",
        }
    }

    fn paint(self, text: &str) -> String {
        if text.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m{text}\x1b[0m", self.code())
        }
    }
}

/// Wide (CJK/full-width) characters take two cells; everything else one. Deliberately a
/// small approximate table: it only aligns the main line, and a width crate is out of scope.
#[must_use]
pub fn display_width(text: &str) -> usize {
    text.chars().map(|c| if is_wide(c) { 2 } else { 1 }).sum()
}

fn is_wide(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD)
}

/// Remove SGR escapes (`\x1b[…m`). The tests use it to promise that styling adds no words
/// (`strip_ansi(styled) == plain`); a caller may also want the bare text.
#[must_use]
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        // Only SGR is produced here; anything else after ESC is dropped with it.
        if chars.next() != Some('[') {
            continue;
        }
        for c in chars.by_ref() {
            if c == 'm' {
                break;
            }
        }
    }
    out
}

impl View {
    /// The power-limit range the tier can be set to, `3 .. 17 W` (TASKS r48 T31).
    ///
    /// This is the ADJUSTABLE range, not the draw: `3 W` is the lowest settable cap
    /// (`PowerLimits::MIN_WATTS`), and an idle machine is free to read 1.6 W. `None` when
    /// no tier owns the machine (firmware, manual fan, unreachable, invalid tier file).
    #[must_use]
    pub fn power_band(&self) -> Option<(u8, u8)> {
        if !self.reachable || self.manual || self.control.name() != Some("sv") {
            return None;
        }
        if self.tier.source == PolicySource::Invalid {
            return None;
        }
        // The head says `省电(电池)` on battery and `自动 → <effective>` for auto; the band
        // follows the same choice so the two never disagree.
        let tier = if self.on_ac == Some(false) {
            sv_core::Spp::PowerSaver
        } else if self.tier.name() == Some("auto") {
            let name = if self.effective_tier.is_empty() {
                "balanced"
            } else {
                self.effective_tier.as_str()
            };
            sv_core::Spp::parse(name).ok()?
        } else {
            sv_core::Spp::parse(self.tier.name()?).ok()?
        };
        Some((sv_core::PowerLimits::MIN_WATTS, tier.pl_envelope_w()))
    }
}

/// `sv overview`'s payload (TASKS r55): the `状态:` row and the three reading rows,
/// un-indented. The CLI adds the indent (or the JSON envelope).
#[must_use]
pub fn overview(view: &View, t: &Text) -> (String, Vec<String>) {
    (status_row(view, t, Style::plain()), reading_rows(view, t))
}

/// The four lines `sv overview` prints: the three readings and the `状态:` row, two-space
/// indent, no title, no menu, no decorative blank lines.
#[must_use]
pub fn overview_lines(view: &View, t: &Text, style: Style) -> Vec<String> {
    let mut lines = vec![format!("  {}", status_row(view, t, style))];
    lines.extend(
        reading_rows(view, t)
            .into_iter()
            .map(|row| format!("  {row}")),
    );
    lines
}

/// The details page's six rows (TASKS r58): the three readings, the temperature detail, the
/// limits/PPD row, and the record/executor row. Always six; an unreachable executor shows
/// `-` in each.
#[must_use]
pub fn details_page_rows(view: &View, t: &Text) -> Vec<String> {
    let mut rows = reading_rows(view, t);
    rows.push(view.temps_row(t));
    rows.push(view.limits_row(t));
    rows.push(view.record_row(t));
    rows
}

/// The details page's key row: `[D] 返回` under `[1]`, `[Q] 退出` under `[2]` -- the same
/// row shape as the menu page (TASKS r58).
#[must_use]
pub fn details_menu_row(t: &Text) -> String {
    let widths = tier_columns(t);
    let back = format!("[D] {}", t.back_word);
    let quit = format!("[Q] {}", t.quit_short);
    let mut row = String::from("  ");
    row.push_str(&back);
    row.push_str(&" ".repeat(widths[0].saturating_sub(display_width(&back))));
    row.push_str(&quit);
    row.trim_end().to_owned()
}

/// The four tier columns' widths (the marker slot included; the last has no trailing gap).
fn tier_columns(t: &Text) -> [usize; 4] {
    const GAP: usize = 2;
    let mut widths = [0usize; 4];
    for (index, label) in t.tier_labels.iter().enumerate() {
        widths[index] = display_width(&format!("[{}] {label}", index + 1)) + 2 + GAP;
    }
    widths[3] = widths[3].saturating_sub(GAP);
    widths
}

/// Why the tier is inert, or `None` when `sv` owns the machine and a tier takes effect
/// (TASKS r51 T37). The menu labels and the `1`-`4` keys both ask this, so they cannot
/// disagree -- and neither can `sv tier` (which always writes).
#[must_use]
pub fn tier_inert(view: &View, t: &Text) -> Option<&'static str> {
    if view.control.name() == Some("sv") {
        return None;
    }
    Some(if view.control.source == PolicySource::Invalid {
        t.tier_inert_invalid
    } else {
        t.tier_inert
    })
}

/// The two menu rows, generated from the same `tier_labels` the tray's radio uses (TASKS r44
/// §7: no second copy of `1 自动` / `2 省电` anywhere).
///
/// TASKS r45 T24 / r46 T26: both rows carry the same two-space indent as the main line and
/// the detail rows, and the current tier gets ` ●` in a two-cell slot of its own -- so a
/// monochrome terminal (`NO_COLOR=1`, `TERM=dumb`) still shows the selection. The slot is
/// reserved for every cell, whether or not it holds the mark, so the grid never moves.
#[must_use]
pub fn menu_lines(view: &View, t: &Text, style: Style) -> Vec<String> {
    // TASKS r51 T37: only a machine that `sv` actually controls has a "current" tier. Under
    // firmware (or an unreadable mode file) all four cells are dim and unmarked, exactly
    // like the tray's disabled radio.
    let inert = tier_inert(view, t);
    let current = if inert.is_none() {
        view.tier.name().map(tier_index)
    } else {
        None
    };

    // One cell per tier: `[n] label` plus a two-cell marker slot (` ●` or two spaces).
    let cells: Vec<(String, &str)> = t
        .tier_labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let marker = if current == Some(index) { " ●" } else { "  " };
            (format!("[{}] {label}", index + 1), marker)
        })
        .collect();

    let mut widths = tier_columns(t);
    let first = {
        let mut line = String::from("  ");
        for (index, (cell, marker)) in cells.iter().enumerate() {
            let used = display_width(cell) + display_width(marker);
            let pad = " ".repeat(widths[index].saturating_sub(used));
            let selected = current == Some(index);
            // Paint the label and the mark only: the padding stays plain, so the trailing
            // spaces can be trimmed and `strip_ansi` equals the uncoloured line.
            if style.color && selected {
                line.push_str(&Ink::Accent.paint(cell));
                line.push_str(&Ink::Accent.paint(marker));
            } else if style.color && inert.is_some() {
                line.push_str(&Ink::Dim.paint(cell));
                line.push_str(marker);
            } else {
                line.push_str(cell);
                line.push_str(marker);
            }
            line.push_str(&pad);
        }
        line.trim_end().to_owned()
    };

    let firmware_state = if view.control.name() == Some("system") {
        t.on_word
    } else {
        t.off_word
    };
    let firmware = format!("[F] {}{}({firmware_state})", t.menu_firmware, t.paren_gap);
    let details = format!("[D] {}", t.details);
    let quit = format!("[Q] {}", t.quit_short);
    let firmware_width = display_width(&firmware);
    // `[F]` spans columns 2-3: widen column 2 if it would run into `[Q]`.
    if widths[0] + widths[1] < firmware_width + 2 {
        widths[1] += firmware_width + 2 - (widths[0] + widths[1]);
    }
    let firmware = if style.color && view.control.name() == Some("system") {
        Ink::Accent.paint(&firmware)
    } else {
        firmware
    };

    // TASKS r58 §19.3: `[D]` under `[1]`, `[F]` under `[2]`, and `[Q]`'s RIGHT edge on the
    // first row's right edge. If `[F]` is too long, `[Q]` shifts right (one space minimum)
    // rather than sticking to it.
    let mut second = String::from("  ");
    second.push_str(&details);
    second.push_str(&" ".repeat(widths[0].saturating_sub(display_width(&details))));
    second.push_str(&firmware);
    // The first row's width, computed WITHOUT the escapes: the last cell's two-space
    // marker is trimmed, so the row ends after the label.
    let total = 2 + widths[0] + widths[1] + widths[2] + display_width(&cells[3].0);
    // `second` may already carry escapes (the painted firmware), so use the known pieces.
    let used = 2 + widths[0] + firmware_width;
    let gap = total
        .saturating_sub(used)
        .saturating_sub(display_width(&quit))
        .max(1);
    second.push_str(&" ".repeat(gap));
    second.push_str(&quit);

    vec![first, second.trim_end().to_owned()]
}

/// The hint printed for a key the menu does not know; it is a line of its own, not an exit.
#[must_use]
pub fn bad_choice(key: &str, t: &Text) -> String {
    format!("{} {key:?} · 1-4 / f / d / q", t.bad_choice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sv_core::{classify_control, classify_tier, PolicyRead};

    /// A reachable, healthy auto/balanced view; the tests below turn one field at a time.
    fn view_at(reachable: bool) -> View {
        View {
            reachable,
            claim: "auto:quiet".to_owned(),
            effective_tier: "balanced".to_owned(),
            t_max: Some(27.0),
            power_w: Some(3.0),
            on_ac: Some(true),
            tier: classify_tier(PolicyRead::Missing),
            control: classify_control(PolicyRead::Value("sv".to_owned())),
            limits: Some((17, 17)),
            pl_mode: Some("envelope".to_owned()),
            spp: Some("balanced".to_owned()),
            exec_mode: "live".to_owned(),
            ..View::default()
        }
    }

    fn rows(view: &View) -> Vec<String> {
        details_rows(view, &text())
    }

    fn tip(view: &View) -> String {
        tooltip_line(view, &text())
    }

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
    fn the_detail_rows_say_what_they_are() {
        assert_eq!(EN.details, "Details");
        assert_eq!(ZH.details, "详情");
        assert_eq!(EN.skin, "skin");
        assert_eq!(ZH.skin, "皮肤");
    }

    /// TASKS r59: the tooltip is the SAME plain sentence the terminal row shows, hot tail
    /// included; it can never carry ANSI.
    #[test]
    fn the_tooltip_is_the_status_sentence() {
        let t = text();
        let tip = |view: &View| tooltip_line(view, &t);

        let auto = tip(&view_at(true));
        assert_eq!(auto, view_at(true).status_text(&t));
        assert!(!auto.contains('\x1b'), "{auto:?}");

        for view in [
            View {
                reachable: false,
                ..view_at(true)
            },
            View {
                control: classify_control(PolicyRead::Value("system".to_owned())),
                ..view_at(true)
            },
            View {
                manual: true,
                claim: "override:45".to_owned(),
                ..view_at(true)
            },
            View {
                tier: classify_tier(PolicyRead::Value("performance".to_owned())),
                effective_tier: "performance".to_owned(),
                ..view_at(true)
            },
            View {
                on_ac: Some(false),
                ..view_at(true)
            },
            View {
                t_max: Some(44.0),
                ..view_at(true)
            },
        ] {
            assert_eq!(
                strip_ansi(&status_row(&view, &t, Style::color())),
                tip(&view)
            );
            assert!(!tip(&view).contains('\x1b'));
        }
        assert_eq!(
            tip(&View {
                reachable: false,
                ..view_at(true)
            }),
            t.executor_silent()
        );
        assert!(tip(&View {
            t_max: Some(44.0),
            ..view_at(true)
        })
        .ends_with(t.overheated()));
    }

    /// TASKS r54: exactly four rows -- power (with the range), hottest temperature, fan,
    /// and the one-line state.
    #[test]
    fn the_details_rows_are_four_and_in_user_words() {
        let t = text();
        let view = View {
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
        };
        let details = rows(&view);
        assert_eq!(details.len(), 4, "{details:?}");
        assert_eq!(
            details[0],
            format!("{}{}3.0 W (3-17 W)", t.power_label, t.colon)
        );
        assert_eq!(
            details[1],
            format!("{}{}27 °C", t.temp_label, t.colon),
            "the hottest sensor, one number"
        );
        assert_eq!(
            details[2],
            format!("{}{}{}({})", t.fan_label, t.colon, t.fan_ec, t.quiet)
        );
        assert_eq!(
            details[3],
            format!("{}{}{}", t.status_label, t.colon, t.idle_hold)
        );

        // No technical words or removed diagnostics leak into the four rows.
        let flat = details.join("\n");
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
        ] {
            assert!(
                !flat.contains(gone),
                "{gone} must not be in the details: {flat}"
            );
        }

        // An unreachable executor keeps the four rows with `-`.
        let dead = View {
            reachable: false,
            ..view_at(true)
        };
        assert_eq!(
            rows(&dead),
            vec![
                format!("{}{}-", t.power_label, t.colon),
                format!("{}{}-", t.temp_label, t.colon),
                format!("{}{}-", t.fan_label, t.colon),
                format!("{}{}{}", t.status_label, t.colon, t.unreachable_prefix),
            ]
        );
    }

    /// TASKS r54: `状态:` is a one-to-one mapping of the fields we read, priority order.
    #[test]
    fn the_status_row_maps_every_state() {
        let t = text();
        let status = |view: &View| {
            let details = rows(view);
            assert_eq!(details.len(), 4, "{details:?}");
            details[3]
                .strip_prefix(&format!("{}{}", t.status_label, t.colon))
                .unwrap_or_else(|| panic!("no status row: {details:?}"))
                .to_owned()
        };
        let auto = |reason: &str, load: Option<f64>| View {
            auto_reason: Some(reason.to_owned()),
            auto_load: load,
            ..view_at(true)
        };

        assert_eq!(
            status(&View {
                reachable: false,
                ..view_at(true)
            }),
            t.unreachable_prefix
        );
        assert_eq!(
            status(&View {
                control: classify_control(PolicyRead::Value("s v".to_owned())),
                ..view_at(true)
            }),
            t.mode_invalid
        );
        assert_eq!(
            status(&View {
                control: classify_control(PolicyRead::Value("system".to_owned())),
                ..view_at(true)
            }),
            t.firmware_sleep
        );
        assert_eq!(
            status(&View {
                manual: true,
                claim: "override:45".to_owned(),
                ..view_at(true)
            }),
            t.manual_fan_inert
        );
        assert_eq!(
            status(&View {
                tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
                ..view_at(true)
            }),
            t.tier_invalid
        );
        assert_eq!(
            status(&View {
                on_ac: Some(false),
                ..view_at(true)
            }),
            t.battery_saver
        );
        assert_eq!(
            status(&View {
                tier: classify_tier(PolicyRead::Value("balanced".to_owned())),
                ..view_at(true)
            }),
            t.manual_paused
        );
        // The governor's own pending states carry the measured load.
        assert_eq!(
            status(&auto("load (entry pending)", Some(13.2))),
            format!("{} 13.2 W{}{}", t.load_label, t.comma, t.load_up)
        );
        assert_eq!(
            status(&auto("idle (exit pending)", Some(6.4))),
            format!("{} 6.4 W{}{}", t.load_label, t.comma, t.load_down)
        );
        assert_eq!(
            status(&auto("load", Some(13.2))),
            format!("{} 13.2 W{}{}", t.load_label, t.comma, t.load_hold)
        );
        assert_eq!(status(&auto("idle", Some(1.2))), t.idle_hold);
        assert_eq!(status(&auto("hold (no power)", None)), t.no_power_hold);
        assert_eq!(
            status(&auto("hold (sensor lost)", None)),
            t.sensor_lost_hold
        );
        assert_eq!(status(&auto("something else", None)), t.waiting);
        // A missing load is written `-`, never a guess.
        assert!(
            status(&auto("load (entry pending)", None)).contains("- W"),
            "{}",
            status(&auto("load (entry pending)", None))
        );
    }

    /// r43.4 T14: a missing/stale/invalid fan-source record is `未知`, never "the EC curve".
    #[test]
    fn an_unknown_fan_source_is_not_called_the_ec_curve() {
        let t = text();
        let flat = |view: &View| rows(view).join("\n");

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
            let text = flat(&view);
            assert!(
                text.contains(&format!("45 % · {}", t.unknown)),
                "unknown must be named: {text}"
            );
            assert!(!text.contains(t.fan_ec), "{text}");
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
            let text = flat(&view);
            assert!(text.contains(&format!("45 % · {word}")), "{text}");
        }
    }

    /// r43 §8.3: a stale auto record is named in the header and in the hint row, never shown
    /// as a current tier; a missing record is not an error.
    #[test]
    fn a_stale_auto_record_is_named_not_shown_as_current() {
        let t = text();
        let stale = View {
            auto_source: Some(PolicySource::Invalid),
            auto_error: Some("auto-tier file invalid: stale (90s old)".to_owned()),
            ..view_at(true)
        };
        // TASKS r58: a stale record is named in the `记录` row, not in a status line.
        assert_eq!(
            stale.record_row(&t),
            format!(
                "{}  {} · {} {}",
                t.record_label, t.invalid, t.executor_label, t.normal
            )
        );
        assert!(!stale.record_row(&t).contains("stale (90s old)"));
        // A stale record has no fresh load, so the sentence says it is waiting.
        assert_eq!(stale.status_sentence(&t), t.waiting_sentence());

        let missing = View {
            auto_source: Some(PolicySource::Missing),
            ..view_at(true)
        };
        assert_eq!(
            missing.record_row(&t),
            format!("{}  - · {} {}", t.record_label, t.executor_label, t.normal)
        );
        assert_eq!(rows(&missing).len(), 4);
    }

    /// r43.4 T12: the visible text is half-width punctuation only; `·`, `→` and `●` stay.
    #[test]
    fn the_text_uses_half_width_punctuation() {
        // `，` is deliberate in the r54 state sentences (`空闲，自动保持`); the rest of the
        // copy still uses half-width punctuation.
        const BANNED: [char; 4] = ['（', '）', '：', '；'];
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
            t.record_stale,
            t.power_label,
            t.temp_label,
            t.fan_label,
            t.status_label,
            t.load_label,
            t.idle_hold,
            t.load_up,
            t.load_down,
            t.load_hold,
            t.firmware_sleep,
            t.manual_fan_inert,
            t.manual_paused,
            t.battery_saver,
            t.no_power_hold,
            t.sensor_lost_hold,
            t.waiting,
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
        let states = [
            view_at(true),
            View {
                tier: classify_tier(PolicyRead::Value("performance".to_owned())),
                effective_tier: "performance".to_owned(),
                ..view_at(true)
            },
            View {
                on_ac: Some(false),
                ..view_at(true)
            },
            View {
                control: classify_control(PolicyRead::Value("system".to_owned())),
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
                tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
                ..view_at(true)
            },
        ];
        for state in states {
            check(&state.status_sentence(&t));
            check(&tip(&state));
            for row in rows(&state) {
                check(&row);
            }
        }
    }

    /// TASKS r57 §18: one complete sentence per state, priority order.
    #[test]
    fn the_status_sentence_table() {
        let t = text_for("zh_CN.UTF-8");
        let sentence = |view: &View| {
            let rows = details_rows_terminal(view, &t);
            assert_eq!(rows.len(), 4, "{rows:?}");
            rows[0].clone()
        };
        let auto = |reason: &str, load: Option<f64>| View {
            auto_reason: Some(reason.to_owned()),
            auto_load: load,
            ..view_at(true)
        };

        assert_eq!(
            sentence(&View {
                reachable: false,
                ..view_at(true)
            }),
            "执行器没有响应"
        );
        assert_eq!(
            sentence(&View {
                control: classify_control(PolicyRead::Value("s v".to_owned())),
                ..view_at(true)
            }),
            "mode 文件无效，需要重新设置"
        );
        assert_eq!(
            sentence(&View {
                control: classify_control(PolicyRead::Value("system".to_owned())),
                ..view_at(true)
            }),
            "由固件管理，sv 已休眠"
        );
        assert_eq!(
            sentence(&View {
                manual: true,
                claim: "override:45".to_owned(),
                ..view_at(true)
            }),
            "风扇手动钉在 45 %，档位暂不生效"
        );
        assert_eq!(
            sentence(&View {
                tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
                ..view_at(true)
            }),
            "档位文件无效，需要重新选一档"
        );
        assert_eq!(
            sentence(&View {
                on_ac: Some(false),
                ..view_at(true)
            }),
            "电池供电，自动保持省电档"
        );
        assert_eq!(
            sentence(&View {
                tier: classify_tier(PolicyRead::Value("power-saver".to_owned())),
                effective_tier: "power-saver".to_owned(),
                ..view_at(true)
            }),
            "手动选了省电档，自动调度已暂停"
        );
        assert_eq!(
            sentence(&auto("load (entry pending)", Some(13.2))),
            "负载 13.2 W 已够高，即将升到性能档"
        );
        assert_eq!(
            sentence(&View {
                effective_tier: "performance".to_owned(),
                ..auto("idle (exit pending)", Some(6.4))
            }),
            "负载 6.4 W 已够低，即将回到平衡档"
        );
        assert_eq!(
            sentence(&auto("load", Some(13.2))),
            "自动保持平衡档，负载 13.2 W"
        );
        assert_eq!(
            sentence(&auto("idle", Some(1.2))),
            "自动保持平衡档，现在空闲"
        );
        assert_eq!(
            sentence(&auto("hold (no power)", None)),
            "没有功率读数，先保持平衡档"
        );
        assert_eq!(
            sentence(&auto("hold (sensor lost)", None)),
            "温度传感器失联，先保持平衡档"
        );
        assert_eq!(
            sentence(&auto("something else", None)),
            "正在读取状态，请稍等"
        );
        // A missing load is written `-`, never a guess.
        assert_eq!(
            sentence(&auto("load (entry pending)", None)),
            "负载 - W 已够高，即将升到性能档"
        );

        // Overheating appends the red tail; it is part of the plain sentence too.
        let hot = View {
            t_max: Some(44.0),
            ..auto("idle", Some(1.2))
        };
        assert_eq!(sentence(&hot), "自动保持平衡档，现在空闲，注意过热");
        assert_eq!(sentence(&hot).matches(t.hot_word).count(), 1);
    }

    /// §8.3: styling adds no words. `strip_ansi(styled)` is the plain row, byte for byte.
    #[test]
    fn styling_only_adds_escape_codes() {
        let t = text();
        for view in [
            view_at(true),
            View {
                t_max: Some(44.0),
                ..view_at(true)
            },
            View {
                reachable: false,
                ..view_at(true)
            },
        ] {
            let plain = status_row(&view, &t, Style::plain());
            let styled = status_row(&view, &t, Style::color());
            assert_eq!(strip_ansi(&styled), plain);
            if !view.reachable || view.hot() {
                assert!(
                    styled.contains("\x1b[91;1m"),
                    "danger ink missing: {styled:?}"
                );
            }
        }
        // The plain form never emits an escape byte.
        for row in details_rows_terminal(&view_at(true), &t) {
            assert!(!row.contains('\x1b'));
        }
    }

    /// TASKS r57: `sv overview` = the status sentence and the three readings, in that order.
    #[test]
    fn overview_is_the_status_sentence_plus_the_readings() {
        let t = text();
        let view = view_at(true);
        let (line, details) = overview(&view, &t);
        assert_eq!(line, status_row(&view, &t, Style::plain()));
        assert_eq!(details, reading_rows(&view, &t));
        assert_eq!(details.len(), 3);
        let lines = overview_lines(&view, &t, Style::plain());
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(lines[0], format!("  {line}"));
        for line in &lines[1..] {
            assert!(!line.contains(':'), "no colons in the readings: {line:?}");
        }
        // Unreachable keeps the four-line shape.
        let dead = View {
            reachable: false,
            ..view_at(true)
        };
        let lines = overview_lines(&dead, &t, Style::plain());
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(lines[0], format!("  {}", t.executor_silent()));
        assert!(lines[1].ends_with(" -"), "{lines:?}");
    }

    /// §8.1: the menu is generated from `tier_labels` (the tray radio's own copy) plus the
    /// firmware state; the labels change with the language, the shape does not.
    #[test]
    fn the_menu_is_generated_from_the_shared_tier_labels() {
        let zh = text_for("zh_CN.UTF-8");
        let view = view_at(true);
        let lines = menu_lines(&view, &zh, Style::plain());
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            format!(
                "  [1] {} ●  [2] {}    [3] {}    [4] {}",
                zh.tier_labels[0], zh.tier_labels[1], zh.tier_labels[2], zh.tier_labels[3]
            )
        );
        assert!(
            lines[1].contains(&format!(
                "[F] {}{}({})",
                zh.menu_firmware, zh.paren_gap, zh.off_word
            )),
            "{:?}",
            lines[1]
        );
        assert!(lines[1].contains(&format!("[D] {}", zh.details)));
        assert!(lines[1].ends_with(&format!("[Q] {}", zh.quit_short)));

        let firmware = View {
            control: classify_control(PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        assert!(
            menu_lines(&firmware, &zh, Style::plain())[1].contains(&format!("({})", zh.on_word)),
            "{:?}",
            menu_lines(&firmware, &zh, Style::plain())
        );

        // English follows the same template, and an unknown key gets a hint, not an exit.
        let en = text_for("en_US.UTF-8");
        let lines = menu_lines(&view, &en, Style::plain());
        assert!(lines[0].starts_with(&format!("  [1] {}", en.tier_labels[0])));
        assert!(
            lines[1].starts_with("  [D] Details")
                && lines[1].contains("[F] Firmware control (off)"),
            "{:?}",
            lines[1]
        );
        assert!(bad_choice("x", &en).contains("unknown key"));
        assert!(bad_choice("x", &zh).contains("未知键"));
    }

    /// TASKS r45 T24 / r46 T26: the menu lines are indented like the rest of the page, and
    /// the current tier is marked with ` ●` in a reserved two-cell slot -- visible without
    /// any colour.
    #[test]
    fn the_menu_indents_and_marks_the_current_tier_without_colour() {
        let t = text_for("zh_CN.UTF-8");
        for (tier, marked) in [
            ("auto", 0),
            ("power-saver", 1),
            ("balanced", 2),
            ("performance", 3),
        ] {
            let view = View {
                tier: classify_tier(PolicyRead::Value(tier.to_owned())),
                effective_tier: "balanced".to_owned(),
                ..view_at(true)
            };
            let lines = menu_lines(&view, &t, Style::plain());
            for line in &lines {
                assert!(line.starts_with("  "), "not indented: {line:?}");
            }
            // Exactly one marker, in the selected cell's reserved slot.
            assert_eq!(lines[0].matches('●').count(), 1, "{tier}: {:?}", lines[0]);
            let marked_cell = format!("{} ●", t.tier_labels[marked]);
            assert!(lines[0].contains(&marked_cell), "{tier}: {:?}", lines[0]);
            // The `[n]` cells advance by identical widths, marker or not (no jitter).
            let columns: Vec<usize> = (1..=4)
                .map(|n| {
                    let needle = format!("[{n}]");
                    let at = lines[0].find(&needle).unwrap();
                    display_width(&lines[0][..at])
                })
                .collect();
            let steps: Vec<usize> = columns.windows(2).map(|pair| pair[1] - pair[0]).collect();
            assert!(
                steps.windows(2).all(|pair| pair[0] == pair[1]),
                "{tier}: {columns:?} in {:?}",
                lines[0]
            );
        }

        // No recorded tier (invalid file): no selection, every slot blank.
        let unknown = View {
            tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
            ..view_at(true)
        };
        assert!(!menu_lines(&unknown, &t, Style::plain())[0].contains('●'));

        // Styling still only adds escapes, including around the marker.
        let view = view_at(true);
        assert_eq!(
            menu_lines(&view, &t, Style::color())
                .iter()
                .map(|line| strip_ansi(line))
                .collect::<Vec<_>>(),
            menu_lines(&view, &t, Style::plain())
        );
        assert!(menu_lines(&view, &t, Style::color())[0].contains("\x1b["));
    }

    /// TASKS r46 T26: one accent (current state), one danger (hot/unreachable), dim numbers.
    /// The tier's NAME carries which tier it is; colour no longer does.
    #[test]
    fn only_the_accent_danger_and_dim_sgr_codes_are_used() {
        let t = text_for("zh_CN.UTF-8");
        let codes = |text: &str| {
            let mut found = Vec::new();
            let mut rest = text;
            while let Some(at) = rest.find("\x1b[") {
                let tail = &rest[at + 2..];
                if let Some(end) = tail.find('m') {
                    let code = &tail[..end];
                    if code != "0" {
                        found.push(code.to_owned());
                    }
                }
                rest = &rest[at + 2..];
            }
            found
        };
        for (name, view) in [
            ("auto", view_at(true)),
            (
                "saver",
                View {
                    tier: classify_tier(PolicyRead::Value("power-saver".to_owned())),
                    effective_tier: "power-saver".to_owned(),
                    ..view_at(true)
                },
            ),
            (
                "performance",
                View {
                    tier: classify_tier(PolicyRead::Value("performance".to_owned())),
                    effective_tier: "performance".to_owned(),
                    ..view_at(true)
                },
            ),
            (
                "firmware",
                View {
                    control: classify_control(PolicyRead::Value("system".to_owned())),
                    ..view_at(true)
                },
            ),
            (
                "manual",
                View {
                    manual: true,
                    claim: "override:45".to_owned(),
                    ..view_at(true)
                },
            ),
            (
                "hot",
                View {
                    t_max: Some(44.0),
                    ..view_at(true)
                },
            ),
            (
                "dead",
                View {
                    reachable: false,
                    ..view_at(true)
                },
            ),
        ] {
            let line = status_row(&view, &t, Style::color());
            let menu = menu_lines(&view, &t, Style::color()).join("\n");
            let found = codes(&line);
            for code in &found {
                assert!(
                    ["96;1", "91;1", "2"].contains(&code.as_str()),
                    "{name}: unexpected SGR {code:?} in {line:?}"
                );
            }
            // Only hot/dead paint the status row, and they use danger.
            let danger = matches!(name, "hot" | "dead");
            if danger {
                assert!(
                    found.iter().any(|code| code == "91;1"),
                    "{name}: danger missing in {line:?}"
                );
            } else {
                assert!(found.is_empty(), "{name}: unexpected colour in {line:?}");
            }
            for code in codes(&menu) {
                assert!(
                    ["96;1", "91;1", "2"].contains(&code.as_str()),
                    "{name}: unexpected menu SGR {code:?}"
                );
            }
        }
    }

    /// TASKS r54: the tier's settable range rides on the details' power row.
    #[test]
    fn the_power_row_carries_the_tiers_range() {
        let t = text_for("zh_CN.UTF-8");
        let power = |view: &View| rows(view)[0].clone();

        for (tier, range) in [
            ("power-saver", "3-10"),
            ("balanced", "3-17"),
            ("performance", "3-20"),
        ] {
            let view = View {
                tier: classify_tier(PolicyRead::Value(tier.to_owned())),
                effective_tier: tier.to_owned(),
                ..view_at(true)
            };
            assert!(
                power(&view).contains(&format!("3.0 W ({range} W)")),
                "{tier}: {:?}",
                power(&view)
            );
        }

        // `auto` follows the effective tier.
        let auto_perf = View {
            effective_tier: "performance".to_owned(),
            ..view_at(true)
        };
        assert!(
            power(&auto_perf).contains("(3-20 W)"),
            "{:?}",
            power(&auto_perf)
        );

        // Battery is `省电(电池)` in the head, so the band is the saver's.
        let battery = View {
            on_ac: Some(false),
            effective_tier: "balanced".to_owned(),
            ..view_at(true)
        };
        assert!(
            power(&battery).contains("(3-10 W)"),
            "{:?}",
            power(&battery)
        );

        // No tier owns the machine -> no band (and no reading when unreachable).
        for (name, view) in [
            (
                "firmware",
                View {
                    control: classify_control(PolicyRead::Value("system".to_owned())),
                    ..view_at(true)
                },
            ),
            (
                "manual",
                View {
                    manual: true,
                    claim: "override:45".to_owned(),
                    ..view_at(true)
                },
            ),
            (
                "invalid tier",
                View {
                    tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
                    ..view_at(true)
                },
            ),
        ] {
            assert!(
                !power(&view).contains("(3-"),
                "{name} must not carry a band: {:?}",
                power(&view)
            );
        }
        let dead = View {
            reachable: false,
            ..view_at(true)
        };
        assert_eq!(power(&dead), format!("{}{}-", t.power_label, t.colon));

        // `sv overview` carries the same row (the JSON `details`).
        assert!(overview(&view_at(true), &t).1[0].contains("(3-17 W)"));
    }

    /// TASKS r51/r54/r57: firmware keeps the readings, has no tier marker, and its status
    /// sentence says `由固件管理，sv 已休眠`.
    #[test]
    fn the_firmware_view_keeps_the_readings_and_disables_the_tier() {
        let t = text_for("zh_CN.UTF-8");
        let view = View {
            control: classify_control(PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        assert_eq!(view.status_sentence(&t), "由固件管理，sv 已休眠");
        let rows = details_rows_terminal(&view, &t);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], "由固件管理，sv 已休眠");
        assert_eq!(rows[1], "功率  3.0 W");
        assert_eq!(rows[2], "温度  27 °C");
        assert_eq!(view.power_band(), None);
        assert_eq!(tier_inert(&view, &t), Some(t.tier_inert));

        let plain = menu_lines(&view, &t, Style::plain());
        assert!(!plain[0].contains('●'), "no current tier: {:?}", plain[0]);
        assert!(!plain[1].contains(t.tier_inert), "{:?}", plain[1]);

        // Colour: the four cells are dim, and still unmarked.
        let coloured = menu_lines(&view, &t, Style::color());
        assert!(!coloured[0].contains('●'), "{:?}", coloured[0]);
        assert_eq!(
            coloured[0].matches("\x1b[2m").count(),
            4,
            "{:?}",
            coloured[0]
        );
        assert_eq!(
            coloured
                .iter()
                .map(|line| strip_ansi(line))
                .collect::<Vec<_>>(),
            plain
        );
    }

    /// An unreadable mode file has its own wording, and is inert too.
    #[test]
    fn an_invalid_mode_file_is_its_own_inert_reason() {
        let t = text_for("zh_CN.UTF-8");
        let view = View {
            control: classify_control(PolicyRead::Value("s v".to_owned())),
            ..view_at(true)
        };
        assert_eq!(tier_inert(&view, &t), Some(t.tier_inert_invalid));
        assert!(!menu_lines(&view, &t, Style::plain())[1].contains(t.tier_inert_invalid));
        assert_eq!(view.status_sentence(&t), "mode 文件无效，需要重新设置");
    }

    /// An invalid tier file names the EFFECTIVE tier (`平衡(档位文件无效)`), not `无效`.
    #[test]
    fn an_invalid_tier_names_the_effective_tier() {
        let t = text_for("zh_CN.UTF-8");
        let view = View {
            tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
            ..view_at(true)
        };
        assert_eq!(view.status_sentence(&t), "档位文件无效，需要重新选一档");
    }

    /// TASKS r51: the title is dim in a terminal; the plain form is unchanged.
    #[test]
    fn the_title_is_dim_only_when_coloured() {
        let plain = title_text("2.0.0", Style::plain());
        assert_eq!(plain, title_line("2.0.0"));
        let coloured = title_text("2.0.0", Style::color());
        assert!(coloured.starts_with("\x1b[2m"), "{coloured:?}");
        assert_eq!(strip_ansi(&coloured), plain);
    }

    /// TASKS r57: the menu's second row is `[D] [F] [Q]` -- `[D]` sits under `[1]`,
    /// `[F]` under `[2]`, and `[Q]` follows the firmware entry.
    #[test]
    fn the_menu_rows_are_ordered_and_aligned() {
        for lang in ["zh_CN.UTF-8", "en_US.UTF-8"] {
            let t = text_for(lang);
            let lines = menu_lines(&view_at(true), &t, Style::plain());
            let column = |line: &str, needle: &str| {
                let at = line
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle} missing in {line:?}"));
                display_width(&line[..at])
            };
            assert_eq!(
                column(&lines[0], "[1]"),
                column(&lines[1], "[D]"),
                "{lang}: [D] must sit under [1]: {lines:?}"
            );
            assert_eq!(
                column(&lines[0], "[2]"),
                column(&lines[1], "[F]"),
                "{lang}: [F] must sit under [2]: {lines:?}"
            );
            assert!(
                column(&lines[1], "[F]") < column(&lines[1], "[Q]"),
                "{lang}: the order is D, F, Q: {lines:?}"
            );
            assert_eq!(
                display_width(&lines[0]),
                display_width(&lines[1]),
                "{lang}: [Q]'s right edge must end on [4]'s: {lines:?}"
            );
            assert!(
                lines[1].ends_with(&format!("[Q] {}", t.quit_short)),
                "{lang}: {:?}",
                lines[1]
            );
        }
    }

    /// TASKS r58: the details page is localized (no English block), fixed at six rows.
    #[test]
    fn the_details_page_is_localized() {
        let zh = text_for("zh_CN.UTF-8");
        let rows = details_page_rows(&view_at(true), &zh);
        assert_eq!(rows.len(), 6, "{rows:?}");
        let page = rows.join("\n");
        for english in ["executor", "fan src", "ppd", "PL", "live", "shadow", "file"] {
            assert!(!page.contains(english), "{english} leaked into {page:?}");
        }
        assert!(rows[3].starts_with(&format!("{}  ", zh.skin)), "{rows:?}");
        assert!(rows[4].contains(zh.limit_label), "{rows:?}");
        assert!(rows[5].contains(zh.executor_label), "{rows:?}");

        let en = text_for("en_US.UTF-8");
        let rows = details_page_rows(&view_at(true), &en);
        let page = rows.join("\n");
        for word in [
            "Power",
            "Temp",
            "Fan",
            "skin",
            "Limit",
            "System profile",
            "Record",
            "Executor",
            "normal",
        ] {
            assert!(page.contains(word), "{word} missing in {page:?}");
        }
    }

    /// The title names the product and the version; the tray's tooltip is untouched.
    #[test]
    fn the_title_is_the_product_plus_the_version() {
        assert_eq!(title_line("2.0.0"), "SV Power Utility · 2.0.0");
        assert_eq!(PROMPT, "> ");
    }
}
