//! The typed executor client, re-exported from `sv-client` (round-20 P6).
//!
//! The binary keeps its historical `crate::client::*` paths; the implementation and its tests
//! live in `sv-client::rpc`, shared with the tray.

pub use sv_client::rpc::{
    telemetry_from, unix_client, ApplyOutcome, Client, HwClient, Telemetry, Transport,
    UnixTransport,
};
