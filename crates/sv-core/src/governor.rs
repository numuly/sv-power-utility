//! The governor: a pure state machine plus a write ledger (DESIGN.md §4.2).
//!
//! `plan_action` keeps the ported semantics of the original Python `sv.py`, but
//! typed. As a free function with no hidden state it is directly unit-testable
//! (DESIGN.md §4.2).

use crate::model::{BootTime, Curve, Observed, PowerLimits, Spp, Verdict};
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
    /// How often the loop may move the power limit, in seconds.
    ///
    /// The plant's time constant is 2-8 s (measured, `ROADMAP §10`), so 20 s is
    /// 3-10 tau: slow enough never to fight the plant, fast enough to track a load.
    pub pl_step_interval: u64,
    /// Skin safety gate in °C (TASKS T8 / SKIN-THERMAL §12.1-2): at or above this skin
    /// temperature the governor must never rest on `quiet`, whatever the package-temperature
    /// policy wants. `quiet` was measured 12.9 °C hotter than `cool` at 20 W (§6.4), which
    /// put the skin at 48.23 °C -- past the 46 °C hard line. `None` (the default) leaves the
    /// gate off, so the ported behaviour is unchanged until an operator opts in.
    pub skin_gate_c: Option<i32>,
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

/// Per-tier skin setpoints in °C (SKIN-THERMAL §12.1-3), indexed power-saver / balanced /
/// performance. These are the PL skin-MARGIN setpoints, not comfort targets: [`pl_skin_step`]
/// backs the power limit off once the skin reaches its setpoint, so every setpoint MUST sit
/// above the skin the FAN can actually hold under load by at least [`PL_SKIN_DEADBAND_C`].
/// The fan's P-law has no integral term, so under an 8-thread load it settles the skin at
/// ~40-41 °C (measured 2026-10-13), NOT at its `fan_target_c` of 38; a setpoint at or below
/// that working skin makes the margin step down every interval and the cap ratchets to the
/// floor (the 2026-10-12 36/38/40 values did exactly that for eco/balanced -- SV-TASKS §7.2).
/// Restored to 42/43/44 on 2026-10-13, just under the 43 °C hard line, so the margin is a
/// backstop at the comfort ceiling rather than an everyday lever (the fan is the skin's true
/// actuator; PL only moves it ~4.8 °C, SKIN-THERMAL §10.5).
pub const SKIN_TARGETS_C: [i32; 3] = [42, 43, 44];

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

/// The tier whose OS lever (EPP + turbo) is actually in force after the power-state rule
/// (SV-TASKS §7.2). On battery the machine takes the power-saver personality
/// (`no_turbo=1` + `epp=power`) whatever the user's tier says, so a status or tray that
/// reported the raw tier while EPP was forced to `power` would be lying. The tier FILE is
/// left untouched; this is the value to DISPLAY.
#[must_use]
pub const fn effective_tier(tier: Spp, on_battery: bool) -> Spp {
    if on_battery {
        Spp::PowerSaver
    } else {
        tier
    }
}

/// The ISO 13732-1 long-contact (8 h, metal) hard line for a surface (SKIN-THERMAL §12.1-2), in
/// °C. Lowered 46 -> 43 on 2026-10-12 (§7.3): under a saturated fan the skin still reached 47,
/// so the only remaining lever is to stop pulling power earlier (see the per-tier targets).
pub const SKIN_HARD_LINE_C: i32 = 43;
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
    _window: SkinWindow,
    i: SkinInputs,
    _dwell_s: u64,
    die_reflex_c: i32,
) -> (Curve, Option<BootTime>) {
    // Safety first (unchanged): a hot package or a missing skin still pins the cooling curve.
    if i.die_c.is_some_and(|d| d >= die_reflex_c) {
        return (Curve::Cool, None);
    }
    if i.skin_c.is_none() {
        return (Curve::Cool, None);
    }
    // The RELEASE state is QUIET (2026-10-12, closeout-4). The old
    // `skin >= window.high -> Cool` branch ran the EC's cooling curve whenever the skin sat
    // inside `[window.low, window.high]` -- and the idle skin (29-32.5 C) does sit inside
    // `[28, 42]`, so `desired` was stuck at `cool` and the fan never stopped. The hot side now
    // belongs to the continuous fan (target 38 C + the 43 C hard line), so a released curve has
    // no reason to be cool. The window and the dwell are kept in the signature only for the
    // caller's journal line; they no longer decide anything, and no fragile `skin <= N`
    // threshold may come back (the idle skin drifts 28.6-32.5 C with room temperature and this
    // machine has no ambient sensor).
    (Curve::Quiet, None)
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
        // honest (and must not overflow in debug).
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
    }
}

#[cfg(test)]
mod action_tests {
    use super::*;

    // plan_action's decision table (DESIGN.md §4.2). This is the behavior the deleted
    // Python oracle used to lock; pinned here so the write policy cannot drift unnoticed.
    #[test]
    fn plan_action_covers_the_decision_table() {
        use BootstrapDisposition::{Attempt, Consumed, None as NoBoot};
        let manual = Observed::Manual(60.try_into().unwrap());
        // A manual override yields; a pending bootstrap point is consumed exactly once.
        assert_eq!(
            plan_action(manual, Curve::Cool, Some(45), false),
            (Verdict::Yield, Consumed(45))
        );
        assert_eq!(
            plan_action(manual, Curve::Cool, None, false),
            (Verdict::Yield, NoBoot)
        );
        // A pending bootstrap point forces the desired curve (cold-boot catch-up).
        assert_eq!(
            plan_action(Observed::Unknown, Curve::Quiet, Some(180), false),
            (Verdict::Apply(Curve::Quiet), Attempt(180))
        );
        // An external trigger (resume/periodic) re-asserts even when the claim matches.
        assert_eq!(
            plan_action(Observed::Cool, Curve::Cool, None, true),
            (Verdict::Reassert(Curve::Cool), NoBoot)
        );
        // A claim that differs from the desire reconciles.
        assert_eq!(
            plan_action(Observed::Quiet, Curve::Cool, None, false),
            (Verdict::Apply(Curve::Cool), NoBoot)
        );
        // Already in the desired state with no trigger: nothing to do.
        assert_eq!(
            plan_action(Observed::Cool, Curve::Cool, None, false),
            (Verdict::Noop, NoBoot)
        );
    }

    #[test]
    fn due_bootstrap_fires_each_point_once_in_order() {
        let points = [45, 180];
        let none = BTreeSet::new();
        assert_eq!(
            due_bootstrap(BootTime(10), BootTime(0), &none, &points),
            None
        );
        assert_eq!(
            due_bootstrap(BootTime(45), BootTime(0), &none, &points),
            Some(45)
        );
        let mut done = BTreeSet::new();
        done.insert(45);
        assert_eq!(
            due_bootstrap(BootTime(100), BootTime(0), &done, &points),
            None
        );
        assert_eq!(
            due_bootstrap(BootTime(180), BootTime(0), &done, &points),
            Some(180)
        );
    }

    #[test]
    fn reassert_period_tightens_toward_the_danger_direction() {
        let p = Params::default();
        // Cool while warm (or blind) is the danger direction: the tight period.
        assert_eq!(
            reassert_period(Curve::Cool, Some(p.low), &p),
            p.reassert_cool
        );
        assert_eq!(reassert_period(Curve::Cool, None, &p), p.reassert_cool);
        // Cool while clearly cold, or Quiet: the relaxed period.
        assert_eq!(
            reassert_period(Curve::Cool, Some(p.low - 1), &p),
            p.reassert_quiet
        );
        assert_eq!(
            reassert_period(Curve::Quiet, Some(99), &p),
            p.reassert_quiet
        );
    }
}

#[cfg(test)]
mod tier_tests {
    use super::*;

    #[test]
    fn the_intent_vocabulary_is_round_trippable_and_rejects_strangers() {
        for tier in [Spp::Performance, Spp::Balanced, Spp::PowerSaver] {
            assert_eq!(Spp::parse(tier.name()), Ok(tier));
        }
        assert_eq!(Spp::parse("  balanced  "), Ok(Spp::Balanced));
        assert!(Spp::parse("turbo").is_err());
        assert!(Spp::parse("").is_err());
    }

    // T8: the skin target is the tier's, per SKIN-THERMAL §12.1-3.
    #[test]
    fn skin_targets_follow_the_tier() {
        assert_eq!(skin_target_c(Spp::PowerSaver), 42);
        assert_eq!(skin_target_c(Spp::Balanced), 43);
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

    /// SV-TASKS §7.2 regression: the PL skin margin must NOT keep lowering the cap at the skin
    /// the FAN actually holds under load. The fan's P-law has no integral, so an 8-thread load
    /// settles the skin at ~40-41 °C (measured), well above its `fan_target_c` of 38 -- a
    /// setpoint at or below that makes the two actuators fight and the cap ratchet to the
    /// floor. The old 36/38/40 setpoints sit below 41 and fail this; 42/43/44 pass.
    #[test]
    fn the_pl_skin_margin_does_not_collapse_at_the_fan_working_point() {
        const FAN_WORKING_SKIN_C: i32 = 41; // the skin the fan holds under an 8-thread load
        for tier in [Spp::PowerSaver, Spp::Balanced, Spp::Performance] {
            let cfg = PlSkinCfg {
                target_c: skin_target_c(tier),
                deadband_c: PL_SKIN_DEADBAND_C,
                ceiling_w: 15,
                floor_w: 3,
            };
            let next = pl_skin_step(10, Some(FAN_WORKING_SKIN_C), Some(45), Some(70), &cfg);
            assert!(
                next >= 10,
                "{tier:?}: at the fan's working skin ({FAN_WORKING_SKIN_C} C) the cap fell 10 -> {next}"
            );
        }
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

    // §7.2: the DISPLAYED tier collapses to power-saver on battery (the OS lever forces
    // `power` there), while the user's tier is untouched on AC.
    #[test]
    fn the_effective_tier_is_power_saver_on_battery() {
        assert_eq!(effective_tier(Spp::Performance, true), Spp::PowerSaver);
        assert_eq!(effective_tier(Spp::Balanced, true), Spp::PowerSaver);
        assert_eq!(effective_tier(Spp::PowerSaver, true), Spp::PowerSaver);
        assert_eq!(effective_tier(Spp::Performance, false), Spp::Performance);
        assert_eq!(effective_tier(Spp::Balanced, false), Spp::Balanced);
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

    // 2026-10-12 closeout-4: the skin rule is now "two safety branches, else release to QUIET".
    // The window no longer decides anything: a hot skin is the continuous fan's problem (target
    // 38 C + the 43 C hard line), and a released curve must be quiet so the EC never runs its
    // cooling curve while the governor is not overriding the fan.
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
        // The die reflex wins whatever the skin says.
        assert_eq!(
            call(w, Some(35), Some(95), Curve::Quiet, None, now).0,
            Curve::Cool
        );
        // A missing skin reading -> cool (fail safe), never quiet.
        assert_eq!(
            call(w, None, Some(40), Curve::Quiet, None, now).0,
            Curve::Cool
        );
        // A HOT skin no longer pins `cool`: the continuous fan owns the hot side, and the curve
        // stays quiet so the EC never runs the cooling curve while the fan is released.
        assert_eq!(
            call(w, Some(46), Some(40), Curve::Cool, None, now).0,
            Curve::Quiet
        );
        // A comfortable (idle-band) skin -> quiet immediately, with no cold timer.
        let (want, cold) = call(w, Some(30), Some(40), Curve::Cool, None, now);
        assert_eq!(want, Curve::Quiet);
        assert_eq!(cold, None);
        // The window is decorative for the decision now: any window, any previous curve -> the
        // same quiet answer (this is what stops the "fan always on" bug at its root).
        for w in [
            SkinWindow::fixed(14, 46, 0),
            SkinWindow::fixed(14, 42, 0),
            SkinWindow::fixed(0, 45, 0),
        ] {
            assert_eq!(
                call(w, Some(44), Some(40), Curve::Cool, None, now).0,
                Curve::Quiet
            );
            assert_eq!(
                call(w, Some(29), Some(40), Curve::Cool, Some(BootTime(0)), now).0,
                Curve::Quiet
            );
        }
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
            target_c: 35,
            deadband_c: 0,
            kp_pct_c: 4,
            rate_pct: 5,
            die_target_c: 85,
            die_scale: 5,
        };
        // On target -> the idle floor.
        assert_eq!(fan_duty(Some(35), Some(60), 20, &cfg), 20);
        // 5 C over target -> +20 demand, rate-limited from 20 -> 25, then 30.
        assert_eq!(fan_duty(Some(40), Some(60), 20, &cfg), 25);
        assert_eq!(fan_duty(Some(40), Some(60), 25, &cfg), 30);
        // Hard safety -> 100 %, whatever the comfort demand (skin at the 43 C hard line).
        assert_eq!(fan_duty(Some(43), Some(60), 30, &cfg), 100);
        assert_eq!(fan_duty(Some(35), Some(92), 30, &cfg), 100);
        // Missing skin -> duty_max (more air is the safe direction).
        assert_eq!(fan_duty(None, Some(60), 30, &cfg), 80);
        // Below target -> demand the floor, slewed.
        assert_eq!(fan_duty(Some(25), Some(60), 40, &cfg), 35);
        // The FAST die term raises the fan before the skin does: die 95 pulls (95-85)/5=2 C of
        // equivalent error even while the skin is on target.
        assert!(fan_duty(Some(35), Some(95), 20, &cfg) > 20);
        // A dead band holds the duty against the 1-degree quantisation wobble at the target.
        let db = FanDutyCfg {
            deadband_c: 1,
            ..cfg
        };
        assert_eq!(fan_duty(Some(36), Some(60), 25, &db), 25);
        assert_eq!(fan_duty(Some(34), Some(60), 25, &db), 25);
        // ...but a real error still moves it, and the safety override still wins.
        assert_eq!(fan_duty(Some(40), Some(60), 25, &db), 30);
        assert_eq!(fan_duty(Some(43), Some(60), 25, &db), 100);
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
