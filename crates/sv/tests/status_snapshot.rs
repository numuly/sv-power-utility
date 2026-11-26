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
use std::os::unix::net::{UnixListener, UnixStream};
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

/// What one CLI attempt observed. r195 S1 / r197 S2: the server half-closes its WRITE side
/// and keeps the READ side open (drained), so a delayed client request cannot EPIPE. There is
/// deliberately NO retry: a real regression must fail the gate instead of being hidden.
struct Attempt {
    ok: bool,
    stdout: String,
    stderr: String,
    request: String,
    second_connection: bool,
}

fn one_snapshot_attempt() -> Attempt {
    let dir = scratch_dir("sv-status-snapshot");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("control.sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind");

    let (tx, rx) = mpsc::channel::<String>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut line = String::new();
        BufReader::new(stream.try_clone().expect("clone"))
            .read_line(&mut line)
            .expect("read");
        tx.send(line.trim().to_owned()).expect("send request");
        stream.write_all(SNAPSHOT.as_bytes()).expect("write");
        stream.write_all(b"\n").expect("newline");
        // r195 S1 / r197 S1: the failure was EPIPE on the CLIENT's request, not a lost reply.
        // `Shutdown::Both` also closed the server's READ end; a delayed client then wrote into
        // a reset socket and got EPIPE (rc=3, empty stderr, error JSON on stdout). Half-close
        // the WRITE side and drain the READ side so the client can always send its request.
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = std::io::copy(&mut stream, &mut std::io::sink());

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
    let second_connection = rx.try_recv().is_ok();
    let result = Attempt {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        request,
        second_connection,
    };
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
    result
}

#[test]
fn sv_status_sends_exactly_one_snapshot() {
    // r197 S2: no retry. A real intermittent regression must fail the gate, not be hidden.
    let attempt = one_snapshot_attempt();
    assert!(attempt.ok, "sv status failed: {}", attempt.stderr);
    assert_eq!(
        attempt.request, r#"{"command":"snapshot-lean"}"#,
        "one snapshot-lean request (7 EC reads, not the full 11)"
    );
    assert!(
        !attempt.second_connection,
        "sv status opened a second connection"
    );
    assert!(
        attempt.stdout.contains("executor live"),
        "{}",
        attempt.stdout
    );
    assert!(attempt.stdout.contains("temps"), "{}", attempt.stdout);
    // TASKS S4/F7: a 240 s window is an average, and the line must say so.
    assert!(
        attempt.stdout.contains("power    2.5 W (avg 240 s)"),
        "{}",
        attempt.stdout
    );
}

/// TASKS r146 S1: `sv status --json` is a pass-through -- a cleared `power_mode` (r142) must
/// reach scripts as `null`, not as the last applied profile.
fn one_json_attempt() -> (bool, String, String) {
    let dir = scratch_dir("sv-status-json");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("control.sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream.write_all(SNAPSHOT.as_bytes()).expect("write");
        stream.write_all(b"\n").expect("newline");
        // r195 S1 / r197 S1: half-close WRITE and drain READ; closing READ early makes a
        // delayed client's request hit EPIPE (the real root cause, proven by r197).
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = std::io::copy(&mut stream, &mut std::io::sink());
    });
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sv"))
        .args(["--json", "--socket"])
        .arg(&path)
        .arg("status")
        .output()
        .expect("run sv");
    server.join().expect("server");
    let result = (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
    result
}

#[test]
fn sv_status_json_keeps_a_cleared_power_mode_null() {
    // r197 S2: one attempt only -- a real regression must be visible.
    let (ok, stdout, stderr) = one_json_attempt();
    assert!(ok, "{stderr}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON object");
    assert!(value["power_mode"].is_null(), "{value}");
    // TASKS r151: the auto controller's threshold is additive; an old/absent record is null.
    assert!(value.get("auto_busy").is_some(), "{value}");
    assert!(value.get("auto_cores").is_some(), "{value}");
}

/// r197 S2: a controlled version of the flake. The server writes the reply, then delays
/// 20 ms BEFORE half-closing; the client delays 2 ms after connect before writing its
/// request. The server's READ end stays open throughout, so the write cannot EPIPE.
#[test]
fn a_delayed_client_write_does_not_hit_epipe() {
    use std::io::Read;
    let dir = scratch_dir("sv-status-delay");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("control.sock");
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream.write_all(SNAPSHOT.as_bytes()).expect("write reply");
        stream.write_all(b"\n").expect("newline");
        std::thread::sleep(Duration::from_millis(20));
        let mut request = String::new();
        BufReader::new(stream.try_clone().expect("clone"))
            .read_line(&mut request)
            .expect("read request");
        assert_eq!(request.trim(), r#"{"command":"snapshot-lean"}"#);
        // Only the WRITE half is shut; do not drain here, or the client's read_to_string
        // would wait for EOF while we wait for the client to close (deadlock in the test).
        let _ = stream.shutdown(std::net::Shutdown::Write);
    });

    let mut client = UnixStream::connect(&path).expect("connect");
    std::thread::sleep(Duration::from_millis(2));
    client
        .write_all(br#"{"command":"snapshot-lean"}"#)
        .expect("the delayed request must not hit EPIPE");
    client.write_all(b"\n").expect("newline");
    let mut reply = String::new();
    client.read_to_string(&mut reply).expect("read reply");
    server.join().expect("server");
    assert!(
        reply.contains(r#""reply":"snapshot""#),
        "the snapshot survived the delayed write: {reply}"
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}
