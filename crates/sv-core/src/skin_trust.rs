//! Skin-trust voting and the die-based conservative surface envelope (SKIN-THERMAL §9.1).
//!
//! The EC skin sensors (SEN2/SEN3) and the kernel die (`coretemp`/`TCPU`) are two independent
//! failure domains. A skin reading that fails Open (`None`) is already handled (`fan_duty` ->
//! `duty_max`); the dangerous case is a *plausible but wrong* value -- stuck, frozen or drifted
//! low -- where the governor would happily sit in `quiet` while the palm is hot. This module
//! votes on the skin reading and, when it is not trustworthy, replaces it with a conservative
//! upper bound derived from `die` and the package power.
//!
//! Two industry lessons are baked into the vote (SKIN-THERMAL §9.4): a disagreement between two
//! channels does not say WHICH is wrong (so degradation, never arbitration), and a disagreement
//! is not by itself a fault (a transient or a thermal-coupling difference looks the same) -- so
//! judging is suppressed during a settle window and a failure must persist before it counts.
//!
//! Both envelope tables are measured, not guessed: `Delta = die - max(skin1,skin2)` from 391
//! on-disk `(power_w, die, skin)` points (`ec/scripts/die-skin-envelope.py`), 2 W bins, forced
//! monotone non-decreasing, linearly interpolated, held flat outside the sampled range.

use crate::model::BootTime;

/// Lower `Delta` envelope knots `(power_w, delta_c)`, monotone non-decreasing.
///
/// The L1 upper bound uses this side (`skin_hi = die - Delta + 2`): the smallest observed margin
/// is the no-airflow / worst side, so the surface estimate stays conservative.
const DELTA_LO: [(f64, f64); 9] = [
    (3.0, 8.1),
    (5.0, 8.1),
    (7.0, 8.1),
    (9.0, 9.4),
    (11.0, 13.6),
    (15.0, 22.4),
    (17.0, 22.4),
    (19.0, 25.5),
    (21.0, 27.4),
];

/// Upper `Delta` envelope knots `(power_w, delta_c)`, monotone non-decreasing; the validation
/// lower bound uses this side (`skin_lo = die - Delta`).
const DELTA_HI: [(f64, f64); 9] = [
    (3.0, 11.6),
    (5.0, 14.1),
    (7.0, 18.5),
    (9.0, 23.4),
    (11.0, 23.6),
    (15.0, 23.6),
    (17.0, 26.8),
    (19.0, 26.8),
    (21.0, 27.4),
];

/// The margin added to the L1 upper bound, in °C (SKIN-THERMAL §9.1(b), user-confirmed).
pub const SKIN_HI_MARGIN_C: i32 = 2;

/// `skin ~= VR_A + VR_B * vr`, fitted 2026-10-10 on the steady-state soak points (n=338,
/// r=0.97; residual spread -2.8..+4.3 °C).
const VR_A: f64 = -13.22;
const VR_B: f64 = 1.117;
/// Tolerance for the VR cross-check in °C. The check is **one-sided**: only a skin reading
/// BELOW the VR-implied value is suspicious (a stuck-low sensor). A skin reading above it is
/// the safe direction (more cooling), and splitting the difference there cost a false trip on
/// 2026-10-10 (idle residual ~+5 C, right on a two-sided threshold).
pub const VR_TOL_C: i32 = 6;

/// Plausible skin range in °C (SKIN-THERMAL §9.1(a)-1).
pub const SKIN_RANGE_C: (i32, i32) = (5, 80);
/// The pair (skin1 vs skin2) divergence in °C that starts costing votes.
///
/// Kept as a *detector* even though the two sit on the same surface (SKIN-THERMAL §9.5-B note):
/// `max(skin1,skin2)` is blind to a single sensor stuck LOW -- the other one hides it -- and the
/// die envelope can miss a stuck value that is still inside the envelope.
pub const SKIN_PAIR_GAP_C: i32 = 4;
/// Seconds after start or a resume during which no vote is taken (a transient looks like a
/// fault; SKIN-THERMAL §9.4-3).
pub const SKIN_SETTLE_S: u64 = 120;
/// Consecutive failing ticks before trust is actually lost (debounce; §9.4-3).
pub const SKIN_DEBOUNCE_TICKS: u32 = 3;
/// Seconds of all-votes-passing before trust is restored (SKIN-THERMAL §9.1(a) recovery).
pub const SKIN_RECOVER_S: u64 = 300;
/// Seconds a changed die with an unmoving skin counts as "frozen".
pub const SKIN_FREEZE_S: u64 = 300;
/// How far the die must move for an unmoving skin to count as "the sensor is blind".
///
/// At idle the die wanders a couple of degrees while the skin legitimately holds constant
/// (the EC reports in 0.5 C steps), so a small delta fires on a healthy machine -- observed
/// 2026-10-10, 18 minutes into a smoke run with the old 2 C delta.
pub const SKIN_FREEZE_DIE_DELTA_C: i32 = 10;

fn interp(table: &[(f64, f64)], p: f64) -> f64 {
    let first = table[0];
    let last = table[table.len() - 1];
    if p <= first.0 {
        return first.1;
    }
    if p >= last.0 {
        return last.1;
    }
    for pair in table.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        if p >= x0 && p <= x1 {
            let t = (p - x0) / (x1 - x0);
            return y0 + t * (y1 - y0);
        }
    }
    last.1
}

/// The lower `Delta` envelope at `p_w` watts.
#[must_use]
pub fn delta_lo_c(p_w: f64) -> f64 {
    interp(&DELTA_LO, p_w)
}

/// The upper `Delta` envelope at `p_w` watts.
#[must_use]
pub fn delta_hi_c(p_w: f64) -> f64 {
    interp(&DELTA_HI, p_w)
}

/// The conservative surface estimate used by L1 when the skin cannot be trusted.
///
/// A missing power reading falls back to the lowest sampled power, whose `Delta` is the
/// smallest -- i.e. the most conservative (highest) surface estimate.
#[must_use]
pub fn skin_hi_c(die_c: i32, power_w: Option<f64>) -> i32 {
    let p = power_w.unwrap_or(DELTA_LO[0].0);
    (f64::from(die_c) - delta_lo_c(p) + f64::from(SKIN_HI_MARGIN_C)).round() as i32
}

/// The lowest surface reading still consistent with `die`; below it the skin vote fails.
#[must_use]
pub fn skin_lo_c(die_c: i32, power_w: Option<f64>) -> i32 {
    let p = power_w.unwrap_or(DELTA_HI[0].0);
    (f64::from(die_c) - delta_hi_c(p)).round() as i32
}

/// One tick's inputs for the trust vote.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkinSample {
    /// First skin sensor (SEN2), if readable.
    pub skin1: Option<i32>,
    /// Second skin sensor (SEN3), if readable.
    pub skin2: Option<i32>,
    /// Package temperature from the kernel, if readable.
    pub die_c: Option<i32>,
    /// EC VR (SEN4), if readable.
    pub vr_c: Option<i32>,
    /// Package power in watts from the executor's RAPL sampling, if available.
    pub power_w: Option<f64>,
}

impl SkinSample {
    /// The hottest skin reading, or `None` when neither sensor answered.
    #[must_use]
    pub fn skin_max(&self) -> Option<i32> {
        match (self.skin1, self.skin2) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

/// The trust state machine: gates on a settle window, debounces a failure, and requires a
/// sustained all-pass before it hands control back to L0.
#[derive(Clone, Copy, Debug)]
pub struct SkinTrust {
    trusted: bool,
    bad_streak: u32,
    settle_since: Option<BootTime>,
    last_skin: Option<i32>,
    last_die: Option<i32>,
    move_since: Option<BootTime>,
    all_ok_since: Option<BootTime>,
    reason: &'static str,
}

impl Default for SkinTrust {
    fn default() -> Self {
        Self::new()
    }
}

impl SkinTrust {
    /// A fresh trust state: trusted, so a healthy machine starts on the normal skin path.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            trusted: true,
            bad_streak: 0,
            settle_since: None,
            last_skin: None,
            last_die: None,
            move_since: None,
            all_ok_since: None,
            reason: "",
        }
    }

    /// Whether the skin reading may be used as the L0 constraint this tick.
    #[must_use]
    pub const fn trusted(&self) -> bool {
        self.trusted
    }

    /// Why trust was last lost (a stable phrase, for the journal).
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        self.reason
    }

    /// Restart the settle window: a resume moves every sensor at once, which must not be judged.
    pub fn note_gap(&mut self, now: BootTime) {
        self.settle_since = Some(now);
        self.bad_streak = 0;
        self.last_skin = None;
        self.last_die = None;
        self.move_since = None;
    }

    fn vote(&self, s: &SkinSample, now: BootTime) -> Option<&'static str> {
        let skin = s.skin_max();
        match skin {
            None => return Some("skin unreadable"),
            Some(v) if v < SKIN_RANGE_C.0 || v > SKIN_RANGE_C.1 => {
                return Some("skin out of range")
            }
            Some(_) => {}
        }
        let v = skin?;

        if let (Some(die), Some(pw)) = (s.die_c, s.power_w) {
            if v < skin_lo_c(die, Some(pw)) {
                return Some("skin below the die envelope");
            }
        }

        if let (Some(a), Some(b)) = (s.skin1, s.skin2) {
            if (a - b).abs() > SKIN_PAIR_GAP_C {
                return Some("skin pair diverged");
            }
        }

        if let Some(vr) = s.vr_c {
            let expect = VR_A + VR_B * f64::from(vr);
            if f64::from(v) < expect - f64::from(VR_TOL_C) {
                return Some("skin below the VR envelope");
            }
        }

        if s.die_c.is_some()
            && self.last_skin == Some(v)
            && self.last_die.is_some_and(|d0| {
                s.die_c
                    .is_some_and(|d| (d - d0).abs() >= SKIN_FREEZE_DIE_DELTA_C)
            })
            && self
                .move_since
                .is_some_and(|s0| now.saturating_since(s0) >= SKIN_FREEZE_S)
        {
            return Some("skin frozen while die moved");
        }
        None
    }

    /// Vote on one sample and return the new trust state.
    pub fn step(&mut self, s: &SkinSample, now: BootTime) -> bool {
        let settle_since = *self.settle_since.get_or_insert(now);
        if now.saturating_since(settle_since) < SKIN_SETTLE_S {
            self.bad_streak = 0;
            self.all_ok_since = None;
            return self.trusted;
        }

        let failed = self.vote(s, now);

        if let Some(v) = s.skin_max() {
            if self.last_skin != Some(v) {
                self.last_skin = Some(v);
                self.move_since = Some(now);
                self.last_die = s.die_c;
            }
        }

        match failed {
            Some(why) => {
                self.bad_streak = self.bad_streak.saturating_add(1);
                self.all_ok_since = None;
                if self.bad_streak >= SKIN_DEBOUNCE_TICKS {
                    self.trusted = false;
                    self.reason = why;
                }
            }
            None => {
                self.bad_streak = 0;
                match self.all_ok_since {
                    None => self.all_ok_since = Some(now),
                    Some(start) => {
                        if now.saturating_since(start) >= SKIN_RECOVER_S {
                            self.trusted = true;
                            self.reason = "";
                        }
                    }
                }
            }
        }
        self.trusted
    }
}

#[cfg(test)]
#[allow(clippy::similar_names)]
mod tests {
    use super::*;

    /// Past the settle window, so a vote is actually taken.
    const JUDGE: u64 = 200;

    fn s(
        skin1: Option<i32>,
        skin2: Option<i32>,
        die: Option<i32>,
        vr: Option<i32>,
        pw: Option<f64>,
    ) -> SkinSample {
        SkinSample {
            skin1,
            skin2,
            die_c: die,
            vr_c: vr,
            power_w: pw,
        }
    }

    fn t(secs: u64) -> BootTime {
        BootTime(secs)
    }

    fn good() -> SkinSample {
        s(Some(36), Some(35), Some(45), Some(44), Some(8.0))
    }

    /// A trust whose settle window opened at t=0, so `JUDGE` and later actually vote.
    fn primed() -> SkinTrust {
        let mut tr = SkinTrust::new();
        tr.step(&good(), t(0));
        tr
    }

    fn drive(tr: &mut SkinTrust, sample: &SkinSample, start: u64, n: u32) {
        for i in 0..n {
            tr.step(sample, t(start + u64::from(i) * 5));
        }
    }

    #[test]
    fn a_healthy_skin_reads_as_trusted() {
        let mut tr = primed();
        drive(&mut tr, &good(), JUDGE, 4);
        assert!(tr.trusted());
    }

    #[test]
    fn a_missing_skin_reading_drops_trust_after_the_debounce() {
        let mut tr = primed();
        let bad = s(None, None, Some(45), Some(44), Some(8.0));
        drive(&mut tr, &bad, JUDGE, SKIN_DEBOUNCE_TICKS);
        assert!(!tr.trusted());
        assert_eq!(tr.reason(), "skin unreadable");
    }

    #[test]
    fn nothing_is_judged_during_the_settle_window() {
        let mut tr = SkinTrust::new();
        let bad = s(None, None, Some(45), Some(44), Some(8.0));
        tr.step(&bad, t(0));
        tr.step(&bad, t(60));
        assert!(tr.trusted(), "a resume moves every sensor at once");
        drive(&mut tr, &bad, JUDGE, SKIN_DEBOUNCE_TICKS);
        assert!(!tr.trusted());
    }

    #[test]
    fn a_transient_failure_does_not_drop_trust() {
        let mut tr = primed();
        drive(&mut tr, &good(), JUDGE, 3);
        let bad = s(None, None, Some(45), Some(44), Some(8.0));
        drive(&mut tr, &bad, JUDGE + 100, SKIN_DEBOUNCE_TICKS - 1);
        assert!(tr.trusted(), "a failure must persist to count");
        drive(&mut tr, &good(), JUDGE + 200, 2);
        assert!(tr.trusted());
    }

    #[test]
    fn an_out_of_range_skin_drops_trust() {
        let mut tr = primed();
        drive(
            &mut tr,
            &s(Some(90), Some(89), Some(45), Some(44), Some(8.0)),
            JUDGE,
            SKIN_DEBOUNCE_TICKS,
        );
        assert_eq!(tr.reason(), "skin out of range");
    }

    #[test]
    fn a_skin_below_the_die_envelope_drops_trust() {
        let mut tr = primed();
        drive(
            &mut tr,
            &s(Some(25), Some(25), Some(60), Some(34), Some(8.0)),
            JUDGE,
            SKIN_DEBOUNCE_TICKS,
        );
        assert!(
            !tr.trusted(),
            "a stuck-low skin far under the die envelope must be rejected"
        );
        assert_eq!(tr.reason(), "skin below the die envelope");
    }

    #[test]
    fn a_sustained_pair_divergence_drops_trust() {
        let mut tr = primed();
        drive(
            &mut tr,
            &s(Some(40), Some(33), Some(50), Some(48), Some(8.0)),
            JUDGE,
            SKIN_DEBOUNCE_TICKS,
        );
        assert!(!tr.trusted());
        assert_eq!(tr.reason(), "skin pair diverged");
    }

    #[test]
    fn a_skin_below_the_vr_envelope_drops_trust() {
        let mut tr = primed();
        drive(
            &mut tr,
            &s(Some(36), Some(36), Some(45), Some(60), Some(8.0)),
            JUDGE,
            SKIN_DEBOUNCE_TICKS,
        );
        assert_eq!(tr.reason(), "skin below the VR envelope");
    }

    #[test]
    fn a_skin_above_the_vr_envelope_is_the_safe_direction() {
        let mut tr = primed();
        drive(
            &mut tr,
            &s(Some(36), Some(36), Some(45), Some(36), Some(8.0)),
            JUDGE,
            4,
        );
        assert!(
            tr.trusted(),
            "hotter than VR implies means more cooling, not a fault"
        );
    }

    #[test]
    fn a_frozen_skin_while_the_die_moves_drops_trust() {
        let mut tr = primed();
        tr.step(
            &s(Some(42), Some(42), Some(45), Some(49), Some(8.0)),
            t(JUDGE),
        );
        let climbed = s(Some(42), Some(42), Some(58), Some(49), Some(8.0));
        drive(
            &mut tr,
            &climbed,
            JUDGE + SKIN_FREEZE_S + 10,
            SKIN_DEBOUNCE_TICKS,
        );
        assert!(
            !tr.trusted(),
            "a skin that has not moved while the die climbed for 5 minutes is frozen"
        );
        assert_eq!(tr.reason(), "skin frozen while die moved");
    }

    #[test]
    fn an_idle_die_wander_does_not_look_frozen() {
        let mut tr = primed();
        for i in 0u64..80 {
            let die = 45 + (i % 3) as i32;
            tr.step(
                &s(Some(42), Some(42), Some(die), Some(49), Some(8.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(
            tr.trusted(),
            "a skin holding still while the idle die wanders is normal, not a fault"
        );
    }

    #[test]
    fn trust_returns_only_after_the_recover_window() {
        let mut tr = primed();
        let bad = s(None, None, Some(45), Some(44), Some(8.0));
        drive(&mut tr, &bad, JUDGE, SKIN_DEBOUNCE_TICKS);
        assert!(!tr.trusted());
        let t0 = JUDGE + 100;
        tr.step(&good(), t(t0));
        tr.step(&good(), t(t0 + SKIN_RECOVER_S - 1));
        assert!(
            !tr.trusted(),
            "an all-pass must dwell before it is believed"
        );
        tr.step(&good(), t(t0 + SKIN_RECOVER_S));
        assert!(tr.trusted());
    }

    #[test]
    fn a_gap_restarts_the_settle_window() {
        let mut tr = primed();
        drive(&mut tr, &good(), JUDGE, 3);
        tr.note_gap(t(JUDGE + 100));
        tr.step(
            &s(None, None, Some(45), Some(44), Some(8.0)),
            t(JUDGE + 110),
        );
        assert!(tr.trusted(), "a resume must not be judged");
    }

    #[test]
    fn the_envelopes_are_monotone_and_interpolate() {
        assert!((delta_lo_c(3.0) - 8.1).abs() < 1e-9);
        assert!((delta_lo_c(1000.0) - 27.4).abs() < 1e-9);
        assert!((delta_hi_c(0.0) - 11.6).abs() < 1e-9);
        let mut prev = f64::NEG_INFINITY;
        for p in 0..40 {
            let v = delta_lo_c(f64::from(p));
            assert!(v >= prev, "delta_lo must be monotone non-decreasing");
            prev = v;
        }
    }

    #[test]
    fn the_upper_bound_is_above_the_lower_bound() {
        for die in [30, 45, 60, 75] {
            for p in [5.0, 10.0, 20.0, 40.0] {
                assert!(skin_hi_c(die, Some(p)) >= skin_lo_c(die, Some(p)));
            }
        }
    }
}
