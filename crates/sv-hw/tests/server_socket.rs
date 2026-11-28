#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! The socket loop itself: a real unix socket, a real accept/read/write cycle.
//!
//! The unit tests cover `handle_line`; this proves the framing and the accept loop,
//! which is where a server actually breaks.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use sv_hw::acpi::MockAcpi;
use sv_hw::executor::RunMode;
use sv_hw::planner::Context;
use sv_hw::server::{Server, VecJournal};

fn temp_socket(tag: &str) -> (Cleanup, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("sv-hw-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("sv-hw.sock");
    let _ = std::fs::remove_file(&path);
    (
        Cleanup {
            dir,
            path: path.clone(),
        },
        path,
    )
}

/// Removes the socket and its directory on drop, so a panicking or failing test
/// cannot leave QA state behind (a leftover unix socket is exactly the kind of
/// residue that makes the next run's "stale socket" path fire for real).
struct Cleanup {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

#[test]
fn serves_requests_over_a_real_socket_and_stops_on_request() {
    let (_cleanup, path) = temp_socket("sock");
    let listener = UnixListener::bind(&path).expect("bind");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);

    let handle = std::thread::spawn(move || {
        let responses = [
            "0xc16", "0xbf5", "0xFFFF", "0x0aab", "0x1088", "0x1", "0x1", "0xa", "0x0", "0x1",
            "0x0",
        ];
        let server = Server::new(
            MockAcpi::with_responses(&responses),
            Context::default(),
            RunMode::Shadow,
            VecJournal::default(),
        );
        server.serve(&listener, &stop_thread).expect("serve");
    });

    let stream = UnixStream::connect(&path).expect("connect");
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut writer = stream;

    // 1) a write request: planned, not sent
    writer
        .write_all(b"{\"command\":\"set-power-limits\",\"pl1\":6,\"pl2\":6}\n")
        .expect("write");
    let mut reply = String::new();
    reader.read_line(&mut reply).expect("read");
    assert!(reply.contains("\"reply\":\"shadow\""), "{reply}");
    assert!(reply.contains("0xB5 0xCA 0x06 0x0A"), "{reply}");

    // 2) two more requests on the SAME connection: framing must not desync
    writer
        .write_all(b"{\"command\":\"status\"}\n")
        .expect("write");
    let mut second = String::new();
    reader.read_line(&mut second).expect("read");
    assert!(second.contains("\"authoritative\":false"), "{second}");

    writer
        .write_all(b"{\"command\":\"state\"}\n")
        .expect("write");
    let mut third = String::new();
    reader.read_line(&mut third).expect("read");
    assert!(third.contains("\"reply\":\"state\""), "{third}");
    assert!(third.contains("36.25"), "reads really ran: {third}");

    // 3) Close the client FIRST. The accept loop is inside `handle_connection`
    //    until the connection ends, so setting `stop` while it is open would
    //    deadlock the join -- which is exactly what the first version of this test
    //    did (it hung until it was killed).
    drop(reader);
    drop(writer);
    stop.store(true, Ordering::SeqCst);
    // Unblock the accept so the loop reaches its stop check.
    let _ = UnixStream::connect(&path);
    handle.join().expect("thread");
    // The Drop guard removes the socket and the directory.
}

/// TASKS S8: one client that connects and never sends must not occupy the only EC writer.
/// Before the per-connection threads, the accept loop sat inside `handle_connection` until
/// the idle client closed, so a local `sv-ctl` member could block the sentinel's cool write.
#[test]
fn an_idle_connection_does_not_block_another_client() {
    let (_cleanup, path) = temp_socket("concurrent");
    let listener = UnixListener::bind(&path).expect("bind");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);

    let handle = std::thread::spawn(move || {
        let server = Server::new(
            MockAcpi::new(),
            Context::default(),
            RunMode::Shadow,
            VecJournal::default(),
        );
        server.serve(&listener, &stop_thread).expect("serve");
    });

    // A connects and says nothing; it must be accepted (and parked in its own thread).
    let idle = UnixStream::connect(&path).expect("connect idle");
    std::thread::sleep(std::time::Duration::from_millis(150));

    // B must be answered within one second.
    let stream = UnixStream::connect(&path).expect("connect second");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(1)))
        .expect("read timeout");
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut writer = stream;
    writer
        .write_all(b"{\"command\":\"status\"}\n")
        .expect("write");
    let mut reply = String::new();
    reader.read_line(&mut reply).expect("B must be answered");
    assert!(reply.contains("\"reply\":\"status\""), "{reply}");

    drop(idle);
    drop(reader);
    drop(writer);
    stop.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&path);
    handle.join().expect("thread");
}
