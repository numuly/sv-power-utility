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
    Reply::Status {
        mode: "live".to_owned(),
        authoritative: true,
        ppd: None,
        ppd_error: None,
        fan: fan.to_owned(),
        profile_config: BTreeMap::new(),
        // A cap in force, so the PL hand-back is exercised too.
        limits: Some(sv_ipc::typed::LimitsInForce { pl1: 10, pl2: 10 }),
        power_mode: None,
        power_watts: None,
        effective_tier: None,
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
        // The executor is broken/unpatched: the release does not land.
        Request::SetFanSpeed { .. } => Reply::Refused {
            note: "not supported (test)".to_owned(),
        },
        _ => Reply::Ack,
    });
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
        Err(err) => assert!(
            err.to_string().contains("fan release did not land"),
            "{err}"
        ),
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
        sent.iter().any(|line| line.contains("SetFanSpeed")),
        "the fan release was actually sent: {sent:?}"
    );
    assert!(
        sent.iter().any(|line| line.contains("ClearPowerLimits")),
        "the PL hand-back was sent: {sent:?}"
    );
    assert!(
        sent.iter().any(|line| line.contains("curve: Some(Cool)")),
        "the curve named is the durable cool one (TASKS S1): {sent:?}"
    );
    assert!(reply
        .lines
        .iter()
        .any(|line| line.contains("cleared the manual fan marker")));
    let _ = std::fs::remove_dir_all(&dir);
}
