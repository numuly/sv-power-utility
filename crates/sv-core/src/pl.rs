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

    /// One VR/die envelope step. `envelope` = the skin is untrusted, so the skin backstop is
    /// skipped and the VR/die envelope is the fail-safe.
    pub fn step<J: Journal>(&mut self, input: PlInput, journal: &mut J) -> PlStep {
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
        // 3 W is the executor's safe envelope floor.
        let after_vr = crate::pl_envelope_step(
            ceiling,
            current,
            input.vr,
            Some(input.t),
            3,
            allow_up,
            hysteresis,
        );
        // §12.1-4: the fan is the skin's actuator, so PL's skin role is a single hard backstop
        // at the line, not a controller. A rejected (untrusted) skin passes through.
        let pl_skin = if input.envelope { None } else { input.skin };
        let next = crate::pl_skin_backstop(after_vr, pl_skin, 3);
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
    ) {
        self.last_send = Some(now);
        if dry_run {
            return;
        }
        let outcome = hw.set_power_limits(limits);
        for warning in &outcome.warnings {
            journal.warn(warning);
        }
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

    #[test]
    fn a_tier_change_clamps_a_downgrade_and_jumps_an_upgrade() {
        let now = BootTime(100);
        let mut pl = PlController::new(None);
        // Establish the envelope at performance's ceiling (20 W) and jump down to balanced.
        assert!(pl.apply_tier(20, now));
        let input = || PlInput {
            t: 40,
            vr: Some(45),
            skin: Some(30),
            duty: Some(20),
            envelope: false,
            intent: Spp::Performance,
            battery: false,
            step_interval: 0,
            now,
        };
        // The first step seeds `env_w` from the ceiling (TASKS r35 S2: performance is 17/20).
        pl.step(input(), &mut TestJournal);
        assert_eq!(pl.limits(true, Spp::Performance, false).unwrap().pl1(), 17);
        assert_eq!(pl.limits(true, Spp::Performance, false).unwrap().pl2(), 20);
        // Downgrade: the same-tick clamp leaves no 20 W tail (balanced is 17/17 now).
        assert!(pl.apply_tier(17, now));
        assert_eq!(pl.limits(true, Spp::Balanced, false).unwrap().pl1(), 17);
        assert_eq!(pl.limits(true, Spp::Balanced, false).unwrap().pl2(), 17);
        // Upgrade: jump straight to the new ceiling (the chosen policy).
        assert!(pl.apply_tier(20, now));
        assert_eq!(pl.limits(true, Spp::Performance, false).unwrap().pl2(), 20);
        // No change: no re-assert.
        assert!(!pl.apply_tier(20, now));
    }

    /// TASKS r37 S1: a deep cut (the fan is still moving 58<->100 %) must not lock the loop at
    /// the floor while VR is far from the room line; near the line the duty gate still applies.
    #[test]
    fn a_deep_cut_recovers_while_the_fan_moves_but_vr_is_far_from_the_line() {
        let now = BootTime(100);
        let mut pl = PlController::new(None);
        assert!(pl.apply_tier(20, now));
        let step = |vr: Option<i32>, die: i32, duty: u8, at: u64| PlInput {
            t: die,
            vr,
            skin: Some(30),
            duty: Some(duty),
            envelope: false,
            intent: Spp::Performance,
            battery: false,
            step_interval: 0,
            now: BootTime(at),
        };
        // Seed at the ceiling, then the hard reflex cuts -3 W (VR 52). Compare the LOOP's
        // value (`env_w`): the applied `pl1` is additionally capped by the continuous ceiling,
        // which is 17 in production and 20 only in the temporary P20 build.
        pl.step(step(Some(45), 80, 40, 100), &mut TestJournal);
        pl.step(step(Some(52), 80, 60, 120), &mut TestJournal);
        assert_eq!(pl.env_w, Some(17));

        // Recovery: VR 40 (far from the line) with the fan swinging 58 -> 100 -> 58.
        let mut envs = Vec::new();
        for (i, duty) in [58u8, 100, 58, 100].into_iter().enumerate() {
            pl.step(
                step(Some(40), 80, duty, 140 + 20 * i as u64),
                &mut TestJournal,
            );
            envs.push(pl.env_w.unwrap_or(0));
        }
        assert!(
            envs.windows(2).all(|w| w[1] >= w[0]) && envs.last().is_some_and(|w| *w > 17),
            "a deep cut must recover while VR is far from the line: {envs:?}"
        );

        // Near the line (49 C) the unstable fan still blocks the up step.
        let mut pl = PlController::new(None);
        assert!(pl.apply_tier(20, now));
        pl.step(step(Some(45), 80, 40, 100), &mut TestJournal);
        pl.step(step(Some(52), 80, 60, 120), &mut TestJournal);
        let before = pl.env_w.unwrap_or(0);
        for (i, duty) in [58u8, 100, 58].into_iter().enumerate() {
            pl.step(
                step(Some(49), 80, duty, 140 + 20 * i as u64),
                &mut TestJournal,
            );
        }
        assert_eq!(
            pl.env_w.unwrap_or(0),
            before,
            "near the line the duty-stability gate must still hold the cap"
        );
    }

    /// Round 33.1 S1: a downgrade CLAMPS, it must not raise an envelope the VR loop already
    /// pulled below the new ceiling. The old code did `env_w = ceiling` unconditionally, so a
    /// performance tier at 12 W (VR pressure) handed 3 W back when it switched to balanced.
    #[test]
    fn a_downgrade_never_raises_a_vr_suppressed_envelope() {
        let now = BootTime(100);
        let mut pl = PlController::new(None);
        assert!(pl.apply_tier(20, now));
        // Pull the envelope to 12 W through the VR pressure rule (8 x -1 W).
        for step in 0..8 {
            let input = PlInput {
                t: 50,
                vr: Some(51),
                skin: Some(30),
                duty: Some(20),
                envelope: false,
                intent: Spp::Performance,
                battery: false,
                step_interval: 0,
                now: BootTime(100 + step),
            };
            pl.step(input, &mut TestJournal);
        }
        let before = pl.limits(true, Spp::Performance, false).unwrap();
        assert_eq!(
            (before.pl1(), before.pl2()),
            (12, 12),
            "precondition: env 12"
        );

        // performance -> balanced: min(12, 15) = 12. The old code raised it to 15.
        assert!(pl.apply_tier(15, now));
        let clamped = pl.limits(true, Spp::Balanced, false).unwrap();
        assert_eq!(
            (clamped.pl1(), clamped.pl2()),
            (12, 12),
            "a downgrade must never hand power back"
        );

        // balanced -> performance: an upgrade jumps to the new ceiling (the chosen policy).
        assert!(pl.apply_tier(20, now));
        assert_eq!(pl.limits(true, Spp::Performance, false).unwrap().pl2(), 20);

        // The battery cap lifting 10 -> 15 is an upgrade: jump, do not clamp to 10.
        assert!(pl.apply_tier(10, now));
        assert_eq!(pl.limits(true, Spp::PowerSaver, true).unwrap().pl1(), 10);
        assert!(pl.apply_tier(15, now));
        assert_eq!(pl.limits(true, Spp::Balanced, false).unwrap().pl1(), 15);
    }
}
