//! nagi v2 — the unprivileged governor (M1–M3).
//!
//! This crate contains **no privileged code and no `unsafe`**: it reads sysfs
//! temperatures, talks JSON over the existing `/run/panafanpwr.sock`, and runs
//! the pure state machine from `nagi-core`. The privileged executor stays the
//! upstream Python `panafanpwrd` (DESIGN.md §3.2, §11.5).
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod client;
pub mod clock;
pub mod config;
pub mod daemon;
pub mod journal;
pub mod sensors;

pub use client::{ApplyOutcome, Client, HwClient, Transport, UnixTransport, unix_client};
pub use clock::{Clock, SystemClock};
pub use config::GovernorConfig;
pub use daemon::{Daemon, DaemonError, Decision, ReplayDecision, Sample, SysfsTemps, TempSource, replay, run};
pub use journal::{Journal, StderrJournal, init_logging};
