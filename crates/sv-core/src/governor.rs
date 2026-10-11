//! The governor: a pure state machine plus a write ledger (DESIGN.md §4.2).
//!
//! `step` and `plan_action` are the exact ported semantics of the original
//! Python `sv.py`, but typed. Keeping them as free functions with no hidden
//! state makes them replayable and directly testable against the Python oracle
//! (DESIGN.md §6 Phase 1).

use crate::model::{BootTime, Curve, Observed, PowerLimits, Spp, Transition, Verdict};
use std::collections::BTreeSet;

/// Governor tuning parameters (defaults match the deployed `sv.py`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    /// °C — at or above this, go to `Cool` immediately.
    pub high: i32,
    /// °C — at or below this, start/continue the cold timer.
    pub low: i32,
    /// °C — only `>= low + reset_band` breaks the cold timer (sampling-noise guard).
    pub reset_band: i32,
    /// Seconds of sustained cold required before `Quiet`.
    pub quiet_hold: u64,
    /// Seconds between samples.
    pub interval: u64,
    /// A tick gap larger than this means suspend/resume (reset timer + reassert).
    pub gap_reset: u64,
    /// Heartbeat period when `desired == Cool` and it is warm (danger direction).
    pub reassert_cool: u64,
    /// Heartbeat period otherwise (safe direction).
    pub reassert_quiet: u64,
    /// Cold-boot compensation points, seconds after the EC lifecycle began.
    pub bootstrap_at: Vec<u64>,
    /// How often to re-send custom power limits, in seconds (Stage A4).
    ///
    /// Custom PL needs its own heartbeat because its clobber sources are not all
    /// visible to the curve logic: a power-mode switch (`REPL`) and a wake both
    /// reset `0xCA`/`0xCB`, and after a *short* s2idle cycle neither the
    /// resume-gap detector nor a claim comparison notices (measured: ROADMAP §7).
    /// Re-sending is idempotent and costs two ACPI writes, so this can be much
    /// tighter than the curve heartbeat. Only used when `pl_watts` is set.
    pub pl_reassert: u64,
    /// How often the closed loop may move the power limit, in seconds (Stage B).
    ///
    /// The plant's time constant is 2-8 s (measured, `ROADMAP §10`), so 20 s is
    /// 3-10 tau: slow enough never to fight the plant, fast enough to track a load.
    /// Only used when `pl_target_c` is set.
    pub pl_step_interval: u64,
    /// Skin safety gate in °C (TASKS T8 / SKIN-THERMAL §12.1-2): at or above this skin
    /// temperature the governor must never rest on `quiet`, whatever the package-temperature
    /// policy wants. `quiet` was measured 12.9 °C hotter than `cool` at 20 W (§6.4), which
    /// put the skin at 48.23 °C -- past the 46 °C hard line. `None` (the default) leaves the
    /// gate off, so the ported behaviour is unchanged until an operator opts in.
    pub skin_gate_c: Option<i32>,
    /// Skin-first policy (TASKS T8): when true the hysteresis runs on `max(skin1,skin2)`
    /// against the tier's target +- dead-band instead of the package temperature. `false`
    /// (the default) keeps the ported v1 behaviour exactly.
    pub skin_first: bool,
    /// Skin hysteresis band in °C ([`DEFAULT_SKIN_BAND_C`]): MUST exceed the fan's quiet<->cool
    /// skin swing or the 1-bit actuator limit-cycles.
    pub skin_band_c: i32,
    /// Die reflex in °C ([`DIE_REFLEX_C`]).
    pub die_reflex_c: i32,
    /// Nominal ambient in °C ([`DEFAULT_AMBIENT_REF_C`]); the reference for [`ambient_bias`].
    pub ambient_ref_c: i32,
    /// Ambient bias strength in percent ([`DEFAULT_AMBIENT_GAIN_PCT`]); 0 = no bias.
    pub ambient_gain_pct: i32,
}

/// Default tunables (DESIGN.md §4.2). Named so the compile-time invariant below
/// actually tracks them (previously the assert used literals and could drift).
pub const DEFAULT_HIGH: i32 = 50;
/// See [`DEFAULT_HIGH`].
pub const DEFAULT_LOW: i32 = 40;
/// See [`DEFAULT_HIGH`].
pub const DEFAULT_RESET_BAND: i32 = 3;

impl Default for Params {
    fn default() -> Self {
        Self {
            high: DEFAULT_HIGH,
            low: DEFAULT_LOW,
            reset_band: DEFAULT_RESET_BAND,
            quiet_hold: 180,
            interval: 5,
            gap_reset: 30,
            reassert_cool: 300,
            reassert_quiet: 1800,
            bootstrap_at: vec![45, 180],
            pl_reassert: 60,
            pl_step_interval: 20,
            skin_gate_c: None,
            skin_first: false,
            skin_band_c: DEFAULT_SKIN_BAND_C,
            die_reflex_c: DIE_REFLEX_C,
            ambient_ref_c: DEFAULT_AMBIENT_REF_C,
            ambient_gain_pct: DEFAULT_AMBIENT_GAIN_PCT,
        }
    }
}

impl Params {
    /// Validate the tunables, returning **all** problems (empty = OK).
    ///
    /// Config values are operator-supplied, so a typo must fail loudly rather
    /// than silently produce a write storm. The dangerous shapes are:
    /// * `gap_reset == 0` (or `< interval`): every adjacent tick looks like a
    ///   suspend/resume, forcing a re-assert write each tick;
    /// * `reassert_cool == 0` / `reassert_quiet == 0`: the heartbeat fires every
    ///   tick instead of every few minutes;
    /// * `interval == 0`: a busy loop;
    /// * `low + reset_band > high` (or `high <= low`): breaks the hysteresis
    ///   invariant the compile-time assert enforces for the defaults;
    /// * `bootstrap_at` not strictly ascending: a later point can fire first.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.interval == 0 {
            errors.push("interval must be > 0 (else the loop is a busy loop)".to_owned());
        }
        if self.gap_reset == 0 {
            errors.push(
                "gap_reset must be > 0 (else every tick looks like a resume and \
                 forces a write each tick)"
                    .to_owned(),
            );
        } else if self.gap_reset < self.interval {
            errors.push(format!(
                "gap_reset ({}) must be >= interval ({}) (else every tick looks like a resume)",
                self.gap_reset, self.interval
            ));
        }
        if self.reassert_cool == 0 {
            errors.push(
                "reassert_cool must be > 0 (else the danger-direction heartbeat \
                 fires every tick)"
                    .to_owned(),
            );
        }
        if self.reassert_quiet == 0 {
            errors.push(
                "reassert_quiet must be > 0 (else the safe-direction heartbeat \
                 fires every tick)"
                    .to_owned(),
            );
        }
        if self.pl_reassert == 0 {
            errors.push(
                "pl_reassert must be > 0 (else the power-limit heartbeat fires every tick)"
                    .to_owned(),
            );
        } else if self.pl_reassert < self.interval {
            errors.push(format!(
                "pl_reassert ({}) must be >= interval ({}) (else the power-limit \
                 heartbeat fires every tick)",
                self.pl_reassert, self.interval
            ));
        }
        if self.pl_step_interval == 0 {
            errors.push(
                "pl_step_interval must be > 0 (else the closed loop moves every tick)".to_owned(),
            );
        } else if self.pl_step_interval < self.interval {
            errors.push(format!(
                "pl_step_interval ({}) must be >= interval ({}) (else the closed loop \
                 moves every tick)",
                self.pl_step_interval, self.interval
            ));
        }
        if self.high <= self.low {
            errors.push(format!("high ({}) must be > low ({})", self.high, self.low));
        } else if self.low.saturating_add(self.reset_band) > self.high {
            errors.push(format!(
                "low + reset_band ({} + {}) must be <= high ({}); otherwise the \
                 noise dead-zone overlaps the danger threshold",
                self.low, self.reset_band, self.high
            ));
        }
        if self.bootstrap_at.windows(2).any(|w| w[0] >= w[1]) {
            errors.push(format!(
                "bootstrap_at {:?} must be strictly ascending (a later point could \
                 otherwise fire before an earlier one)",
                self.bootstrap_at
            ));
        }
        if let Some(gate) = self.skin_gate_c {
            if !(1..=60).contains(&gate) {
                errors.push(format!(
                    "skin_gate_c ({gate}) must be in 1..=60 C (unset it to disable the gate)"
                ));
            }
        }
        if self.skin_band_c <= 0 {
            errors.push("skin_band_c must be > 0 (a band of 0 would flap every tick)".to_owned());
        }
        if !(60..=110).contains(&self.die_reflex_c) {
            errors.push(format!(
                "die_reflex_c ({}) must be in 60..=110 C",
                self.die_reflex_c
            ));
        }
        if !(0..=200).contains(&self.ambient_gain_pct) {
            errors.push(format!(
                "ambient_gain_pct ({}) must be in 0..=200",
                self.ambient_gain_pct
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

// Compile-time sanity: the dead-zone band must not overlap the danger threshold.
// (`Params::validate` enforces the same invariant for operator-supplied config.)
#[allow(clippy::assertions_on_constants)] // this is a deliberate compile-time check
const _: () = assert!(DEFAULT_LOW + DEFAULT_RESET_BAND <= DEFAULT_HIGH);

/// The cold-boot compensation schedule (issue #12, erratum B6).
///
/// Bound to the **EC/executor lifecycle**: [`Bootstrap::reset`] is called
/// whenever the executor (re)starts or reports `EcInitialized`, not merely when
/// the governor itself starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bootstrap {
    origin: BootTime,
    done: BTreeSet<u64>,
}

impl Bootstrap {
    #[must_use]
    pub fn new(origin: BootTime) -> Self {
        Self {
            origin,
            done: BTreeSet::new(),
        }
    }

    /// Rebasing the schedule for a fresh EC lifecycle (B6).
    pub fn reset(&mut self, now: BootTime) {
        self.origin = now;
        self.done.clear();
    }

    /// The earliest not-yet-completed bootstrap point that is due, if any.
    #[must_use]
    pub fn due(&self, now: BootTime, points: &[u64]) -> Option<u64> {
        due_bootstrap(now, self.origin, &self.done, points)
    }

    /// Mark a point complete so it never fires again.
    pub fn mark_done(&mut self, at: u64) {
        self.done.insert(at);
    }
}

/// In-memory write ledger (DESIGN.md §4.2). No persistence: a restart returns
/// to the safe baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ledger {
    /// The curve the policy currently wants.
    pub desired: Curve,
    /// When the continuous "not hot" window began, if it is running.
    pub cold_since: Option<BootTime>,
    /// Cold-boot compensation bookkeeping (B6).
    pub bootstrap: Bootstrap,
}

impl Ledger {
    /// A fresh ledger wanting `desired` from `start`.
    #[must_use]
    pub fn new(start: BootTime, desired: Curve) -> Self {
        Self {
            desired,
            cold_since: None,
            bootstrap: Bootstrap::new(start),
        }
    }
}

/// The owner of a [`Ledger`] and its [`Params`].
#[derive(Clone, Debug)]
pub struct Governor {
    pub params: Params,
    pub ledger: Ledger,
}

impl Governor {
    #[must_use]
    pub fn new(now: BootTime, desired: Curve, params: Params) -> Self {
        Self {
            params,
            ledger: Ledger::new(now, desired),
        }
    }

    /// Advance the temperature policy by one sample.
    pub fn step(&mut self, t: Option<i32>, now: BootTime) -> Vec<Transition> {
        step(&mut self.ledger, t, now, &self.params)
    }

    /// Resume-gap handling: break the cold timer; the caller forces a reassert.
    pub fn note_gap(&mut self) {
        self.ledger.cold_since = None;
    }

    /// Pending cold-boot point for this tick, if any.
    #[must_use]
    pub fn due_bootstrap(&self, now: BootTime) -> Option<u64> {
        self.ledger.bootstrap.due(now, &self.params.bootstrap_at)
    }

    /// Heartbeat period for the current desire and temperature.
    #[must_use]
    pub fn reassert_period(&self, t: Option<i32>) -> u64 {
        reassert_period(self.ledger.desired, t, &self.params)
    }
}

/// Pure transition function, ported 1:1 from the Python `step`.
///
/// Returns the transitions that happened this round (empty for the common
/// steady case). The [[`Ledger`]] is mutated in place, mirroring the original
/// `(new_desired, new_cold_since, event)` triple.
pub fn step(l: &mut Ledger, t: Option<i32>, now: BootTime, p: &Params) -> Vec<Transition> {
    let Some(t) = t else {
        // Sensor missing: skipping the temp policy makes the heartbeat period
        // conservative (see `reassert_period`), which is the safe direction.
        return Vec::new();
    };
    let mut events = Vec::new();
    if t >= p.high {
        if l.desired != Curve::Cool {
            l.desired = Curve::Cool;
            events.push(Transition::ToCool);
        }
        l.cold_since = None;
    } else if t <= p.low {
        match (l.desired, l.cold_since) {
            (Curve::Quiet, _) => {}
            (_, None) => {
                l.cold_since = Some(now);
                events.push(Transition::QuietStart);
            }
            (_, Some(s)) if now.saturating_since(s) >= p.quiet_hold => {
                l.desired = Curve::Quiet;
                events.push(Transition::ToQuiet);
            }
            _ => {}
        }
    } else if t >= p.low.saturating_add(p.reset_band) {
        // Clearly warming: break the continuous cold window.
        l.cold_since = None;
    } else {
        // Noise dead-zone: deliberately keep `cold_since` (anti-flap).
    }
    events
}

/// Why a bootstrap point was (or was not) consumed this round.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BootstrapDisposition {
    /// No bootstrap pending.
    None,
    /// A bootstrap point applies to this round; record it done **only if the
    /// write succeeds**.
    Attempt(u64),
    /// User manual override consumed the point without writing (A6): we never
    /// replay it later, so clearing the override cannot trigger a surprise write.
    Consumed(u64),
}

/// Pure action decision (DESIGN.md §4.2), ported 1:1 from Python `plan_action`.
///
/// The verdict is paired with the bootstrap disposition so the caller knows
/// whether to mark a point done, and only after a successful write.
#[must_use]
pub fn plan_action(
    observed: Observed,
    desired: Curve,
    boot: Option<u64>,
    external: bool,
) -> (Verdict, BootstrapDisposition) {
    if let Observed::Manual(_) = observed {
        return match boot {
            Some(at) => (Verdict::Yield, BootstrapDisposition::Consumed(at)),
            None => (Verdict::Yield, BootstrapDisposition::None),
        };
    }
    if let Some(at) = boot {
        return (Verdict::Apply(desired), BootstrapDisposition::Attempt(at));
    }
    if external {
        return (Verdict::Reassert(desired), BootstrapDisposition::None);
    }
    if observed.differs_from(desired) {
        return (Verdict::Apply(desired), BootstrapDisposition::None);
    }
    (Verdict::Noop, BootstrapDisposition::None)
}

/// The earliest bootstrap point due at `now`, or `None` (ported from Python
/// `due_bootstrap`). Points fire once; a delayed loop catches up one per round.
#[must_use]
pub fn due_bootstrap(
    now: BootTime,
    origin: BootTime,
    done: &BTreeSet<u64>,
    points: &[u64],
) -> Option<u64> {
    let elapsed = now.saturating_since(origin);
    points
        .iter()
        .copied()
        .find(|at| !done.contains(at) && elapsed >= *at)
}

/// Asymmetric heartbeat period (DESIGN.md §4.2): tighten when the danger
/// direction (`Cool` while warm or blind), relax otherwise.
#[must_use]
pub fn reassert_period(desired: Curve, t: Option<i32>, p: &Params) -> u64 {
    if desired == Curve::Cool && (t.is_none() || t.unwrap_or(0) >= p.low) {
        p.reassert_cool
    } else {
        p.reassert_quiet
    }
}

/// Closed-loop power-limit control parameters (ROADMAP Stage B).
///
/// The loop holds the package temperature at [`Self::target_c`] by moving the custom
/// power limits, which makes the **target temperature the performance/quiet knob**: a
/// cool target buys quiet and battery, a hot target buys performance. That is exactly
/// the axis upstream cannot address (it has one fixed firmware limit and no read path).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlControl {
    /// Package temperature the loop holds, in whole °C.
    pub target_c: i32,
    /// No write while `|t - target| <= deadband_c` (anti-flap; the heartbeat re-sends).
    pub deadband_c: i32,
    /// Largest change per control interval, in whole watts (the "one register, one
    /// step" discipline from `REVIEW §7` applied to a closed loop).
    pub max_step_w: u8,
    /// At or above this temperature, drop to the envelope floor immediately,
    /// regardless of the dead-band. The system-level thermal sentinel owns the
    /// curve; this is the power-cap reflex underneath it.
    pub ceiling_c: i32,
    /// The cap the loop **recovers to** when the machine is cool, and never exceeds.
    ///
    /// This is what keeps the loop a *restriction* rather than a performance seeker:
    /// with a pure "hold the target" law, an idle machine (whose temperature never
    /// reaches the target) would walk the cap up to the envelope maximum and sit
    /// there, spending power and leaving a load spike unmitigated until the next tick.
    pub baseline_w: u8,
}

impl PlControl {
    /// Validate the control parameters, returning **all** problems (empty = OK).
    ///
    /// A closed loop whose target sits outside the reachable range would saturate
    /// against a limit and silently do nothing useful, so that is a startup error
    /// rather than a surprise.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.deadband_c < 0 {
            errors.push("pl_deadband_c must be >= 0".to_owned());
        }
        if self.max_step_w == 0 {
            errors.push("pl_max_step_w must be > 0 (else the loop can never move)".to_owned());
        }
        if self.max_step_w > PowerLimits::MAX_WATTS - PowerLimits::MIN_WATTS {
            errors.push(format!(
                "pl_max_step_w ({}) must be <= the envelope span ({} W)",
                self.max_step_w,
                PowerLimits::MAX_WATTS - PowerLimits::MIN_WATTS
            ));
        }
        if self.ceiling_c <= self.target_c {
            errors.push(format!(
                "pl_ceiling_c ({}) must be > pl_target_c ({}) (else the reflex fires \
                 on every tick)",
                self.ceiling_c, self.target_c
            ));
        }
        if !(PowerLimits::MIN_WATTS..=PowerLimits::MAX_WATTS).contains(&self.baseline_w) {
            errors.push(format!(
                "pl_baseline_w ({}) must be inside the envelope [{}, {}] W",
                self.baseline_w,
                PowerLimits::MIN_WATTS,
                PowerLimits::MAX_WATTS
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Per-tier skin targets in °C (SKIN-THERMAL §12.1-3), indexed power-saver / balanced /
/// performance.
pub const SKIN_TARGETS_C: [i32; 3] = [38, 41, 44];
/// The skin dead-band in °C around the target (SKIN-THERMAL §12.1-8).
pub const SKIN_DEADBAND_C: i32 = 2;

/// The skin target for a user tier (TASKS T8 / SKIN-THERMAL §12.1-3).
#[must_use]
pub fn skin_target_c(tier: Spp) -> i32 {
    match tier {
        Spp::PowerSaver => SKIN_TARGETS_C[0],
        Spp::Balanced => SKIN_TARGETS_C[1],
        Spp::Performance => SKIN_TARGETS_C[2],
    }
}

/// VR pressure / hard / room lines in °C (SKIN-THERMAL §12.1-4, §6.3). The fan barely moves
/// VR, so PL is the VR constraint's only actuator. The 3 °C gap between [`VR_ROOM_C`] and
/// [`VR_PRESSURE_C`] is the DEAD-BAND -- without it a VR hovering at the line jitters the cap
/// +-1 W every step (a ceiling/floor oscillator, not a regulator).
pub const VR_PRESSURE_C: i32 = 50;
/// See [`VR_PRESSURE_C`].
pub const VR_ROOM_C: i32 = 47;
/// See [`VR_PRESSURE_C`].
pub const VR_HARD_C: i32 = 52;
/// Die pressure / hard / room lines in °C for the envelope loop.
pub const DIE_PRESSURE_C: i32 = 88;
/// See [`DIE_PRESSURE_C`].
pub const DIE_HARD_C: i32 = 92;
/// See [`DIE_PRESSURE_C`].
pub const DIE_ROOM_C: i32 = 85;

/// One step of the VR/die-targeted PL envelope loop (SKIN-THERMAL §12.1-4).
///
/// The tier envelope is the CEILING; VR and the die pull it down (the fan cannot move VR, so
/// PL is the VR/die constraint's only actuator -- §10.5). Room -> the full ceiling; pressure
/// -> step down; hard -> the floor. A missing reading never RAISES the cap (fail-safe).
#[must_use]
pub fn pl_envelope_step(
    ceiling_w: u8,
    current_w: u8,
    vr_c: Option<i32>,
    die_c: Option<i32>,
    floor_w: u8,
) -> u8 {
    let floor = floor_w.min(ceiling_w);
    let clamp = |w: u8| w.max(floor).min(ceiling_w);
    if vr_c.is_some_and(|v| v >= VR_HARD_C) || die_c.is_some_and(|d| d >= DIE_HARD_C) {
        // Graded, not a cliff: dropping straight to the floor starves the package (measured
        // 3.9 W for ~2 min) and then the room rule jumps straight back -- a 3 W <-> ceiling
        // bang-bang. Step down hard, but keep a working cap.
        return clamp(current_w.saturating_sub(3));
    }
    if vr_c.is_some_and(|v| v >= VR_PRESSURE_C) || die_c.is_some_and(|d| d >= DIE_PRESSURE_C) {
        return clamp(current_w.saturating_sub(1));
    }
    // Room: step UP by one, do NOT jump to the ceiling -- a full-width jump overshoots the VR
    // line and the hard reflex then slams it back down (the oscillator this loop had).
    let room = vr_c.is_some_and(|v| v <= VR_ROOM_C) && die_c.is_some_and(|d| d <= DIE_ROOM_C);
    if room {
        return clamp(current_w.saturating_add(1));
    }
    clamp(current_w)
}

/// The dead band around the tier's skin target for the PL margin term (SKIN-THERMAL §11.3).
pub const PL_SKIN_DEADBAND_C: i32 = 2;

/// The prudential CONTINUOUS power cap in watts (SKIN-THERMAL §9.3): the tier envelope above it
/// is granted as short-term headroom only, because the VRM's long-term stress cannot be measured.
pub const PL_CONTINUOUS_CEILING_W: u8 = 15;

/// The tier envelope and skin target the PL margin term works inside (SKIN-THERMAL §11.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlSkinCfg {
    /// The tier's skin target in °C.
    pub target_c: i32,
    /// Hold inside this band around the target (the skin is slow; a tight band chases noise).
    pub deadband_c: i32,
    /// The tier envelope's ceiling in watts.
    pub ceiling_w: u8,
    /// The executor's safe envelope floor in watts.
    pub floor_w: u8,
}

/// The skin-margin term on top of the VR/die envelope (SKIN-THERMAL §11.3, STAPM-style).
///
/// Inside the tier envelope the skin gates how high the cap may run: a comfortable skin lets it
/// step up (so the VR/die room rule stops being the only brake), a skin at or above its target
/// steps it down. Safety first: a pressured VR/die is never raised through, and a missing -- or
/// rejected (untrusted) -- skin contributes nothing, so the cap is never raised on no evidence.
#[must_use]
pub fn pl_skin_step(
    prev_w: u8,
    skin_c: Option<i32>,
    vr_c: Option<i32>,
    die_c: Option<i32>,
    cfg: &PlSkinCfg,
) -> u8 {
    let floor = cfg.floor_w.min(cfg.ceiling_w);
    let clamp = |w: u8| w.max(floor).min(cfg.ceiling_w);
    let Some(skin) = skin_c else {
        return clamp(prev_w);
    };
    if skin >= cfg.target_c {
        return clamp(prev_w.saturating_sub(1));
    }
    let pressured =
        vr_c.is_some_and(|v| v >= VR_PRESSURE_C) || die_c.is_some_and(|d| d >= DIE_PRESSURE_C);
    if !pressured && skin <= cfg.target_c - cfg.deadband_c {
        return clamp(prev_w.saturating_add(1));
    }
    clamp(prev_w)
}

/// Continuous-fan control parameters (SKIN-THERMAL §12 Stage 2; 0x77 / `_FSL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanDutyCfg {
    /// Quietest duty that still moves air (the idle floor).
    pub duty_min: u8,
    /// The cap for the comfort controller (below 100 so the safety override is distinct).
    pub duty_max: u8,
    /// The skin target in °C.
    pub target_c: i32,
    /// Hold the duty while the error is within this many °C -- stops the duty chattering on the
    /// 1-degree quantisation of the skin reading (measured: 0<->5 % at ~43/h at the target).
    pub deadband_c: i32,
    /// Proportional gain in duty-percent per °C of error.
    pub kp_pct_c: i32,
    /// Slew limit in duty-percent per step (keeps the fan's acoustics sane).
    pub rate_pct: u8,
    /// Die target in °C: the die is the FAST, load-following constraint (SKIN-THERMAL §6.3),
    /// so it must enter the proportional term, not only the 100 % override.
    pub die_target_c: i32,
    /// Divisor turning die-error into an equivalent skin-error (die °C per skin °C).
    pub die_scale: i32,
}

/// The continuous fan duty in percent (SKIN-THERMAL §12 Stage 2): replaces the 1-bit curve
/// hysteresis with a P controller so the skin settles on the target and the fan is quiet at
/// idle -- what a 2-curve `0x79` cannot do.
///
/// Safety first (measured: killing the writer leaves the EC holding `_FSL`, so the fan is a
/// hard, persistent actuator): `die >= DIE_HARD_C` or `skin >= SKIN_HARD_LINE_C` -> 100 %; a
/// missing skin reading -> `duty_max` (more air is the safe direction); otherwise the
/// proportional demand, rate-limited toward it, clamped to `[duty_min, duty_max]`.
#[must_use]
pub fn fan_duty(skin_c: Option<i32>, die_c: Option<i32>, prev_duty: u8, cfg: &FanDutyCfg) -> u8 {
    if die_c.is_some_and(|d| d >= DIE_HARD_C) || skin_c.is_some_and(|s| s >= SKIN_HARD_LINE_C) {
        return 100;
    }
    let Some(skin) = skin_c else {
        return cfg.duty_max;
    };
    let lo = cfg.duty_min;
    let hi = cfg.duty_max.max(cfg.duty_min);
    // The error is the WORST of the slow (skin, comfort) and the fast (die, load-following)
    // constraints -- a short burst raises the fan on the die before the skin has moved.
    let skin_err = skin - cfg.target_c;
    let die_err = die_c.map_or(0, |d| (d - cfg.die_target_c) / cfg.die_scale.max(1));
    let err = skin_err.max(die_err);
    // Hold inside the dead band: a ±deadband around the target stops the duty chattering on the
    // 1-degree quantisation of the skin reading (measured: 0<->5 % at ~43/h on the CF-SV1).
    if err.abs() <= cfg.deadband_c {
        return prev_duty.clamp(lo, hi);
    }
    let want = i32::from(lo) + cfg.kp_pct_c * err;
    let want = want.clamp(i32::from(lo), i32::from(hi));
    let rate = i32::from(cfg.rate_pct);
    let step = (want - i32::from(prev_duty)).clamp(-rate, rate);
    let next = i32::from(prev_duty) + step;
    next.clamp(i32::from(lo), i32::from(hi)) as u8
}

/// §12.1-7: the battery caps the envelope at this many watts (the tier's 10/15/20 W becomes
/// at most 10 W on battery). One constant for both the send path and the loop's ceiling, so
/// the loop state cannot claim more than the executor is allowed to apply (§10①).
pub const BATTERY_PL_CAP_W: u8 = 10;

/// The PL ceiling the envelope loop may actually command (§10①): the tier envelope, capped by
/// the battery. The loop's state must never exceed what `battery_envelope` will let through,
/// or its journal (and the cap it converges to) claims a wattage the executor never applies.
#[must_use]
pub const fn pl_loop_ceiling(tier_w: u8, on_battery: bool) -> u8 {
    if on_battery && tier_w > BATTERY_PL_CAP_W {
        BATTERY_PL_CAP_W
    } else {
        tier_w
    }
}

/// The `PowerLimits` the executor will ACTUALLY receive for an envelope value `w`
/// (SKIN-THERMAL §9.3 + §12.1-7): the continuous cap is held at
/// [`PL_CONTINUOUS_CEILING_W`] and the battery ceilings both at [`BATTERY_PL_CAP_W`]. One
/// source of truth, so the send path and the loop's journal agree on the applied value
/// (§10①/④).
#[must_use]
pub fn applied_pl_limits(w: u8, on_battery: bool) -> PowerLimits {
    let long = w.min(PL_CONTINUOUS_CEILING_W);
    let limits = PowerLimits::new(long, w).unwrap_or_else(|_| PowerLimits::clamped(w));
    battery_envelope(limits, on_battery)
}

/// §12.1-7: on battery the envelope is capped -- the tier's 10/15/20 W becomes at most 10 W.
///
/// Firmware still owns the battery's own state awareness (S0i3 etc.); this only stops *our*
/// cap from asking for more than the battery should sensibly give. Pure, so the clamp is
/// testable offline (the sysfs read stays in the daemon).
#[must_use]
pub fn battery_envelope(limits: PowerLimits, on_battery: bool) -> PowerLimits {
    if on_battery {
        PowerLimits::clamped(limits.pl1().min(BATTERY_PL_CAP_W))
    } else {
        limits
    }
}

/// The IEC 62368-1 hard line for a long-contact surface (SKIN-THERMAL §12.1-2), in °C.
pub const SKIN_HARD_LINE_C: i32 = 46;
/// The die reflex (SKIN-THERMAL §12.1-8): at or above this package temperature the curve is
/// pinned cool regardless of the skin.
pub const DIE_REFLEX_C: i32 = 92;
/// The default skin hysteresis band in °C. MUST exceed the fan's quiet<->cool skin swing
/// (measured +6.1 °C at 5 W and up to ~13 °C at 20 W); with a narrower band the 1-bit actuator
/// limit-cycles (measured: a ~450 s quiet<->cool cycle).
pub const DEFAULT_SKIN_BAND_C: i32 = 14;
/// Nominal ambient in °C: the reference for [`ambient_bias`].
pub const DEFAULT_AMBIENT_REF_C: i32 = 35;
/// Ambient bias strength in percent; `0` means the bias is off until tuned on the plant.
pub const DEFAULT_AMBIENT_GAIN_PCT: i32 = 0;

/// How far to RAISE the quiet edge for the environment (SKIN-THERMAL §12.1; risk R6/R8): in a
/// hotter ambient the governor should stay off `quiet` (use `cool`) more, and vice versa. The
/// offset is a fraction of the ambient deviation from nominal; `gain_pct` `0` (the default)
/// means no bias until it is tuned on the plant.
#[must_use]
pub fn ambient_quiet_bias(ambient_c: Option<i32>, ref_c: i32, gain_pct: i32) -> i32 {
    match ambient_c {
        Some(a) => (a - ref_c) * gain_pct / 100,
        None => 0,
    }
}

/// The skin-first hysteresis window (SKIN-THERMAL §12, revised 2026-10-09).
///
/// The fan is a 1-bit actuator with a large skin gain, so the band MUST be wider than that
/// swing or the loop limit-cycles. The window is anchored at the hard line and extends only
/// DOWNWARD, so its WIDTH is always `band_c` -- a per-tier target cannot hold a tight band with
/// this actuator, so the tiers differ through PL/EPP, not the curve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkinWindow {
    /// At or below this skin temperature `quiet` is allowed (after the dwell).
    pub low: i32,
    /// At or above this skin temperature the curve must be `cool` (the hard cap).
    pub high: i32,
}

impl SkinWindow {
    /// Build the window from the swing-derived band, the hard cap, and the quiet-edge bias.
    #[must_use]
    pub fn fixed(band_c: i32, hard_c: i32, quiet_bias_c: i32) -> Self {
        Self {
            low: hard_c - band_c.max(0) + quiet_bias_c,
            high: hard_c,
        }
    }
}

/// The skin-first inputs for one tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkinInputs {
    /// Hottest skin reading, if the executor can report it.
    pub skin_c: Option<i32>,
    /// Package temperature, if known.
    pub die_c: Option<i32>,
    /// The curve currently wanted (held inside the band / while cold).
    pub prev: Curve,
    /// When the continuous-cold window began, if it is running.
    pub cold_since: Option<BootTime>,
    /// Now.
    pub now: BootTime,
}

/// The single priority-ordered skin decision -- ONE rule for one actuator (risk R9). Returns
/// the curve to want and the (possibly updated) continuous-cold start.
///
/// Priority: **die reflex** > **window high (cool)** > **window low (quiet after the dwell)** >
/// **hold**. A missing skin reading fails SAFE: unknown wants cool, never quiet (risk R4).
#[must_use]
pub fn skin_desired(
    window: SkinWindow,
    i: SkinInputs,
    dwell_s: u64,
    die_reflex_c: i32,
) -> (Curve, Option<BootTime>) {
    if i.die_c.is_some_and(|d| d >= die_reflex_c) {
        return (Curve::Cool, None);
    }
    let Some(skin) = i.skin_c else {
        return (Curve::Cool, None);
    };
    if skin >= window.high {
        return (Curve::Cool, None);
    }
    if skin <= window.low {
        let since = i.cold_since.unwrap_or(i.now);
        if i.now.saturating_since(since) >= dwell_s {
            return (Curve::Quiet, Some(since));
        }
        return (i.prev, Some(since));
    }
    (i.prev, None)
}

/// The skin safety gate (TASKS T8 / SKIN-THERMAL §12.1-2): above `gate_c` the governor must
/// never rest on the eco (`quiet`) curve, whatever the package-temperature policy wants.
///
/// `quiet` was measured 12.9 °C hotter than `cool` at 20 W (SKIN-THERMAL §6.4), which put the
/// skin at 48.23 °C -- over the 46 °C hard line. The gate is the safety net, and it is
/// fail-safe: a missing skin reading (`None`) leaves the decision unchanged rather than
/// forcing a curve on no evidence.
#[must_use]
pub fn quiet_gate(desired: Curve, skin_max_c: Option<i32>, gate_c: Option<i32>) -> Curve {
    match (skin_max_c, gate_c) {
        (Some(skin), Some(gate)) if skin >= gate => Curve::Cool,
        _ => desired,
    }
}

/// The user's tier is a **floor** on how aggressive the curve may be (TASKS T3).
///
/// The governor stays the single decision maker: the tier never writes hardware, it only
/// constrains the decision. A user who asked for **performance** must never be left on the
/// eco (`quiet`) curve, so `Performance` raises the floor to `Cool`; the other tiers leave
/// the temperature logic untouched (they nudge the target band, which the skin-first policy
/// owns, not this floor).
///
/// Kept pure and free-standing so the whole tier contract is testable offline.
#[must_use]
pub fn tier_floor(desired: Curve, tier: Spp) -> Curve {
    match tier {
        Spp::Performance => Curve::Cool,
        Spp::Balanced | Spp::PowerSaver => desired,
    }
}

/// One step of the closed loop: what should the custom power limit become?
///
/// Pure, so the loop is replayable and testable offline like the rest of the policy
/// (DESIGN.md §4.2). The plant is close to 1.3 degrees per watt in the useful range
/// (measured, `ROADMAP §10`), so a gain of one watt per degree — capped per step and
/// muted by a dead-band — is enough. There is deliberately **no integral term**: the
/// actuator is absolute (we set PL, we do not accumulate onto it), so the current value
/// already carries the accumulated history.
#[must_use]
pub fn pl_step(current: PowerLimits, t_pkg: i32, cfg: &PlControl) -> PowerLimits {
    // Hard reflex first: above the ceiling the dead-band does not apply.
    if t_pkg >= cfg.ceiling_c {
        return PowerLimits::clamped(PowerLimits::MIN_WATTS);
    }
    let error = t_pkg - cfg.target_c; // > 0 means too hot
    if error.abs() <= cfg.deadband_c {
        return current; // hold; the PL heartbeat keeps re-sending it
    }
    let step = error.clamp(-i32::from(cfg.max_step_w), i32::from(cfg.max_step_w));
    let next = i32::from(current.pl1()) - step;
    // Recovery is capped at the baseline (see `PlControl::baseline_w`); this also
    // snaps the cap back down if the operator lowers the baseline while running.
    let next = next.min(i32::from(cfg.baseline_w));
    PowerLimits::clamped(next.clamp(0, i32::from(u8::MAX)) as u8)
}

#[cfg(test)]
mod validate_tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        assert!(Params::default().validate().is_ok());
    }

    #[test]
    fn rejects_write_storm_shapes() {
        let p = Params {
            gap_reset: 0,
            reassert_cool: 0,
            reassert_quiet: 0,
            interval: 0,
            ..Params::default()
        };
        let errs = p.validate().unwrap_err();
        assert_eq!(errs.len(), 4, "{errs:?}");
    }

    #[test]
    fn rejects_gap_reset_below_interval() {
        let p = Params {
            interval: 10,
            gap_reset: 5,
            ..Params::default()
        };
        assert!(p.validate().unwrap_err()[0].contains(">= interval"));
    }

    #[test]
    fn rejects_broken_hysteresis() {
        let p = Params {
            low: 48, // 48 + 3 > 50
            ..Params::default()
        };
        assert!(p
            .validate()
            .unwrap_err()
            .iter()
            .any(|e| e.contains("dead-zone")));

        let p = Params {
            high: 39,
            low: 40,
            ..Params::default()
        };
        assert!(p
            .validate()
            .unwrap_err()
            .iter()
            .any(|e| e.contains("> low")));
    }

    #[test]
    fn rejects_unsorted_bootstrap() {
        let p = Params {
            bootstrap_at: vec![180, 45],
            ..Params::default()
        };
        assert!(p
            .validate()
            .unwrap_err()
            .iter()
            .any(|e| e.contains("ascending")));

        let p = Params {
            bootstrap_at: vec![45, 45],
            ..Params::default()
        };
        assert!(p.validate().is_err(), "duplicates must be rejected");
    }

    #[test]
    fn empty_bootstrap_is_allowed() {
        let p = Params {
            bootstrap_at: vec![],
            ..Params::default()
        };
        assert!(
            p.validate().is_ok(),
            "empty = bootstrap disabled, which is legal"
        );
    }

    #[test]
    fn extreme_values_do_not_overflow() {
        // `low + reset_band` overflows i32; saturating_add must keep validate
        // honest (and step must not panic in debug).
        let p = Params {
            low: 2_000_000_000,
            reset_band: 2_000_000_000,
            high: 2_100_000_000,
            ..Params::default()
        };
        let errs = p.validate().unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("dead-zone")),
            "saturating add must still report the dead-zone violation: {errs:?}"
        );

        let mut ledger = Ledger::new(BootTime(0), Curve::Cool);
        let _ = step(&mut ledger, Some(60), BootTime(1), &p); // must not panic
    }
}

#[cfg(test)]
mod tier_tests {
    use super::*;

    // T3: the user tier is a *floor* on the governor's own decision, never a hardware write.
    #[test]
    fn performance_lifts_the_floor_to_cool_and_the_others_leave_the_decision_alone() {
        // The governor's own pick is respected for the two non-performance tiers...
        for tier in [Spp::Balanced, Spp::PowerSaver] {
            assert_eq!(tier_floor(Curve::Quiet, tier), Curve::Quiet, "{tier}");
            assert_eq!(tier_floor(Curve::Cool, tier), Curve::Cool, "{tier}");
        }
        // ...but a user who asked for performance must never be left on the eco curve.
        assert_eq!(tier_floor(Curve::Quiet, Spp::Performance), Curve::Cool);
        assert_eq!(tier_floor(Curve::Cool, Spp::Performance), Curve::Cool);
    }

    #[test]
    fn the_intent_vocabulary_is_round_trippable_and_rejects_strangers() {
        for tier in [Spp::Performance, Spp::Balanced, Spp::PowerSaver] {
            assert_eq!(Spp::parse(tier.name()), Ok(tier));
        }
        assert_eq!(Spp::parse("  balanced  "), Ok(Spp::Balanced));
        assert!(Spp::parse("turbo").is_err());
        assert!(Spp::parse("").is_err());
    }

    // T8: the skin safety gate forces `cool` only when the skin is actually hot AND an
    // operator set a gate; a missing reading never forces a curve.
    #[test]
    fn the_skin_gate_forces_cool_only_when_hot_and_configured() {
        assert_eq!(quiet_gate(Curve::Quiet, Some(50), None), Curve::Quiet);
        assert_eq!(quiet_gate(Curve::Quiet, None, Some(44)), Curve::Quiet);
        assert_eq!(quiet_gate(Curve::Quiet, Some(43), Some(44)), Curve::Quiet);
        assert_eq!(quiet_gate(Curve::Quiet, Some(44), Some(44)), Curve::Cool);
        assert_eq!(quiet_gate(Curve::Quiet, Some(48), Some(44)), Curve::Cool);
        assert_eq!(quiet_gate(Curve::Cool, Some(48), Some(44)), Curve::Cool);
    }

    // T8: the skin target is the tier's, per SKIN-THERMAL §12.1-3.
    #[test]
    fn skin_targets_follow_the_tier() {
        assert_eq!(skin_target_c(Spp::PowerSaver), 38);
        assert_eq!(skin_target_c(Spp::Balanced), 41);
        assert_eq!(skin_target_c(Spp::Performance), 44);
    }

    // T8 §12.1-4: the per-tier PL envelope is where the VR/die constraint gets an actuator.
    #[test]
    fn the_pl_envelope_follows_the_tier() {
        assert_eq!(Spp::PowerSaver.pl_envelope_w(), 10);
        assert_eq!(Spp::Balanced.pl_envelope_w(), 15);
        assert_eq!(Spp::Performance.pl_envelope_w(), 20);
    }

    // §12.1-4: the VR/die envelope loop -- ceiling with a VR/die pull-down and a hard floor.
    #[test]
    fn the_pl_envelope_loop_watches_vr_and_die() {
        assert_eq!(pl_envelope_step(20, 10, Some(45), Some(70), 3), 11); // room -> +1W
        assert_eq!(pl_envelope_step(20, 18, Some(48), Some(70), 3), 18); // dead-band -> hold
        assert_eq!(pl_envelope_step(20, 20, Some(50), Some(70), 3), 19); // VR pressure -> -1W
        assert_eq!(pl_envelope_step(20, 20, Some(52), Some(70), 3), 17); // VR hard -> -3W
        assert_eq!(pl_envelope_step(20, 20, Some(45), Some(92), 3), 17); // die hard -> -3W
        assert_eq!(pl_envelope_step(20, 12, None, None, 3), 12); // unknown -> hold, never raise
        assert_eq!(pl_envelope_step(3, 10, Some(52), Some(70), 10), 3); // clamped into [floor, ceiling]
    }

    #[test]
    fn the_pl_skin_margin_gates_the_cap_inside_the_envelope() {
        let c = PlSkinCfg {
            target_c: 41,
            deadband_c: 2,
            ceiling_w: 15,
            floor_w: 3,
        };
        // A comfortable skin steps the cap up while VR/die are not pressured.
        assert_eq!(pl_skin_step(10, Some(30), Some(45), Some(70), &c), 11);
        // A skin at or above its target steps it down.
        assert_eq!(pl_skin_step(10, Some(41), Some(45), Some(70), &c), 9);
        // Dead band: hold.
        assert_eq!(pl_skin_step(10, Some(40), Some(45), Some(70), &c), 10);
        // VR pressure blocks the raise.
        assert_eq!(pl_skin_step(10, Some(30), Some(50), Some(70), &c), 10);
        // No skin: never raise a cap on no evidence.
        assert_eq!(pl_skin_step(10, None, Some(45), Some(70), &c), 10);
        // Clamped inside [floor, ceiling].
        assert_eq!(pl_skin_step(15, Some(30), Some(45), Some(70), &c), 15);
        assert_eq!(pl_skin_step(3, Some(41), Some(45), Some(70), &c), 3);
    }

    // T8 §12.1-7: on battery the envelope is capped at 10 W; on AC it is untouched.
    #[test]
    fn the_battery_envelope_caps_at_ten_watts() {
        let perf = PowerLimits::clamped(20);
        assert_eq!(battery_envelope(perf, true).pl1(), 10);
        assert_eq!(battery_envelope(perf, false), perf);
        let eco = PowerLimits::clamped(8);
        assert_eq!(battery_envelope(eco, true), eco);
    }

    // §10①/④: the loop's ceiling and the applied limits must agree with the battery cap, so a
    // journal that prints the APPLIED PL never claims a wattage the executor will not take.
    #[test]
    fn the_loop_ceiling_and_applied_limits_respect_the_battery_cap() {
        assert_eq!(pl_loop_ceiling(20, false), 20);
        assert_eq!(pl_loop_ceiling(20, true), 10);
        assert_eq!(pl_loop_ceiling(15, true), 10);
        assert_eq!(pl_loop_ceiling(10, true), 10);

        // AC perf: the continuous cap is 15 W, the short-term PL2 is the full 20 W envelope.
        assert_eq!(applied_pl_limits(20, false).pl1(), 15);
        assert_eq!(applied_pl_limits(20, false).pl2(), 20);
        assert_eq!(applied_pl_limits(12, false).pl1(), 12);
        // On battery both collapse to the cap, so the loop's value IS the applied one.
        assert_eq!(applied_pl_limits(20, true).pl1(), 10);
        assert_eq!(applied_pl_limits(20, true).pl2(), 10);
    }

    // T8 redesign: the ONE priority-ordered skin rule, with a fail-safe direction.
    #[test]
    fn the_skin_rule_orders_safety_and_fails_safe() {
        fn call(
            w: SkinWindow,
            skin: Option<i32>,
            die: Option<i32>,
            prev: Curve,
            cold: Option<BootTime>,
            now: BootTime,
        ) -> (Curve, Option<BootTime>) {
            let inputs = SkinInputs {
                skin_c: skin,
                die_c: die,
                prev,
                cold_since: cold,
                now,
            };
            skin_desired(w, inputs, 180, 92)
        }

        let w = SkinWindow::fixed(14, 46, 0); // low 32, high 46
        assert_eq!(w, SkinWindow { low: 32, high: 46 });
        let now = BootTime(1000);
        // A hot skin -> cool, immediately.
        assert_eq!(
            call(w, Some(46), Some(40), Curve::Quiet, None, now).0,
            Curve::Cool
        );
        // The die reflex wins even with a cool skin.
        assert_eq!(
            call(w, Some(35), Some(95), Curve::Quiet, None, now).0,
            Curve::Cool
        );
        // A missing skin reading -> cool (fail safe), never quiet.
        assert_eq!(
            call(w, None, Some(40), Curve::Quiet, None, now).0,
            Curve::Cool
        );
        // Cold but not long enough -> hold, and start the timer.
        let (want, cold) = call(w, Some(30), Some(40), Curve::Cool, None, now);
        assert_eq!(want, Curve::Cool);
        assert_eq!(cold, Some(now));
        // Cold and sustained -> quiet.
        let (want, _) = call(w, Some(30), Some(40), Curve::Cool, Some(BootTime(0)), now);
        assert_eq!(want, Curve::Quiet);
        // Inside the band -> hold, and drop the cold timer.
        let (want, cold) = call(w, Some(40), Some(40), Curve::Cool, Some(BootTime(0)), now);
        assert_eq!(want, Curve::Cool);
        assert_eq!(cold, None);
    }

    // The window must never exceed the hard line, whatever the tier target.
    #[test]
    fn the_window_extends_downward_from_the_hard_line() {
        assert_eq!(
            SkinWindow::fixed(14, 45, 0),
            SkinWindow { low: 31, high: 45 }
        );
        assert_eq!(
            SkinWindow::fixed(14, 45, 3),
            SkinWindow { low: 34, high: 45 }
        );
        assert_eq!(
            SkinWindow::fixed(0, 45, 0),
            SkinWindow { low: 45, high: 45 }
        );
    }

    // Stage 2: the continuous fan duty -- P control with a safety override + a slew limit.
    #[test]
    fn the_fan_duty_is_proportional_and_fails_hot() {
        let cfg = FanDutyCfg {
            duty_min: 20,
            duty_max: 80,
            target_c: 40,
            deadband_c: 0,
            kp_pct_c: 4,
            rate_pct: 5,
            die_target_c: 85,
            die_scale: 5,
        };
        // On target -> the idle floor.
        assert_eq!(fan_duty(Some(40), Some(60), 20, &cfg), 20);
        // 5 C over target -> +20 demand, rate-limited from 20 -> 25, then 30.
        assert_eq!(fan_duty(Some(45), Some(60), 20, &cfg), 25);
        assert_eq!(fan_duty(Some(45), Some(60), 25, &cfg), 30);
        // Hard safety -> 100 %, whatever the comfort demand.
        assert_eq!(fan_duty(Some(46), Some(60), 30, &cfg), 100);
        assert_eq!(fan_duty(Some(35), Some(92), 30, &cfg), 100);
        // Missing skin -> duty_max (more air is the safe direction).
        assert_eq!(fan_duty(None, Some(60), 30, &cfg), 80);
        // Below target -> demand the floor, slewed.
        assert_eq!(fan_duty(Some(30), Some(60), 40, &cfg), 35);
        // The FAST die term raises the fan before the skin does: die 95 pulls (95-85)/5=2 C of
        // equivalent error even while the skin is on target.
        assert!(fan_duty(Some(40), Some(95), 20, &cfg) > 20);
        // A dead band holds the duty against the 1-degree quantisation wobble at the target.
        let db = FanDutyCfg {
            deadband_c: 1,
            ..cfg
        };
        assert_eq!(fan_duty(Some(41), Some(60), 25, &db), 25);
        assert_eq!(fan_duty(Some(39), Some(60), 25, &db), 25);
        // ...but a real error still moves it, and the safety override still wins.
        assert_eq!(fan_duty(Some(45), Some(60), 25, &db), 30);
        assert_eq!(fan_duty(Some(46), Some(60), 25, &db), 100);
    }

    #[test]
    fn a_zero_band_is_rejected() {
        let p = Params {
            skin_band_c: 0,
            ..Params::default()
        };
        assert!(p.validate().is_err());
    }

    // R6/R8: the ambient bias couples the target to the environment; off by default.
    #[test]
    fn the_ambient_quiet_bias_tracks_the_environment() {
        assert_eq!(ambient_quiet_bias(Some(45), 35, 0), 0); // gain 0 -> no bias
        assert_eq!(ambient_quiet_bias(Some(45), 35, 100), 10); // hot -> raise the quiet edge
        assert_eq!(ambient_quiet_bias(Some(25), 35, 100), -10); // cold -> lower it
        assert_eq!(ambient_quiet_bias(None, 35, 100), 0); // no reading -> no bias
    }
}

#[cfg(test)]
mod pl_tests {
    use super::*;

    fn cfg() -> PlControl {
        // deadband < max_step, so the proportional behaviour is actually reachable:
        // with deadband >= max_step the controller degenerates to bang-bang (it can
        // only ever move exactly max_step) and "one watt per degree" would be
        // unobservable. Kept as a note because that degeneracy is easy to ship by
        // accident.
        PlControl {
            target_c: 45,
            deadband_c: 1,
            max_step_w: 3,
            ceiling_c: 85,
            baseline_w: 10,
        }
    }

    #[test]
    fn holds_inside_the_deadband() {
        for t in [44, 45, 46] {
            let cur = PowerLimits::clamped(9);
            assert_eq!(pl_step(cur, t, &cfg()), cur, "must hold at {t}C");
        }
    }

    #[test]
    fn lowers_proportionally_then_caps_at_max_step() {
        let c = cfg();
        assert_eq!(pl_step(PowerLimits::clamped(10), 47, &c).pl1(), 8); // err +2
        assert_eq!(pl_step(PowerLimits::clamped(10), 48, &c).pl1(), 7); // err +3
        assert_eq!(pl_step(PowerLimits::clamped(10), 60, &c).pl1(), 7); // err +15, capped
    }

    /// The loop is a *restriction*: it recovers toward the operator's baseline and
    /// never above it. Without this, an idle machine (whose temperature never reaches
    /// the target) would walk the cap to the envelope maximum and sit there.
    #[test]
    fn recovery_never_exceeds_the_baseline() {
        let c = cfg();
        // Cold and below the baseline: recover by the error, up to the baseline.
        assert_eq!(pl_step(PowerLimits::clamped(5), 43, &c).pl1(), 7);
        assert_eq!(pl_step(PowerLimits::clamped(5), 30, &c).pl1(), 8);
        assert_eq!(pl_step(PowerLimits::clamped(9), 30, &c).pl1(), 10);
        // Idle and already at the baseline: nothing to do (this is the failure mode
        // a pure "hold the target" law would have).
        assert_eq!(pl_step(PowerLimits::clamped(10), 20, &c).pl1(), 10);
        // Above the baseline while cool: snap back down to it.
        assert_eq!(pl_step(PowerLimits::clamped(20), 20, &c).pl1(), 10);
    }

    #[test]
    fn never_leaves_the_envelope() {
        let c = cfg();
        // Warm and already at the floor: cannot go lower.
        assert_eq!(pl_step(PowerLimits::clamped(3), 60, &c).pl1(), 3);
        // Cold and at the top: it snaps to the baseline, never above it.
        assert_eq!(pl_step(PowerLimits::clamped(20), 0, &c).pl1(), c.baseline_w);
    }

    #[test]
    fn ceiling_reflex_ignores_the_deadband() {
        let c = cfg();
        // 85 C is inside the deadband relative to nothing -- the reflex must fire
        // even though the error would otherwise be "hold".
        let held = pl_step(PowerLimits::clamped(12), 45, &c);
        assert_eq!(held.pl1(), 12, "sanity: this temperature holds");
        assert_eq!(pl_step(PowerLimits::clamped(12), c.ceiling_c, &c).pl1(), 3);
        assert_eq!(pl_step(PowerLimits::clamped(12), 99, &c).pl1(), 3);
    }

    #[test]
    fn rejects_unusable_control_parameters() {
        assert!(cfg().validate().is_ok());
        for bad in [
            PlControl {
                max_step_w: 0,
                ..cfg()
            },
            PlControl {
                max_step_w: 200,
                ..cfg()
            },
            PlControl {
                deadband_c: -1,
                ..cfg()
            },
            PlControl {
                ceiling_c: 45,
                ..cfg()
            },
            PlControl {
                ceiling_c: 40,
                ..cfg()
            },
            PlControl {
                baseline_w: 0,
                ..cfg()
            },
            PlControl {
                baseline_w: 255,
                ..cfg()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?} must be rejected");
        }
    }

    /// The offline stand-in for a machine soak, and a **falsifiable prediction**:
    /// the plant is the fit measured in `ROADMAP §10` (`t_ss = 34.2 + 1.29 * PL`,
    /// full 8-thread load, curve pinned to cool), driven by the real `pl_step`.
    ///
    /// The guarantee of a dead-band controller is a **temperature band**, not a unique
    /// wattage: every PL whose steady temperature lands inside `45 +/- 1` is a fixed
    /// point, so which one you stop at depends on the approach direction. The fit puts
    /// that band at PL 8..9 W (44.5 .. 45.8 C).
    #[test]
    fn closed_loop_holds_the_target_band_from_either_direction() {
        let c = cfg();
        let plant = |pl: u8| 34.2 + 1.29 * f64::from(pl);
        for (start_w, tau_s) in [
            (10_u8, 15.0_f64),
            (10, 60.0),
            (3, 15.0),
            (3, 60.0),
            (20, 30.0),
        ] {
            let interval_s = 20.0_f64;
            let mut pl = PowerLimits::clamped(start_w);
            let mut t = plant(start_w);
            let mut history = Vec::new();
            for _ in 0..60 {
                t += (plant(pl.pl1()) - t) * (interval_s / tau_s).min(1.0);
                pl = pl_step(pl, t.round() as i32, &c);
                history.push((pl.pl1(), t));
            }
            let tail = &history[history.len() - 10..];
            let temps: Vec<f64> = tail.iter().map(|(_, t)| *t).collect();
            let max = temps.iter().cloned().fold(f64::MIN, f64::max);
            let min = temps.iter().cloned().fold(f64::MAX, f64::min);
            assert!(
                (min - 45.0).abs() <= 2.0 && (max - 45.0).abs() <= 2.0,
                "start={start_w} tau={tau_s}: settled at {min:.1}..{max:.1} C, wanted 45 +/- 2"
            );
            assert!(
                (8..=9).contains(&pl.pl1()),
                "start={start_w} tau={tau_s}: settled at {} W, predicted 8..9 W",
                pl.pl1()
            );
            assert!(
                max - min <= 2.5,
                "start={start_w} tau={tau_s}: hunting, tail spread {:.1} C",
                max - min
            );
        }
    }

    /// Regression guard for the limit cycle found on the machine (2026-10-06): the
    /// **average** gain (1.29 C/W over 3..20 W) is not the **local** gain, which reaches
    /// ~2.0 C/W around the operating point. A step of `max_step_w` therefore moves the
    /// plant by up to `max_step_w * local_gain`; if that overshoots past the far edge of
    /// the dead-band, the loop marches: 10 W -> 47 C -> 8 W -> 43 C -> 10 W -> ...
    ///
    /// `max_step_w = 1` with `deadband_c = 1` does not cycle, because a move happens only
    /// when `|error| > deadband` (i.e. `>= 2 C` here) and one watt then moves the plant by
    /// ~2 C, landing the error back inside the band. A dead-band wide enough to cover the
    /// whole step (2 C) would also be legal, but it lets the loop sit at the *edge* of the
    /// band -- at this plant that means parking at the upstream equivalent (10 W / 47 C)
    /// instead of at the target.
    #[test]
    fn shipped_defaults_do_not_limit_cycle_at_the_local_gain() {
        let c = PlControl {
            target_c: 45,
            deadband_c: 1,
            max_step_w: 1,
            ceiling_c: 85,
            baseline_w: 10,
        };
        // The steeper, local gain: 2.0 C/W.
        let plant = |pl: u8| 33.0 + 2.0 * f64::from(pl);
        let interval_s = 20.0_f64;
        let tau_s = 5.0_f64;
        let mut pl = PowerLimits::clamped(10);
        let mut t = plant(10);
        let mut moves = Vec::new();
        for i in 0..60 {
            t += (plant(pl.pl1()) - t) * (interval_s / tau_s).min(1.0);
            let next = pl_step(pl, t.round() as i32, &c);
            if next != pl {
                moves.push((i, pl.pl1(), next.pl1(), t.round() as i32));
            }
            pl = next;
        }
        let late: Vec<_> = moves.iter().filter(|(i, ..)| *i >= 30).collect();
        assert!(
            late.is_empty(),
            "limit cycle: moves after convergence: {late:?}"
        );
        assert!(
            (43..=47).contains(&(t.round() as i32)),
            "ended at {t:.1} C, outside 45 +/- 2"
        );
        // And it must not have parked at the baseline while still above the target.
        assert!(pl.pl1() < 10, "parked at the baseline at {t:.1} C");
    }
}
