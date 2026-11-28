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
// TASKS r168 S1: production builds forbid unsafe; only `cfg(test)` may use the
// env-lock-serialised unsafe `set_var`/`remove_var` calls in the test modules.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![deny(missing_debug_implementations)]

// TASKS r56: the CLI's terminal output is best-effort. `println!`/`eprintln!` PANIC when the
// write fails (a terminal that went away gives `EIO`), and this binary is built with
// `panic = "abort"` -- so closing the terminal window used to core-dump `sv`. These write
// and ignore the error: if the terminal is gone, so is the reader.
//
// They live in the LIB (not `main.rs`) because `cli`/`journal` are library modules; the
// binary imports them as `sv::say!`.
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

#[macro_export]
macro_rules! say_err {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

#[macro_export]
macro_rules! say_raw {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stdout(), $($arg)*);
    }};
}

pub mod cli;
pub mod client;
pub mod clock;
pub mod config;
/// TASKS r141 S2: ONE process-wide lock for every test that mutates the environment.
///
/// `std::env::set_var`/`remove_var` change the PROCESS environment, and the libc environ
/// block is not thread-safe; cargo runs the lib tests in parallel threads. The old code
/// had three separate locks (`POWER`, `TRAY_ENV`, `ENV_LOCK`) that did not serialize each
/// other, which is the most likely cause of the rare "governor lock was not released"
/// failure. Every env-mutating test in this crate uses THIS lock.
#[cfg(test)]
pub(crate) mod test_env {
    use std::sync::{Mutex, MutexGuard};

    static LOCK: Mutex<()> = Mutex::new(());

    /// Serialize one env-mutating test.
    pub(crate) fn lock() -> MutexGuard<'static, ()> {
        LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }
}
pub mod daemon;
pub mod degrade;
pub mod doctor;
pub mod follow;
pub mod governor_lock;
pub mod host;
pub mod journal;
pub mod menu;
pub mod service;

pub use client::{
    ApplyOutcome, Client, HwClient, Telemetry, Transport, UnixTransport, unix_client,
};
pub use clock::{Clock, SystemClock};
pub use config::GovernorConfig;
pub use daemon::{Daemon, DaemonError, SysfsTemps, TempSource, run};
pub use host::FileHost;
pub use journal::{Journal, StderrJournal, init_logging};
