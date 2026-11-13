#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! sv v2 — the unprivileged governor.
//!
//! This crate contains **no privileged code and no `unsafe`**: it reads sysfs
//! temperatures, speaks the typed protocol to `sv-hw` over `/run/sv/control.sock`,
//! and runs the pure state machine from `sv-core`. `sv-hw` is the privileged EC
//! executor and the single writer of the EC registers.
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod cli;
pub mod client;
pub mod clock;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod follow;
pub mod host;
pub mod journal;
pub mod menu;
pub mod sensors;
pub mod service;

pub use client::{
    unix_client, ApplyOutcome, Client, HwClient, Telemetry, Transport, UnixTransport,
};
pub use clock::{Clock, SystemClock};
pub use config::GovernorConfig;
pub use daemon::{run, Daemon, DaemonError, SysfsTemps, TempSource};
pub use host::FileHost;
pub use journal::{init_logging, Journal, StderrJournal};
