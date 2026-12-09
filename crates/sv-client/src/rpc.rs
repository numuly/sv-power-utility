//! The executor's control socket — over the **typed** contract.
//!
//! Moved out of the `sv` binary in round-20 P6 so the tray and the CLI share one transport,
//! one `Snapshot` decoder and one set of retry/fallback rules. The client can never be a
//! second strategy source: it only sends the typed requests it is asked to send.
//!
//! This used to speak the legacy JSON protocol (ported from the Python `send` /
//! `status_value` / `apply_profile`), because the deployed executor was the Python one.
//! After the E1 migration the governor speaks `sv-ipc::typed` end to end — and that
//! buys real protocol checking: the typed decoder rejects an unknown command or field,
//! so drift fails loudly instead of being ignored (DESIGN.md §4.7).
//!
//! The transport stays a trait so the whole thing is testable without a socket.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use sv_core::{Curve, PowerLimits};
use sv_ipc::EcState;
use sv_ipc::observe::StatusView;
use sv_ipc::typed::{FanSpeed, Reply, Request};

// The engine-side ports moved to `sv-core::port` (round-20 P1); re-exported here so the
// binary crate keeps its historical `crate::client::*` paths.
pub use sv_core::port::{ApplyOutcome, HwClient, Telemetry};

/// Raw request/response transport.
pub trait Transport: Send + Sync {
    /// Send one request; `None` when the executor is unreachable or answered with
    /// something the typed decoder refuses.
    fn request(&self, request: &Request) -> Option<Reply>;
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

    /// Same transport with an explicit deadline (the tray's menu-open path needs 140 ms).
    #[must_use]
    pub fn with_timeout(path: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            path: path.into(),
            timeout,
        }
    }
}

impl Transport for UnixTransport {
    fn request(&self, request: &Request) -> Option<Reply> {
        let payload = serde_json::to_string(request).ok()?;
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
        // A malformed or unknown reply is `None`, never a guess.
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

    pub fn send(&self, request: Request) -> Option<Reply> {
        self.transport.request(&request)
    }

    /// The executor's status, reduced to what the governor reads.
    ///
    /// `None` means unreachable, refused, or a reply that is not a status — all of which
    /// the governor treats identically ("keep retrying"), which is why they collapse here.
    #[must_use]
    pub fn status(&self) -> Option<StatusView> {
        match self.send(Request::Status)? {
            // TASKS r67 T84: the PL regime travels with the status (the wire already had
            // `pl_mode`/`limits_known`), so a restarted governor can rebuild its own state.
            Reply::Status {
                fan,
                profile_config,
                pl_mode,
                limits_known,
                ..
            } => Some(StatusView::new(fan, profile_config).with_pl(pl_mode, limits_known)),
            _ => None,
        }
    }

    /// Enter the firmware's own performance policy (TASKS r38 S1): `SEPL(0)` = 0xFF. The
    /// planner only appends custom limits when `Context::desired_limits` is set, so the
    /// CONTROLLER must clear them first (`clear_power_limits(None)`) or the 0xFF is
    /// immediately overwritten with a tier value.
    #[must_use]
    pub fn enter_vendor_perf(&self) -> ApplyOutcome {
        let mut warnings = Vec::new();
        let ok = match self.send(Request::ApplySystemPowerProfile {
            spp: sv_core::Spp::Performance,
        }) {
            Some(Reply::Ack) => true,
            Some(Reply::Refused { note }) => {
                warnings.push(note);
                false
            }
            _ => {
                warnings
                    .push("apply-system-power-profile refused or executor unreachable".to_owned());
                false
            }
        };
        ApplyOutcome { ok, warnings }
    }

    /// Read-only EC telemetry (Stage A3).
    ///
    /// `None` means **telemetry unavailable**, never "no sensors", so callers must not
    /// treat it as an empty reading.
    #[must_use]
    pub fn state(&self) -> Option<EcState> {
        match self.send(Request::State)? {
            Reply::State { state } => Some(state),
            _ => None,
        }
    }

    /// Write guarded custom power limits (ROADMAP Stage A4).
    ///
    /// `0xCA`/`0xCB` are write-only, so success means "the executor accepted the
    /// request", never "the EC is honoring it" — which is why the EC-fault class
    /// here is *no read-back*, to be confirmed by effect (RAPL). The executor
    /// re-validates the envelope independently and refuses rather than clamps;
    /// a refusal carries the reason, which we surface verbatim so both sides read
    /// the same sentence.
    #[must_use]
    pub fn set_power_limits(&self, limits: PowerLimits) -> ApplyOutcome {
        let mut warnings = Vec::new();
        let ok = match self.send(Request::SetPowerLimits {
            pl1: limits.pl1(),
            pl2: limits.pl2(),
        }) {
            Some(Reply::Ack) => true,
            Some(Reply::Refused { note }) if !note.is_empty() => {
                warnings.push(note);
                false
            }
            _ => {
                warnings.push(format!(
                    "set-power-limits {limits} refused or executor unreachable"
                ));
                false
            }
        };
        ApplyOutcome { ok, warnings }
    }

    /// Clear the custom power limits: re-derive PL1/PL2 from the firmware profile (a SEPL
    /// re-derive). The undo for a cap that would otherwise stick -- `sv mode system`.
    ///
    /// `curve` is the durable fan policy the executor must re-assert last (TASKS S1); `None`
    /// keeps whatever it is already pinning (`sv pl --clear`).
    #[must_use]
    pub fn clear_power_limits(&self, curve: Option<Curve>) -> ApplyOutcome {
        let mut warnings = Vec::new();
        let ok = match self.send(Request::ClearPowerLimits { curve }) {
            Some(Reply::Ack) => true,
            Some(Reply::Refused { note }) if !note.is_empty() => {
                warnings.push(note);
                false
            }
            _ => {
                warnings.push("clear-power-limits refused or executor unreachable".to_owned());
                false
            }
        };
        ApplyOutcome { ok, warnings }
    }

    /// Pin the durable fan policy to `CEFM=0` (OWNERSHIP.md §2.3): the firmware then re-derives
    /// `0x79` to `cool` on any `WAK`/`SEFM`, so the worst case after a re-derivation is safe.
    #[must_use]
    pub fn pin_durable_curve(&self) -> ApplyOutcome {
        let mut warnings = Vec::new();
        let ok = match self.send(Request::PinDurableCurve) {
            Some(Reply::Ack) => true,
            Some(Reply::Refused { note }) if !note.is_empty() => {
                warnings.push(note);
                false
            }
            _ => {
                warnings.push("pin-durable-curve refused or executor unreachable".to_owned());
                false
            }
        };
        ApplyOutcome { ok, warnings }
    }

    /// Apply a curve. `SetFanProfile` starts with `Fsl(0)`.
    ///
    /// Round 30 S8: the post-apply `Status` read is GONE. A curve write is `ok` only when
    /// `SetFanProfile` is acknowledged; 0x79 is write-only, so the read could never verify the
    /// write anyway. A third party changing the claim is caught by the governor's NEXT tick
    /// (it reads a full telemetry snapshot every interval and reconciles), which is where that
    /// check belongs. A caller that needs a post-write confirmation (e.g. `sv restore`) sends
    /// its own `Status`.
    #[must_use]
    pub fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        // Round 26 S13: `SetFanProfile` already starts with `Fsl(0)`; the extra
        // `ReleaseFanSpeed` was a second release (two round trips, same effect).
        // Round 31 S9: a `Refused` note is carried out (the write gate's reason must be
        // readable), exactly like `set_fan_speed`.
        let mut warnings = Vec::new();
        let ok = match self.send(Request::SetFanProfile { name: curve }) {
            Some(Reply::Ack) => true,
            Some(Reply::Refused { note }) if !note.is_empty() => {
                warnings.push(note);
                false
            }
            _ => {
                warnings.push(format!(
                    "set-fan-profile {curve} refused or executor unreachable"
                ));
                false
            }
        };
        ApplyOutcome { ok, warnings }
    }

    /// Set the fan-speed override (`0x77`); `0` releases it back to the curve.
    #[must_use]
    pub fn set_fan_speed(&self, pct: u8) -> ApplyOutcome {
        let mut warnings = Vec::new();
        let ok = match FanSpeed::try_from(pct) {
            Ok(value) => match self.send(Request::SetFanSpeed { value }) {
                Some(Reply::Ack) => true,
                Some(Reply::Refused { note }) if !note.is_empty() => {
                    warnings.push(note);
                    false
                }
                _ => {
                    warnings.push(format!(
                        "set-fan-speed {pct} refused or executor unreachable"
                    ));
                    false
                }
            },
            Err(err) => {
                warnings.push(err.to_string());
                false
            }
        };
        ApplyOutcome { ok, warnings }
    }

    /// One-instant status + EC telemetry (`Request::Snapshot`, round-20 P5).
    ///
    /// `None` when the executor did not answer, or predates `Snapshot`; callers that must
    /// work across a rolling deploy can fall back to the two separate requests.
    #[must_use]
    pub fn snapshot(&self) -> Option<(Reply, EcState)> {
        match self.send(Request::Snapshot)? {
            Reply::Snapshot { status, state } => Some((*status, state)),
            _ => None,
        }
    }

    pub fn telemetry(&self) -> Option<Telemetry> {
        // Round 26 S12: the governor's lean read first (5 temperatures + CEFM/EPLE = 7 ACPI
        // actions instead of 11). An older executor refuses the unknown command, and the full
        // `snapshot` below still answers.
        //
        // TASKS r42 S1: a transport failure must END the attempt, not start the next shape.
        // `None` means "no answer within the deadline" -- the executor is unreachable or
        // wedged, and the next two requests would only multiply the deadline (the old chain
        // could turn one 5 s tick into 15-20 s while the fan stayed at its last duty). Only a
        // LEGAL reply that is not the shape we asked for means "older executor; try the next".
        match self.send(Request::StateTelemetry) {
            Some(Reply::Snapshot { status, state }) => return telemetry_from(*status, state),
            None => return None,
            Some(_) => {}
        }
        match self.send(Request::Snapshot) {
            Some(Reply::Snapshot { status, state }) => return telemetry_from(*status, state),
            None => return None,
            Some(_) => {}
        }
        // Fallback for an executor built before `Snapshot` (the CLI may run against an older
        // unit even though deploy restarts sv-hw first): two requests. Round 27 S10: feed the
        // state through the SAME reducer, so the temperatures are not thrown away (the read is
        // torn across two requests, which is exactly why the newer paths exist).
        let status @ Reply::Status { .. } = self.send(Request::Status)? else {
            return None;
        };
        let Reply::State { state } = self.send(Request::State)? else {
            return None;
        };
        telemetry_from(status, state)
    }
}

/// Reduce a `Status` reply + `EcState` into the governor's per-tick snapshot.
pub fn telemetry_from(status: Reply, state: EcState) -> Option<Telemetry> {
    let Reply::Status {
        fan,
        profile_config,
        power_watts,
        power_peak_w,
        pl_mode,
        limits_known,
        ..
    } = status
    else {
        return None;
    };
    let temps = state.temperatures_c;
    let get = |key: &str| temps.get(key).copied().flatten().map(|c| c.round() as i32);
    let get_raw = |key: &str| temps.get(key).copied().flatten().map(|c| c as f32);
    let skin_raw_c = sv_core::hottest(get_raw("skin1"), get_raw("skin2"));
    Some(Telemetry {
        status: StatusView::new(fan, profile_config).with_pl(pl_mode, limits_known),
        power_watts,
        power_peak_w,
        skin1: get("skin1"),
        skin2: get("skin2"),
        skin_raw_c,
        vr_c: get("vr"),
        aml: Some(state.aml),
    })
}

impl<T: Transport> HwClient for Client<T> {
    fn status(&self) -> Option<StatusView> {
        Client::status(self)
    }

    fn telemetry(&self) -> Option<Telemetry> {
        Client::telemetry(self)
    }

    /// TASKS r129 T223: the real executor runs on `/proc/acpi/call`; when that mailbox is
    /// absent (or unreadable) there is no EC writer at all, and the guard must fall back to
    /// its die-only line instead of denying forever.
    fn ec_writer_present(&self) -> bool {
        crate::acpi::writer_present()
    }

    fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        Client::apply_profile(self, curve)
    }

    fn set_power_limits(&self, limits: PowerLimits) -> ApplyOutcome {
        Client::set_power_limits(self, limits)
    }

    fn set_fan_speed(&self, pct: u8) -> ApplyOutcome {
        Client::set_fan_speed(self, pct)
    }

    fn clear_power_limits(&self, curve: Option<Curve>) -> ApplyOutcome {
        Client::clear_power_limits(self, curve)
    }

    fn enter_vendor_perf(&self) -> ApplyOutcome {
        Client::enter_vendor_perf(self)
    }

    fn pin_durable_curve(&self) -> ApplyOutcome {
        Client::pin_durable_curve(self)
    }
}

/// Convenience constructor for the production socket path.
#[must_use]
pub fn unix_client(socket: &Path) -> Client<UnixTransport> {
    Client::new(UnixTransport::new(socket))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// Replies one scripted answer per request and records what was asked. `None` models a
    /// transport failure (timeout, refused connect, undecodable reply).
    #[derive(Clone, Default)]
    struct Scripted(Arc<Inner>);

    #[derive(Default)]
    struct Inner {
        replies: Mutex<VecDeque<Option<Reply>>>,
        asked: Mutex<Vec<Request>>,
    }

    impl Scripted {
        fn with(replies: impl IntoIterator<Item = Option<Reply>>) -> Self {
            let scripted = Self::default();
            scripted.0.replies.lock().unwrap().extend(replies);
            scripted
        }

        fn asked(&self) -> Vec<Request> {
            self.0.asked.lock().unwrap().clone()
        }
    }

    impl Transport for Scripted {
        fn request(&self, request: &Request) -> Option<Reply> {
            self.0.asked.lock().unwrap().push(request.clone());
            self.0.replies.lock().unwrap().pop_front().unwrap_or(None)
        }
    }

    fn status() -> Reply {
        Reply::Status {
            mode: "live".to_owned(),
            authoritative: true,
            ppd: None,
            ppd_error: None,
            fan: "auto:cool".to_owned(),
            profile_config: std::collections::BTreeMap::new(),
            limits: None,
            pl_mode: None,
            power_mode: None,
            power_watts: Some(4.0),
            power_peak_w: None,
            power_window_s: None,
            effective_tier: None,
            limits_known: true,
        }
    }

    fn snapshot() -> Reply {
        Reply::Snapshot {
            status: Box::new(status()),
            state: EcState::default(),
        }
    }

    /// TASKS r42 S1: a transport failure ends the attempt. Re-asking two more shapes would
    /// turn one 5 s tick into 15-20 s while the fan stays at its last duty.
    #[test]
    fn a_dead_executor_costs_exactly_one_request() {
        let scripted = Scripted::with([None, None, None, None]);
        let client = Client::new(scripted.clone());
        assert!(client.telemetry().is_none());
        assert_eq!(
            scripted.asked(),
            vec![Request::StateTelemetry],
            "a timeout must not start the Snapshot/Status/State chain"
        );
    }

    /// The fallback that must still work: an OLD executor answers a legal `Refused` to the
    /// unknown command, so the next shape is tried (and succeeds).
    #[test]
    fn a_legal_refusal_still_falls_back_to_the_snapshot() {
        let scripted = Scripted::with([
            Some(Reply::Refused {
                note: "unknown command".to_owned(),
            }),
            Some(snapshot()),
        ]);
        let client = Client::new(scripted.clone());
        let telemetry = client.telemetry().expect("the snapshot answered");
        assert_eq!(telemetry.status.fan, "auto:cool");
        assert_eq!(
            scripted.asked(),
            vec![Request::StateTelemetry, Request::Snapshot]
        );
    }

    /// The oldest executor (no `Snapshot` either): the two-request path still works, and only
    /// runs after two LEGAL replies -- never after a timeout.
    #[test]
    fn the_two_request_fallback_runs_only_after_legal_replies() {
        let scripted = Scripted::with([
            Some(Reply::Refused {
                note: "unknown command".to_owned(),
            }),
            Some(Reply::Refused {
                note: "unknown command".to_owned(),
            }),
            Some(status()),
            Some(Reply::State {
                state: EcState::default(),
            }),
        ]);
        let client = Client::new(scripted.clone());
        assert!(client.telemetry().is_some());
        assert_eq!(
            scripted.asked(),
            vec![
                Request::StateTelemetry,
                Request::Snapshot,
                Request::Status,
                Request::State
            ]
        );
    }
}
