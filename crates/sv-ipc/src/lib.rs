#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! sv-ipc — the wire contracts.
//!
//! * [`typed`] — the strong-typed protocol `sv` and `sv-hw` speak over
//!   `/run/sv/control.sock`. This is the only path; there is no feature gate.
//! * [`observe`] — the parsed/observability shapes: what the governor reads out of a `status`,
//!   and the `EcState` telemetry shape.
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod observe;
pub mod typed;

pub use observe::{
    check_fan_profile_covers_profiles, check_protocol, parse_observed, parse_state,
    status_fingerprint, EcState,
};
pub use typed::{FanSpeed, Reply, Request};
