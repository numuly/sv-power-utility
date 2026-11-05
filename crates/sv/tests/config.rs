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
    let cfg = GovernorConfig::load(&path);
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
    assert_eq!(cfg.max_ticks, Some(1));
}

#[test]
fn missing_file_is_all_defaults() {
    let cfg = GovernorConfig::load(PathBuf::from("/nonexistent/sv.conf").as_path());
    assert_eq!(cfg, GovernorConfig::default());
    assert!(cfg.warnings.is_empty());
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
    let cfg = GovernorConfig::load(&path);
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
