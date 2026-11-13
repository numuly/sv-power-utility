//! The shared PRESENTATION layer (TASKS r44 T19).
//!
//! The tray and the CLI must say the same thing the same way. This module owns the words and
//! the layout -- `View`, `Text`, the status line, the details rows and the tooltip line -- and
//! both surfaces render it. It is pure: no time, no I/O, no socket, no ksni.
//!
//! The tray keeps its timing (5 s tick, carry stamps), menu structure, icon and D-Bus; the CLI
//! keeps its dispatch and writers. Only "what to say" lives here.

use sv_core::{
    ControlRead, PolicySnapshot, PolicySource, TierRead,
};
use crate::paths::tier_index;
use crate::Snapshot;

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
    colon: ": ",
    skin: "皮肤",
    supply: "供电",
    fan_sv: "sv 自动",
    fan_ec: "EC 曲线",
    fan_released: "EC 曲线(已释放)",
    unknown: "未知",
    quiet: "静音",
    cool: "散热",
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
    pub fn status_head(&self, t: &Text) -> String {
        self.status_parts(t).0
    }

    /// `(head, show_power, show_temperature)` for the state. One classification, so the header
    /// and the tooltip cannot disagree.
    pub fn status_parts(&self, t: &Text) -> (String, bool, bool) {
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
    pub fn status_base(&self, t: &Text) -> String {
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

    /// The details' auto row: `平衡 → 13 W/5 s 后 性能` (the rule lives here; the tooltip only
    /// carries the next step, so the two never repeat the same sentence).
    pub fn auto_detail(&self, t: &Text) -> String {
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

/// The `详情` rows: three in the normal state, plus ONE `提示: …` row for an abnormal policy
/// file. The tray wraps these as read-only menu items; the CLI prints them under the status
/// line. No separator is included -- the caller decides its own chrome.
#[must_use]
pub fn details_rows(view: &View, t: &Text) -> Vec<String> {
    if !view.reachable {
        // The status line already says `● 执行器不可达`; the raw error stays in `sv status`.
        return vec![format!("{}{}{}", t.hint, t.colon, t.unreachable_prefix)];
    }
    let mut rows = vec![
        format!("{}{}{}", t.temp_label, t.colon, view.temps_line(t)),
        format!("{}{}{}", t.fan_label, t.colon, view.fan_summary(t)),
        format!("{}{}{}", t.auto_word, t.colon, view.auto_detail(t)),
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
            "VR", "PL", "PPD", "override:", "内存", "充电", "执行器", "AC", "规则", "驻留",
            "实际", "记录", "自动调度",
        ] {
            assert!(!flat.contains(gone), "{gone} must not be in the details: {flat}");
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

    /// r43.2: `平衡 → 13 W/5 s 后 性能`; entry/exit pending become `2 s 后 …` / `15 s 后 …`;
    /// an old record says `--`; paused states say why.
    #[test]
    fn the_auto_row_counts_the_dwell_and_the_next_step() {
        let t = text();
        let flat = |view: &View| rows(view).join("\n");

        let entry = View {
            auto_load: Some(13.2),
            auto_reason: Some("load (entry pending)".to_owned()),
            auto_entry_elapsed: Some(3),
            ..view_at(true)
        };
        assert!(
            flat(&entry).contains(&format!("→ 2 s 后 {}", t.tier_labels[3])),
            "{}",
            flat(&entry)
        );
        assert_eq!(
            tip(&entry),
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
            flat(&exit).contains(&format!("→ 15 s 后 {}", t.tier_labels[2])),
            "{}",
            flat(&exit)
        );

        // An old auto-tier file: valid record, unknown clocks -> `--`.
        let old = View {
            auto_load: Some(13.2),
            auto_reason: Some("load (entry pending)".to_owned()),
            auto_source: Some(PolicySource::File),
            ..view_at(true)
        };
        assert!(flat(&old).contains("→ --"), "{}", flat(&old));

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

        for source in [None, Some(PolicySource::Missing), Some(PolicySource::Invalid)] {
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
}
