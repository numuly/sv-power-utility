//! Production adapters for the engine's ports, and the historical re-exports.
//!
//! The loop itself lives in [`sv_core::engine`] now (round-20 P2); it reaches the machine only
//! through [`sv_core::port`]. This module keeps the production temperature source and the
//! names the binary crate used before the move.

pub use sv_core::engine::{Daemon, DaemonError, run};
pub use sv_core::port::TempSource;

/// Production temperature source: the sysfs sensors.
#[derive(Clone, Copy, Debug, Default)]
pub struct SysfsTemps;

impl TempSource for SysfsTemps {
    fn read(&self) -> Option<i32> {
        sv_client::sensors::read_temp_c()
    }
}
