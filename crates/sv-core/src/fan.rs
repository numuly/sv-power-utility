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
use crate::{BootTime, FanDutyCfg, FanSource, classify_fan_source};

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
    pub now: BootTime,
    /// How long the skin has been untrusted, for the bounded latch.
    pub untrusted_for: Option<u64>,
    /// `reassert_cool`, the fallback window length.
    pub reassert_cool: u64,
    pub dry_run: bool,
    /// TASKS r36 S1: the load-edge kick (one write, straight to this duty).
    pub kick: Option<u8>,
    /// TASKS r39.1: a floor for this tick (the vendor stage pre-spins the fan to 100 % before
    /// it switches to 0xFF). `None` = the PI's own value.
    pub duty_floor: Option<u8>,
    pub cfg: &'a FanDutyCfg,
}

/// TASKS r164 S3: the boot grace window, measured on the SAME EC-lifecycle clock as the
/// bootstrap schedule (so a reconnect/resume restarts it). During it the idle dwell is short:
/// a cool boot must not wait the steady 30 s before it may release the fan.
pub const BOOT_GRACE_S: u64 = 60;
/// TASKS r164 S3: the idle dwell in force inside [`BOOT_GRACE_S`].
pub const BOOT_GRACE_IDLE_DWELL_S: u64 = 5;

/// The idle/load gate's configuration (TASKS r36 S1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IdleGateCfg {
    /// Target while Idle: at/above the idle skin, so the cold-side bleed can reach duty 0.
    pub idle_target_c: i32,
    /// The tier's load target (28 in production).
    pub load_target_c: i32,
    pub idle_power_w: f64,
    pub load_power_w: f64,
    pub idle_dwell_s: u64,
    pub load_dwell_s: u64,
    /// Duty written once when the gate leaves Idle.
    pub kick_pct: u8,
    pub deadband_c: i32,
    /// TASKS r164 S3: inside the boot grace both dwells are
    /// [`BOOT_GRACE_IDLE_DWELL_S`] (5 s), so a cool boot reaches Idle quickly and a load
    /// blip during it is still damped.
    pub boot_grace: bool,
}

/// TASKS r164 S1/S2, r165 S1: is the machine LOAD-shaped for the BOOTSTRAP RELEASE?
///
/// This predicate is deliberately DIFFERENT from [`first_gate`]'s Idle condition. `first_gate`
/// needs `power < 7 && skin <= idle_target - deadband(1) && die < 85`; this one calls the
/// machine load-shaped at `power >= 10` or `skin > idle_target + 2(36)` or `die >= 85`.
/// The gap between them (7–10 W / 33–36 C, die < 85) is INTENTIONAL: on the first tick such a
/// machine starts in `Load` (28 C target, so a real load is served immediately), yet a due
/// bootstrap still counts it "not load-shaped" and releases the governor's own duty to Idle.
/// Do NOT merge the two into one test -- that would either seize the fan in the mid band at
/// boot, or starve the cold-boot compensation there. A missing skin reading is load-shaped
/// (fail-safe: never release the fan on a reading we could not take).
#[must_use]
pub fn boot_load_shaped(
    power_w: Option<f64>,
    skin_c: Option<i32>,
    die_c: i32,
    idle_target_c: i32,
    load_power_w: f64,
) -> bool {
    skin_c.is_none()
        || die_c >= crate::DIE_ROOM_C
        || power_w.is_some_and(|watts| watts >= load_power_w)
        || skin_c.is_some_and(|skin| skin > idle_target_c + 2)
}

/// TASKS r164 S1: the gate a fresh process starts in on its FIRST tick with a valid skin.
///
/// It used to start in `Load` unconditionally, so a cool boot (skin 30 C, die 42 C, 3 W)
/// aimed at the 28 C load target and acquired `_FSL` for ~1 min before the idle gate caught
/// up. Idle needs BOTH the cool-skin condition and the low/absent power reading; everything
/// else is Load (the fail-safe direction).
///
/// TASKS r165 S1: this is stricter than [`boot_load_shaped`] by design. At `power=8 W,
/// skin=34 C, die=42 C` the first gate is `Load` (34 > 33), while `boot_load_shaped` is false
/// (8 < 10 and 34 <= 36) -- see the two predicates' docs. The mid band is not a bug.
#[must_use]
pub fn first_gate(
    power_w: Option<f64>,
    skin_c: Option<i32>,
    die_c: i32,
    idle_target_c: i32,
    deadband_c: i32,
    idle_power_w: f64,
) -> Gate {
    let idle = skin_c.is_some_and(|skin| skin <= idle_target_c - deadband_c)
        && die_c < crate::DIE_ROOM_C
        && power_w.is_none_or(|watts| watts < idle_power_w);
    if idle { Gate::Idle } else { Gate::Load }
}

/// Which target the continuous fan is following (TASKS r36 S1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Idle,
    Load,
}

impl Gate {
    /// The word `sv status` / the journal use.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Load => "load",
        }
    }
}

/// What the gate decided for this tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateStep {
    /// The gate in force after this tick.
    pub gate: Gate,
    pub target_c: i32,
    /// Set on the tick the gate leaves Idle: the fan is kicked to this duty once.
    pub kick: Option<u8>,
    /// TASKS r164 S1/S4: this tick chose the INITIAL gate (the first tick with a skin
    /// reading), so the journal can say why instead of letting an operator infer it from
    /// the duty timeline.
    pub initialized: bool,
    /// TASKS r164 S4: the gate before this tick when it CHANGED (edge); `None` otherwise.
    /// Only an edge is journalled -- never every tick.
    pub previous: Option<Gate>,
}

/// The continuous fan's ownership state (duty, `_FSL` release/acquire, backoff).
#[derive(Clone, Debug)]
pub struct FanController {
    duty: u8,
    integral: i32,
    release_pending: bool,
    refused: u8,
    last_attempt: Option<BootTime>,
    fallback_until: Option<BootTime>,
    /// TASKS r39.1: hold the fan at its maximum after a die hard line, until this instant.
    hard_until: Option<BootTime>,
    /// TASKS r36 S1: Idle (target >= the idle skin, bleed to 0) vs Load (the tier's target).
    /// TASKS r164 S1: starts in Load only until the first tick with a valid skin; that tick
    /// picks Idle or Load from the actual readings (`first_gate`).
    gate: Gate,
    /// TASKS r164 S1: whether the initial gate was chosen from real readings yet.
    gate_initialized: bool,
    /// The candidate state and when it was first seen (the dwell timer).
    gate_candidate: Option<(Gate, BootTime)>,
    /// TASKS r86 T110: one of OUR OWN requests just changed the executor's fan claim (a clear
    /// of the PL, a vendor entry, a durable-curve pin -- they all make the executor report
    /// `auto:<curve>` instead of `override:<our duty>`). The next `step` re-writes the current
    /// duty once so the claim names us again; until it lands, nothing may treat the claim as
    /// an external takeover. `reconcile_claim` itself is unchanged.
    claim_refresh_pending: bool,
    /// TASKS r141 S3: when a `set-fan-speed` last LANDED (and at what duty). The fan source
    /// record is published after the fan step; a write that landed this tick means the
    /// governor owns the fan NOW, even though `status` still carries the pre-write claim.
    last_write: Option<(BootTime, u8)>,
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
            hard_until: None,
            gate: Gate::Load,
            gate_initialized: false,
            gate_candidate: None,
            claim_refresh_pending: false,
            last_write: None,
        }
    }
}

impl FanController {
    #[must_use]
    pub fn duty(&self) -> u8 {
        self.duty
    }

    /// Test-only: set the duty the controller believes it holds. Production only changes it
    /// through [`FanController::step`]; the staging gate (TASKS r84 T107) reads `duty()`, so a
    /// test that drives `vendor_step` directly needs a way to say "the fan is at 90 %".
    #[cfg(test)]
    pub(crate) fn set_duty_for_test(&mut self, duty: u8) {
        self.duty = duty;
    }

    /// Test-only: is a claim refresh still owed?
    #[cfg(test)]
    pub(crate) fn claim_refresh_pending(&self) -> bool {
        self.claim_refresh_pending
    }

    /// The current idle/load gate (TASKS r36 S1).
    #[must_use]
    pub fn gate(&self) -> Gate {
        self.gate
    }

    /// Decide this tick's fan target (TASKS r36 S1, initial gate TASKS r164 S1/S3).
    ///
    /// Idle needs LOW power for a dwell AND a skin at/below `idle_target - deadband` (the
    /// condition the cold-side bleed acts on). Load needs high power for a shorter dwell, or a
    /// skin that has climbed past `idle_target + 2`. A missing power reading holds the current
    /// state -- it must never be the reason the fan is released. Leaving Idle kicks the duty
    /// once, so the fan is already moving while the skin heats up.
    ///
    /// The FIRST tick with a valid skin does not hold the default Load state: it chooses
    /// [`first_gate`] from the same readings (a cool boot must not seize the fan towards the
    /// 28 C load target). Inside the boot grace both dwells are
    /// [`BOOT_GRACE_IDLE_DWELL_S`]; a missing skin reading still holds (Load) and waits.
    pub fn gate_step(
        &mut self,
        power_w: Option<f64>,
        skin_c: Option<i32>,
        die_c: i32,
        now: BootTime,
        cfg: &IdleGateCfg,
    ) -> GateStep {
        let mut initialized = false;
        if !self.gate_initialized
            && let Some(skin) = skin_c
        {
            self.gate = first_gate(
                power_w,
                Some(skin),
                die_c,
                cfg.idle_target_c,
                cfg.deadband_c,
                cfg.idle_power_w,
            );
            self.gate_initialized = true;
            self.gate_candidate = None;
            initialized = true;
        }
        let was = self.gate;
        let desired = match power_w {
            None => self.gate,
            Some(power) => {
                let hot = skin_c.is_some_and(|skin| skin > cfg.idle_target_c + 2);
                let cold = skin_c.is_some_and(|skin| skin <= cfg.idle_target_c - cfg.deadband_c);
                if power >= cfg.load_power_w || hot {
                    Gate::Load
                } else if power < cfg.idle_power_w && cold {
                    Gate::Idle
                } else {
                    self.gate
                }
            }
        };
        let mut kick = None;
        if desired != self.gate {
            let dwell = if cfg.boot_grace {
                BOOT_GRACE_IDLE_DWELL_S
            } else if desired == Gate::Load {
                cfg.load_dwell_s
            } else {
                cfg.idle_dwell_s
            };
            match self.gate_candidate {
                Some((candidate, since)) if candidate == desired => {
                    if now.saturating_since(since) >= dwell {
                        let was_idle = self.gate == Gate::Idle;
                        self.gate = desired;
                        self.gate_candidate = None;
                        if desired == Gate::Load && was_idle {
                            kick = Some(cfg.kick_pct);
                        }
                    }
                }
                _ => self.gate_candidate = Some((desired, now)),
            }
        } else {
            self.gate_candidate = None;
        }
        let target_c = match self.gate {
            Gate::Idle => cfg.idle_target_c,
            Gate::Load => cfg.load_target_c,
        };
        GateStep {
            gate: self.gate,
            target_c,
            kick,
            initialized,
            previous: (self.gate != was).then_some(was),
        }
    }

    /// Whether the post-refusal fallback window is still open.
    fn fallback_active(&self, now: BootTime) -> bool {
        self.fallback_until.is_some_and(|until| now < until)
    }

    /// Whether the claim is exactly our own confirmed duty (TASKS S3/N1).
    #[must_use]
    pub fn own_duty(&self, fan_continuous: bool, claim: &str, manual: bool) -> bool {
        fan_continuous && !manual && self.duty > 0 && claim == format!("override:{}", self.duty)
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
    /// TASKS r138 S2: `claim_refresh_pending` is the same statement for a write that LANDED
    /// (the staging clear / pin / 0xFF entry): the claim is `auto:<curve>` because of us, and
    /// the fan step is about to write the duty again. Dropping it here lost the fan the
    /// staging gate had just brought into position.
    ///
    /// Returns true when the stale duty was dropped (the caller journals it).
    pub fn reconcile_claim(&mut self, fan_continuous: bool, claim: &str, manual: bool) -> bool {
        if !fan_continuous
            || manual
            || self.duty == 0
            || self.refused > 0
            || self.claim_refresh_pending
        {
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

    /// TASKS r141 S3: did a `set-fan-speed` land on THIS tick, and at what duty? The source
    /// record is published after the fan step, and the pre-write claim cannot say "ours".
    #[must_use]
    pub fn last_write(&self) -> Option<(BootTime, u8)> {
        self.last_write
    }

    /// TASKS r86 T110: one of OUR requests changed the executor's fan claim. The next `step`
    /// re-writes the current duty once (the claim goes back to `override:<duty>`).
    ///
    /// Deliberately NOT set when we hand the fan back on purpose (`mode=system`): there the
    /// claim SHOULD stay `auto:<curve>`.
    pub fn note_claim_change(&mut self) {
        self.claim_refresh_pending = true;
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

    /// TASKS r120 T209: the governor left 0xFF and re-took the human's duty itself.
    ///
    /// `manual_active` stays set, so `step` keeps returning `Done` -- this only makes the
    /// controller's belief match the register (`PEN1`) and stops a stale `release_pending`
    /// from writing a 0 % release later.
    pub fn note_manual_retake(&mut self, duty: u8) {
        self.duty = duty;
        self.integral = 0;
        self.release_pending = false;
        self.refused = 0;
        self.fallback_until = None;
        self.claim_refresh_pending = false;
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

    /// TASKS r164 S2: a due bootstrap released the governor's OWN duty on a cool machine.
    ///
    /// The gate must move with it: left in Load, the same tick's fan step would aim at the
    /// 28 C load target and re-acquire `_FSL`, undoing the release. Idle (target 34 C) keeps
    /// the PI at 0 until a real load edge kicks it back. The gate counts as initialized: this
    /// is a decision from real readings, not the fresh-process default.
    pub fn force_idle(&mut self) {
        self.gate = Gate::Idle;
        self.gate_initialized = true;
        self.gate_candidate = None;
        self.on_released();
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
        if let Some(floor) = input.duty_floor {
            duty = duty.max(floor.clamp(input.cfg.duty_min, input.cfg.duty_max));
        }
        // TASKS r39.1: after a die hard line the fan stays at maximum for 60 s. The die falls
        // fast, so without the hold the PI (whose argument is the SKIN) walks the fan down
        // while VR is still climbing -- r38 V2: duty 100 -> 45 % with VR 49 -> 56.
        if input.die >= crate::DIE_HARD_C {
            self.hard_until = Some(BootTime(input.now.0.saturating_add(60)));
        }
        if self.hard_until.is_some_and(|until| input.now < until) {
            duty = input.cfg.duty_max.max(input.cfg.duty_min);
        }
        // TASKS r36 S1: the tick the gate leaves Idle is kicked to a working duty instead of
        // waiting for the PI to walk up from 0 while the skin heats.
        if let Some(kick) = input.kick {
            duty = kick.clamp(input.cfg.duty_min, input.cfg.duty_max);
            if self.duty < duty {
                journal.event(&format!(
                    "idle->load kick: duty {}% -> {duty}% (skin={:?})",
                    self.duty, input.skin
                ));
            }
            self.integral = 0;
        }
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
        // Overriding: re-assert after any curve write (it releases `_FSL`).
        // Releasing: write at most ONCE (a per-tick `set-fan-speed 0` flips the claim to
        // `override:0` and makes the governor reconcile every tick, i.e. permanent EC churn).
        let force_release = duty == 0 && self.release_pending;
        // TASKS r86 T110: `claim_refresh_pending` means one of our OWN requests changed the
        // executor's claim (`auto:<curve>`). Force one write of the duty we already hold so
        // the claim becomes `override:<duty>` again -- without it, the next reconcile reads
        // our own write as an external takeover and releases `_FSL`.
        let needs_write = if duty > 0 {
            duty != self.duty || input.applied || self.claim_refresh_pending
        } else {
            self.duty != 0 || force_release
        };
        let backing_off = self.refused > 0
            && self
                .last_attempt
                .is_some_and(|last| input.now.saturating_since(last) < crate::RETRY_BACKOFF_S);
        if !needs_write || backing_off {
            return FanStep::Done;
        }
        // Shadow mode must cover the fan too: an ungated write here would seize `_FSL` in a
        // run the operator asked to be non-mutating.
        if input.dry_run {
            // TASKS r114 T171: a pending release at 0% is not a 0% -> 0% "set".
            if force_release && duty == self.duty {
                journal.event("[dry-run] would release the fan override");
            } else {
                journal.event(&format!(
                    "[dry-run] would set fan duty: {}% -> {duty}% (skin={:?} die={} trusted={})",
                    self.duty, input.skin, input.die, input.trusted
                ));
            }
            self.duty = duty;
            self.release_pending = false;
            return FanStep::Done;
        }
        let outcome = hw.set_fan_speed(duty);
        for warning in &outcome.warnings {
            journal.warn(warning);
        }
        if outcome.ok {
            // OWNERSHIP.md §2.1: `_FSL` is the ownership token -- journal each acquire/release,
            // and ONLY after the write landed. TASKS r119 T208: it used to run before the
            // `input.dry_run` gate, so `sv --once` printed "_FSL acquired: sv now owns the fan"
            // for a write it never sent (the next line said `[dry-run] would set …`).
            if self.duty == 0 && duty > 0 {
                journal.event(&format!(
                    "_FSL acquired: sv now owns the fan (duty 0% -> {duty}%)"
                ));
            } else if self.duty > 0 && duty == 0 {
                journal.event("_FSL released: the EC curve owns the fan again (duty -> 0%)");
                // r217 S3: a landed release means the fan is off. Zero the PI integral with
                // the duty (as `on_released` does): a residual wind-up would otherwise
                // re-acquire 1-5 % on the next tick when the (estimate) error turns slightly
                // positive while still below the target.
                self.integral = 0;
            }
            journal.event(&format!(
                "fan duty: {}% -> {duty}% (skin={:?} die={} trusted={})",
                self.duty, input.skin, input.die, input.trusted
            ));
            self.duty = duty;
            self.last_write = Some((input.now, duty));
            self.release_pending = false;
            self.refused = 0;
            self.fallback_until = None;
            // The claim now names us again (TASKS r86 T110). A refused write keeps the flag:
            // nothing was proven, and the bounded retry below will try again.
            self.claim_refresh_pending = false;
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

    fn gate_cfg() -> IdleGateCfg {
        IdleGateCfg {
            idle_target_c: 34,
            load_target_c: 28,
            idle_power_w: 5.0,
            load_power_w: 10.0,
            idle_dwell_s: 60,
            load_dwell_s: 10,
            kick_pct: 30,
            deadband_c: 1,
            boot_grace: false,
        }
    }

    /// TASKS r36 S1: both edges need their dwell, and leaving Idle kicks ONCE.
    ///
    /// TASKS r164 S1: the first tick with a skin now chooses Idle/Load from the readings
    /// (`first_gate`), so this test PRIMES a load-shaped tick (12 W) to start in Load and
    /// then exercises the steady-state dwells.
    #[test]
    fn the_gate_needs_a_dwell_on_both_edges_and_kicks_once() {
        let cfg = gate_cfg();
        let mut fan = FanController::default();
        assert_eq!(
            fan.gate(),
            Gate::Load,
            "before any reading the fresh process is Load (fail-safe)"
        );
        let first = fan.gate_step(Some(12.0), Some(30), 42, BootTime(900), &cfg);
        assert!(first.initialized, "the load-shaped tick chose the gate");
        assert_eq!(fan.gate(), Gate::Load, "12 W is load-shaped");

        // Low power + cold skin starts the Idle candidate but does not switch yet.
        assert_eq!(
            fan.gate_step(Some(3.0), Some(30), 42, BootTime(1000), &cfg)
                .target_c,
            28
        );
        fan.gate_step(Some(3.0), Some(30), 42, BootTime(1059), &cfg);
        assert_eq!(fan.gate(), Gate::Load, "59 s < the 60 s idle dwell");
        let step = fan.gate_step(Some(3.0), Some(30), 42, BootTime(1060), &cfg);
        assert_eq!(fan.gate(), Gate::Idle);
        assert_eq!(step.target_c, 34);
        assert_eq!(step.kick, None, "an idle transition never kicks");
        assert_eq!(step.previous, Some(Gate::Load), "an edge, not a dwell");

        // A load edge needs 10 s and kicks to 30 %.
        fan.gate_step(Some(12.0), Some(30), 42, BootTime(1100), &cfg);
        fan.gate_step(Some(12.0), Some(30), 42, BootTime(1109), &cfg);
        assert_eq!(fan.gate(), Gate::Idle, "9 s < the 10 s load dwell");
        let step = fan.gate_step(Some(12.0), Some(30), 42, BootTime(1110), &cfg);
        assert_eq!(fan.gate(), Gate::Load);
        assert_eq!(step.kick, Some(30));
        assert_eq!(step.target_c, 28);
        assert_eq!(step.previous, Some(Gate::Idle));
        // The kick is a single edge, not a per-tick write.
        assert_eq!(
            fan.gate_step(Some(12.0), Some(30), 42, BootTime(1115), &cfg)
                .kick,
            None
        );
    }

    /// TASKS r164 S1: the FIRST valid tick on a cool, idle machine is Idle -- no dwell, no
    /// 28 C target, and (in [`FanController::step`]) no `_FSL` acquisition. The old default
    /// (Load) is the counter-case: it acquires the fan for a minute at boot.
    #[test]
    fn the_first_valid_tick_is_idle_when_cool_and_idle() {
        let cfg = gate_cfg();
        for power in [Some(3.0), None] {
            let mut fan = FanController::default();
            let step = fan.gate_step(power, Some(30), 42, BootTime(5), &cfg);
            assert!(step.initialized, "the first skin tick chose the gate");
            assert_eq!(step.gate, Gate::Idle, "power={power:?} skin=30 die=42");
            assert_eq!(step.target_c, 34);
            assert_eq!(step.kick, None);
            assert_eq!(step.previous, None, "initialization is not an edge");
        }
    }

    /// TASKS r164 S1: everything else starts in Load -- a busy, warm or blind machine must
    /// not be assumed idle. A missing skin is the fail-safe direction.
    #[test]
    fn the_first_valid_tick_is_load_when_warm_busy_or_blind() {
        let cfg = gate_cfg();
        for (power, skin, die) in [
            (Some(15.0), Some(30), 42),
            (Some(3.0), Some(38), 42),
            (Some(3.0), Some(30), 90),
        ] {
            let mut fan = FanController::default();
            let step = fan.gate_step(power, skin, die, BootTime(5), &cfg);
            assert!(step.initialized);
            assert_eq!(
                step.gate,
                Gate::Load,
                "power={power:?} skin={skin:?} die={die}"
            );
            assert_eq!(step.target_c, 28);
        }
        // No skin yet: stay in the default Load and do NOT mark the gate initialized; the
        // first tick that CAN see a skin decides.
        let mut blind = FanController::default();
        let step = blind.gate_step(Some(3.0), None, 42, BootTime(5), &cfg);
        assert!(!step.initialized, "no reading, no decision");
        assert_eq!(step.gate, Gate::Load);
        let step = blind.gate_step(Some(3.0), Some(30), 42, BootTime(10), &cfg);
        assert!(step.initialized, "the reading arrived");
        assert_eq!(step.gate, Gate::Idle);
    }

    /// TASKS r165 S1: the two boot predicates differ ON PURPOSE. The 7-10 W / 33-36 C mid band
    /// starts in Load (so a real load is served), while the bootstrap still sees "not
    /// load-shaped" and may release. Collapsing them either seizes the fan at boot or starves
    /// the cold-boot compensation here.
    #[test]
    fn the_mid_band_is_load_for_the_first_gate_but_not_load_shaped_for_bootstrap() {
        let cfg = gate_cfg();
        let mut fan = FanController::default();
        let step = fan.gate_step(Some(8.0), Some(34), 42, BootTime(5), &cfg);
        assert!(step.initialized);
        assert_eq!(
            step.gate,
            Gate::Load,
            "first_gate: 34 C > 33 C idle ceiling"
        );
        assert_eq!(step.target_c, 28);
        assert!(
            !boot_load_shaped(Some(8.0), Some(34), 42, cfg.idle_target_c, cfg.load_power_w),
            "boot_load_shaped: 8 W < 10 W and 34 C <= 36 C"
        );

        // The strict side of the band with the SHIPPED 7 W idle power: 6.9 W / 33 C is Idle.
        let mut shipped = cfg;
        shipped.idle_power_w = 7.0;
        let mut cool = FanController::default();
        assert_eq!(
            cool.gate_step(Some(6.9), Some(33), 42, BootTime(5), &shipped)
                .gate,
            Gate::Idle
        );
        // The load-shaped side: power 10 or skin 37 is Load for the bootstrap too.
        assert!(boot_load_shaped(
            Some(10.0),
            Some(34),
            42,
            cfg.idle_target_c,
            cfg.load_power_w
        ));
        assert!(boot_load_shaped(
            Some(8.0),
            Some(37),
            42,
            cfg.idle_target_c,
            cfg.load_power_w
        ));
    }

    /// TASKS r164 S3: inside the boot grace the idle dwell is 5 s; outside it the shipped
    /// 30 s returns. Leaving Idle inside the grace still needs 5 s + the 30 % kick.
    #[test]
    fn the_boot_grace_shortens_both_dwells_to_five_seconds() {
        let mut cfg = gate_cfg();
        cfg.boot_grace = true;
        let mut fan = FanController::default();
        // Prime in Load (a load-shaped first tick), then cool down.
        fan.gate_step(Some(12.0), Some(30), 42, BootTime(0), &cfg);
        fan.gate_step(Some(3.0), Some(30), 42, BootTime(10), &cfg);
        assert_eq!(fan.gate(), Gate::Load, "4 s < the 5 s grace dwell");
        let step = fan.gate_step(Some(3.0), Some(30), 42, BootTime(15), &cfg);
        assert_eq!(step.gate, Gate::Idle, "t=15: 5 s of grace dwell is enough");

        // The load edge uses the same 5 s and kicks to 30 %.
        fan.gate_step(Some(12.0), Some(30), 42, BootTime(20), &cfg);
        assert_eq!(fan.gate(), Gate::Idle);
        let step = fan.gate_step(Some(12.0), Some(30), 42, BootTime(25), &cfg);
        assert_eq!(step.gate, Gate::Load);
        assert_eq!(step.kick, Some(30));

        // Outside the grace the shipped 30 s idle dwell applies.
        let mut steady = FanController::default();
        steady.gate_step(Some(12.0), Some(30), 42, BootTime(0), &cfg);
        let mut steady_cfg = cfg;
        steady_cfg.boot_grace = false;
        steady_cfg.idle_dwell_s = 30;
        steady.gate_step(Some(3.0), Some(30), 42, BootTime(100), &steady_cfg);
        steady.gate_step(Some(3.0), Some(30), 42, BootTime(129), &steady_cfg);
        assert_eq!(steady.gate(), Gate::Load, "29 s < the 30 s steady dwell");
        assert_eq!(
            steady
                .gate_step(Some(3.0), Some(30), 42, BootTime(130), &steady_cfg)
                .gate,
            Gate::Idle
        );
    }

    /// A skin above `idle_target + 2` forces Load without waiting for the power dwell.
    #[test]
    fn a_hot_skin_forces_load_without_the_power_dwell() {
        let cfg = gate_cfg();
        let mut fan = FanController::default();
        // TASKS r164 S1: this first tick (3 W, 30 C, die 42) is Idle immediately.
        fan.gate_step(Some(3.0), Some(30), 42, BootTime(1000), &cfg);
        assert_eq!(fan.gate(), Gate::Idle);
        // 37 > 34 + 2: Load immediately (dwell 10 s), no power condition involved.
        let step = fan.gate_step(Some(3.0), Some(37), 42, BootTime(2000), &cfg);
        assert_eq!(fan.gate(), Gate::Idle);
        assert_eq!(step.target_c, 34, "the dwell still applies");
        let step = fan.gate_step(Some(3.0), Some(37), 42, BootTime(2010), &cfg);
        assert_eq!(fan.gate(), Gate::Load);
        assert_eq!(step.kick, Some(30));
    }

    /// A missing power reading holds the gate: it must never be the reason the fan is released.
    #[test]
    fn an_unknown_power_reading_never_releases_the_fan() {
        let cfg = gate_cfg();
        let mut fan = FanController::default();
        // TASKS r164 S1: with a valid cold skin and no power reading QUIET counts as idle,
        // so this first tick is Idle; the unknown reading then HOLDS it.
        fan.gate_step(None, Some(30), 42, BootTime(1000), &cfg);
        assert_eq!(fan.gate(), Gate::Idle);
        let step = fan.gate_step(None, Some(30), 42, BootTime(5000), &cfg);
        assert_eq!(fan.gate(), Gate::Idle, "unknown power keeps the state");
        assert_eq!(step.target_c, 34, "and keeps the idle target (bleed to 0)");
        assert_eq!(step.kick, None);

        // From Load, an unknown reading must not fall into Idle either.
        let mut load = FanController::default();
        load.gate_step(Some(12.0), Some(29), 42, BootTime(900), &cfg);
        assert_eq!(
            load.gate_step(None, Some(29), 42, BootTime(1000), &cfg)
                .target_c,
            28
        );
        assert_eq!(load.gate(), Gate::Load);
    }

    /// TASKS r164 S1: the acceptance shape -- a cool first tick must not acquire the fan,
    /// while a real load edge still does (and kicks). The acquire count over the episode is
    /// 1, so the fix did not trade one bug for a flapping gate.
    #[test]
    fn a_cool_first_tick_does_not_acquire_the_fan() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Lines(Arc<Mutex<Vec<String>>>);
        impl crate::port::Journal for Lines {
            fn event(&self, msg: &str) {
                self.0.lock().expect("lines").push(msg.to_owned());
            }
            fn warn(&self, msg: &str) {
                self.0.lock().expect("lines").push(msg.to_owned());
            }
            fn fatal(&self, _msg: &str) {}
        }
        #[derive(Clone, Default)]
        struct Writes(Arc<Mutex<Vec<u8>>>);
        struct Hw(Writes);
        impl crate::port::HwClient for Hw {
            fn status(&self) -> Option<crate::StatusView> {
                None
            }
            fn apply_profile(&self, _curve: crate::Curve) -> crate::ApplyOutcome {
                crate::ApplyOutcome::default()
            }
            fn set_power_limits(&self, _limits: crate::PowerLimits) -> crate::ApplyOutcome {
                crate::ApplyOutcome::default()
            }
            fn set_fan_speed(&self, pct: u8) -> crate::ApplyOutcome {
                self.0.0.lock().expect("writes").push(pct);
                crate::ApplyOutcome {
                    ok: true,
                    warnings: Vec::new(),
                }
            }
        }

        let cfg = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 28,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 20,
            die_hard_wind_integral: true,
            release_bleed_centi_pct: 500,
        };
        let mut gate = gate_cfg();
        gate.idle_dwell_s = 5;
        gate.load_dwell_s = 5;
        let mut journal = Lines::default();
        let writes = Writes::default();
        let mut hw = Hw(writes.clone());
        let mut fan = FanController::default();

        let step = fan.gate_step(Some(3.0), Some(30), 42, BootTime(5), &gate);
        assert_eq!(step.gate, Gate::Idle);
        // A cool first tick: duty 0. The fresh process still releases once (it cannot know
        // whether a previous executor held `_FSL`), which is a 0% write, not an acquire.
        fan.step(
            FanInput {
                fan_continuous: true,
                skin: Some(30.15),
                die: 42,
                envelope: false,
                trusted: true,
                applied: false,
                manual: false,
                now: BootTime(5),
                untrusted_for: None,
                reassert_cool: 300,
                dry_run: false,
                kick: step.kick,
                duty_floor: None,
                cfg: &FanDutyCfg {
                    target_c: step.target_c,
                    ..cfg
                },
            },
            &mut hw,
            &mut journal,
        );
        assert_eq!(fan.duty(), 0, "the first tick must not drive the fan");
        assert!(
            !journal
                .0
                .lock()
                .expect("lines")
                .iter()
                .any(|l| l.contains("_FSL acquired")),
            "a cool first tick acquired the fan"
        );

        // A real load edge: 5 s dwell, kick to 30%, and exactly one acquire.
        fan.gate_step(Some(15.0), Some(30), 42, BootTime(10), &gate);
        let step = fan.gate_step(Some(15.0), Some(30), 42, BootTime(15), &gate);
        assert_eq!(step.gate, Gate::Load);
        assert_eq!(step.kick, Some(30));
        fan.step(
            FanInput {
                fan_continuous: true,
                skin: Some(30.15),
                die: 60,
                envelope: false,
                trusted: true,
                applied: false,
                manual: false,
                now: BootTime(15),
                untrusted_for: None,
                reassert_cool: 300,
                dry_run: false,
                kick: step.kick,
                duty_floor: None,
                cfg: &FanDutyCfg {
                    target_c: step.target_c,
                    ..cfg
                },
            },
            &mut hw,
            &mut journal,
        );
        assert!(fan.duty() >= 30, "the idle->load kick owns the fan");

        // Cool again: 5 s later the gate goes Idle and the PI's cold-side bleed walks the
        // duty down (it is a bleed, not a step -- the point is that it ENDS at 0).
        fan.gate_step(Some(3.0), Some(30), 42, BootTime(20), &gate);
        let step = fan.gate_step(Some(3.0), Some(30), 42, BootTime(25), &gate);
        assert_eq!(step.gate, Gate::Idle);
        for tick in 0..10 {
            fan.step(
                FanInput {
                    fan_continuous: true,
                    skin: Some(30.0),
                    die: 35,
                    envelope: false,
                    trusted: true,
                    applied: false,
                    manual: false,
                    now: BootTime(25 + tick),
                    untrusted_for: None,
                    reassert_cool: 300,
                    dry_run: false,
                    kick: step.kick,
                    duty_floor: None,
                    cfg: &FanDutyCfg {
                        target_c: step.target_c,
                        ..cfg
                    },
                },
                &mut hw,
                &mut journal,
            );
        }
        assert_eq!(fan.duty(), 0);
        let lines = journal.0.lock().expect("lines").clone();
        assert_eq!(
            lines.iter().filter(|l| l.contains("_FSL acquired")).count(),
            1,
            "one cool boot episode must acquire at most once: {lines:?}"
        );
        assert_eq!(writes.0.lock().expect("writes").last(), Some(&0));
    }

    /// TASKS r119 T208: a dry run must not claim ownership it never took. The line used to be
    /// written before the dry-run gate ("_FSL acquired: sv now owns the fan") right before
    /// "[dry-run] would set fan duty".
    #[test]
    fn a_dry_run_never_claims_the_fan() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Lines(Arc<Mutex<Vec<String>>>);
        impl crate::port::Journal for Lines {
            fn event(&self, msg: &str) {
                self.0.lock().expect("lines").push(msg.to_owned());
            }
            fn warn(&self, msg: &str) {
                self.0.lock().expect("lines").push(msg.to_owned());
            }
            fn fatal(&self, _msg: &str) {}
        }

        let cfg = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 28,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 20,
            die_hard_wind_integral: true,
            release_bleed_centi_pct: 500,
        };
        struct Hw;
        impl crate::port::HwClient for Hw {
            fn status(&self) -> Option<crate::StatusView> {
                None
            }
            fn apply_profile(&self, _curve: crate::Curve) -> crate::ApplyOutcome {
                crate::ApplyOutcome::default()
            }
            fn set_power_limits(&self, _limits: crate::PowerLimits) -> crate::ApplyOutcome {
                crate::ApplyOutcome::default()
            }
        }

        let mut journal = Lines::default();
        let mut fan = FanController::default();
        let mut hw = Hw;
        let step = fan.step(
            FanInput {
                fan_continuous: true,
                skin: Some(40.0),
                die: 60,
                envelope: false,
                trusted: true,
                applied: false,
                manual: false,
                now: BootTime(100),
                untrusted_for: None,
                reassert_cool: 300,
                dry_run: true,
                kick: None,
                duty_floor: None,
                cfg: &cfg,
            },
            &mut hw,
            &mut journal,
        );
        assert_eq!(step, FanStep::Done);
        let lines = journal.0.lock().expect("lines").clone();
        assert!(
            lines.iter().all(|line| !line.starts_with("_FSL ")),
            "a dry run must not print an (unprefixed) ownership line: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("[dry-run] would set fan duty")),
            "the dry run must say what it would do: {lines:?}"
        );
    }

    fn owned(duty: u8) -> FanController {
        FanController {
            duty,
            release_pending: false,
            ..FanController::default()
        }
    }

    /// Round 31 S2: `FanSource` is the ONE ownership truth. This matrix pins every state,
    /// including the third-party override that the deleted view type got wrong.
    #[test]
    fn the_source_matrix_is_the_only_ownership_truth() {
        // Fresh process: release pending, duty 0.
        let fan = FanController::default();
        assert_eq!(fan.source(true, "auto:cool", false), FanSource::Released);
        // Our own confirmed duty.
        let fan = owned(40);
        assert_eq!(
            fan.source(true, "override:40", false),
            FanSource::Continuous
        );
        // A third-party positive override (this is where the deleted view said Released).
        assert_eq!(fan.source(true, "override:70", false), FanSource::Manual);
        // A pending release with a positive claim is still Released (classify's current rule).
        let mut pending = owned(40);
        pending.release_pending = true;
        assert_eq!(
            pending.source(true, "override:70", false),
            FanSource::Released
        );
        // A live manual marker.
        assert_eq!(fan.source(true, "auto:cool", true), FanSource::Manual);
        // Curve mode: the EC owns the fan, a positive override is manual.
        assert_eq!(fan.source(false, "auto:cool", false), FanSource::Ec);
        assert_eq!(fan.source(false, "override:70", false), FanSource::Manual);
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

    /// r217 S3: a LANDED release must clear the PI integral. Real path: a hot load winds
    /// the integral up (target 28), a cold idle estimate (target 34) walks the duty to 0,
    /// and one degree warmer on the next tick used to re-acquire 1-5 % from the residual
    /// integral. Baseline (before the fix): the last write is a positive duty.
    #[test]
    fn a_landed_release_clears_the_integral_and_does_not_reacquire_when_cold() {
        use std::sync::{Arc, Mutex};

        struct Writes(Arc<Mutex<Vec<u8>>>);
        struct Hw(Writes);
        impl crate::port::HwClient for Hw {
            fn status(&self) -> Option<crate::StatusView> {
                None
            }
            fn apply_profile(&self, _curve: crate::Curve) -> crate::ApplyOutcome {
                crate::ApplyOutcome::default()
            }
            fn set_power_limits(&self, _limits: crate::PowerLimits) -> crate::ApplyOutcome {
                crate::ApplyOutcome::default()
            }
            fn set_fan_speed(&self, pct: u8) -> crate::ApplyOutcome {
                self.0.0.lock().expect("writes").push(pct);
                crate::ApplyOutcome {
                    ok: true,
                    warnings: Vec::new(),
                }
            }
        }

        let cfg = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 28,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 20,
            die_hard_wind_integral: true,
            release_bleed_centi_pct: 500,
        };
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut hw = Hw(Writes(writes.clone()));
        let mut journal = TestJournal;
        let mut fan = FanController::default();
        let mut now = 0u64;
        let mut tick = |fan: &mut FanController, skin: f32, die: i32, target: i32| {
            now += 5;
            let cfg = FanDutyCfg {
                target_c: target,
                ..cfg
            };
            fan.step(
                FanInput {
                    fan_continuous: true,
                    skin: Some(skin),
                    die,
                    envelope: false,
                    trusted: false,
                    applied: false,
                    manual: false,
                    now: BootTime(now),
                    untrusted_for: None,
                    reassert_cool: 300,
                    dry_run: false,
                    kick: None,
                    duty_floor: None,
                    cfg: &cfg,
                },
                &mut hw,
                &mut journal,
            );
        };

        // Hot load at the load target: wind the integral up and reach the cap.
        for _ in 0..80 {
            tick(&mut fan, 36.0, 60, 28);
        }
        assert_eq!(fan.duty(), 100, "the hot sequence reaches the cap");

        // Cold idle estimate: the duty walks to 0 while the integral still has a residual.
        let mut cold_ticks = 0;
        while fan.duty() > 0 && cold_ticks < 60 {
            tick(&mut fan, 25.0, 31, 34);
            cold_ticks += 1;
        }
        assert_eq!(fan.duty(), 0, "the cold estimate released the fan");

        // One degree warmer, still well below the idle target: a landed release may NOT
        // re-acquire from a stale integral.
        tick(&mut fan, 26.0, 32, 34);
        assert_eq!(
            fan.duty(),
            0,
            "a cold tick re-acquired from the residual integral: writes={:?}",
            writes.lock().expect("writes")
        );
    }
}
