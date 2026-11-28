//! The governor's fatal error type (round 31 S5).
//!
//! It lives at the crate root so the controllers (`curve`, `fan`, …) can name it without
//! depending on `engine`; `engine` re-exports it, so `sv_core::engine::DaemonError` keeps
//! working for existing callers.

/// A FATAL governor error: `run()` returns it and the loop STOPS (systemd restarts the unit;
/// see `sv.service`'s restart policy). Only a protocol mismatch is fatal by design -- if the
/// executor's status no longer has the shape the governor depends on, it must STOP driving the
/// fan rather than act on a guess. Every other failure keeps retrying in-loop, fail-safe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonError {
    /// The daemon's status protocol no longer matches what we depend on.
    Protocol(String),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(why) => write!(f, "protocol check failed: {why}"),
        }
    }
}

impl std::error::Error for DaemonError {}
