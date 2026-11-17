#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! Ported config/CLI behavior tests (DESIGN.md §4.6): the INI parser must read
//! the shipped example, tolerate comments and section ordering, the CLI
//! overrides must win, and invalid tunables must be rejected loudly.

use std::path::PathBuf;
use sv::config::{GovernorConfig, Ini};
use sv_core::Params;

#[test]
fn example_config_parses_to_defaults() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../systemd/sv.conf.example");
    let cfg = sv::config::load(&path);
    let default = Params::default();
    assert_eq!(
        cfg.params, default,
        "example must document the real defaults"
    );
    assert_eq!(cfg.socket, PathBuf::from("/run/sv/control.sock"));
    assert!(!cfg.dry_run);
    assert!(
        cfg.warnings.is_empty(),
        "example must parse cleanly: {:?}",
        cfg.warnings
    );
    assert!(cfg.validate().is_ok(), "example must be valid");
}

#[test]
fn cli_overrides_file() {
    let mut cfg = GovernorConfig::default();
    cfg.apply_cli(
        true,
        Some(PathBuf::from("/tmp/x.sock")),
        Some(PathBuf::from("/tmp/hb")),
        true,
    );
    assert!(cfg.dry_run);
    assert_eq!(cfg.socket, PathBuf::from("/tmp/x.sock"));
    assert_eq!(cfg.heartbeat, Some(PathBuf::from("/tmp/hb")));
    // TASKS r114 T171: `--once` is its own flag; `--max-ticks` keeps the old path (the sim
    // traces depend on its final sleep).
    assert!(cfg.once);
    assert_eq!(cfg.max_ticks, None);
}

#[test]
fn missing_file_is_all_defaults() {
    let cfg = sv::config::load(PathBuf::from("/nonexistent/sv.conf").as_path());
    assert_eq!(cfg, GovernorConfig::default());
    assert!(cfg.warnings.is_empty());
}

/// TASKS S5: a file that EXISTS but cannot be read must not look like a clean default config.
#[test]
fn unreadable_file_warns_instead_of_silently_defaulting() {
    let dir = std::env::temp_dir().join(format!("sv-cfg-eisdir-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = sv::config::load(&dir);
    assert!(
        cfg.warnings.iter().any(|w| w.contains("cannot read")),
        "{:?}",
        cfg.warnings
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// TASKS S5: a typo must not look like it took effect.
#[test]
fn an_unknown_governor_key_warns() {
    let cfg = parse("[governor]\nfan_continuos = true\n");
    assert!(
        cfg.warnings
            .iter()
            .any(|w| w.contains("fan_continuos") && w.contains("no effect")),
        "{:?}",
        cfg.warnings
    );
}

/// TASKS S5: the example advertises `pl_step_interval`; it must actually be read.
#[test]
fn pl_step_interval_and_die_reflex_c_are_parsed() {
    let cfg = parse("[governor]\npl_step_interval = 30\ndie_reflex_c = 95\n");
    assert_eq!(cfg.params.pl_step_interval, 30);
    assert_eq!(cfg.params.die_reflex_c, 95);
    assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
}

#[test]
fn unparseable_value_warns_and_keeps_default() {
    let cfg = parse("[governor]\nlow = 4O\ninterval = five\n");
    assert_eq!(
        cfg.params.low,
        Params::default().low,
        "typo keeps the default"
    );
    assert_eq!(cfg.params.interval, Params::default().interval);
    assert_eq!(cfg.warnings.len(), 2, "{:?}", cfg.warnings);
    assert!(cfg.warnings[0].contains("low"));
    assert!(cfg.warnings[1].contains("interval"));
}

/// TASKS S6: one typo in the continuous-fan block must be a startup error, not a dead fan.
#[test]
fn a_bad_continuous_fan_value_is_rejected() {
    type Mutate = fn(&mut GovernorConfig);
    let cases: &[(&str, Mutate)] = &[
        ("fan_kp_pct_c", |c| c.fan_kp_pct_c = -1),
        ("fan_rate_pct", |c| c.fan_rate_pct = 0),
        ("fan_duty_max", |c| c.fan_duty_max = 255),
        ("fan_duty_min", |c| {
            c.fan_duty_min = 60;
            c.fan_duty_max = 50;
        }),
        ("fan_deadband_c", |c| c.fan_deadband_c = -1),
        ("fan_die_scale", |c| c.fan_die_scale = 0),
        // TASKS S10: the usable range starts at 5 C, so 4 (not 19) is the invalid edge.
        ("fan_target_c", |c| c.fan_target_c = 4),
        ("fan_die_target_c", |c| c.fan_die_target_c = 59),
        ("fan_kp_pct_c", |c| c.fan_kp_pct_c = 3_000_000),
        ("fan_ki_centi_pct_c", |c| c.fan_ki_centi_pct_c = 20_000),
        ("fan_deadband_c", |c| c.fan_deadband_c = 11),
    ];
    for (name, mutate) in cases {
        let mut cfg = GovernorConfig::default();
        mutate(&mut cfg);
        let errors = cfg.validate().unwrap_err();
        assert!(
            errors.iter().any(|error| error.contains(name)),
            "{name}: {errors:?}"
        );
    }
    // The defaults (and therefore the shipped example) stay valid.
    assert!(GovernorConfig::default().validate().is_ok());
}

/// TASKS S10: an UPPER bound is what keeps a typo from becoming a silent outage. `interval`
/// past the sentinel's 150 s stale window makes the governor look dead every few minutes.
#[test]
fn an_out_of_range_timing_value_is_rejected() {
    type Mutate = fn(&mut GovernorConfig);
    let cases: &[(&str, Mutate)] = &[
        ("interval", |c| c.params.interval = 600),
        ("interval", |c| c.params.interval = 1),
        ("gap_reset", |c| c.params.gap_reset = 601),
        ("reassert_cool", |c| c.params.reassert_cool = 3601),
        ("reassert_quiet", |c| c.params.reassert_quiet = 7201),
        ("pl_reassert", |c| c.params.pl_reassert = 3601),
        ("pl_step_interval", |c| c.params.pl_step_interval = 3601),
        ("bootstrap_at", |c| c.params.bootstrap_at = vec![45, 4000]),
    ];
    for (name, mutate) in cases {
        let mut cfg = GovernorConfig::default();
        mutate(&mut cfg);
        let errors = cfg.validate().unwrap_err();
        assert!(
            errors.iter().any(|error| error.contains(name)),
            "{name}: {errors:?}"
        );
    }
    assert!(GovernorConfig::default().validate().is_ok());
}

/// TASKS r42 S3 / r114 T177: the tray and every `sv policy` consumer follow the config's
/// paths, but `sv-epp.path` still watches the DEFAULT files. A custom path therefore loses
/// the sub-second trigger (the 5 s timer is the backstop) and must warn -- for both the
/// mode file (which also degrades the sentinel's emergency direct read) and intent/turbo.
#[test]
fn a_non_default_policy_path_warns_about_the_trigger_and_the_sentinel_fallback() {
    let intent = parse("[governor]\nintent_file = /tmp/sv-tier\n");
    assert_eq!(intent.warnings.len(), 1, "{:?}", intent.warnings);
    assert!(
        intent.warnings[0].contains("sv-epp.path"),
        "{:?}",
        intent.warnings
    );

    let turbo = parse("[governor]\nturbo_file = /tmp/sv-turbo\n");
    assert_eq!(turbo.warnings.len(), 1, "{:?}", turbo.warnings);
    assert!(
        turbo.warnings[0].contains("sv-epp.path"),
        "{:?}",
        turbo.warnings
    );

    let mode = parse("[governor]\nmode_file = /tmp/sv-mode\n");
    assert_eq!(mode.warnings.len(), 1, "{:?}", mode.warnings);
    assert!(
        mode.warnings[0].contains("emergency direct read"),
        "{:?}",
        mode.warnings
    );

    // The default paths stay silent.
    assert!(parse("[governor]\nlow = 40\n").warnings.is_empty());
}

#[test]
fn write_storm_config_is_rejected() {
    // gap_reset = 0 would force a re-assert write every tick.
    let cfg = parse("[governor]\ngap_reset = 0\n");
    let errors = cfg.validate().unwrap_err();
    assert!(errors.iter().any(|e| e.contains("gap_reset")), "{errors:?}");
}

#[test]
fn retired_hysteresis_is_not_a_startup_error() {
    // 2026-11-05: `high`/`reset_band` are parsed for compatibility but no longer read. A
    // leftover `high = 50` must not reject a live `low` change (it used to fail with
    // "dead-zone overlaps the danger threshold").
    let cfg = parse("[governor]\nlow = 49\nreset_band = 3\nhigh = 50\n");
    assert!(
        cfg.validate().is_ok(),
        "retired knobs must not block a valid config: {:?}",
        cfg.validate().unwrap_err()
    );
    for key in ["high", "reset_band"] {
        assert!(
            cfg.warnings
                .iter()
                .any(|w| w.contains(key) && w.contains("retired")),
            "{key}: {:?}",
            cfg.warnings
        );
    }
}

#[test]
fn unsorted_bootstrap_is_rejected() {
    let cfg = parse("[governor]\nbootstrap_at = 180, 45\n");
    let errors = cfg.validate().unwrap_err();
    assert!(errors.iter().any(|e| e.contains("ascending")), "{errors:?}");
}

/// Stage A4: `pl_watts` is off unless set, and an out-of-envelope value is a
/// startup error rather than a clamped surprise.
#[test]
fn pl_watts_is_off_unless_configured() {
    assert_eq!(parse("[governor]\ninterval = 5\n").pl_watts, None);
    assert_eq!(parse("[governor]\npl_watts =\n").pl_watts, None);

    let cfg = parse("[governor]\npl_watts = 6\n");
    assert_eq!(cfg.pl_watts, Some(6));
    assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
}

#[test]
fn pl_watts_outside_the_envelope_is_rejected_at_startup() {
    for bad in [0u8, 2, 21, 255] {
        let cfg = parse(&format!("[governor]\npl_watts = {bad}\n"));
        let errs = cfg.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("pl_watts") && e.contains("envelope")),
            "pl_watts={bad}: {errs:?}"
        );
    }
}

#[test]
fn non_numeric_pl_watts_warns_and_stays_off() {
    let cfg = parse("[governor]\npl_watts = six\n");
    assert_eq!(cfg.pl_watts, None, "a typo must not enable PL control");
    assert!(
        cfg.warnings.iter().any(|w| w.contains("pl_watts")),
        "{:?}",
        cfg.warnings
    );
}

/// Stage A4: the PL heartbeat is tunable, and a value below the tick interval is
/// a startup error (it would fire every tick).
#[test]
fn pl_reassert_is_tunable_and_guarded() {
    let cfg = parse("[governor]\npl_reassert = 15\n");
    assert_eq!(cfg.params.pl_reassert, 15);
    assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());

    let cfg = parse("[governor]\ninterval = 5\npl_reassert = 1\n");
    assert!(
        cfg.validate()
            .unwrap_err()
            .iter()
            .any(|e| e.contains("pl_reassert")),
        "below the interval must be rejected"
    );
}

/// Hotfix v2.0.1: the continuous-fan integral gain is tunable, defaults to 0 (pure P = the
/// rollback), and a negative gain is rejected (it would drive the fan the wrong way).
#[test]
fn fan_ki_centi_pct_c_is_tunable_defaults_off_and_guarded() {
    assert_eq!(
        GovernorConfig::default().fan_ki_centi_pct_c,
        0,
        "the integral is off by default (pure P = the pre-hotfix behaviour)"
    );
    let cfg = parse("[governor]\nfan_ki_centi_pct_c = 20\n");
    assert_eq!(cfg.fan_ki_centi_pct_c, 20);
    assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());

    let cfg = parse("[governor]\nfan_ki_centi_pct_c = -5\n");
    assert!(
        cfg.validate()
            .unwrap_err()
            .iter()
            .any(|e| e.contains("fan_ki_centi_pct_c")),
        "a negative integral gain must be rejected"
    );
}

fn parse(text: &str) -> GovernorConfig {
    // Exercise the real load path via a temp file, so comments/formatting are
    // handled exactly as in production. Unique name: tests run in parallel.
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sv-cfg-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sv.conf");
    std::fs::write(&path, text).unwrap();
    let cfg = sv::config::load(&path);
    let _ = std::fs::remove_dir_all(&dir);
    cfg
}

#[test]
fn ini_parser_handles_inline_comments() {
    let ini = Ini::parse("[governor]\nhigh = 50  # hot threshold\n# full line\nlow = 40\n");
    assert_eq!(ini.get("governor", "high"), Some("50"));
    assert_eq!(ini.get("governor", "low"), Some("40"));
}

#[test]
fn uppercase_keys_are_accepted() {
    // configparser lower-cases option names; a `LOW = 45` typo must not be silently ignored.
    let cfg = parse("[governor]\nHIGH = 60\nLOW = 45\nRESET_BAND = 5\n");
    assert_eq!(cfg.params.low, 45);
    // HIGH/RESET_BAND are retired: still accepted, but the operator is told they do nothing.
    assert!(
        cfg.warnings.iter().any(|w| w.contains("high is retired")),
        "{:?}",
        cfg.warnings
    );
    assert!(
        cfg.warnings
            .iter()
            .any(|w| w.contains("reset_band is retired")),
        "{:?}",
        cfg.warnings
    );
}

#[test]
fn retired_knobs_warn_and_live_ones_do_not() {
    let cfg = parse("[governor]\nskin_band_c = 14\nambient_sysfs = /x\nambient_gain_pct = 50\n");
    for key in ["skin_band_c", "ambient_sysfs", "ambient_gain_pct"] {
        assert!(
            cfg.warnings
                .iter()
                .any(|w| w.contains(key) && w.contains("retired")),
            "{key}: {:?}",
            cfg.warnings
        );
    }
    // `low`, `skin_gate_c` and `skin_gate_hyst_c` are live: none may be reported as retired.
    let cfg = parse("[governor]\nlow = 41\nskin_gate_c = 42\nskin_gate_hyst_c = 4\n");
    assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
    assert_eq!(cfg.params.skin_gate_c, Some(42));
    assert_eq!(cfg.params.skin_gate_hyst_c, 4);

    // The default red line is ON (42 C, 1 C under the hard line) so a fresh config is safe.
    let cfg = parse("[governor]\ninterval = 5\n");
    assert_eq!(cfg.params.skin_gate_c, Some(42));
    assert_eq!(cfg.params.skin_gate_hyst_c, 3);

    // Retired knobs are parsed but no longer validated (2026-11-05): an old or nonsensical
    // value must not reject a config whose live knobs are fine.
    let cfg = parse("[governor]\nskin_band_c = 0\nambient_gain_pct = 201\n");
    assert!(cfg.validate().is_ok(), "{:?}", cfg.validate().unwrap_err());
}

#[test]
fn empty_bootstrap_at_disables_bootstrap() {
    let cfg = parse("[governor]\nbootstrap_at =\n");
    assert!(cfg.params.bootstrap_at.is_empty());
    assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
    assert!(cfg.validate().is_ok());
}

/// §4.4 #4: a CLI that defaults to a stale socket silently reads nothing. Pin the default to
/// the deployed executor path, so a rename cannot leave the CLI talking to a dead socket.
#[test]
fn the_cli_default_socket_is_the_deployed_one() {
    assert_eq!(sv::config::DEFAULT_SOCKET, "/run/sv/control.sock");
    assert_eq!(
        GovernorConfig::default().socket,
        PathBuf::from("/run/sv/control.sock")
    );
}
