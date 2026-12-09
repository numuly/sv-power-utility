#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! TASKS S11: `sv restore` must not drop the manual-fan marker before the fan is free.
//!
//! The old order cleared the marker first and released second. When the executor REFUSED the
//! release, the human's `_FSL` stayed in place with no marker -- so the governor no longer
//! believed the fan was manual and overwrote it on the next tick. The tests serve the typed
//! protocol on a real UNIX socket, because `restore` builds its own client from a path.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use sv::service;
use sv_core::GovernorConfig;
use sv_ipc::typed::{Reply, Request};

/// Serve one request per connection until the listener is dropped.
fn serve(path: &Path, reply: impl Fn(&Request) -> Reply + Send + 'static) -> JoinHandle<()> {
    let listener = UnixListener::bind(path).expect("bind the scratch socket");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let Ok(reader) = stream.try_clone() else {
                continue;
            };
            let mut line = String::new();
            if BufReader::new(reader).read_line(&mut line).is_err() {
                continue;
            }
            let Ok(request) = serde_json::from_str::<Request>(line.trim()) else {
                let refused = Reply::Refused {
                    note: "bad request".to_owned(),
                };
                let _ = writeln!(stream, "{}", serde_json::to_string(&refused).unwrap());
                continue;
            };
            let reply = reply(&request);
            let _ = writeln!(stream, "{}", serde_json::to_string(&reply).unwrap());
        }
    })
}

fn scratch(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "sv-restore-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let socket = dir.join("control.sock");
    (dir, socket)
}

fn status(fan: &str) -> Reply {
    status_with(
        fan,
        Some(sv_ipc::typed::LimitsInForce { pl1: 10, pl2: 10 }),
        false,
    )
}

/// A status reply with the PL half spelled out (TASKS r66 T71: `limits=None` alone is not
/// evidence -- `limits_known` says whether the executor ever confirmed a write).
fn status_with(
    fan: &str,
    limits: Option<sv_ipc::typed::LimitsInForce>,
    limits_known: bool,
) -> Reply {
    Reply::Status {
        mode: "live".to_owned(),
        authoritative: true,
        ppd: None,
        ppd_error: None,
        fan: fan.to_owned(),
        profile_config: BTreeMap::new(),
        // A cap in force, so the PL hand-back is exercised too.
        limits,
        pl_mode: None,
        power_mode: None,
        power_watts: None,
        power_peak_w: None,
        effective_tier: None,
        power_window_s: None,
        limits_known,
    }
}

fn marker(path: &Path) -> PathBuf {
    path.join("manual-fan")
}

fn write_marker(path: &Path) {
    std::fs::write(
        marker(path),
        "source=fan-speed\nspeed=60\nboottime=1\nboot_id=test\n",
    )
    .expect("write the marker");
}

fn config(dir: &Path) -> GovernorConfig {
    // EVERY policy path, not just the marker: `restore` writes the mode and the tier, and the
    // defaults are the PRODUCTION files (`/var/lib/sv/...`). Leaving them in place made the
    // test park the real governor in `system` and the real tier on `balanced`.
    GovernorConfig {
        manual_fan_file: marker(dir),
        mode_file: dir.join("mode"),
        intent_file: dir.join("tier"),
        turbo_file: dir.join("turbo"),
        fan_source_file: dir.join("fan-source"),
        heartbeat: None,
        ..GovernorConfig::default()
    }
}

#[test]
fn a_refused_release_keeps_the_manual_marker() {
    let (dir, socket) = scratch("refused");
    write_marker(&dir);
    let server = serve(&socket, |request| match request {
        Request::Status => status("override:60"),
        // The executor is broken/unpatched: neither the hand-back nor the fan fallback lands.
        Request::ClearPowerLimits { .. } | Request::SetFanSpeed { .. } => Reply::Refused {
            note: "not supported (test)".to_owned(),
        },
        _ => Reply::Ack,
    });
    // A non-default policy makes the "policy half" observable (missing files are already
    // `system`/`auto` and would be reported as `already`, not written).
    std::fs::write(dir.join("mode"), "sv\n").unwrap();
    std::fs::write(dir.join("tier"), "performance\n").unwrap();
    // A refused release is a reported failure (exit 1), not a success -- but the marker must
    // still be there, which is the whole point of the ordering.
    match service::restore(&config(&dir), &socket, false) {
        Ok(report) => assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("kept the manual fan marker")),
            "{:?}",
            report.warnings
        ),
        Err(err) => {
            let message = err.to_string();
            assert!(
                message.contains("custom PL not cleared")
                    || message.contains("hand-back did not land"),
                "{err}"
            );
            // TASKS r114 T178: the policy half still lands, and the report says so.
            assert!(
                message.contains("EC half failed; policy half applied (mode/tier/turbo)"),
                "{err}"
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("mode")).unwrap().trim(),
                "system"
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("tier")).unwrap().trim(),
                "auto"
            );
        }
    }
    drop(server);
    assert!(
        marker(&dir).exists(),
        "a refused release must keep the marker"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_confirmed_release_clears_the_marker() {
    let (dir, socket) = scratch("ok");
    write_marker(&dir);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let server = serve(&socket, move |request| {
        log.lock().unwrap().push(format!("{request:?}"));
        match request {
            Request::Status => status("override:60"),
            _ => Reply::Ack,
        }
    });
    let reply = service::restore(&config(&dir), &socket, false).expect("restore returns a report");
    drop(server);
    assert!(
        !marker(&dir).exists(),
        "a confirmed release clears the marker"
    );
    let sent = requests.lock().unwrap().clone();
    assert!(
        sent.iter().any(|line| line.contains("ClearPowerLimits")),
        "the PL hand-back was sent: {sent:?}"
    );
    assert!(
        sent.iter().any(|line| line.contains("curve: Some(Cool)")),
        "the curve named is the durable cool one (TASKS S1): {sent:?}"
    );
    assert!(
        !sent.iter().any(|line| line.contains("SetFanSpeed")),
        "the success path must NOT send a second fan release (round 30 S8): {sent:?}"
    );
    assert!(
        reply
            .lines
            .iter()
            .any(|line| line.contains("cleared the manual fan marker"))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Round 30 S8: the hand-back is one `clear-power-limits` sequence; if that fails, the fan
/// half is sent alone. The fan may be free while the cap is still in force -- the marker goes
/// (the fan is free), but the command reports a failed step (exit 1), exactly like before.
#[test]
fn a_failed_hand_back_falls_back_to_the_fan_half() {
    let (dir, socket) = scratch("fan-fallback");
    write_marker(&dir);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let server = serve(&socket, move |request| {
        log.lock().unwrap().push(format!("{request:?}"));
        match request {
            Request::Status => status("override:60"),
            Request::ClearPowerLimits { .. } => Reply::Refused {
                note: "no clear (test)".to_owned(),
            },
            _ => Reply::Ack,
        }
    });
    let err = service::restore(&config(&dir), &socket, false)
        .expect_err("an uncleared cap is a failed step");
    drop(server);
    assert!(err.to_string().contains("custom PL not cleared"), "{err}");
    let sent = requests.lock().unwrap().clone();
    assert!(
        sent.iter().any(|line| line.contains("SetFanSpeed")),
        "the fan-half fallback was sent: {sent:?}"
    );
    assert!(
        sent.iter().any(|line| line.contains("SetFanProfile")),
        "the failed hand-back still selects the cool curve: {sent:?}"
    );
    assert!(
        !marker(&dir).exists(),
        "the fan half landed, so the marker goes"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// TASKS r66 T71: `sv restore` is the safety net, so it must not take a `None` cap at face
/// value. A restarted executor reports `limits=None, limits_known=false` -- it cannot see
/// what the EC holds, so an old cap or `_FSL` may still be in force. The hand-back is sent,
/// and neither "already" line is printed.
#[test]
fn restore_unknown_sends_the_hand_back_and_claims_nothing() {
    let (dir, socket) = scratch("unknown");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let server = serve(&socket, move |request| {
        log.lock().unwrap().push(format!("{request:?}"));
        match request {
            Request::Status => status_with("auto", None, false),
            _ => Reply::Ack,
        }
    });
    let report = service::restore(&config(&dir), &socket, false).expect("restore returns a report");
    drop(server);
    let sent = requests.lock().unwrap().clone();
    assert!(
        sent.iter().any(|line| line.contains("ClearPowerLimits")),
        "an unknown PL state must still hand back: {sent:?}"
    );
    assert!(
        report
            .lines
            .iter()
            .any(|line| line.contains("hand-back attempted")),
        "the report says what it did: {:?}",
        report.lines
    );
    assert!(
        !report
            .lines
            .iter()
            .any(|line| line.contains("already the firmware owns the PL")),
        "unknown is not evidence: {:?}",
        report.lines
    );
    assert!(
        !report
            .lines
            .iter()
            .any(|line| line.contains("already no fan override")),
        "a bare `auto` claim is not a read-back: {:?}",
        report.lines
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// TASKS r66 T71: a bare `auto` claim with no known PL state is not proof that `_FSL=0`;
/// the release/clear is sent even though the fan looks free.
#[test]
fn restore_unknown_with_a_dirty_fan_still_hands_back() {
    let (dir, socket) = scratch("unknown-dirty");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let server = serve(&socket, move |request| {
        log.lock().unwrap().push(format!("{request:?}"));
        match request {
            Request::Status => status_with("override:60", None, false),
            _ => Reply::Ack,
        }
    });
    let report = service::restore(&config(&dir), &socket, false).expect("restore returns a report");
    drop(server);
    let sent = requests.lock().unwrap().clone();
    assert!(
        sent.iter().any(|line| line.contains("ClearPowerLimits")),
        "the hand-back is sent: {sent:?}"
    );
    assert!(
        report
            .lines
            .iter()
            .any(|line| line.contains("PL state unknown")),
        "{:?}",
        report.lines
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// TASKS r66 T71 / TASKS r67 T86: only a CONFIRMED empty cap may skip the PL clear. The
/// FAN half still sends exactly one `SetFanProfile{Cool}`: `auto:*` is a claim, 0x79 is
/// write-only, and this used to send nothing at all while reporting "already".
#[test]
fn restore_known_empty_limits_are_the_only_already() {
    let (dir, socket) = scratch("known-empty");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let server = serve(&socket, move |request| {
        log.lock().unwrap().push(format!("{request:?}"));
        match request {
            Request::Status => status_with("auto:cool", None, true),
            _ => Reply::Ack,
        }
    });
    let report = service::restore(&config(&dir), &socket, false).expect("restore returns a report");
    drop(server);
    let sent = requests.lock().unwrap().clone();
    assert!(
        !sent.iter().any(|line| line.contains("ClearPowerLimits")),
        "a confirmed empty cap needs no PL clear: {sent:?}"
    );
    assert!(
        !sent.iter().any(|line| line.contains("SetFanSpeed")),
        "the fan half is the profile release, not a second release: {sent:?}"
    );
    assert_eq!(
        sent.iter()
            .filter(|line| line.contains("SetFanProfile"))
            .count(),
        1,
        "exactly one release, because the claim is not a read-back: {sent:?}"
    );
    assert!(
        report
            .lines
            .iter()
            .any(|line| line.contains("already the firmware owns the PL")),
        "{:?}",
        report.lines
    );
    // TASKS r68 T90: byte-exact, not `contains` -- the sentence is printed to the user and a
    // run of spaces in the middle of it is a real defect this test used to miss.
    let release_line = report
        .lines
        .iter()
        .find(|line| line.contains("re-sent one release"))
        .unwrap_or_else(|| panic!("no release line: {:?}", report.lines));
    assert_eq!(
        release_line,
        "the fan claim says auto; re-sent one release \
         (0x79 is write-only, so the claim is not a read-back)",
        "{:?}",
        report.lines
    );
    // No user-visible line may contain a double space (the T90 defect class).
    for line in &report.lines {
        assert!(!line.contains("  "), "double space in {line:?}");
    }
    assert!(
        !report
            .lines
            .iter()
            .any(|line| line.contains("already the cool curve")),
        "the release wrote the curve; do not also claim it was already there: {:?}",
        report.lines
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// TASKS r67 T86 (failure half): the one release in the `already` branch is judged by its
/// ACK. A refusal is a FAILED step (exit 1), and the manual marker stays because the fan was
/// never proven free.
#[test]
fn restore_known_empty_with_a_refused_release_is_a_failed_step() {
    let (dir, socket) = scratch("known-empty-refused");
    write_marker(&dir);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let server = serve(&socket, move |request| {
        log.lock().unwrap().push(format!("{request:?}"));
        match request {
            Request::Status => status_with("auto:cool", None, true),
            Request::SetFanProfile { .. } => Reply::Refused {
                note: "write gate (test)".to_owned(),
            },
            _ => Reply::Ack,
        }
    });
    let err = service::restore(&config(&dir), &socket, false)
        .expect_err("a refused release is a failed step, not an 'already'");
    drop(server);
    assert!(err.to_string().contains("fan release was refused"), "{err}");
    // TASKS r68 T90: the refusal sentence is user-visible too.
    assert!(
        err.to_string().contains("so verify via `sv fan-profile`"),
        "{err}"
    );
    // TASKS r114 T178: and the tail says the policy half was still written.
    assert!(
        err.to_string()
            .ends_with("EC half failed; policy half applied (mode/tier/turbo)"),
        "{err}"
    );
    assert!(!err.to_string().contains("  "), "{err}");
    let sent = requests.lock().unwrap().clone();
    assert_eq!(
        sent.iter()
            .filter(|line| line.contains("SetFanProfile"))
            .count(),
        1,
        "{sent:?}"
    );
    assert!(
        !sent.iter().any(|line| line.contains("ClearPowerLimits")),
        "the PL half was confirmed empty: {sent:?}"
    );
    assert!(
        marker(&dir).exists(),
        "an unproven release must keep the manual marker"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
