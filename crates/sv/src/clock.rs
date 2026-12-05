//! Time model (DESIGN.md §4.4, erratum T1).
//!
//! The governor's time base **must** include suspend time, otherwise the
//! resume-gap detector silently stops working. On Linux that is
//! `CLOCK_BOOTTIME`.
//!
//! We deliberately do **not** use `std::time::Instant` as that time base (it
//! maps to `CLOCK_MONOTONIC`, which freezes during suspend) and we do **not**
//! reach for `libc` (that would require `unsafe`). Instead we read
//! `/proc/uptime`, whose first field is `ktime_get_boottime` — i.e. exactly
//! `CLOCK_BOOTTIME`, and is available through safe `std::fs`.
//!
//! `Instant` is still used for the *opposite* purpose (r209 S1): the governor
//! also exposes it as a `CLOCK_MONOTONIC` reference. BOOTTIME advancing while
//! that clock does not is how a suspend shorter than `gap_reset` (e.g. a 22 s
//! s2idle cycle) is recognised; the value itself is never used as a timer.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use sv_core::BootTime;

// The engine-side `Clock` port moved to `sv-core::port` (round-20 P1); re-exported so the
// binary crate keeps its historical `crate::clock::Clock` path.
pub use sv_core::port::Clock;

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

/// The real clock, backed by `/proc/uptime`, plus a monotonic reference used only to detect
/// a suspend shorter than `gap_reset` (r209 S1).
///
/// Holds the last good uptime reading so a transient read failure keeps the previous value
/// instead of collapsing to `0` (which would freeze the heartbeat/soak windows, §7.1 #16).
#[derive(Debug)]
pub struct SystemClock {
    last: AtomicU64,
    read: fn() -> Option<u64>,
    /// `CLOCK_MONOTONIC` epoch of this process; `elapsed()` freezes during suspend.
    mono: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            last: AtomicU64::new(0),
            read: read_uptime_secs,
            mono: Instant::now(),
        }
    }

    /// A clock with an injected reader, so the "keep the last good value" rule is testable
    /// without a faulting `/proc` (§7.1 #16).
    #[cfg(test)]
    fn with_reader(read: fn() -> Option<u64>) -> Self {
        Self {
            last: AtomicU64::new(0),
            read,
            mono: Instant::now(),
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

    fn monotonic_time(&self) -> Option<u64> {
        Some(self.mono.elapsed().as_secs())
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
    fn system_clock_exposes_a_monotonic_reference() {
        // r209 S1: the monotonic value is a second, suspend-free reading. It must exist and
        // be small (seconds since construction), never look like BOOTTIME.
        let clock = SystemClock::new();
        let mono = clock.monotonic_time().expect("monotonic clock available");
        assert!(mono < 5, "the process just started, mono={mono}");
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
            mono: clock.mono,
        };
        assert_eq!(
            failing.boot_time(),
            BootTime(1234),
            "a failed read must keep the last good value, not fall to 0"
        );
        assert_eq!(failing.boot_time(), BootTime(1234));
    }
}
