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

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use sv_core::BootTime;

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

/// `/proc/uptime`'s first field = seconds since boot, suspended time included; `None` on any
/// read/parse error.
fn read_uptime_secs() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs = raw
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite() && *f >= 0.0)?;
    Some(secs as u64)
}

/// The real clock, backed by `/proc/uptime`.
///
/// Holds the last good reading so a transient read failure keeps the previous value instead
/// of collapsing to `0` (which would freeze the heartbeat/soak windows, §7.1 #16).
#[derive(Debug)]
pub struct SystemClock {
    last: AtomicU64,
    read: fn() -> Option<u64>,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last: AtomicU64::new(0),
            read: read_uptime_secs,
        }
    }

    /// A clock with an injected reader, so the "keep the last good value" rule is testable
    /// without a faulting `/proc` (§7.1 #16).
    #[cfg(test)]
    fn with_reader(read: fn() -> Option<u64>) -> Self {
        Self {
            last: AtomicU64::new(0),
            read,
        }
    }
}

impl Clock for SystemClock {
    fn boot_time(&self) -> BootTime {
        match (self.read)() {
            Some(secs) => {
                self.last.store(secs, Ordering::Relaxed);
                BootTime(secs)
            }
            // Keep the last good value: the resume-gap logic only compares deltas, and a
            // frozen/zero value could stall the heartbeat window.
            None => BootTime(self.last.load(Ordering::Relaxed)),
        }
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

    #[test]
    fn boot_time_keeps_the_last_good_value_when_the_read_fails() {
        // §7.1 #16: a failed read must not collapse the clock to 0 (it would freeze the
        // heartbeat/soak windows). Prime a good value, then fail the reader.
        let clock = SystemClock::with_reader(|| Some(1234));
        assert_eq!(clock.boot_time(), BootTime(1234));
        let failing = SystemClock {
            last: clock.last,
            read: || None,
        };
        assert_eq!(
            failing.boot_time(),
            BootTime(1234),
            "a failed read must keep the last good value, not fall to 0"
        );
        assert_eq!(failing.boot_time(), BootTime(1234));
    }
}
