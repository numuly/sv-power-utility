//! nagi-hw — the SV1 privileged EC executor (M4).
//!
//! Rewriting the SV1 part of upstream `panafanpwrd` in Rust and fusing it with the
//! governor is the project's stated end goal (DESIGN.md §13). This crate is being
//! built inside-out: the **pure** layers first, so every decision is testable
//! without a machine, and the privileged I/O last.
//!
//! * [`acpi`] — what to call and how to call it ([`acpi::AcpiAction`] + the
//!   [`acpi::Acpi`] transport trait, with a mock for tests).
//! * [`platform`] — the SV1 hardware contract (`sv1-spec.md` v1, frozen): constants
//!   and the *ordered* action sequences, which is where the re-application
//!   constraints are encoded.
//! * [`planner`] — `Request -> Plan`, pure.
//!
//! Not yet present: the socket server and the executor loop (they land with the
//! `nagi-ipc::typed` wire and the PPD backend).
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod acpi;
pub mod config;
pub mod executor;
pub mod planner;
pub mod platform;
pub mod ppd;
pub mod server;
