//! nagi-ipc — the wire contracts.
//!
//! Two contracts coexist by design (DESIGN.md §4.7):
//!
//! * [`legacy`] — the **existing** `/run/panafanpwr.sock` JSON protocol. The
//!   recommended M1–M3 governor speaks this, so the upstream Python executor is
//!   untouched. Typing only happens *inside* the governor.
//! * [`typed`] — the optional M4 strong protocol (`/run/nagi.sock`), only used
//!   if the executor is ever replaced by `nagi-hw`.
//!
//! [`status`] holds the parsed/observability shapes shared by both.
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod legacy;
#[cfg(feature = "m4")]
pub mod status;
#[cfg(feature = "m4")]
pub mod typed;

pub use legacy::{
    check_fan_profile_covers_profiles, check_protocol, parse_observed, status_fingerprint,
    ClientCommand, LegacyResponse,
};
#[cfg(feature = "m4")]
pub use status::{HwStatus, LastWriteWire};
#[cfg(feature = "m4")]
pub use typed::{FanSpeed, Push, Request};
