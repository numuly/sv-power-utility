//! Production adapters for the engine's ports, and the historical re-exports.
//!
//! The loop itself lives in [`sv_core::engine`] now (round-20 P2); it reaches the machine only
//! through [`sv_core::port`]. This module keeps the production temperature source and the
//! names the binary crate used before the move.

pub use sv_core::engine::{run, Daemon, DaemonError};
pub use sv_core::port::TempSource;

use crate::sensors;

/// Production temperature source: the sysfs sensors.
#[derive(Clone, Copy, Debug, Default)]
pub struct SysfsTemps;

impl TempSource for SysfsTemps {
    fn read(&self) -> Option<i32> {
        sensors::read_temp_c()
    }
}
