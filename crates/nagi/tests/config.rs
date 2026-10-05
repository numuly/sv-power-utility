//! Ported config/CLI behavior tests (DESIGN.md §4.6): the INI parser must read
//! the shipped example, tolerate comments and section ordering, and the CLI
//! overrides must win.

use nagi::config::GovernorConfig;
use nagi_core::Params;
use std::path::PathBuf;

#[test]
fn example_config_parses_to_defaults() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../systemd/nagi.conf.example");
    let cfg = GovernorConfig::load(&path);
    let default = Params::default();
    assert_eq!(cfg.params, default, "example must document the real defaults");
    assert_eq!(cfg.socket, PathBuf::from("/run/panafanpwr.sock"));
    assert!(!cfg.dry_run);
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
}
