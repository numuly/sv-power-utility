//! Time model (DESIGN.md §4.4, erratum T1).
//!
//! The governor's time base **must** include suspend time, otherwise the
//! resume-gap detector silently stops working. On Linux that is
//! `CLOCK_BOOTTIME`.
//!
//! We deliberately do **not** use `std::time::Instant` (it maps to
//! `CLOCK_MONOTONIC`, which freezes during suspend) and we do **not** reach for
//! `libc` (that would require `unsafe`). Instead we read `/proc/uptime`, whose
//! first field is `ktime_get_boottime` — i.e. exactly `CLOCK_BOOTTIME`, and is
//! available through safe `std::fs`.

use nagi_core::BootTime;
use std::time::Duration;

/// A time source the daemon can be tested against.
pub trait Clock: Send + Sync {
    /// Seconds since boot, including suspended time (`CLOCK_BOOTTIME`).
    fn boot_time(&self) -> BootTime;

    /// Sleep for `d`. Test clocks may instead advance a fake timeline.
    fn sleep(&self, d: Duration);

    /// Test hook: when this returns `true` the main loop exits cleanly.
    fn should_stop(&self) -> bool {
        false
    }
}

/// The real clock, backed by `/proc/uptime`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl SystemClock {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Clock for SystemClock {
    fn boot_time(&self) -> BootTime {
        // Format: "<seconds since boot> <seconds idle>\n". Falls back to 0 on
        // any read error; the resume-gap logic only compares deltas, so a
        // transiently bogus value cannot manufacture a false resume beyond one
        // tick (a too-small delta is harmless and self-corrects next tick).
        let raw = std::fs::read_to_string("/proc/uptime").unwrap_or_default();
        let secs = raw
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|f| f.is_finite() && *f >= 0.0)
            .unwrap_or(0.0);
        BootTime(secs as u64)
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_clock_reports_a_positive_boot_time() {
        let clock = SystemClock::new();
        assert!(clock.boot_time().0 > 0, "boot time must be positive");
        assert!(!clock.should_stop());
    }
}
