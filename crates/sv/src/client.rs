//! Client for the executor's control socket — over the **typed** contract.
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
use sv_ipc::observe::StatusView;
use sv_ipc::typed::{FanSpeed, Reply, Request};
use sv_ipc::EcState;

/// Outcome of an attempted curve write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub ok: bool,
    /// Human-readable warnings to surface through the [`crate::Journal`].
    pub warnings: Vec<String>,
}

/// One consistent per-tick snapshot of the executor: its status plus the EC temperatures the
/// governor reads (SKIN-THERMAL §9.1/§11.3). §10③: the loop used to make four round trips per
/// tick (`status`, then `state` three times, the skin read twice); this is ONE `status` + ONE
/// `state`, so every field comes from the same instant and the loop makes two calls, not four.
#[derive(Clone, Debug, PartialEq)]
pub struct Telemetry {
    /// The executor's status, reduced to what the governor consumes.
    pub status: StatusView,
    /// Package power in watts (RAPL), from the same status reply.
    pub power_watts: Option<f64>,
    /// First skin sensor (SEN2).
    pub skin1: Option<i32>,
    /// Second skin sensor (SEN3).
    pub skin2: Option<i32>,
    /// EC VR (SEN4).
    pub vr_c: Option<i32>,
}

/// What the governor needs from the hardware side. Implemented by the real
/// socket client and mocked in tests.
pub trait HwClient: Send + Sync {
    /// The executor's status, already reduced to what the governor consumes
    /// (`sv_ipc::observe::StatusView`) — so a missing field is a compile error rather
    /// than a runtime `Unknown`.
    fn status(&self) -> Option<StatusView>;

    /// One consistent per-tick snapshot of everything the governor reads (§10③).
    ///
    /// Defaulted to `None` so a mock that does not model the batched read leaves the loop
    /// inert rather than inventing a snapshot.
    fn telemetry(&self) -> Option<Telemetry> {
        None
    }

    /// Release `_FSL` then select `curve`, then sanity-check the post-state.
    fn apply_profile(&self, curve: Curve) -> ApplyOutcome;

    /// Write guarded custom power limits (ROADMAP Stage A4).
    ///
    /// Required rather than defaulted: a mock that silently "succeeds" without
    /// writing would let a PL test pass while asserting nothing.
    fn set_power_limits(&self, limits: PowerLimits) -> ApplyOutcome;

    /// Hottest skin reading (`skin1`/`skin2`) the executor can report, if any (TASKS T8).
    ///
    /// Defaulted to `None` so a client that cannot read skin -- or a test mock -- leaves the
    /// skin safety gate inert instead of forcing a curve on no evidence.
    fn skin_max_c(&self) -> Option<i32> {
        None
    }

    /// The EC VR (`SEN4`) reading in °C, if the executor can report it (the PL envelope loop).
    /// Defaulted to `None` so a mock/unknown executor holds rather than raises the cap.
    fn vr_c(&self) -> Option<i32> {
        None
    }

    /// Both skin sensors in °C, for the pair vote (SKIN-THERMAL §9.1(a)-3).
    fn skins_c(&self) -> (Option<i32>, Option<i32>) {
        (None, None)
    }

    /// Package power in watts as the executor measured it (RAPL), for the die envelope
    /// (SKIN-THERMAL §9.1(b)). Defaulted to `None`: a client that cannot measure it leaves the
    /// die-consistency vote inert rather than inventing a power.
    fn power_watts_c(&self) -> Option<f64> {
        None
    }

    /// Set the fan-speed override in percent (0-100); `0` releases it back to the curve
    /// (`0x77` / `_FSL`, SKIN-THERMAL §12 Stage 2). Defaulted to a refusal so a mock executor
    /// cannot silently claim it moved the fan.
    fn set_fan_speed(&self, _pct: u8) -> ApplyOutcome {
        ApplyOutcome {
            ok: false,
            warnings: vec!["set-fan-speed is not supported by this client".to_owned()],
        }
    }

    /// Clear the custom power limits, re-deriving them from the firmware profile (TASKS A:
    /// the `system` mode's PL release). Defaulted to a refusal so a mock cannot silently
    /// claim it restored the firmware table.
    fn clear_power_limits(&self) -> ApplyOutcome {
        ApplyOutcome {
            ok: false,
            warnings: vec!["clear-power-limits is not supported by this client".to_owned()],
        }
    }
}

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

    fn request_acked(&self, request: Request) -> bool {
        matches!(self.send(request), Some(Reply::Ack))
    }

    /// The executor's status, reduced to what the governor reads.
    ///
    /// `None` means unreachable, refused, or a reply that is not a status — all of which
    /// the governor treats identically ("keep retrying"), which is why they collapse here.
    #[must_use]
    pub fn status(&self) -> Option<StatusView> {
        match self.send(Request::Status)? {
            Reply::Status {
                fan,
                profile_config,
                ..
            } => Some(StatusView::new(fan, profile_config)),
            _ => None,
        }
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
    #[must_use]
    pub fn clear_power_limits(&self) -> ApplyOutcome {
        let mut warnings = Vec::new();
        let ok = match self.send(Request::ClearPowerLimits) {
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

    /// Release `_FSL` then write the firmware curve.
    ///
    /// 0x79 is write-only; the post-apply status read only detects a *third
    /// party* changing daemon state between calls — it is explicitly not a
    /// write-back verification (DESIGN.md §4.2/B4).
    #[must_use]
    pub fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        let mut warnings = Vec::new();
        if !self.request_acked(Request::ReleaseFanSpeed) {
            warnings.push("release-fan-speed (release _FSL) failed".to_owned());
        }
        let ok = self.request_acked(Request::SetFanProfile { name: curve });
        if ok {
            if let Some(status) = self.status() {
                let expected = format!("auto:{}", curve.name());
                if status.fan != expected {
                    warnings.push(format!(
                        "post-apply state is {:?}, expected {expected} (another client?)",
                        status.fan
                    ));
                }
            }
        }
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

    /// Hottest skin reading, from the EC telemetry (`state`). `None` when the executor cannot
    /// answer or the sensors are absent -- the caller's gate then stays inert.
    #[must_use]
    pub fn skin_max_c(&self) -> Option<i32> {
        let state = self.state()?;
        ["skin1", "skin2"]
            .iter()
            .filter_map(|key| state.temperatures_c.get(*key).copied().flatten())
            .map(|c| c.round() as i32)
            .max()
    }

    /// The EC VR (`SEN4`) reading, from the EC telemetry. `None` when the executor cannot answer.
    #[must_use]
    pub fn vr_c(&self) -> Option<i32> {
        let state = self.state()?;
        state
            .temperatures_c
            .get("vr")
            .copied()
            .flatten()
            .map(|c| c.round() as i32)
    }

    /// Both skin sensors (`skin1`, `skin2`) in one telemetry read, for the pair vote.
    #[must_use]
    pub fn skins_c(&self) -> (Option<i32>, Option<i32>) {
        let Some(state) = self.state() else {
            return (None, None);
        };
        let get = |key: &str| {
            state
                .temperatures_c
                .get(key)
                .copied()
                .flatten()
                .map(|c| c.round() as i32)
        };
        (get("skin1"), get("skin2"))
    }

    /// Package power in watts as measured by the executor (RAPL). `None` when it cannot answer.
    #[must_use]
    pub fn power_watts_c(&self) -> Option<f64> {
        match self.send(Request::Status)? {
            Reply::Status { power_watts, .. } => power_watts,
            _ => None,
        }
    }

    /// §10③: ONE `status` + ONE `state`, aligned, instead of four round trips per tick.
    #[must_use]
    pub fn telemetry(&self) -> Option<Telemetry> {
        let (status, power_watts) = match self.send(Request::Status)? {
            Reply::Status {
                fan,
                profile_config,
                power_watts,
                ..
            } => (StatusView::new(fan, profile_config), power_watts),
            _ => return None,
        };
        let temps = match self.send(Request::State) {
            Some(Reply::State { state }) => state.temperatures_c,
            _ => std::collections::BTreeMap::new(),
        };
        let get = |key: &str| temps.get(key).copied().flatten().map(|c| c.round() as i32);
        Some(Telemetry {
            status,
            power_watts,
            skin1: get("skin1"),
            skin2: get("skin2"),
            vr_c: get("vr"),
        })
    }
}

impl<T: Transport> HwClient for Client<T> {
    fn status(&self) -> Option<StatusView> {
        Client::status(self)
    }

    fn telemetry(&self) -> Option<Telemetry> {
        Client::telemetry(self)
    }

    fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        Client::apply_profile(self, curve)
    }

    fn set_power_limits(&self, limits: PowerLimits) -> ApplyOutcome {
        Client::set_power_limits(self, limits)
    }

    fn skin_max_c(&self) -> Option<i32> {
        Client::skin_max_c(self)
    }

    fn vr_c(&self) -> Option<i32> {
        Client::vr_c(self)
    }

    fn skins_c(&self) -> (Option<i32>, Option<i32>) {
        Client::skins_c(self)
    }

    fn power_watts_c(&self) -> Option<f64> {
        Client::power_watts_c(self)
    }

    fn set_fan_speed(&self, pct: u8) -> ApplyOutcome {
        Client::set_fan_speed(self, pct)
    }

    fn clear_power_limits(&self) -> ApplyOutcome {
        Client::clear_power_limits(self)
    }
}

/// Convenience constructor for the production socket path.
#[must_use]
pub fn unix_client(socket: &Path) -> Client<UnixTransport> {
    Client::new(UnixTransport::new(socket))
}
