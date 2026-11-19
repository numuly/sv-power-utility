//! The custom power-limit controller (round 30 S3).
//!
//! Owns the PL state (`current`, the per-tier envelope value, the last send/step times) and the
//! pure mapping from the tier/battery to the limits the executor actually receives. The
//! controller never reads the machine: `battery`/`intent` are parameters, so the same code runs
//! in the sim and on the box.

use crate::port::{HwClient, Journal};
use crate::{BootTime, PowerLimits, Spp};

/// What one envelope step did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlStep {
    /// The envelope value moved (the caller re-asserts the limits).
    pub moved: bool,
}

/// One envelope step's inputs (a struct keeps the call site readable and clippy quiet).
#[derive(Clone, Copy, Debug)]
pub struct PlInput {
    pub t: i32,
    pub vr: Option<i32>,
    pub skin: Option<i32>,
    /// The continuous fan's duty this tick (TASKS r35 S1: the up step waits for it to settle).
    pub duty: Option<u8>,
    pub envelope: bool,
    pub intent: Spp,
    pub battery: bool,
    pub step_interval: u64,
    pub now: BootTime,
}

/// One vendor-mode safety sample (TASKS r39.1): the readings the trip and the confirmation use.
#[derive(Clone, Copy, Debug)]
pub struct VendorSample {
    pub vr: Option<i32>,
    pub die: i32,
    pub skin: Option<i32>,
    pub power_w: Option<f64>,
    /// The VR line that trips the eco fallback (production 55; a drill may lower it).
    pub vr_fallback_c: i32,
    pub now: BootTime,
}

/// TASKS r84 T107: consecutive ticks the staging gate must be satisfied before staging starts
/// (2 x 5 s tick = 10 s).
pub const STAGING_BUSY_TICKS: u32 = 2;
/// TASKS r122 T213: the fan-in-position gate for the 0xFF entry. Named instead of the
/// `90`/`5`/`48` literals that used to live in `note_staging` -- the VR line is
/// [`crate::VENDOR_VR_SOFT_C`] (48), the same physical line the vendor fan target leans on.
pub const STAGING_READY_DUTY_PCT: u8 = 90;
/// Consecutive ticks at [`STAGING_READY_DUTY_PCT`] (with VR at/below the soft line) that
/// count as "the fan is in position".
pub const STAGING_READY_TICKS: u32 = 5;

/// TASKS r84 T107: a staging episode that cannot get the fan in position gives up after this.
pub const STAGING_TIMEOUT_S: u64 = 90;

/// ...and no new staging attempt for this long, so a fan that cannot reach 90 % does not get
/// kicked every 90 s.
pub const STAGING_RETRY_BLOCK_S: u64 = 300;

/// Which regime the power limits are in (TASKS r38 S1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlMode {
    /// The tier envelope (10/10, 17/17, 17/20) with its heartbeat.
    #[default]
    TierEnvelope,
    /// TASKS r39 S1: vendor perf was requested but the fan is not in position yet -- keep the
    /// 17/20 envelope (the PL loop is still a VR actuator) and wait.
    Staging,
    /// The firmware's own performance policy (`SEPL(0)` = 0xFF): no custom cap, no PL writes.
    VendorPerf,
}

/// The PL loop's state.
#[derive(Clone, Debug)]
pub struct PlController {
    /// The configured cap (`pl_watts`), or the last value the loop produced.
    current: Option<PowerLimits>,
    /// The VR/die envelope loop's current cap in W (`pl_per_tier` mode).
    env_w: Option<u8>,
    /// When custom PL was last **attempted** (the heartbeat bounds the rate).
    last_send: Option<BootTime>,
    /// When the envelope loop last stepped.
    last_step: Option<BootTime>,
    /// The last tier ceiling seen (round 33 S3): a change clamps a downgrade and jumps an
    /// upgrade, and forces one PL re-assert.
    tier_ceiling: Option<u8>,
    /// The direction of the last envelope move (TASKS r35 S1): after a down step the room
    /// line tightens, so the loop cannot re-climb onto the VR line it was just pushed off.
    last_dir: Option<StepDir>,
    /// When the loop last stepped UP (TASKS r35 S1: +1 W per `PL_UP_INTERVAL_S`).
    last_up_at: Option<BootTime>,
    /// The fan duty seen at the previous PL step (TASKS r35 S1: no up step while it moves).
    last_duty: Option<u8>,
    /// TASKS r38 S1: the regime (see [`PlMode`]).
    mode: PlMode,
    /// TASKS r39.1: an eco fallback was issued and its power cut is being confirmed.
    eco_confirm_pending: bool,
    /// When the eco fallback was issued (the confirmation window starts here).
    eco_confirm_since: Option<BootTime>,
    /// Consecutive ticks the fan has been "in position" for the staging gate (r39 S1).
    staging_ready_ticks: u32,
    /// TASKS r39.1: the staging caps (eco -> 17/20) were written for this staging episode.
    staging_caps_written: bool,
    /// TASKS r41 S2: when the vendor eco-cut was last ATTEMPTED (bounded retry, never per tick).
    last_write_attempt: Option<BootTime>,
    /// TASKS r41 S2: when the staging caps were last ATTEMPTED (same bound).
    last_caps_attempt: Option<BootTime>,
    /// TASKS r138 S2: when the staging `clear + enter 0xFF` was last ATTEMPTED. A refused
    /// entry used to re-clear and re-enter on EVERY tick (and the clear dropped the duty).
    last_stage_attempt: Option<BootTime>,
    /// When VR first went <= 50 in the fallback (the 60 s restore timer).
    vr50_since: Option<BootTime>,
    /// TASKS r66 T70: the hand-back out of `Staging`/`VendorPerf` was REFUSED. The EC may
    /// still hold `SEPL(0)` (0xFF), so the episode is not over: the state stays put (no PL
    /// writes in `VendorPerf`, fan still leaned) until a retry lands.
    exit_pending: bool,
    /// TASKS r66 T70: when the hand-back was last ATTEMPTED (bounds the retries at
    /// [`crate::RETRY_BACKOFF_S`], never per tick).
    last_exit_attempt: Option<BootTime>,
    /// TASKS r84 T107: consecutive ticks the staging entry gate has been satisfied.
    staging_gate_ticks: u32,
    /// TASKS r84 T107: the "staging deferred" line was already journalled for this below-gate
    /// episode (edge-triggered, never per tick).
    staging_deferred_logged: bool,
    /// TASKS r119 T208: the "a manual fan blocks staging" line was already journalled for this
    /// marker episode (edge-triggered, never per tick).
    manual_block_logged: bool,
    /// TASKS r121 T210: the "EPLE says 0xFF but the claim does not" line was already journalled
    /// for this vendor episode.
    claim_mismatch_logged: bool,
    /// TASKS r84 T107: when the current staging episode began (the 90 s timeout counts here).
    staging_since: Option<BootTime>,
    /// TASKS r84 T107: no new staging before this time (set by a timeout). Survives
    /// `set_mode`, which is how the timeout returns to the envelope without re-staging.
    staging_blocked_until: Option<BootTime>,
}

/// The direction of the last envelope move (TASKS r35 S1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepDir {
    Up,
    Down,
}

impl PlController {
    #[must_use]
    pub fn new(current: Option<PowerLimits>) -> Self {
        Self {
            current,
            env_w: None,
            last_send: None,
            last_step: None,
            tier_ceiling: None,
            last_dir: None,
            last_up_at: None,
            last_duty: None,
            mode: PlMode::TierEnvelope,
            eco_confirm_pending: false,
            eco_confirm_since: None,
            staging_ready_ticks: 0,
            staging_caps_written: false,
            last_write_attempt: None,
            last_caps_attempt: None,
            last_stage_attempt: None,
            vr50_since: None,
            exit_pending: false,
            last_exit_attempt: None,
            staging_gate_ticks: 0,
            staging_deferred_logged: false,
            manual_block_logged: false,
            claim_mismatch_logged: false,
            staging_since: None,
            staging_blocked_until: None,
        }
    }

    #[must_use]
    pub fn last_send(&self) -> Option<BootTime> {
        self.last_send
    }

    /// The executor reconnected (TASKS S2, F3): its `limits_known` is now false and the EC
    /// registers may still hold the cap we wrote before the restart. Forgetting the heartbeat
    /// makes the re-assert step fire on THIS tick instead of up to `pl_reassert` later.
    ///
    /// `env_w` is kept on purpose: the envelope was measured on this machine, not inside the
    /// executor, and re-deriving it would step a working cap. `current` (`pl_watts`) is config.
    pub fn on_reconnect(&mut self) {
        self.last_send = None;
    }

    /// React to a tier ceiling change (round 33 S3).
    ///
    /// Downgrade: clamp the envelope in the same tick (no high-power tail). Upgrade: jump to
    /// the new ceiling (the chosen policy; the VR/die envelope then protects). Returns true
    /// when the ceiling changed, so the caller re-asserts the limits with `SetPowerLimits`.
    pub fn apply_tier(&mut self, ceiling: u8, _now: BootTime) -> bool {
        let previous = self.tier_ceiling.replace(ceiling);
        if previous == Some(ceiling) {
            return false;
        }
        if let Some(env) = self.env_w {
            // A DOWNGRADE clamps: `min(env, new)` never raises an envelope the VR loop already
            // pulled below the new ceiling (performance 20 -> VR 12 -> balanced 15 must stay
            // 12, not hand 3 W back). An UPGRADE jumps to the new ceiling (the chosen policy;
            // the VR/die envelope then protects from there).
            self.env_w = Some(match previous {
                Some(old) if ceiling < old => env.min(ceiling),
                _ => ceiling,
            });
        }
        true
    }

    /// The PL the governor currently wants, if PL control is enabled at all.
    ///
    /// `None` (the default) means the governor never touches `0xCA`/`0xCB`. With `pl_watts` it
    /// is that fixed cap; with `pl_per_tier` it is the envelope loop's running value.
    #[must_use]
    pub fn limits(&self, pl_per_tier: bool, intent: Spp, battery: bool) -> Option<PowerLimits> {
        // TASKS r38/r39.1: in vendor mode the firmware's 0xFF is the cap and nothing is
        // re-asserted. The old `15/15` fallback is gone: under SEPL(0) a bare 0xCA/0xCB write
        // took ~4 minutes to land (r38 V) and never landed inside V2's window, so it was a
        // claim, not a cut. The reliable cut is `ClearPowerLimits(Some(Cool))` = SEPL(1) eco.
        if self.mode == PlMode::VendorPerf || self.eco_confirm_pending {
            return None;
        }
        if pl_per_tier {
            let w = self.env_w.unwrap_or_else(|| intent.pl_envelope_w());
            Some(self.applied_limits(w, battery))
        } else {
            self.current
                .map(|limits| crate::battery_envelope(limits, battery))
        }
    }

    /// The `PowerLimits` the executor will ACTUALLY receive for an envelope value `w`
    /// (SKIN-THERMAL §9.3 + §12.1-7), so the journal reports the applied value (§10①/④).
    fn applied_limits(&self, w: u8, battery: bool) -> PowerLimits {
        crate::applied_pl_limits(w, battery)
    }

    /// The PL ceiling the loop may actually command this tick: the tier envelope, capped by the
    /// battery when on battery (§10①).
    fn effective_ceiling(&self, intent: Spp, battery: bool) -> u8 {
        crate::pl_loop_ceiling(intent.pl_envelope_w(), battery)
    }

    /// The current regime (TASKS r38 S1).
    #[must_use]
    pub fn mode(&self) -> PlMode {
        self.mode
    }

    /// Whether an eco fallback is waiting for its power confirmation (TASKS r39.1).
    #[must_use]
    pub fn eco_confirm_pending(&self) -> bool {
        self.eco_confirm_pending
    }

    /// Whether the staging caps were written for this staging episode (TASKS r39.1).
    #[must_use]
    pub fn staging_caps_written(&self) -> bool {
        self.staging_caps_written
    }

    /// Note that the staging caps are in force (the engine wrote them).
    pub fn mark_staging_caps(&mut self) {
        self.staging_caps_written = true;
    }

    /// Whether the staging caps may be ATTEMPTED this tick (TASKS r41 S2).
    ///
    /// A refusing executor used to be retried every 5 s (`clear` + `set` + `mark`, with the
    /// 17/20 never actually in force) -- a write storm that also claimed the caps were set.
    /// The retry is bounded like every other refused write here.
    #[must_use]
    pub fn staging_caps_due(&self, now: BootTime) -> bool {
        self.last_caps_attempt
            .is_none_or(|last| now.saturating_since(last) >= crate::RETRY_BACKOFF_S)
    }

    /// Record a staging-caps ATTEMPT (not its success), so a refusal cannot become a storm.
    pub fn note_staging_caps_attempt(&mut self, now: BootTime) {
        self.last_caps_attempt = Some(now);
    }

    /// TASKS r138 S2: whether the staging `clear + enter 0xFF` may be ATTEMPTED this tick.
    /// The first attempt is immediate; a refusal is retried on [`crate::RETRY_BACKOFF_S`].
    #[must_use]
    pub fn staging_write_due(&self, now: BootTime) -> bool {
        self.last_stage_attempt
            .is_none_or(|last| now.saturating_since(last) >= crate::RETRY_BACKOFF_S)
    }

    /// TASKS r138 S2: record the attempt (not its success) so a refusing executor cannot
    /// become a per-tick `clear` + `enter` storm.
    pub fn note_staging_write_attempt(&mut self, now: BootTime) {
        self.last_stage_attempt = Some(now);
    }

    /// Enter/leave a mode (the caller performs the EC sequence; this only resets state).
    pub fn set_mode(&mut self, mode: PlMode) {
        if self.mode != mode {
            self.mode = mode;
            self.eco_confirm_pending = false;
            self.eco_confirm_since = None;
            self.staging_ready_ticks = 0;
            self.staging_caps_written = false;
            // A new episode may write at once: the backoff bounds RETRIES, not the first try.
            self.last_write_attempt = None;
            self.last_caps_attempt = None;
            self.last_stage_attempt = None;
            self.vr50_since = None;
            self.last_send = None;
            self.exit_pending = false;
            self.last_exit_attempt = None;
            // TASKS r84 T107: a new regime starts with a fresh gate and a fresh timeout;
            // `staging_blocked_until` deliberately survives (the timeout returns to the
            // envelope through this same `set_mode`).
            self.staging_gate_ticks = 0;
            self.staging_since = None;
            self.staging_deferred_logged = false;
            self.claim_mismatch_logged = false;
        }
    }

    /// TASKS r84 T107: feed this tick's staging entry gate (CPU busy % >= the configured
    /// minimum). Returns true when it has been satisfied for [`STAGING_BUSY_TICKS`]
    /// consecutive ticks; an unsatisfied or unknown tick resets the count.
    pub fn note_gate(&mut self, satisfied: bool) -> bool {
        if satisfied {
            self.staging_gate_ticks = self.staging_gate_ticks.saturating_add(1);
        } else {
            self.staging_gate_ticks = 0;
        }
        self.staging_gate_ticks >= STAGING_BUSY_TICKS
    }

    /// TASKS r84 T107: whether the deferred line is due -- once per below-gate episode, so a
    /// lazy afternoon does not fill the journal.
    pub fn staging_deferred_due(&mut self) -> bool {
        if self.staging_deferred_logged {
            return false;
        }
        self.staging_deferred_logged = true;
        true
    }

    /// TASKS r84 T107: whether staging is still blocked by a recent timeout.
    #[must_use]
    pub fn staging_blocked(&self, now: BootTime) -> bool {
        self.staging_blocked_until
            .is_some_and(|until| now.0 < until.0)
    }

    /// TASKS r84 T107: a staging episode began now.
    pub fn begin_staging(&mut self, now: BootTime) {
        self.staging_since = Some(now);
    }

    /// TASKS r84 T107: whether the current staging episode has spent its 90 s.
    #[must_use]
    pub fn staging_expired(&self, now: BootTime) -> bool {
        self.staging_since
            .is_some_and(|since| now.saturating_since(since) >= STAGING_TIMEOUT_S)
    }

    /// TASKS r84 T107: give up on this staging episode and stay off staging for
    /// [`STAGING_RETRY_BLOCK_S`]. The block is not cleared by `set_mode`.
    pub fn note_staging_timeout(&mut self, now: BootTime) {
        self.staging_blocked_until = Some(BootTime(now.0.saturating_add(STAGING_RETRY_BLOCK_S)));
        self.staging_since = None;
        self.staging_gate_ticks = 0;
        self.staging_deferred_logged = false;
    }

    /// TASKS r119 T208: say ONCE per marker episode that a manual fan blocks staging.
    ///
    /// `manual_active && want` returns before `staging_blocked(now)` is even consulted, so
    /// nothing was journalled: the operator saw `tier performance`, `fan src manual` and a
    /// 17/20 W cap with no explanation of why the 0xFF policy never came.
    pub fn note_manual_block(&mut self) -> bool {
        if self.manual_block_logged {
            return false;
        }
        self.manual_block_logged = true;
        true
    }

    /// The marker is gone: the next marker episode gets its own line.
    pub fn clear_manual_block(&mut self) {
        self.manual_block_logged = false;
    }

    /// TASKS r121 T210: say once per vendor episode that the claim disagrees with `EPLE`.
    pub fn note_claim_mismatch(&mut self) -> bool {
        if self.claim_mismatch_logged {
            return false;
        }
        self.claim_mismatch_logged = true;
        true
    }

    /// TASKS r66 T70: whether a refused hand-back is still owed (the EC may hold 0xFF).
    #[must_use]
    pub fn exit_pending(&self) -> bool {
        self.exit_pending
    }

    /// TASKS r67 T84: a hand-back is OWED but was never attempted by this process (the
    /// governor restarted after a refused exit, or started while the executor cannot name
    /// the EC state). Deliberately does NOT record an attempt: the next tick must try
    /// immediately instead of waiting out `RETRY_BACKOFF_S`.
    pub fn owe_exit(&mut self) {
        self.exit_pending = true;
        self.last_exit_attempt = None;
    }

    /// TASKS r66 T70: record a hand-back ATTEMPT. Only success leaves the episode, so a
    /// refusing executor keeps the state (and is never reported as "released").
    pub fn note_exit_pending(&mut self, now: BootTime) {
        self.exit_pending = true;
        self.last_exit_attempt = Some(now);
    }

    /// TASKS r66 T70: whether the hand-back may be ATTEMPTED this tick. The first attempt is
    /// immediate; a refusal is retried on [`crate::RETRY_BACKOFF_S`], not every tick.
    #[must_use]
    pub fn exit_due(&self, now: BootTime) -> bool {
        self.last_exit_attempt
            .is_none_or(|last| now.saturating_since(last) >= crate::RETRY_BACKOFF_S)
    }

    /// TASKS r66 T70: the hand-back landed, so nothing is owed any more.
    pub fn clear_exit_pending(&mut self) {
        self.exit_pending = false;
        self.last_exit_attempt = None;
    }

    /// Whether the fan is "in position" to survive a 0xFF switch (TASKS r39 S1): duty >= 90 %
    /// for 5 consecutive ticks AND VR <= 48. Waiting in `Staging` is what stops the load-edge
    /// VR spike (r38: 58.15 C with the fan still at 5-30 %). The r39 shortcut ("or VR <= 46
    /// with duty >= 80 %") let 0xFF in at 80 % and VR rose to 57, so it is gone.
    pub fn note_staging(&mut self, duty: u8, vr: Option<i32>) -> bool {
        let ready =
            duty >= STAGING_READY_DUTY_PCT && vr.is_some_and(|v| v <= crate::VENDOR_VR_SOFT_C);
        self.staging_ready_ticks = if ready {
            self.staging_ready_ticks.saturating_add(1)
        } else {
            0
        };
        self.staging_ready_ticks >= STAGING_READY_TICKS
    }

    /// The vendor-mode safety net (TASKS r39.1 S1).
    ///
    /// Under `SEPL(0)` a bare `SetPowerLimits(15/15)` is a CLAIM: r38 measured a ~4-minute
    /// delay before the power moved, and in V2 it never moved before the test was aborted.
    /// The reliable, fast cut is `ClearPowerLimits(Some(Cool))` -- `SEPL(1)` makes the EC's
    /// eco table (~10 W) govern and releases `_FSL` back to the cool curve. It is therefore
    /// a TRIP: the controller leaves vendor (the engine re-stages) and the cut is confirmed by
    /// the measured power, not by the Ack.
    ///
    /// The `bool` return means "this tick issued the trip". The engine uses it for one thing:
    /// the trip's clear starts with `Fsl(0)`, so a manual-fan marker no longer describes the
    /// fan and is dropped (TASKS r118 T193).
    pub fn vendor_step<H: HwClient, J: Journal>(
        &mut self,
        sample: VendorSample,
        hw: &mut H,
        journal: &mut J,
        dry_run: bool,
    ) -> bool {
        let VendorSample {
            vr,
            die,
            skin,
            power_w,
            vr_fallback_c,
            now,
        } = sample;
        // Confirm a cut we already issued: two ticks (<= 10 s) of measured power. This runs
        // even after the mode left vendor (the trip sets Staging), so it cannot sit behind the
        // mode check.
        if self.eco_confirm_pending {
            let since = self.eco_confirm_since.unwrap_or(now);
            if now.saturating_since(since) < 10 {
                return false;
            }
            self.eco_confirm_pending = false;
            match power_w {
                Some(watts) if watts <= 12.0 => {
                    journal.event(&format!(
                        "vendor perf: eco fallback confirmed by measurement ({watts:.1} W <= 12 W)"
                    ));
                }
                Some(watts) => {
                    journal.fatal(&format!(
                        "vendor perf: eco fallback did NOT cut the power ({watts:.1} W after 10 s); \
                         re-taking the fan at 100 %"
                    ));
                    if !dry_run {
                        // TASKS r114 T172: this is the LAST safety write of the vendor
                        // escape. A silent failure would leave the box hot with no trace.
                        let outcome = hw.set_fan_speed(100);
                        if !outcome.ok {
                            journal.warn(
                                "vendor perf: re-take at 100% failed; the fan may not be at \
                                 maximum",
                            );
                        }
                    }
                }
                None => journal
                    .warn("vendor perf: eco fallback could not be confirmed (no power reading)"),
            }
            return false;
        }
        if self.mode != PlMode::VendorPerf {
            return false;
        }
        let trip = vr.is_some_and(|v| v >= vr_fallback_c)
            || die >= crate::DIE_HARD_C
            || skin.is_some_and(|s| s >= crate::SKIN_HARD_LINE_C);
        if !trip {
            return false;
        }
        // TASKS r41 S2: a REFUSED cut used to be re-attempted (and re-journalled) every 5 s
        // for as long as the line stayed crossed. The attempt -- not its success -- is what is
        // recorded, so the bound cannot be gamed by a permanently refusing executor.
        if self
            .last_write_attempt
            .is_some_and(|last| now.saturating_since(last) < crate::RETRY_BACKOFF_S)
        {
            return false;
        }
        let why = if vr.is_some_and(|v| v >= vr_fallback_c) {
            "VR"
        } else if die >= crate::DIE_HARD_C {
            "die"
        } else {
            "skin"
        };
        // TASKS r41 S1: an expected hard-line trip is the controller DOING ITS JOB, not a
        // fault. It used to be `warn`, which after the priority fix would inflate the soak's
        // `journal_errors` on a normal vendor episode; the failed WRITE below stays a fault.
        journal.event(&format!(
            "vendor perf: {why} hard line reached (vr={vr:?} die={die} skin={skin:?}); \
             eco 10 W (SEPL=1) + release"
        ));
        if dry_run {
            journal.event("[dry-run] would cut to eco 10 W and leave vendor");
            return false;
        }
        self.last_write_attempt = Some(now);
        let outcome = hw.clear_power_limits(Some(crate::Curve::Cool));
        for warning in &outcome.warnings {
            journal.warn(warning);
        }
        if !outcome.ok {
            // Once per ATTEMPT (not per tick): the backoff above spaces the retries.
            journal.warn(&format!(
                "vendor perf: the eco fallback write failed; the package may still be at 0xFF \
                 (retrying in {} s)",
                crate::RETRY_BACKOFF_S
            ));
            return false;
        }
        // Leave vendor; the engine re-stages from the tier envelope (eco -> 17/20 -> wait).
        self.set_mode(PlMode::Staging);
        self.eco_confirm_pending = true;
        self.eco_confirm_since = Some(now);
        true
    }

    /// One VR/die envelope step. `envelope` = the skin is untrusted, so the skin backstop is
    /// skipped and the VR/die envelope is the fail-safe.
    pub fn step<J: Journal>(&mut self, input: PlInput, journal: &mut J) -> PlStep {
        // TASKS r38 S1: vendor mode has no envelope; `vendor_step` runs the VR net instead.
        if self.mode == PlMode::VendorPerf {
            return PlStep::default();
        }
        let step_due = self
            .last_step
            .is_none_or(|last| input.now.saturating_since(last) >= input.step_interval);
        if !step_due {
            return PlStep::default();
        }
        let ceiling = self.effective_ceiling(input.intent, input.battery);
        let current = self.env_w.unwrap_or(ceiling);
        // TASKS r35 S1: an up step needs the 60 s rate AND a fan that has stopped moving; a
        // step right after a down step also needs the tighter room line.
        // Far from the room line the loop may climb faster (TASKS r35 S1): one watt per minute
        // is right near the line, but a deep cut would otherwise take 8+ minutes to recover.
        let far_from_line = input
            .vr
            .is_some_and(|v| v <= crate::VR_ROOM_C - 2 * crate::PL_ROOM_HYST_C);
        let up_interval = if far_from_line {
            crate::PL_UP_FAST_S
        } else {
            crate::PL_UP_INTERVAL_S
        };
        let rate_ok = self
            .last_up_at
            .is_none_or(|at| input.now.saturating_since(at) >= up_interval);
        let duty_stable = match (self.last_duty, input.duty) {
            (Some(prev), Some(now)) => now.abs_diff(prev) < crate::PL_DUTY_STABLE_PCT,
            // No duty yet (a released fan or the first step): nothing is ramping.
            (None, _) | (_, None) => true,
        };
        let hysteresis = self.last_dir == Some(StepDir::Down);
        // TASKS r37 S1: after a deep cut the fan can be moving for a long time (58-100 %), and
        // the old `duty_stable` gate then blocked every up step even with VR at 34-38 -- the
        // loop could never climb back. Far from the room line (VR <= 43) the fan's motion is
        // no longer evidence that the cap is not coolable, so it does not gate the up step;
        // the `pl_envelope_step` room branch still requires die <= DIE_ROOM_C.
        let allow_up = rate_ok && (duty_stable || far_from_line);
        // The executor's safe envelope floor (TASKS r122 T213: one name, not three `3`s).
        let after_vr = crate::pl_envelope_step(
            ceiling,
            current,
            input.vr,
            Some(input.t),
            crate::PL_FLOOR_W,
            allow_up,
            hysteresis,
        );
        // §12.1-4: the fan is the skin's actuator, so PL's skin role is a single hard backstop
        // at the line, not a controller. A rejected (untrusted) skin passes through.
        let pl_skin = if input.envelope { None } else { input.skin };
        let next = crate::pl_skin_backstop(after_vr, pl_skin, crate::PL_FLOOR_W);
        self.last_duty = input.duty;
        if next > current {
            self.last_dir = Some(StepDir::Up);
            self.last_up_at = Some(input.now);
        } else if next < current {
            self.last_dir = Some(StepDir::Down);
        }
        let mut moved = false;
        if next != current {
            let applied = self.applied_limits(next, input.battery);
            journal.event(&format!(
                "temp={}C vr={:?}C skin={pl_skin:?} pl env: {current}W -> {next}W \
                 (applied {applied})",
                input.t, input.vr
            ));
            moved = true;
        }
        self.env_w = Some(next);
        self.last_step = Some(input.now);
        PlStep { moved }
    }

    /// Send custom PL, honouring dry-run, and remember the **attempt** (not the success): the
    /// heartbeat bounds the request rate, so a permanently refusing executor cannot become a
    /// 5 s retry storm.
    pub fn reassert<H: HwClient, J: Journal>(
        &mut self,
        limits: PowerLimits,
        now: BootTime,
        hw: &mut H,
        journal: &mut J,
        dry_run: bool,
    ) -> bool {
        self.last_send = Some(now);
        if dry_run {
            return false;
        }
        let outcome = hw.set_power_limits(limits);
        for warning in &outcome.warnings {
            journal.warn(warning);
        }
        outcome.ok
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

    /// Records the EC writes; `status` is unused by the PL controller (it takes the VR reading
    /// as an input).
    #[derive(Default)]
    struct RecHw(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
    impl crate::port::HwClient for RecHw {
        fn status(&self) -> Option<crate::observe::StatusView> {
            None
        }
        fn apply_profile(&self, _curve: crate::Curve) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn set_power_limits(&self, limits: crate::PowerLimits) -> crate::ApplyOutcome {
            self.0
                .lock()
                .unwrap()
                .push(format!("pl {}/{}", limits.pl1(), limits.pl2()));
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn clear_power_limits(&self, curve: Option<crate::Curve>) -> crate::ApplyOutcome {
            self.0.lock().unwrap().push(match curve {
                Some(_) => "clear cool".to_owned(),
                None => "clear".to_owned(),
            });
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn set_fan_speed(&self, pct: u8) -> crate::ApplyOutcome {
            self.0.lock().unwrap().push(format!("fan {pct}"));
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn enter_vendor_perf(&self) -> crate::ApplyOutcome {
            self.0.lock().unwrap().push("vendor".to_owned());
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
    }

    /// TASKS r39.1 S1: the staging gate needs the fan in position -- 90 % for five consecutive
    /// ticks AND VR <= 48. The r39 shortcut (VR<=46 + 80 %) let 0xFF in at 80 % and VR rose
    /// to 57, so it is gone.
    #[test]
    fn the_staging_gate_waits_for_the_fan() {
        let mut pl = PlController::new(None);
        assert!(!pl.note_staging(85, Some(46)), "85 % is not in position");
        for _ in 0..6 {
            assert!(!pl.note_staging(89, Some(46)), "89 % never counts");
        }
        // High duty but a warm VR: not ready (the r39 failure mode).
        for _ in 0..6 {
            assert!(!pl.note_staging(95, Some(50)), "VR 50 is not <= 48");
        }
        for tick in 0..4 {
            assert!(
                !pl.note_staging(95, Some(46)),
                "four ticks at 95 %/VR 46 are not five ({tick})"
            );
        }
        assert!(
            pl.note_staging(95, Some(46)),
            "five ticks at 95 % and VR <= 48 -> ready"
        );
    }

    /// TASKS r39.1: vendor mode writes no envelope; any hard line (VR 55 / die 92 / skin 43)
    /// TRIPS to eco (`ClearPowerLimits(Some(Cool))`), and the cut is confirmed by the MEASURED
    /// power, not by the Ack.
    #[test]
    fn the_vendor_fallback_is_a_real_eco_cut_confirmed_by_power() {
        let hw = RecHw::default();
        let log = hw.0.clone();
        let mut journal = TestJournal;
        let mut pl = PlController::new(None);
        pl.set_mode(PlMode::VendorPerf);
        assert!(pl.limits(true, Spp::Performance, false).is_none());

        // No envelope writes at all while vendor.
        pl.step(
            PlInput {
                t: 50,
                vr: Some(48),
                skin: Some(30),
                duty: Some(80),
                envelope: false,
                intent: Spp::Performance,
                battery: false,
                step_interval: 20,
                now: BootTime(100),
            },
            &mut journal,
        );
        assert!(
            log.lock().unwrap().is_empty(),
            "vendor must not write the envelope"
        );

        // VR 55 on the FIRST sample -> eco cut (clear with the cool curve), and leave vendor.
        let mut hw = RecHw(log.clone());
        let sample = |vr: Option<i32>, at: u64, watts: f64| VendorSample {
            vr,
            die: 70,
            skin: Some(30),
            power_w: Some(watts),
            vr_fallback_c: 55,
            now: BootTime(at),
        };
        assert!(pl.vendor_step(sample(Some(55), 120, 27.9), &mut hw, &mut journal, false));
        assert_eq!(*log.lock().unwrap(), vec!["clear cool".to_owned()]);
        assert_eq!(
            pl.mode(),
            PlMode::Staging,
            "the engine re-stages after a trip"
        );
        assert!(pl.eco_confirm_pending());

        // The confirmation window: no verdict before 10 s, then the measured power decides.
        let mut hw = RecHw(log.clone());
        pl.vendor_step(sample(Some(48), 125, 27.9), &mut hw, &mut journal, false);
        assert!(pl.eco_confirm_pending(), "5 s < the 10 s window");
        pl.vendor_step(sample(Some(48), 131, 9.8), &mut hw, &mut journal, false);
        assert!(!pl.eco_confirm_pending());

        // A cut that does NOT cut (Ack ok, power still 27 W) is an error and re-takes the fan.
        let mut pl = PlController::new(None);
        pl.set_mode(PlMode::VendorPerf);
        let mut hw = RecHw(log.clone());
        pl.vendor_step(sample(Some(56), 200, 27.0), &mut hw, &mut journal, false);
        let mut hw = RecHw(log.clone());
        pl.vendor_step(sample(Some(48), 215, 27.0), &mut hw, &mut journal, false);
        assert!(
            log.lock().unwrap().iter().any(|entry| entry == "fan 100"),
            "a failed cut must re-take the fan at 100 %: {:?}",
            log.lock().unwrap()
        );
    }

    /// Counts what the audit trail would show: `(warn, fatal)`.
    #[derive(Clone, Default)]
    struct CountingJournal(std::sync::Arc<std::sync::Mutex<(usize, usize)>>);

    impl crate::port::Journal for CountingJournal {
        fn event(&self, _msg: &str) {}
        fn warn(&self, _msg: &str) {
            if let Ok(mut counts) = self.0.lock() {
                counts.0 += 1;
            }
        }
        fn fatal(&self, _msg: &str) {
            if let Ok(mut counts) = self.0.lock() {
                counts.1 += 1;
            }
        }
    }

    /// A refusing executor: every `clear_power_limits` is counted and REJECTED.
    struct FailClearHw(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl crate::port::HwClient for FailClearHw {
        fn status(&self) -> Option<crate::observe::StatusView> {
            None
        }
        fn apply_profile(&self, _curve: crate::Curve) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn set_power_limits(&self, _limits: crate::PowerLimits) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn clear_power_limits(&self, _curve: Option<crate::Curve>) -> crate::ApplyOutcome {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::ApplyOutcome {
                ok: false,
                warnings: Vec::new(),
            }
        }
        fn set_fan_speed(&self, _pct: u8) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn enter_vendor_perf(&self) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
    }

    /// An executor whose fan re-take always fails; counts the attempts.
    #[derive(Default)]
    struct FailFanHw(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl crate::port::HwClient for FailFanHw {
        fn status(&self) -> Option<crate::observe::StatusView> {
            None
        }
        fn apply_profile(&self, _curve: crate::Curve) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn set_power_limits(&self, _limits: crate::PowerLimits) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn clear_power_limits(&self, _curve: Option<crate::Curve>) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
        fn set_fan_speed(&self, _pct: u8) -> crate::ApplyOutcome {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::ApplyOutcome {
                ok: false,
                warnings: vec!["fan write refused (test)".to_owned()],
            }
        }
        fn enter_vendor_perf(&self) -> crate::ApplyOutcome {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        }
    }

    /// TASKS r114 T172: the vendor escape's LAST safety write (re-take the fan at 100 %) may
    /// fail. That must leave a `warn` in the journal, not vanish through `let _ =`.
    #[test]
    fn a_failed_vendor_fan_retake_is_reported() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut hw = FailFanHw(std::sync::Arc::clone(&attempts));
        let mut journal = CountingJournal::default();
        let mut pl = PlController::new(None);
        pl.set_mode(PlMode::VendorPerf);
        let sample = |at: u64, watts: f64| VendorSample {
            vr: Some(56),
            die: 70,
            skin: Some(30),
            power_w: Some(watts),
            vr_fallback_c: 55,
            now: BootTime(at),
        };
        // Trip into vendor, then confirm 15 s later that the cut did NOT cut the power.
        assert!(pl.vendor_step(sample(100, 27.0), &mut hw, &mut journal, false));
        pl.vendor_step(sample(115, 27.0), &mut hw, &mut journal, false);
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the fan re-take must still be attempted"
        );
        assert!(
            journal.0.lock().unwrap().0 >= 1,
            "a failed re-take must be warned about"
        );
    }

    /// TASKS r41 S2: a REFUSED eco cut must not be re-attempted every tick. 12 ticks of 5 s are
    /// ONE attempt; the next one comes on the 60 s bound. The failure is a `warn` per attempt,
    /// never a `fatal` (the retry is the remedy, not a stopped loop), and the mode stays vendor
    /// so the trip still protects the next tick after the bound.
    #[test]
    fn a_refused_vendor_cut_retries_on_the_bound_not_every_tick() {
        let clears = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut hw = FailClearHw(std::sync::Arc::clone(&clears));
        let mut journal = CountingJournal::default();
        let mut pl = PlController::new(None);
        pl.set_mode(PlMode::VendorPerf);
        let sample = |at: u64| VendorSample {
            vr: Some(56),
            die: 70,
            skin: Some(30),
            power_w: Some(27.0),
            vr_fallback_c: 55,
            now: BootTime(at),
        };

        for tick in 0..12u64 {
            pl.vendor_step(sample(100 + tick * 5), &mut hw, &mut journal, false);
        }
        assert_eq!(
            clears.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "twelve 5 s ticks are one attempt"
        );
        assert_eq!(pl.mode(), PlMode::VendorPerf, "a refusal keeps vendor");

        // The bound is measured from the ATTEMPT (t=100), so t=160 is the second try.
        pl.vendor_step(sample(160), &mut hw, &mut journal, false);
        assert_eq!(
            clears.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one retry after 60 s"
        );

        let counts = journal.0.lock().unwrap();
        assert_eq!(counts.0, 2, "one warn per attempt");
        assert_eq!(counts.1, 0, "a bounded retry is not a fatal");
    }
}
