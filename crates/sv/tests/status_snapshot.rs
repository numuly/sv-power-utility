#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! §P5 acceptance: one `sv status` sends ONE request, and it is the LEAN snapshot (TASKS S4/F9:
//! the full status plus 5 temperatures + CEFM/EPLE = 7 EC reads instead of 11).
//!
//! A real unix socket stands in for the executor and counts the requests; the real `sv`
//! binary is spawned against it, so this is the CLI path, not a unit-level approximation.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SNAPSHOT: &str = concat!(
    r#"{"reply":"snapshot","status":{"reply":"status","mode":"live","authoritative":true,"#,
    r#""ppd":"balanced","ppd_error":null,"fan":"auto:quiet","profile_config":{"balanced":{"#,
    r#""fan_profile":"cool"}},"limits":{"pl1":10,"pl2":10},"limits_known":true,"#,
    r#""power_mode":null,"power_watts":2.5,"power_window_s":240.0,"#,
    r#""effective_tier":"balanced"},"state":{"temperatures_c":{"#,
    r#""skin1":30.0,"skin2":29.0,"vr":33.0,"memory":31.0,"charger1":29.0},"aml":{},"#,
    r#""platform":{}}}"#
);

/// TASKS r177 S2: a nanosecond suffix keeps two concurrent runs (or a stale directory from a
/// crashed earlier run) from ever sharing a socket path.
fn scratch_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()))
}

#[test]
fn sv_status_sends_exactly_one_snapshot() {
    let dir = scratch_dir("sv-status-snapshot");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("control.sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind");

    let (tx, rx) = mpsc::channel::<String>();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut line = String::new();
        BufReader::new(stream.try_clone().expect("clone"))
            .read_line(&mut line)
            .expect("read");
        tx.send(line.trim().to_owned()).expect("send request");
        let mut writer = stream;
        writer.write_all(SNAPSHOT.as_bytes()).expect("write");
        writer.write_all(b"\n").expect("newline");
        let _ = writer.shutdown(std::net::Shutdown::Both);

        // A second connection would mean the old two-request path was taken. Wait briefly so
        // a fallback has a chance to show up; nonblocking would race the CLI's exit.
        let _ = listener.set_nonblocking(true);
        std::thread::sleep(Duration::from_millis(300));
        // TASKS r168 S1 SIGN-OFF (Rust 2024 temporary drop order): the `accept()` result
        // temporary drops before `writer` now, not after. Both are plain socket fds whose
        // Drop only closes them (no lock, no message); an unused accepted fd closing a few
        // statements earlier cannot change whether a SECOND connection arrived, which is
        // all this assertion checks.
        if let Ok((_second, _)) = listener.accept() {
            tx.send("<second connection>".to_owned()).expect("send");
        }
    });

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sv"))
        .arg("--socket")
        .arg(&path)
        .arg("status")
        .output()
        .expect("run sv");
    // TASKS r177 S2: 15 s instead of 5 s so a loaded CI runner cannot turn a slow CLI spawn
    // into a false failure. The request count assertion below is unchanged.
    let request = rx.recv_timeout(Duration::from_secs(15)).expect("request");
    server.join().expect("server");

    assert!(
        output.status.success(),
        "sv status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        request, r#"{"command":"snapshot-lean"}"#,
        "one snapshot-lean request (7 EC reads, not the full 11)"
    );
    assert!(
        rx.try_recv().is_err(),
        "sv status opened a second connection"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("executor live"), "{stdout}");
    assert!(stdout.contains("temps"), "{stdout}");
    // TASKS S4/F7: a 240 s window is an average, and the line must say so.
    assert!(stdout.contains("power    2.5 W (avg 240 s)"), "{stdout}");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

/// TASKS r146 S1: `sv status --json` is a pass-through -- a cleared `power_mode` (r142) must
/// reach scripts as `null`, not as the last applied profile.
#[test]
fn sv_status_json_keeps_a_cleared_power_mode_null() {
    let dir = scratch_dir("sv-status-json");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("control.sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind");
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut writer = stream;
        writer.write_all(SNAPSHOT.as_bytes()).expect("write");
        writer.write_all(b"\n").expect("newline");
        let _ = writer.shutdown(std::net::Shutdown::Both);
    });
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sv"))
        .args(["--json", "--socket"])
        .arg(&path)
        .arg("status")
        .output()
        .expect("run sv");
    server.join().expect("server");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert!(value["power_mode"].is_null(), "{value}");
    // TASKS r151: the auto controller's threshold is additive; an old/absent record is null.
    assert!(value.get("auto_busy").is_some(), "{value}");
    assert!(value.get("auto_cores").is_some(), "{value}");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}
