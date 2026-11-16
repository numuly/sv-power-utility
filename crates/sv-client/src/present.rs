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
    pub manual: &'static str,
    pub firmware: &'static str,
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
    /// The PL regime words (technical, not translated): the details page's `limit:` cell.
    pub pl_vendor: &'static str,
    pub pl_cleared: &'static str,
    pub fan_label: &'static str,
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
    /// `返回` / `Back` (the details page's `[D]` row).
    pub back_word: &'static str,
    /// `本档可设` / `settable` (the power row's range hint).
    pub band_hint: &'static str,
    /// `，` / `, ` between two clauses on one row.
    pub clause_sep: &'static str,
    /// `状态未知` / `unknown` (the executor mode is neither live nor shadow).
    pub exec_unknown: &'static str,
    /// `已过期` / `expired` (only shown when the auto record is stale).
    pub stale_word: &'static str,
    /// `读数暂时不可用` / `readings unavailable` (the only row when unreachable).
    pub unreachable_readings: &'static str,
    /// `控制` / `Control` (the details page's control-mode row, TASKS r89 T111).
    pub control_label: &'static str,
    /// `电源` / `Power` (AC / battery / unknown).
    pub power_source_label: &'static str,
    /// `AC` (the power-source word; `battery` already exists).
    pub ac_word: &'static str,
    /// `EPP` (the OS-lever row: EPP personality + no_turbo).
    pub epp_label: &'static str,
    /// Policy provenance words for the control row (`file` / `missing` / `invalid`), localized
    /// because the terminal is bilingual.
    pub source_file: &'static str,
    pub source_missing: &'static str,
    pub source_invalid: &'static str,
    /// `由固件管理时不生效` / `takes no effect under firmware` (TASKS r51).
    pub tier_inert: &'static str,
    /// `mode 文件无效时不生效` / `takes no effect while the mode file is invalid`.
    pub tier_inert_invalid: &'static str,
    // ---- r89 T111: the menu's help page and its own notes ----
    /// `帮助` / `Help` (the `?` page's title).
    pub help_title: &'static str,
    /// The help page's body, one line per entry (fixed height; the page never scrolls).
    pub help_lines: &'static [&'static str],
    /// `需要 root: ` / `needs root: ` -- the menu's reply to a command it will not run.
    pub needs_root: &'static str,
    /// `已在运行` / `already running`.
    pub tray_already: &'static str,
    /// `失败: ` / `failed: ` before a one-line reason.
    pub failed: &'static str,
    /// TASKS r89 T114: the desktop notification a sentinel trip raises.
    /// `趋势` / `Trend` (the menu's in-memory sparkline, TASKS r89 T115).
    pub trend_label: &'static str,
    pub trip_title: &'static str,
    /// The body template; `{}` is the trip time.
    pub trip_body: &'static str,
}

const EN: Text = Text {
    zh: false,
    manual: "Manual",
    firmware: "Firmware",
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
    temp_label: "Hottest",
    pl_vendor: "vendor (0xFF)",
    pl_cleared: "firmware table (cleared)",
    fan_label: "Fan",
    sv_dormant: "sv dormant",
    manual_fan: "manual fan",
    manual_tier: "manual tier",
    idle_word: "idle",
    no_power_word: "no power reading",
    sensor_lost_word: "sensor lost",
    hint: "Notice",
    colon: ": ",
    skin: "Skin",
    supply: "Supply",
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
    limit_label: "Limit",
    spp_label: "System profile",
    record_label: "Record",
    executor_label: "Executor",
    normal: "normal",
    shadow: "shadow",
    memory_label: "Memory",
    charger_label: "Charger",
    back_word: "Back",
    band_hint: "settable",
    clause_sep: ", ",
    exec_unknown: "unknown",
    stale_word: "expired",
    help_title: "Help",
    help_lines: &[
        "1-4   pick a tier (auto/power-saver/balanced/performance)",
        "f     hand control to the firmware, or take it back",
        "d     details (readings, limits, control, power, EPP)",
        "?     this page (other keys here only return to the menu)",
        "q     quit",
        "tray  status | show | hide | quit | autostart on|off|status",
        "root  pl / fan-profile / fan-speed / restore / off / on / autostart",
        "      the menu will not run these: it prints the sudo line instead",
        "sudo sv pl 12                cap both power limits at 12 W",
        "sudo sv fan-profile cool     pick the quiet/cool curve",
        "sudo sv fan-speed 40         override the fan; 0 releases",
        "sudo sv restore              hand every knob back to the firmware",
        "sudo sv off | on             stop / start the stack for this boot",
        "sudo sv autostart on|off     manage the boot-time autostart set",
    ],
    needs_root: "needs root: ",
    tray_already: "already running",
    failed: "failed: ",
    trend_label: "Trend",
    trip_title: "sv: thermal sentinel tripped",
    trip_body: "the fan was handed back to cool at {}",

    control_label: "Control",
    power_source_label: "Power",
    ac_word: "AC",
    epp_label: "EPP",
    source_file: "file",
    source_missing: "missing",
    source_invalid: "invalid",
    unreachable_readings: "readings unavailable",
    tier_inert: "takes no effect under firmware",
    tier_inert_invalid: "takes no effect while the mode file is invalid",
};

const ZH: Text = Text {
    zh: true,
    manual: "手动",
    firmware: "固件管理",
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
    help_title: "帮助",
    help_lines: &[
        "1-4   选择档位（自动/省电/平衡/性能）",
        "f     交给固件管理，或收回来",
        "d     详情（读数、上限、控制、电源、EPP）",
        "?     本页（这里的其他键只回到菜单，不执行动作）",
        "q     退出",
        "tray  status | show | hide | quit | autostart on|off|status",
        "root  pl / fan-profile / fan-speed / restore / off / on / autostart",
        "      菜单不会代跑这些命令，只打印对应的 sudo 行",
        "sudo sv pl 12                两个功耗上限都设到 12 W",
        "sudo sv fan-profile cool     选 quiet/cool 曲线",
        "sudo sv fan-speed 40         手动风扇；0 表示交回",
        "sudo sv restore              把风扇/PL/曲线/档位/模式都交回固件",
        "sudo sv off | on             本次开机停止 / 重新启动整套服务",
        "sudo sv autostart on|off     管理开机自启",
    ],
    needs_root: "需要 root: ",
    tray_already: "已在运行",
    failed: "失败: ",
    trend_label: "趋势",
    trip_title: "sv: 温控哨兵已触发",
    trip_body: "风扇已交回 cool，时间 {}",

    control_label: "控制",
    power_source_label: "电源",
    ac_word: "交流",
    epp_label: "EPP",
    source_file: "文件",
    source_missing: "缺失",
    source_invalid: "无效",
    power_label: "功率",
    temp_label: "最高部件",
    pl_vendor: "vendor (0xFF)",
    pl_cleared: "固件表(已释放)",
    fan_label: "风扇",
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
    limit_label: "上限",
    spp_label: "系统电源档",
    record_label: "记录",
    executor_label: "执行器",
    normal: "正常",
    shadow: "影子",
    memory_label: "内存",
    charger_label: "充电",
    back_word: "返回",
    band_hint: "本档可设",
    clause_sep: "，",
    exec_unknown: "状态未知",
    stale_word: "已过期",
    unreachable_readings: "读数暂时不可用",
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

    /// TASKS r66 T81: a manual tier on battery is NOT "the auto controller holding
    /// power-saver"; it is the user's tier running under the battery cap.
    fn battery_manual(&self, label: &str) -> String {
        if self.zh {
            format!("电池供电，手动选的{}受电池上限约束", self.tier_word(label))
        } else {
            format!(
                "on battery, the manually chosen {} runs under the battery cap",
                self.tier_word(label)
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

/// The UI language: gettext's own order (TASKS r64 T65).
///
/// `LANGUAGE` is a colon-separated priority list and applies only when the effective locale
/// is not `C`/`POSIX`; the effective locale is `LC_ALL` -> `LC_MESSAGES` -> `LANG`. Values
/// are normalised (no `.encoding`, no `@modifier`, lower case); an empty value counts as
/// unset. Split out from [`text`] so it can be tested with a fake environment.
#[must_use]
pub fn language_from(get: impl Fn(&str) -> Option<String>) -> String {
    fn normalized(value: &str) -> Option<String> {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        let base = value.split('.').next().unwrap_or(value);
        let base = base.split('@').next().unwrap_or(base);
        let base = base.to_ascii_lowercase();
        (!base.is_empty()).then_some(base)
    }

    let effective = normalized(&get("LC_ALL").unwrap_or_default())
        .or_else(|| normalized(&get("LC_MESSAGES").unwrap_or_default()))
        .or_else(|| normalized(&get("LANG").unwrap_or_default()))
        .unwrap_or_default();
    let c_locale = effective == "c" || effective == "posix";
    if !c_locale {
        if let Some(list) = get("LANGUAGE") {
            for tag in list.split(':') {
                if let Some(tag) = normalized(tag) {
                    // Only the languages we actually carry: gettext moves on to the next
                    // entry when a catalog is missing, so `de_DE:zh_CN` reaches Chinese.
                    if tag.starts_with("zh") || tag == "en" || tag.starts_with("en_") {
                        return tag;
                    }
                }
            }
        }
    }
    effective
}

/// The UI strings for the current environment (gettext's language order).
#[must_use]
pub fn text() -> Text {
    text_for(&language_from(|key| std::env::var(key).ok()))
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
    /// The record's provenance (missing/file/invalid).
    pub auto_source: Option<PolicySource>,
    /// How old the published record is (its own `boottime`), for `文件(3 s 前)`.
    pub auto_age: Option<u64>,
    // ---- r58: the details page's second half (same two reads, no new request) ----
    /// The PL pair in force (`None` = no confirmed cap).
    pub limits: Option<(u8, u8)>,
    /// The PL REGIME the executor reported: `vendor` (firmware 0xFF), `envelope` (a custom
    /// cap), `none` (handed back / firmware table). `None` = nothing decided yet (TASKS r66
    /// T81: without this the details page showed `上限: -` for both vendor and cleared).
    pub pl_mode: Option<String>,
    /// The PPD profile read locally (`balanced`/`performance`/`power-saver`).
    pub spp: Option<String>,
    /// The executor mode: `live` or `shadow`.
    pub exec_mode: String,
    // ---- r89 T111: the policy lever, for the details page ----
    /// The `no_turbo` value the EPP applier last wrote (`0`/`1`). `None` = unknown.
    pub no_turbo: Option<u8>,
    /// The EPP personality in force (`power`/`balance_performance`/`performance`).
    /// `None` = unknown -- the page says so instead of guessing.
    pub epp: Option<String>,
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

    /// One EC temperature, one decimal, `-` when the register reported invalid (TASKS r60).
    fn temp_or_dash(&self, key: &str) -> String {
        self.temps
            .get(key)
            .copied()
            .flatten()
            .map_or_else(|| "-".to_owned(), |celsius| format!("{celsius:.1}"))
    }

    /// The five EC temperatures in ONE line with a single `°C` at the end.
    pub fn temps_line(&self, t: &Text) -> String {
        format!(
            "{} {}/{} · {} {} °C",
            t.skin,
            self.temp_or_dash("skin1"),
            self.temp_or_dash("skin2"),
            t.supply,
            self.temp_or_dash("vr")
        )
    }

    /// The fan in user words: `21 % · sv 自动`, or `EC 曲线(静音)` when the EC owns it.
    pub fn fan_summary(&self, t: &Text) -> String {
        if let Some(duty) = self.claim.strip_prefix("override:") {
            return format!("{duty} % · {}", self.source_word(t));
        }
        if let Some(curve) = self.claim.strip_prefix("auto:") {
            let curve = if curve == "quiet" { t.quiet } else { t.cool };
            // TASKS r66 T81: `auto:<curve>` is the executor's claim that the EC owns the
            // curve. It is not evidence: a missing/stale source, a manual marker or the
            // governor's own continuous drive all mean something else, and printing
            // "EC 曲线" for those was the same "default pretending to be a fact" bug the
            // source words already fixed for `override:` claims.
            return match (self.fan_source_source, self.fan_source) {
                (Some(PolicySource::File), Some(sv_core::FanSource::Manual)) => t.manual.to_owned(),
                (Some(PolicySource::File), Some(sv_core::FanSource::Continuous)) => {
                    t.fan_sv.to_owned()
                }
                (Some(PolicySource::File), _) => format!("{}({curve})", t.fan_ec),
                _ => t.unknown.to_owned(),
            };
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
            // TASKS r66 T81: a MANUAL tier on battery used to print "auto-holding the
            // power-saver" -- the auto controller is not holding anything there, the battery
            // cap is. Keep the two sentences apart.
            return match self.tier.name() {
                Some("auto") | None => State::Battery,
                Some(name) => State::BatteryManual(name.to_owned()),
            };
        }
        if self.tier.name() != Some("auto") {
            return State::Fixed(self.tier.name().unwrap_or_default().to_owned());
        }
        State::Auto {
            reason: self.auto_reason.clone().unwrap_or_default(),
            load: self.auto_load,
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
            State::BatteryManual(name) => t.battery_manual(&self.tier_label(&name, t)),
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

    /// The details page's second column starts here (display cells from the row start).
    const COLUMN2: usize = 24;

    fn two_columns(left: &str, right: &str) -> String {
        let pad = Self::COLUMN2.saturating_sub(display_width(left)).max(1);
        format!("{left}{}{right}", " ".repeat(pad))
    }

    /// `功率: 1.5 W，本档可设 3-17 W` (no range when no tier is in effect).
    #[must_use]
    pub fn power_row(&self, t: &Text) -> String {
        let power = self
            .power_w
            .map_or_else(|| "-".to_owned(), |watts| format!("{watts:.1} W"));
        let mut row = format!("{}{}{power}", t.power_label, t.colon);
        if self.power_w.is_some() {
            if let Some((low, high)) = self.power_band() {
                row.push_str(&format!("{}{} {low}-{high} W", t.clause_sep, t.band_hint));
            }
        }
        row
    }

    /// `温度: 31 °C，风扇: EC 曲线(静音)`.
    #[must_use]
    pub fn temp_fan_row(&self, t: &Text) -> String {
        let temp = self
            .t_max
            .map_or_else(|| "-".to_owned(), |celsius| format!("{celsius:.0} °C"));
        format!(
            "{}{}{temp}{}{}{}{}",
            t.temp_label,
            t.colon,
            t.clause_sep,
            t.fan_label,
            t.colon,
            self.fan_summary(t)
        )
    }

    /// `皮肤: 27.8/27.2 °C      供电: 31.1 °C`.
    #[must_use]
    pub fn skin_supply_row(&self, t: &Text) -> String {
        let left = format!(
            "{}{}{}/{} °C",
            t.skin,
            t.colon,
            self.temp_or_dash("skin1"),
            self.temp_or_dash("skin2")
        );
        let right = format!("{}{}{} °C", t.supply, t.colon, self.temp_or_dash("vr"));
        Self::two_columns(&left, &right)
    }

    /// `内存: 28.6 °C           充电: 28.6 °C`.
    #[must_use]
    pub fn memory_charger_row(&self, t: &Text) -> String {
        let left = format!(
            "{}{}{} °C",
            t.memory_label,
            t.colon,
            self.temp_or_dash("memory")
        );
        let right = format!(
            "{}{}{} °C",
            t.charger_label,
            t.colon,
            self.temp_or_dash("charger1")
        );
        Self::two_columns(&left, &right)
    }

    /// `上限: 17/17 W           系统电源档: 平衡`.
    #[must_use]
    pub fn limits_row(&self, t: &Text) -> String {
        // TASKS r66 T81: the regime is part of the fact. `-` for a vendor 0xFF or a confirmed
        // hand-back reads like "no information", when it is actually a decision.
        let limits = match (self.pl_mode.as_deref(), self.limits) {
            (Some("vendor"), _) => t.pl_vendor.to_owned(),
            (Some("none"), None) => t.pl_cleared.to_owned(),
            (_, Some((pl1, pl2))) => format!("{pl1}/{pl2} W"),
            (_, None) => "-".to_owned(),
        };
        let spp = self
            .spp
            .as_deref()
            .map(|name| match name {
                "power-saver" | "balanced" | "performance" => self.tier_label(name, t),
                other => other.to_owned(),
            })
            .unwrap_or_else(|| t.invalid.to_owned());
        let left = format!("{}{}{limits}", t.limit_label, t.colon);
        let right = format!("{}{}{spp}", t.spp_label, t.colon);
        Self::two_columns(&left, &right)
    }

    /// `控制: sv (file)` -- the control mode plus its provenance (TASKS r89 T111).
    #[must_use]
    pub fn control_row(&self, t: &Text) -> String {
        let name = self.control.value.map_or(t.unknown, |mode| mode.name());
        let source = match self.control.source {
            PolicySource::File => t.source_file,
            PolicySource::Missing => t.source_missing,
            PolicySource::Invalid => t.source_invalid,
        };
        format!("{}{}{name} ({source})", t.control_label, t.colon)
    }

    /// `电源: AC|电池|未知`.
    #[must_use]
    pub fn power_source_row(&self, t: &Text) -> String {
        let word = match self.on_ac {
            Some(true) => t.ac_word,
            Some(false) => t.battery,
            None => t.unknown,
        };
        format!("{}{}{word}", t.power_source_label, t.colon)
    }

    /// `EPP: power · no_turbo=1` (unknown halves say `未知`, never a guess).
    #[must_use]
    pub fn lever_row(&self, t: &Text) -> String {
        let epp = self.epp.as_deref().unwrap_or(t.unknown);
        let no_turbo = self
            .no_turbo
            .map_or_else(|| t.unknown.to_owned(), |value| value.to_string());
        format!("{}{}{epp} · no_turbo={no_turbo}", t.epp_label, t.colon)
    }

    /// `执行器: 正常` (or `影子` / `状态未知`).
    #[must_use]
    pub fn executor_row(&self, t: &Text) -> String {
        let exec = match self.exec_mode.as_str() {
            "live" => t.normal,
            "shadow" => t.shadow,
            _ => t.exec_unknown,
        };
        format!("{}{}{exec}", t.executor_label, t.colon)
    }

    /// `记录: 已过期` -- only for a stale/invalid auto record.
    #[must_use]
    pub fn stale_record_row(&self, t: &Text) -> String {
        format!("{}{}{}", t.record_label, t.colon, t.stale_word)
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

/// The state classification behind the status sentence.
enum State {
    Unreachable,
    ModeInvalid,
    Firmware,
    ManualFan(u8),
    TierInvalid,
    Battery,
    /// On battery with a MANUAL tier: the tier still applies, under the battery cap.
    BatteryManual(String),
    Fixed(String),
    Auto {
        reason: String,
        load: Option<f64>,
    },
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

/// The three reading rows (TASKS r63): always `label: value`, with the values aligned by
/// padding after the colon to the longest label of the language (Chinese labels are equal;
/// English `Temp`/`Fan` gain one/two spaces). The menu page, `sv overview` and the tray's
/// details all go through here.
#[must_use]
pub fn readings_rows(view: &View, t: &Text) -> Vec<String> {
    let [power, temp, fan] = readings(view, t);
    let labels = [t.power_label, t.temp_label, t.fan_label];
    let width = labels
        .iter()
        .map(|label| display_width(label))
        .max()
        .unwrap_or(0);
    labels
        .iter()
        .zip([power, temp, fan])
        .map(|(label, value)| {
            let pad = width.saturating_sub(display_width(label));
            format!("{label}{}{}{value}", t.colon, " ".repeat(pad))
        })
        .collect()
}

/// The tray's four rows (TASKS r58/r61): the SAME status sentence the tooltip and the
/// terminal show, FIRST (no `状态:` label), then the readings with colons.
#[must_use]
pub fn details_rows(view: &View, t: &Text) -> Vec<String> {
    let mut rows = vec![view.status_text(t)];
    rows.extend(readings_rows(view, t));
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
        // TASKS r89 T111: the OS lever the policy snapshot implies (same fold `sv policy`
        // prints), so the details page can show what EPP/turbo are actually doing.
        no_turbo: Some(policy.lever().0),
        epp: Some(policy.lever().1.to_owned()),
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
    (status_row(view, t, Style::plain()), readings_rows(view, t))
}

/// The four lines `sv overview` prints: the three readings and the `状态:` row, two-space
/// indent, no title, no menu, no decorative blank lines.
#[must_use]
pub fn overview_lines(view: &View, t: &Text, style: Style) -> Vec<String> {
    let mut lines = vec![format!("  {}", status_row(view, t, style))];
    lines.extend(
        readings_rows(view, t)
            .into_iter()
            .map(|row| format!("  {row}")),
    );
    lines
}

/// The details page's rows (TASKS r62): a labeled two-column table. Six rows normally, a
/// seventh (`记录: 已过期`) only when the auto record is stale, and ONE row when the
/// executor is unreachable (`读数暂时不可用`). The page handles the height change.
#[must_use]
pub fn details_page_rows(view: &View, t: &Text) -> Vec<String> {
    if !view.reachable {
        return vec![t.unreachable_readings.to_owned()];
    }
    let mut rows = vec![
        view.power_row(t),
        view.temp_fan_row(t),
        view.skin_supply_row(t),
        view.memory_charger_row(t),
        view.limits_row(t),
        // TASKS r89 T111: who owns what, where the power comes from, and what the OS lever
        // actually does -- the three questions the page could not answer before.
        view.control_row(t),
        view.power_source_row(t),
        view.lever_row(t),
        view.executor_row(t),
    ];
    if view.auto_source == Some(PolicySource::Invalid) {
        rows.push(view.stale_record_row(t));
    }
    rows
}

/// TASKS r89 T115: eight block levels, lowest to highest.
const SPARK_BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// A one-line sparkline over `values`, normalized by their own min/max (TASKS r89 T115).
///
/// Empty in, empty out; a flat series is all-lowest (there is no "interesting" height to
/// show, and inventing one would be a guess). The caller decides how many samples to keep.
#[must_use]
pub fn sparkline(values: &[f32]) -> String {
    if values.is_empty() {
        return String::new();
    }
    let min = values.iter().copied().fold(f32::INFINITY, f32::min);
    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let span = max - min;
    values
        .iter()
        .map(|value| {
            let level = if span <= f32::EPSILON {
                0
            } else {
                (((value - min) / span) * 7.0).round().clamp(0.0, 7.0) as usize
            };
            SPARK_BLOCKS[level]
        })
        .collect()
}

/// `details_page_rows` plus the menu's in-memory trend (TASKS r89 T115). The trend lives in the
/// MENU process only: no file, no history command, and the tray has no text row to put it in.
#[must_use]
pub fn details_page_rows_with_trend(view: &View, t: &Text, trend: Option<&[f32]>) -> Vec<String> {
    let mut rows = details_page_rows(view, t);
    if view.reachable {
        let line = match trend {
            Some(samples) if samples.len() >= 2 => {
                format!("{}: {} (5 min)", t.trend_label, sparkline(samples))
            }
            _ => format!("{}: -", t.trend_label),
        };
        rows.push(line);
    }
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
mod tests;
