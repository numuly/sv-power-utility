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
    /// The previous tick's `CLOCK_MONOTONIC` seconds (`None` = the host has no monotonic
    /// clock, or this is the first tick). BOOTTIME advancing while this does not is a
    /// suspend shorter than `gap_reset` (r209 S1).
    pub last_monotonic: Option<u64>,
    /// The executor was unreachable last tick (the "unreachable" line is journalled once).
    pub daemon_down: bool,
    /// The AC state read ONCE per tick, shared by the PL envelope, the battery cap and the
    /// effective-tier journal.
    pub battery_now: Option<bool>,
    /// r187 S1: the previous tick's AC state, so a real `Some(true) <-> Some(false)` edge
    /// can write the manual-tier defaults exactly once. `None` (first read/unknown) is not an
    /// edge and resets the memory so the next known read is treated as a first read.
    pub battery_prev: Option<bool>,
    /// r188 S2: an AC edge whose policy write failed is kept here and retried on later ticks
    /// until it lands (a new edge overwrites it). `(intent_name, tier, turbo)` -- the intent
    /// name is captured so a user who picks a different manual tier during the failure is not
    /// clobbered by the stale retry (r199 A1).
    pub ac_edge_pending: Option<(String, String, String)>,
    /// Last time the pending-write failure was warned about (BOOTTIME seconds); a steady
    /// failure warns once, then at most every 60 s.
    pub ac_edge_warn_at: Option<u64>,
    /// TASKS r127 T219: the CPU-busy sample read ONCE per tick. The 0xFF rebuild gate needs a
    /// ONE-TICK delta: sampling it only when a build decision happens made the delta span the
    /// downtime and read 20 % on a fully loaded machine.
    pub busy_pct: Option<u8>,
    /// TASKS r154: how many cores were >50 % busy, and the core count. `None` = no sample.
    pub busy_cores: Option<u8>,
    pub ncpu: Option<u8>,
    /// A resume/reconnect forces one re-assert; cleared when a curve write lands.
    pub pending_resume: bool,
    /// TASKS r127 T219: the startup rebuild found the EC in 0xFF; the FIRST telemetry tick
    /// must gate it through staging when the machine is busy and the fan is still cold. One
    /// shot: cleared as soon as it has been evaluated.
    pub vendor_gate_due: bool,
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

/// The smallest power step that counts as a LOAD EDGE, in watts (TASKS r40 S1 / r41 S4).
///
/// The edge must also CROSS [`crate::skin_trust::SKIN_ENVELOPE_MAX_W`]: a 2 W step across 21 W (20 <-> 22)
/// is not a load transient, and the old "any |delta| > 5 W" rule let periodic 6 W jitter keep
/// re-opening the settle window and permanently silence the vote (r41 review). Both directions
/// count: the drop out of vendor (28 -> 10 W) is the same class of transient.
pub const LOAD_EDGE_STEP_W: f64 = 8.0;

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
        // TASKS r41 S4: an edge is a CROSSING of the fit's 21 W domain boundary with a real
        // step (>= 8 W). The old "any |delta| > 5 W" admitted two non-edges: 10 <-> 16 W
        // (inside the domain, 6 W of normal jitter) and 20 <-> 22 W (across it, but only 2 W).
        // Either one repeating kept the settle window permanently open, which is a silent
        // vote. A step in EITHER direction counts: the drop out of vendor (28 -> 10 W) is the
        // same class of transient -- the power crosses back into the fits' domain while the
        // die/power lags still carry the load's heat (measured: one trust loss 15 s after it).
        let step = match (self.last_power, sample.power_w) {
            (Some(prev), Some(now_w)) => {
                // `<=` on purpose: the vote's domain test skips only when `power > 21`, so
                // exactly 21 W is still IN the domain. Using `<` here would call 21 -> 10 W
                // "a crossing" and 21 -> 30 W "not one" -- the opposite of the domain.
                ((prev <= crate::skin_trust::SKIN_ENVELOPE_MAX_W)
                    != (now_w <= crate::skin_trust::SKIN_ENVELOPE_MAX_W))
                    && (now_w - prev).abs() >= LOAD_EDGE_STEP_W
            }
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

    /// `(eligible, skipped, judged)` for the die-envelope vote (TASKS r237 S1), forwarded from
    /// the trust state so the engine can publish the coverage record.
    #[must_use]
    pub fn die_vote_counts(&self) -> (u64, u64, u64) {
        self.trust.die_vote_counts()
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
            power_peak_w: None,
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

    /// TASKS r41 S4: an edge is a crossing of the 21 W domain boundary AND a real step. The
    /// two shapes the old rule admitted (inside-domain jitter, a 2 W step across the line) are
    /// no longer edges; the two real ones (17 -> 28, 28 -> 10) still are.
    #[test]
    fn only_a_real_step_across_the_power_domain_is_a_load_edge() {
        // The trust state opens with a 120 s settle window of its own, so every scenario warms
        // up first (the edge must be the ONLY reason to restart it).
        fn warm(power: f64, die: i32) -> SensorRuntime {
            let mut rt = SensorRuntime::default();
            for i in 0..30u64 {
                rt.observe(&sample(30, die, power), BootTime(i * 5));
            }
            rt
        }

        // 10 <-> 16 W: inside the fit's domain, 6 W of ordinary jitter.
        let mut rt = warm(16.0, 55);
        for (i, power) in [10.0, 16.0, 10.0, 16.0].into_iter().enumerate() {
            let out = rt.observe(&sample(30, 55, power), BootTime(200 + i as u64 * 5));
            assert!(!out.load_edge, "{power} W is not an edge ({i})");
        }

        // 20 <-> 22 W: crosses the boundary, but a 2 W step is not a load transient.
        let mut rt = warm(20.0, 55);
        for (i, power) in [22.0, 20.0, 22.0, 20.0].into_iter().enumerate() {
            let out = rt.observe(&sample(30, 55, power), BootTime(200 + i as u64 * 5));
            assert!(!out.load_edge, "{power} W is a 2 W step, not an edge ({i})");
        }

        // Up across the line: the load onset.
        let mut rt = warm(17.0, 55);
        assert!(rt.observe(&sample(30, 60, 28.0), BootTime(200)).load_edge);

        // Down across the line: leaving vendor.
        let mut rt = warm(28.0, 70);
        assert!(rt.observe(&sample(30, 68, 10.0), BootTime(200)).load_edge);

        // Exactly at the boundary is still in-domain (the vote skips only `> 21`): 21 -> 10 W
        // is NOT a crossing, and 21 -> 30 W is (9 W).
        let mut rt = warm(21.0, 55);
        assert!(!rt.observe(&sample(30, 60, 10.0), BootTime(200)).load_edge);
        let mut rt = warm(21.0, 55);
        assert!(rt.observe(&sample(30, 60, 30.0), BootTime(200)).load_edge);
    }

    /// TASKS r41 S4: the same 10 <-> 16 W scenario must NOT hide a real fault. A steady low
    /// skin under a hot die at 10 W is still the sensor fault the vote exists for.
    #[test]
    fn the_narrower_edge_rule_still_lets_a_real_sensor_fault_trip() {
        let mut rt = SensorRuntime::default();
        for i in 0..30u64 {
            let out = rt.observe(&sample(35, 60, 16.0), BootTime(i * 5));
            assert!(out.trusted, "the warm-up itself is a healthy reading ({i})");
        }
        let mut trusted = true;
        // TASKS r236: the die-envelope vote now requires a STEADY die (spread <= 12 C over one
        // skin time constant). Hold the hot die for longer than tau so this is the steady
        // fault the envelope describes, not a 60 -> 90 C burst.
        for i in 0..40u64 {
            let out = rt.observe(&sample(25, 90, 10.0), BootTime(200 + i * 5));
            assert!(
                !out.load_edge,
                "a 6 W drop inside the domain must not restart the settle"
            );
            trusted = out.trusted;
        }
        assert!(!trusted, "die 90 / skin 25 at 10 W must still trip");
    }

    /// TASKS r41 S4: one crossing re-opens the settle ONCE; the later edges inside the window
    /// are the same transient, not a new one.
    #[test]
    fn a_crossing_restarts_the_settle_only_once() {
        let mut rt = SensorRuntime::default();
        for i in 0..30u64 {
            rt.observe(&sample(30, 55, 17.0), BootTime(i * 5));
        }
        assert!(rt.observe(&sample(30, 60, 28.0), BootTime(200)).load_edge);
        // Both directions, still inside the settle window opened at t=200.
        for (i, power) in [10.0, 28.0, 10.0].into_iter().enumerate() {
            let out = rt.observe(&sample(30, 60, power), BootTime(205 + i as u64 * 5));
            assert!(
                !out.load_edge,
                "the settle window ignores edge {power} ({i})"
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
