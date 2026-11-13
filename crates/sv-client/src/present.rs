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
    pub hold: &'static str,
    pub manual_first: &'static str,
    pub no_power: &'static str,
    pub sensor_lost: &'static str,
    pub record_stale: &'static str,
    /// Labels; the separator printed after a label lives in `colon` (`: `).
    pub temp_label: &'static str,
    pub fan_label: &'static str,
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
    /// `由固件管理` / `Firmware control`: the menu's `[f]` row.
    pub menu_firmware: &'static str,
    /// `档位` / `Tier`: the terminal main line's label (TASKS r51, only when a tier is in
    /// effect -- firmware/manual have no tier to name).
    pub current_tier: &'static str,
    /// Empty in Chinese (`由固件管理(现在是 关)`), a space in English (`control (now off)`).
    pub paren_gap: &'static str,
    pub on_word: &'static str,
    pub off_word: &'static str,
    /// The terminal menu's `[q]`: just quit `sv`, not the tray.
    pub quit_short: &'static str,
    /// The one-line hint for a key the menu does not know.
    pub bad_choice: &'static str,
    /// `数据` / `Data`: the details page's snapshot-age label (TASKS r50 T35).
    pub data_label: &'static str,
    /// `前` / `ago`: `数据: 3 s 前`.
    pub ago: &'static str,
    /// `按 d 返回` / `d: back`: how the details page returns to the menu.
    pub details_back: &'static str,
    /// `由固件管理时不生效` / `takes no effect under firmware` (TASKS r51).
    pub tier_inert: &'static str,
    /// `mode 文件无效时不生效` / `takes no effect while the mode file is invalid`.
    pub tier_inert_invalid: &'static str,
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
    menu_firmware: "Firmware control",
    current_tier: "Tier",
    paren_gap: " ",
    on_word: "on",
    off_word: "off",
    quit_short: "Quit",
    bad_choice: "unknown key",
    data_label: "Data",
    ago: "ago",
    details_back: "d: back",
    tier_inert: "takes no effect under firmware",
    tier_inert_invalid: "takes no effect while the mode file is invalid",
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
    current_tier: "档位",
    paren_gap: "",
    on_word: "开",
    off_word: "关",
    quit_short: "退出",
    bad_choice: "未知键",
    data_label: "数据",
    ago: "前",
    details_back: "按 d 返回",
    tier_inert: "由固件管理时不生效",
    tier_inert_invalid: "mode 文件无效时不生效",
};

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
    /// How old the published record is (its own `boottime`), for `记录: file(3 s 前)`.
    pub auto_age: Option<u64>,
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

    /// The top gray row (r43.2 §13): `intent → effective · W · °C`.
    ///
    /// `●` appears ONLY for the two states that need attention (hot, unreachable), so it never
    /// doubles. The temperature is an integer here; the tooltip/details keep one decimal.
    pub fn status_line(&self, t: &Text) -> String {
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

    /// The status line: head + the readings. `W`/`°C` appear whenever the executor answered
    /// and gave a value -- firmware mode included (TASKS r51).
    pub fn status_base(&self, t: &Text) -> String {
        let mut parts = vec![self.status_head(t)];
        if self.reachable {
            if let Some(watts) = self.power_w {
                parts.push(format!("{watts:.1} W"));
            }
            if let Some(temp) = self.t_max {
                parts.push(format!("{temp:.0} °C"));
            }
        }
        parts.join(" · ")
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

    /// The auto word for a paused controller (`保持(原因)`), or `None` when it is scheduling.
    pub fn auto_paused(&self, t: &Text) -> Option<String> {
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

    /// The auto row's rule and target: `("13 W/5 s 后", 性能)`; `None` when the record has
    /// no clocks. The pause states are handled before this (they carry their own words).
    fn auto_rule(&self, t: &Text) -> Option<(String, &'static str)> {
        let reason = self.auto_reason.as_deref().unwrap_or("");
        let (perf, balanced) = (t.tier_labels[3], t.tier_labels[2]);
        if reason.starts_with("load (entry") {
            let rule = self.auto_entry_elapsed.map(|seconds| {
                format!(
                    "{} s 后",
                    sv_core::policy_state::AUTO_ENTRY_S.saturating_sub(seconds)
                )
            });
            Some((rule?, perf))
        } else if reason.starts_with("idle (exit") {
            let rule = self.auto_exit_elapsed.map(|seconds| {
                format!(
                    "{} s 后",
                    sv_core::policy_state::AUTO_EXIT_S.saturating_sub(seconds)
                )
            });
            Some((rule?, balanced))
        } else if self.effective_tier == "performance" {
            Some((
                format!(
                    "<{} W/{} s 后",
                    sv_core::policy_state::AUTO_EXIT_W,
                    sv_core::policy_state::AUTO_EXIT_S
                ),
                balanced,
            ))
        } else {
            Some((
                format!(
                    "{} W/{} s 后",
                    sv_core::policy_state::AUTO_ENTRY_W,
                    sv_core::policy_state::AUTO_ENTRY_S
                ),
                perf,
            ))
        }
    }

    /// The terminal details' auto row (TASKS r51): the rule and the next step only, because
    /// the main line already says `自动 → 平衡` -- `13 W/5 s 后 → 性能`, or `--`.
    ///
    /// The tray's submenu keeps the named form (see `AutoRow::Named`): the task freezes the
    /// tray this round, and its row has its own context.
    pub fn auto_detail(&self, t: &Text) -> String {
        if let Some(paused) = self.auto_paused(t) {
            return paused;
        }
        match self.auto_rule(t) {
            Some((rule, target)) => format!("{rule} → {target}"),
            None => "--".to_owned(),
        }
    }

    /// The r50 form: `平衡 → 13 W/5 s 后 性能`. Used by the tray's details submenu.
    pub fn auto_detail_named(&self, t: &Text) -> String {
        if let Some(paused) = self.auto_paused(t) {
            return paused;
        }
        let effective = self.effective_label(t);
        match self.auto_rule(t) {
            Some((rule, target)) => format!("{effective} → {rule} {target}"),
            None => format!("{effective} → --"),
        }
    }

    /// At most ONE abnormal row, in words (`提示: 档位文件无效`); the raw error stays in
    /// `sv policy`/`sv status`.
    pub fn abnormal(&self, t: &Text) -> Option<String> {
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

/// How the details' auto row names its target (TASKS r51).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoRow {
    /// `平衡 → 13 W/5 s 后 性能` -- the tray's details submenu (frozen this round).
    Named,
    /// `13 W/5 s 后 → 性能` -- the terminal page, where the main line names the tier.
    Terse,
}

/// The `详情` rows: three in the normal state, plus ONE `提示: …` row for an abnormal policy
/// file. The tray wraps these as read-only menu items; the CLI prints them under the status
/// line. No separator is included -- the caller decides its own chrome.
#[must_use]
pub fn details_rows(view: &View, t: &Text) -> Vec<String> {
    details_rows_with(view, t, AutoRow::Named)
}

/// The terminal page's rows: the same three, with the tier-free auto row (TASKS r51).
#[must_use]
pub fn details_rows_terminal(view: &View, t: &Text) -> Vec<String> {
    details_rows_with(view, t, AutoRow::Terse)
}

/// The one row builder; `row` picks only the auto sentence's shape.
#[must_use]
pub fn details_rows_with(view: &View, t: &Text, row: AutoRow) -> Vec<String> {
    if !view.reachable {
        // The status line already says `● 执行器不可达`; the raw error stays in `sv status`.
        return vec![format!("{}{}{}", t.hint, t.colon, t.unreachable_prefix)];
    }
    let auto = match row {
        AutoRow::Named => view.auto_detail_named(t),
        AutoRow::Terse => view.auto_detail(t),
    };
    let mut rows = vec![
        format!("{}{}{}", t.temp_label, t.colon, view.temps_line(t)),
        format!("{}{}{}", t.fan_label, t.colon, view.fan_summary(t)),
        format!("{}{}{}", t.auto_word, t.colon, auto),
    ];
    if let Some(row) = view.abnormal(t) {
        rows.push(row);
    }
    rows
}

/// The one-line tooltip: the current tier only (`自动 → 平衡`).
#[must_use]
pub fn tooltip_line(view: &View, t: &Text) -> String {
    view.status_head(t)
}

/// Build the display view from the TWO existing reads (the same `Snapshot` + policy snapshot
/// the tray already takes). Pure: no clock, no I/O beyond what the caller passed in.
#[must_use]
pub fn view(snapshot: &Snapshot, policy: &PolicySnapshot) -> View {
    View {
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
    /// Append the tier's adjustable power-limit range to the main line, `1.6 W (3-17 W)`.
    /// CLI-only (TASKS r48 T31): the tray refreshes every 5 s, where the range adds nothing.
    pub band: bool,
}

impl Style {
    /// Pipes, files, `--json`, `NO_COLOR`, the tray.
    #[must_use]
    pub const fn plain() -> Self {
        Self {
            color: false,
            band: false,
        }
    }

    /// An interactive terminal whose caller has already honoured `NO_COLOR`.
    #[must_use]
    pub const fn color() -> Self {
        Self {
            color: true,
            band: false,
        }
    }

    /// The CLI page: keep the colour decision, add the power band (TASKS r48 T31).
    #[must_use]
    pub const fn with_band(self) -> Self {
        Self { band: true, ..self }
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

/// The head column: the design's minimum is 12 cells; 22 keeps the common Chinese heads in
/// one column, so the numbers line up across states.
/// The `档位` label column, in display cells (`档位` is exactly 4).
const LABEL_WIDTH: usize = 4;
/// The head column after the label: the numbers start at (page indent) + 4 + 2 + 18.
const HEAD_FIELD: usize = 18;
/// Without a label the head itself gets the label's cells too, so the numbers still start
/// in the same column across states.
const HEAD_FIELD_NO_LABEL: usize = HEAD_FIELD + LABEL_WIDTH + 2;
/// The widest numbers line we lay out for: `12.3 W (3-17 W) · 29 °C` is 24 cells. The
/// numbers are right-aligned in this field, so the `°C` column never moves.
const NUMBERS_WIDTH: usize = 24;

fn pad_to(text: &str, width: usize) -> String {
    let used = display_width(text);
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

fn right_aligned(text: &str, width: usize) -> String {
    let used = display_width(text);
    format!("{}{text}", " ".repeat(width.saturating_sub(used)))
}

impl View {
    /// The ink of the WHOLE head: danger for hot/unreachable, the accent otherwise
    /// (TASKS r46: the tier is not colour-coded; it is named).
    fn ink(&self) -> Ink {
        if !self.reachable || self.hot() {
            Ink::Danger
        } else {
            Ink::Accent
        }
    }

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

    /// The head exactly as the status line shows it, marker included.
    fn main_head(&self, t: &Text) -> String {
        let head = self.status_head(t);
        if !self.reachable {
            return format!("● {head}");
        }
        if self.hot() {
            return format!("● {} · {head}", t.hot_word);
        }
        head
    }

    /// The terminal's main line (TASKS r51): `当前档位  <head>  <numbers>`.
    ///
    /// The label is a fixed 8-cell column in the dim ink, the head carries the state's ink,
    /// and the numbers (power, band, temperature) are right-aligned in a fixed field so the
    /// `°C` column never moves between `1.9 W` and `12.3 W`. Plain text when `style` is
    /// plain -- and then byte-identical to the first line `sv overview` prints.
    ///
    /// The label exists only here: the tray's `status_line` is unchanged.
    #[must_use]
    pub fn main_line(&self, t: &Text, style: Style) -> String {
        let head = self.main_head(t);
        // TASKS r51: only a tier gets the label. `固件管理` and `手动 · 45 %` are not
        // tiers, and labelling them would be odd; their head starts where the label would.
        let has_tier = self.reachable && self.control.name() == Some("sv") && !self.manual;
        let label = if has_tier {
            format!("{}  ", pad_to(t.current_tier, LABEL_WIDTH))
        } else {
            String::new()
        };
        let mut numbers = Vec::new();
        if self.reachable {
            if let Some(watts) = self.power_w {
                // The band is part of the power number (`1.6 W (3-17 W)`), so it inherits
                // the dim ink and cannot move the head's column.
                match self.power_band().filter(|_| style.band) {
                    Some((low, high)) => numbers.push(format!("{watts:.1} W ({low}-{high} W)")),
                    None => numbers.push(format!("{watts:.1} W")),
                }
            }
            if let Some(celsius) = self.t_max {
                numbers.push(format!("{celsius:.0} °C"));
            }
        }
        let numbers = numbers.join(" · ");
        if numbers.is_empty() {
            return if style.color {
                format!("{}{}", Ink::Dim.paint(&label), self.ink().paint(&head))
            } else {
                format!("{label}{head}")
            };
        }
        let field = if has_tier {
            HEAD_FIELD
        } else {
            HEAD_FIELD_NO_LABEL
        };
        let gap = " ".repeat(field.saturating_sub(display_width(&head)).max(2));
        let numbers = right_aligned(&numbers, NUMBERS_WIDTH);
        if !style.color {
            return format!("{label}{head}{gap}{numbers}");
        }
        format!(
            "{}{}{gap}{}",
            Ink::Dim.paint(&label),
            self.ink().paint(&head),
            Ink::Dim.paint(&numbers)
        )
    }
}

/// `sv overview`'s payload: the plain main line plus the detail rows, un-indented. The CLI
/// adds the indent (or the JSON envelope); nothing else should print these directly.
///
/// The line carries the power band (TASKS r48 T31): `sv overview` is the CLI surface, and
/// `--json` exposes the same line. The tray never calls this.
#[must_use]
pub fn overview(view: &View, t: &Text) -> (String, Vec<String>) {
    (
        view.main_line(t, Style::plain().with_band()),
        details_rows_terminal(view, t),
    )
}

/// The four lines `sv overview` prints: main line + three details, two-space indent, no
/// title, no menu, no decorative blank lines.
#[must_use]
pub fn overview_lines(view: &View, t: &Text, style: Style) -> Vec<String> {
    let mut lines = vec![format!("  {}", view.main_line(t, style))];
    lines.extend(
        details_rows_terminal(view, t)
            .into_iter()
            .map(|row| format!("  {row}")),
    );
    lines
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
    /// Spaces between the columns of the first row.
    const GAP: usize = 2;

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
    let cells: Vec<(String, &str, usize)> = t
        .tier_labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let marker = if current == Some(index) { " ●" } else { "  " };
            (format!("[{}] {label}", index + 1), marker, index)
        })
        .collect();
    let cell_width = |index: usize| display_width(&cells[index].0) + display_width(cells[index].1);

    let firmware_state = if view.control.name() == Some("system") {
        t.on_word
    } else {
        t.off_word
    };
    let firmware = format!("[f] {}{}({firmware_state})", t.menu_firmware, t.paren_gap);
    let details = format!("[d] {}", t.details);
    let quit = format!("[q] {}", t.quit_short);

    // TASKS r51: the second row shares the first row's columns -- `[d]` sits under `[3]`
    // and `[q]` under `[4]`; `[f]` spans columns 1-2, whose widths come from the tier cells.
    let w1 = cell_width(0) + GAP;
    let mut w2 = cell_width(1) + GAP;
    let w3 = cell_width(2).max(display_width(&details)) + GAP;
    let w4 = cell_width(3).max(display_width(&quit));
    // If the spanning firmware entry would run into `[d]`, widen column 2 (never overlaps).
    let firmware_width = display_width(&firmware);
    if w1 + w2 < firmware_width + GAP {
        w2 += firmware_width + GAP - (w1 + w2);
    }

    let widths = [w1, w2, w3, w4];
    let mut first = String::from("  ");
    for (index, (cell, marker, _)) in cells.iter().enumerate() {
        let used = display_width(cell) + display_width(marker);
        let pad = " ".repeat(widths[index].saturating_sub(used));
        let selected = current == Some(index);
        // Paint the label and the mark only: the padding stays plain, so the trailing
        // spaces can be trimmed and `strip_ansi` equals the uncoloured line.
        if style.color && selected {
            first.push_str(&Ink::Accent.paint(cell));
            first.push_str(&Ink::Accent.paint(marker));
        } else if style.color && inert.is_some() {
            first.push_str(&Ink::Dim.paint(cell));
            first.push_str(marker);
        } else {
            first.push_str(cell);
            first.push_str(marker);
        }
        first.push_str(&pad);
    }

    let firmware = if style.color && view.control.name() == Some("system") {
        Ink::Accent.paint(&firmware)
    } else {
        firmware
    };
    let mut second = String::from("  ");
    second.push_str(&firmware);
    second.push_str(&" ".repeat((w1 + w2).saturating_sub(firmware_width)));
    second.push_str(&pad_to(&details, w3));
    second.push_str(&quit);

    vec![first.trim_end().to_owned(), second.trim_end().to_owned()]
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
            tier: classify_tier(PolicyRead::Value("performance".to_owned())),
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
            control: classify_control(PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        // TASKS r51: the readings are facts about the machine, firmware or not.
        assert_eq!(line(firmware), format!("{} · 3.0 W · 27 °C", t.firmware));

        let manual = View {
            manual: true,
            claim: "override:45".to_owned(),
            ..view_at(true)
        };
        assert_eq!(line(manual), format!("{} · 45 % · 3.0 W · 27 °C", t.manual));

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
            tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
            ..view_at(true)
        })
        .contains(t.tier_invalid));
        assert!(line(View {
            control: classify_control(PolicyRead::Value("s v".to_owned())),
            ..view_at(true)
        })
        .contains(t.mode_invalid));
    }

    /// r43.2 (owner's final call): the tooltip is ONE line -- the current tier only.
    #[test]
    fn the_tooltip_is_one_line_with_the_tier_only() {
        let t = text();
        let auto = tip(&view_at(true));
        assert_eq!(auto, format!("{} → {}", t.auto_word, t.tier_labels[2]));
        assert!(
            !auto.contains('●')
                && !auto.contains(" W")
                && !auto.contains("°C")
                && !auto.contains('%'),
            "{auto}"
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
                    control: classify_control(PolicyRead::Value("system".to_owned())),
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
                    tier: classify_tier(PolicyRead::Value("performance".to_owned())),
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
            assert_eq!(tip(&view), want);
        }
    }

    /// r43.2 §12: three labelled rows in user words; power is in the header, the rule is here,
    /// the next step is in the tooltip. One abnormal row at most.
    #[test]
    fn the_details_rows_are_three_in_user_words() {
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
        assert_eq!(details.len(), 3, "{details:?}");
        assert_eq!(
            details[0],
            format!(
                "{}{}{} {}/{} · {} {} °C",
                t.temp_label, t.colon, t.skin, "33.0", "31.1", t.supply, "38.6"
            )
        );
        assert_eq!(
            details[1],
            format!("{}{}{}({})", t.fan_label, t.colon, t.fan_ec, t.quiet),
            "the EC curve owns the released fan: {details:?}"
        );
        assert!(
            details[2].starts_with(&format!("{}{}", t.auto_word, t.colon)),
            "{details:?}"
        );
        assert!(
            details[2].contains('→'),
            "the rule is in the details: {details:?}"
        );

        // No technical words or removed diagnostics leak into the three rows.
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
            "自动调度",
        ] {
            assert!(
                !flat.contains(gone),
                "{gone} must not be in the details: {flat}"
            );
        }

        // An abnormal policy file adds exactly ONE row (the fourth), in words.
        let invalid = View {
            tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
            ..view_at(true)
        };
        let details = rows(&invalid);
        assert_eq!(details.len(), 4, "{details:?}");
        assert!(
            details[3].starts_with(&format!("{}{}", t.hint, t.colon)),
            "the abnormal row is a hint: {details:?}"
        );
        assert!(details[3].contains(t.tier_invalid), "{details:?}");
    }

    /// r43.2 / r51: `13 W/5 s 后 → 性能` (the tier is on the main line now); entry/exit
    /// pending become `2 s 后 → …` / `15 s 后 → …`; an old record says `--`; paused states
    /// say why.
    #[test]
    fn the_auto_row_counts_the_dwell_and_the_next_step() {
        let t = text();
        // The terminal page: tier-free auto rows.
        let flat = |view: &View| details_rows_terminal(view, &t).join("\n");

        let entry = View {
            auto_load: Some(13.2),
            auto_reason: Some("load (entry pending)".to_owned()),
            auto_entry_elapsed: Some(3),
            ..view_at(true)
        };
        assert!(
            flat(&entry).contains(&format!("2 s 后 → {}", t.tier_labels[3])),
            "{}",
            flat(&entry)
        );
        assert_eq!(
            tip(&entry),
            format!("{} → {}", t.auto_word, t.tier_labels[2]),
            "the tooltip is the tier only, even while a dwell is pending"
        );
        // The tray's row is frozen this round: it keeps the named form.
        assert!(
            details_rows(&entry, &t).join("\n").contains(&format!(
                "{} → 2 s 后 {}",
                t.tier_labels[2], t.tier_labels[3]
            )),
            "{:?}",
            details_rows(&entry, &t)
        );

        let exit = View {
            auto_load: Some(6.5),
            auto_reason: Some("idle (exit pending)".to_owned()),
            effective_tier: "performance".to_owned(),
            auto_exit_elapsed: Some(45),
            ..view_at(true)
        };
        assert!(
            flat(&exit).contains(&format!("15 s 后 → {}", t.tier_labels[2])),
            "{}",
            flat(&exit)
        );

        // An old auto-tier file: valid record, unknown clocks -> just `--` (the main line
        // already carries the tier).
        let old = View {
            auto_load: Some(13.2),
            auto_reason: Some("load (entry pending)".to_owned()),
            auto_source: Some(PolicySource::File),
            ..view_at(true)
        };
        assert!(
            flat(&old).contains(&format!("{}: --", t.auto_word)),
            "{}",
            flat(&old)
        );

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
                    tier: classify_tier(PolicyRead::Value("balanced".to_owned())),
                    ..view_at(true)
                },
                t.manual_first.to_owned(),
            ),
        ] {
            let flat = flat(&view);
            assert!(flat.contains(&needle), "{needle} missing: {flat}");
            assert!(flat.contains(t.hold), "{flat}");
        }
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
        assert!(stale.status_line(&t).contains(t.record_stale));
        let flat = rows(&stale).join("\n");
        assert!(
            flat.contains(&format!("{}{}{}", t.hint, t.colon, t.record_stale)),
            "{flat}"
        );
        assert!(
            !flat.contains("stale (90s old)"),
            "the raw error belongs in `sv policy`: {flat}"
        );

        let missing = View {
            auto_source: Some(PolicySource::Missing),
            ..view_at(true)
        };
        assert!(!missing.status_line(&t).contains(t.record_stale));
        assert_eq!(rows(&missing).len(), 3);
    }

    /// r43.4 T12: the visible text is half-width punctuation only; `·`, `→` and `●` stay.
    #[test]
    fn the_text_uses_half_width_punctuation() {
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
            check(&state.status_line(&t));
            check(&tip(&state));
            for row in rows(&state) {
                check(&row);
            }
        }
    }

    /// The display width is CJK-aware, and the main line's numbers start in one column for
    /// every state that shows them (design §8.1: head left, power/temperature right).
    #[test]
    fn the_main_line_has_a_label_and_a_fixed_c_column() {
        assert_eq!(display_width("自动"), 4);
        assert_eq!(display_width("ab"), 2);
        assert_eq!(display_width("自动 → 平衡"), 11);
        assert_eq!(display_width("档位"), 4);

        let t = text_for("zh_CN.UTF-8");
        let line = |view: &View| view.main_line(&t, Style::plain());
        // The label appears only when a tier is in effect (auto/fixed/battery).
        assert!(
            line(&view_at(true)).starts_with("档位  "),
            "{:?}",
            line(&view_at(true))
        );
        let battery = View {
            on_ac: Some(false),
            ..view_at(true)
        };
        assert!(line(&battery).starts_with("档位  "), "{:?}", line(&battery));
        // Firmware, a manual fan and an unreachable executor have no tier to name.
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
                "dead",
                View {
                    reachable: false,
                    ..view_at(true)
                },
            ),
        ] {
            assert!(
                !line(&view).contains(t.current_tier),
                "{name} must not carry the label: {:?}",
                line(&view)
            );
        }
        assert!(line(&View {
            control: classify_control(PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        })
        .starts_with(t.firmware));

        // Right-aligned: the `°C` ends in one column for 1.9 W and 12.3 W.
        let c_column = |watts: f64| {
            let view = View {
                power_w: Some(watts),
                ..view_at(true)
            };
            let text = line(&view);
            let at = text.rfind("°C").expect("a temperature");
            display_width(&text[..at + "°C".len()])
        };
        assert_eq!(c_column(1.9), c_column(12.3));
        // `main_line` has no page indent; the caller adds two spaces. Labelled and
        // unlabelled lines end their numbers in the same column.
        assert_eq!(c_column(1.9), LABEL_WIDTH + 2 + HEAD_FIELD + NUMBERS_WIDTH);
        let firmware = View {
            control: classify_control(PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        let at = line(&firmware).rfind("°C").expect("temperature");
        assert_eq!(
            display_width(&line(&firmware)[..at + "°C".len()]),
            LABEL_WIDTH + 2 + HEAD_FIELD + NUMBERS_WIDTH
        );

        // A long head still keeps at least two spaces before the numbers.
        let stale = View {
            auto_source: Some(PolicySource::Invalid),
            ..view_at(true)
        };
        let stale_line = line(&stale);
        assert!(
            stale_line.contains(&format!("({})", t.record_stale)),
            "{stale_line}"
        );
        let at = stale_line.find("3.0 W").expect("power");
        let spaces = stale_line[..at]
            .chars()
            .rev()
            .take_while(|c| *c == ' ')
            .count();
        assert!(spaces >= 2, "{stale_line:?}");

        // No readings -> no trailing blanks.
        let dead = View {
            reachable: false,
            ..view_at(true)
        };
        assert!(!line(&dead).ends_with(' '), "{:?}", line(&dead));
    }

    /// §8.3: styling adds no words. `strip_ansi(styled)` is the plain line, byte for byte.
    #[test]
    fn styling_only_adds_escape_codes() {
        let view = view_at(true);
        let plain = view.main_line(&text(), Style::plain());
        let styled = view.main_line(&text(), Style::color());
        assert_ne!(plain, styled);
        assert_eq!(strip_ansi(&styled), plain);
        assert!(styled.contains("\x1b["), "no ANSI: {styled:?}");

        let hot = View {
            t_max: Some(44.0),
            ..view_at(true)
        };
        assert_eq!(
            strip_ansi(&hot.main_line(&text(), Style::color())),
            hot.main_line(&text(), Style::plain())
        );
        // Plain style never emits an escape byte.
        for state in [
            &view,
            &hot,
            &View {
                reachable: false,
                ..view_at(true)
            },
        ] {
            assert!(!state.main_line(&text(), Style::plain()).contains('\x1b'));
        }

        let menu_plain = menu_lines(&view, &text(), Style::plain());
        let menu_styled = menu_lines(&view, &text(), Style::color());
        assert_eq!(
            menu_styled
                .iter()
                .map(|line| strip_ansi(line))
                .collect::<Vec<_>>(),
            menu_plain
        );
    }

    /// §8.1: `sv overview` is the main line plus the three detail rows, two-space indent,
    /// no title and no decoration. The interactive page's upper block is these exact bytes.
    #[test]
    fn overview_is_the_main_line_plus_the_details() {
        let t = text();
        let view = view_at(true);
        let (line, details) = overview(&view, &t);
        assert_eq!(line, view.main_line(&t, Style::plain().with_band()));
        assert_eq!(details, details_rows_terminal(&view, &t));
        assert_eq!(
            overview_lines(&view, &t, Style::plain().with_band()),
            std::iter::once(format!("  {line}"))
                .chain(details.iter().map(|row| format!("  {row}")))
                .collect::<Vec<_>>()
        );
        assert_eq!(overview_lines(&view, &t, Style::plain()).len(), 4);
        for line in overview_lines(&view, &t, Style::plain()) {
            assert!(line.starts_with("  "), "{line:?}");
        }
        // Unreachable still says what it is, in the same four-line shape.
        let dead = View {
            reachable: false,
            ..view_at(true)
        };
        let lines = overview_lines(&dead, &t, Style::plain());
        assert_eq!(lines.len(), 2, "{lines:?}");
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
                "[f] {}{}({})",
                zh.menu_firmware, zh.paren_gap, zh.off_word
            )),
            "{:?}",
            lines[1]
        );
        assert!(lines[1].contains(&format!("[d] {}", zh.details)));
        assert!(lines[1].ends_with(&format!("[q] {}", zh.quit_short)));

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
            lines[1].starts_with("  [f] Firmware control (off)"),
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
            let line = view.main_line(&t, Style::color());
            let menu = menu_lines(&view, &t, Style::color()).join("\n");
            let found = codes(&line);
            assert!(!found.is_empty(), "{name}: no colour at all");
            for code in &found {
                assert!(
                    ["96;1", "91;1", "2"].contains(&code.as_str()),
                    "{name}: unexpected SGR {code:?} in {line:?}"
                );
            }
            // The label is dim, so the head's ink is not necessarily the first code:
            // it must be present, and only hot/dead may use danger.
            let danger = matches!(name, "hot" | "dead");
            let head_code = if danger { "91;1" } else { "96;1" };
            assert!(
                found.iter().any(|code| code == head_code),
                "{name}: no {head_code} in {line:?}"
            );
            if !danger {
                assert!(
                    !found.iter().any(|code| code == "91;1"),
                    "{name}: danger on a healthy state: {line:?}"
                );
            }
            for code in codes(&menu) {
                assert!(
                    ["96;1", "91;1", "2"].contains(&code.as_str()),
                    "{name}: unexpected menu SGR {code:?}"
                );
            }
        }
    }

    /// TASKS r48 T31: the terminal main line carries the tier's SETTABLE power range.
    #[test]
    fn the_power_band_is_the_tiers_settable_range() {
        let t = text_for("zh_CN.UTF-8");
        let line = |view: &View| view.main_line(&t, Style::plain().with_band());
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
                line(&view).contains(&format!("3.0 W ({range} W)")),
                "{tier}: {:?}",
                line(&view)
            );
            assert!(
                line(&view).contains("27 °C"),
                "the temperature stays: {:?}",
                line(&view)
            );
            // Without the switch nothing changes: this is the tray's form. Both forms are
            // right-aligned, so they end in the same column; only the band differs.
            let plain = view.main_line(&t, Style::plain());
            assert!(!plain.contains("(3-"), "{tier}: {plain:?}");
            assert_eq!(display_width(&line(&view)), display_width(&plain), "{tier}");
            assert!(plain.contains("3.0 W · 27 °C"), "{tier}: {plain:?}");
        }

        // `auto` follows the effective tier, not the recorded `auto`.
        let auto_perf = View {
            effective_tier: "performance".to_owned(),
            ..view_at(true)
        };
        assert!(
            line(&auto_perf).contains("(3-20 W)"),
            "{:?}",
            line(&auto_perf)
        );

        // Battery is `省电(电池)` in the head, so the band is the saver's -- even if the
        // reported effective tier lags.
        let battery = View {
            on_ac: Some(false),
            effective_tier: "balanced".to_owned(),
            ..view_at(true)
        };
        assert!(line(&battery).contains("(3-10 W)"), "{:?}", line(&battery));

        // No tier owns the machine -> no band.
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
                "unreachable",
                View {
                    reachable: false,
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
            assert_eq!(view.power_band(), None, "{name}");
            assert!(
                !line(&view).contains("(3-"),
                "{name} must not carry a band: {:?}",
                line(&view)
            );
        }

        // The numbers are right-aligned: the `°C` column is the same at 1.6 W and 12.3 W.
        let c_column = |watts: f64| {
            let view = View {
                power_w: Some(watts),
                ..view_at(true)
            };
            let text = line(&view);
            let at = text.rfind("°C").expect("temperature");
            display_width(&text[..at + "°C".len()])
        };
        assert_eq!(c_column(1.6), c_column(12.3));

        // Styling still only adds escapes; the band is dim like the rest of the number.
        let view = view_at(true);
        assert_eq!(
            strip_ansi(&view.main_line(&t, Style::color().with_band())),
            view.main_line(&t, Style::plain().with_band())
        );
        // And `sv overview`'s line (the JSON payload) carries it.
        assert!(overview(&view, &t).0.contains("(3-17 W)"));
    }

    /// TASKS r51 T37: firmware mode still has power and temperature; the tier is inert
    /// (no marker, dim cells, and the reason on the second menu row).
    #[test]
    fn the_firmware_view_keeps_the_readings_and_disables_the_tier() {
        let t = text_for("zh_CN.UTF-8");
        let view = View {
            control: classify_control(PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        assert_eq!(
            view.status_line(&t),
            format!("{} · 3.0 W · 27 °C", t.firmware)
        );
        assert_eq!(
            view.main_line(&t, Style::plain().with_band()),
            view.main_line(&t, Style::plain()),
            "no band: there is no effective tier"
        );
        assert_eq!(view.power_band(), None);
        assert_eq!(tier_inert(&view, &t), Some(t.tier_inert));

        let plain = menu_lines(&view, &t, Style::plain());
        assert!(!plain[0].contains('●'), "no current tier: {:?}", plain[0]);
        // TASKS r51 v2: no permanent "inert" sentence on the menu; the reason is only the
        // note a `1`-`4` key prints (see the menu tests).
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
        assert_eq!(
            view.status_line(&t),
            format!("{}({}) · 3.0 W · 27 °C", t.firmware, t.mode_invalid)
        );
    }

    /// An invalid tier file names the EFFECTIVE tier (`平衡(档位文件无效)`), not `无效`.
    #[test]
    fn an_invalid_tier_names_the_effective_tier() {
        let t = text_for("zh_CN.UTF-8");
        let view = View {
            tier: classify_tier(PolicyRead::Value("turbo".to_owned())),
            ..view_at(true)
        };
        assert_eq!(
            view.status_line(&t),
            format!("{}({}) · 3.0 W · 27 °C", t.tier_labels[2], t.tier_invalid)
        );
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

    /// The label is terminal-only: the tray's line (and the tooltip) never gains it.
    #[test]
    fn the_tray_line_has_no_label() {
        let t = text_for("zh_CN.UTF-8");
        let view = view_at(true);
        assert_eq!(
            view.status_line(&t),
            format!("{} → {} · 3.0 W · 27 °C", t.auto_word, t.tier_labels[2]),
            "the r50 tray line, byte for byte"
        );
        assert!(!view.status_line(&t).contains(t.current_tier));
        assert!(!view.status_head(&t).contains(t.current_tier));
    }

    /// TASKS r51 T37: the menu's two rows share columns -- `[d]` sits under `[3]` and
    /// `[q]` under `[4]` -- and `[f]` spans columns 1-2.
    #[test]
    fn the_menu_rows_share_their_columns() {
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
                column(&lines[0], "[3]"),
                column(&lines[1], "[d]"),
                "{lang}: [d] must sit under [3]: {lines:?}"
            );
            assert_eq!(
                column(&lines[0], "[4]"),
                column(&lines[1], "[q]"),
                "{lang}: [q] must sit under [4]: {lines:?}"
            );
            // `[f]` starts at the first column and ends before `[d]`.
            assert!(lines[1].starts_with("  [f] "), "{lang}: {:?}", lines[1]);
            assert!(
                column(&lines[1], "[f]") < column(&lines[1], "[d]"),
                "{lang}: {:?}",
                lines[1]
            );
        }
    }

    /// TASKS r51 T37: the details' auto row no longer repeats the tier (the main line has
    /// it): `13 W/5 s 后 → 性能`, not `平衡 → 13 W/5 s 后 性能`.
    #[test]
    fn the_auto_row_does_not_repeat_the_tier() {
        let t = text();
        let rows = details_rows_terminal(&view_at(true), &t);
        let auto = rows
            .iter()
            .find(|row| row.starts_with(t.auto_word))
            .unwrap_or_else(|| panic!("no auto row: {rows:?}"));
        assert!(auto.contains("→"), "{auto}");
        assert!(
            !auto.contains(&format!("{} →", t.tier_labels[2])),
            "the effective tier is repeated: {auto}"
        );
    }

    /// The title names the product and the version; the tray's tooltip is untouched.
    #[test]
    fn the_title_is_the_product_plus_the_version() {
        assert_eq!(title_line("2.0.0"), "SV Power Utility · 2.0.0");
        assert_eq!(PROMPT, "> ");
    }
}
