//! sv v2 — the unprivileged governor.
//!
//! This crate contains **no privileged code and no `unsafe`**: it reads sysfs
//! temperatures, speaks the typed protocol to `sv-hw` over `/run/sv/control.sock`,
//! and runs the pure state machine from `sv-core`. `sv-hw` is the privileged EC
//! executor and the single writer of the EC registers.
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod client;
pub mod clock;
pub mod config;
pub mod daemon;
pub mod journal;
pub mod sensors;

pub use client::{unix_client, ApplyOutcome, Client, HwClient, Transport, UnixTransport};
pub use clock::{Clock, SystemClock};
pub use config::GovernorConfig;
pub use daemon::{
    replay, run, Daemon, DaemonError, Decision, ReplayDecision, Sample, SysfsTemps, TempSource,
};
pub use journal::{init_logging, Journal, StderrJournal};
