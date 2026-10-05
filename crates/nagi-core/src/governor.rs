//! The governor: a pure state machine plus a write ledger (DESIGN.md §4.2).
//!
//! `step` and `plan_action` are the exact ported semantics of the original
//! Python `nagi.py`, but typed. Keeping them as free functions with no hidden
//! state makes them replayable and directly testable against the Python oracle
//! (DESIGN.md §6 Phase 1).

use crate::model::{BootTime, Curve, Observed, Transition, Verdict};
use std::collections::BTreeSet;

/// Governor tuning parameters (defaults match the deployed `nagi.py`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// °C — at or above this, go to `Cool` immediately.
    pub high: i32,
    /// °C — at or below this, start/continue the cold timer.
    pub low: i32,
    /// °C — only `>= low + reset_band` breaks the cold timer (sampling-noise guard).
    pub reset_band: i32,
    /// Seconds of sustained cold required before `Quiet`.
    pub quiet_hold: u64,
    /// Seconds between samples.
    pub interval: u64,
    /// A tick gap larger than this means suspend/resume (reset timer + reassert).
    pub gap_reset: u64,
    /// Heartbeat period when `desired == Cool` and it is warm (danger direction).
    pub reassert_cool: u64,
    /// Heartbeat period otherwise (safe direction).
    pub reassert_quiet: u64,
    /// Cold-boot compensation points, seconds after the EC lifecycle began.
    pub bootstrap_at: Vec<u64>,
}

/// Default tunables (DESIGN.md §4.2). Named so the compile-time invariant below
/// actually tracks them (previously the assert used literals and could drift).
pub const DEFAULT_HIGH: i32 = 50;
/// See [`DEFAULT_HIGH`].
pub const DEFAULT_LOW: i32 = 40;
/// See [`DEFAULT_HIGH`].
pub const DEFAULT_RESET_BAND: i32 = 3;

impl Default for Params {
    fn default() -> Self {
        Self {
            high: DEFAULT_HIGH,
            low: DEFAULT_LOW,
            reset_band: DEFAULT_RESET_BAND,
            quiet_hold: 180,
            interval: 5,
            gap_reset: 30,
            reassert_cool: 300,
            reassert_quiet: 1800,
            bootstrap_at: vec![45, 180],
        }
    }
}

impl Params {
    /// Validate the tunables, returning **all** problems (empty = OK).
    ///
    /// Config values are operator-supplied, so a typo must fail loudly rather
    /// than silently produce a write storm. The dangerous shapes are:
    /// * `gap_reset == 0` (or `< interval`): every adjacent tick looks like a
    ///   suspend/resume, forcing a re-assert write each tick;
    /// * `reassert_cool == 0` / `reassert_quiet == 0`: the heartbeat fires every
    ///   tick instead of every few minutes;
    /// * `interval == 0`: a busy loop;
    /// * `low + reset_band > high` (or `high <= low`): breaks the hysteresis
    ///   invariant the compile-time assert enforces for the defaults;
    /// * `bootstrap_at` not strictly ascending: a later point can fire first.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.interval == 0 {
            errors.push("interval must be > 0 (else the loop is a busy loop)".to_owned());
        }
        if self.gap_reset == 0 {
            errors.push(
                "gap_reset must be > 0 (else every tick looks like a resume and \
                 forces a write each tick)"
                    .to_owned(),
            );
        } else if self.gap_reset < self.interval {
            errors.push(format!(
                "gap_reset ({}) must be >= interval ({}) (else every tick looks like a resume)",
                self.gap_reset, self.interval
            ));
        }
        if self.reassert_cool == 0 {
            errors.push(
                "reassert_cool must be > 0 (else the danger-direction heartbeat \
                 fires every tick)"
                    .to_owned(),
            );
        }
        if self.reassert_quiet == 0 {
            errors.push(
                "reassert_quiet must be > 0 (else the safe-direction heartbeat \
                 fires every tick)"
                    .to_owned(),
            );
        }
        if self.high <= self.low {
            errors.push(format!("high ({}) must be > low ({})", self.high, self.low));
        } else if self.low.saturating_add(self.reset_band) > self.high {
            errors.push(format!(
                "low + reset_band ({} + {}) must be <= high ({}); otherwise the \
                 noise dead-zone overlaps the danger threshold",
                self.low, self.reset_band, self.high
            ));
        }
        if self.bootstrap_at.windows(2).any(|w| w[0] >= w[1]) {
            errors.push(format!(
                "bootstrap_at {:?} must be strictly ascending (a later point could \
                 otherwise fire before an earlier one)",
                self.bootstrap_at
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

// Compile-time sanity: the dead-zone band must not overlap the danger threshold.
// (`Params::validate` enforces the same invariant for operator-supplied config.)
#[allow(clippy::assertions_on_constants)] // this is a deliberate compile-time check
const _: () = assert!(DEFAULT_LOW + DEFAULT_RESET_BAND <= DEFAULT_HIGH);

/// The cold-boot compensation schedule (issue #12, erratum B6).
///
/// Bound to the **EC/executor lifecycle**: [`Bootstrap::reset`] is called
/// whenever the executor (re)starts or reports `EcInitialized`, not merely when
/// the governor itself starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bootstrap {
    origin: BootTime,
    done: BTreeSet<u64>,
}

impl Bootstrap {
    #[must_use]
    pub fn new(origin: BootTime) -> Self {
        Self {
            origin,
            done: BTreeSet::new(),
        }
    }

    /// Rebasing the schedule for a fresh EC lifecycle (B6).
    pub fn reset(&mut self, now: BootTime) {
        self.origin = now;
        self.done.clear();
    }

    /// The earliest not-yet-completed bootstrap point that is due, if any.
    #[must_use]
    pub fn due(&self, now: BootTime, points: &[u64]) -> Option<u64> {
        due_bootstrap(now, self.origin, &self.done, points)
    }

    /// Mark a point complete so it never fires again.
    pub fn mark_done(&mut self, at: u64) {
        self.done.insert(at);
    }
}

/// In-memory write ledger (DESIGN.md §4.2). No persistence: a restart returns
/// to the safe baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ledger {
    /// The curve the policy currently wants.
    pub desired: Curve,
    /// When the continuous "not hot" window began, if it is running.
    pub cold_since: Option<BootTime>,
    /// Cold-boot compensation bookkeeping (B6).
    pub bootstrap: Bootstrap,
}

impl Ledger {
    /// A fresh ledger wanting `desired` from `start`.
    #[must_use]
    pub fn new(start: BootTime, desired: Curve) -> Self {
        Self {
            desired,
            cold_since: None,
            bootstrap: Bootstrap::new(start),
        }
    }
}

/// The owner of a [`Ledger`] and its [`Params`].
#[derive(Clone, Debug)]
pub struct Governor {
    pub params: Params,
    pub ledger: Ledger,
}

impl Governor {
    #[must_use]
    pub fn new(now: BootTime, desired: Curve, params: Params) -> Self {
        Self {
            params,
            ledger: Ledger::new(now, desired),
        }
    }

    /// Advance the temperature policy by one sample.
    pub fn step(&mut self, t: Option<i32>, now: BootTime) -> Vec<Transition> {
        step(&mut self.ledger, t, now, &self.params)
    }

    /// Resume-gap handling: break the cold timer; the caller forces a reassert.
    pub fn note_gap(&mut self) {
        self.ledger.cold_since = None;
    }

    /// Pending cold-boot point for this tick, if any.
    #[must_use]
    pub fn due_bootstrap(&self, now: BootTime) -> Option<u64> {
        self.ledger.bootstrap.due(now, &self.params.bootstrap_at)
    }

    /// Heartbeat period for the current desire and temperature.
    #[must_use]
    pub fn reassert_period(&self, t: Option<i32>) -> u64 {
        reassert_period(self.ledger.desired, t, &self.params)
    }
}

/// Pure transition function, ported 1:1 from the Python `step`.
///
/// Returns the transitions that happened this round (empty for the common
/// steady case). The [[`Ledger`]] is mutated in place, mirroring the original
/// `(new_desired, new_cold_since, event)` triple.
pub fn step(l: &mut Ledger, t: Option<i32>, now: BootTime, p: &Params) -> Vec<Transition> {
    let Some(t) = t else {
        // Sensor missing: skipping the temp policy makes the heartbeat period
        // conservative (see `reassert_period`), which is the safe direction.
        return Vec::new();
    };
    let mut events = Vec::new();
    if t >= p.high {
        if l.desired != Curve::Cool {
            l.desired = Curve::Cool;
            events.push(Transition::ToCool);
        }
        l.cold_since = None;
    } else if t <= p.low {
        match (l.desired, l.cold_since) {
            (Curve::Quiet, _) => {}
            (_, None) => {
                l.cold_since = Some(now);
                events.push(Transition::QuietStart);
            }
            (_, Some(s)) if now.saturating_since(s) >= p.quiet_hold => {
                l.desired = Curve::Quiet;
                events.push(Transition::ToQuiet);
            }
            _ => {}
        }
    } else if t >= p.low.saturating_add(p.reset_band) {
        // Clearly warming: break the continuous cold window.
        l.cold_since = None;
    } else {
        // Noise dead-zone: deliberately keep `cold_since` (anti-flap).
    }
    events
}

/// Why a bootstrap point was (or was not) consumed this round.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BootstrapDisposition {
    /// No bootstrap pending.
    None,
    /// A bootstrap point applies to this round; record it done **only if the
    /// write succeeds**.
    Attempt(u64),
    /// User manual override consumed the point without writing (A6): we never
    /// replay it later, so clearing the override cannot trigger a surprise write.
    Consumed(u64),
}

/// Pure action decision (DESIGN.md §4.2), ported 1:1 from Python `plan_action`.
///
/// The verdict is paired with the bootstrap disposition so the caller knows
/// whether to mark a point done, and only after a successful write.
#[must_use]
pub fn plan_action(
    observed: Observed,
    desired: Curve,
    boot: Option<u64>,
    external: bool,
) -> (Verdict, BootstrapDisposition) {
    if let Observed::Manual(_) = observed {
        return match boot {
            Some(at) => (Verdict::Yield, BootstrapDisposition::Consumed(at)),
            None => (Verdict::Yield, BootstrapDisposition::None),
        };
    }
    if let Some(at) = boot {
        return (Verdict::Apply(desired), BootstrapDisposition::Attempt(at));
    }
    if external {
        return (Verdict::Reassert(desired), BootstrapDisposition::None);
    }
    if observed.differs_from(desired) {
        return (Verdict::Apply(desired), BootstrapDisposition::None);
    }
    (Verdict::Noop, BootstrapDisposition::None)
}

/// The earliest bootstrap point due at `now`, or `None` (ported from Python
/// `due_bootstrap`). Points fire once; a delayed loop catches up one per round.
#[must_use]
pub fn due_bootstrap(
    now: BootTime,
    origin: BootTime,
    done: &BTreeSet<u64>,
    points: &[u64],
) -> Option<u64> {
    let elapsed = now.saturating_since(origin);
    points
        .iter()
        .copied()
        .find(|at| !done.contains(at) && elapsed >= *at)
}

/// Asymmetric heartbeat period (DESIGN.md §4.2): tighten when the danger
/// direction (`Cool` while warm or blind), relax otherwise.
#[must_use]
pub fn reassert_period(desired: Curve, t: Option<i32>, p: &Params) -> u64 {
    if desired == Curve::Cool && (t.is_none() || t.unwrap_or(0) >= p.low) {
        p.reassert_cool
    } else {
        p.reassert_quiet
    }
}

#[cfg(test)]
mod validate_tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        assert!(Params::default().validate().is_ok());
    }

    #[test]
    fn rejects_write_storm_shapes() {
        let p = Params {
            gap_reset: 0,
            reassert_cool: 0,
            reassert_quiet: 0,
            interval: 0,
            ..Params::default()
        };
        let errs = p.validate().unwrap_err();
        assert_eq!(errs.len(), 4, "{errs:?}");
    }

    #[test]
    fn rejects_gap_reset_below_interval() {
        let p = Params {
            interval: 10,
            gap_reset: 5,
            ..Params::default()
        };
        assert!(p.validate().unwrap_err()[0].contains(">= interval"));
    }

    #[test]
    fn rejects_broken_hysteresis() {
        let p = Params {
            low: 48, // 48 + 3 > 50
            ..Params::default()
        };
        assert!(p
            .validate()
            .unwrap_err()
            .iter()
            .any(|e| e.contains("dead-zone")));

        let p = Params {
            high: 39,
            low: 40,
            ..Params::default()
        };
        assert!(p
            .validate()
            .unwrap_err()
            .iter()
            .any(|e| e.contains("> low")));
    }

    #[test]
    fn rejects_unsorted_bootstrap() {
        let p = Params {
            bootstrap_at: vec![180, 45],
            ..Params::default()
        };
        assert!(p
            .validate()
            .unwrap_err()
            .iter()
            .any(|e| e.contains("ascending")));

        let p = Params {
            bootstrap_at: vec![45, 45],
            ..Params::default()
        };
        assert!(p.validate().is_err(), "duplicates must be rejected");
    }

    #[test]
    fn empty_bootstrap_is_allowed() {
        let p = Params {
            bootstrap_at: vec![],
            ..Params::default()
        };
        assert!(
            p.validate().is_ok(),
            "empty = bootstrap disabled, which is legal"
        );
    }

    #[test]
    fn extreme_values_do_not_overflow() {
        // `low + reset_band` overflows i32; saturating_add must keep validate
        // honest (and step must not panic in debug).
        let p = Params {
            low: 2_000_000_000,
            reset_band: 2_000_000_000,
            high: 2_100_000_000,
            ..Params::default()
        };
        let errs = p.validate().unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("dead-zone")),
            "saturating add must still report the dead-zone violation: {errs:?}"
        );

        let mut ledger = Ledger::new(BootTime(0), Curve::Cool);
        let _ = step(&mut ledger, Some(60), BootTime(1), &p); // must not panic
    }
}
