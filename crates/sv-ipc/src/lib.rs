//! sv-ipc — the wire contracts.
//!
//! Two faces of one crate:
//!
//! * [`typed`] — the strong-typed protocol `sv` and `sv-hw` speak over
//!   `/run/sv/control.sock`. This is the deployed path; there is no feature gate.
//! * [`legacy`] — the vocabulary helpers ported from the old JSON protocol
//!   (`auto:<curve>`, `override:<n>`, the `state` telemetry shape) plus the
//!   `ClientCommand`/`LegacyResponse` adapters the CLI still uses.
//!
//! [`observe`] holds the parsed/observability shapes shared by both.
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod legacy;
pub mod observe;
pub mod typed;

pub use legacy::{
    check_fan_profile_covers_profiles, check_protocol, parse_observed, parse_state,
    status_fingerprint, ClientCommand, EcState, LegacyResponse,
};
pub use typed::{FanSpeed, Push, Reply, Request};
