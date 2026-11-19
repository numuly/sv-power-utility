#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! TASKS r147 S1: the real binary's platform gate.
//!
//! A fake record (same boot) is the ONLY input: the CLI reads it through the same
//! `sv_client::platform` module the governor and the tray use. A write command must exit 3
//! and leave every policy file untouched; a forced record proceeds (the drill path); a read
//! command still answers and carries the `platform` object.

use std::path::{Path, PathBuf};

fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .expect("boot id")
        .trim()
        .to_owned()
}

fn record(dir: &Path, supported: bool, forced: bool) -> PathBuf {
    let path = dir.join("platform");
    std::fs::write(
        &path,
        format!(
            "id=XPS-13\nsupported={}\nforced={}\nboot_id={}\npid=1\n",
            if supported { "yes" } else { "no" },
            if forced { "yes" } else { "no" },
            boot_id()
        ),
    )
    .expect("record");
    path
}

fn config(dir: &Path) -> PathBuf {
    let path = dir.join("sv.conf");
    std::fs::write(
        &path,
        format!(
            "[governor]\nsocket = {}\nintent_file = {}\nmode_file = {}\nturbo_file = {}\n",
            dir.join("control.sock").display(),
            dir.join("tier").display(),
            dir.join("mode").display(),
            dir.join("turbo").display()
        ),
    )
    .expect("config");
    path
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sv-platform-gate-{tag}-{}-{}",
        std::process::id(),
        sv_client::policy::unique_suffix()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn a_write_command_exits_three_and_writes_nothing_when_unsupported() {
    let dir = scratch("write");
    let conf = config(&dir);
    let record = record(&dir, false, false);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sv"))
        .env("SV_PLATFORM_RECORD", &record)
        .arg("--config")
        .arg(&conf)
        .args(["tier", "performance"])
        .output()
        .expect("run sv");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("unsupported-platform"), "{stderr}");
    assert!(stderr.contains("XPS-13"), "the model is named: {stderr}");
    assert!(
        !dir.join("tier").exists(),
        "the intent file must not be written"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_forced_record_proceeds_with_the_drill() {
    let dir = scratch("forced");
    let conf = config(&dir);
    let record = record(&dir, false, true);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sv"))
        .env("SV_PLATFORM_RECORD", &record)
        .arg("--config")
        .arg(&conf)
        .args(["tier", "performance"])
        .output()
        .expect("run sv");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("tier")).expect("tier written"),
        "performance\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_command_still_answers_and_carries_the_platform_object() {
    let dir = scratch("read");
    let conf = config(&dir);
    let record = record(&dir, false, false);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sv"))
        .env("SV_PLATFORM_RECORD", &record)
        // No mailbox: the degraded status branch, which must still answer (exit 0).
        .env("SV_ACPI_CALL", dir.join("no-acpi-call"))
        .arg("--config")
        .arg(&conf)
        .args(["--json", "status"])
        .output()
        .expect("run sv");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("one JSON document");
    let platform = value.get("platform").expect("the platform object");
    assert_eq!(platform["supported"], serde_json::json!(false));
    assert_eq!(platform["forced"], serde_json::json!(false));
    assert_eq!(platform["source"], serde_json::json!("record"));
    assert_eq!(platform["id"], serde_json::json!("XPS-13"));
    let _ = std::fs::remove_dir_all(&dir);
}
