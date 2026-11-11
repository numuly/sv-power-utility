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
    /// In [`PlMode::VendorPerf`]: a `15/15` fallback is in force because VR crossed 55.
    vendor_fallback: bool,
    /// Consecutive ticks the fan has been "in position" for the staging gate (r39 S1).
    staging_ready_ticks: u32,
    /// When VR first went <= 50 in the fallback (the 60 s restore timer).
    vr50_since: Option<BootTime>,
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
            vendor_fallback: false,
            staging_ready_ticks: 0,
            vr50_since: None,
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
        // TASKS r38 S1: in vendor mode the firmware's 0xFF is the cap -- except while the
        // 15/15 VR fallback is in force, which the heartbeat must keep re-asserting.
        if self.mode == PlMode::VendorPerf {
            return self.vendor_fallback.then(|| PowerLimits::clamped(15));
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

    /// Whether the 15/15 VR fallback is in force inside [`PlMode::VendorPerf`].
    #[must_use]
    pub fn vendor_fallback(&self) -> bool {
        self.vendor_fallback
    }

    /// Enter/leave a mode (the caller performs the EC sequence; this only resets state).
    pub fn set_mode(&mut self, mode: PlMode) {
        if self.mode != mode {
            self.mode = mode;
            self.vendor_fallback = false;
            self.staging_ready_ticks = 0;
            self.vr50_since = None;
            self.last_send = None;
        }
    }

    /// Whether the fan is "in position" to survive a 0xFF switch (TASKS r39 S1): duty >= 90 %
    /// for 5 consecutive ticks, or VR already <= 46 with duty >= 80 %. Waiting in `Staging`
    /// is what stops the load-edge VR spike (r38: 58.15 C with the fan still at 5-30 %).
    pub fn note_staging(&mut self, duty: u8, vr: Option<i32>) -> bool {
        let ready = duty >= 90 || (vr.is_some_and(|v| v <= 46) && duty >= 80);
        self.staging_ready_ticks = if ready {
            self.staging_ready_ticks.saturating_add(1)
        } else {
            0
        };
        // `duty >= 90` needs five ticks; the "VR already cool" case can go on the first.
        (duty >= 90 && self.staging_ready_ticks >= 5) || (vr.is_some_and(|v| v <= 46) && duty >= 80)
    }

    /// The vendor-mode safety net (TASKS r38 S1): VR >= 55 for three PL steps -> `15/15`;
    /// VR <= 50 for 60 s -> back to the firmware's 0xFF. No envelope, no heartbeat here.
    pub fn vendor_step<H: HwClient, J: Journal>(
        &mut self,
        vr: Option<i32>,
        now: BootTime,
        hw: &mut H,
        journal: &mut J,
        dry_run: bool,
    ) {
        if self.mode != PlMode::VendorPerf {
            return;
        }
        let vr = vr.unwrap_or(0);
        if self.vendor_fallback {
            if vr <= 50 {
                let since = *self.vr50_since.get_or_insert(now);
                if now.saturating_since(since) >= 60 {
                    if dry_run {
                        journal.event("[dry-run] would restore the firmware 0xFF policy");
                        return;
                    }
                    // The restore is the same two-step as the entry: CLEAR first, or the
                    // executor appends `desired_limits` to the apply sequence and the 0xFF is
                    // immediately overwritten with 15/15 (r38 S2 measured exactly that).
                    let cleared = hw.clear_power_limits(None);
                    for warning in &cleared.warnings {
                        journal.warn(warning);
                    }
                    if !cleared.ok {
                        journal.warn(
                            "vendor perf: clear before the 0xFF restore failed; staying at 15/15",
                        );
                        return;
                    }
                    let outcome = hw.enter_vendor_perf();
                    for warning in &outcome.warnings {
                        journal.warn(warning);
                    }
                    if outcome.ok {
                        journal.event("vendor perf: VR back to <= 50 C for 60 s; restored 0xFF");
                        self.vendor_fallback = false;
                        self.vr50_since = None;
                        self.staging_ready_ticks = 0;
                    }
                }
            } else {
                self.vr50_since = None;
            }
            return;
        }
        // TASKS r39 S1: the FIRST sample at/above 55 is the trigger (r38 lost ~15 s to a
        // three-tick streak while VR climbed to 58).
        if vr >= 55 {
            journal.warn(&format!(
                "vendor perf: VR {vr}C >= 55; falling back to 15/15 W"
            ));
            if !dry_run {
                let outcome = hw.set_power_limits(PowerLimits::clamped(15));
                for warning in &outcome.warnings {
                    journal.warn(warning);
                }
                if outcome.ok {
                    self.vendor_fallback = true;
                }
            }
        }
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
        fn clear_power_limits(&self, _curve: Option<crate::Curve>) -> crate::ApplyOutcome {
            self.0.lock().unwrap().push("clear".to_owned());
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

    /// TASKS r39 S1: the staging gate needs the fan in position -- 90 % for five consecutive
    /// ticks, or an already-cool VR (<= 46) with 80 % on the first.
    #[test]
    fn the_staging_gate_waits_for_the_fan() {
        let mut pl = PlController::new(None);
        assert!(!pl.note_staging(85, Some(50)), "85 % is not in position");
        for _ in 0..5 {
            assert!(!pl.note_staging(89, Some(50)), "89 % never counts");
        }
        for tick in 0..4 {
            assert!(
                !pl.note_staging(95, Some(50)),
                "four ticks at 95 % are not five ({tick})"
            );
        }
        assert!(pl.note_staging(95, Some(50)), "five ticks at 95 % -> ready");

        // The cool-VR shortcut: already <= 46 C with 80 % is ready on the first tick.
        let mut pl = PlController::new(None);
        assert!(pl.note_staging(80, Some(46)));
        let mut pl = PlController::new(None);
        assert!(!pl.note_staging(79, Some(46)), "below 80 % is not enough");
    }

    /// TASKS r38 S1: vendor mode writes no envelope, falls back at VR 55 (three steps) and
    /// restores 0xFF after 60 s at/below 50.
    #[test]
    fn vendor_mode_has_no_envelope_and_a_vr_fallback() {
        let hw = RecHw::default();
        let log = hw.0.clone();
        let mut pl = PlController::new(None);
        pl.set_mode(PlMode::VendorPerf);
        assert_eq!(pl.mode(), PlMode::VendorPerf);
        assert!(pl.limits(true, Spp::Performance, false).is_none());

        // No envelope writes at all while vendor.
        let mut journal = TestJournal;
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
            "vendor mode must not write the envelope"
        );

        // TASKS r39 S1: the FIRST sample at/above 55 is the trigger (no three-tick streak).
        let mut hw = RecHw(log.clone());
        pl.vendor_step(Some(55), BootTime(120), &mut hw, &mut journal, false);
        assert_eq!(*log.lock().unwrap(), vec!["pl 15/15".to_owned()]);
        assert!(pl.vendor_fallback());
        assert_eq!(
            pl.limits(true, Spp::Performance, false)
                .map(|l| (l.pl1(), l.pl2())),
            Some((15, 15)),
            "the fallback cap is what the heartbeat re-asserts"
        );

        // VR <= 50 for 60 s -> restore 0xFF through the client.
        for step in 0..4u64 {
            let mut hw = RecHw(log.clone());
            pl.vendor_step(
                Some(49),
                BootTime(200 + step * 20),
                &mut hw,
                &mut journal,
                false,
            );
        }
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["pl 15/15", "clear", "vendor"],
            "the restore must CLEAR first (else the apply carries the old cap), then apply 0xFF"
        );
        assert!(!pl.vendor_fallback());
        assert!(pl.limits(true, Spp::Performance, false).is_none());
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
