#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! TASKS r145 S2: the DMI platform gate at the binary boundary.
//!
//! `sv-hw` writes the CF-SV1 EC contract; an unknown model must be refused BEFORE the
//! mailbox or the accessor lock is touched. `--force-platform` is the documented drill
//! bypass and `SV_HW_DMI_DIR` the test seam (the governor's own tests never need DMI).

use std::process::Command;

fn fake_dmi(product: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sv-hw-dmi-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("tmpdir");
    std::fs::write(dir.join("product_name"), format!("{product}\n")).expect("product_name");
    dir
}

fn run(dmi: &std::path::Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sv-hw"))
        .args(["--shadow", "--acpi", "/nonexistent/sv-acpi"])
        .args(extra)
        .env("SV_HW_DMI_DIR", dmi)
        // NEVER let a test replace the live record (`/run/sv-platform/platform`): the
        // governor reads it every tick, and a fake `supported=no` would put the real machine
        // into dormant-serving. Each fake DMI gets its own record file.
        .env("SV_PLATFORM_RECORD", dmi.join("platform"))
        .output()
        .expect("run sv-hw")
}

#[test]
fn a_non_sv1_platform_is_refused_before_the_mailbox() {
    let dmi = fake_dmi("XPS-13-9310");
    let out = run(&dmi, &[]);
    assert_eq!(out.status.code(), Some(1), "refused with exit 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unsupported platform"), "{stderr}");
    assert!(stderr.contains("--force-platform"), "{stderr}");
    // The ACPI path is never reached: the platform gate is first.
    assert!(!stderr.contains("not found"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dmi);
}

#[test]
fn force_platform_bypasses_the_gate() {
    let dmi = fake_dmi("XPS-13-9310");
    let out = run(&dmi, &["--force-platform"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("unsupported platform"), "{stderr}");
    assert!(
        stderr.contains("not found"),
        "the next gate is the mailbox: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dmi);
}

#[test]
fn an_sv1_dmi_passes_the_gate() {
    let dmi = fake_dmi("CFSV1-2");
    let out = run(&dmi, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("unsupported platform"), "{stderr}");
    assert!(stderr.contains("not found"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dmi);
}

#[test]
fn a_missing_dmi_is_refused() {
    let dir = std::env::temp_dir().join(format!(
        "sv-hw-dmi-missing-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let out = run(&dir, &[]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unsupported platform") || stderr.contains("cannot read"),
        "{stderr}"
    );
}

/// TASKS r147 S1: the read-only probe `sv-epp.sh` uses when no record exists. It must not
/// need a config, a mailbox or the accessor lock -- only the DMI directory.
#[test]
fn check_platform_answers_without_opening_the_mailbox() {
    let dmi = fake_dmi("CFSV1-2");
    let out = Command::new(env!("CARGO_BIN_EXE_sv-hw"))
        .arg("--check-platform")
        .env("SV_HW_DMI_DIR", &dmi)
        .output()
        .expect("run sv-hw");
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("id=CFSV1-2"), "{stdout}");
    assert!(stdout.contains("supported=yes"), "{stdout}");
    assert!(out.stderr.is_empty(), "no mailbox warning: {out:?}");

    let other = fake_dmi("XPS-13-9310");
    let out = Command::new(env!("CARGO_BIN_EXE_sv-hw"))
        .arg("--check-platform")
        .env("SV_HW_DMI_DIR", &other)
        .output()
        .expect("run sv-hw");
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("supported=no"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dmi);
    let _ = std::fs::remove_dir_all(&other);
}

/// TASKS r147 S1: the record is written BEFORE the refusal, so the governor / sv-epp / CLI
/// can see the same `supported=no` decision (and the model) without asking the executor.
#[test]
fn a_refusal_records_the_decision_for_other_writers() {
    let dmi = fake_dmi("XPS-13-9310");
    let record = std::env::temp_dir().join(format!(
        "sv-hw-record-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let out = Command::new(env!("CARGO_BIN_EXE_sv-hw"))
        .args(["--shadow", "--acpi", "/nonexistent/sv-acpi"])
        .env("SV_HW_DMI_DIR", &dmi)
        .env("SV_PLATFORM_RECORD", &record)
        .output()
        .expect("run sv-hw");
    assert_eq!(out.status.code(), Some(1));
    let text = std::fs::read_to_string(&record).expect("the record");
    assert!(text.contains("id=XPS-13-9310"), "{text}");
    assert!(text.contains("supported=no"), "{text}");
    assert!(text.contains("forced=no"), "{text}");
    assert!(
        text.contains(&format!(
            "boot_id={}",
            std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .expect("boot id")
                .trim()
        )),
        "{text}"
    );

    // A forced start records `forced=yes` (and still `supported=no`: it is a drill).
    let out = Command::new(env!("CARGO_BIN_EXE_sv-hw"))
        .args([
            "--shadow",
            "--acpi",
            "/nonexistent/sv-acpi",
            "--force-platform",
        ])
        .env("SV_HW_DMI_DIR", &dmi)
        .env("SV_PLATFORM_RECORD", &record)
        .output()
        .expect("run sv-hw");
    assert!(!out.status.success(), "the mailbox is the next gate");
    let text = std::fs::read_to_string(&record).expect("the record");
    assert!(text.contains("supported=no"), "{text}");
    assert!(text.contains("forced=yes"), "{text}");
    let _ = std::fs::remove_dir_all(&dmi);
    let _ = std::fs::remove_file(&record);
}
