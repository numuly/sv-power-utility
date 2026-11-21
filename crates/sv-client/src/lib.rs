#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! sv-client — the shared client layer (round-20 P6).
//!
//! * [`config`] — the one governor-config loader shared by the CLI and the tray.
//! * [`paths`] — the shared paths, tier order and menu indices; no binary spells
//!   `/var/lib/sv/...` for itself any more.
//! * [`policy`] — the one atomic policy-file writer (the old `sv-policy` crate).
//! * [`rpc`] — the typed socket transport and `Client`, shared by the CLI and the tray.
//! * [`snapshot`] — the one `Snapshot` decoder, with the old-executor fallback.
//! * [`render`] — the formatting rules both surfaces must agree on.
//! * [`ppd`] — the read-only power-profiles-daemon observation (TASKS S6: out of `sv-hw`).
//! * [`acpi`] — the read-only `/proc/acpi/call` probe (TASKS r129 T222/T223).
//!
//! The tray is still a **policy client**: it reads snapshots and writes the intent/mode files.
//! Nothing here sends an EC write on its own.
// TASKS r168 S1: production builds forbid unsafe; only `cfg(test)` may use the
// test_env::lock()-serialised unsafe env writes in this crate's tests.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![deny(missing_debug_implementations)]

pub mod acpi;
pub mod config;
pub mod paths;
pub mod platform;
pub mod policy;
pub mod ppd;
pub mod present;
/// TASKS r141 S2: one env lock for this crate's tests (see `sv::test_env`).
#[cfg(test)]
pub(crate) mod test_env {
    use std::sync::{Mutex, MutexGuard};

    static LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock() -> MutexGuard<'static, ()> {
        LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }
}

pub mod render;
pub mod rpc;
pub mod sensors;
pub mod snapshot;
pub mod state;

pub use config::{governor_config, load_ini};
pub use paths::{TIERS, mode_index, tier_index};
pub use policy::{unique_suffix, write_policy_file};
pub use ppd::{PpdRead, read_active_profile};
pub use present::{Text, View as PresentView, details_rows, tooltip_line, view as present_view};
pub use rpc::{ApplyOutcome, Client, HwClient, Telemetry, Transport, UnixTransport, unix_client};
pub use sensors::read_temp_c as cpu_temp_c;
pub use snapshot::Snapshot;
pub use state::read_policy_snapshot;
