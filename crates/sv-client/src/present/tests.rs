//! Tests for the shared presenter (moved out of `present.rs` in TASKS r61 T59; the code
//! is unchanged, only the location).

use super::*;
use sv_core::{
    ControlMode, ControlRead, PolicyRead, PolicySource, classify_control, classify_tier,
};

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
        spp: Some("balanced".to_owned()),
        exec_mode: "live".to_owned(),
        // TASKS r66 T81: an `auto:<curve>` claim only names the EC curve when the fan source
        // says the EC owns it; the view must carry that provenance to be honest.
        fan_source: Some(sv_core::FanSource::Released),
        fan_source_source: Some(PolicySource::File),
        // TASKS r92 T120: the menu's one toggle shows `(开)` when the tray's login unit is on.
        tray_autostart: Some(true),
        ..View::default()
    }
}

/// TASKS r138 S4: a temperature map for the `hot()` cases (skin is what the governor reads).
fn temps(pairs: &[(&str, f64)]) -> std::collections::BTreeMap<String, Option<f64>> {
    pairs
        .iter()
        .map(|(key, celsius)| ((*key).to_owned(), Some(*celsius)))
        .collect()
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

/// r131: a terminal below 64 columns used to be a dead end. The fallback names the width and
/// promises the read-only page, in the same language as the rest of the UI.
#[test]
fn a_narrow_terminal_is_told_the_width_and_gets_the_overview() {
    let zh = text_for("zh_CN.UTF-8");
    assert_eq!(zh.too_narrow(53), "终端太窄：需要 64 列（当前 53 列）");
    assert!(
        zh.narrow_fallback().contains("只读概览"),
        "{}",
        zh.narrow_fallback()
    );
    let en = text_for("en_US.UTF-8");
    assert_eq!(en.too_narrow(53), "too narrow: 64 columns needed (now 53)");
    assert!(
        en.narrow_fallback().contains("read-only overview"),
        "{}",
        en.narrow_fallback()
    );
    // TASKS r158 S5: the notice is printed BECAUSE the terminal is narrow, so it must fit
    // one: the widest realistic case is cols=63 (the menu starts at 64).
    for t in [zh, en] {
        assert!(
            display_width(&t.too_narrow(63)) <= 40,
            "too_narrow overflows: {:?}",
            t.too_narrow(63)
        );
        assert!(
            display_width(t.narrow_fallback()) <= 40,
            "narrow_fallback overflows: {:?}",
            t.narrow_fallback()
        );
    }
}

#[test]
fn the_detail_rows_say_what_they_are() {
    assert_eq!(EN.details, "Details");
    assert_eq!(ZH.details, "详情");
    assert_eq!(EN.skin, "Skin");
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
            t_max: Some(46.0),
            temps: temps(&[("skin1", 44.0), ("vr", 46.0)]),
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
    assert!(
        tip(&View {
            t_max: Some(46.0),
            temps: temps(&[("skin1", 44.0), ("vr", 46.0)]),
            ..view_at(true)
        })
        .ends_with(t.overheated())
    );
}

/// TASKS r95 T129: five tray-details rows -- the state sentence, then power, CPU, the
/// hottest EC part, and the fan.
#[test]
fn the_details_rows_are_five_and_in_user_words() {
    let t = text_for("zh_CN.UTF-8");
    let view = View {
        cpu_c: Some(33),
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
    let details = details_rows(&view, &t);
    assert_eq!(details.len(), 5, "{details:?}");
    assert_eq!(details[0], view.status_text(&t), "the sentence comes first");
    // TASKS r173 S2: the tray is proportional text, so no column padding and no band hint.
    let cell = |label: &str| format!("{label}{}", t.colon);
    assert_eq!(details[1], format!("{}{}", cell(t.power_label), "3.0 W"));
    assert_eq!(details[2], format!("{}{}", cell(t.cpu_label), "33 °C"));
    assert_eq!(
        details[3],
        format!("{}{}", cell(t.hottest_label), "33 °C"),
        "r186 S2: the body row is the skin surface, not the hottest part"
    );
    assert_eq!(
        details[4],
        format!("{}{}({})", cell(t.fan_label), t.fan_ec, t.quiet)
    );
    for row in &details[1..] {
        assert!(
            !row.contains("  "),
            "the tray rows carry no column padding: {row:?}"
        );
    }
    assert!(
        !details[1].contains("本档可设") && !details[1].contains(" W ("),
        "the tray power cell drops the settable range: {:?}",
        details[1]
    );

    // The tray rows are the four readings only: no technical detail rows.
    let flat = details.join("\n");
    for gone in ["VR", "PPD", "override:", "执行器", "AC", "记录"] {
        assert!(
            !flat.contains(gone),
            "{gone} must not be in the tray details: {flat}"
        );
    }

    // An unreachable executor keeps the five rows with `-`.
    let dead = View {
        reachable: false,
        ..view_at(true)
    };
    assert_eq!(
        details_rows(&dead, &t),
        vec![
            t.executor_silent().to_owned(),
            format!("{}{}", cell(t.power_label), "-"),
            format!("{}{}", cell(t.cpu_label), "-"),
            format!("{}{}", cell(t.hottest_label), "-"),
            format!("{}{}", cell(t.fan_label), "-"),
        ]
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
        auto_error: Some("auto-tier file invalid: stale (240s old)".to_owned()),
        auto_age: Some(240),
        ..view_at(true)
    };
    // TASKS r62/r146: a stale record adds exactly one `记录:` row, saying "已过期 (240s)".
    let stale_rows = details_page_rows(&stale, &t);
    let last = stale_rows.last().expect("a stale row");
    assert!(
        last.starts_with(&format!("{}:", t.record_label))
            && last.contains(t.stale_word)
            && last.contains("240s"),
        "{last:?}"
    );
    assert!(
        !stale_rows.join("\n").contains("90s old"),
        "the raw error stays in `sv policy`"
    );
    // TASKS r138 S4: an unknown reason is NOT "reading" -- say the tier is being held.
    let held = stale.effective_label(&t);
    assert_eq!(stale.status_sentence(&t), t.auto_hold(&held));
    assert!(!stale.status_sentence(&t).contains("读取"));
    assert!(!stale.status_sentence(&t).contains("请稍等"));

    let missing = View {
        auto_source: Some(PolicySource::Missing),
        ..view_at(true)
    };
    assert_eq!(
        details_page_rows(&missing, &t).len(),
        11,
        "a missing record says so (one row); TASKS r146"
    );
    assert_eq!(rows(&missing).len(), 5);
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
    // TASKS r95 T125: the list is `Text::copy_fields()`, so a new copy field cannot be
    // forgotten; `tier_labels` (an array) is checked separately.
    for field in t.copy_fields() {
        assert!(!field.is_empty(), "empty Chinese copy field");
        check(field);
    }
    for label in t.tier_labels {
        check(label);
    }
    // English copy must never leak CJK.
    for field in EN.copy_fields() {
        assert!(!field.is_empty(), "empty English copy field");
        assert!(
            !field.chars().any(|c| matches!(c as u32,
                0x3000..=0x303F | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF)),
            "CJK in English copy {field:?}"
        );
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
    let sentence = |view: &View| view.status_text(&t);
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
        "由固件管风扇/功耗，睿频由 sv"
    );
    assert_eq!(
        sentence(&View {
            manual: true,
            claim: "override:45".to_owned(),
            ..view_at(true)
        }),
        "风扇手动钉在 45 %，风扇曲线让位，档位和功耗上限照常"
    );
    // TASKS r118 T193: the marker without a confirming claim must not invent a duty.
    assert_eq!(
        sentence(&View {
            manual: true,
            claim: "auto:cool".to_owned(),
            ..view_at(true)
        }),
        "手动标记在，但执行器报的不是手动占空比，无法确认"
    );
    // TASKS r199/r138 S4: a positive override with NO marker and a RELEASED source is the
    // shape our own acquisition leaves at a load edge -- the source record lags one tick, so
    // this state must not claim a manual takeover.
    assert_eq!(
        sentence(&View {
            manual: false,
            claim: "override:5".to_owned(),
            ..view_at(true)
        }),
        "风扇刚拉到 5 %，来源记录下一拍更新"
    );
    // TASKS r141 S3: an unknown/missing source is also NOT manual (manual needs the marker or
    // a `manual` source); it is "the record is missing/lagging".
    assert_eq!(
        sentence(&View {
            manual: false,
            claim: "override:5".to_owned(),
            fan_source: None,
            ..view_at(true)
        }),
        "风扇刚拉到 5 %，来源记录下一拍更新"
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
        "自动保持平衡档，负载 13.2 W (忙闲 --)"
    );
    // TASKS r151: when the record carries busy, the sentence shows it (12 W alone must not
    // look like "should be performance").
    let with_busy = View {
        auto_reason: Some("load".to_owned()),
        auto_load: Some(12.7),
        auto_busy: Some(25),
        ..view_at(true)
    };
    assert_eq!(
        sentence(&with_busy),
        "自动保持平衡档，负载 12.7 W (忙闲 25%)"
    );
    let with_cores = View {
        auto_reason: Some("load".to_owned()),
        auto_load: Some(17.0),
        auto_busy: Some(70),
        auto_cores: Some("8/8".to_owned()),
        ..view_at(true)
    };
    assert_eq!(
        sentence(&with_cores),
        "自动保持平衡档，负载 17.0 W (忙闲 70%)",
        "r184 S2: the busy-core shape is not shown in text"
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
    // TASKS r138 S4: an unknown reason holds the tier; it never says "reading".
    assert_eq!(sentence(&auto("something else", None)), "自动保持平衡档");
    assert_eq!(
        sentence(&auto("between", Some(10.0))),
        "负载 10.0 W 在死区，保持平衡档"
    );
    assert_eq!(
        sentence(&View {
            on_ac: None,
            ..auto("battery", Some(9.0))
        }),
        "电源状态未知，先按电池保持平衡档"
    );
    // A real battery reading is the fail-safe branch, not the auto `battery` reason.
    assert_eq!(
        sentence(&View {
            on_ac: Some(false),
            ..auto("battery", Some(9.0))
        }),
        "电池供电，自动保持省电档"
    );
    // A missing load is written `-`, never a guess.
    assert_eq!(
        sentence(&auto("load (entry pending)", None)),
        "负载 - W 已够高，即将升到性能档"
    );

    // Overheating appends the red tail; it is part of the plain sentence too.
    let hot = View {
        t_max: Some(46.0),
        temps: temps(&[("skin1", 44.0), ("vr", 46.0)]),
        ..auto("idle", Some(1.2))
    };
    assert_eq!(sentence(&hot), "自动保持平衡档，现在空闲，注意过热");
    assert_eq!(sentence(&hot).matches(t.hot_word).count(), 1);
}

/// TASKS r138 S5: the tray's switch label must not claim `sv` is dormant while it runs.
#[test]
fn the_firmware_switch_label_does_not_claim_sv_is_asleep() {
    for t in [EN, ZH] {
        assert!(
            !t.firmware_toggle.contains("dormant"),
            "{}",
            t.firmware_toggle
        );
        assert!(!t.firmware_toggle.contains("休眠"), "{}", t.firmware_toggle);
        assert!(
            t.firmware_toggle.starts_with("Firmware") || t.firmware_toggle.starts_with("由固件"),
            "{}",
            t.firmware_toggle
        );
    }
}

/// TASKS r138 S4: the state sentence must not keep saying "reading" for the normal steady
/// state. 7-13 W is where an idle-to-medium laptop lives all day.
#[test]
fn the_between_band_is_a_real_sentence_not_a_pending_read() {
    let t = text_for("zh_CN.UTF-8");
    let view = View {
        auto_reason: Some("between".to_owned()),
        auto_load: Some(10.0),
        ..view_at(true)
    };
    let sentence = view.status_sentence(&t);
    assert!(sentence.contains("死区"), "{sentence}");
    assert!(!sentence.contains("读取"), "{sentence}");
    assert!(!sentence.contains("等待"), "{sentence}");
}

/// TASKS r138 S4: `hot()` reads the SKIN (and VR), not the max of every EC sensor. VR sits
/// 10-15 C above the skin on a normal load; the old max-based reading warned "watch the
/// heat" at 14 W with skin 31.
#[test]
fn a_normal_vr_reading_is_not_overheating() {
    let view = View {
        t_max: Some(46.0),
        temps: temps(&[("skin1", 31.0), ("skin2", 30.5), ("vr", 46.0)]),
        ..view_at(true)
    };
    assert!(!view.hot(), "VR 46 / skin 31 is a normal load");
    // The governor's own lines still trip it.
    assert!(
        View {
            temps: temps(&[("skin1", 43.0), ("vr", 47.0)]),
            ..view_at(true)
        }
        .hot()
    );
    assert!(
        View {
            temps: temps(&[("skin1", 31.0), ("vr", 52.0)]),
            ..view_at(true)
        }
        .hot()
    );
}

/// TASKS r138 S4: at a load edge the governor's own acquisition (`override:<n>` + the last
/// published `released` source) is not a manual takeover.
#[test]
fn our_own_acquisition_is_not_called_manual() {
    let t = text_for("zh_CN.UTF-8");
    let view = View {
        claim: "override:30".to_owned(),
        fan_source: Some(sv_core::FanSource::Released),
        fan_source_source: Some(PolicySource::File),
        manual: false,
        ..view_at(true)
    };
    let sentence = view.status_sentence(&t);
    assert!(!sentence.contains("手动"), "{sentence}");
    assert!(sentence.contains("30 %"), "{sentence}");
}

/// TASKS r146 S1: the details record row names the actual problem instead of calling every
/// bad record "expired".
#[test]
fn the_record_row_names_the_actual_record_problem() {
    let t = text();
    let last = |source, error: Option<&str>, age: Option<u64>| {
        let view = View {
            auto_source: Some(source),
            auto_error: error.map(str::to_owned),
            auto_age: age,
            ..view_at(true)
        };
        details_page_rows(&view, &t)
            .last()
            .cloned()
            .unwrap_or_default()
    };
    // A fresh record has no row at all.
    let fresh = View {
        auto_source: Some(PolicySource::File),
        ..view_at(true)
    };
    assert!(
        !details_page_rows(&fresh, &t)
            .iter()
            .any(|row| row.contains(t.record_label)),
        "a fresh record must not add a row"
    );
    // r192 S1: the row diagnoses the auto controller; manual tiers and mode=system never
    // show it, even when the record is broken.
    let manual = View {
        tier: classify_tier(PolicyRead::Value("balanced".to_owned())),
        auto_source: Some(PolicySource::Missing),
        ..view_at(true)
    };
    assert!(
        !details_page_rows(&manual, &t)
            .iter()
            .any(|row| row.contains(t.record_label)),
        "a manual tier must not show the auto record row"
    );
    let firmware = View {
        control: classify_control(PolicyRead::Value("system".to_owned())),
        auto_source: Some(PolicySource::Missing),
        ..view_at(true)
    };
    assert!(
        !details_page_rows(&firmware, &t)
            .iter()
            .any(|row| row.contains(t.record_label)),
        "mode=system must not show the auto record row"
    );
    assert!(last(PolicySource::Missing, None, None).contains(t.no_record));
    assert!(
        last(
            PolicySource::Invalid,
            Some("auto-tier file invalid: different boot"),
            None
        )
        .contains(t.previous_boot)
    );
    let stale = last(
        PolicySource::Invalid,
        Some("auto-tier file invalid: stale (240s old)"),
        Some(240),
    );
    assert!(
        stale.contains(t.stale_word) && stale.contains("240s"),
        "{stale}"
    );
    let other = last(
        PolicySource::Invalid,
        Some("auto-tier file invalid: missing tier"),
        None,
    );
    assert!(other.contains("missing tier"), "{other}");
}

/// TASKS r146 S1: an unreachable executor keeps the LOCAL CPU row (sysfs survives it).
#[test]
fn an_unreachable_details_page_keeps_the_local_cpu() {
    let t = text();
    let mut view = view_at(false);
    view.cpu_c = Some(41);
    let rows = details_page_rows(&view, &t);
    assert!(
        rows.iter()
            .any(|row| row.contains(t.cpu_label) && row.contains("41 °C")),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains(t.unreachable_readings)),
        "{rows:?}"
    );
}

/// TASKS r146 S1: the unknown-key hint lists only the keys the page actually takes.
#[test]
fn the_bad_choice_hint_follows_the_page() {
    let t = text_for("zh_CN.UTF-8");
    let menu = bad_choice("x", &t, false);
    let details = bad_choice("x", &t, true);
    assert!(menu.contains("1-4 / t / r / f / d / q"), "{menu}");
    assert_eq!(details, format!("{} \"x\" · d / q", t.bad_choice));
}

/// TASKS r141 S3: with the source published AFTER the fan write, a load edge is
/// `claim override:30` + `continuous duty=30` -> sv's curve, never "manual". A source record
/// that still names a different duty is one tick behind -> acquiring, never "manual".
#[test]
fn the_load_edge_source_duty_decides_sv_curve_or_acquiring() {
    let t = text_for("zh_CN.UTF-8");
    let view = |source_duty: Option<u8>| View {
        claim: "override:30".to_owned(),
        fan_source: Some(sv_core::FanSource::Continuous),
        fan_source_source: Some(PolicySource::File),
        fan_source_duty: source_duty,
        manual: false,
        ..view_at(true)
    };

    let matched = view(Some(30)).status_sentence(&t);
    assert!(matched.contains("风扇由 sv 曲线控制"), "{matched}");
    assert!(!matched.contains("手动"), "{matched}");

    let behind = view(Some(25)).status_sentence(&t);
    assert!(!behind.contains("手动"), "{behind}");
    assert!(behind.contains("来源记录下一拍更新"), "{behind}");

    // An old record without the key degrades to the previous behaviour (sv curve).
    let old_file = view(None).status_sentence(&t);
    assert!(old_file.contains("风扇由 sv 曲线控制"), "{old_file}");
}

/// TASKS r141 S3: manual needs the marker or a `manual` source -- a positive claim alone is
/// not proof of a human takeover.
#[test]
fn a_manual_source_is_the_only_non_marker_manual() {
    let t = text_for("zh_CN.UTF-8");
    let view = |source: sv_core::FanSource| View {
        claim: "override:30".to_owned(),
        fan_source: Some(source),
        fan_source_source: Some(PolicySource::File),
        fan_source_duty: None,
        manual: false,
        ..view_at(true)
    };
    assert!(
        view(sv_core::FanSource::Manual)
            .status_sentence(&t)
            .contains("手动")
    );
    for source in [
        sv_core::FanSource::Released,
        sv_core::FanSource::Ec,
        sv_core::FanSource::Continuous,
    ] {
        let sentence = view(source).status_sentence(&t);
        assert!(!sentence.contains("手动"), "{source:?}: {sentence}");
    }
}

/// TASKS r138 S4: `override:0` is the executor's "released" (model.rs erratum B3), and a bare
/// `auto` claim is `Unknown`. Neither may be printed as a duty or as "the EC curve".
#[test]
fn a_released_claim_is_not_a_reading() {
    let t = text_for("zh_CN.UTF-8");
    let released = View {
        claim: "override:0".to_owned(),
        fan_source: Some(sv_core::FanSource::Released),
        fan_source_source: Some(PolicySource::File),
        ..view_at(true)
    };
    let summary = released.fan_summary(&t);
    assert!(!summary.contains("0 %"), "{summary}");
    assert_eq!(summary, t.fan_released);

    let bare = View {
        claim: "auto".to_owned(),
        ..view_at(true)
    };
    let summary = bare.fan_summary(&t);
    assert_eq!(summary, t.unknown, "{summary}");
    assert!(!summary.contains(t.fan_ec), "{summary}");
}

/// §8.3: styling adds no words. `strip_ansi(styled)` is the plain row, byte for byte.
#[test]
fn styling_only_adds_escape_codes() {
    let t = text();
    for view in [
        view_at(true),
        View {
            t_max: Some(46.0),
            temps: temps(&[("skin1", 44.0), ("vr", 46.0)]),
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
    // The plain forms never emit an escape byte.
    for row in readings_rows(&view_at(true), &t) {
        assert!(!row.contains('\x1b'));
    }
}

/// TASKS r57: `sv overview` = the status sentence and the four readings, in that order.
#[test]
fn overview_is_the_status_sentence_plus_the_readings() {
    let t = text();
    let view = view_at(true);
    let (line, details) = overview(&view, &t);
    assert_eq!(line, status_row(&view, &t, Style::plain()));
    assert_eq!(details, readings_rows(&view, &t));
    assert_eq!(details.len(), 4);
    let lines = overview_lines(&view, &t, Style::plain());
    assert_eq!(lines.len(), 5, "{lines:?}");
    assert_eq!(lines[0], format!("  {line}"));
    for line in &lines[1..] {
        assert!(line.contains(": "), "the readings carry a colon: {line:?}");
    }
    // Unreachable keeps the four-line shape.
    let dead = View {
        reachable: false,
        ..view_at(true)
    };
    let lines = overview_lines(&dead, &t, Style::plain());
    assert_eq!(lines.len(), 5, "{lines:?}");
    assert_eq!(lines[0], format!("  {}", t.executor_silent()));
    assert!(lines[1].ends_with(" -"), "{lines:?}");
}

/// §8.1: the menu is generated from `tier_labels` (the tray radio's own copy) plus the
/// firmware state; the labels change with the language, the shape does not.
#[test]
fn the_menu_is_generated_from_the_shared_tier_labels() {
    let zh = text_for("zh_CN.UTF-8");
    let view = view_at(true);
    // 64 columns use the 3+2 fallback: tiers keep their own 46-cell grid.
    let lines = menu_lines_in(&view, &zh, Style::plain(), 64);
    assert_eq!(lines.len(), 3, "tiers + F/T/R + D/Q (TASKS r102 T140)");
    assert!(
        lines[0].contains(&format!("[1] {}  ●", zh.tier_labels[0])),
        "{:?}",
        lines[0]
    );
    for label in &zh.tier_labels[1..] {
        assert!(lines[0].contains(label), "{:?}", lines[0]);
    }
    assert!(
        lines[1].contains(&format!(
            "[F] {}{}({})",
            zh.menu_firmware_short, zh.paren_gap, zh.off_word
        )),
        "{:?}",
        lines[1]
    );
    assert!(lines[1].contains(&format!("[R] {}", zh.turbo_label)));
    assert!(lines[2].contains(&format!("[D] {}", zh.details)));
    assert!(lines[2].ends_with(&format!("[Q] {}", zh.quit_short)));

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
        lines[1].starts_with("  [F] Firmware (off)")
            && lines[1].contains("[R] Turbo (sv)")
            && lines[2].starts_with("  [D] Details")
            && lines[2].contains("[Q] Quit"),
        "{:?}",
        lines
    );
    assert!(bad_choice("x", &en, false).contains("unknown key"));
    assert!(bad_choice("x", &zh, false).contains("未知键"));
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
        let lines = menu_lines_in(&view, &t, Style::plain(), 64);
        for line in &lines {
            assert!(line.starts_with("  "), "not indented: {line:?}");
        }
        // Exactly one marker, in the selected cell's reserved slot.
        assert_eq!(lines[0].matches('●').count(), 1, "{tier}: {:?}", lines[0]);
        let marked_cell = format!("{}  ●", t.tier_labels[marked]);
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
                t_max: Some(46.0),
                temps: temps(&[("skin1", 44.0), ("vr", 46.0)]),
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
                ["96;1", "91;1", "2", "1"].contains(&code.as_str()),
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
            assert_eq!(found, ["1"], "{name}: the status row is bold: {line:?}");
        }
        for code in codes(&menu) {
            assert!(
                ["96;1", "91;1", "2", "1"].contains(&code.as_str()),
                "{name}: unexpected menu SGR {code:?}"
            );
        }
    }
}

/// TASKS r54: the tier's settable range rides on the details' power row.
#[test]
fn the_power_row_carries_the_tiers_range() {
    let t = text_for("zh_CN.UTF-8");
    let power = |view: &View| readings_rows(view, &t)[0].clone();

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
            power(&view).contains(&format!("3.0 W ({range} W 本档可设)")),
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
        power(&auto_perf).contains("3-20 W 本档可设"),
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
        power(&battery).contains("3-10 W 本档可设"),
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
    assert!(overview(&view_at(true), &t).1[0].contains("3-17 W 本档可设"));
    // The tray row is the bare value (r173 S2), and has no column padding either.
    let tray = details_rows(&view_at(true), &t);
    assert_eq!(tray[1], format!("{}{}3.0 W", t.power_label, t.colon));
    assert!(!tray[1].contains("本档可设"), "{:?}", tray[1]);
}

/// TASKS r51/r54/r57: firmware keeps the readings, has no tier marker, and its status
/// sentence says the firmware runs fan/PL and sv runs turbo.
#[test]
fn the_firmware_view_keeps_the_readings_and_disables_the_tier() {
    let t = text_for("zh_CN.UTF-8");
    let view = View {
        control: classify_control(PolicyRead::Value("system".to_owned())),
        ..view_at(true)
    };
    assert_eq!(view.status_sentence(&t), "由固件管风扇/功耗，睿频由 sv");
    let rows = readings_rows(&view, &t);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0], "功率: 3.0 W");
    assert!(rows[1].starts_with("CPU:"), "{rows:?}");
    assert!(rows[2].starts_with("机身:"), "{rows:?}");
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

/// TASKS r58: the details page is localized (no English block), fixed at six rows.
#[test]
fn the_details_page_is_localized() {
    let zh = text_for("zh_CN.UTF-8");
    let rows = details_page_rows(&view_at(true), &zh);
    assert_eq!(rows.len(), 10, "TASKS r98 T132: ten facts");
    let page = rows.join("\n");
    for english in [
        "executor",
        "fan src",
        "ppd",
        "PL",
        "live",
        "shadow",
        "file",
        "managed by",
    ] {
        assert!(!page.contains(english), "{english} leaked into {page:?}");
    }
    // TASKS r95 T124: 4 rows with a right column, then one fact per row.
    assert!(
        rows[0].contains(zh.power_label) && rows[0].contains(zh.skin),
        "{rows:?}"
    );
    assert!(
        rows[1].contains(zh.cpu_label) && rows[1].contains(zh.supply),
        "{rows:?}"
    );
    assert!(
        rows[2].contains(zh.fan_label) && rows[2].contains(zh.memory_label),
        "{rows:?}"
    );
    assert!(
        rows[3].contains(zh.limit_label) && rows[3].contains(zh.charger_label),
        "{rows:?}"
    );
    assert!(rows[4].contains(zh.control_label), "{rows:?}");
    assert!(rows[5].contains(zh.spp_label), "{rows:?}");
    assert!(rows[6].contains(zh.power_source_label), "{rows:?}");
    assert!(rows[7].contains(zh.epp_label), "{rows:?}");
    assert!(rows[8].contains(zh.turbo_label), "{rows:?}");
    assert!(rows[9].contains(zh.executor_label), "{rows:?}");

    let en = text_for("en_US.UTF-8");
    let rows = details_page_rows(&view_at(true), &en);
    let page = rows.join("\n");
    for word in [
        "Power",
        "CPU",
        "Fan",
        "Skin",
        "Limit",
        "Control",
        "EPP",
        "Turbo",
        "System profile",
        "Executor",
        "normal",
    ] {
        assert!(page.contains(word), "{word} missing in {page:?}");
    }

    // TASKS r95 T124: B labels at 28 (zh) / 34 (en), B values at 34 / 43; every left value
    // at 12 / 16.
    for (lang, label_w, column2, label2_w) in [(zh, 12, 28, 6), (en, 16, 34, 9)] {
        let rows = details_page_rows(&view_at(true), &lang);
        let at = |row: &str, needle: &str| {
            let byte = row
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} missing in {row:?}"));
            display_width(&row[..byte])
        };
        assert_eq!(at(&rows[0], lang.skin), column2, "{rows:?}");
        assert_eq!(at(&rows[1], lang.supply), column2, "{rows:?}");
        assert_eq!(at(&rows[2], lang.memory_label), column2, "{rows:?}");
        assert_eq!(at(&rows[3], lang.charger_label), column2, "{rows:?}");
        for row in &rows[4..10] {
            let byte = row.find(": ").expect("a colon") + 2;
            let pad = row[byte..].chars().take_while(|c| *c == ' ').count();
            assert_eq!(display_width(&row[..byte]) + pad, label_w, "{row:?}");
        }
        // The B value column.
        for (row, needle) in [
            (&rows[0], lang.skin),
            (&rows[1], lang.supply),
            (&rows[2], lang.memory_label),
            (&rows[3], lang.charger_label),
        ] {
            let byte = row.find(needle).expect("B label") + needle.len();
            let after = &row[byte..];
            assert!(after.starts_with(':'), "{row:?}");
            let pad = after[1..].chars().take_while(|c| *c == ' ').count();
            assert_eq!(
                display_width(&row[..byte]) + 1 + pad,
                column2 + label2_w,
                "{row:?}"
            );
        }
    }
}

/// TASKS r158 S3: two DIFFERENT facts must not share a label on the same page. The English
/// table used to print `Power:` twice (package watts and the AC/battery source), so a reader
/// could not tell the rows apart; the localization test above only asked whether a word was
/// present, never whether it was unique.
#[test]
fn the_details_page_labels_are_unique_per_language() {
    for lang in [text_for("zh_CN.UTF-8"), text_for("en_US.UTF-8")] {
        let labels = [
            lang.power_label,
            lang.cpu_label,
            lang.fan_label,
            lang.limit_label,
            lang.control_label,
            lang.spp_label,
            lang.power_source_label,
            lang.epp_label,
            lang.turbo_label,
            lang.executor_label,
            lang.skin,
            lang.supply,
            lang.memory_label,
            lang.charger_label,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for label in labels {
            assert!(
                seen.insert(label),
                "duplicate label {label:?} in the {} details page",
                if lang.zh { "zh" } else { "en" }
            );
        }
    }
}

/// TASKS r63/r95 T129: every reading row is `label: value`, and the four values start in
/// one column per language (padding after the colon to the longest label).
#[test]
fn the_reading_rows_use_colons_and_align_the_values() {
    let zh = text_for("zh_CN.UTF-8");
    let rows = readings_rows(&view_at(true), &zh);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0], "功率: 3.0 W (3-17 W 本档可设)");
    assert_eq!(rows[1], "CPU:  -");
    assert_eq!(rows[2], "机身: -");
    assert_eq!(rows[3], "风扇: EC 曲线(静音)");

    let en = text_for("en_US.UTF-8");
    let rows = readings_rows(&view_at(true), &en);
    for row in &rows {
        assert!(row.contains(": "), "no colon in {row:?}");
    }
    let value_column = |row: &str| {
        let at = row.find(": ").expect("a colon") + 2;
        let pad = row[at..].chars().take_while(|c| *c == ' ').count();
        display_width(&row[..at]) + pad
    };
    let column = value_column(&rows[0]);
    for row in &rows[1..] {
        assert_eq!(value_column(row), column, "{rows:?}");
    }

    // `sv overview` uses the same rows.
    let (_, details) = overview(&view_at(true), &zh);
    assert_eq!(details, rows_from_zh());
}
fn rows_from_zh() -> Vec<String> {
    readings_rows(&view_at(true), &text_for("zh_CN.UTF-8"))
}

/// TASKS r64 T65: the language follows gettext's order, including `LANGUAGE`.
#[test]
fn the_language_follows_the_gettext_order() {
    use std::collections::HashMap;
    let lang = |vars: &[(&str, &str)]| {
        let map: HashMap<&str, &str> = vars.iter().copied().collect();
        text_for(&language_from(|key| {
            map.get(key).map(|value| (*value).to_owned())
        }))
    };
    assert!(lang(&[("LANG", "zh_CN.UTF-8")]).zh);
    assert!(!lang(&[("LANG", "en_US.UTF-8")]).zh);
    // The new behaviour: LANGUAGE wins over LANG when it names a language we carry.
    assert!(lang(&[("LANG", "en"), ("LANGUAGE", "zh_CN:en")]).zh);
    // LC_ALL beats LANG; an empty LC_ALL is unset.
    assert!(lang(&[("LC_ALL", "zh_CN.UTF-8"), ("LANG", "en")]).zh);
    assert!(!lang(&[("LC_ALL", ""), ("LANG", "en")]).zh);
    // C/POSIX switch LANGUAGE off entirely.
    assert!(!lang(&[("LC_ALL", "C"), ("LANGUAGE", "zh")]).zh);
    assert!(!lang(&[("LC_ALL", "POSIX"), ("LANGUAGE", "zh")]).zh);
    // Modifiers/encodings are stripped; other regions/languages fall back sensibly.
    assert!(lang(&[("LANG", "zh_TW.UTF-8")]).zh);
    assert!(lang(&[("LANG", "zh_CN@latin")]).zh);
    assert!(!lang(&[("LANG", "de_DE.UTF-8")]).zh);
    assert!(lang(&[("LC_MESSAGES", "zh_CN.UTF-8"), ("LANG", "en")]).zh);
    // An unsupported first entry moves on to the next one, like gettext.
    assert!(lang(&[("LANG", "en"), ("LANGUAGE", "de_DE:zh_CN")]).zh);
    // `en` is always available, so it stops the list.
    assert!(!lang(&[("LANG", "zh_CN"), ("LANGUAGE", "en:zh")]).zh);
}

/// The title names the product and the version; the tray's tooltip is untouched.
#[test]
fn the_title_is_the_product_plus_the_version() {
    assert_eq!(title_line("2.0.0"), "SV Power Utility · 2.0.0");
    assert_eq!(PROMPT, "> ");
}

/// TASKS r66 T81: the four claims the UI must not present as facts.
mod r66_claims {
    use super::*;

    /// (a) On battery with a MANUAL tier, the auto controller is not holding anything: the
    /// sentence must name the manual tier and the battery cap.
    #[test]
    fn battery_with_a_manual_tier_is_not_auto_holding() {
        let zh = text_for("zh_CN.UTF-8");
        let view = View {
            on_ac: Some(false),
            tier: classify_tier(PolicyRead::Value("performance".to_owned())),
            ..view_at(true)
        };
        let sentence = view.status_sentence(&zh);
        assert!(sentence.contains("手动"), "{sentence}");
        assert!(
            !sentence.contains("自动保持"),
            "the auto controller holds nothing here: {sentence}"
        );

        // ...while an AUTO intent on battery still gets the auto-holding sentence.
        let auto = View {
            on_ac: Some(false),
            tier: classify_tier(PolicyRead::Value("auto".to_owned())),
            ..view_at(true)
        };
        assert!(auto.status_sentence(&zh).contains("自动保持"));
    }

    /// (b) An `auto:<curve>` claim is not evidence that the EC owns the curve.
    #[test]
    fn an_auto_claim_does_not_hide_a_manual_or_unknown_fan_source() {
        let t = text_for("zh_CN.UTF-8");
        let with = |source: Option<sv_core::FanSource>, provenance: Option<PolicySource>| {
            View {
                fan_source: source,
                fan_source_source: provenance,
                ..view_at(true)
            }
            .fan_summary(&t)
        };
        // EC-owned: the curve name is the answer.
        assert!(
            with(Some(sv_core::FanSource::Released), Some(PolicySource::File)).contains(t.fan_ec)
        );
        // A manual marker wins over the claim.
        assert_eq!(
            with(Some(sv_core::FanSource::Manual), Some(PolicySource::File)),
            t.manual
        );
        // The governor driving means the claim is stale, not "EC curve".
        assert_eq!(
            with(
                Some(sv_core::FanSource::Continuous),
                Some(PolicySource::File)
            ),
            t.fan_sv
        );
        // No usable source file: unknown, never a bare curve claim.
        assert_eq!(with(None, Some(PolicySource::Missing)), t.unknown);
        assert_eq!(with(None, None), t.unknown);
    }

    /// (c) The details page names the PL regime instead of printing `-` for both a vendor
    /// 0xFF and a confirmed hand-back.
    #[test]
    fn the_details_page_names_the_pl_regime() {
        let zh = text_for("zh_CN.UTF-8");
        let row = |mode: &str, limits: Option<(u8, u8)>| {
            let view = View {
                pl_mode: Some(mode.to_owned()),
                limits,
                ..view_at(true)
            };
            details_page_rows(&view, &zh)[3].clone()
        };
        assert!(row("vendor", None).contains("vendor (0xFF)"));
        assert!(row("none", None).contains(zh.pl_cleared));
        assert!(row("envelope", Some((17, 17))).contains("17/17 W"));
        // Nothing decided yet stays unknown.
        assert!(row("", None).contains('-'));
    }

    /// (d) TASKS r95 T129: CPU and the hottest EC part are separate readings; the part
    /// name comes from the sensor that actually won.
    #[test]
    fn the_temperature_rows_name_the_cpu_and_the_hottest_part() {
        let zh = text_for("zh_CN.UTF-8");
        let view = View {
            cpu_c: Some(35),
            temps: [
                ("skin1".to_owned(), Some(30.1)),
                ("skin2".to_owned(), Some(29.1)),
                ("vr".to_owned(), Some(34.9)),
            ]
            .into_iter()
            .collect(),
            ..view_at(true)
        };
        let rows = readings_rows(&view, &zh);
        assert_eq!(rows.len(), 4);
        assert!(rows[1].ends_with("35 °C"), "the CPU row: {rows:?}");
        assert!(
            rows[2].ends_with("30 °C"),
            "the skin surface wins: {rows:?}"
        );
        assert_eq!(zh.hottest_label, "机身");
        // The details page still shows the skin pair, so both numbers are available.
        let details = details_page_rows(&view, &zh);
        assert!(
            details.iter().any(|row| row.contains("30.1/29.1")),
            "{details:?}"
        );
        let memory = View {
            temps: [
                ("skin1".to_owned(), Some(30.0)),
                ("memory".to_owned(), Some(36.2)),
                ("charger1".to_owned(), Some(35.0)),
            ]
            .into_iter()
            .collect(),
            ..view_at(true)
        };
        assert!(
            readings_rows(&memory, &zh)[2].ends_with("30 °C"),
            "memory no longer wins the body row: {:?}",
            readings_rows(&memory, &zh)
        );
        let skin = View {
            temps: [
                ("skin1".to_owned(), Some(30.1)),
                ("skin2".to_owned(), Some(28.1)),
            ]
            .into_iter()
            .collect(),
            ..view_at(true)
        };
        assert!(
            readings_rows(&skin, &zh)[2].ends_with("30 °C"),
            "the skin pair is the body row, with no part name: {:?}",
            readings_rows(&skin, &zh)
        );
    }

    /// TASKS r98 T134: the `[R]` word has five states; firmware and battery win over the
    /// policy value.
    #[test]
    fn the_turbo_menu_word_covers_all_five_states() {
        let zh = text_for("zh_CN.UTF-8");
        let en = text_for("en_US.UTF-8");
        let view = |control: &str, on_ac: Option<bool>, turbo| View {
            control: classify_control(PolicyRead::Value(control.to_owned())),
            on_ac,
            reachable: true,
            turbo,
            ..view_at(true)
        };
        assert_eq!(
            view("sv", Some(true), sv_core::Turbo::Auto).turbo_word(&zh),
            "sv"
        );
        // The default view is the auto tier, which sv manages (TASKS r105 T145).
        assert_eq!(
            view("sv", Some(true), sv_core::Turbo::On).turbo_word(&zh),
            "sv",
            "the auto tier is sv-managed (TASKS r108 T149)"
        );
        let balanced = view("sv", Some(true), sv_core::Turbo::On);
        let balanced = View {
            tier: classify_tier(PolicyRead::Value("balanced".to_owned())),
            ..balanced
        };
        assert_eq!(balanced.turbo_word(&zh), "开");
        let off = View {
            turbo: sv_core::Turbo::Off,
            ..balanced.clone()
        };
        assert_eq!(off.turbo_word(&zh), "关");
        let auto_tier = View {
            tier: classify_tier(PolicyRead::Value("auto".to_owned())),
            turbo: sv_core::Turbo::On,
            ..balanced.clone()
        };
        assert_eq!(auto_tier.turbo_word(&zh), "sv");
        let tier_auto = View {
            tier: classify_tier(PolicyRead::Value("balanced".to_owned())),
            turbo: sv_core::Turbo::Auto,
            ..balanced.clone()
        };
        assert_eq!(tier_auto.turbo_word(&zh), "自动", "tiers 2-4 keep auto");
        assert_eq!(
            view("system", Some(true), sv_core::Turbo::On).turbo_word(&zh),
            "开"
        );
        // The auto tier and mode=system still say "battery" on battery.
        assert_eq!(
            view("sv", Some(false), sv_core::Turbo::On).turbo_word(&zh),
            "电池关"
        );
        let battery_manual = View {
            tier: classify_tier(PolicyRead::Value("balanced".to_owned())),
            effective_tier: "power-saver".to_owned(),
            ..view("sv", Some(false), sv_core::Turbo::On)
        };
        assert_eq!(
            battery_manual.turbo_word(&zh),
            "开",
            "r190 S1: manual on on battery"
        );
        let battery_off = View {
            turbo: sv_core::Turbo::Off,
            ..battery_manual.clone()
        };
        assert_eq!(battery_off.turbo_word(&zh), "关");
        assert_eq!(view("sv", None, sv_core::Turbo::On).turbo_word(&zh), "?");
        let invalid = View {
            control: classify_control(PolicyRead::Value("s v".to_owned())),
            ..view("sv", Some(true), sv_core::Turbo::On)
        };
        // TASKS r132 T228: with no acpi_call the turbo key still cycles, so the label must
        // show the policy value instead of "?".
        let dark_balanced = View {
            reachable: false,
            no_ec_writer: true,
            ..balanced.clone()
        };
        assert_eq!(dark_balanced.turbo_word(&zh), "开");
        assert_eq!(invalid.turbo_word(&zh), "强制关");
        assert_eq!(invalid.turbo_word(&en), "forced off");
        let menu = menu_lines(&invalid, &zh, Style::plain());
        assert!(menu[1].contains("[F] 固件(无效)"), "{menu:?}");
        assert!(menu[1].contains("[R] 睿频(强制关)"), "{menu:?}");
        assert!(!menu[1].contains("[F] 固件(开)"), "{menu:?}");
        assert_eq!(
            View {
                reachable: false,
                ..view("sv", Some(true), sv_core::Turbo::On)
            }
            .turbo_word(&zh),
            "?"
        );
        assert_eq!(
            View {
                tier: classify_tier(PolicyRead::Value("balanced".to_owned())),
                ..view("sv", Some(true), sv_core::Turbo::Auto)
            }
            .turbo_word(&en),
            "auto"
        );
        assert_eq!(
            view("system", Some(true), sv_core::Turbo::Auto).turbo_word(&en),
            "auto"
        );
        assert_eq!(
            view("sv", Some(false), sv_core::Turbo::Auto).turbo_word(&en),
            "battery"
        );

        let row = &menu_lines(
            &view("sv", Some(true), sv_core::Turbo::Auto),
            &zh,
            Style::plain(),
        )[1];
        assert!(row.contains("[R] 睿频(sv)"), "{row}");
    }

    /// TASKS r98 T132: EPP and turbo are separate rows, and the EPP row has no `·`.
    #[test]
    fn the_epp_and_turbo_rows_are_separate() {
        for (lang, epp, turbo_on, turbo_off, unknown) in [
            ("zh_CN.UTF-8", "balance_performance", "开", "关", "未知"),
            ("en_US.UTF-8", "balance_performance", "on", "off", "unknown"),
        ] {
            let t = text_for(lang);
            let rows = |no_turbo| {
                details_page_rows(
                    &View {
                        no_turbo,
                        epp: Some("balance_performance".to_owned()),
                        ..view_at(true)
                    },
                    &t,
                )
            };
            let on = rows(Some(0));
            assert!(on.iter().any(|row| row.ends_with(turbo_on)), "{on:?}");
            assert!(on.iter().any(|row| row.ends_with(epp)), "{on:?}");
            assert!(!on[7].contains('·'), "EPP row: {on:?}");
            assert!(rows(Some(1)).iter().any(|row| row.ends_with(turbo_off)));
            assert!(rows(None).iter().any(|row| row.ends_with(unknown)));
            assert_eq!(on.len(), 10);
        }
    }

    /// TASKS r95 T130: the control row says WHO manages the machine; the mode file's state is
    /// only named when it is missing or invalid.
    #[test]
    fn the_control_row_says_who_manages_it() {
        let value = |row: &str, t: &Text| {
            let prefix = format!("{}:", t.control_label);
            assert!(row.starts_with(&prefix), "{row:?}");
            row[prefix.len()..].trim_start().to_owned()
        };
        let cases = [
            (
                Some(ControlMode::Sv),
                PolicySource::File,
                "由 sv 接管",
                "managed by sv",
            ),
            (
                Some(ControlMode::System),
                PolicySource::File,
                "由固件管理",
                "managed by firmware",
            ),
            (
                Some(ControlMode::Sv),
                PolicySource::Missing,
                "由 sv 接管(模式文件缺失)",
                "managed by sv (mode file missing)",
            ),
            (
                Some(ControlMode::System),
                PolicySource::Missing,
                "由固件管理(模式文件缺失)",
                "managed by firmware (mode file missing)",
            ),
            (
                None,
                PolicySource::Invalid,
                "未知(模式文件无效)",
                "unknown (mode file invalid)",
            ),
        ];
        for (mode, source, zh_want, en_want) in cases {
            let view = View {
                control: ControlRead {
                    value: mode,
                    source,
                    error: None,
                },
                ..view_at(true)
            };
            for (lang, want) in [("zh_CN.UTF-8", zh_want), ("en_US.UTF-8", en_want)] {
                let t = text_for(lang);
                assert_eq!(value(&details_page_rows(&view, &t)[4], &t), want);
            }
        }
        let zh = text_for("zh_CN.UTF-8");
        let page = details_page_rows(&view_at(true), &zh).join("\n");
        assert!(!page.contains("文件"), "{page}");
        assert!(!page.contains("system"), "{page}");
    }

    /// r199 C4: the `[D]/[Q]` row starts at the same column on the menu and details pages.
    #[test]
    fn the_details_and_menu_rows_share_the_q_column() {
        let q_column = |row: &str| {
            let at = row.find("[Q]").expect("[Q] in row");
            display_width(&row[..at])
        };
        for lang in ["zh_CN.UTF-8", "en_US.UTF-8"] {
            let t = text_for(lang);
            let view = view_at(true);
            let menu = menu_lines(&view, &t, Style::plain());
            let details_keys = details_menu_row(&view, &t);
            let q_menu = q_column(&menu[2]);
            let q_details = q_column(&details_keys);
            assert_eq!(
                q_menu, q_details,
                "{lang}: menu={:?} details={:?}",
                menu[2], details_keys
            );
        }
    }

    /// TASKS r102 T140: at 83 columns the tier and action rows share the same starts;
    /// `[F]/[D]` under `[1]`, `[T]` under `[2]`, `[R]` under `[3]`, `[Q]` under `[4]`.
    #[test]
    fn the_wide_menu_shares_one_set_of_columns() {
        let column = |row: &str, needle: &str| {
            let at = row.find(needle).expect("needle");
            display_width(&row[..at])
        };
        for lang in ["zh_CN.UTF-8", "en_US.UTF-8"] {
            let t = text_for(lang);
            let view = view_at(true);
            let lines = menu_lines_in(&view, &t, Style::plain(), 83);
            assert_eq!(lines.len(), 3, "{lines:?}");
            let (tier, ftr, dq) = (&lines[0], &lines[1], &lines[2]);
            let starts: Vec<usize> = (1..=4).map(|n| column(tier, &format!("[{n}]"))).collect();
            assert_eq!(column(ftr, "[F]"), starts[0], "{lang}: {ftr}");
            assert_eq!(column(ftr, "[T]"), starts[1], "{lang}: {ftr}");
            assert_eq!(column(ftr, "[R]"), starts[2], "{lang}: {ftr}");
            assert_eq!(column(dq, "[D]"), starts[0], "{lang}: {dq}");
            assert_eq!(column(dq, "[Q]"), starts[1], "{lang}: {dq}");
            for line in &lines {
                assert!(
                    display_width(line) <= 83,
                    "{lang}: {} > 83: {line:?}",
                    display_width(line)
                );
            }
            // r192 S2: both languages use the short action words in the menu grid.
            if lang.starts_with("zh") {
                assert!(ftr.contains(t.tray_word_short), "{ftr}");
                assert_eq!(starts, [2, 20, 38, 56], "{lang}: {starts:?}");
            } else {
                assert!(
                    ftr.contains("Tray (on)") && !ftr.contains("Tray autostart"),
                    "{ftr}"
                );
            }
        }
    }

    /// TASKS r102 T140: the fallback at 80 (en) and 64 (zh) is 3+2, every row fits.
    #[test]
    fn the_narrow_menu_falls_back_to_3_plus_2() {
        for (lang, cols) in [("en_US.UTF-8", 80), ("zh_CN.UTF-8", 64)] {
            let t = text_for(lang);
            let view = view_at(true);
            let lines = menu_lines_in(&view, &t, Style::plain(), cols);
            assert_eq!(lines.len(), 3);
            assert!(
                lines[1].contains("[F]") && lines[1].contains("[R]"),
                "{lines:?}"
            );
            assert!(
                lines[2].contains("[D]") && lines[2].contains("[Q]"),
                "{lines:?}"
            );
            for line in &lines {
                assert!(display_width(line) <= cols, "{lang}: {line:?}");
            }
        }
    }

    /// TASKS r102 T140: only the coloured status sentence is bold; `strip_ansi` is the plain
    /// sentence and the plain style never emits an escape.
    #[test]
    fn the_status_sentence_is_bold_in_the_coloured_menu_only() {
        let t = text_for("zh_CN.UTF-8");
        let view = view_at(true);
        let plain = view.status_sentence(&t);
        let coloured = status_row(&view, &t, Style::color());
        assert!(coloured.contains("\x1b[1m"), "{coloured:?}");
        assert_eq!(strip_ansi(&coloured), plain);
        assert!(!status_row(&view, &t, Style::plain()).contains('\x1b'));
        // Hot keeps the danger tail; the base is still bold and strips to the same sentence.
        let hot = View {
            t_max: Some(50.0),
            temps: temps(&[("skin1", 44.0), ("vr", 50.0)]),
            ..view_at(true)
        };
        let coloured = status_row(&hot, &t, Style::color());
        assert!(
            coloured.contains("\x1b[1m") && coloured.contains("\x1b[91;1m"),
            "{coloured:?}"
        );
        assert_eq!(strip_ansi(&coloured), hot.status_text(&t));
    }

    /// TASKS r105 T146: the details show the applier's actual EPP/turbo when the record is
    /// ok/delegated and both values parse; otherwise the inferred lever.
    #[test]
    fn the_details_prefer_the_applier_actual_values() {
        let inferred = (1, "balance_performance");
        assert_eq!(
            applied_lever(
                Some(EppApplied::Ok),
                Some("0"),
                Some("performance"),
                inferred
            ),
            (0, "performance".to_owned())
        );
        assert_eq!(
            applied_lever(
                Some(EppApplied::Delegated),
                Some("1"),
                Some("balance_performance"),
                (0, "performance")
            ),
            (1, "balance_performance".to_owned())
        );
        for (applied, no, epp) in [
            (Some(EppApplied::Error), Some("0"), Some("performance")),
            (None, None, None),
            (Some(EppApplied::Ok), Some("x"), Some("performance")),
            (Some(EppApplied::Ok), Some("0"), Some("")),
            (Some(EppApplied::Ok), None, Some("performance")),
        ] {
            assert_eq!(
                applied_lever(applied, no, epp, inferred),
                (1, "balance_performance".to_owned()),
                "{applied:?} {no:?} {epp:?}"
            );
        }
    }
}

/// TASKS r130 T225: "no acpi_call" is its own calm sentence, not "the executor is not
/// responding". Both languages are exact, the tooltip and the menu use the same text, and
/// the four readings stay `-` (nothing is invented).
#[test]
fn no_acpi_call_says_whose_the_fan_is() {
    let view = View {
        reachable: false,
        no_ec_writer: true,
        ..view_at(true)
    };
    let zh = text_for("zh_CN.UTF-8");
    let en = text_for("en_US.UTF-8");
    assert_eq!(
        view.status_text(&zh),
        "未检测到 acpi_call · 风扇和功耗由固件接管; 档位只调 CPU 策略"
    );
    assert_eq!(
        view.status_text(&en),
        "acpi_call not found · fan and power are the firmware's; tiers only set the CPU \
         policy"
    );
    assert_eq!(tooltip_line(&view, &zh), view.status_text(&zh));
    assert_eq!(tooltip_line(&view, &en), view.status_text(&en));

    let rows = details_rows(&view, &en);
    assert_eq!(
        rows[0],
        "acpi_call not found · fan and power are the firmware's; tiers only set the CPU policy"
    );
    assert_eq!(rows.len(), 5);
    for row in &rows[1..] {
        assert!(row.ends_with('-'), "a reading must stay `-`: {row}");
    }

    // The same silence WITHOUT the dark flag keeps the r129 sentence.
    let broken = View {
        reachable: false,
        ..view_at(true)
    };
    assert_eq!(broken.status_text(&en), "the executor is not responding");
}

/// TASKS r131 T227: the governor's own continuous curve claims `override:<n>` exactly like a
/// third party's `fan-speed`. The `Continuous` fan source (same boot) says who wrote it, so
/// the sentence must name sv's curve instead of calling the governor a human; a human's
/// marker still wins, and a released/EC override is still manual.
#[test]
fn the_governors_curve_is_not_called_manual() {
    let zh = text_for("zh_CN.UTF-8");
    let en = text_for("en_US.UTF-8");
    let curve = View {
        claim: "override:10".to_owned(),
        fan_source: Some(sv_core::FanSource::Continuous),
        fan_source_source: Some(PolicySource::File),
        ..view_at(true)
    };
    assert_eq!(
        curve.status_text(&zh),
        "风扇由 sv 曲线控制（10 %），档位和功耗上限照常"
    );
    assert_eq!(
        curve.status_text(&en),
        "fan on sv's curve (10%), tiers and PL still apply"
    );
    // The tooltip and the menu row go through the same sentence: they cannot disagree.
    assert_eq!(tooltip_line(&curve, &zh), curve.status_text(&zh));

    // The human's marker still wins over the curve.
    let marked = View {
        manual: true,
        ..curve.clone()
    };
    assert!(
        marked.status_text(&zh).contains("风扇手动钉在 10 %"),
        "{}",
        marked.status_text(&zh)
    );

    // TASKS r138 S4: a released source + positive claim is the load-edge acquisition shape.
    // It must NOT be called manual; one tick later `continuous` names the governor.
    let acquiring = View {
        claim: "override:5".to_owned(),
        fan_source: Some(sv_core::FanSource::Released),
        fan_source_source: Some(PolicySource::File),
        ..view_at(true)
    };
    assert!(
        !acquiring.status_text(&zh).contains("手动"),
        "{}",
        acquiring.status_text(&zh)
    );
    assert!(
        acquiring.status_text(&zh).contains("风扇刚拉到 5 %"),
        "{}",
        acquiring.status_text(&zh)
    );

    // Continuous with no confirming number must not fall back to "manual" either.
    let no_number = View {
        claim: "auto:cool".to_owned(),
        ..curve.clone()
    };
    assert!(
        no_number
            .status_text(&zh)
            .contains("风扇由 sv 曲线控制（0 %）"),
        "{}",
        no_number.status_text(&zh)
    );

    // A `Manual` source without a duty and WITHOUT the marker: the RECORD alone must not
    // claim a marker exists (r158 S1; the marker case above is the other sentence).
    let manual_source = View {
        claim: "auto:cool".to_owned(),
        fan_source: Some(sv_core::FanSource::Manual),
        fan_source_source: Some(PolicySource::File),
        ..view_at(true)
    };
    assert_eq!(
        manual_source.status_text(&zh),
        "来源记录说手动，但没有手动标记、也没有手动占空比（按未知处理）"
    );
}

/// TASKS r132 T228: without acpi_call the firmware switch cannot hand anything over, so both
/// UIs must agree it is "not applicable" -- and a Live/Broken view keeps the on/off label.
#[test]
fn the_firmware_switch_is_not_applicable_without_acpi_call() {
    let dark = View {
        reachable: false,
        no_ec_writer: true,
        ..view_at(true)
    };
    let live = view_at(true);
    let broken = View {
        reachable: false,
        ..view_at(true)
    };
    let zh = text_for("zh_CN.UTF-8");
    let en = text_for("en_US.UTF-8");
    assert_eq!(firmware_inert(&dark, &zh), Some(zh.firmware_inert_note));
    assert_eq!(firmware_inert(&live, &zh), None);
    assert_eq!(firmware_inert(&broken, &zh), None);

    let joined = menu_lines(&dark, &zh, Style::plain()).join("\n");
    assert!(joined.contains("[F] 固件(不适用)"), "{joined}");
    // 120 columns force the full English label (at 80 the layout picks the compact word).
    let joined = menu_lines_in(&dark, &en, Style::plain(), 120).join("\n");
    assert!(joined.contains("[F] Firmware (n/a)"), "{joined}");
    // The 3+2 fallback (narrow) uses the short label but the same token.
    let joined = menu_lines_in(&dark, &zh, Style::plain(), 60).join("\n");
    assert!(joined.contains("[F] 固件(不适用)"), "{joined}");

    // Live keeps the old on/off states.
    let joined = menu_lines(&live, &zh, Style::plain()).join("\n");
    assert!(joined.contains("[F] 固件(关)"), "{joined}");
}

/// TASKS r133 T229: the CPU package temperature is a LOCAL sysfs read, so it stays visible
/// when the executor is unreachable; the three EC-derived readings stay `-`.
#[test]
fn an_unreachable_view_keeps_the_local_cpu_temperature() {
    let view = View {
        reachable: false,
        cpu_c: Some(48),
        ..view_at(true)
    };
    let en = text_for("en_US.UTF-8");
    let rows = readings_rows(&view, &en);
    assert_eq!(rows.len(), 4);
    assert!(rows[1].ends_with("48 °C"), "{rows:?}");
    for index in [0, 2, 3] {
        assert!(rows[index].ends_with('-'), "row {index}: {rows:?}");
    }
    // The details page keeps the same rows below the sentence.
    let details = details_rows(&view, &en);
    assert!(details[2].ends_with("48 °C"), "{details:?}");

    // Live was already showing it; pin that it still does.
    let live = View {
        cpu_c: Some(48),
        ..view_at(true)
    };
    assert!(readings_rows(&live, &en)[1].ends_with("48 °C"));
}

/// TASKS r147 S1/S2: the ONE platform sentence, four states. Supported machines get no line
/// (nothing changed); forced is always visible (a drill); unsupported/unknown name the reason.
#[test]
fn the_platform_notice_covers_four_states() {
    use sv_core::platform::{PlatformRead, PlatformSource};
    let zh = text_for("zh_CN.UTF-8");
    assert!(platform_notice(&PlatformRead::assumed(), &zh).is_none());

    let forced = PlatformRead::new("XPS-13", true, PlatformSource::Record);
    let line = platform_notice(&forced, &zh).expect("forced is visible");
    assert!(
        line.contains("forced platform") && line.contains("XPS-13"),
        "{line}"
    );
    // TASKS r148 S1: forced must not swallow "unsupported".
    assert!(line.contains("不受支持"), "{line}");
    assert!(line.contains("仅演练"), "{line}");
    assert!(line.contains("CF-SV1"), "{line}");

    // Forced on a SUPPORTED model is just the drill note (no false "not supported").
    let forced_ok = PlatformRead::new("CFSV1-2", true, PlatformSource::Record);
    let line = platform_notice(&forced_ok, &zh).expect("forced is visible");
    assert!(line.contains("forced platform"), "{line}");
    assert!(!line.contains("不受支持"), "{line}");

    let other = PlatformRead::new("XPS-13", false, PlatformSource::Dmi);
    let line = platform_notice(&other, &zh).expect("unsupported is visible");
    assert!(line.contains("unsupported-platform"), "{line}");
    assert!(line.contains("CFSV1"), "the allowlist is named: {line}");
    assert!(line.contains("XPS-13"), "the model is named: {line}");
    assert!(line.contains("未写入"), "nothing written: {line}");

    let unknown = PlatformRead::unknown();
    let line = platform_notice(&unknown, &zh).expect("unknown is visible");
    assert!(line.contains("platform-unknown"), "{line}");

    // English says the same thing and never leaks CJK.
    let en = text_for("en_US.UTF-8");
    let line = platform_notice(&other, &en).expect("visible");
    assert!(line.contains("this build drives CFSV1* only"), "{line}");

    let line = platform_notice(&forced, &en).expect("visible");
    assert!(line.contains("not supported"), "{line}");
    assert!(!line.contains("nothing was written"), "{line}");
    assert!(
        !line.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
        "{line}"
    );
}
