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
}

impl PlController {
    #[must_use]
    pub fn new(current: Option<PowerLimits>) -> Self {
        Self {
            current,
            env_w: None,
            last_send: None,
            last_step: None,
        }
    }

    #[must_use]
    pub fn env_w(&self) -> Option<u8> {
        self.env_w
    }

    #[must_use]
    pub fn last_send(&self) -> Option<BootTime> {
        self.last_send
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
    #[must_use]
    pub fn applied_limits(&self, w: u8, battery: bool) -> PowerLimits {
        crate::applied_pl_limits(w, battery)
    }

    /// The PL ceiling the loop may actually command this tick: the tier envelope, capped by the
    /// battery when on battery (§10①).
    #[must_use]
    pub fn effective_ceiling(&self, intent: Spp, battery: bool) -> u8 {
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
        // 3 W is the executor's safe envelope floor.
        let after_vr = crate::pl_envelope_step(ceiling, current, input.vr, Some(input.t), 3);
        // §12.1-4: the fan is the skin's actuator, so PL's skin role is a single hard backstop
        // at the line, not a controller. A rejected (untrusted) skin passes through.
        let pl_skin = if input.envelope { None } else { input.skin };
        let next = crate::pl_skin_backstop(after_vr, pl_skin, 3);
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
