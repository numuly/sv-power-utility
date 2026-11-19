#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! TASKS r138 S1: `sv --json sensors` must leave exactly ONE JSON value on stdout, even when
//! the executor cannot answer. The regression was two objects (`Extra data` for json.load):
//! the degraded answer printed by the command plus the generic failure envelope from main.

use std::process::Command;

#[test]
fn a_failed_json_sensors_reads_as_one_object() {
    let out = Command::new(env!("CARGO_BIN_EXE_sv"))
        .args([
            "--json",
            "--socket",
            "/nonexistent/sv-sensors-test.sock",
            "sensors",
        ])
        .output()
        .expect("run sv sensors");
    assert_eq!(
        out.status.code(),
        Some(3),
        "the unreachable contract is exit 3"
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    // `from_str` rejects trailing data, which is exactly the `Extra data` failure.
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is one JSON value");
    assert_eq!(value["ok"], false);
    assert_eq!(value["degraded"], "executor-unreachable");
    assert!(value["reason"].is_string(), "{value}");
    assert!(value.get("cpu_c").is_some(), "{value}");
}

#[test]
fn a_failed_plain_sensors_prints_one_degraded_object_and_the_reason_on_stderr() {
    let out = Command::new(env!("CARGO_BIN_EXE_sv"))
        .args(["--socket", "/nonexistent/sv-sensors-test.sock", "sensors"])
        .output()
        .expect("run sv sensors");
    assert_eq!(out.status.code(), Some(3));
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("one degraded JSON value");
    assert_eq!(value["ok"], false);
    let stderr = String::from_utf8(out.stderr).expect("utf8 stderr");
    assert!(stderr.contains("EC telemetry unavailable"), "{stderr}");
}
