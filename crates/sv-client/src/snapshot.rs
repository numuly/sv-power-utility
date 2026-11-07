//! One-instant status + telemetry, typed, with the old-executor fallback in one place.
//!
//! The tray used to hand-parse raw JSON and had its own socket reader. This module is the
//! single decoder: `Snapshot` keeps the typed `Reply` halves (no stringly JSON) and offers
//! the small accessors a menu needs.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use sv_core::observe::{parse_observed, StatusView};
use sv_core::{FanSource, FanState};
use sv_ipc::typed::{Reply, Request};
use sv_ipc::EcState;

use crate::rpc::{Client, UnixTransport};

/// A status reply + the EC telemetry taken together.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// Always a [`Reply::Status`]; kept as `Reply` so the full wire shape (limits, PPD,
    /// power) is available without a parallel struct that could drift.
    pub status: Reply,
    pub state: EcState,
}

impl Snapshot {
    /// The executor mode (`live`/`shadow`).
    #[must_use]
    pub fn mode(&self) -> &str {
        match &self.status {
            Reply::Status { mode, .. } => mode,
            _ => "",
        }
    }

    /// The executor's claim about the EC fan (`auto:<curve>` / `override:<n>` / `auto`).
    #[must_use]
    pub fn claim(&self) -> &str {
        match &self.status {
            Reply::Status { fan, .. } => fan,
            _ => "",
        }
    }

    /// The PPD profile, when PPD is enabled and readable.
    #[must_use]
    pub fn ppd(&self) -> Option<&str> {
        match &self.status {
            Reply::Status { ppd, .. } => ppd.as_deref(),
            _ => None,
        }
    }

    /// The custom PL pair in force, or `None` when the firmware table governs.
    #[must_use]
    pub fn limits(&self) -> Option<(u8, u8)> {
        match &self.status {
            Reply::Status { limits, .. } => limits.map(|limits| (limits.pl1, limits.pl2)),
            _ => None,
        }
    }

    /// The tier the OS lever actually follows (may differ from the intent file on battery).
    #[must_use]
    pub fn effective_tier(&self) -> Option<&str> {
        match &self.status {
            Reply::Status { effective_tier, .. } => effective_tier.as_deref(),
            _ => None,
        }
    }

    /// The raw EC temperature map.
    #[must_use]
    pub fn temperatures(&self) -> &BTreeMap<String, Option<f64>> {
        &self.state.temperatures_c
    }

    /// The hottest valid EC temperature, if any.
    #[must_use]
    pub fn max_temp(&self) -> Option<f64> {
        crate::render::max_temperature(&self.state.temperatures_c)
    }

    /// The fan view with the caller-supplied source: claim, source and duty in one value.
    ///
    /// The duty comes from `override:<n>` only; `auto:<curve>` means the EC's curve owns the
    /// speed, which is not a duty the client knows. The source is a parameter because the
    /// executor's reply does not carry it (the governor publishes it in a separate file).
    #[must_use]
    pub fn fan_state(&self, source: FanSource) -> FanState {
        let claim = self.claim();
        let observed = parse_observed(&StatusView::new(claim, BTreeMap::new()));
        let duty = claim
            .strip_prefix("override:")
            .and_then(|raw| raw.parse::<u8>().ok());
        FanState {
            claim: observed,
            source,
            duty,
        }
    }
}

/// Read a snapshot, falling back to the two old requests for an executor that predates
/// `Snapshot`.
///
/// A transport failure (timeout, refused connect) is returned at once: an executor that cannot
/// answer one request will not answer two, and the tray's menu deadline must not triple.
///
/// # Errors
/// The executor could not be reached, or answered something that is not status + state.
pub fn read(socket: &Path, timeout: Duration) -> Result<Snapshot, String> {
    let client = Client::new(UnixTransport::with_timeout(socket, timeout));
    match client.send(Request::Snapshot) {
        Some(Reply::Snapshot { status, state }) => Ok(Snapshot {
            status: *status,
            state,
        }),
        None => Err(format!("no usable answer from {socket:?}")),
        // An old executor answers `Refused` (unknown command) or a bare status; the two old
        // requests still exist there.
        Some(_) => {
            let status = client
                .send(Request::Status)
                .ok_or_else(|| format!("no status answer from {socket:?}"))?;
            let Some(Reply::State { state }) = client.send(Request::State) else {
                return Err(format!("no state answer from {socket:?}"));
            };
            if !matches!(status, Reply::Status { .. }) {
                return Err(format!(
                    "executor answered with a non-status reply on {socket:?}"
                ));
            }
            Ok(Snapshot { status, state })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(fan: &str) -> Reply {
        Reply::Status {
            mode: "live".to_owned(),
            authoritative: true,
            ppd: None,
            ppd_error: None,
            fan: fan.to_owned(),
            profile_config: BTreeMap::new(),
            limits: None,
            power_mode: None,
            power_watts: None,
            effective_tier: None,
        }
    }

    #[test]
    fn the_fan_state_keeps_claim_and_source_separate() {
        let snapshot = Snapshot {
            status: status("auto:cool"),
            state: EcState::default(),
        };
        let fan = snapshot.fan_state(FanSource::Ec);
        assert_eq!(fan.claim, sv_core::Observed::Cool);
        assert_eq!(fan.source, FanSource::Ec);
        assert_eq!(fan.duty, None);
        assert_eq!(snapshot.mode(), "live");

        let manual = Snapshot {
            status: status("override:50"),
            state: EcState::default(),
        };
        let fan = manual.fan_state(FanSource::Manual);
        assert_eq!(
            fan.claim,
            sv_core::Observed::Manual(sv_core::NonZeroU16::new(50).unwrap())
        );
        assert_eq!(fan.duty, Some(50));
    }

    #[test]
    fn max_temp_ignores_invalid_registers() {
        let mut state = EcState::default();
        state.temperatures_c.insert("skin1".to_owned(), Some(40.5));
        state.temperatures_c.insert("skin2".to_owned(), None);
        let snapshot = Snapshot {
            status: status("auto:cool"),
            state,
        };
        assert_eq!(snapshot.max_temp(), Some(40.5));
    }
}
