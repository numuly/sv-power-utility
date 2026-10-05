//! Client for the existing `/run/panafanpwr.sock` JSON protocol (M1–M3).
//!
//! Ported from the Python `send` / `status_value` / `apply_profile`. The
//! transport is a trait so the whole thing is testable without a socket.

use crate::clock::Clock;
use nagi_core::{Curve, WriteCause};
use nagi_ipc::{ClientCommand, LegacyResponse};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Outcome of an attempted curve write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub ok: bool,
    /// Human-readable warnings to surface through the [`crate::Journal`].
    pub warnings: Vec<String>,
}

/// What the governor needs from the hardware side. Implemented by the real
/// socket client and mocked in tests.
pub trait HwClient: Send + Sync {
    /// `status.value` (object) or `None` if unreachable / malformed.
    fn status(&self) -> Option<Value>;

    /// Release `_FSL` then select `curve`, then sanity-check the post-state.
    fn apply_profile(&self, curve: Curve) -> ApplyOutcome;
}

/// Raw request/response transport.
pub trait Transport: Send + Sync {
    /// Send one command, return the parsed JSON response if any.
    fn request(&self, cmd: &ClientCommand) -> Option<Value>;
}

/// Decode a response envelope. Returns `None` unless the top level is a JSON
/// object (A4: a drifted response must be treated as failure, never panic).
#[must_use]
pub fn decode_response(value: Value) -> Option<LegacyResponse> {
    serde_json::from_value(value).ok()
}

/// Real transport over a UNIX stream socket.
#[derive(Clone, Debug)]
pub struct UnixTransport {
    path: PathBuf,
    timeout: Duration,
}

impl UnixTransport {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            timeout: Duration::from_secs(5),
        }
    }
}

impl Transport for UnixTransport {
    fn request(&self, cmd: &ClientCommand) -> Option<Value> {
        let payload = serde_json::to_string(cmd).ok()?;
        let stream = UnixStream::connect(&self.path).ok()?;
        stream.set_read_timeout(Some(self.timeout)).ok()?;
        stream.set_write_timeout(Some(self.timeout)).ok()?;
        {
            let mut writer = stream.try_clone().ok()?;
            writer.write_all(payload.as_bytes()).ok()?;
            writer.write_all(b"\n").ok()?;
            // Match the Python client: half-close so the server sees EOF.
            let _ = writer.shutdown(std::net::Shutdown::Write);
        }
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        serde_json::from_str(&line).ok()
    }
}

/// Typed client wrapping a transport.
#[derive(Debug)]
pub struct Client<T: Transport> {
    transport: T,
}

impl<T: Transport> Client<T> {
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    /// Send a command; only object responses are considered valid (A4).
    #[must_use]
    pub fn send(&self, cmd: ClientCommand) -> Option<Value> {
        let value = self.transport.request(&cmd)?;
        value.is_object().then_some(value)
    }

    fn request_ok(&self, cmd: ClientCommand) -> bool {
        self.send(cmd)
            .and_then(decode_response)
            .map(|r| r.ok)
            .unwrap_or(false)
    }

    /// `status.value` if the daemon is reachable and answers coherently.
    #[must_use]
    pub fn status_value(&self) -> Option<Value> {
        let resp = decode_response(self.send(ClientCommand::Status)?)?;
        if !resp.ok {
            return None;
        }
        resp.value.filter(|v| v.is_object())
    }

    /// Release `_FSL` (fan-speed 0) then write the firmware curve.
    ///
    /// 0x79 is write-only; the post-apply status read only detects a *third
    /// party* changing daemon state between calls — it is explicitly not a
    /// write-back verification (DESIGN.md §4.2/B4).
    #[must_use]
    pub fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        let mut warnings = Vec::new();
        if !self.request_ok(ClientCommand::FanSpeed { value: 0 }) {
            warnings.push("fan-speed 0 (release _FSL) failed".to_owned());
        }
        let ok = self.request_ok(ClientCommand::FanProfile { name: curve });
        if ok {
            if let Some(value) = self.status_value() {
                if let Some(got) = value.get("fan").and_then(Value::as_str) {
                    let expected = format!("auto:{}", curve.name());
                    if got != expected {
                        warnings.push(format!(
                            "post-apply state is {got:?}, expected {expected} (another client?)"
                        ));
                    }
                }
            }
        }
        ApplyOutcome { ok, warnings }
    }
}

impl<T: Transport> HwClient for Client<T> {
    fn status(&self) -> Option<Value> {
        self.status_value()
    }

    fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        Client::apply_profile(self, curve)
    }
}

/// Convenience constructor for the production socket path.
#[must_use]
pub fn unix_client(socket: &Path) -> Client<UnixTransport> {
    Client::new(UnixTransport::new(socket))
}

/// Map a write cause to the ledger record. Kept here so callers never forget
/// to stamp the cause (DESIGN.md §4.8).
#[must_use]
pub fn stamp(curve: Curve, at: nagi_core::BootTime, cause: WriteCause) -> nagi_core::LastWrite {
    nagi_core::LastWrite { curve, at, cause }
}

/// Convenience: sleep for the governor interval through a [`Clock`].
pub fn tick(clock: &dyn Clock, interval: Duration) {
    clock.sleep(interval);
}
