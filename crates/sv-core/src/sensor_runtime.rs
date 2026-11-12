//! The remaining loop state (round 30 S6): sensors, the `mode=system` hand-back and the plain
//! loop bookkeeping.
//!
//! State only: the EC writes still belong to the orchestrator (it owns the ports), so the
//! sensor-loss and hand-back sequences keep their exact order and journal lines.

use crate::port::Journal;
use crate::{BootTime, FanSource, SkinSample, SkinTrust};

/// Plain per-tick loop state.
#[derive(Clone, Debug, Default)]
pub struct LoopState {
    /// When the loop last evaluated (`None` = not yet).
    pub last_tick: Option<BootTime>,
    /// The executor was unreachable last tick (the "unreachable" line is journalled once).
    pub daemon_down: bool,
    /// The AC state read ONCE per tick, shared by the PL envelope, the battery cap and the
    /// effective-tier journal.
    pub battery_now: Option<bool>,
    /// A resume/reconnect forces one re-assert; cleared when a curve write lands.
    pub pending_resume: bool,
}

/// What the skin-trust vote did this tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustOutcome {
    pub trusted: bool,
    /// TASKS r40 S1: a power step / fan re-acquire restarted the settle window this tick.
    pub load_edge: bool,
    /// The trust state changed (the caller journals restored/lost).
    pub changed: bool,
    /// Why it was lost (empty when trusted).
    pub reason: String,
}

/// A power rise between two ticks that counts as a LOAD EDGE, in watts (TASKS r40 S1).
pub const LOAD_EDGE_STEP_W: f64 = 5.0;

/// The skin-trust vote plus the sensor-loss fail-safe state.
#[derive(Clone, Debug, Default)]
pub struct SensorRuntime {
    trust: SkinTrust,
    /// TASKS r40 S1: the previous tick's power and fan duty, for the load-edge detector.
    last_power: Option<f64>,
    last_duty: Option<f64>,
    /// The temperature sensor is absent (the loss edge has been handled).
    down: bool,
    /// The sensor-loss fail-safe (cool curve + PL release) landed.
    pub cool_ok: bool,
    last_cool: Option<BootTime>,
}

impl SensorRuntime {
    /// Feed one tick to the trust vote.
    pub fn observe(&mut self, sample: &SkinSample, now: BootTime) -> TrustOutcome {
        // TASKS r40 S1: a load edge is a TRANSIENT, not a sensor fault. The die rises in
        // seconds while the skin lags (tau ~137 s), so the steady-state die envelope vote
        // rejects the skin (measured at 28 W + turbo: die 94, skin 27 -> "skin below the die
        // envelope"). Re-open the settle window on the edge; the thresholds are untouched.
        // A step in EITHER direction: the drop out of vendor (28 -> 10 W) is the same class
        // of transient -- the power crosses back into the fits' domain while the die/power
        // lags still carry the load's heat (measured: one trust loss 15 s after the exit).
        let step = match (self.last_power, sample.power_w) {
            (Some(prev), Some(now_w)) => (now_w - prev).abs() > LOAD_EDGE_STEP_W,
            _ => false,
        };
        let reacquired = matches!(
            (self.last_duty, sample.fan_duty_pct),
            (Some(prev), Some(now_duty)) if prev <= 0.0 && now_duty > 0.0
        );
        let load_edge = (step || reacquired) && !self.trust.in_settle(now);
        if load_edge {
            self.trust.note_gap(now);
        }
        self.last_power = sample.power_w;
        self.last_duty = sample.fan_duty_pct;
        let was = self.trust.trusted();
        let trusted = self.trust.step(sample, now);
        TrustOutcome {
            trusted,
            load_edge,
            changed: trusted != was,
            reason: self.trust.reason().to_owned(),
        }
    }

    /// Whether the temperature sensor is currently absent (round 31 S3: the only reader is
    /// the loop's recovery edge; the field itself stays private).
    #[must_use]
    pub fn is_down(&self) -> bool {
        self.down
    }

    #[must_use]
    pub fn untrusted_for(&self, now: BootTime) -> Option<u64> {
        self.trust.untrusted_for(now)
    }

    /// A resume/reconnect: restart the settle window so the transient is not a sensor fault.
    pub fn note_gap(&mut self, now: BootTime) {
        self.trust.note_gap(now);
    }

    /// The sensor went away: returns true on the edge (the caller journals once).
    pub fn on_loss_edge(&mut self) -> bool {
        if self.down {
            return false;
        }
        self.down = true;
        true
    }

    /// The sensor came back: re-run the self-check and force a release/reconcile.
    pub fn on_recovered(&mut self) {
        self.down = false;
        self.cool_ok = false;
    }

    /// Whether the fail-safe should be attempted this tick (the loss edge, then the cool
    /// heartbeat). `first` is the edge the caller just observed.
    #[must_use]
    pub fn loss_due(&self, first: bool, now: BootTime, reassert_cool: u64) -> bool {
        if self.cool_ok {
            return false;
        }
        first
            || self
                .last_cool
                .is_none_or(|last| now.saturating_since(last) >= reassert_cool)
    }

    pub fn note_loss_attempt(&mut self, now: BootTime) {
        self.last_cool = Some(now);
    }

    pub fn on_loss_ok(&mut self) {
        self.cool_ok = true;
    }

    pub fn on_loss_failed(&mut self) {
        self.cool_ok = false;
    }
}

/// The `mode=system` hand-back state (TASKS A/S1).
///
/// **Two different facts, deliberately not merged (round 31 S6):**
/// * `fan_released`/`pl_released` say "this explicit hand-back sequence was CONFIRMED";
/// * `FanController.duty`/`release_pending` say "the last duty we confirmed, and whether a
///   release is still owed"; `PlController` says "the cap we currently want".
///
/// They move together on a successful hand-back but answer different questions (a manual
/// marker, a refused half, a reconnect and a dry run all separate them). Merging them into one
/// boolean would make the retry logic read a state it did not write.
#[derive(Clone, Debug, Default)]
pub struct HandbackState {
    /// `system` mode has released everything and is dormant (no writes).
    pub dormant: bool,
    /// The fan release landed (a refusal is retried on the cool heartbeat).
    pub fan_released: bool,
    /// The PL clear landed.
    pub pl_released: bool,
    last_attempt: Option<BootTime>,
}

impl HandbackState {
    /// Whether an unconfirmed half remains.
    #[must_use]
    pub fn pending(&self) -> bool {
        !self.fan_released || !self.pl_released
    }

    pub fn enter(&mut self, now: BootTime) {
        self.dormant = true;
        self.last_attempt = Some(now);
    }

    /// Leave `system` mode (the caller re-arms the fan/curve state).
    pub fn resume(&mut self) {
        self.dormant = false;
    }

    /// Whether the retry is due (bounded by `reassert_cool`, never per tick).
    #[must_use]
    pub fn retry_due(&self, now: BootTime, reassert_cool: u64) -> bool {
        self.last_attempt
            .is_none_or(|last| now.saturating_since(last) >= reassert_cool)
    }

    pub fn note_attempt(&mut self, now: BootTime) {
        self.last_attempt = Some(now);
    }

    pub fn on_fan(&mut self, ok: bool) {
        self.fan_released = ok;
    }

    pub fn on_pl(&mut self, ok: bool) {
        self.pl_released = ok;
    }

    /// The two halves a retry should touch, given a live manual marker.
    ///
    /// A human who sets a speed while our release is pending OWNS the fan: releasing it would
    /// override them and leave the marker claiming a fan that no longer exists. The PL half is
    /// deferred too, because its sequence starts with `Fsl(0)`.
    #[must_use]
    pub fn retry_halves(&self, manual: bool, journal: &mut impl Journal) -> (bool, bool) {
        let fan = !self.fan_released && !manual;
        let pl = !self.pl_released && !manual;
        if manual && !self.pl_released {
            journal.event("mode=system: PL retry deferred while the manual fan owns the fan");
        }
        (fan, pl)
    }

    /// The published source after a hand-back: `manual` outranks both, then a confirmed fan
    /// release means the EC owns it, otherwise the truthful (pending) `released`.
    #[must_use]
    pub fn source(&self, manual: bool) -> FanSource {
        if manual {
            FanSource::Manual
        } else if self.fan_released {
            FanSource::Ec
        } else {
            FanSource::Released
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skin_trust::SkinSample;

    fn sample(skin: i32, die: i32, power: f64) -> SkinSample {
        SkinSample {
            skin1: Some(skin),
            skin2: Some(skin),
            die_c: Some(die),
            vr_c: Some(45),
            power_w: Some(power),
            fan_duty_pct: Some(50.0),
            fan_source: Some(crate::FanSource::Continuous),
            idle_released: false,
        }
    }

    /// TASKS r40 S1: a load edge (die jumps, skin lags, power steps) must NOT be judged by
    /// the steady-state die envelope -- the settle window restarts and the vote stays quiet.
    #[test]
    fn a_load_edge_does_not_trip_the_die_envelope_vote() {
        let mut rt = SensorRuntime::default();
        for i in 0..30u64 {
            rt.observe(&sample(30, 50, 17.0), BootTime(i * 5));
        }
        let out = rt.observe(&sample(30, 90, 28.0), BootTime(200));
        assert!(out.load_edge, "a 17 -> 28 W step is a load edge");
        assert!(out.trusted);
        for i in 0..6u64 {
            let out = rt.observe(&sample(30, 93, 28.0), BootTime(205 + i * 5));
            assert!(
                out.trusted,
                "the lagging skin after the edge is a transient, not a fault ({i})"
            );
        }
    }

    /// The same reading WITHOUT a load edge is still a fault: a steady low skin under a steady
    /// die must trip (the fix only moves the timing, not the thresholds).
    #[test]
    fn a_steady_low_skin_still_trips() {
        let mut rt = SensorRuntime::default();
        for i in 0..30u64 {
            rt.observe(&sample(30, 60, 17.0), BootTime(i * 5));
        }
        let mut trusted = true;
        for i in 0..6u64 {
            trusted = rt
                .observe(&sample(25, 60, 17.0), BootTime(200 + i * 5))
                .trusted;
        }
        assert!(!trusted, "a steady skin far below the envelope must trip");
    }

    /// A fan re-acquire (0 % -> positive) is the other edge shape the round names. TASKS r41
    /// S3: this is the PRODUCTION shape -- at idle the fan is `Released` with duty 0 (not
    /// `Continuous`), so the old source-keyed gate never saw the edge the settle restart
    /// exists for. The duty now arrives whenever the continuous fan is configured.
    #[test]
    fn a_fan_reacquire_restarts_the_settle() {
        let mut rt = SensorRuntime::default();
        let mut idle = sample(30, 45, 3.0);
        idle.fan_source = Some(crate::FanSource::Released);
        idle.fan_duty_pct = Some(0.0);
        for i in 0..30u64 {
            rt.observe(&idle, BootTime(i * 5));
        }
        let mut load = sample(30, 60, 12.0);
        load.fan_source = Some(crate::FanSource::Continuous);
        load.fan_duty_pct = Some(50.0);
        assert!(rt.observe(&load, BootTime(200)).load_edge);
    }
}
