#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! sv-sim — the scripted world the governor is replayed against (round-20 P3/P4).
//!
//! This crate is an **alternative adapter**, not a second implementation: it depends only on
//! `sv-core`, and every decision is still made by the same `sv-core::engine` the machine runs.
//! It supplies the ports (`Clock`, `TempSource`, `HwClient`, `Journal`, `Host`) plus, from P3,
//! a first-order plant model and TOML-free scenario parsing for millisecond regression tests.
//!
//! P2 only moved the existing fake world (`loop_integration`, 33 tests) here so the engine
//! could leave the binary crate; the plant model and scenarios arrive in P3.
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod open;
pub mod plant;
pub mod replay;
pub mod scenario;
pub mod trace;
pub mod world;

pub use open::{DecisionReport, replay_decisions};
pub use plant::Plant;
pub use replay::{
    HotfixRow, SoakRow, SoakSummary, TrackingReport, parse_hotfix, parse_soak, summarise_soak,
};
pub use scenario::{Assert, Event, Init, ParseError, Scenario, parse};
pub use world::{Outcome, Sample, run_scenario};
