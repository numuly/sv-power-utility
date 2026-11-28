//! The shared PRESENTATION layer (TASKS r44 T19).
//!
//! The tray and the CLI must say the same thing the same way. This module owns the words and
//! the layout -- `View`, `Text`, the status line, the details rows and the tooltip line -- and
//! both surfaces render it. It is pure: no time, no I/O, no socket, no ksni.
//!
//! The tray keeps its timing (5 s tick, carry stamps), menu structure, icon and D-Bus; the CLI
//! keeps its dispatch and writers. Only "what to say" lives here.

use crate::Snapshot;
use crate::paths::tier_index;
use sv_core::policy::EppApplied;
use sv_core::{
    ControlMode, ControlRead, Intent, PolicySnapshot, PolicySource, Spp, TierRead, Turbo,
};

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
    /// TASKS r132 T228: the firmware switch has nothing to hand over (no acpi_call).
    pub firmware_inert_note: &'static str,
    /// `不适用` / `n/a`: a control that cannot act in this state.
    pub not_applicable: &'static str,
    pub recommended: &'static str,
    pub hot_word: &'static str,
    /// Labels; the separator printed after a label lives in `colon` (`: `).
    pub power_label: &'static str,
    /// `CPU` (a technical name, the same in both languages).
    pub cpu_label: &'static str,
    /// `机身` / `Body` (the skin surface temperature; older builds said `机身最热`/`Hottest`
    /// and named the hottest EC part, removed in r186 S2).
    pub hottest_label: &'static str,
    /// The PL regime words (technical, not translated): the details page's `limit:` cell.
    pub pl_vendor: &'static str,
    pub pl_cleared: &'static str,
    pub fan_label: &'static str,
    /// `手动风扇` / `manual fan` (the terminal composes `手动风扇 · 45 %`).
    pub manual_fan: &'static str,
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
    /// `托盘自启` / `Tray autostart` (the tray's LOGIN unit, TASKS r92 T120).
    pub tray_autostart_word: &'static str,
    /// `托盘` / `Tray`: the 3+2 fallback word (TASKS r102 T140).
    pub tray_word_short: &'static str,
    /// `固件` / `Firmware`: the 3+2 fallback word.
    pub menu_firmware_short: &'static str,
    /// The tail of the "turned off" note: the tray keeps running until logout.
    pub tray_autostart_off_note: &'static str,
    /// The 64-79 column short form of that tail (TASKS r95 T128).
    pub tray_autostart_off_short: &'static str,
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
    /// `状态未知` / `unknown` (the executor mode is neither live nor shadow).
    pub exec_unknown: &'static str,
    /// `已过期` / `expired` (only shown when the auto record is stale).
    pub stale_word: &'static str,
    /// TASKS r146 S1: the record comes from another boot (its age is not comparable).
    pub previous_boot: &'static str,
    /// TASKS r146 S1: no auto record at all.
    pub no_record: &'static str,
    /// `读数暂时不可用` / `readings unavailable` (the only row when unreachable).
    pub unreachable_readings: &'static str,
    /// `控制` / `Control` (the details page's control-mode row, TASKS r89 T111).
    pub control_label: &'static str,
    /// `由 sv 接管` / `managed by sv` (TASKS r95 T130).
    pub control_sv: &'static str,
    /// `由固件管理` / `managed by firmware`.
    pub control_firmware: &'static str,
    /// `(模式文件缺失)` / `(mode file missing)`; `paren_gap` goes before it (T130).
    pub mode_missing_note: &'static str,
    /// `(模式文件无效)` / `(mode file invalid)`.
    pub mode_invalid_note: &'static str,
    /// `电源` / `Power` (AC / battery / unknown).
    pub power_source_label: &'static str,
    /// `AC` (the power-source word; `battery` already exists).
    pub ac_word: &'static str,
    /// `EPP` (the OS-lever row: EPP personality + no_turbo).
    pub epp_label: &'static str,
    /// `睿频` / `Turbo` (TASKS r98 T132).
    pub turbo_label: &'static str,
    /// `电池关` / `battery`: the `[R]` state on battery (short grid-safe English word).
    pub turbo_battery: &'static str,
    /// `自动` / `auto`: the `[R]` auto state (lower case in English, unlike the tier word).
    pub turbo_auto: &'static str,
    /// `强制关` / `forced off`: an invalid mode file (TASKS r109 T152).
    pub turbo_forced_off: &'static str,
    /// `sv` (the product name; the auto tier is sv-managed, TASKS r108 T149).
    pub turbo_sv: &'static str,
    /// `睿频: 已请求开(约1秒生效)` -- the note after `r` (TASKS r98 T134).
    pub turbo_note_on: &'static str,
    pub turbo_note_off: &'static str,
    pub turbo_note_auto: &'static str,
    pub turbo_note_battery: &'static str,
    pub turbo_note_unknown: &'static str,
    /// `睿频: 自动档由 sv 管理(切到 2-4 再手动)` (TASKS r105 T145).
    pub turbo_note_auto_tier: &'static str,
    /// `睿频: mode 文件无效，已强制关，先重设 mode` (TASKS r109 T152).
    pub turbo_note_mode_invalid: &'static str,
    /// `由固件管理时不生效` / `takes no effect under firmware` (TASKS r51).
    pub tier_inert: &'static str,
    /// `mode 文件无效时不生效` / `takes no effect while the mode file is invalid`.
    pub tier_inert_invalid: &'static str,
    /// `需要 root: ` / `needs root: ` -- the menu's reply to a command it will not run.
    pub needs_root: &'static str,
    /// TASKS r138 S5: the dry-run note for the `t` toggle -- `[T]` must never write when the
    /// menu was started with `--dry-run`.
    pub tray_autostart_dry_on: &'static str,
    pub tray_autostart_dry_off: &'static str,
    /// TASKS r89 T114: the desktop notification a sentinel trip raises.
    pub trip_title: &'static str,
    /// The body template; `{}` is the trip time.
    pub trip_body: &'static str,
    /// TASKS r147 S1: `{}` is the allowlist prefix, `{}` the detected id. The
    /// `unsupported-platform` token is stable for scripts.
    pub platform_unsupported: &'static str,
    /// TASKS r147 S1: the model could not be read (fail-closed).
    pub platform_unknown: &'static str,
    /// TASKS r147 S1: `{id}` is the detected id (a drill started with `--force-platform`).
    pub platform_forced: &'static str,
    /// TASKS r148 S1: forced AND unsupported -- must say both, not just "forced".
    pub platform_forced_unsupported: &'static str,
    /// TASKS r147 S2: the tier row's dim reason on an unsupported platform.
    pub platform_blocked: &'static str,
    /// TASKS r175 S1: the plain exit note after five idle minutes in the interactive menu.
    pub menu_idle_exit: &'static str,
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
    firmware_toggle: "Firmware control",
    firmware_inert_note: "fan and power already belong to the firmware; this switch does not \
                         apply (use `sv firmware` to change who owns the CPU policy)",
    not_applicable: "n/a",
    recommended: "recommended",
    hot_word: "hot",
    power_label: "Power",
    cpu_label: "CPU",
    hottest_label: "Body",
    pl_vendor: "vendor (0xFF)",
    pl_cleared: "firmware eco table (~10 W, custom cap cleared)",
    fan_label: "Fan",
    manual_fan: "manual fan",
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
    tray_autostart_word: "Tray autostart",
    tray_word_short: "Tray",
    menu_firmware_short: "Firmware",
    tray_autostart_off_note: " (the tray keeps running; it will not start at next login)",
    tray_autostart_off_short: "(next login only)",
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
    exec_unknown: "unknown",
    stale_word: "expired",
    previous_boot: "previous boot",
    no_record: "no record",
    needs_root: "needs root: ",
    tray_autostart_dry_on: "[dry-run] would enable the tray autostart",
    tray_autostart_dry_off: "[dry-run] would disable the tray autostart",
    trip_title: "sv: thermal sentinel tripped",
    trip_body: "the fan was handed back to cool at {}",
    platform_unsupported: "unsupported-platform: this build drives {prefix}* only; detected {id}; nothing was written",
    platform_unknown: "platform-unknown: the model could not be read; nothing was written (fail-closed)",
    platform_forced: "forced platform {id}: drill only; the register meanings are still CF-SV1",
    platform_forced_unsupported: "forced platform {id}: not supported (this build drives {prefix}* only); a drill: the register meanings are still CF-SV1",
    platform_blocked: "unsupported platform: takes no effect",

    control_label: "Control",
    control_sv: "managed by sv",
    control_firmware: "managed by firmware",
    mode_missing_note: "(mode file missing)",
    mode_invalid_note: "(mode file invalid)",
    power_source_label: "Power source",
    ac_word: "AC",
    epp_label: "EPP",
    turbo_label: "Turbo",
    turbo_battery: "battery",
    turbo_auto: "auto",
    turbo_forced_off: "forced off",
    turbo_sv: "sv",
    turbo_note_on: "Turbo: on requested (applies in ~1 s)",
    turbo_note_off: "Turbo: off requested",
    turbo_note_auto: "Turbo: auto (follows the tier and power source)",
    turbo_note_battery: "Turbo: forced off on battery; plug in first",
    turbo_note_unknown: "Turbo: state unknown, not changed",
    turbo_note_auto_tier: "Turbo: the auto tier is managed by sv (pick tiers 2-4 to pin it)",
    turbo_note_mode_invalid: "Turbo: the mode file is invalid; turbo is forced off - set the mode again",
    unreachable_readings: "readings unavailable",
    tier_inert: "takes no effect under firmware",
    tier_inert_invalid: "takes no effect while the mode file is invalid",
    menu_idle_exit: "idle for 5 minutes, auto-exit",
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
    firmware_toggle: "由固件管理",
    firmware_inert_note: "风扇/功耗已由固件管，这个开关不适用; 要改 CPU 策略归属仍可用 sv firmware",
    not_applicable: "不适用",
    recommended: "推荐",
    hot_word: "热",
    needs_root: "需要 root: ",
    tray_autostart_dry_on: "[dry-run] 将打开托盘自启",
    tray_autostart_dry_off: "[dry-run] 将关闭托盘自启",
    trip_title: "sv: 温控哨兵已触发",
    trip_body: "风扇已交回 cool，时间 {}",
    platform_unsupported: "unsupported-platform: 本版本只支持 {prefix}*; 检测到 {id}; 未写入任何寄存器",
    platform_unknown: "platform-unknown: 无法读取机型; 未写入任何寄存器 (fail-closed)",
    platform_forced: "forced platform {id}: 仅演练, 寄存器含义仍是 CF-SV1",
    platform_forced_unsupported: "forced platform {id}: 不受支持 (本版本只支持 {prefix}*); 仅演练, 寄存器含义仍是 CF-SV1",
    platform_blocked: "不支持的平台: 不生效",

    control_label: "控制",
    control_sv: "由 sv 接管",
    control_firmware: "由固件管理",
    mode_missing_note: "(模式文件缺失)",
    mode_invalid_note: "(模式文件无效)",
    power_source_label: "电源",
    ac_word: "交流",
    epp_label: "EPP",
    turbo_label: "睿频",
    turbo_battery: "电池关",
    turbo_auto: "自动",
    turbo_forced_off: "强制关",
    turbo_sv: "sv",
    turbo_note_on: "睿频: 已请求开(约1秒生效)",
    turbo_note_off: "睿频: 已请求关",
    turbo_note_auto: "睿频: 自动(跟随档位/电源)",
    turbo_note_battery: "睿频: 电池上强制关，插电后再切",
    turbo_note_unknown: "睿频: 状态未知，未更改",
    turbo_note_auto_tier: "睿频: 自动档由 sv 管理(切到 2-4 再手动)",
    turbo_note_mode_invalid: "睿频: mode 文件无效，已强制关，先重设 mode",
    power_label: "功率",
    cpu_label: "CPU",
    hottest_label: "机身",
    pl_vendor: "vendor (0xFF)",
    pl_cleared: "固件 eco 表(约 10 W, 自定义上限已释放)",
    fan_label: "风扇",
    manual_fan: "手动风扇",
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
    tray_autostart_word: "托盘自启",
    tray_word_short: "托盘",
    menu_firmware_short: "固件",
    tray_autostart_off_note: "(本次托盘仍在运行，下次登录不启动)",
    tray_autostart_off_short: "(下次登录不启动)",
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
    exec_unknown: "状态未知",
    stale_word: "已过期",
    previous_boot: "上一开机",
    no_record: "无记录",
    unreachable_readings: "读数暂时不可用",
    tier_inert: "由固件管理时不生效",
    tier_inert_invalid: "mode 文件无效时不生效",
    menu_idle_exit: "空闲 5 分钟，自动退出",
};

impl Text {
    /// TASKS r95 T125: every user-facing COPY field in one slice, for the punctuation/CJK
    /// test. The three separators (`colon`, `clause_sep`, `paren_gap`) are not copy, and
    /// `paren_gap` is deliberately empty in Chinese; `tier_labels` is an array, not a field.
    #[must_use]
    pub fn copy_fields(&self) -> Vec<&'static str> {
        vec![
            self.manual,
            self.firmware,
            self.invalid,
            self.battery,
            self.quit,
            self.details,
            self.firmware_toggle,
            self.firmware_inert_note,
            self.not_applicable,
            self.recommended,
            self.hot_word,
            self.power_label,
            self.cpu_label,
            self.hottest_label,
            self.pl_vendor,
            self.pl_cleared,
            self.fan_label,
            self.manual_fan,
            self.skin,
            self.supply,
            self.fan_sv,
            self.fan_ec,
            self.fan_released,
            self.unknown,
            self.quiet,
            self.cool,
            self.menu_firmware,
            self.on_word,
            self.off_word,
            self.quit_short,
            self.tray_autostart_word,
            self.tray_word_short,
            self.menu_firmware_short,
            self.tray_autostart_off_note,
            self.tray_autostart_off_short,
            self.bad_choice,
            self.limit_label,
            self.spp_label,
            self.record_label,
            self.executor_label,
            self.normal,
            self.shadow,
            self.memory_label,
            self.charger_label,
            self.back_word,
            self.band_hint,
            self.exec_unknown,
            self.stale_word,
            self.unreachable_readings,
            self.control_label,
            self.control_sv,
            self.control_firmware,
            self.mode_missing_note,
            self.mode_invalid_note,
            self.power_source_label,
            self.ac_word,
            self.epp_label,
            self.turbo_label,
            self.turbo_battery,
            self.turbo_auto,
            self.turbo_sv,
            self.turbo_forced_off,
            self.turbo_note_on,
            self.turbo_note_off,
            self.turbo_note_auto,
            self.turbo_note_battery,
            self.turbo_note_unknown,
            self.turbo_note_auto_tier,
            self.turbo_note_mode_invalid,
            self.tier_inert,
            self.tier_inert_invalid,
            self.needs_root,
            self.trip_title,
            self.trip_body,
            self.platform_unsupported,
            self.platform_unknown,
            self.platform_forced,
            self.platform_forced_unsupported,
            self.platform_blocked,
        ]
    }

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

    /// TASKS r184 S2: the busy-core shape is an internal/diagnostic value, not a user-facing
    /// reading. `auto_cores` stays on the JSON/`--kv` paths but never reaches this sentence.
    fn auto_idle(&self, label: &str) -> String {
        if self.zh {
            format!("{}，现在空闲", self.auto_hold(label))
        } else {
            format!("{}, now idle", self.auto_hold(label))
        }
    }

    fn auto_load(&self, label: &str, load: &str, busy: Option<u8>) -> String {
        match (self.zh, busy) {
            (true, Some(busy)) => {
                format!("{}，负载 {load} W (忙闲 {busy}%)", self.auto_hold(label))
            }
            (false, Some(busy)) => {
                format!("{}, load {load} W (busy {busy}%)", self.auto_hold(label))
            }
            (true, None) => format!("{}，负载 {load} W (忙闲 --)", self.auto_hold(label)),
            (false, None) => format!("{}, load {load} W (busy --)", self.auto_hold(label)),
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

    /// TASKS r131 T227: the governor's OWN continuous curve holds the fan. The executor's
    /// claim is still `override:<n>` (it cannot know who wrote it), so the sentence must name
    /// the curve instead of calling the governor a human with a manual override.
    fn sv_curve_fan(&self, duty: u8) -> String {
        if self.zh {
            format!("风扇由 sv 曲线控制（{duty} %），档位和功耗上限照常")
        } else {
            format!("fan on sv's curve ({duty}%), tiers and PL still apply")
        }
    }

    fn manual_fan(&self, duty: u8) -> String {
        if self.zh {
            format!("风扇手动钉在 {duty} %，风扇曲线让位，档位和功耗上限照常")
        } else {
            format!(
                "fan pinned at {duty} %, the fan curve steps aside (tier and power cap still \
                 apply)"
            )
        }
    }

    /// TASKS r118 T193: the marker exists but the executor's claim does not confirm a duty.
    /// Saying "pinned at 0 %" would be a lie about a fan we cannot confirm.
    ///
    /// TASKS r158 S1: the state is also reached when only the `fan-source` RECORD says
    /// `manual` (no marker, no positive claim). Claiming "the marker is set" there invented
    /// evidence -- measured 18:23:42 and 18:55:08 with `/run/sv-sentinel/manual-fan` absent.
    /// The record-only shape says exactly what is known and treats it as unknown.
    fn manual_unconfirmed(&self, marker: bool) -> String {
        if self.zh {
            if marker {
                "手动标记在，但执行器报的不是手动占空比，无法确认".to_owned()
            } else {
                "来源记录说手动，但没有手动标记、也没有手动占空比（按未知处理）".to_owned()
            }
        } else if marker {
            "manual marker set; the executor reports no manual duty, override unconfirmed"
                .to_owned()
        } else {
            "the source record says manual, but neither the marker nor the executor confirms \
             it (unknown)"
                .to_owned()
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
            "由固件管风扇/功耗，睿频由 sv"
        } else {
            "firmware runs fan/PL, sv runs turbo"
        }
    }

    /// TASKS r95 T128: the one line printed instead of a menu on a terminal narrower than 64.
    #[must_use]
    pub fn too_narrow(&self, cols: usize) -> String {
        if self.zh {
            format!("终端太窄：需要 64 列（当前 {cols} 列）")
        } else {
            format!("too narrow: 64 columns needed (now {cols})")
        }
    }

    /// r131: what `sv` does instead of refusing on a narrow terminal -- it shows the same
    /// read-only page `sv overview` prints, so the command always answers.
    #[must_use]
    pub fn narrow_fallback(&self) -> &'static str {
        if self.zh {
            "只读概览；加宽到 64 列可用菜单"
        } else {
            "read-only overview; need 64 cols"
        }
    }

    fn executor_silent(&self) -> &'static str {
        if self.zh {
            "执行器没有响应"
        } else {
            "the executor is not responding"
        }
    }

    /// TASKS r130 T225: there is no acpi_call mailbox at all, so fan/power belong to the
    /// firmware. Plain words on purpose: this is read by a person, not a sysadmin.
    fn no_ec_writer_sentence(&self) -> &'static str {
        if self.zh {
            "未检测到 acpi_call · 风扇和功耗由固件接管; 档位只调 CPU 策略"
        } else {
            "acpi_call not found · fan and power are the firmware's; tiers only set the CPU \
             policy"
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

    /// TASKS r138 S4: the 7-13 W band is the normal steady state (hold `balanced`), not a
    /// pending read. The old copy said "reading the state" for most of the machine's life.
    fn auto_between(&self, label: &str, load: &str) -> String {
        if self.zh {
            format!("负载 {load} W 在死区，保持{}", self.tier_word(label))
        } else {
            format!(
                "load {load} W is in the dead band, holding the {}",
                self.tier_word(label)
            )
        }
    }

    /// TASKS r138 S4: no AC reading. The control path fails safe as if on battery; the
    /// sentence has to match that instead of claiming it is still reading.
    fn power_unknown(&self, label: &str) -> String {
        if self.zh {
            format!("电源状态未知，先按电池保持{}", self.tier_word(label))
        } else {
            format!(
                "power state unknown, holding the {} as on battery",
                self.tier_word(label)
            )
        }
    }

    /// TASKS r138 S4: our own acquisition at a load edge (the source record lags one tick).
    fn acquiring_fan(&self, duty: u8) -> String {
        if self.zh {
            format!("风扇刚拉到 {duty} %，来源记录下一拍更新")
        } else {
            format!("fan just moved to {duty}%, its source record is one tick behind")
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

/// TASKS r147 S1: the ONE platform sentence both surfaces use (terminal status/overview/menu
/// and the tray). `None` on a normal supported machine: the line is for exceptions only.
///
/// `unsupported-platform` / `platform-unknown` / `forced platform` are stable tokens.
#[must_use]
pub fn platform_notice(platform: &sv_core::platform::PlatformRead, t: &Text) -> Option<String> {
    if platform.forced {
        // TASKS r148 S1: a forced start on an UNSUPPORTED model must say BOTH ("not
        // supported" and "forced"), never let "forced" hide the unsupported fact.
        let text = if platform.supported == Some(false) {
            t.platform_forced_unsupported
        } else {
            t.platform_forced
        };
        return Some(
            text.replace("{id}", platform.id_text())
                .replace("{prefix}", sv_core::platform::SUPPORTED_PREFIX),
        );
    }
    match platform.supported {
        Some(true) => None,
        Some(false) => Some(
            t.platform_unsupported
                .replace("{prefix}", sv_core::platform::SUPPORTED_PREFIX)
                .replace("{id}", platform.id_text()),
        ),
        None => Some(t.platform_unknown.to_owned()),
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
    if !c_locale && let Some(list) = get("LANGUAGE") {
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
    /// TASKS r130 T225: the socket did not answer AND `/proc/acpi/call` does not exist.
    /// Money is on no controller at all, so the UI says whose the fan is instead of
    /// "executor unreachable". Defaulted to `false` so `Live`/`Broken` keep their sentence.
    pub no_ec_writer: bool,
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
    /// TASKS r141 S3: the duty the governor held when it published the source record. The
    /// claim and this can disagree by one tick at a load edge; `None` = an old file.
    pub fan_source_duty: Option<u8>,
    /// The auto controller's last measured load and reason (policy snapshot).
    pub auto_load: Option<f64>,
    /// TASKS r151: the CPU busy % the auto controller used (the threshold), so a 12 W
    /// single-thread machine does not look like it should be in performance.
    pub auto_busy: Option<u8>,
    /// TASKS r154: `busy_cores/ncpu` (e.g. `8/8`); `None` = old record.
    pub auto_cores: Option<String>,
    pub auto_reason: Option<String>,
    /// The record's provenance (missing/file/invalid).
    pub auto_source: Option<PolicySource>,
    /// How old the published record is (its own `boottime`), for `文件(3 s 前)`.
    pub auto_age: Option<u64>,
    /// TASKS r146 S1: why the auto record cannot be used (`auto-tier file invalid: ...`).
    /// `auto_source` alone lumps invalid/missing/other-boot/stale together.
    pub auto_error: Option<String>,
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
    /// TASKS r98 T135: the user's turbo override (`auto|on|off`). `mode=system` and battery
    /// ignore it; the menu labels those two states instead.
    pub turbo: sv_core::Turbo,
    /// TASKS r95 T129: the CPU package temperature (coretemp + TCPU), whole °C. `None` =
    /// unreadable; the surfaces print `-`. Read by the CLI/tray, never by the pure presenter.
    pub cpu_c: Option<i32>,
    /// TASKS r92 T120: the TRAY's login autostart (`sv-tray autostart`, a per-user unit),
    /// read once by the menu and refreshed after a toggle. `None` = unknown.
    /// NOT the machine's `sv autostart` (system units, root).
    pub tray_autostart: Option<bool>,
}

impl View {
    /// r184 S1: the on/off a manual tier actually has in force. `auto` is resolved from the
    /// effective tier through the same `epp_for` rule the governor uses, so a stale manual
    /// pin cannot highlight a state the lever is not in. The guard is not applied here: it is
    /// an in-memory safety correction, not a persisted tier choice.
    pub fn effective_turbo_onoff(&self) -> Turbo {
        let control = match self.control.name() {
            Some("sv") => ControlMode::Sv,
            _ => ControlMode::System,
        };
        let intent = self
            .tier
            .name()
            .and_then(|name| Intent::parse(name).ok())
            .unwrap_or(Intent::Auto);
        let tier = Spp::parse(&self.effective_tier).unwrap_or(Spp::Balanced);
        sv_core::policy::effective_turbo_onoff(
            control,
            intent,
            tier,
            self.on_ac.unwrap_or(false),
            self.turbo,
            PolicySource::File,
        )
    }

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
    ///
    /// TASKS r138 S4: deliberately NOT the max of every EC sensor. VR idles 10-15 C above
    /// the skin and memory/charger follow the workload, so a 14 W load (skin 31, VR 46)
    /// was shown as "watch the heat" -- a warning the governor itself would never act on.
    pub fn hot(&self) -> bool {
        let skin = ["skin1", "skin2"]
            .iter()
            .filter_map(|key| self.temps.get(*key).copied().flatten())
            .fold(None, |hottest: Option<f64>, celsius| {
                Some(hottest.map_or(celsius, |h| h.max(celsius)))
            });
        skin.is_some_and(|temp| temp >= 43.0)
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
            // TASKS r138 S4: `override:0` is the executor's way of saying "released"
            // (model.rs: not manual), so printing `0 %` invented a reading. Name the source
            // instead -- it is the only true thing left.
            if duty.parse::<u8>().is_ok_and(|duty| duty == 0) {
                return self.source_word(t).to_owned();
            }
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
                (Some(PolicySource::File), _) => {
                    format!("{}{}({curve})", t.fan_ec, t.paren_gap)
                }
                _ => t.unknown.to_owned(),
            };
        }
        // TASKS r138 S4: a bare `auto` claim (no curve named) is `Observed::Unknown`, not "the
        // EC curve". Claiming EC ownership from a protocol shape we do not trust is the same
        // "default pretending to be a fact" the source words fixed.
        t.unknown.to_owned()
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
            // TASKS r130 T225: no mailbox is not "the executor is silent", it is "the
            // firmware owns the fan" -- a different, calmer sentence.
            return if self.no_ec_writer {
                State::NoEcWriter
            } else {
                State::Unreachable
            };
        }
        if self.control.source == PolicySource::Invalid {
            return State::ModeInvalid;
        }
        if self.control.name() == Some("system") {
            return State::Firmware;
        }
        // TASKS r118 T193/T199: a positive `override:<n>` claim is a manual duty whether or
        // not the marker exists (a third party's `fan-speed`, or a marker the governor itself
        // dropped). With the marker but no confirming claim, say "unconfirmed" instead of
        // inventing `pinned at 0 %`.
        let claim_duty = self
            .claim
            .strip_prefix("override:")
            .and_then(|d| d.parse::<u8>().ok())
            .filter(|duty| *duty > 0);
        // TASKS r131 T227: the human's marker still wins over everything below.
        if self.manual {
            return claim_duty.map_or(State::ManualUnconfirmed, State::ManualFan);
        }
        if let Some(duty) = claim_duty {
            // TASKS r141 S3: MANUAL comes only from the human's marker (handled above) or a
            // `manual` fan source. A positive claim with a `continuous` record that names a
            // different duty, a `released` record, `ec`, or no record at all is "the source
            // is a tick behind" -- the load edge. The old code called every such state
            // "manual", which contradicted the journal.
            if self.fan_source == Some(sv_core::FanSource::Manual)
                && self.fan_source_source == Some(PolicySource::File)
            {
                return State::ManualFan(duty);
            }
            if self.fan_source == Some(sv_core::FanSource::Continuous)
                && self.fan_source_source == Some(PolicySource::File)
                && self
                    .fan_source_duty
                    .is_none_or(|source_duty| source_duty == duty)
            {
                return State::SvCurve(duty);
            }
            return State::Acquiring(duty);
        }
        // `auto:<curve>` with no duty: the governor's continuous claim at 0 % is the curve.
        if self.fan_source == Some(sv_core::FanSource::Continuous)
            && self.fan_source_source == Some(PolicySource::File)
        {
            return State::SvCurve(0);
        }
        if self.fan_source == Some(sv_core::FanSource::Manual) {
            return State::ManualUnconfirmed;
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
            busy: self.auto_busy,
        }
    }

    /// The terminal's status SENTENCE (TASKS r57): one complete sentence, no `·`, no
    /// parentheses, no arrow -- `自动保持平衡档，现在空闲`.
    #[must_use]
    pub fn status_sentence(&self, t: &Text) -> String {
        match self.state() {
            State::Unreachable => t.executor_silent().to_owned(),
            State::NoEcWriter => t.no_ec_writer_sentence().to_owned(),
            State::ModeInvalid => t.mode_invalid_sentence().to_owned(),
            State::Firmware => t.firmware_sleep_sentence().to_owned(),
            State::ManualFan(duty) => t.manual_fan(duty),
            State::SvCurve(duty) => t.sv_curve_fan(duty),
            State::Acquiring(duty) => t.acquiring_fan(duty),
            State::ManualUnconfirmed => t.manual_unconfirmed(self.manual),
            State::TierInvalid => t.tier_invalid_sentence().to_owned(),
            State::Battery => t.battery_hold(t.tier_labels[1]),
            State::BatteryManual(name) => t.battery_manual(&self.tier_label(&name, t)),
            State::Fixed(name) => t.fixed_manual(&self.tier_label(&name, t)),
            State::Auto { reason, load, busy } => {
                let label = self.effective_label(t);
                let load = load.map_or_else(|| "-".to_owned(), |w| format!("{w:.1}"));
                match reason.as_str() {
                    "load (entry pending)" => t.auto_up(&load, t.tier_labels[3]),
                    "idle (exit pending)" => t.auto_down(&load, t.tier_labels[2]),
                    "load" => t.auto_load(&label, &load, busy),
                    "idle" => t.auto_idle(&label),
                    "hold (no power)" => t.hold_no_power(&label),
                    "hold (sensor lost)" => t.hold_sensor(&label),
                    // TASKS r138 S4: 7-13 W is the normal steady state, not "reading".
                    "between" => t.auto_between(&label, &load),
                    // `battery` with an unknown AC state is the fail-safe branch (the control
                    // path already treats it as battery); say so instead of "reading".
                    "battery" if self.on_ac.is_none() => t.power_unknown(&label),
                    // `battery` while the AC reading says on-AC, and any reason this build
                    // does not know: hold the tier and say that, never "reading".
                    _ => t.auto_hold(&label),
                }
            }
        }
    }

    /// TASKS r146 S1: the details record row, or `None` for a FRESH record. r192 S1: this row
    /// diagnoses the AUTO controller's record, so a manual tier must not show a meaningless
    /// `记录: 无记录`.
    fn record_row(&self, t: &Text) -> Option<String> {
        if self.tier.name() != Some("auto") || self.control.name() != Some("sv") {
            return None;
        }
        let source = self.auto_source?;
        let value = match source {
            PolicySource::File => return None,
            // Another boot (the classifier's reason) has no comparable age.
            PolicySource::Missing => t.no_record.to_owned(),
            PolicySource::Invalid => {
                let error = self.auto_error.as_deref().unwrap_or("");
                if error.contains("different boot") {
                    t.previous_boot.to_owned()
                } else if error.contains("stale") {
                    self.auto_age.map_or_else(
                        || t.stale_word.to_owned(),
                        |age| format!("{} ({age}s)", t.stale_word),
                    )
                } else {
                    // The raw reason is the honest answer ("missing tier", "no boot_id", ...).
                    error.to_owned()
                }
            }
        };
        Some(View::detail_row(t, t.record_label, &value))
    }

    /// TASKS r95 T129: the CPU package temperature in whole °C, `-` when unreadable.
    fn cpu_text(&self) -> String {
        self.cpu_c
            .map_or_else(|| "-".to_owned(), |celsius| format!("{celsius} °C"))
    }

    /// TASKS r95 T129: the hottest valid EC sensor and its user-facing part. Ties keep the
    /// fixed order `skin1 > skin2 > vr > memory > charger1`; all invalid -> `None`.
    #[must_use]
    pub fn hottest_part(&self, t: &Text) -> Option<(&'static str, f64)> {
        let order = [
            ("skin1", t.skin),
            ("skin2", t.skin),
            ("vr", t.supply),
            ("memory", t.memory_label),
            ("charger1", t.charger_label),
        ];
        let mut best: Option<(&'static str, f64)> = None;
        for (key, part) in order {
            if let Some(Some(celsius)) = self.temps.get(key)
                && best.is_none_or(|(_, hottest)| *celsius > hottest)
            {
                best = Some((part, *celsius));
            }
        }
        best
    }

    /// r186 S2: the body row is the skin surface temperature only (the hotter of skin1/skin2),
    /// with no part name. `hottest_part()` stays for diagnostics/tests but never enters text.
    fn hottest_text(&self, _t: &Text) -> String {
        let skin = [self.temps.get("skin1"), self.temps.get("skin2")]
            .into_iter()
            .flatten()
            .filter_map(|value| *value)
            .fold(None::<f64>, |best, celsius| {
                Some(best.map_or(celsius, |current| current.max(celsius)))
            });
        skin.map_or_else(|| "-".to_owned(), |celsius| format!("{celsius:.0} °C"))
    }

    /// TASKS r95 T124: the details table's left values, with no label prefix.
    fn power_value(&self) -> String {
        self.power_w.map_or_else(
            || "-".to_owned(),
            |watts| match self.power_band() {
                // The DETAILS row keeps the plain range: the two-column table is aligned on
                // labels, and the hint lives on the overview/tooltip reading (TASKS r146).
                Some((low, high)) => format!("{watts:.1} W ({low}-{high} W)"),
                None => format!("{watts:.1} W"),
            },
        )
    }

    fn fan_value(&self, t: &Text) -> String {
        if self.reachable {
            self.fan_summary(t)
        } else {
            "-".to_owned()
        }
    }

    /// `17/17 W`, `vendor (0xFF)`, `固件 eco 表(约 10 W, 自定义上限已释放)` or `-` (TASKS r66 T81).
    fn limit_value(&self, t: &Text) -> String {
        match (self.pl_mode.as_deref(), self.limits) {
            (Some("vendor"), _) => t.pl_vendor.to_owned(),
            (Some("none"), None) => t.pl_cleared.to_owned(),
            (_, Some((pl1, pl2))) => format!("{pl1}/{pl2} W"),
            (_, None) => "-".to_owned(),
        }
    }

    fn spp_value(&self, t: &Text) -> String {
        self.spp
            .as_deref()
            .map(|name| match name {
                "power-saver" | "balanced" | "performance" => self.tier_label(name, t),
                other => other.to_owned(),
            })
            .unwrap_or_else(|| t.invalid.to_owned())
    }

    /// TASKS r95 T130: who manages the machine, plus the mode file's state only when it is
    /// missing or invalid. `sv` is a product name, so it is not translated.
    fn control_value(&self, t: &Text) -> String {
        let managed = if self.control.name() == Some("system") {
            t.control_firmware
        } else {
            t.control_sv
        };
        match self.control.source {
            PolicySource::File => managed.to_owned(),
            PolicySource::Missing => format!("{managed}{}{}", t.paren_gap, t.mode_missing_note),
            PolicySource::Invalid => {
                format!("{}{}{}", t.unknown, t.paren_gap, t.mode_invalid_note)
            }
        }
    }

    /// TASKS r98 T134: the `[R]` state word. r186 S1 gave manual tiers back the on/off choice
    /// on battery, so only the auto tier / mode=system / unknown power keep the old battery
    /// or `?` word; a manual tier shows the effective on/off even when unplugged.
    #[must_use]
    pub fn turbo_word(&self, t: &Text) -> &'static str {
        if self.control.source == PolicySource::Invalid {
            return t.turbo_forced_off;
        }
        let sv_manual = self.control.name() == Some("sv")
            && self.tier.name().is_some_and(|name| name != "auto");
        if self.on_ac == Some(false) && !sv_manual {
            return t.turbo_battery;
        }
        // TASKS r132 T228: a dark machine can still cycle turbo (a policy file plus the
        // die-only line), so the label must not claim the state is unknown -- the same rule
        // as `run_turbo`/the tray's `turbo_action`.
        if (!self.reachable && !self.no_ec_writer) || self.on_ac.is_none() {
            return "?";
        }
        // TASKS r105 T145: on the auto tier sv manages turbo; a manual on/off is preserved
        // in the file but does not label the lever.
        if self.control.name() == Some("sv") && self.tier.name() == Some("auto") {
            return t.turbo_sv;
        }
        // r190 S1: on battery a manual tier's real state is the effective on/off, not
        // "battery" -- the user may have explicitly opened turbo there.
        if sv_manual && self.on_ac == Some(false) {
            return match self.effective_turbo_onoff() {
                sv_core::Turbo::On => t.on_word,
                _ => t.off_word,
            };
        }
        match self.turbo {
            sv_core::Turbo::Auto => t.turbo_auto,
            sv_core::Turbo::On => t.on_word,
            sv_core::Turbo::Off => t.off_word,
        }
    }

    fn power_source_value(&self, t: &Text) -> String {
        match self.on_ac {
            Some(true) => t.ac_word,
            Some(false) => t.battery,
            None => t.unknown,
        }
        .to_owned()
    }

    fn lever_value(&self, t: &Text) -> String {
        self.epp.as_deref().unwrap_or(t.unknown).to_owned()
    }

    /// TASKS r98 T132: the lever's turbo half on its own row. `no_turbo=1` is off, 0 is on;
    /// anything else (or a missing value) is unknown, never a guess.
    fn turbo_lever_value(&self, t: &Text) -> String {
        match self.no_turbo {
            Some(0) => t.on_word.to_owned(),
            Some(1) => t.off_word.to_owned(),
            _ => t.unknown.to_owned(),
        }
    }

    fn executor_value(&self, t: &Text) -> String {
        match self.exec_mode.as_str() {
            "live" => t.normal,
            "shadow" => t.shadow,
            _ => t.exec_unknown,
        }
        .to_owned()
    }

    fn skin_value(&self) -> String {
        format!(
            "{}/{} °C",
            self.temp_or_dash("skin1"),
            self.temp_or_dash("skin2")
        )
    }

    fn supply_value(&self) -> String {
        format!("{} °C", self.temp_or_dash("vr"))
    }

    fn memory_value(&self) -> String {
        format!("{} °C", self.temp_or_dash("memory"))
    }

    fn charger_value(&self) -> String {
        format!("{} °C", self.temp_or_dash("charger1"))
    }

    /// TASKS r95 T124: the widest `label + ": "` in this language (zh 12, en 16).
    fn label_width(t: &Text) -> usize {
        [
            t.power_label,
            t.cpu_label,
            t.fan_label,
            t.limit_label,
            t.control_label,
            t.spp_label,
            t.power_source_label,
            t.epp_label,
            t.turbo_label,
            t.executor_label,
        ]
        .iter()
        .map(|label| display_width(label) + display_width(t.colon))
        .max()
        .unwrap_or(0)
    }

    /// TASKS r95 T124: `COLUMN2` = the widest left cell among the four rows that have a
    /// right column, plus two (zh 28, en 34).
    fn column2(&self, t: &Text) -> usize {
        // TASKS r95 T124: fixed per language (zh 28, en 34), i.e. the widest left cell of
        // the design (`EC curve (quiet)` in English) plus two. A shorter value (a percentage
        // fan) must not make the right-hand column jump around.
        if t.zh { 28 } else { 34 }
    }

    /// TASKS r95 T124: the widest right-hand `label + ": "` (zh 6, en 9).
    fn label2_width(t: &Text) -> usize {
        if t.zh { 6 } else { 9 }
    }

    fn left_cell(t: &Text, label: &str, value: &str, column: usize) -> String {
        // `colon` already carries its trailing space; when the label is the widest, pad is 0.
        let pad = column.saturating_sub(display_width(label) + display_width(t.colon));
        format!("{label}{}{}{value}", t.colon, " ".repeat(pad))
    }

    /// One details row without a right column.
    fn detail_row(t: &Text, label: &str, value: &str) -> String {
        Self::left_cell(t, label, value, Self::label_width(t))
    }

    /// One details row with a right column (TASKS r95 T124).
    fn detail_row2(
        &self,
        t: &Text,
        label: &str,
        value: &str,
        label2: &str,
        value2: &str,
    ) -> String {
        let column2 = self.column2(t);
        let label_w = Self::label_width(t);
        let label2_w = Self::label2_width(t);
        let left = Self::left_cell(t, label, value, label_w);
        let pad = column2.saturating_sub(display_width(&left)).max(2);
        let right = Self::left_cell(t, label2, value2, label2_w);
        format!("{left}{}{right}", " ".repeat(pad))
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

/// TASKS r132 T228: with no acpi_call the firmware already owns fan/PL, so the
/// "firmware control" switch has nothing left to hand over -- it would only change who owns
/// EPP/turbo, which its label does not say. Both UIs ask THIS, so they cannot disagree.
/// `None` means the switch is meaningful (Live or Broken, including on battery).
#[must_use]
pub fn firmware_inert(view: &View, t: &Text) -> Option<&'static str> {
    view.no_ec_writer.then_some(t.firmware_inert_note)
}

/// Whether the FIRMWARE owns the machine, i.e. the tray's "firmware" checkbox is checked.
///
/// TASKS r118 T199: one answer for both UIs. A `mode` file that is INVALID is displayed as
/// firmware because the governor falls back to `system` -- that is the truth, and it is also
/// why a click there must REPAIR to `system` rather than open the closed loop from an error
/// state. A MISSING file is the normal default `system`, so its click writes `sv` like any
/// other valid `system`.
#[must_use]
pub fn firmware_on(control: &ControlRead) -> bool {
    control.source == PolicySource::Invalid || control.name() == Some("system")
}

/// The mode file content a click on the firmware toggle must write (TASKS r118 T199).
#[must_use]
pub fn firmware_toggle_write(control: &ControlRead) -> &'static str {
    if control.source == PolicySource::Invalid {
        // Repair, do not hand a broken policy over to the closed loop.
        "system"
    } else if control.name() == Some("sv") {
        "system"
    } else {
        "sv"
    }
}

/// The state classification behind the status sentence.
enum State {
    Unreachable,
    /// TASKS r130 T225: no socket answer and no `/proc/acpi/call` -- the firmware's machine.
    NoEcWriter,
    ModeInvalid,
    Firmware,
    ManualFan(u8),
    /// TASKS r131 T227: the governor's own continuous curve holds the fan at `n` percent.
    SvCurve(u8),
    /// TASKS r138 S4: the governor just wrote `override:<n>` at a load edge; the published
    /// fan source is still last tick's `released`, so this is NOT a manual takeover.
    Acquiring(u8),
    /// TASKS r118 T193: the manual marker is set but the executor's claim confirms no duty.
    ManualUnconfirmed,
    TierInvalid,
    Battery,
    /// On battery with a MANUAL tier: the tier still applies, under the battery cap.
    BatteryManual(String),
    Fixed(String),
    Auto {
        reason: String,
        load: Option<f64>,
        busy: Option<u8>,
    },
}

/// The four reading VALUES (power, CPU, hottest EC part, fan). `-` when the executor is unreachable
/// or a value is missing; the band only with an effective tier.
fn readings(view: &View, t: &Text) -> [String; 4] {
    readings_with_power_hint(view, t, true)
}

/// The four cells. `power_hint` is true for the terminal surfaces (`sv overview`, the menu
/// page): they have room for the settable band. The tray passes false (TASKS r173 S2).
fn readings_with_power_hint(view: &View, t: &Text, power_hint: bool) -> [String; 4] {
    let power = if view.reachable {
        view.power_w.map_or_else(
            || "-".to_owned(),
            |watts| match view.power_band() {
                Some((low, high)) if power_hint => {
                    format!("{watts:.1} W ({low}-{high} W {})", t.band_hint)
                }
                _ => format!("{watts:.1} W"),
            },
        )
    } else {
        "-".to_owned()
    };
    // TASKS r133 T229: the CPU package temperature is a LOCAL sysfs read, so it survives an
    // unreachable executor. Power/hottest/fan really come from the EC and stay `-`.
    let cpu = view.cpu_text();
    let hottest = if view.reachable {
        view.hottest_text(t)
    } else {
        "-".to_owned()
    };
    let fan = if view.reachable {
        view.fan_summary(t)
    } else {
        "-".to_owned()
    };
    [power, cpu, hottest, fan]
}

/// The four reading rows (TASKS r95 T129): always `label: value`, with the values aligned by
/// padding after the colon to the longest label of the language. The menu page, `sv overview`
/// and the tray's details all go through here.
#[must_use]
pub fn readings_rows(view: &View, t: &Text) -> Vec<String> {
    let [power, cpu, hottest, fan] = readings(view, t);
    let labels = [t.power_label, t.cpu_label, t.hottest_label, t.fan_label];
    let width = labels
        .iter()
        .map(|label| display_width(label))
        .max()
        .unwrap_or(0);
    labels
        .iter()
        .zip([power, cpu, hottest, fan])
        .map(|(label, value)| {
            let pad = width.saturating_sub(display_width(label));
            format!("{label}{}{}{value}", t.colon, " ".repeat(pad))
        })
        .collect()
}

/// The tray's four reading rows (TASKS r173 S2): `label: value` using the shared colon (it
/// already carries the single trailing space) and NO `display_width` padding. The tray renders
/// proportional text, where the terminal's column alignment looks ragged. The power cell also
/// drops the settable-band hint; the terminal's `readings_rows` keeps both.
#[must_use]
pub fn tray_readings_rows(view: &View, t: &Text) -> Vec<String> {
    let [power, cpu, hottest, fan] = readings_with_power_hint(view, t, false);
    let labels = [t.power_label, t.cpu_label, t.hottest_label, t.fan_label];
    labels
        .iter()
        .zip([power, cpu, hottest, fan])
        .map(|(label, value)| format!("{label}{}{value}", t.colon))
        .collect()
}

/// The tray's five rows (TASKS r58/r61, r95 T129, r173 S2): the SAME status sentence the
/// tooltip and the terminal show, FIRST (no `状态:` label), then the four tray readings.
#[must_use]
pub fn details_rows(view: &View, t: &Text) -> Vec<String> {
    let mut rows = vec![view.status_text(t)];
    rows.extend(tray_readings_rows(view, t));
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
    // TASKS r102 T140: the state sentence is the menu's bold line; a hot tail keeps the
    // danger ink. `strip_ansi` is still exactly the plain sentence.
    match view.hot_suffix(t) {
        Some(suffix) => format!("{}{}", Ink::Bold.paint(&value), Ink::Danger.paint(suffix)),
        None => Ink::Bold.paint(&value),
    }
}

/// The tooltip: the SAME plain sentence the terminal's status row shows (TASKS r59),
/// including `，注意过热`; the tooltip cannot carry colour, so this is always plain.
#[must_use]
pub fn tooltip_line(view: &View, t: &Text) -> String {
    view.status_text(t)
}

/// TASKS r105 T146: the details' EPP/turbo rows show what the applier actually read back
/// (`epp-applied`), not sv's inferred lever, whenever that record is `ok`/`delegated` and both
/// values parse. Anything else falls back to the inferred pair.
fn applied_lever(
    applied: Option<EppApplied>,
    actual_no_turbo: Option<&str>,
    actual_epp: Option<&str>,
    inferred: (u8, &'static str),
) -> (u8, String) {
    if matches!(applied, Some(EppApplied::Ok | EppApplied::Delegated)) {
        let no_turbo = actual_no_turbo.and_then(|value| value.trim().parse::<u8>().ok());
        let epp = actual_epp.map(str::trim).filter(|value| !value.is_empty());
        if let (Some(no_turbo), Some(epp)) = (no_turbo, epp) {
            return (no_turbo, epp.to_owned());
        }
    }
    (inferred.0, inferred.1.to_owned())
}

/// Build the display view from the TWO existing reads (the same `Snapshot` + policy snapshot
/// the tray already takes), plus the locally-read PPD profile (the CLI reads it; the tray
/// passes `None` -- it never shows that row). Pure: no clock, no I/O.
#[must_use]
pub fn view(snapshot: &Snapshot, policy: &PolicySnapshot, spp: Option<String>) -> View {
    let display_lever = applied_lever(
        policy.epp_applied,
        policy.epp_actual_no_turbo.as_deref(),
        policy.epp_actual_epp.as_deref(),
        policy.lever(),
    );
    View {
        limits: snapshot.limits(),
        pl_mode: snapshot.pl_mode().map(str::to_owned),
        spp,
        exec_mode: snapshot.mode().to_owned(),
        // TASKS r105 T146: prefer the applier's read-back; fall back to the inferred lever.
        no_turbo: Some(display_lever.0),
        epp: Some(display_lever.1),
        // The CLI/tray fill these in (TASKS r95 T129 / r92 T120); the presenter is pure.
        turbo: policy.turbo,
        cpu_c: None,
        tray_autostart: None,
        claim: snapshot.claim().to_owned(),
        tier: policy.tier_read(),
        effective_tier: snapshot
            .effective_tier()
            .map_or_else(|| policy.effective_tier.name().to_owned(), str::to_owned),
        control: policy.control_read(),
        t_max: snapshot.max_temp(),
        reachable: true,
        error: String::new(),
        // A snapshot that decoded is by definition the `Live` case (TASKS r130 T225); the
        // two Err construction points set this.
        no_ec_writer: false,
        power_w: snapshot.power_w(),
        temps: snapshot.temperatures().clone(),
        on_ac: policy.on_ac,
        manual: matches!(policy.manual_fan, sv_core::ManualFanState::Active),
        fan_source: policy.fan_source,
        fan_source_source: Some(policy.fan_source_source),
        fan_source_duty: policy.fan_source_duty,
        auto_load: policy.auto_load,
        auto_busy: policy.auto_busy,
        auto_cores: policy.auto_cores.clone(),
        auto_reason: policy.auto_reason.clone(),
        auto_source: Some(policy.auto_source),
        auto_age: policy.auto_age,
        auto_error: policy.auto_error.clone(),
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
pub enum Ink {
    /// The current state: the tier, the selected menu cell, the firmware switch when on.
    Accent,
    /// Hot or unreachable -- nothing else.
    Danger,
    /// Numbers, so the accent stays the thing the eye lands on.
    Dim,
    /// The menu's status sentence (TASKS r102 T140).
    Bold,
}

impl Ink {
    fn code(self) -> &'static str {
        match self {
            // Bright cyan + bold (TASKS r46, brightened in r47 T28).
            Ink::Accent => "96;1",
            // Bright red + bold, the only two states that need attention (r47 T28).
            Ink::Danger => "91;1",
            Ink::Dim => "2",
            Ink::Bold => "1",
        }
    }

    pub fn paint(self, text: &str) -> String {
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
        // TASKS r146 S1: in the firmware 0xFF regime or after a hand-back the shown range
        // is NOT what the tier can set (`sv pl` would leave 0xFF first), so name the regime
        // on the Limit row and do not print a settable band here.
        if matches!(self.pl_mode.as_deref(), Some("vendor" | "none")) {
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

/// `sv overview`'s payload (TASKS r55): the `状态:` row and the four reading rows,
/// un-indented. The CLI adds the indent (or the JSON envelope).
#[must_use]
pub fn overview(view: &View, t: &Text) -> (String, Vec<String>) {
    (status_row(view, t, Style::plain()), readings_rows(view, t))
}

/// The five lines `sv overview` prints: the status sentence and the four readings, two-space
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

/// The details page's rows (TASKS r62): a labeled two-column table. Eight rows normally, a
/// ninth only when the auto record cannot be used (invalid/missing/other-boot/stale, each
/// named), and two rows when the executor is unreachable (the LOCAL CPU reading plus
/// `读数暂时不可用`). The page handles the height change.
#[must_use]
pub fn details_page_rows(view: &View, t: &Text) -> Vec<String> {
    if !view.reachable {
        // TASKS r146 S1: the CPU package temperature is a LOCAL sysfs read and survives an
        // unreachable executor (the readings row already keeps it). Replacing the whole
        // table with one sentence threw that away.
        return vec![
            View::detail_row(t, t.cpu_label, &view.cpu_text()),
            t.unreachable_readings.to_owned(),
        ];
    }
    // TASKS r95 T124: four rows with a right column (the EC sensors), then one fact per
    // row. No `，` joins, and no separate "hottest" summary row: CPU is its own reading and
    // every EC sensor keeps its own cell.
    let mut rows = vec![
        view.detail_row2(
            t,
            t.power_label,
            &view.power_value(),
            t.skin,
            &view.skin_value(),
        ),
        view.detail_row2(
            t,
            t.cpu_label,
            &view.cpu_text(),
            t.supply,
            &view.supply_value(),
        ),
        view.detail_row2(
            t,
            t.fan_label,
            &view.fan_value(t),
            t.memory_label,
            &view.memory_value(),
        ),
        view.detail_row2(
            t,
            t.limit_label,
            &view.limit_value(t),
            t.charger_label,
            &view.charger_value(),
        ),
        View::detail_row(t, t.control_label, &view.control_value(t)),
        View::detail_row(t, t.spp_label, &view.spp_value(t)),
        View::detail_row(t, t.power_source_label, &view.power_source_value(t)),
        View::detail_row(t, t.epp_label, &view.lever_value(t)),
        View::detail_row(t, t.turbo_label, &view.turbo_lever_value(t)),
        View::detail_row(t, t.executor_label, &view.executor_value(t)),
    ];
    // TASKS r146 S1: `auto_source` alone lumps invalid / missing / other-boot / stale into
    // one sentence. Say which one, from `auto_error`/`auto_age`.
    if let Some(row) = view.record_row(t) {
        rows.push(row);
    }
    rows
}

/// r199 C4: the ONE column width shared by the menu row and the details `[D]/[Q]` row.
/// Both pages must compute `[Q]` at the same offset or it jumps sideways on `d`.
fn menu_column_width(view: &View, t: &Text) -> usize {
    let fw_label = t.menu_firmware_short;
    let tray_label = t.tray_word_short;
    let fw_inert = firmware_inert(view, t).is_some();
    let fw_state = if fw_inert {
        t.not_applicable
    } else if view.control.source == PolicySource::Invalid {
        t.invalid
    } else if view.control.name() == Some("system") {
        t.on_word
    } else {
        t.off_word
    };
    let tray_state = match view.tray_autostart {
        Some(true) => t.on_word,
        Some(false) => t.off_word,
        None => "?",
    };
    let fw = |state: &str| format!("[F] {fw_label}{}({state})", t.paren_gap);
    let tray = |state: &str| format!("[T] {tray_label}{}({state})", t.paren_gap);
    let turbo = |state: &str| format!("[R] {}{}({state})", t.turbo_label, t.paren_gap);
    let action_max = |cells: &[String]| {
        cells
            .iter()
            .map(|cell| display_width(cell))
            .max()
            .unwrap_or(0)
    };
    let col0 = action_max(&[fw(fw_state), fw(t.on_word), fw(t.off_word)]);
    let col1 = action_max(&[
        tray(tray_state),
        tray(t.on_word),
        tray(t.off_word),
        tray("?"),
    ]);
    let col2 = action_max(&[
        turbo(t.turbo_auto),
        turbo(t.on_word),
        turbo(t.off_word),
        turbo(t.turbo_battery),
        turbo("?"),
    ]);
    let tier_width =
        |index: usize| display_width(&format!("[{}] {}", index + 1, t.tier_labels[index])) + 3;
    [col0, col1, col2, 0]
        .iter()
        .enumerate()
        .map(|(index, action)| tier_width(index).max(*action))
        .max()
        .unwrap_or(0)
        + 2
}

/// The details page's key row: `[D] 返回` under `[1]`, `[Q] 退出` under `[2]` -- the same
/// row shape and SAME column width as the menu page (r199 C4).
#[must_use]
pub fn details_menu_row(view: &View, t: &Text) -> String {
    let column = menu_column_width(view, t);
    let back = format!("[D] {}", t.back_word);
    let quit = format!("[Q] {}", t.quit_short);
    let mut row = String::from("  ");
    row.push_str(&back);
    row.push_str(&" ".repeat(column.saturating_sub(display_width(&back))));
    row.push_str(&quit);
    row.trim_end().to_owned()
}

/// The four tier columns' widths (the marker slot included; the last has no trailing gap).
/// `gap` is 2 normally and 1 only when a narrow terminal needs it (TASKS r95 T128).
fn tier_columns(t: &Text, gap: usize) -> [usize; 4] {
    let mut widths = [0usize; 4];
    for (index, label) in t.tier_labels.iter().enumerate() {
        // One space plus a reserved one-cell marker slot (`●` or blank) after every label.
        widths[index] = display_width(&format!("[{}] {label}", index + 1)) + 3 + gap;
    }
    widths[3] = widths[3].saturating_sub(gap);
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

/// The menu's three action rows (TASKS r102 T140): tiers, `[F]/[T]/[R]`, `[D]/[Q]`.
///
/// On a wide enough terminal the action rows share the tier columns: `[F]` under `[1]`,
/// `[T]` under `[2]`, `[R]` under `[3]` on the first row; `[D]` under `[1]` and `[Q]` under
/// `[2]` on the second. The zh layout fits 68 cells and
/// the English one (compact action words) 83; below that, the 3+2 fallback puts
/// `[F]/[T]/[R]` on one row and `[D]/[Q]` on the next with compact words. The tier row itself
/// keeps its own 46/64-cell grid in the fallback.
#[must_use]
pub fn menu_lines(view: &View, t: &Text, style: Style) -> Vec<String> {
    menu_lines_in(view, t, style, 80)
}

/// [`menu_lines`] for a terminal of `width` display cells.
#[must_use]
pub fn menu_lines_in(view: &View, t: &Text, style: Style, width: usize) -> Vec<String> {
    menu_lines_platform(view, t, style, width, false)
}

/// [`menu_lines_in`] with the platform gate: `blocked` dims the tier row and hides its
/// marker (TASKS r147 S2). The menu still refuses the key in `act`; this is the visual half.
#[must_use]
pub fn menu_lines_platform(
    view: &View,
    t: &Text,
    style: Style,
    width: usize,
    blocked: bool,
) -> Vec<String> {
    let inert = if blocked {
        tier_inert(view, t).or(Some(t.platform_blocked))
    } else {
        tier_inert(view, t)
    };
    // TASKS r132 T228: a dark machine shows `(不适用)` instead of on/off -- the switch
    // cannot hand over a fan the firmware already owns.
    let fw_inert = firmware_inert(view, t).is_some();
    let current = if inert.is_none() {
        view.tier.name().map(tier_index)
    } else {
        None
    };
    let cells: Vec<(String, &str)> = t
        .tier_labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            // Reserved three-cell slot: two spaces then the marker (or three blanks).
            let marker = if current == Some(index) {
                "  ●"
            } else {
                "   "
            };
            (format!("[{}] {label}", index + 1), marker)
        })
        .collect();

    let tier_row = |gap: usize| {
        let widths = tier_columns(t, gap);
        let mut line = String::from("  ");
        for (index, (cell, marker)) in cells.iter().enumerate() {
            let used = display_width(cell) + display_width(marker);
            let pad = " ".repeat(widths[index].saturating_sub(used));
            let selected = current == Some(index);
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

    let (firmware_state, tray_state) = (
        if view.control.source == PolicySource::Invalid {
            t.invalid
        } else if view.control.name() == Some("system") {
            t.on_word
        } else {
            t.off_word
        },
        match view.tray_autostart {
            Some(true) => t.on_word,
            Some(false) => t.off_word,
            None => "?",
        },
    );
    let turbo_state = view.turbo_word(t);
    // r192 S2: one vocabulary everywhere -- short action labels only. The long names stay
    // in `sv help`/details, never in the fixed-width menu grid.
    let parts = || {
        let fw_label = t.menu_firmware_short;
        let fw_state = if fw_inert {
            t.not_applicable
        } else {
            firmware_state
        };
        let tray_label = t.tray_word_short;
        (
            format!("[F] {fw_label}{}({fw_state})", t.paren_gap),
            format!("[T] {tray_label}{}({tray_state})", t.paren_gap),
            format!("[R] {}{}({turbo_state})", t.turbo_label, t.paren_gap),
            format!("[D] {}", t.details),
            format!("[Q] {}", t.quit_short),
            fw_label,
            tray_label,
        )
    };

    // The 4+1 aligned layout: columns are as wide as the tier cell OR the widest action
    // cell that lands there, plus the two-cell gap. `[Q]` starts the second row's `[2]`.
    let build_aligned = || {
        let (f, tr, r, d, q, _, _) = parts();
        // r199 C4: the details `[D]/[Q]` row uses this very same width helper, so `[Q]`
        // cannot jump sideways when the user flips between the two pages.
        let column = menu_column_width(view, t);
        let widths = [column; 4];
        let mut starts = [2usize; 4];
        for index in 1..4 {
            starts[index] = starts[index - 1] + widths[index - 1];
        }

        // Tier row padded to those starts (the last cell is trimmed).
        let mut tier = String::from("  ");
        for (index, (cell, marker)) in cells.iter().enumerate() {
            let selected = current == Some(index);
            if style.color && selected {
                tier.push_str(&Ink::Accent.paint(cell));
                tier.push_str(&Ink::Accent.paint(marker));
            } else if style.color && inert.is_some() {
                tier.push_str(&Ink::Dim.paint(cell));
                tier.push_str(marker);
            } else {
                tier.push_str(cell);
                tier.push_str(marker);
            }
            let used = display_width(cell) + display_width(marker);
            if index + 1 < 4 {
                tier.push_str(&" ".repeat(widths[index].saturating_sub(used)));
            }
        }
        let tier = tier.trim_end().to_owned();

        let place = |items: &[(usize, &str)]| {
            let mut row = String::new();
            for (index, (at, text)) in items.iter().enumerate() {
                let current = if index == 0 { 0 } else { display_width(&row) };
                if *at > current {
                    row.push_str(&" ".repeat(at - current));
                }
                row.push_str(text);
            }
            row.trim_end().to_owned()
        };
        // `starts[0]` is the two-space indent; positions are absolute from column 0.
        let ftr = place(&[(starts[0], &f), (starts[1], &tr), (starts[2], &r)]);
        // TASKS r105 T143: `[Q]` sits under `[T]` (column 2); `[4]` has no action.
        let dq = place(&[(starts[0], &d), (starts[1], &q)]);
        (tier, ftr, dq)
    };

    let fits = |rows: &(String, String, String)| {
        [&rows.0, &rows.1, &rows.2]
            .iter()
            .all(|row| display_width(&strip_ansi(row)) <= width)
    };
    let aligned = build_aligned();
    if fits(&aligned) {
        return vec![aligned.0, aligned.1, aligned.2];
    }

    // 3+2 fallback: the tier row keeps its own grid, actions use the same short words.
    let mut first = tier_row(2);
    if display_width(&strip_ansi(&first)) > width {
        first = tier_row(1);
    }
    let (f, tr, r, d, q, _, _) = parts();
    let ftr = format!("  {f}  {tr}  {r}");
    let dq = format!("  {d}  {q}");
    vec![first, ftr.trim_end().to_owned(), dq.trim_end().to_owned()]
}

/// The hint printed for a key the menu does not know; it is a line of its own, not an exit.
#[must_use]
pub fn bad_choice(key: &str, t: &Text, details_page: bool) -> String {
    // TASKS r146 S1: the details page has only `d`/`q`; offering the menu keys there was a
    // dead end (the key would just bounce back).
    let keys = if details_page {
        "d / q"
    } else {
        "1-4 / t / r / f / d / q"
    };
    format!("{} {key:?} · {keys}", t.bad_choice)
}

#[cfg(test)]
mod tests;
