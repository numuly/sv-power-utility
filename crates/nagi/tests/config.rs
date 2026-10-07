//! Ported config/CLI behavior tests (DESIGN.md §4.6): the INI parser must read
//! the shipped example, tolerate comments and section ordering, the CLI
//! overrides must win, and invalid tunables must be rejected loudly.

use nagi::config::{GovernorConfig, Ini};
use nagi_core::Params;
use std::path::PathBuf;

#[test]
fn example_config_parses_to_defaults() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../systemd/nagi.conf.example");
    let cfg = GovernorConfig::load(&path);
    let default = Params::default();
    assert_eq!(
        cfg.params, default,
        "example must document the real defaults"
    );
    assert_eq!(cfg.socket, PathBuf::from("/run/panafanpwr.sock"));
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
    let cfg = GovernorConfig::load(PathBuf::from("/nonexistent/nagi.conf").as_path());
    assert_eq!(cfg, GovernorConfig::default());
    assert!(cfg.warnings.is_empty());
}

#[test]
fn unparseable_value_warns_and_keeps_default() {
    let cfg = parse("[governor]\nhigh = 5O\ninterval = five\n");
    assert_eq!(
        cfg.params.high,
        Params::default().high,
        "typo keeps the default"
    );
    assert_eq!(cfg.params.interval, Params::default().interval);
    assert_eq!(cfg.warnings.len(), 2, "{:?}", cfg.warnings);
    assert!(cfg.warnings[0].contains("high"));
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
fn broken_hysteresis_is_rejected() {
    let cfg = parse("[governor]\nlow = 49\nreset_band = 3\nhigh = 50\n");
    let errors = cfg.validate().unwrap_err();
    assert!(errors.iter().any(|e| e.contains("dead-zone")), "{errors:?}");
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

#[test]
fn pl_target_c_enables_the_loop_with_defaults() {
    let cfg = parse("[governor]\npl_target_c = 45\n");
    let c = cfg.pl_control.expect("loop enabled");
    assert_eq!(
        (
            c.target_c,
            c.deadband_c,
            c.max_step_w,
            c.ceiling_c,
            c.baseline_w
        ),
        (45, 1, 1, 85, 10)
    );
    assert_eq!(cfg.pl_watts, None);
    assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());

    // Absent or explicitly empty = no loop.
    assert!(parse("[governor]\ninterval = 5\n").pl_control.is_none());
    assert!(parse("[governor]\npl_target_c =\n").pl_control.is_none());
}

#[test]
fn a_fixed_cap_and_a_loop_are_mutually_exclusive() {
    let cfg = parse("[governor]\npl_watts = 6\npl_target_c = 45\n");
    let errs = cfg.validate().unwrap_err();
    assert!(
        errs.iter().any(|e| e.contains("mutually exclusive")),
        "{errs:?}"
    );
}

#[test]
fn an_unreachable_pl_target_is_rejected() {
    let cfg = parse("[governor]\npl_target_c = 30\n");
    let errs = cfg.validate().unwrap_err();
    assert!(
        errs.iter().any(|e| e.contains("reachable range")),
        "{errs:?}"
    );
}

fn parse(text: &str) -> GovernorConfig {
    // Exercise the real load path via a temp file, so comments/formatting are
    // handled exactly as in production. Unique name: tests run in parallel.
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("nagi-cfg-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("nagi.conf");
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
    // configparser lower-cases option names; a `HIGH = 60` typo must not be
    // silently ignored.
    let cfg = parse("[governor]\nHIGH = 60\nLOW = 45\nRESET_BAND = 5\n");
    assert_eq!(cfg.params.high, 60);
    assert_eq!(cfg.params.low, 45);
    assert_eq!(cfg.params.reset_band, 5);
    assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
}

#[test]
fn empty_bootstrap_at_disables_bootstrap() {
    let cfg = parse("[governor]\nbootstrap_at =\n");
    assert!(cfg.params.bootstrap_at.is_empty());
    assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
    assert!(cfg.validate().is_ok());
}
