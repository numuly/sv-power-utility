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
//! on-disk `(power_w, die, skin)` points (`mint/sv-legacy`: `legacy/sv1/ec/scripts/die-skin-envelope.py`), 2 W bins, forced
//! monotone non-decreasing, linearly interpolated, held flat outside the sampled range.

use crate::model::BootTime;
use std::collections::VecDeque;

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
///
/// Round 33.1 S2: re-derived for the 32 C fan target. The 2026-11-09 CSVs give the LAGGED
/// die-skin delta at 15 W a p50 of 23.8 and a max of 25.0 (20 W: 24.7 / 25.5); the old 15 W
/// knot of 23.6 plus the 2 C margin put the vote's threshold at 25.6, so ordinary dips at the
/// new, cooler skin tripped it (live 2026-11-10: skin ~34, lagged die ~60 -> delta 26). The
/// 15/17 W knots now carry the measured max plus ~1.5 C of run-to-run headroom; a genuinely
/// stuck-low sensor is still 10-12 C below the envelope and trips.
const DELTA_HI: [(f64, f64); 9] = [
    (3.0, 11.6),
    (5.0, 14.1),
    (7.0, 18.5),
    (9.0, 23.4),
    (11.0, 23.6),
    (15.0, 26.5),
    (17.0, 27.5),
    (19.0, 27.5),
    (21.0, 28.0),
];

/// The highest package power the die-envelope fit covers, in watts (TASKS r40 S1).
///
/// `DELTA_HI`/`DELTA_LO` end at 21 W, the top of the project's measured 3-20 W envelope. The
/// vendor 0xFF path runs the package at ~28 W, where the measured die-skin gap is ~44 C
/// (die 74 / skin 30) -- far outside the fit (27.5 C at 19-21 W). Judging the skin against an
/// EXTRAPOLATED steady-state line is not a sensor test, so above this power the die-envelope
/// vote is skipped (range and VR votes still run). This is a validity domain, not a threshold
/// relaxation: the fit itself is unchanged.
pub const SKIN_ENVELOPE_MAX_W: f64 = 21.0;

/// The margin added to the L1 upper bound, in °C (SKIN-THERMAL §9.1(b), user-confirmed).
pub const SKIN_HI_MARGIN_C: i32 = 2;

/// Allowance on the VR-envelope vote, in °C (round 24, same class as [`DIE_VOTE_MARGIN_C`]).
///
/// The 15 s "still" corroboration from round 23 was necessary but not sufficient: the fan
/// HOLDS the skin as the controlled variable, and the EC reports in whole degrees, so a
/// perfectly healthy skin sits on one value for over a minute (2026-11-08 15:40-15:42:
/// `skin=35.35` for 83 s, then `skin=34`; the vote fired at 15:42:36 with `vr=47`).
///
/// Measured over that 20 min load window (80 samples, vr-lag EMA): the worst distance below
/// the VR line was 2.27 C, i.e. the fit is systematically 2+ C high at this load -- exactly
/// what the historical residual table says for the 48-52 vr band (median -2.63 C).
///
/// 3 C keeps the vote useful where it is strong (a stuck sensor at idle reads 10+ C below the
/// line) and stops pretending it is precise where the fit is known to be wrong (vr >= 52,
/// residual up to -11.7 C). `VR_TOL_C` keeps its original meaning (the open-loop fit's
/// tolerance); this is the closed-loop residual allowance on top.
pub const VR_VOTE_MARGIN_C: i32 = 3;

/// How long the skin must be COMPLETELY still before a lone VR-envelope disagreement counts
/// (TASKS S0). The VR line is a steady-state fit (`skin ~= VR_A + VR_B*vr`) measured with the
/// fan already holding the skin as the controlled variable, so under load the skin is
/// legitimately below it -- observed on every 8-thread smoke (2026-11-08: 3/3 windows,
/// `vr≈49`, skin 31-36 C). A stuck sensor, by contrast, does not move at all.
pub const VR_STILL_S: u64 = 15;

/// `skin ~= VR_A + VR_B * vr`, fitted 2026-10-10 on the steady-state soak points (n=338,
/// r=0.97; residual spread -2.8..+4.3 °C).
const VR_A: f64 = -13.22;
const VR_B: f64 = 1.117;
/// Tolerance for the VR cross-check in °C. The check is **one-sided**: only a skin reading
/// BELOW the VR-implied value is suspicious (a stuck-low sensor). A skin reading above it is
/// the safe direction (more cooling), and splitting the difference there cost a false trip on
/// 2026-10-10 (idle residual ~+5 C, right on a two-sided threshold).
pub const VR_TOL_C: i32 = 6;

/// The highest VR lag at which the VR-envelope vote is trusted, in °C (TASKS r235 S1).
///
/// The fit `skin ~= VR_A + VR_B*vr` is a steady-state relation measured with the fan holding
/// the skin; at load (VR 45-52) it is systematically HIGH, and `SKIN-THERMAL` §9.1 records the
/// measured residual: 48-52 band median -2.63 °C, up to -11.7 °C at vr >= 52. Our own r234a
/// data (17 W, duty 41 %) has vr 44.7-45.8 with skin 29.15 against a fit line of 36.7-37.9:
/// a ~7.5 °C bias. Below 42 the residual stays inside the existing 3 °C closed-loop allowance
/// (idle VR 30-40), so that is the validity domain. ABOVE it the vote is NOT JUDGED (counted in
/// `vr_out_of_domain_ticks`), never turned into a silent pass; the die envelope, range, freeze,
/// the 42 °C gate and the die reflex all still run.
pub const VR_VALID_MAX_C: f64 = 42.0;

/// The largest die spread (max - min over one skin time constant) still treated as STEADY
/// for the die-envelope vote, in °C (TASKS r236).
///
/// The envelope is a steady-state relation. On this machine `die` bursts between ~44 and ~81 C
/// at 16-17 W (turbo bursts) while the fan holds the skin at ~32 C; judging the bursty lagged
/// die against the steady line produced the field trip at 2026-12-10 06:27:22. A 12 C spread
/// separates ordinary wobble (idle ~7 C) from those bursts, and a genuinely stuck-low sensor
/// has a steady die (spread ~0), so it still trips.
pub const DIE_STEADY_SPREAD_C: i32 = 12;

/// The measured closed-loop bias of the VR fit at `vr_lag`, in °C (TASKS r235 S1).
///
/// Positive = the fit sits LOW (safe: a real skin reads above the line anyway). The
/// `SKIN-THERMAL §9.1` residual table only records NEGATIVE bias above the validity domain
/// (48-52: -2.63; >= 52: up to -11.7), and our r234a points at 44.7-45.8 are ~-7.5. Inside
/// the domain (<= 42) the measured residual is within the existing 3 °C allowance, so the
/// correction there is zero -- this is NOT a blanket margin, it is a band table that is empty
/// below the domain boundary.
fn vr_residual_c(vr_lag: f64) -> f64 {
    if vr_lag <= VR_VALID_MAX_C {
        0.0
    } else {
        // Not reached by the vote (the domain test above skips first); kept explicit so the
        // table can never be mistaken for "no known bias".
        2.63
    }
}

/// Allowance on the die-envelope vote, in °C (TASKS S1, round 24, option B).
///
/// The vote compares an INSTANT skin reading against a LOW-PASSED die (τ = 137 s) and against
/// `delta_hi`, which is the per-bin **maximum** of the measured die-skin delta. The three do
/// not share a time constant, so at a steady load the comparison sits exactly on the table's
/// edge: on 2026-11-08 (12:31, 13 W, AC, performance) the observed delta was 23.5 C against
/// `delta_hi(13 W) = 23.6`, die 57-59, skin 34-36 -- and one ordinary dip tripped the vote.
///
/// 2 C is the residual allowance for that mismatch, not a new safety floor: a genuinely
/// stuck-low sensor reads 10+ C under the envelope (the acceptance case is 12+), and the
/// range vote, the freeze vote (300 s + die moved >= 10 C), the 42 C skin gate and the die
/// reflex all still stand. Written up in SKIN-THERMAL §9.1.
pub const DIE_VOTE_MARGIN_C: i32 = 2;

/// Plausible skin range in °C (SKIN-THERMAL §9.1(a)-1).
pub const SKIN_RANGE_C: (i32, i32) = (5, 80);
/// Seconds after start or a resume during which no vote is taken (a transient looks like a
/// fault; SKIN-THERMAL §9.4-3).
pub const SKIN_SETTLE_S: u64 = 120;
/// Consecutive failing ticks before trust is actually lost (debounce; §9.4-3).
pub const SKIN_DEBOUNCE_TICKS: u32 = 3;
/// Seconds of all-votes-passing before trust is restored (SKIN-THERMAL §9.1(a) recovery).
pub const SKIN_RECOVER_S: u64 = 300;
/// Seconds a changed die with an unmoving skin counts as "frozen".
pub const SKIN_FREEZE_S: u64 = 300;

/// The measured skin time constant in seconds (~2.3 min). The die-envelope vote uses die and
/// power LOW-PASSED with this constant: the envelope is a STEADY-STATE relation, so comparing a
/// fast-rising die against a lagging skin is a legal transient, not a fault (2026-10-11: a game
/// load drove die 45->63 while the skin lagged at 43 -> false "skin below the die envelope" ->
/// the fan pinned at 100% for five minutes).
pub const SKIN_LAG_TAU_S: f64 = 137.0;

/// How long the one-way latch may hold the fan's peak after trust is lost. Beyond it the fan
/// follows the (die-based, TRUSTED) estimate down: the estimate is trustworthy evidence even
/// while the SKIN is not, so it must not be pinned (2026-10-11, 5-minute 100% pin).
pub const SKIN_LATCH_MAX_S: u64 = 60;
/// How far the die must move for an unmoving skin to count as "the sensor is blind".
///
/// At idle the die wanders a couple of degrees while the skin legitimately holds constant
/// (the EC reports in 0.5 C steps), so a small delta fires on a healthy machine -- observed
/// 2026-10-10, 18 minutes into a smoke run with the old 2 C delta.
pub const SKIN_FREEZE_DIE_DELTA_C: i32 = 10;

/// How much the fan duty must move inside a freeze window for a still skin to count as a
/// CONTROL result rather than a frozen sensor, in percentage points.
///
/// 2026-11-07: skin held at 35.35 C while the fan moved 29% -> 38% and die climbed 44 -> 57 was
/// reported as "skin frozen while die moved". The skin was the controlled variable, not a dead
/// sensor (it fell 6.2 C within 5 min once the fan pinned). A moving actuator is evidence of
/// closed-loop control, so the freeze vote must stand down.
pub const SKIN_FREEZE_DUTY_DELTA_PCT: f64 = 5.0;

/// Consecutive ticks without a duty sample before the history is dropped (2026-11-07 R4).
///
/// A single transient `None` (a claim read hiccup) must not erase the control evidence right
/// before a freeze vote; ~15 s at the 5 s interval is long enough to be a real source loss.
pub const SKIN_DUTY_NONE_TICKS: u32 = 3;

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

/// The power the domain test uses: the tick's average OR its short-window peak, whichever is
/// higher (TASKS r233 S1). `None` only when neither is known.
fn domain_power(s: &SkinSample) -> Option<f64> {
    match (s.power_w, s.power_peak_w) {
        (Some(avg), Some(peak)) => Some(avg.max(peak)),
        (avg, peak) => avg.or(peak),
    }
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
/// Test-only: no production path reads it (§7.1 #15).
#[cfg(test)]
fn skin_lo_c(die_c: i32, power_w: Option<f64>) -> i32 {
    let p = power_w.unwrap_or(DELTA_HI[0].0);
    (f64::from(die_c) - delta_hi_c(p)).round() as i32
}

/// Where the fan's speed comes from this tick, as a read-only observation (2026-11-07 R2).
///
/// The executor only reports a claim (`auto:*` / `override:<n>`), which cannot tell a
/// continuous-fan duty from a manual `set-fan-speed`. The governor knows both sides, so it
/// publishes this and the soak evidence/`sv status` consume it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanSource {
    /// The governor's continuous fan wrote a nonzero duty the executor confirms.
    Continuous,
    /// Someone else holds `_FSL` (a manual `set-fan-speed`).
    Manual,
    /// The governor released `_FSL`; the EC curve owns the fan.
    Released,
    /// The governor is not in continuous-fan mode (or is dormant in `system`).
    Ec,
}

impl FanSource {
    /// Every value the vocabulary has, in display order (TASKS C5).
    pub const ALL: [Self; 4] = [Self::Continuous, Self::Manual, Self::Released, Self::Ec];

    /// The wire/status word (`continuous|manual|released|ec`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continuous => "continuous",
            Self::Manual => "manual",
            Self::Released => "released",
            Self::Ec => "ec",
        }
    }

    /// Parse the wire word; `None` for anything else.
    ///
    /// One parser, so the vocabulary lives in this enum instead of three copies
    /// (`policy.rs`, the snapshot reader, the scripts).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|source| source.as_str() == raw)
    }
}

/// Classify where the fan's speed comes from this tick (2026-11-07 H3).
///
/// The executor's claim alone cannot tell the governor's own continuous duty from a manual
/// `set-fan-speed` with the same value. `manual` is the CLI's marker file, so a manual override
/// is `Manual` even when `claim == override:<fan_duty>`; without it the old rules apply.
#[must_use]
pub fn classify_fan_source(
    fan_continuous: bool,
    fan_release_pending: bool,
    fan_duty: u8,
    claim: &str,
    manual: bool,
) -> FanSource {
    if manual {
        return FanSource::Manual;
    }
    if fan_continuous {
        if !fan_release_pending
            && fan_duty > 0
            && claim
                .strip_prefix("override:")
                .and_then(|raw| raw.parse::<u8>().ok())
                == Some(fan_duty)
        {
            FanSource::Continuous
        } else if !fan_release_pending && claim.starts_with("override:") && claim != "override:0" {
            FanSource::Manual
        } else {
            FanSource::Released
        }
    } else if claim.starts_with("override:") && claim != "override:0" {
        // Curve mode: the governor never writes `override:*`, so a positive one is manual.
        FanSource::Manual
    } else {
        FanSource::Ec
    }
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
    /// The PEAK package power seen inside this tick's interval, in watts (TASKS r233 S1).
    ///
    /// `power_w` is an average over the whole gap since the previous sample (5 s for a
    /// governor tick), so a 1-2 s vendor excursion to 22-28 W averages down to ~18 W and is
    /// INVISIBLE to the domain test. That is the hole the r232 field data exposed: a 1 s
    /// 22-28 W spike with `sv` still printing ~17 W tripped `skin below the die envelope`.
    /// The executor samples RAPL at 1 s in the background and reports the interval's maximum
    /// here; the trust vote uses `max(power_w, power_peak_w)` for the domain test only.
    pub power_peak_w: Option<f64>,
    /// The continuous fan's duty in percent that was in force during this tick.
    ///
    /// `None` only when the continuous fan is NOT configured (the EC curve owns the fan), so
    /// the freeze vote falls back to the old skin-vs-die test. When it IS configured the duty
    /// is always present -- including `0` while the fan is released or EC-owned -- so a
    /// re-acquire is visible as `0 -> positive` (TASKS r41 S3; the old `fan_source ==
    /// Continuous` gate made that edge unreachable at idle). `Some` lets the vote tell "the
    /// controller is holding the skin" from "the sensor is stuck" (2026-11-07).
    pub fan_duty_pct: Option<f64>,
    /// Where the fan speed came from this tick (2026-11-07 R2/R4). A source change clears the
    /// duty history immediately; a single missing duty sample does not.
    pub fan_source: Option<FanSource>,
    /// TASKS r36 S1: the machine is IDLE and the continuous fan is RELEASED (duty 0).
    ///
    /// The die-envelope vote is a steady-state relation measured with the fan in the loop; at
    /// idle the package's residual heat does not reach the chassis, so a lagged die from a
    /// recent load looks like "skin below the envelope" and forces the fail-safe `cool` curve.
    /// Measured: every idle edge after a load produced one such trip and a 5-minute cool
    /// period. The vote is skipped in exactly this state; the VR/range votes still run.
    pub idle_released: bool,
}

/// The hottest of two optional readings; `None` only when both are absent. This is the ONE
/// home of the max-of-two-sensors rule inside `sv-core`: the rounded curve vote
/// ([`SkinSample::skin_max`]), the raw fan input (`Telemetry::skin_raw_c`), the turbo guard and
/// the vendor step all call it. `sv-sim` keeps its own copy because it is a different crate.
/// Keep the tie/`None` behaviour here (a tie returns `a`).
#[must_use]
pub fn hottest<T: PartialOrd>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if y > x { y } else { x }),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

impl SkinSample {
    /// The hottest skin reading, or `None` when neither sensor answered.
    #[must_use]
    pub fn skin_max(&self) -> Option<i32> {
        hottest(self.skin1, self.skin2)
    }
}

/// The trust state machine: gates on a settle window, debounces a failure, and requires a
/// sustained all-pass before it hands control back to L0.
#[derive(Clone, Debug)]
pub struct SkinTrust {
    trusted: bool,
    bad_streak: u32,
    settle_since: Option<BootTime>,
    last_skin: Option<i32>,
    /// The die at the last skin change: the reference the freeze vote compares against, so
    /// "the die moved while the skin did not" is measured from a moment the skin was ALIVE.
    last_die: Option<i32>,
    move_since: Option<BootTime>,
    /// When the die last moved at least [`SKIN_FREEZE_DIE_DELTA_C`] away from [`Self::last_die`].
    /// The freeze vote needs this to PERSIST for [`SKIN_FREEZE_S`]: a load onset moves the die
    /// first and the skin follows within [`SKIN_LAG_TAU_S`], so firing after three ticks
    /// misreads the transient as a blind sensor (2026-11-10 r33.1: one 15 W onset tripped it).
    /// It resets whenever the skin changes (the sensor is alive) and whenever the die is back
    /// within the delta.
    die_moved_since: Option<BootTime>,
    /// Recent `(timestamp, duty)` samples, kept for at most [`SKIN_FREEZE_S`] seconds.
    ///
    /// The freeze vote may only excuse a still skin when the actuator moved **inside the
    /// freeze window**. A single min/max pair accumulated over the whole skin plateau would
    /// let a fan move at minute 1 excuse a real freeze at minute 30 (2026-11-07 H1).
    duty_hist: VecDeque<(BootTime, f64)>,
    /// The source seen last tick, so a mode/manual change clears the duty history at once.
    last_source: Option<FanSource>,
    /// Consecutive ticks with no duty sample; one transient miss must not clear the history
    /// (2026-11-07 R4).
    duty_none_streak: u32,
    all_ok_since: Option<BootTime>,
    untrusted_since: Option<BootTime>,
    last_ts: Option<BootTime>,
    die_lag: Option<f64>,
    power_lag: Option<f64>,
    vr_lag: Option<f64>,
    /// BOOTTIME of the last sample whose INSTANT power was above the fit's 21 W domain
    /// (TASKS r229 S1b). After the power drops back inside, the die/power/VR lags still carry
    /// the spike for about two skin time constants: judging a lagging die against the current
    /// skin is a domain RE-ENTRY transient, not a stuck sensor. The steady-state votes stand
    /// down for one `SKIN_LAG_TAU_S` after this time; range/freeze/hard lines still run.
    last_out_of_domain: Option<BootTime>,
    /// Ticks whose VR lag was ABOVE [`VR_VALID_MAX_C`], i.e. the VR vote was skipped because
    /// the fit has no resolution there (TASKS r235 S1). A counter, not a boolean: the point
    /// is to prove high-VR ticks are NOT JUDGED rather than silently passed.
    vr_out_of_domain_ticks: u64,
    /// Coverage counters for the die-envelope vote (TASKS r237 S1). The old counter below was
    /// ambiguous (it also moved on idle/out-of-power-domain ticks), so coverage is measured
    /// on exactly three classes: a tick is ELIGIBLE when `!idle_released && steady`; of the
    /// eligible ones, `judged` had a steady die and `skipped` did not.
    die_eligible_ticks: u64,
    die_skipped_ticks: u64,
    die_judged_ticks: u64,
    /// Legacy counter (r236): eligible && !die_steady. Kept so the old evidence still maps;
    /// NOT a coverage measure on its own (`die_skipped_ticks` is the coverage half).
    die_out_of_domain_ticks: u64,
    /// Recent `(timestamp, die)` samples for the steady-state test, at most one tau long.
    die_hist: VecDeque<(BootTime, i32)>,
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
            die_moved_since: None,
            duty_hist: VecDeque::new(),
            last_source: None,
            duty_none_streak: 0,
            all_ok_since: None,
            untrusted_since: None,
            last_ts: None,
            die_lag: None,
            power_lag: None,
            vr_lag: None,
            last_out_of_domain: None,
            vr_out_of_domain_ticks: 0,
            die_eligible_ticks: 0,
            die_skipped_ticks: 0,
            die_judged_ticks: 0,
            die_out_of_domain_ticks: 0,
            die_hist: VecDeque::new(),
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

    /// How many ticks skipped the VR vote because the VR lag was above [`VR_VALID_MAX_C`]
    /// (TASKS r235 S1). Monotonic; used by tests and evidence to show "not judged".
    #[must_use]
    pub const fn vr_out_of_domain_ticks(&self) -> u64 {
        self.vr_out_of_domain_ticks
    }

    /// `(eligible, skipped, judged)` for the die-envelope vote (TASKS r237 S1).
    ///
    /// ELIGIBLE is `!idle_released && steady` -- the ticks where the vote *could* run. Of
    /// those, `judged` had a steady die and `skipped` did not. Coverage is
    /// `judged / (judged + skipped)`; a window with almost no judged ticks cannot claim the
    /// die path was exercised.
    #[must_use]
    pub const fn die_vote_counts(&self) -> (u64, u64, u64) {
        (
            self.die_eligible_ticks,
            self.die_skipped_ticks,
            self.die_judged_ticks,
        )
    }

    /// The die's spread (max - min) over the last skin time constant, in °C, or `None` with
    /// fewer than two samples.
    #[must_use]
    fn die_spread_c(&self) -> Option<i32> {
        let mut lo = i32::MAX;
        let mut hi = i32::MIN;
        let mut any = false;
        for &(_, die) in &self.die_hist {
            any = true;
            lo = lo.min(die);
            hi = hi.max(die);
        }
        any.then(|| hi - lo)
    }

    /// How long trust has been lost, or `None` while it is held.
    #[must_use]
    pub fn untrusted_for(&self, now: BootTime) -> Option<u64> {
        self.untrusted_since
            .map(|since| now.saturating_since(since))
    }

    /// Low-pass the die and the power with the skin's own time constant, so the steady-state
    /// envelope is compared against a lagging die rather than an instant one.
    fn observe(&mut self, s: &SkinSample, now: BootTime) {
        // TASKS r233 S1: the EQUIVALENT power for the domain test is the tick's average OR
        // its peak. A 1-2 s vendor excursion to 22-28 W averaged into a 5 s tick reads ~18 W,
        // so the average alone lets the hold-off miss the spike (r232 field data).
        if domain_power(s).is_some_and(|p| p > SKIN_ENVELOPE_MAX_W) {
            self.last_out_of_domain = Some(now);
        }
        let dt = self
            .last_ts
            .map_or(f64::from(u32::MAX), |t0| now.saturating_since(t0) as f64);
        self.last_ts = Some(now);
        let alpha = 1.0 - (-dt / SKIN_LAG_TAU_S).exp();
        if let Some(d) = s.die_c {
            let d = f64::from(d);
            self.die_lag = Some(match self.die_lag {
                Some(p) => p + alpha * (d - p),
                None => d,
            });
        }
        if let Some(p) = s.power_w {
            self.power_lag = Some(match self.power_lag {
                Some(q) => q + alpha * (p - q),
                None => p,
            });
        }
        if let Some(v) = s.vr_c {
            let v = f64::from(v);
            self.vr_lag = Some(match self.vr_lag {
                Some(q) => q + alpha * (v - q),
                None => v,
            });
        }
    }

    /// Whether the settle window is still open (TASKS r40 S1: a second load edge inside it
    /// changes nothing, and restarting it every step would mute the vote for minutes).
    #[must_use]
    pub fn in_settle(&self, now: BootTime) -> bool {
        self.settle_since
            .is_some_and(|since| now.saturating_since(since) < SKIN_SETTLE_S)
    }

    /// Restart the settle window: a resume moves every sensor at once, which must not be
    /// judged, so the vote starts fresh from this sample.
    pub fn note_gap(&mut self, now: BootTime) {
        self.settle_since = Some(now);
        self.bad_streak = 0;
        self.last_skin = None;
        self.move_since = None;
        self.die_moved_since = None;
        self.duty_hist.clear();
        self.last_source = None;
        self.duty_none_streak = 0;
    }

    /// Record the fan duty and keep only the last [`SKIN_FREEZE_S`] seconds.
    ///
    /// A source change (continuous -> manual/released/ec) clears the history at once; a missing
    /// duty sample only clears after [`SKIN_DUTY_NONE_TICKS`] consecutive ticks (2026-11-07
    /// R4), so one transient claim miss cannot erase the control evidence.
    fn track_duty(&mut self, s: &SkinSample, now: BootTime) {
        if s.fan_source != self.last_source {
            self.duty_hist.clear();
            self.last_source = s.fan_source;
            self.duty_none_streak = 0;
        }
        let Some(duty) = s.fan_duty_pct else {
            self.duty_none_streak = self.duty_none_streak.saturating_add(1);
            if self.duty_none_streak >= SKIN_DUTY_NONE_TICKS {
                self.duty_hist.clear();
            }
            return;
        };
        self.duty_none_streak = 0;
        self.duty_hist.push_back((now, duty));
        while let Some(&(ts, _)) = self.duty_hist.front() {
            if now.saturating_since(ts) > SKIN_FREEZE_S {
                self.duty_hist.pop_front();
            } else {
                break;
            }
        }
    }

    /// True when the actuator moved enough **inside the freeze window** that a still skin is
    /// the controller holding it, not a blind sensor.
    fn control_moved(&self) -> bool {
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let mut any = false;
        for &(_, duty) in &self.duty_hist {
            any = true;
            min = min.min(duty);
            max = max.max(duty);
        }
        any && max - min >= SKIN_FREEZE_DUTY_DELTA_PCT
    }

    fn vote(&mut self, s: &SkinSample, now: BootTime) -> Option<&'static str> {
        let skin = s.skin_max();
        match skin {
            None => return Some("skin unreadable"),
            Some(v) if v < SKIN_RANGE_C.0 || v > SKIN_RANGE_C.1 => {
                return Some("skin out of range");
            }
            Some(_) => {}
        }
        let v = skin?;

        // TASKS r36 S1: not judged while the fan is released at idle (see `idle_released`).
        // TASKS r40 S1: nor above the fit's calibrated power domain. The vendor 0xFF path
        // runs the package at ~28 W where die 74 / skin 30 is NORMAL (a 44 C gap; the fit
        // predicts 27.5 C at its top entry, 21 W). Judging against an extrapolated line is not
        // a sensor test. The INSTANT power decides (the lag needs ~2 tau to reach 28 W, and
        // the trip happens within three ticks of the edge). Range and VR votes still run.
        // TASKS r40 S1: above the measured power envelope NEITHER steady-state fit is valid
        // (the vendor 0xFF path runs 28 W, VR 53, skin 31; both fits were calibrated at
        // 3-20 W / VR 45-52). The range check and the hard lines still protect.
        let in_domain = !domain_power(s).is_some_and(|p| p > SKIN_ENVELOPE_MAX_W);
        // TASKS r229 S1b: the `in_domain` test above uses the INSTANT power (the lag needs
        // ~2 tau to come back down, and the live false trip happened on the very first
        // in-domain tick after a 28 W spike). Two more conditions make it a steady-state
        // test: the low-passed power must be back in the domain too, and one skin time
        // constant must have elapsed since the last out-of-domain sample so the lagged die
        // has unwound. This is a validity window, not a threshold relaxation: range, VR
        // corroboration, freeze, the 42 C skin gate and the die reflex all still run.
        // TASKS r233 S1: hold off for TWO skin time constants (2 tau), not one. For a first
        // order lag the remaining initial offset is e^-2 = 13.5 %, i.e. 86.5 % settled (NOT
        // 95 %: that is 3 tau). 2 tau is an engineering choice validated by the regression
        // tests, not a "fully settled" claim; the true settling time of die and VR may differ
        // from the skin's 137 s. The reviewer's requirement is explicit: a
        // re-entry "> 137 s after the spike with the lag still high" must not trip. This is a
        // physical settling time, not a threshold relaxation -- the thresholds and the
        // validity envelope are untouched, and a genuinely stuck sensor still trips once the
        // lag has settled.
        let lag_unwound = self
            .last_out_of_domain
            .is_none_or(|at| now.saturating_since(at) >= (SKIN_LAG_TAU_S * 2.0) as u64);
        let steady =
            in_domain && lag_unwound && self.power_lag.is_none_or(|p| p <= SKIN_ENVELOPE_MAX_W);
        // TASKS r236: the envelope only describes a STEADY machine. A die that bursts by more
        // than DIE_STEADY_SPREAD_C inside one skin time constant is not a steady-state sample,
        // so the die vote is NOT JUDGED (counted) rather than compared against the line.
        let die_steady = self
            .die_spread_c()
            .is_none_or(|spread| spread <= DIE_STEADY_SPREAD_C);
        // TASKS r237 S1: coverage is counted ONLY on ticks where the vote could have run.
        // TASKS r238 S2: the vote itself needs BOTH lags; without them `judged` would claim a
        // comparison that never happened.
        let die_eligible =
            !s.idle_released && steady && self.die_lag.is_some() && self.power_lag.is_some();
        if die_eligible {
            self.die_eligible_ticks = self.die_eligible_ticks.saturating_add(1);
            if die_steady {
                self.die_judged_ticks = self.die_judged_ticks.saturating_add(1);
            } else {
                self.die_skipped_ticks = self.die_skipped_ticks.saturating_add(1);
                self.die_out_of_domain_ticks = self.die_out_of_domain_ticks.saturating_add(1);
            }
        }
        if !s.idle_released
            && steady
            && die_steady
            && let (Some(die_lag), Some(power_lag)) = (self.die_lag, self.power_lag)
        {
            // TASKS S1: the allowance is what makes the INSTANT-skin vs LAGGED-die
            // comparison a steady-state test instead of a noise test.
            if f64::from(v) < die_lag - delta_hi_c(power_lag) - f64::from(DIE_VOTE_MARGIN_C) {
                return Some("skin below the die envelope");
            }
        }

        if let Some(vr_lag) = self.vr_lag
            && vr_lag > VR_VALID_MAX_C
        {
            // TASKS r235 S1: outside the fit's measured validity the VR vote is NOT JUDGED.
            // Counting it (rather than returning "pass") is what keeps the distinction visible.
            self.vr_out_of_domain_ticks = self.vr_out_of_domain_ticks.saturating_add(1);
        }
        if let (true, Some(vr_lag)) = (steady, self.vr_lag)
            && vr_lag <= VR_VALID_MAX_C
        {
            let expect = VR_A + VR_B * vr_lag + vr_residual_c(vr_lag);
            if f64::from(v) < expect - f64::from(VR_TOL_C) - f64::from(VR_VOTE_MARGIN_C) {
                // TASKS S0: a lone VR disagreement is NOT a fault. The line is a steady-state
                // fit of a variable our own fan controls, so a load window crosses it
                // legitimately (3/3 heavy smokes on 2026-11-08 lost trust this way). It counts
                // only with corroboration: the skin has not moved for VR_STILL_S, which is the
                // actual signature of a stuck sensor. The die-envelope vote above already
                // returns on its own, so "both votes failed" still trips through it.
                let still = self
                    .move_since
                    .is_some_and(|since| now.saturating_since(since) >= VR_STILL_S);
                if still {
                    return Some("skin below the VR envelope");
                }
            }
        }

        if self.last_skin == Some(v)
            && self
                .die_moved_since
                .is_some_and(|g| now.saturating_since(g) >= SKIN_FREEZE_S)
            && self
                .move_since
                .is_some_and(|s0| now.saturating_since(s0) >= SKIN_FREEZE_S)
            && !self.control_moved()
        {
            return Some("skin frozen while die moved");
        }
        None
    }

    /// Track how long the die has been at least [`SKIN_FREEZE_DIE_DELTA_C`] away from the die
    /// at the last skin change, for the freeze vote.
    ///
    /// A live skin follows a die step within [`SKIN_LAG_TAU_S`], so a move that persists for
    /// [`SKIN_FREEZE_S`] is a sensor that is not following the machine. Firing three ticks
    /// after the move is exactly the shape of a fast load onset (2026-11-10 r33.1).
    fn track_die_move(&mut self, s: &SkinSample, now: BootTime) {
        match (self.last_die, s.die_c) {
            (Some(then), Some(die)) if (die - then).abs() >= SKIN_FREEZE_DIE_DELTA_C => {
                self.die_moved_since.get_or_insert(now);
            }
            _ => self.die_moved_since = None,
        }
    }

    /// Vote on one sample and return the new trust state.
    pub fn step(&mut self, s: &SkinSample, now: BootTime) -> bool {
        self.observe(s, now);
        self.track_duty(s, now);
        self.track_die_move(s, now);

        // TASKS r236: keep one skin time constant of die samples for the steady-state test.
        if let Some(die) = s.die_c {
            self.die_hist.push_back((now, die));
            while let Some(&(at, _)) = self.die_hist.front() {
                if now.saturating_since(at) > SKIN_LAG_TAU_S as u64 {
                    self.die_hist.pop_front();
                } else {
                    break;
                }
            }
        }
        let settle_since = *self.settle_since.get_or_insert(now);
        if now.saturating_since(settle_since) < SKIN_SETTLE_S {
            self.bad_streak = 0;
            self.all_ok_since = None;
            return self.trusted;
        }

        let failed = self.vote(s, now);

        if let Some(v) = s.skin_max()
            && self.last_skin != Some(v)
        {
            self.last_skin = Some(v);
            self.last_die = s.die_c;
            self.die_moved_since = None;
            self.move_since = Some(now);
            // A new skin value starts a new freeze window; the actuator history must not
            // carry over, or an old fan move would excuse a later real freeze.
            self.duty_hist.clear();
            if let Some(duty) = s.fan_duty_pct {
                self.duty_hist.push_back((now, duty));
            }
        }

        match failed {
            Some(why) => {
                self.bad_streak = self.bad_streak.saturating_add(1);
                self.all_ok_since = None;
                if self.bad_streak >= SKIN_DEBOUNCE_TICKS {
                    if self.trusted {
                        self.untrusted_since = Some(now);
                    }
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
                            self.untrusted_since = None;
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
            power_peak_w: None,
            fan_duty_pct: None,
            fan_source: None,
            idle_released: false,
        }
    }

    /// A sample that also carries the continuous fan's duty (2026-11-07 freeze-vote fix).
    fn sd(skin: i32, die: i32, vr: i32, pw: f64, duty: f64) -> SkinSample {
        let mut sample = s(Some(skin), Some(skin), Some(die), Some(vr), Some(pw));
        sample.fan_duty_pct = Some(duty);
        sample.fan_source = Some(FanSource::Continuous);
        sample
    }

    /// A continuous-fan sample with no duty this tick (a transient claim miss).
    fn sn(skin: i32, die: i32, vr: i32, pw: f64) -> SkinSample {
        let mut sample = s(Some(skin), Some(skin), Some(die), Some(vr), Some(pw));
        sample.fan_source = Some(FanSource::Continuous);
        sample
    }

    /// A manual-override sample (the source changed, no duty is the governor's).
    fn sm(skin: i32, die: i32, vr: i32, pw: f64) -> SkinSample {
        let mut sample = s(Some(skin), Some(skin), Some(die), Some(vr), Some(pw));
        sample.fan_source = Some(FanSource::Manual);
        sample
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

    /// Step `sample` every 5 s from `from` up to (not including) `to`.
    fn hold(tr: &mut SkinTrust, sample: &SkinSample, from: u64, to: u64) {
        let mut now = from;
        while now < to {
            tr.step(sample, t(now));
            now += 5;
        }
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

    /// TASKS r36 S1: while the continuous fan is RELEASED at idle, the die-envelope vote is
    /// skipped (its relation assumes the fan is in the loop) -- the same sample that trips with
    /// the fan running must pass. The VR/range votes are untouched.
    #[test]
    fn the_die_envelope_vote_is_skipped_while_the_fan_is_released_at_idle() {
        let mut tr = primed();
        let mut idle = s(Some(27), Some(27), Some(45), Some(34), Some(3.0));
        idle.idle_released = true;
        drive(&mut tr, &idle, JUDGE, SKIN_DEBOUNCE_TICKS);
        assert!(
            tr.trusted(),
            "a cool skin with a lagged warm die is the IDLE state, not a fault"
        );

        // The same reading with the fan in the loop is still rejected.
        let mut tr = primed();
        let running = s(Some(27), Some(27), Some(45), Some(34), Some(3.0));
        drive(&mut tr, &running, JUDGE, SKIN_DEBOUNCE_TICKS);
        assert_eq!(tr.reason(), "skin below the die envelope");
    }

    /// TASKS r40 S1: above the fit's 21 W domain the die-envelope vote is skipped -- the
    /// vendor 0xFF path runs at ~28 W where die 74 / skin 30 is NORMAL (the fit predicts a
    /// 27.5 C gap, the machine really has 44 C). The same reading at 17 W still trips.
    #[test]
    fn the_die_envelope_vote_is_skipped_outside_its_power_domain() {
        let mut tr = primed();
        drive(
            &mut tr,
            &s(Some(30), Some(30), Some(74), Some(51), Some(28.0)),
            JUDGE,
            SKIN_DEBOUNCE_TICKS + 2,
        );
        // The VR fit is out of domain at 28 W too (vendor: VR 53 / skin 31).
        hold(
            &mut tr,
            &s(Some(30), Some(30), Some(74), Some(53), Some(28.0)),
            JUDGE + 20,
            JUDGE + 120,
        );
        assert!(
            tr.trusted(),
            "28 W is outside the 3-20 W fits; die 74 / VR 53 / skin 30 is the vendor path, not a fault (reason: {})",
            tr.reason()
        );

        // Inside the domain: let the lags settle (the die/power low-pass needs ~2 tau) and
        // then the same disagreement must still trip.
        let mut tr = primed();
        let inside = s(Some(30), Some(30), Some(60), Some(45), Some(17.0));
        hold(&mut tr, &inside, JUDGE, JUDGE + 300);
        assert!(!tr.trusted(), "inside the domain the vote still trips");
        assert_eq!(tr.reason(), "skin below the die envelope");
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

    /// TASKS S1 (round 24, option B): the die envelope is a STEADY-STATE fit compared against
    /// an INSTANT skin and a LOW-PASSED die. At 2026-11-08 12:31 (13 W, skin 34-36, die 57-59,
    /// `delta_hi(13 W) = 23.6`) the three sat on the table's edge and one ordinary dip tripped
    /// the vote. The shape below is that replay: the skin is busily moving, nothing is stuck.
    #[test]
    fn the_steady_state_die_edge_is_not_a_fault() {
        // The real shape: at 13 W the fan holds the skin at 34 C while the (low-passed) die
        // sits at 58 C, i.e. delta = 24 C against `delta_hi(13 W) = 23.6`. The skin moves by
        // one EC step now and then, but it is not "stuck"; the vote must not fire.
        //
        // The die has to be high for longer than one lag constant, or `die_lag` is still on
        // its way up and the envelope is not yet the steady state (the live trip took minutes
        // of load for the same reason).
        let sample = |skin| s(Some(skin), Some(skin), Some(58), Some(30), Some(13.0));
        let mut tr = SkinTrust::new();
        tr.step(&sample(34), t(0)); // settle window opens, lag seeded at 58
        let mut trusted = true;
        let skins = [34, 34, 34, 34, 35, 34, 34];
        for (i, skin) in skins.into_iter().enumerate() {
            trusted &= tr.step(
                &sample(skin),
                t(JUDGE + u64::try_from(i).expect("small") * 5),
            );
        }
        assert!(
            trusted,
            "a skin held at the measured steady-state delta is not a stuck sensor: {}",
            tr.reason()
        );
    }

    /// Round 33.1 S2 live: a steady 15 W load at the 32 C target sits at skin ~34, lagged die
    /// ~60 (S1 CSV: lagged delta p50 23.8, max 25.0). The old 23.6 knot + 2 C margin made the
    /// threshold 25.6, so ordinary dips tripped the envelope vote. The skin alternates 34/35
    /// (a live skin moves), so only the envelope vote can decide this test.
    #[test]
    fn a_steady_15w_skin_inside_the_32c_envelope_keeps_trust() {
        let mut tr = primed();
        for i in 0..120 {
            // Four ticks at 34 C then one at 35 C: long enough for the 3-tick debounce,
            // short enough that the skin keeps moving (the freeze vote stays out of it).
            let skin = if i % 5 == 4 { 35 } else { 34 };
            tr.step(
                &s(Some(skin), Some(skin), Some(60), Some(48), Some(15.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(
            tr.trusted(),
            "a plausible 15 W skin must not look stuck: {}",
            tr.reason()
        );
    }

    /// The allowance must not swallow a real stuck-low reading: this one is 12 C under the
    /// envelope, and the standing protections still catch it.
    #[test]
    fn a_stuck_low_skin_still_drops_trust_under_the_allowance() {
        let mut tr = primed();
        drive(
            &mut tr,
            &s(Some(25), Some(25), Some(60), Some(34), Some(8.0)),
            JUDGE,
            SKIN_DEBOUNCE_TICKS,
        );
        assert!(!tr.trusted());
        assert_eq!(tr.reason(), "skin below the die envelope");
    }

    /// 2026-11-07 14:37:13 replay: two probes on the same surface but with different coupling
    /// (skin1 follows the internal/PL heat, skin2 sits on the surface) legitimately differ by
    /// more than 4 °C under a fast load. That is physics, not a sensor fault: the difference
    /// must not cost a vote. Safety stays with max(skin1,skin2) + die/VR envelopes + freeze.
    #[test]
    fn a_pair_divergence_under_fast_load_keeps_trust() {
        let mut tr = primed();
        // Re-anchor `last_ts` 5 s before the replay so the lag filters see a 5 s step, not the
        // 200 s test-time jump (a jump would age the die lag past the envelope in one tick).
        tr.step(&good(), t(JUDGE - 5));
        drive(
            &mut tr,
            &s(Some(38), Some(33), Some(71), Some(56), Some(14.0)),
            JUDGE,
            12,
        );
        assert!(
            tr.trusted(),
            "a same-surface coupling difference must not lose trust: {}",
            tr.reason()
        );
    }

    /// TASKS S0: a VR-envelope disagreement only counts with corroboration. A *still* skin for
    /// `VR_STILL_S` is the one that matters here (the die-envelope vote returns on its own).
    #[test]
    fn a_skin_below_the_vr_envelope_drops_trust_once_it_stops_moving() {
        let mut tr = primed();
        // Long enough for `move_since` to be set and then age past VR_STILL_S: the first
        // judged tick only starts the still window.
        // TASKS r235 S1: the VR vote is only judged inside its measured validity (VR <= 42).
        // The historical live shape was VR 60, which is now correctly NOT judged (see
        // `a_high_vr_below_the_fit_validity_is_skipped`); this test pins the in-validity
        // behaviour: a skin stuck low at VR 40 must still trip, and the die envelope must not
        // be doing the work (die 45 at 15 W gives bound 16.5, so skin 20 passes that vote).
        drive(
            &mut tr,
            &s(Some(20), Some(20), Some(45), Some(40), Some(15.0)),
            JUDGE,
            SKIN_DEBOUNCE_TICKS + 3,
        );
        assert_eq!(tr.reason(), "skin below the VR envelope");
        assert!(!tr.trusted());
    }

    /// Round 24: the same live window, but with the skin HELD (not moving) at the controlled
    /// value for a minute -- the shape the 15 s still-window let through on 2026-11-08 15:42.
    #[test]
    fn a_held_skin_below_the_vr_line_keeps_trust() {
        // 13 W, die 58, vr 47: expect = 39.3, tolerance 6, measured worst gap 2.3 C.
        let sample = |skin| s(Some(skin), Some(skin), Some(58), Some(47), Some(13.0));
        let mut tr = SkinTrust::new();
        tr.step(&sample(34), t(0));
        let mut trusted = true;
        for i in 0..12u64 {
            trusted &= tr.step(&sample(34), t(JUDGE + i * 5));
        }
        assert!(
            trusted,
            "a skin the fan is holding is not a stuck sensor: {}",
            tr.reason()
        );
    }

    /// TASKS S0, the live shape: a moving skin under load legitimately sits below the
    /// steady-state VR line (2026-11-08, three 8-thread smokes). It must NOT lose trust.
    #[test]
    fn a_moving_skin_below_the_vr_line_keeps_trust() {
        let mut tr = primed();
        let mut trusted = true;
        // 6 ticks of 5 s, the skin moving every tick (30 -> 36 -> 31 as in the task book).
        for (i, skin) in [30, 36, 31, 35, 32, 36].into_iter().enumerate() {
            trusted &= tr.step(
                &s(Some(skin), Some(skin), Some(45), Some(60), Some(8.0)),
                t(JUDGE + u64::try_from(i).expect("small index") * 5),
            );
        }
        assert!(
            trusted,
            "a moving skin below the VR line is physics, not a stuck sensor: {}",
            tr.reason()
        );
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

    /// 2026-11-07 regression (10:38): skin held at 35 while die climbed 44 -> 57 and the fan
    /// moved 29% -> 38%. That is closed-loop control, not a frozen sensor, so trust must hold.
    #[test]
    fn a_skin_held_by_a_moving_fan_is_not_frozen() {
        let mut tr = primed();
        tr.step(&sd(35, 44, 45, 11.0, 29.0), t(JUDGE));
        // The die climbs at +5 and stays high; the fan moves inside the freeze window.
        tr.step(&sd(35, 57, 45, 11.0, 29.0), t(JUDGE + 5));
        tr.step(&sd(35, 57, 45, 11.0, 29.0), t(JUDGE + 100));
        tr.step(&sd(35, 57, 45, 11.0, 38.0), t(JUDGE + 150));
        hold(
            &mut tr,
            &sd(35, 57, 45, 11.0, 38.0),
            JUDGE + 155,
            JUDGE + 5 + SKIN_FREEZE_S + 30,
        );
        assert!(
            tr.trusted(),
            "a still skin with a moving fan is the controller holding it, not a freeze"
        );
    }

    /// H1 (2026-11-07): only a move INSIDE the last 300 s may excuse a still skin. A fan that
    /// moved at minute 1 and then held still must not excuse a real freeze at minute 5+.
    #[test]
    fn a_fan_move_older_than_the_freeze_window_does_not_excuse_a_freeze() {
        let mut tr = primed();
        tr.step(&sd(35, 44, 45, 11.0, 29.0), t(JUDGE));
        tr.step(&sd(35, 44, 45, 11.0, 38.0), t(JUDGE + 100));
        // Hold the skin and the fan still until the early move is older than SKIN_FREEZE_S.
        hold(
            &mut tr,
            &sd(35, 44, 45, 11.0, 38.0),
            JUDGE + 105,
            JUDGE + 600,
        );
        // The die climbs and STAYS high for the freeze window.
        let climbed = sd(35, 57, 45, 11.0, 38.0);
        tr.step(&climbed, t(JUDGE + 600));
        hold(
            &mut tr,
            &climbed,
            JUDGE + 605,
            JUDGE + 600 + SKIN_FREEZE_S + 30,
        );
        assert!(
            !tr.trusted(),
            "a fan move older than 300 s must not excuse a freeze"
        );
        assert_eq!(tr.reason(), "skin frozen while die moved");
    }

    /// H3 (2026-11-07): when the duty source disappears (system/manual/release), the old range
    /// must be cleared, or it would excuse every later freeze forever.
    #[test]
    fn losing_the_duty_source_clears_the_range() {
        let mut tr = primed();
        tr.step(&sd(35, 44, 45, 11.0, 29.0), t(JUDGE));
        tr.step(&sd(35, 44, 45, 11.0, 38.0), t(JUDGE + 100));
        // The die climbs at +110 and stays high; three ticks with no duty drop the range.
        tr.step(&sn(35, 57, 45, 11.0), t(JUDGE + 110));
        drive(
            &mut tr,
            &sn(35, 57, 45, 11.0),
            JUDGE + 115,
            SKIN_DUTY_NONE_TICKS,
        );
        hold(
            &mut tr,
            &sn(35, 57, 45, 11.0),
            JUDGE + 130,
            JUDGE + 110 + SKIN_FREEZE_S + 30,
        );
        assert!(!tr.trusted(), "a stale duty range must not excuse a freeze");
    }

    /// R4: one transient missing duty sample must NOT erase the control evidence.
    #[test]
    fn a_single_missing_duty_sample_keeps_the_range() {
        let mut tr = primed();
        tr.step(&sd(35, 44, 45, 11.0, 29.0), t(JUDGE));
        // The die climbs at +100 and stays high; the skin stays still for the freeze window.
        tr.step(&sd(35, 57, 45, 11.0, 29.0), t(JUDGE + 100));
        tr.step(&sd(35, 57, 45, 11.0, 29.0), t(JUDGE + 290));
        // ONE missing duty sample inside the window, then the fan move.
        tr.step(&sn(35, 57, 45, 11.0), t(JUDGE + 350));
        tr.step(&sd(35, 57, 45, 11.0, 38.0), t(JUDGE + 355));
        hold(
            &mut tr,
            &sd(35, 57, 45, 11.0, 38.0),
            JUDGE + 360,
            JUDGE + 100 + SKIN_FREEZE_S + 30,
        );
        assert!(
            tr.trusted(),
            "a single missing duty sample must not erase the control evidence"
        );
    }

    /// R4: a source change (continuous -> manual) clears the range immediately.
    #[test]
    fn a_source_change_clears_the_range() {
        let mut tr = primed();
        tr.step(&sd(35, 44, 45, 11.0, 29.0), t(JUDGE));
        tr.step(&sd(35, 44, 45, 11.0, 38.0), t(JUDGE + 100));
        tr.step(&sm(35, 44, 45, 11.0), t(JUDGE + 110));
        // The die climbs at +120 and stays high; the manual source carries no duty.
        let climbed = sm(35, 57, 45, 11.0);
        tr.step(&climbed, t(JUDGE + 120));
        hold(
            &mut tr,
            &climbed,
            JUDGE + 125,
            JUDGE + 120 + SKIN_FREEZE_S + 30,
        );
        assert!(
            !tr.trusted(),
            "a source change must drop the old actuator range"
        );
    }

    /// 2026-11-10 (r33.1 S2 live): a 15 W load onset after a long idle drove the die 40 -> 60
    /// in 15 s while the skin had been still for minutes. The old per-tick comparison called
    /// that a frozen sensor; it is the legal transient the skin's ~2.3 min lag predicts.
    #[test]
    fn a_fast_die_rise_at_load_onset_keeps_trust() {
        let mut tr = primed();
        // A long idle: the skin is static well past the freeze window and the fan is released.
        hold(&mut tr, &sd(37, 40, 45, 4.0, 0.0), JUDGE, JUDGE + 400);
        // Load onset: the die jumps 40 -> 60 over three ticks, the skin has not moved yet.
        tr.step(&sd(37, 50, 45, 15.0, 0.0), t(JUDGE + 405));
        tr.step(&sd(37, 60, 45, 15.0, 0.0), t(JUDGE + 410));
        drive(
            &mut tr,
            &sd(37, 60, 45, 15.0, 0.0),
            JUDGE + 415,
            SKIN_DEBOUNCE_TICKS,
        );
        assert!(
            tr.trusted(),
            "a load onset is a transient, not a frozen sensor: {}",
            tr.reason()
        );
    }

    /// The true-freeze path stays: a still skin, a still fan, and a die that has been far for
    /// the whole freeze window must lose trust.
    #[test]
    fn a_frozen_skin_with_a_still_fan_still_drops_trust() {
        let mut tr = primed();
        tr.step(&sd(35, 44, 45, 11.0, 29.0), t(JUDGE));
        let climbed = sd(35, 57, 45, 11.0, 29.0);
        tr.step(&climbed, t(JUDGE + 5));
        hold(&mut tr, &climbed, JUDGE + 10, JUDGE + SKIN_FREEZE_S + 30);
        assert!(
            !tr.trusted(),
            "a still fan plus a still skin plus a persistently far die is a blind sensor"
        );
        assert_eq!(tr.reason(), "skin frozen while die moved");
    }

    #[test]
    fn a_frozen_skin_while_the_die_moves_drops_trust() {
        let mut tr = primed();
        tr.step(
            &s(Some(42), Some(42), Some(45), Some(49), Some(8.0)),
            t(JUDGE),
        );
        let climbed = s(Some(42), Some(42), Some(58), Some(49), Some(8.0));
        tr.step(&climbed, t(JUDGE + 5));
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
    fn a_fast_vr_rise_is_not_a_stuck_skin() {
        // 2026-10-11, the live reproduction: under sustained load vr climbs faster than the skin,
        // so the steady-state VR line is passed legitimately (die 60 / vr 50.9 / skin 37.3 tripped
        // "skin below the VR envelope").
        let mut tr = primed();
        tr.step(
            &s(Some(35), Some(35), Some(45), Some(41), Some(16.0)),
            t(JUDGE),
        );
        let mut trusted = true;
        for i in 0..30u64 {
            let vr = 41 + (10 * i as i32) / 29;
            let skin = 35 + (2 * i as i32) / 29;
            trusted &= tr.step(
                &s(Some(skin), Some(skin), Some(60), Some(vr), Some(16.0)),
                t(JUDGE + 5 + i * 5),
            );
        }
        assert!(
            trusted,
            "a vr rise that outruns the lagging skin is physics, not a fault: {}",
            tr.reason()
        );
    }

    #[test]
    fn the_upper_bound_is_above_the_lower_bound() {
        for die in [30, 45, 60, 75] {
            for p in [5.0, 10.0, 20.0, 40.0] {
                assert!(skin_hi_c(die, Some(p)) >= skin_lo_c(die, Some(p)));
            }
        }
    }

    #[test]
    fn a_fast_die_rise_is_not_a_stuck_skin() {
        // 2026-10-11: a game load drove die 45 -> 63 in ~2 min while the skin lagged at 43; the
        // steady-state envelope judged that a fault and pinned the fan at 100% for five minutes.
        let mut tr = primed();
        tr.step(
            &s(Some(43), Some(43), Some(45), Some(42), Some(7.0)),
            t(JUDGE),
        );
        let mut trusted = true;
        for i in 0..24u64 {
            let die = 45 + (18 * i as i32) / 23;
            trusted &= tr.step(
                &s(Some(43), Some(43), Some(die), Some(42), Some(7.0)),
                t(JUDGE + 5 + i * 5),
            );
        }
        assert!(
            trusted,
            "a lagging skin during a fast die rise is physics, not a fault: {}",
            tr.reason()
        );
    }

    #[test]
    fn a_power_step_down_with_a_lagging_die_is_not_a_stuck_skin() {
        let mut tr = primed();
        for i in 0..6u64 {
            tr.step(
                &s(Some(43), Some(43), Some(63), Some(50), Some(14.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(tr.trusted(), "steady at 14 W: {}", tr.reason());
        // PL steps to 7 W; the die is hot and lags, so the INSTANT power would put the bound
        // above the skin and trip the vote.
        let mut trusted = true;
        for i in 0..6u64 {
            trusted &= tr.step(
                &s(Some(43), Some(43), Some(63), Some(50), Some(7.0)),
                t(JUDGE + 30 + i * 5),
            );
        }
        assert!(
            trusted,
            "a lagging die after a power step is not a fault: {}",
            tr.reason()
        );
    }

    /// TASKS r229 S1b: after a >21 W vendor spike the INSTANT power is back inside the
    /// envelope's domain while the die/power/VR lags still carry the spike. That is a domain
    /// RE-ENTRY transient (live 2026-12-09 11:38:45: 28 W -> 11.7 W, die 50, skin 30.15,
    /// `skin below the die envelope`), not a stuck sensor. The steady-state votes must stand
    /// down until the lag has had a full skin time constant to unwind.
    #[test]
    fn a_domain_reentry_with_a_lagged_die_does_not_trip_the_steady_state_votes() {
        let mut tr = primed();
        hold(
            &mut tr,
            &s(Some(34), Some(34), Some(60), Some(45), Some(15.0)),
            JUDGE,
            JUDGE + 300,
        );
        assert!(
            tr.trusted(),
            "the in-domain warm-up is healthy: {}",
            tr.reason()
        );
        // 8T/performance-shaped spike: outside the fit, so the vote is already skipped here.
        hold(
            &mut tr,
            &s(Some(30), Some(30), Some(78), Some(51), Some(28.0)),
            JUDGE + 300,
            JUDGE + 540,
        );
        assert!(
            tr.trusted(),
            "the spike itself is out of domain: {}",
            tr.reason()
        );
        // Back to ~15 W INSTANT; the lags still remember 28 W / die 78.
        let mut trusted = true;
        for i in 0..24u64 {
            trusted &= tr.step(
                &s(Some(30), Some(30), Some(55), Some(48), Some(15.0)),
                t(JUDGE + 540 + i * 5),
            );
        }
        assert!(
            trusted,
            "instant power inside the domain with a lagged die is re-entry, not a fault: {}",
            tr.reason()
        );
    }

    /// TASKS r233 S1: a 1-2 s vendor excursion that the 5 s AVERAGE hides (r232: 1 s RAPL
    /// 22-28 W, `sv` power ~17 W) must still arm the domain hold-off. Without the peak the
    /// lagged die (from the 16 W load) trips `skin below the die envelope` ~50 s later.
    #[test]
    fn a_short_spike_hidden_by_the_average_still_holds_off_the_steady_state_votes() {
        let mut tr = primed();
        // 16 W load, warm skin, lagged die settles high.
        hold(
            &mut tr,
            &s(Some(34), Some(34), Some(60), Some(45), Some(16.0)),
            JUDGE,
            JUDGE + 300,
        );
        assert!(tr.trusted(), "the 16 W warm-up is healthy: {}", tr.reason());
        // One tick carries the 1 s peak of a 28 W excursion but an average of 16 W.
        let mut spike = s(Some(34), Some(34), Some(60), Some(45), Some(16.0));
        spike.power_peak_w = Some(28.0);
        assert!(
            tr.step(&spike, t(JUDGE + 300)),
            "the spike tick itself must not trip: {}",
            tr.reason()
        );
        // Load ends; the skin cools under the fan while die/power lags still carry the heat.
        let mut trusted = true;
        for i in 0..30u64 {
            trusted &= tr.step(
                &s(Some(30), Some(30), Some(58), Some(45), Some(16.0)),
                t(JUDGE + 305 + i * 5),
            );
        }
        assert!(
            trusted,
            "a spike the average hid is a re-entry transient, not a stuck skin: {}",
            tr.reason()
        );
    }

    /// TASKS r233 S1: the hold-off covers the whole lag settling, not just one tau. Even
    /// past 137 s the lagged die can still be high; a slow re-entry must not trip.
    #[test]
    fn a_spike_reentry_past_one_tau_still_does_not_trip_on_a_lagged_die() {
        let mut tr = primed();
        hold(
            &mut tr,
            &s(Some(34), Some(34), Some(62), Some(46), Some(16.0)),
            JUDGE,
            JUDGE + 300,
        );
        let mut spike = s(Some(34), Some(34), Some(62), Some(46), Some(16.0));
        spike.power_peak_w = Some(28.0);
        tr.step(&spike, t(JUDGE + 300));
        // 200 s (> one tau) of a still-high lagged die and a cooled skin.
        let mut trusted = true;
        for i in 0..40u64 {
            trusted &= tr.step(
                &s(Some(29), Some(29), Some(56), Some(44), Some(15.0)),
                t(JUDGE + 305 + i * 5),
            );
        }
        assert!(
            trusted,
            "past one tau the lag is still unwinding, not a fault: {}",
            tr.reason()
        );
    }

    /// TASKS r238 S2: a tick without a power sample has no `power_lag`, so the envelope
    /// comparison cannot happen; it must not count as `judged` (nor as `eligible`).
    #[test]
    fn die_vote_counts_need_both_lags() {
        // A FRESH trust: the very first samples already have no power, so `power_lag` is
        // never seeded (a warm-up with power would leave a persistent lag behind).
        let mut tr = SkinTrust::new();
        let mut no_power = s(Some(33), Some(33), Some(55), Some(45), None);
        no_power.fan_duty_pct = Some(30.0);
        for i in 0..40u64 {
            tr.step(&no_power, t(i * 5));
        }
        assert_eq!(
            tr.die_vote_counts(),
            (0, 0, 0),
            "without a power lag nothing was judged"
        );
    }

    /// TASKS r237 S1: coverage counters must describe only ticks where the die vote COULD run.
    #[test]
    fn die_vote_coverage_counts_only_eligible_ticks() {
        // Idle + released: never eligible.
        let mut tr = primed();
        let mut idle = s(Some(30), Some(30), Some(40), Some(40), Some(2.0));
        idle.idle_released = true;
        for i in 0..10u64 {
            tr.step(&idle, t(JUDGE + i * 5));
        }
        assert_eq!(
            tr.die_vote_counts(),
            (0, 0, 0),
            "idle ticks are not eligible"
        );

        // Outside the power domain (28 W): not eligible either.
        let mut tr = primed();
        for i in 0..10u64 {
            tr.step(
                &s(Some(30), Some(30), Some(70), Some(50), Some(28.0)),
                t(JUDGE + i * 5),
            );
        }
        assert_eq!(
            tr.die_vote_counts(),
            (0, 0, 0),
            "out-of-power-domain ticks are not eligible"
        );

        // Eligible + steady die -> judged.
        let mut tr = primed();
        for i in 0..10u64 {
            tr.step(
                &s(Some(33), Some(33), Some(55), Some(45), Some(15.0)),
                t(JUDGE + i * 5),
            );
        }
        let (eligible, skipped, judged) = tr.die_vote_counts();
        assert!(
            eligible >= 8 && judged >= 8 && skipped == 0,
            "{eligible}/{skipped}/{judged}"
        );

        // Eligible + bursty die -> skipped (and trust holds).
        let mut tr = primed();
        let mut trusted = true;
        for i in 0..20u64 {
            let die = if i % 2 == 0 { 45 } else { 80 };
            trusted &= tr.step(
                &s(Some(32), Some(32), Some(die), Some(45), Some(16.0)),
                t(JUDGE + i * 5),
            );
        }
        let (eligible, skipped, judged) = tr.die_vote_counts();
        assert!(trusted, "bursty die must not trip: {}", tr.reason());
        // The very first sample has only one die point (spread 0), so at most one judged tick.
        assert!(
            eligible >= 15 && skipped >= 15 && judged <= 1,
            "{eligible}/{skipped}/{judged}"
        );
    }

    /// TASKS r236 field trip (2026-12-10 06:27:22, real use): at 16-17 W the die burst
    /// between ~44 and ~81 C every few seconds (PL never exceeded 17 W), the fan held the
    /// skin at ~32 C, and the die envelope -- a STEADY-STATE relation -- judged the bursty
    /// lagged die anyway. A non-steady die must skip the die envelope vote (NOT JUDGED),
    /// exactly like an out-of-domain VR does.
    #[test]
    fn a_bursty_die_skips_the_die_envelope_vote() {
        let mut tr = primed();
        let before = tr.die_vote_counts().1;
        let mut trusted = true;
        for i in 0..40u64 {
            // die swings between 45 and 80 every tick; skin is held by the fan at 32.
            let die = if i % 2 == 0 { 45 } else { 80 };
            trusted &= tr.step(
                &s(Some(32), Some(32), Some(die), Some(45), Some(16.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(
            trusted,
            "a bursty die is not a steady-state envelope test: {}",
            tr.reason()
        );
        assert!(
            tr.die_vote_counts().1 > before + 30,
            "bursty-die ticks must be counted as NOT JUDGED"
        );
    }

    /// The same skin with a STEADY hot die must still trip: the skip above must not become a
    /// blind spot for a genuinely stuck-low sensor.
    #[test]
    fn a_bursty_die_skip_still_trips_on_a_steady_hot_die() {
        let mut tr = primed();
        let mut trusted = true;
        for i in 0..8u64 {
            trusted &= tr.step(
                &s(Some(30), Some(30), Some(70), Some(45), Some(15.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(!trusted, "a steady hot die must still trip");
        assert_eq!(tr.reason(), "skin below the die envelope");
    }

    /// TASKS r235 S1: the r234a shape. VR 45.8 / skin 29.15 / die 55 / 17 W. The die envelope
    /// says the skin is consistent (bound 25.6); the VR fit is out of its measured validity at
    /// this VR, so it must be SKIPPED (not a pass, not a trip) and trust must hold.
    #[test]
    fn the_r234a_domain_shape_skips_the_vr_vote_outside_its_validity() {
        let mut tr = primed();
        let before = tr.vr_out_of_domain_ticks();
        let mut trusted = true;
        for i in 0..12u64 {
            trusted &= tr.step(
                &s(Some(29), Some(29), Some(55), Some(46), Some(17.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(
            trusted,
            "a high-VR load shape is outside the fit's validity, not a fault: {}",
            tr.reason()
        );
        assert!(
            tr.vr_out_of_domain_ticks() > before + 10,
            "the high-VR ticks must be counted as NOT JUDGED, not silently passed"
        );
    }

    /// TASKS r235 S1: the r227-like shape (VR 48.95 / skin 27.25 / die 37 / 3.87 W). Same
    /// reason: high VR is outside the fit's validity; the die envelope is consistent here.
    #[test]
    fn the_r227_shape_skips_the_vr_vote_outside_its_validity() {
        let mut tr = primed();
        let mut trusted = true;
        for i in 0..12u64 {
            trusted &= tr.step(
                &s(Some(27), Some(27), Some(37), Some(49), Some(4.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(
            trusted,
            "the r227 re-entry shape must not trip on the high-VR fit: {}",
            tr.reason()
        );
    }

    /// TASKS r235 review: the peak input must never be fabricated. Missing peak data uses the
    /// average (no spike detection, but no invented value); a REAL sampled `0.0` stays `0.0`
    /// and is a different state from "unavailable".
    #[test]
    fn the_domain_power_never_fabricates_a_peak() {
        let mut s = s(Some(30), Some(30), Some(55), Some(45), Some(17.0));
        assert_eq!(domain_power(&s), Some(17.0), "no peak data -> the average");
        s.power_peak_w = Some(0.0);
        assert_eq!(
            domain_power(&s),
            Some(17.0),
            "a sampled 0 W peak is still 0 W"
        );
        s.power_peak_w = Some(28.0);
        assert_eq!(domain_power(&s), Some(28.0), "the peak wins when higher");
        s.power_w = None;
        assert_eq!(
            domain_power(&s),
            Some(28.0),
            "peak survives a missing average"
        );
        s.power_peak_w = None;
        assert_eq!(domain_power(&s), None, "nothing known -> None, not 0");
    }

    /// TASKS r235 S1: inside the validity domain a genuinely stuck-low skin must still trip
    /// through the VR vote (the die envelope does not testify: die 45 / 15 W gives bound 16.5).
    #[test]
    fn a_low_vr_stuck_skin_still_trips() {
        let mut tr = primed();
        let mut trusted = true;
        for i in 0..8u64 {
            trusted &= tr.step(
                &s(Some(20), Some(20), Some(45), Some(40), Some(15.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(!trusted, "a stuck-low skin at low VR must trip");
        assert_eq!(tr.reason(), "skin below the VR envelope");
    }

    /// TASKS r235 S1: high VR + a hot die. The VR vote is skipped, but the die envelope must
    /// still catch the stuck-low skin; skipping VR must never disable the safety net.
    #[test]
    fn a_high_vr_stuck_skin_still_trips_on_the_die_envelope() {
        let mut tr = primed();
        let mut trusted = true;
        for i in 0..8u64 {
            trusted &= tr.step(
                &s(Some(30), Some(30), Some(70), Some(49), Some(15.0)),
                t(JUDGE + i * 5),
            );
        }
        assert!(!trusted, "the die envelope must still catch this");
        assert_eq!(tr.reason(), "skin below the die envelope");
    }

    #[test]
    fn a_manual_marker_wins_over_a_duty_that_matches_the_governor() {
        // H3: the same claim/duty pair is Continuous without the marker and Manual with it.
        assert_eq!(
            classify_fan_source(true, false, 20, "override:20", false),
            FanSource::Continuous
        );
        assert_eq!(
            classify_fan_source(true, false, 20, "override:20", true),
            FanSource::Manual
        );
        assert_eq!(
            classify_fan_source(false, false, 0, "auto:quiet", true),
            FanSource::Manual
        );
    }

    #[test]
    fn the_source_rules_keep_the_old_classification_without_the_marker() {
        // A positive override the governor did not write is manual.
        assert_eq!(
            classify_fan_source(true, false, 20, "override:30", false),
            FanSource::Manual
        );
        // While the release is pending the governor cannot claim the fan.
        assert_eq!(
            classify_fan_source(true, true, 20, "override:20", false),
            FanSource::Released
        );
        assert_eq!(
            classify_fan_source(true, false, 0, "auto:quiet", false),
            FanSource::Released
        );
        assert_eq!(
            classify_fan_source(false, false, 0, "auto:cool", false),
            FanSource::Ec
        );
        assert_eq!(
            classify_fan_source(false, false, 0, "override:50", false),
            FanSource::Manual
        );
    }
}
