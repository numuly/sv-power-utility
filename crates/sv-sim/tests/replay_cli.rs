#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! `sv-sim replay` must stay reproducible and must never need a production path.

use std::process::Command;

const HOTFIX: &str = r#"{"t": 0.0, "skin1": 37.0, "skin2": 36.0, "vr": 42.0, "die": 48.0, "fan": "override:32", "limits": {"pl1": 12, "pl2": 12}, "power_watts": 6.0}
{"t": 5.0, "skin1": 37.4, "skin2": 36.4, "vr": 43.0, "die": 50.0, "fan": "override:32", "limits": {"pl1": 12, "pl2": 12}, "power_watts": 6.0}
{"t": 10.0, "skin1": 37.8, "skin2": 36.8, "vr": 44.0, "die": 52.0, "fan": "override:36", "limits": {"pl1": 12, "pl2": 12}, "power_watts": 7.0}"#;

const SOAK: &str = r#"{"at":"2026-11-08T00:00:00+00:00","claim":"auto:quiet","mode":"sv","trust_lost":"0","journal_errors":"0","reachable":true}
{"at":"2026-11-08T00:05:00+00:00","claim":"auto:quiet","mode":"sv","trust_lost":"0","journal_errors":"0","reachable":true}"#;

fn temp_file(name: &str, text: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("sv-sim-test-{}-{name}", std::process::id()));
    std::fs::write(&path, text).expect("write temp evidence");
    path
}

fn replay(path: &std::path::Path, mode: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_sv-sim"))
        .args(["replay", "--jsonl"])
        .arg(path)
        .args(["--mode", mode])
        .output()
        .expect("run sv-sim");
    assert!(
        output.status.success(),
        "sv-sim failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn hotfix_closed_reports_the_model_budget() {
    let path = temp_file("hotfix.jsonl", HOTFIX);
    let text = replay(&path, "closed");
    assert!(text.contains("skin MAE"), "{text}");
    assert!(text.contains("directional regression only"), "{text}");
}

#[test]
fn hotfix_open_reports_a_match_rate_and_first_divergence() {
    let path = temp_file("hotfix-open.jsonl", HOTFIX);
    let text = replay(&path, "open");
    assert!(text.contains("duty exact"), "{text}");
    assert!(text.contains("first duty divergence"), "{text}");
}

#[test]
fn a_clean_soak_window_is_labelled_diagnostic() {
    let path = temp_file("soak.jsonl", SOAK);
    let text = replay(&path, "open");
    assert!(text.contains("5 min sampling"), "{text}");
    assert!(text.contains("clean window"), "{text}");
}

#[test]
fn closed_soak_says_why_it_cannot_close_the_loop() {
    let path = temp_file("soak-closed.jsonl", SOAK);
    let text = replay(&path, "closed");
    assert!(text.contains("not applicable"), "{text}");
}

#[test]
fn replay_help_prints_usage_and_succeeds() {
    let output = Command::new(env!("CARGO_BIN_EXE_sv-sim"))
        .args(["replay", "--help"])
        .output()
        .expect("run sv-sim --help");
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    for needle in ["--jsonl", "--mode", "--ambient", "--since", "--until"] {
        assert!(text.contains(needle), "help missing {needle}: {text}");
    }
    assert!(text.contains("usage:"), "{text}");
}

#[test]
fn replay_without_arguments_still_fails_loudly() {
    let output = Command::new(env!("CARGO_BIN_EXE_sv-sim"))
        .arg("replay")
        .output()
        .expect("run sv-sim replay");
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("--jsonl"), "{text}");
}
