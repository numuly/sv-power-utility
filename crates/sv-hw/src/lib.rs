#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! sv-hw — the SV1 privileged EC executor.
//!
//! It is the single writer of the EC control registers (`0x79` curve, `0x77` fan override,
//! `0xCA`/`0xCB` power limits) and the authoritative executor `sv` drives over
//! `/run/sv/control.sock`. It replaced the Python `panafanpwrd` (retired).
//!
//! * [`acpi`] — what to call and how to call it ([`acpi::AcpiAction`] + the
//!   [`acpi::Acpi`] transport trait, with a mock for tests).
//! * [`platform`] — the SV1 hardware contract (`sv-spec.md` v1, frozen): constants
//!   and the *ordered* action sequences, which is where the re-application
//!   constraints are encoded.
//! * [`planner`] — `Request -> Plan`, pure.
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod acpi;
pub mod config;
pub mod executor;
pub mod planner;
pub mod platform;
pub mod ppd;
pub mod server;
