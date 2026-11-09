//! The continuous-fan ownership state machine (round 30 S2).
//!
//! One place owns `_FSL` bookkeeping: the confirmed duty, the PI integral, the pending-release
//! flag, the refusal backoff and the fallback window. Everything else (the curve, the PL loop,
//! the policy files) only ever *reads* a derived view, so the "who owns the fan" bug family has
//! no second copy of the state to drift from.
//!
//! The controller never writes the curve itself: a refused write that trips the fallback
//! returns [`FanStep::FallbackCool`] and the daemon applies `Cool`, then calls
//! [`FanController::note_fallback`] with the outcome. That keeps fan -> curve a one-way edge
//! (no module cycle) and keeps the journal order identical to the pre-refactor loop.

use crate::port::{HwClient, Journal};
use crate::{classify_fan_source, BootTime, FanDutyCfg, FanSource};

/// The ownership view a human (or `sv status`) should see. Derived, never a second truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanView {
    /// A live manual marker owns the fan; the loop writes nothing.
    Manual,
    /// The governor owns the fan at this confirmed duty.
    Owned { duty: u8 },
    /// The EC curve owns the fan (or the governor is not driving it).
    Released,
    /// Our release is still unconfirmed and a positive claim may be someone else's.
    Unknown,
}

/// How our recorded duty relates to the executor's claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimView {
    /// The claim is exactly our own `override:<duty>`.
    Own,
    /// A positive override that is not ours (a human or another client).
    External,
    /// `auto:*`, `override:0`, or unreadable.
    Unknown,
}

/// What one tick's fan evaluation wants the daemon to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanStep {
    /// Nothing else to do (no write, or the write already happened inside the controller).
    Done,
    /// Three refusals: apply the `cool` curve, then call [`FanController::note_fallback`].
    FallbackCool,
}

/// The inputs one tick's fan evaluation needs (all borrowed or copied, no hidden I/O).
#[derive(Clone, Copy, Debug)]
pub struct FanInput<'a> {
    pub fan_continuous: bool,
    /// Raw (sub-degree) skin used by the PI law; `None` = no reading.
    pub skin: Option<f32>,
    pub die: i32,
    /// True while the skin is untrusted (die-envelope fallback).
    pub envelope: bool,
    pub trusted: bool,
    /// True when the curve was applied this tick (re-assert the fan after it).
    pub applied: bool,
    pub manual: bool,
    pub claim: &'a str,
    pub now: BootTime,
    /// How long the skin has been untrusted, for the bounded latch.
    pub untrusted_for: Option<u64>,
    /// `reassert_cool`, the fallback window length.
    pub reassert_cool: u64,
    pub dry_run: bool,
    pub cfg: &'a FanDutyCfg,
}

/// The continuous fan's ownership state.
#[derive(Clone, Debug)]
pub struct FanController {
    duty: u8,
    integral: i32,
    release_pending: bool,
    refused: u8,
    last_attempt: Option<BootTime>,
    fallback_until: Option<BootTime>,
}

impl Default for FanController {
    fn default() -> Self {
        Self {
            duty: 0,
            integral: 0,
            // A fresh process cannot know whether the EC still holds `_FSL` from a previous
            // executor's lifetime; start by assuming it does and release on the first duty-0
            // tick (measured: an executor restart left the fan spinning forever otherwise).
            release_pending: true,
            refused: 0,
            last_attempt: None,
            fallback_until: None,
        }
    }
}

impl FanController {
    #[must_use]
    pub fn duty(&self) -> u8 {
        self.duty
    }

    #[must_use]
    pub fn release_pending(&self) -> bool {
        self.release_pending
    }

    #[must_use]
    pub fn refused(&self) -> u8 {
        self.refused
    }

    /// Whether the post-refusal fallback window is still open.
    #[must_use]
    pub fn fallback_active(&self, now: BootTime) -> bool {
        self.fallback_until.is_some_and(|until| now < until)
    }

    /// Whether the claim is exactly our own confirmed duty (TASKS S3/N1).
    #[must_use]
    pub fn own_duty(&self, fan_continuous: bool, claim: &str, manual: bool) -> bool {
        fan_continuous && !manual && self.duty > 0 && claim == format!("override:{}", self.duty)
    }

    /// The executor's claim, reduced to the only three cases the loop cares about.
    #[must_use]
    pub fn claim_view(&self, fan_continuous: bool, claim: &str, manual: bool) -> ClaimView {
        if manual {
            return ClaimView::External;
        }
        if self.own_duty(fan_continuous, claim, manual) {
            ClaimView::Own
        } else if claim.starts_with("override:") && claim != "override:0" {
            ClaimView::External
        } else {
            ClaimView::Unknown
        }
    }

    /// The published/derived ownership view. `source` below is the single decision input;
    /// this is a human-facing projection of the same fields.
    #[must_use]
    pub fn view(&self, fan_continuous: bool, claim: &str, manual: bool) -> FanView {
        if manual {
            return FanView::Manual;
        }
        if self.own_duty(fan_continuous, claim, manual) {
            return FanView::Owned { duty: self.duty };
        }
        if self.release_pending && claim.starts_with("override:") && claim != "override:0" {
            return FanView::Unknown;
        }
        FanView::Released
    }

    /// The ONE ownership classifier (`classify_fan_source`), fed from this controller's state.
    #[must_use]
    pub fn source(&self, fan_continuous: bool, claim: &str, manual: bool) -> FanSource {
        classify_fan_source(
            fan_continuous,
            self.release_pending,
            self.duty,
            claim,
            manual,
        )
    }

    /// TASKS S4 (round 26): an external writer released `_FSL` without telling us. Drop the
    /// stale duty and let this tick re-acquire. Keyed on the CLAIM (the classifier also
    /// requires `!release_pending`, which a refused release leaves false). While our own write
    /// is being refused, a claim returning to `auto` is OUR doing, not an external release.
    ///
    /// Returns true when the stale duty was dropped (the caller journals it).
    pub fn reconcile_claim(&mut self, fan_continuous: bool, claim: &str, manual: bool) -> bool {
        if !fan_continuous || manual || self.duty == 0 || self.refused > 0 {
            return false;
        }
        if self.own_duty(true, claim, manual) {
            return false;
        }
        self.release_pending = true;
        self.duty = 0;
        self.integral = 0;
        true
    }

    /// The human released the fan (`fan-speed 0`, `fan-profile`, `restore`, or the marker
    /// stopped being valid): discard the stale duty/integral and force one explicit re-acquire.
    pub fn on_manual_cleared(&mut self) {
        self.release_pending = true;
        self.duty = 0;
        self.integral = 0;
        self.refused = 0;
        self.fallback_until = None;
    }

    /// The executor restarted: its claim reset, but the EC registers (including `_FSL`) did
    /// not. Force one release on the next duty-0 tick.
    pub fn on_reconnect(&mut self) {
        self.release_pending = true;
        self.refused = 0;
        self.fallback_until = None;
    }

    /// A resume/re-entry: `_FSL` is unknowable, so force one release.
    pub fn on_resume(&mut self) {
        self.release_pending = true;
    }

    /// A release we could not confirm: keep the fan marked as possibly seized.
    pub fn mark_release_pending(&mut self) {
        self.release_pending = true;
    }

    /// A confirmed external release (`mode=system` hand-back) means the EC owns the fan again.
    pub fn on_released(&mut self) {
        self.duty = 0;
        self.integral = 0;
        self.release_pending = false;
    }

    /// The fan half of a `mode=system` hand-back: `true` when the release landed.
    pub fn on_system_release(&mut self, landed: bool) {
        if landed {
            self.on_released();
        } else {
            // Keep what we believe the EC holds (so re-entering `sv` releases it) instead of
            // recording a free fan that is still overridden.
            self.release_pending = true;
        }
    }

    /// The fallback curve write finished; only a CONFIRMED write may clear the pending release
    /// (round 28 S4). A failure leaves `_FSL` possibly seized, so the release stays pending and
    /// the next tick publishes `released`, never a false `manual`.
    pub fn note_fallback(&mut self, ok: bool, journal: &mut impl Journal) {
        self.duty = 0;
        if ok {
            self.release_pending = false;
        } else {
            self.release_pending = true;
            journal.warn(
                "fallback curve write failed; _FSL may still be held (the release stays pending)",
            );
        }
    }

    /// Evaluate one tick and perform at most one fan write. The curve fallback is returned to
    /// the caller instead of applied here (see the module docs).
    pub fn step<H: HwClient, J: Journal>(
        &mut self,
        input: FanInput<'_>,
        hw: &mut H,
        journal: &mut J,
    ) -> FanStep {
        if !input.fan_continuous || input.manual || self.fallback_active(input.now) {
            return FanStep::Done;
        }
        let prev_integral = self.integral;
        let out = crate::fan_duty(
            input.skin,
            Some(input.die),
            self.duty,
            self.integral,
            input.cfg,
        );
        self.integral = out.integral_centi;
        let mut duty = out.duty;
        // One-way only BRIEFLY: while the skin is untrusted the fan is driven by the die-based
        // estimate, so it must not be pinned at the peak for the whole recovery window.
        let latched = input.envelope
            && duty < self.duty
            && input
                .untrusted_for
                .is_some_and(|seconds| seconds < crate::SKIN_LATCH_MAX_S);
        if latched {
            duty = self.duty;
        }
        // OWNERSHIP.md §2.1: `_FSL` is the ownership token -- journal each acquire/release.
        if self.duty == 0 && duty > 0 {
            journal.event(&format!(
                "_FSL acquired: sv now owns the fan (duty 0% -> {duty}%)"
            ));
        } else if self.duty > 0 && duty == 0 {
            journal.event("_FSL released: the EC curve owns the fan again (duty -> 0%)");
        }
        // Overriding: re-assert after any curve write (it releases `_FSL`).
        // Releasing: write at most ONCE (a per-tick `set-fan-speed 0` flips the claim to
        // `override:0` and makes the governor reconcile every tick, i.e. permanent EC churn).
        let force_release = duty == 0 && self.release_pending;
        let needs_write = if duty > 0 {
            duty != self.duty || input.applied
        } else {
            self.duty != 0 || force_release
        };
        let backing_off = self.refused > 0
            && self.last_attempt.is_some_and(|last| {
                input.now.saturating_since(last) < crate::engine::RETRY_BACKOFF_S
            });
        if !needs_write || backing_off {
            return FanStep::Done;
        }
        // Shadow mode must cover the fan too: an ungated write here would seize `_FSL` in a
        // run the operator asked to be non-mutating.
        if input.dry_run {
            journal.event(&format!(
                "[dry-run] would set fan duty: {}% -> {duty}% (skin={:?} die={} trusted={})",
                self.duty, input.skin, input.die, input.trusted
            ));
            self.duty = duty;
            self.release_pending = false;
            return FanStep::Done;
        }
        let outcome = hw.set_fan_speed(duty);
        for warning in &outcome.warnings {
            journal.warn(warning);
        }
        if outcome.ok {
            journal.event(&format!(
                "fan duty: {}% -> {duty}% (skin={:?} die={} trusted={})",
                self.duty, input.skin, input.die, input.trusted
            ));
            self.duty = duty;
            self.release_pending = false;
            self.refused = 0;
            self.fallback_until = None;
            return FanStep::Done;
        }
        // A refused write must NOT be recorded as applied: keep the last CONFIRMED duty and
        // roll the integral back so the bounded retry recomputes instead of pretending.
        let first = self.refused == 0;
        self.refused = self.refused.saturating_add(1);
        self.last_attempt = Some(input.now);
        self.integral = prev_integral;
        if first {
            journal.warn(&format!(
                "fan duty write {}% -> {duty}% was REFUSED; keeping {}% (bounded retry)",
                self.duty, self.duty
            ));
        }
        if self.refused >= 3 {
            // Fallback in the SAFE direction: hand the fan back to the EC curve (pinned cool),
            // stop fighting the executor, and try again after one cool heartbeat.
            journal.warn("fan writes refused 3 times; falling back to the EC curve (cool)");
            self.integral = 0;
            self.refused = 0;
            self.fallback_until = Some(BootTime(input.now.0.saturating_add(input.reassert_cool)));
            return FanStep::FallbackCool;
        }
        FanStep::Done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestJournal;
    impl crate::port::Journal for TestJournal {
        fn event(&self, _msg: &str) {}
        fn warn(&self, _msg: &str) {}
        fn fatal(&self, _msg: &str) {}
    }

    fn owned(duty: u8) -> FanController {
        FanController {
            duty,
            release_pending: false,
            ..FanController::default()
        }
    }

    #[test]
    fn the_view_and_the_source_agree_on_the_four_states() {
        let mut fan = FanController::default();
        // Fresh process: release pending, nothing owned.
        assert_eq!(fan.view(true, "auto:cool", false), FanView::Released);
        assert_eq!(fan.source(true, "auto:cool", false), FanSource::Released);
        // A confirmed duty equal to our own claim is Owned.
        fan = owned(40);
        assert_eq!(
            fan.view(true, "override:40", false),
            FanView::Owned { duty: 40 }
        );
        assert_eq!(
            fan.source(true, "override:40", false),
            FanSource::Continuous
        );
        // Someone else's override is External, and the classifier calls it Manual.
        assert_eq!(
            fan.claim_view(true, "override:70", false),
            ClaimView::External
        );
        assert_eq!(fan.source(true, "override:70", false), FanSource::Manual);
        // A pending release with a positive claim is the truthful Unknown (not Manual).
        fan.release_pending = true;
        assert_eq!(fan.view(true, "override:70", false), FanView::Unknown);
        // A live manual marker outranks everything.
        assert_eq!(fan.view(true, "auto:cool", true), FanView::Manual);
    }

    #[test]
    fn reconcile_claim_drops_only_a_stale_own_duty() {
        let mut fan = owned(40);
        assert!(
            !fan.reconcile_claim(true, "override:40", false),
            "own claim"
        );
        assert_eq!(fan.duty, 40);
        assert!(fan.reconcile_claim(true, "auto:cool", false), "external");
        assert_eq!(fan.duty, 0);
        assert!(fan.release_pending);
        // A refused write makes the `auto` claim our own doing, not an external release.
        let mut refused = owned(40);
        refused.refused = 1;
        assert!(!refused.reconcile_claim(true, "auto:cool", false));
    }

    #[test]
    fn a_failed_fallback_keeps_the_release_pending() {
        let mut fan = owned(40);
        let mut journal = TestJournal;
        fan.note_fallback(false, &mut journal);
        assert_eq!(fan.duty, 0);
        assert!(fan.release_pending, "a failed write confirms nothing");
        fan.note_fallback(true, &mut journal);
        assert!(!fan.release_pending);
    }
}
