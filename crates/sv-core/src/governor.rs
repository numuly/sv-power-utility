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
    /// °C — LIVE: the warm/cold boundary for the heartbeat. A `Cool` desire at/above this
    /// re-asserts on the tight [`reassert_cool`](Self::reassert_cool) period.
    pub low: i32,
    /// Seconds between samples.
    pub interval: u64,
    /// A tick gap larger than this means suspend/resume (reset timer + reassert).
    ///
    /// Fallback threshold only: a suspend SHORTER than this (e.g. a 22 s s2idle cycle) is
    /// caught by comparing `CLOCK_BOOTTIME` with `CLOCK_MONOTONIC` (r209 S1), so this value
    /// does not have to shrink towards the tick interval, and shrinking it is not a fix for a
    /// short suspend.
    pub gap_reset: u64,
    /// Heartbeat period when `desired == Cool` and it is warm (danger direction).
    pub reassert_cool: u64,
    /// Heartbeat period otherwise (safe direction).
    pub reassert_quiet: u64,
    /// Cold-boot compensation points, seconds after the EC lifecycle began.
    ///
    /// r213 A-lite: this is the FALLBACK, not the main boot path (the first tick writes).
    /// With the default list the earliest point (45 s) is kept as the guard against an
    /// invisible early external writer; a point that LANDS marks every later point done (so
    /// 180 is skipped after a successful 45). A failed/manual/deferred/dry-run point keeps the
    /// later ones; `Bootstrap::reset` restores them all. Changing the list (or an explicit
    /// empty value, which disables cold-boot compensation) changes that guarantee; validation
    /// only enforces ascending points <= 3600 s, not the presence of 45.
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
    /// put the skin at 48.23 °C -- past the 43 °C hard line. Defaults to
    /// [`DEFAULT_SKIN_GATE_C`] (42 °C, 1 °C under the hard line); `None` turns the red line off.
    pub skin_gate_c: Option<i32>,
    /// Skin-gate hysteresis in °C: once the gate has pinned `Cool`, release back to `Quiet`
    /// only at/below `skin_gate_c - skin_gate_hyst_c`. This is the "enter quickly, leave
    /// slowly" band that keeps a skin hovering near the line from flapping the 2-state curve.
    /// `0` = no hysteresis (pure threshold). Defaults to [`DEFAULT_SKIN_GATE_HYST_C`] (3 °C).
    pub skin_gate_hyst_c: i32,
    /// Die reflex in °C ([`DIE_REFLEX_C`]).
    pub die_reflex_c: i32,
}

/// Default tunables (DESIGN.md §4.2).
/// The heartbeat's warm/cold boundary (°C). See [`Params::low`].
pub const DEFAULT_LOW: i32 = 40;

/// Skin red line in °C: at or above this validated skin temperature the curve pins `Cool`.
///
/// 42 sits 1 °C under the 43 °C hard line (SKIN-THERMAL §12.1-2 / the fan's 100 % point) and
/// well above the measured idle skin (28.6-32.5 °C), so it never churns the fan at idle. The
/// hysteresis keeps it from flapping while the skin hovers around the line.
pub const DEFAULT_SKIN_GATE_C: i32 = 42;

/// Default skin-gate hysteresis in °C: enter `Cool` at the gate, release at gate − 3 °C.
pub const DEFAULT_SKIN_GATE_HYST_C: i32 = 3;

impl Default for Params {
    fn default() -> Self {
        Self {
            low: DEFAULT_LOW,
            interval: 5,
            gap_reset: 30,
            reassert_cool: 300,
            reassert_quiet: 1800,
            bootstrap_at: vec![45, 180],
            pl_reassert: 60,
            pl_step_interval: 20,
            skin_gate_c: Some(DEFAULT_SKIN_GATE_C),
            skin_gate_hyst_c: DEFAULT_SKIN_GATE_HYST_C,
            die_reflex_c: DIE_REFLEX_C,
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
    /// * `bootstrap_at` not strictly ascending: a later point can fire first.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        // TASKS S3 (F6): `low` is the ONLY boundary of the cool-direction heartbeat (see
        // `reassert_period`: 300 s at/above it, 1800 s below), so a typo such as `low = 999`
        // used to be accepted and silently turned the tight heartbeat into the loose one.
        // The range is the same magnitude as the skin gate.
        if !(1..=60).contains(&self.low) {
            errors.push(format!(
                "low ({}) must be in 1..=60 C (it selects the cool-direction heartbeat: \
                 300 s at/above it, 1800 s below)",
                self.low
            ));
        }
        // TASKS S10: an UPPER bound is as load-bearing as the lower one. `interval=600`
        // used to be accepted, which makes the loop sleep past the sentinel's 150 s stale
        // window: the sentinel restarts the governor, which sleeps again, forever.
        if !(2..=60).contains(&self.interval) {
            errors.push(format!(
                "interval ({}) must be in 2..=60 s (the sentinel declares the governor stale \
                 after 150 s)",
                self.interval
            ));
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
        if self.gap_reset > 600 {
            errors.push(format!(
                "gap_reset ({}) must be <= 600 s (a longer window misses a real resume)",
                self.gap_reset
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
        if self.reassert_cool > 3600 {
            errors.push(format!(
                "reassert_cool ({}) must be <= 3600 s (a longer cool heartbeat is not a \
                 heartbeat)",
                self.reassert_cool
            ));
        }
        if self.reassert_quiet > 7200 {
            errors.push(format!(
                "reassert_quiet ({}) must be <= 7200 s (a longer quiet heartbeat is not a \
                 heartbeat)",
                self.reassert_quiet
            ));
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
        if self.pl_reassert > 3600 {
            errors.push(format!(
                "pl_reassert ({}) must be <= 3600 s (a longer power-limit heartbeat is not a \
                 heartbeat)",
                self.pl_reassert
            ));
        }
        if self.pl_step_interval > 3600 {
            errors.push(format!(
                "pl_step_interval ({}) must be <= 3600 s (a slower envelope loop cannot \
                 follow the VR)",
                self.pl_step_interval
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
        if let Some(point) = self.bootstrap_at.iter().find(|point| **point > 3600) {
            errors.push(format!(
                "bootstrap_at point {point}s must be <= 3600 s (a cold-boot catch-up later \
                 than an hour is not a catch-up)"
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
            if self.skin_gate_hyst_c < 0 || self.skin_gate_hyst_c >= gate {
                errors.push(format!(
                    "skin_gate_hyst_c ({}) must be >= 0 and < skin_gate_c ({gate})",
                    self.skin_gate_hyst_c
                ));
            }
        }
        if !(60..=110).contains(&self.die_reflex_c) {
            errors.push(format!(
                "die_reflex_c ({}) must be in 60..=110 C",
                self.die_reflex_c
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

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

    /// TASKS r164 S3: seconds since this EC lifecycle began (the boot grace uses the SAME
    /// clock as the bootstrap points, so a reset restarts both).
    #[must_use]
    pub fn elapsed(&self, now: BootTime) -> u64 {
        now.saturating_since(self.origin)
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

    /// r213 A-lite: after a bootstrap point actually LANDED, the later configured points are
    /// redundant — the machine has just proven it can drive the curve, and 45 s already covers
    /// the invisible early external writer. Mark every point strictly greater than `at` done;
    /// `at` itself is the caller's success to mark. [`Self::reset`] restores all of them.
    pub fn mark_later_done(&mut self, at: u64, points: &[u64]) {
        for point in points.iter().copied().filter(|point| *point > at) {
            self.done.insert(point);
        }
    }
}

/// In-memory write ledger (DESIGN.md §4.2). No persistence: a restart returns
/// to the safe baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ledger {
    /// The curve the policy currently wants.
    pub desired: Curve,
    /// Cold-boot compensation bookkeeping (B6).
    pub bootstrap: Bootstrap,
}

impl Ledger {
    /// A fresh ledger wanting `desired` from `start`.
    #[must_use]
    pub fn new(start: BootTime, desired: Curve) -> Self {
        Self {
            desired,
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

/// The skin backstop in °C (SKIN-THERMAL §12.1-4, hotfix v2.0.1). The fan is the skin's main
/// actuator and PL moves the skin only ~4.8 °C, so PL's skin role is a BOUNDED backstop, not a
/// controller. The line sits AT the fan's 100 % point ([`SKIN_HARD_LINE_C`], 43 °C): only when
/// the fan is already saturated and the surface still climbs does PL assist. 42 °C was a cliff
/// that fired while the fan was still ramping and dumped the cap to the floor (measured "hot but
/// no fan": skin 42 -> 7 W -> 3 W), so the line moved up to the fan's own emergency point.
pub const SKIN_BACKSTOP_C: i32 = SKIN_HARD_LINE_C;

/// How far the skin backstop steps the cap down per tick, in watts. Same magnitude as the VR/die
/// hard reflex ([`pl_envelope_step`]'s `-3`), so a hot skin degrades GRACEFULLY (3 W per 20 s
/// step) while keeping a working cap, instead of collapsing to the floor in one tick -- the fan
/// keeps the lead and PL only nudges.
pub const SKIN_BACKSTOP_STEP_W: u8 = 3;

/// The PL skin backstop ([`SKIN_BACKSTOP_C`]): a BOUNDED push-down, not a cliff. Below the line
/// it passes the VR/die envelope through unchanged; at or above it the cap steps DOWN by
/// [`SKIN_BACKSTOP_STEP_W`] (never straight to the floor, so the package keeps a working cap that
/// recovers as the skin falls). A missing skin reading passes through -- the VR/die envelope is
/// the fail-safe when the skin is unknown.
#[must_use]
pub fn pl_skin_backstop(after_vr: u8, skin_c: Option<i32>, floor_w: u8) -> u8 {
    match skin_c {
        Some(s) if s >= SKIN_BACKSTOP_C => {
            after_vr.saturating_sub(SKIN_BACKSTOP_STEP_W).max(floor_w)
        }
        _ => after_vr,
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
///
/// TASKS r122 T213: this is the PRIMARY name for the 92 °C die line; the curve's
/// [`DIE_REFLEX_C`] is an alias of it. Same physical line, two roles (PL/vendor trip cuts the
/// envelope, the curve pins cool) -- the values must never drift.
pub const DIE_HARD_C: i32 = 92;
/// See [`DIE_PRESSURE_C`].
pub const DIE_ROOM_C: i32 = 85;

/// One step of the VR/die-targeted PL envelope loop (SKIN-THERMAL §12.1-4).
///
/// The tier envelope is the CEILING; VR and the die pull it down (the fan cannot move VR, so
/// PL is the VR/die constraint's only actuator -- §10.5). Step GRADED, never a cliff: room ->
/// +1 W, pressure -> -1 W, hard -> -3 W (a jump to the floor starves the package and bangs
/// back). A missing reading never RAISES the cap (fail-safe).
///
/// TASKS r35 S1: the UP step is now gated from outside (`up_allowed`: the 60 s rate and the
/// "the fan has stopped moving" condition) and the ROOM line tightens after a down step
/// (`hysteresis`), so the loop cannot climb back onto the VR line it was just pushed off.
/// The DOWN steps are unchanged: pressure -1, hard -3.
#[must_use]
pub fn pl_envelope_step(
    ceiling_w: u8,
    current_w: u8,
    vr_c: Option<i32>,
    die_c: Option<i32>,
    floor_w: u8,
    up_allowed: bool,
    hysteresis: bool,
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
    // TASKS r35 S1: after a down step the room line drops by the hysteresis band, and the
    // caller must also say the 60 s rate and the fan's stability allow an up step.
    let room_line = if hysteresis {
        VR_ROOM_C - PL_ROOM_HYST_C
    } else {
        VR_ROOM_C
    };
    let room = vr_c.is_some_and(|v| v <= room_line) && die_c.is_some_and(|d| d <= DIE_ROOM_C);
    if room && up_allowed {
        return clamp(current_w.saturating_add(1));
    }
    clamp(current_w)
}

/// The up-step rate of the PL envelope loop, in seconds (TASKS r35 S1).
///
/// The old loop climbed +1 W every `pl_step_interval` (20 s). At 17 W that outran the fan
/// (measured: 7-14 W sawtooth, VR peak 53.8), so the climb is now one watt per minute.
pub const PL_UP_INTERVAL_S: u64 = 60;

/// The FASTER up-step cadence while VR is well clear of the room line (TASKS r35 S1).
///
/// One watt per minute is the right pace NEAR the line, but from a deep cut (the first load
/// transient pulls 17 W down to 8-9 W) it took 8+ minutes to climb back -- the whole 4-minute
/// steady window of a measurement arm sat at 9-12 W. While VR is at or below
/// `VR_ROOM_C - 2 * PL_ROOM_HYST_C` (43 C) the fan is nowhere near the line, so the loop may
/// climb at the old 20 s cadence. Both cadences still require a steady fan.
pub const PL_UP_FAST_S: u64 = 20;

/// How far below the room line VR must come back before the loop steps up again after a down
/// step (TASKS r35 S1). Without it the loop re-climbs onto the line it was just pushed off.
pub const PL_ROOM_HYST_C: i32 = 2;

/// The fan-duty change (percentage points, per PL step) below which the fan counts as steady,
/// so the loop may raise the cap (TASKS r35 S1). A fan that is still ramping has not shown
/// whether the current cap is coolable.
pub const PL_DUTY_STABLE_PCT: u8 = 2;

/// Whether the vendor 0xFF path applies (TASKS r40 S2): enabled, AC, and the EFFECTIVE tier is
/// performance. "Effective" is what folds `auto` in: every core busy for 10 s upgrades auto to
/// performance (r154) and lands here, while `mode=system` folds to balanced and never does.
#[must_use]
pub fn wants_vendor_perf(enabled: bool, effective_tier: Spp, on_battery: bool) -> bool {
    enabled && !on_battery && effective_tier == Spp::Performance
}

/// The VR line at which the vendor/staging fan starts leaning on the skin target (TASKS r39 S1).
///
/// In vendor mode PL is deliberately not written, so the fan is the ONLY VR actuator; the
/// skin PI alone let VR reach 58 C at a 28 W load edge (r38). From this line upward the skin
/// target is lowered by one degree per degree of VR, capped at
/// [`VENDOR_VR_SHIFT_MAX_C`] degrees -- i.e. the fan runs harder as VR climbs.
pub const VENDOR_VR_SOFT_C: i32 = 48;

/// The largest downward shift [`vendor_vr_target`] may apply, in °C (TASKS r39 S1).
pub const VENDOR_VR_SHIFT_MAX_C: i32 = 6;

/// The effective skin target in vendor/staging (TASKS r39 S1): `base` minus one degree per
/// degree of VR above [`VENDOR_VR_SOFT_C`], bounded by [`VENDOR_VR_SHIFT_MAX_C`].
#[must_use]
pub fn vendor_vr_target(base_target_c: i32, vr_c: Option<i32>) -> i32 {
    let over = vr_c.map_or(0, |vr| {
        (vr - VENDOR_VR_SOFT_C).clamp(0, VENDOR_VR_SHIFT_MAX_C)
    });
    base_target_c - over
}

/// The prudential CONTINUOUS power cap in watts (SKIN-THERMAL §9.3): the tier envelope above it
/// is granted as short-term headroom only, because the VRM's long-term stress cannot be measured.
///
/// TASKS r35 S2 (owner 2026-11-11): 15 -> 17, i.e. the OFFICIAL package power the S0' baseline
/// measured (16.88 W). At 15 W even the EC's own `cool` curve stopped at 2392 MHz (92% of the
/// official 2600), so 15 was a ceiling below what the firmware itself grants. The per-tier shape
/// is power-saver 10/10, balanced 17/17, performance 17/20 (the 20 W short-term headroom is
/// unchanged; the continuous cap is the same 17). A more aggressive continuous 20 W is a
/// separate round. The VR/die envelope and the battery clamp (10 W) still bound the loop.
pub const PL_CONTINUOUS_CEILING_W: u8 = 17;

/// Continuous-fan control parameters (SKIN-THERMAL §12 Stage 2; 0x77 / `_FSL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanDutyCfg {
    /// Quietest duty that still moves air (the idle floor).
    pub duty_min: u8,
    /// The cap for the comfort controller. Default and shipped config both use 100 (r199 A5);
    /// the safety override is distinct by its own write path, not by a lower `duty_max`.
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
    /// Integral gain, in hundredths of a duty-percent per °C per tick (0.01 %-per-°C-per-step).
    /// The P law alone holds a steady-state error (measured: the skin settled ~41.5-41.9 at target
    /// 41, ~3 °C high), so a slow integral walks the error INTO the dead band (it cannot drive it
    /// to zero: inside `±deadband_c` the hot side HOLDS and the cold side bleeds, by design --
    /// measured: target 34, skin pinned at 32.55 = target - 1.45, i.e. exactly the band edge).
    /// Kept small (a closed-loop pole ~an order slower than the skin's `tau`) so it never fights
    /// the dead band or the slew limit. `0` disables it = pure P = the pre-hotfix behaviour (the
    /// instant rollback).
    pub ki_centi_pct_c: i32,
    /// Cold-side release bleed (v2.0.6), in hundredths of a duty-percent per tick.
    ///
    /// With the dead band holding the duty on BOTH sides of the target, a cold error inside the
    /// band could never move the duty -- and the running fan cools the skin INTO the band, so the
    /// loop self-locked (measured at target 34: skin pinned at 32.55 °C, raw error -1.45 °C, duty
    /// held at 14-20 % for 600 s, never releasing). This bleeds the duty monotonically toward
    /// `duty_min` while the error is NEGATIVE (the skin is already at/below the target) and unwinds
    /// the integral with it; at `duty_min` the governor writes duty 0, which releases `_FSL` back to
    /// the 0x79 curve. The HOT side (`err >= 0`) still HOLDS exactly as before, so the 43/h chatter
    /// the dead band was added for cannot come back. `0` = the old both-sides HOLD (exact rollback).
    pub release_bleed_centi_pct: u16,
    /// TASKS r39.1: on the vendor path the die hard line WINDS the integral to the cap instead
    /// of freezing it. Freezing was right for a brief die spike (tau 2-8 s), but with no PL
    /// actuator the fan then decayed 100 -> 45 % while VR climbed (r38 V2).
    pub die_hard_wind_integral: bool,
}

/// Bound on the per-tick error fed to the integral, in °C ([`fan_duty`]): a large transient must
/// not slam the integral. The dead band already excludes the small end.
pub const INTEGRAL_ERR_CLAMP_C: i32 = 8;

/// The continuous fan's decision for one tick: the duty to apply and the integral state to carry
/// into the next tick.
///
/// `fan_duty` stays a PURE function -- the integral term lives in the returned value, not in
/// hidden state -- so the whole controller is unit-testable and the daemon owns the only copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanOutput {
    /// The duty to apply, in percent.
    pub duty: u8,
    /// The integral term, in hundredths of a duty-percent (0.01 %); feed it back next tick.
    pub integral_centi: i32,
}

/// The continuous fan duty in percent (SKIN-THERMAL §12 Stage 2, PI since hotfix v2.0.1): replaces
/// the 1-bit curve hysteresis with a proportional+integral controller so the skin settles ON the
/// target (not the ~3 °C high a pure P law held) and the fan is quiet at idle -- what a 2-curve
/// `0x79` cannot do.
///
/// Safety first (measured: killing the writer leaves the EC holding `_FSL`, so the fan is a hard,
/// persistent actuator): `skin >= SKIN_HARD_LINE_C` or `die >= DIE_HARD_C` -> 100 % (the skin line
/// winds the integral to the cap so the exit eases down; the die line freezes it, as its peak is
/// brief); a missing skin reading -> `duty_max` (more air is the safe direction). The integral is
/// clamped to `[0, (duty_max - duty_min)*100]` (anti-wind-up: it can never demand past the cap).
/// A dead band holds the duty against the 1-degree quantisation wobble at the target (measured
/// 0<->5 % chatter), and the integral acts only OUTSIDE it -- so the loop walks the duty up until
/// the skin reaches the band and then HOLDS, never fighting the dead band. `ki = 0` reproduces the
/// pre-hotfix pure P law exactly (the rollback).
#[must_use]
pub fn fan_duty(
    skin_c: Option<f32>,
    die_c: Option<i32>,
    prev_duty: u8,
    integral_centi: i32,
    cfg: &FanDutyCfg,
) -> FanOutput {
    let lo = cfg.duty_min;
    let hi = cfg.duty_max.max(cfg.duty_min);
    let cap = i32::from(hi.saturating_sub(lo)) * 100;
    if skin_c.is_some_and(|s| s >= SKIN_HARD_LINE_C as f32) {
        // Forced maximum airflow. Wind the integral to the CAP, not freeze it: the value held when
        // the skin first crossed the line is the low one accumulated on the way up, and resuming
        // the PI from it snaps the fan back down, the skin re-trips, and the loop limit-cycles
        // (0 <-> 100 % on this steep plant). Starting from the cap instead eases the fan down as
        // the skin falls, so the loop settles.
        return FanOutput {
            duty: 100,
            integral_centi: cap,
        };
    }
    if die_c.is_some_and(|d| d >= DIE_HARD_C) {
        // The die falls fast (tau 2-8 s), so the forced peak is brief: normally FREEZE the
        // integral (winding it up would over-cool for minutes after a spike). On the vendor
        // path there is no PL actuator, so freezing let the fan decay 100 -> 45 % while VR
        // climbed (r38 V2); there it winds to the cap and the controller holds 100 % for 60 s.
        return FanOutput {
            duty: 100,
            integral_centi: if cfg.die_hard_wind_integral {
                cap
            } else {
                integral_centi
            },
        };
    }
    let Some(skin) = skin_c else {
        return FanOutput {
            duty: cfg.duty_max,
            integral_centi,
        };
    };
    // The error is the WORST of the slow (skin, comfort) and the fast (die, load-following)
    // constraints -- a short burst raises the fan on the die before the skin has moved. Worked in
    // hundredths of a degree so the RAW skin keeps its sub-degree resolution (v2.0.6: rounding it
    // to whole degrees put the release edge at target-1.5 and self-locked the loop).
    let skin_err_centi = ((skin - cfg.target_c as f32) * 100.0).round() as i32;
    // The die term is quantised the same centi way. At the shipped die_target_c=88 / die_scale=5
    // its maximum BELOW the 92 hard line is 80 centi -- inside the 100-centi dead band -- so it
    // never moves the duty on its own; its real job is to hold `err` at/above 0 (blocking a
    // cold-side bleed) while the die is genuinely hot but the skin has not caught up yet.
    let die_err_centi = die_c.map_or(0, |d| (d - cfg.die_target_c) * 100 / cfg.die_scale.max(1));
    let err = skin_err_centi.max(die_err_centi);
    let deadband_centi = cfg.deadband_c * 100;
    // In-band. HOT side (`err >= 0`): HOLD prev_duty and freeze the integral -- exactly the old
    // behaviour, which is what killed the 43/h wobble at the target. COLD side (`err < 0`): the
    // skin is already at/below the target, so holding the duty self-locks (the running fan cools
    // the skin INTO the band and the frozen duty never falls). Bleed monotonically toward the floor
    // instead; the HOT side re-captures as soon as the skin comes back up, so no latch is needed.
    if err.abs() <= deadband_centi {
        if err < 0 && cfg.release_bleed_centi_pct > 0 {
            let step_centi = i32::from(cfg.release_bleed_centi_pct);
            let duty_step = (step_centi + 99) / 100;
            let next =
                (i32::from(prev_duty) - duty_step.max(1)).clamp(i32::from(lo), i32::from(hi));
            let integral_centi = (integral_centi - step_centi).clamp(0, cap);
            return FanOutput {
                duty: next as u8,
                integral_centi,
            };
        }
        return FanOutput {
            duty: prev_duty.clamp(lo, hi),
            integral_centi,
        };
    }
    // Outside the band the integral accumulates (bounded per tick, clamped to the cap =
    // anti-wind-up). It is the slow term that walks the duty up until the error reaches the dead
    // band -- i.e. WITHIN `±deadband_c` of the target, not to zero (the band holds the skin at its
    // nearest edge, measured 32.55 C at target 34) -- and that is what a pure P cannot do: it
    // parks `Kp*|b| <= 1` high of the target. With `ki = 0` the increment is zero -> exactly the
    // pre-hotfix P law.
    let step = cfg.ki_centi_pct_c
        * err.clamp(-INTEGRAL_ERR_CLAMP_C * 100, INTEGRAL_ERR_CLAMP_C * 100)
        / 100;
    let integral_centi = integral_centi.saturating_add(step).clamp(0, cap);
    let want = i32::from(lo) * 100 + cfg.kp_pct_c * err + integral_centi;
    let want = (want / 100).clamp(i32::from(lo), i32::from(hi));
    let rate = i32::from(cfg.rate_pct);
    let delta = (want - i32::from(prev_duty)).clamp(-rate, rate);
    let next = (i32::from(prev_duty) + delta).clamp(i32::from(lo), i32::from(hi));
    FanOutput {
        duty: next as u8,
        integral_centi,
    }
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

/// The tier whose OS lever (EPP + turbo) is actually in force after the control-mode and
/// power-state rules (SV-TASKS §7.2, round 26 S6).
///
/// `mode=system` hands EPP back to PPD (`balance_performance` == balanced) whatever the user's
/// tier says; on battery the SV personality is forced to power-saver (`no_turbo=1`, `epp=power`).
/// The tier FILE is left untouched; this is the value to DISPLAY.
#[must_use]
pub const fn effective_tier(tier: Spp, on_battery: bool, control: crate::ControlMode) -> Spp {
    match control {
        // epp_for(System) is `balance_performance` in both power states, so the display must
        // not keep claiming the user's performance tier.
        crate::ControlMode::System => Spp::Balanced,
        crate::ControlMode::Sv if on_battery => Spp::PowerSaver,
        crate::ControlMode::Sv => tier,
    }
}

/// The control path's reading of the three-state AC signal (TASKS r66 T73).
///
/// `Some(true)` = on battery, `Some(false)` = on AC, `None` = UNKNOWN (sysfs unreadable).
/// Unknown is treated as BATTERY: a failed read must fail towards cooler (10 W cap,
/// power-saver lever, no vendor 0xFF), never towards performance. The display keeps showing
/// the real three-state (`on_ac`), so this is a control decision, not a claim about the
/// machine.
#[must_use]
pub const fn battery_failsafe(battery: Option<bool>) -> bool {
    match battery {
        Some(on_battery) => on_battery,
        None => true,
    }
}

/// The ISO 13732-1 long-contact (8 h, metal) hard line for a surface (SKIN-THERMAL §12.1-2), in
/// °C. Lowered 46 -> 43 on 2026-10-12 (§7.3): under a saturated fan the skin still reached 47,
/// so the only remaining lever is to stop pulling power earlier (see the per-tier targets).
pub const SKIN_HARD_LINE_C: i32 = 43;
/// The die reflex (SKIN-THERMAL §12.1-8): at or above this package temperature the curve is
/// pinned cool regardless of the skin. An ALIAS of [`DIE_HARD_C`] (TASKS r122 T213): one
/// physical line, two roles; `scripts/check-gate-lines.sh` pins the equality.
pub const DIE_REFLEX_C: i32 = DIE_HARD_C;

/// The skin-first inputs for one tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkinInputs {
    /// Warmest skin reading, if the executor can report it.
    pub skin_c: Option<i32>,
    /// Package temperature, if known.
    pub die_c: Option<i32>,
}

/// The single skin decision -- ONE rule for one actuator (risk R9). Returns the curve to want.
///
/// A hot package (`die >= die_reflex`) or a missing skin reading pins `Cool`. Above the red
/// line (`skin_gate_c`) the curve is pinned `Cool`; between the line and the hysteresis release
/// point the previous curve is held, so a skin hovering near the line cannot flap the 2-state
/// curve. Otherwise the RELEASE state is `Quiet` (2026-10-12 closeout-4).
#[must_use]
pub fn skin_desired(
    i: SkinInputs,
    die_reflex_c: i32,
    skin_gate_c: Option<i32>,
    skin_gate_hyst_c: i32,
    prev: Curve,
) -> Curve {
    // Safety first (unchanged): a hot package or a missing skin still pins the cooling curve.
    if i.die_c.is_some_and(|d| d >= die_reflex_c) {
        return Curve::Cool;
    }
    let Some(skin) = i.skin_c else {
        return Curve::Cool;
    };
    let Some(gate) = skin_gate_c else {
        return Curve::Quiet;
    };
    // The skin red line (2026-11-05, revived from TASKS T8). Without it the CURVE-ONLY
    // configuration has NO hot branch at all -- it sat on the eco curve until the die reflex
    // at 92 C, while `quiet` was measured 12.9 C hotter than `cool` at 20 W (skin 48.2 C, past
    // the 43 C hard line). With the continuous fan the loop already owns the hot side, so this
    // is the fail-safe for the default and rollback configurations.
    if skin >= gate {
        return Curve::Cool;
    }
    // Hysteresis: entering `Cool` is immediate; leaving it waits until the skin falls below
    // `gate - hyst`. Inside the band the previous decision wins. `hyst = 0` is a pure threshold.
    let release = gate.saturating_sub(skin_gate_hyst_c.max(0));
    if prev == Curve::Cool && skin > release {
        return Curve::Cool;
    }
    // The RELEASE state is QUIET (2026-10-12, closeout-4). The old
    // `skin >= window.high -> Cool` branch ran the EC's cooling curve whenever the skin sat
    // inside `[window.low, window.high]` -- and the idle skin (29-32.5 C) does sit inside
    // `[28, 42]`, so `desired` was stuck at `cool` and the fan never stopped. No fragile
    // `skin <= N` threshold may come back (the idle skin drifts 28.6-32.5 C with room
    // temperature and this machine has no ambient sensor).
    Curve::Quiet
}

#[cfg(test)]
mod validate_tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        assert!(Params::default().validate().is_ok());
    }

    #[test]
    fn rejects_a_skin_hysteresis_outside_the_gate() {
        for hyst in [-1, 42] {
            let p = Params {
                skin_gate_c: Some(42),
                skin_gate_hyst_c: hyst,
                ..Params::default()
            };
            assert!(
                p.validate()
                    .unwrap_err()
                    .iter()
                    .any(|e| e.contains("skin_gate_hyst_c")),
                "hyst={hyst} must be rejected: {:?}",
                p.validate()
            );
        }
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
    fn rejects_unsorted_bootstrap() {
        let p = Params {
            bootstrap_at: vec![180, 45],
            ..Params::default()
        };
        assert!(
            p.validate()
                .unwrap_err()
                .iter()
                .any(|e| e.contains("ascending"))
        );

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

    /// TASKS S3 (F6): `low` is the only boundary of the cool-direction heartbeat, so a typo
    /// must be a startup error, not a silent 300 s -> 1800 s swap.
    #[test]
    fn the_heartbeat_boundary_is_validated() {
        for low in [0, -1, 61, 999] {
            let p = Params {
                low,
                ..Params::default()
            };
            let errs = p.validate().unwrap_err();
            assert!(
                errs.iter().any(|e| e.contains("low")),
                "low={low} must be refused: {errs:?}"
            );
        }
        for low in [1, 40, 60] {
            let p = Params {
                low,
                ..Params::default()
            };
            assert!(p.validate().is_ok(), "low={low} is a sane value");
        }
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

    // T8 §12.1-4: the per-tier PL envelope is where the VR/die constraint gets an actuator.
    #[test]
    fn the_pl_envelope_follows_the_tier() {
        assert_eq!(Spp::PowerSaver.pl_envelope_w(), 10);
        // TASKS r35 S2: balanced is 17 W (was 15), performance 20.
        assert_eq!(Spp::Balanced.pl_envelope_w(), 17);
        assert_eq!(Spp::Performance.pl_envelope_w(), 20);
    }

    // §12.1-4: the VR/die envelope loop -- ceiling with a VR/die pull-down and a hard floor.
    #[test]
    fn the_pl_envelope_loop_watches_vr_and_die() {
        // TASKS r35 S1: the up step also needs (rate && fan-stable) and no post-down hysteresis.
        assert_eq!(
            pl_envelope_step(20, 10, Some(45), Some(70), 3, true, false),
            11
        ); // room -> +1W
        assert_eq!(
            pl_envelope_step(20, 17, Some(48), Some(70), 3, true, false),
            17
        ); // dead-band -> hold
        assert_eq!(
            pl_envelope_step(20, 20, Some(50), Some(70), 3, true, false),
            19
        ); // VR pressure -> -1W
        assert_eq!(
            pl_envelope_step(20, 20, Some(52), Some(70), 3, true, false),
            17
        ); // VR hard -> -3W
        assert_eq!(
            pl_envelope_step(20, 20, Some(45), Some(92), 3, true, false),
            17
        ); // die hard -> -3W
        assert_eq!(pl_envelope_step(20, 12, None, None, 3, true, false), 12); // unknown -> hold
        assert_eq!(
            pl_envelope_step(3, 10, Some(52), Some(70), 10, true, false),
            3
        ); // clamped
        // The two new gates: a rate/fan block holds even in the room, and after a down step the
        // room line is 45 (room-2), so VR 46 no longer counts as room.
        assert_eq!(
            pl_envelope_step(20, 10, Some(45), Some(70), 3, false, false),
            10
        );
        assert_eq!(
            pl_envelope_step(20, 10, Some(46), Some(70), 3, true, true),
            10
        );
        assert_eq!(
            pl_envelope_step(20, 10, Some(44), Some(70), 3, true, true),
            11
        );
    }

    // §12.1-4 (hotfix v2.0.1): the PL skin role is a BOUNDED backstop, not a controller (the fan
    // is the skin's actuator). Below the line the VR/die decision passes through; at or above it
    // the cap steps down by a bounded 3 W, never straight to the floor; no reading also passes
    // through (the VR/die envelope is the fail-safe).
    #[test]
    fn the_pl_skin_backstop_only_steps_at_the_line() {
        assert_eq!(pl_skin_backstop(12, Some(41), 3), 12);
        assert_eq!(pl_skin_backstop(12, Some(42), 3), 12); // 42 no longer trips (was the cliff)
        assert_eq!(pl_skin_backstop(12, Some(43), 3), 9); // at the fan's 100 % point: -3 W
        assert_eq!(pl_skin_backstop(12, None, 3), 12);
        assert_eq!(pl_skin_backstop(5, Some(43), 3), 3); // stays above the floor
        assert_eq!(pl_skin_backstop(3, Some(43), 3), 3); // already at the floor: held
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

    // §7.2 + round 26 S6: the DISPLAYED tier is the OS lever actually in force.
    // `sv`+AC -> the user's tier; `sv`+battery -> power-saver (EPP forced to `power`);
    // `system` -> balanced in BOTH power states (`epp_for(System)` is `balance_performance`),
    // so a system-mode status must never claim the user's performance tier.
    #[test]
    fn the_effective_tier_folds_control_mode_and_battery() {
        use crate::ControlMode::{Sv, System};
        for tier in [Spp::Performance, Spp::Balanced, Spp::PowerSaver] {
            assert_eq!(effective_tier(tier, false, Sv), tier);
            assert_eq!(effective_tier(tier, true, Sv), Spp::PowerSaver);
            assert_eq!(effective_tier(tier, false, System), Spp::Balanced);
            assert_eq!(effective_tier(tier, true, System), Spp::Balanced);
        }
    }

    // §10①/④: the loop's ceiling and the applied limits must agree with the battery cap, so a
    // journal that prints the APPLIED PL never claims a wattage the executor will not take.
    #[test]
    fn the_loop_ceiling_and_applied_limits_respect_the_battery_cap() {
        assert_eq!(pl_loop_ceiling(20, false), 20);
        assert_eq!(pl_loop_ceiling(20, true), 10);
        assert_eq!(pl_loop_ceiling(15, true), 10);
        assert_eq!(pl_loop_ceiling(10, true), 10);

        // TASKS r35 S2: the continuous cap is 17 W (the official package power), so
        // performance keeps its 20 W short-term headroom as 17/20.
        assert_eq!(applied_pl_limits(20, false).pl1(), 17);
        assert_eq!(applied_pl_limits(20, false).pl2(), 20);
        assert_eq!(applied_pl_limits(17, false).pl1(), 17);
        assert_eq!(applied_pl_limits(12, false).pl1(), 12);
        // On battery both collapse to the cap, so the loop's value IS the applied one.
        assert_eq!(applied_pl_limits(20, true).pl1(), 10);
        assert_eq!(applied_pl_limits(20, true).pl2(), 10);
    }

    // 2026-10-12 closeout-4: the skin rule is "safety branches, else release to QUIET".
    // The window no longer decides anything: a hot skin is the continuous fan's problem (target
    // 38 C + the 43 C hard line), and a released curve must be quiet so the EC never runs its
    // cooling curve while the governor is not overriding the fan.
    #[test]
    fn the_skin_rule_orders_safety_and_fails_safe() {
        fn call(skin: Option<i32>, die: Option<i32>) -> Curve {
            skin_desired(
                SkinInputs {
                    skin_c: skin,
                    die_c: die,
                },
                92,
                None,
                3,
                Curve::Quiet,
            )
        }

        // The die reflex wins whatever the skin says.
        assert_eq!(call(Some(35), Some(95)), Curve::Cool);
        // A missing skin reading -> cool (fail safe), never quiet.
        assert_eq!(call(None, Some(40)), Curve::Cool);
        // Without a red line a hot skin stays quiet: the continuous fan owns the hot side.
        assert_eq!(call(Some(46), Some(40)), Curve::Quiet);
        // A comfortable (idle-band) skin -> quiet.
        assert_eq!(call(Some(30), Some(40)), Curve::Quiet);
        // Just below the die reflex, any skin -> quiet (no window, no dwell decides).
        assert_eq!(call(Some(40), Some(91)), Curve::Quiet);
    }

    // 2026-11-05: the skin red line is the curve-only configuration's hot branch (the default
    // and rollback config have no continuous fan, so without it nothing cools until die 92 C).
    #[test]
    fn the_skin_red_line_pins_cool_at_or_above_the_gate() {
        fn call(skin: Option<i32>, die: Option<i32>, gate: Option<i32>) -> Curve {
            skin_desired(
                SkinInputs {
                    skin_c: skin,
                    die_c: die,
                },
                92,
                gate,
                3,
                Curve::Quiet,
            )
        }

        // At and above the line -> cool, below it -> quiet.
        assert_eq!(call(Some(45), Some(40), Some(45)), Curve::Cool);
        assert_eq!(call(Some(46), Some(40), Some(45)), Curve::Cool);
        assert_eq!(call(Some(44), Some(40), Some(45)), Curve::Quiet);
        // The default red line is on and would catch the measured 48.2 C case.
        assert_eq!(
            call(Some(48), Some(40), Some(DEFAULT_SKIN_GATE_C)),
            Curve::Cool
        );
        // Off when unset (explicit opt-out), and the idle band is never caught.
        assert_eq!(call(Some(48), Some(40), None), Curve::Quiet);
        assert_eq!(call(Some(31), Some(40), Some(45)), Curve::Quiet);
        // A missing skin still fails safe even with no gate.
        assert_eq!(call(None, Some(40), None), Curve::Cool);
    }

    #[test]
    fn the_skin_gate_hysteresis_holds_the_previous_curve() {
        fn call(skin: i32, hyst: i32, prev: Curve) -> Curve {
            skin_desired(
                SkinInputs {
                    skin_c: Some(skin),
                    die_c: Some(40),
                },
                92,
                Some(42),
                hyst,
                prev,
            )
        }

        // Inside [39, 42) the previous decision wins: no flap around the line.
        assert_eq!(call(41, 3, Curve::Cool), Curve::Cool);
        assert_eq!(call(41, 3, Curve::Quiet), Curve::Quiet);
        // At/above the gate -> cool regardless of the previous state.
        assert_eq!(call(42, 3, Curve::Quiet), Curve::Cool);
        // At/below the release point -> quiet regardless of the previous state.
        assert_eq!(call(39, 3, Curve::Cool), Curve::Quiet);
        // `0` is a pure threshold (the old behaviour).
        assert_eq!(call(41, 0, Curve::Cool), Curve::Quiet);
    }

    // Stage 2 (hotfix v2.0.1): the continuous fan duty -- a PI law with a safety override + a slew
    // limit. `ki = 0` is the pure P law (the rollback); the integral is exercised separately.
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
            ki_centi_pct_c: 0,
            release_bleed_centi_pct: 0,
            die_hard_wind_integral: false,
        };
        // On target -> the idle floor.
        assert_eq!(fan_duty(Some(35.0), Some(60), 20, 0, &cfg).duty, 20);
        // 5 C over target -> +20 demand, rate-limited from 20 -> 25, then 30.
        assert_eq!(fan_duty(Some(40.0), Some(60), 20, 0, &cfg).duty, 25);
        assert_eq!(fan_duty(Some(40.0), Some(60), 25, 0, &cfg).duty, 30);
        // Hard safety -> 100 %, whatever the comfort demand (skin at the 43 C hard line).
        assert_eq!(fan_duty(Some(43.0), Some(60), 30, 0, &cfg).duty, 100);
        assert_eq!(fan_duty(Some(35.0), Some(92), 30, 0, &cfg).duty, 100);
        // The skin hard line WINDS the integral to the cap (die freezes it), so the exit from a
        // forced peak eases the fan down instead of limit-cycling.
        assert_eq!(
            fan_duty(Some(43.0), Some(60), 30, 0, &cfg).integral_centi,
            6000
        );
        assert_eq!(
            fan_duty(Some(35.0), Some(92), 30, 123, &cfg).integral_centi,
            123
        );
        // Missing skin -> duty_max (more air is the safe direction).
        assert_eq!(fan_duty(None, Some(60), 30, 0, &cfg).duty, 80);
        // Below target -> demand the floor, slewed.
        assert_eq!(fan_duty(Some(25.0), Some(60), 40, 0, &cfg).duty, 35);
        // The FAST die term raises the fan before the skin does: die 95 pulls (95-85)/5=2 C of
        // equivalent error even while the skin is on target.
        assert!(fan_duty(Some(35.0), Some(95), 20, 0, &cfg).duty > 20);
        // A dead band holds the duty against the 1-degree quantisation wobble at the target.
        let db = FanDutyCfg {
            deadband_c: 1,
            ..cfg
        };
        assert_eq!(fan_duty(Some(36.0), Some(60), 25, 0, &db).duty, 25);
        assert_eq!(fan_duty(Some(34.0), Some(60), 25, 0, &db).duty, 25);
        // ...but a real error still moves it, and the safety override still wins.
        assert_eq!(fan_duty(Some(40.0), Some(60), 25, 0, &db).duty, 30);
        assert_eq!(fan_duty(Some(43.0), Some(60), 25, 0, &db).duty, 100);
    }

    // Hotfix v2.0.1 (§7.3): the integral drives the steady-state error to zero. Simulate the
    // measured plant (skin falls ~0.17 C per duty-%) anchored so duty 0 sits at 42 C: the pure P
    // law parks the skin above 39 C, the PI law settles it inside the dead band of the 38 C
    // target. This is the exact regression the hotfix fixes, so `ki = 0` must fail the PI half.
    #[test]
    fn the_fan_integral_drives_the_steady_state_error_to_zero() {
        let a = 42.0_f64;
        let b = -0.17_f64;
        let base = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 38,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 0,
            release_bleed_centi_pct: 0,
            die_hard_wind_integral: false,
        };
        let run = |ki: i32| {
            let cfg = FanDutyCfg {
                ki_centi_pct_c: ki,
                ..base
            };
            let mut duty = 0u8;
            let mut integ = 0i32;
            let mut tail: Vec<i32> = Vec::new();
            for i in 0..240 {
                let skin = (a + b * f64::from(duty)).round() as i32;
                let out = fan_duty(Some(skin as f32), Some(60), duty, integ, &cfg);
                duty = out.duty;
                integ = out.integral_centi;
                if i >= 220 {
                    tail.push(skin);
                }
            }
            tail
        };
        let p_tail = run(0);
        let pi_tail = run(20);
        let p_mean = f64::from(p_tail.iter().sum::<i32>()) / p_tail.len() as f64;
        let pi_mean = f64::from(pi_tail.iter().sum::<i32>()) / pi_tail.len() as f64;
        let pi_swing = pi_tail.iter().max().unwrap() - pi_tail.iter().min().unwrap();
        assert!(
            (p_mean - 38.0).abs() > 1.0,
            "the pure P law parks the skin outside the dead band (the bug): {p_mean}"
        );
        assert!(
            (pi_mean - 38.0).abs() <= 1.0,
            "the integral settles the skin inside the target's dead band: {pi_mean}"
        );
        assert!(pi_swing <= 1, "the settled loop must not swing: {pi_swing}");
    }

    #[test]
    fn the_fan_integral_does_not_wind_up_and_releases_at_idle() {
        let cfg = FanDutyCfg {
            duty_min: 0,
            duty_max: 60,
            target_c: 38,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 50,
            release_bleed_centi_pct: 0,
            die_hard_wind_integral: false,
        };
        // A long over-temperature never demands past the cap (anti-wind-up).
        let mut duty = 0u8;
        let mut integ = 0i32;
        for _ in 0..500 {
            let out = fan_duty(Some(42.0), Some(60), duty, integ, &cfg);
            duty = out.duty;
            integ = out.integral_centi;
        }
        assert_eq!(duty, 60, "the integral is clamped to the duty cap");
        assert!(
            integ <= 60 * 100,
            "anti-wind-up bounds the integral: {integ}"
        );
        // Idle: skin below the target unwinds the integral and releases to duty 0.
        for _ in 0..500 {
            let out = fan_duty(Some(33.0), Some(60), duty, integ, &cfg);
            duty = out.duty;
            integ = out.integral_centi;
        }
        assert_eq!(
            duty, 0,
            "at/below target the fan releases (idle stays quiet)"
        );
        assert_eq!(integ, 0, "the integral unwinds to zero at idle");
    }

    // v2.0.6 (§7.1): a skin already BELOW the target must release the fan. The dead band held the
    // duty on BOTH sides, and because the running fan cools the skin INTO the band the loop
    // self-locked (measured: target 34, skin pinned at 32.55 C, raw error -1.45 C, duty held at
    // 14-20 % for 600 s and never released). The cold-side bleed walks the duty to the floor. The
    // `bleed = 0` arm is the self-proving half: it IS the old law and must not release.
    #[test]
    fn a_cold_in_band_skin_bleeds_the_fan_to_release() {
        let base = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 34,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 20,
            release_bleed_centi_pct: 0,
            die_hard_wind_integral: false,
        };
        let ticks_to_release = |bleed: u16, skin: f32| {
            let cfg = FanDutyCfg {
                release_bleed_centi_pct: bleed,
                ..base
            };
            let (mut duty, mut integ) = (60u8, 3000i32);
            for tick in 1..=240 {
                let out = fan_duty(Some(skin), Some(50), duty, integ, &cfg);
                duty = out.duty;
                integ = out.integral_centi;
                if duty == 0 {
                    return Some(tick);
                }
            }
            None
        };
        // 33.5 C is 0.5 C below the target -- inside the dead band, the exact spot that locked.
        assert_eq!(
            ticks_to_release(0, 33.5),
            None,
            "the OLD law (bleed = 0) must NOT release: this is the self-proving half of the test"
        );
        let ticks = ticks_to_release(500, 33.5).expect("the cold-side bleed must reach duty 0");
        assert!(
            ticks * 5 <= 120,
            "the release must complete within 120 s (5 s ticks), took {ticks} ticks"
        );
    }

    // v2.0.6 (§7.1, 2 and 3 of the case list): the HOT side is untouched. In-band and at/above the
    // target the duty must still HOLD (that hold is what killed the measured 43/h wobble) and the
    // fan must never release while the skin is warm.
    #[test]
    fn a_hot_in_band_skin_still_holds_and_never_releases() {
        let cfg = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 34,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 20,
            release_bleed_centi_pct: 500,
            die_hard_wind_integral: false,
        };
        // 34.5 C is 0.5 C ABOVE the target: in band, hot side -> HOLD, forever, whatever the state.
        for prev in [1u8, 25, 60, 100] {
            let (mut duty, mut integ) = (prev, 3000i32);
            for _ in 0..200 {
                let out = fan_duty(Some(34.5), Some(50), duty, integ, &cfg);
                assert_eq!(
                    out.duty, prev,
                    "the hot side of the band must hold {prev} %"
                );
                duty = out.duty;
                integ = out.integral_centi;
            }
            assert_ne!(duty, 0, "a warm skin must never release");
        }
        // A genuinely hot skin raises the duty (the bleed must not swallow the P term).
        let out = fan_duty(Some(40.0), Some(50), 20, 0, &cfg);
        assert!(
            out.duty > 20,
            "5 C over target must still raise the fan: {}",
            out.duty
        );
    }

    // v2.0.6 (§7.1, 4): with the new term at 0 and `ki = 0` the law is EXACTLY the pre-hotfix pure
    // P law -- the documented rollback.
    #[test]
    fn ki_zero_without_the_bleed_is_exactly_pure_p() {
        let cfg = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 34,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 0,
            release_bleed_centi_pct: 0,
            die_hard_wind_integral: false,
        };
        // 6 C over target -> want 36 %, rate-limited from 20 -> 25.
        assert_eq!(fan_duty(Some(40.0), Some(50), 20, 0, &cfg).duty, 25);
        // Inside the band the pure P law holds, on both sides (no bleed configured).
        assert_eq!(fan_duty(Some(34.5), Some(50), 20, 3000, &cfg).duty, 20);
        assert_eq!(fan_duty(Some(33.5), Some(50), 20, 3000, &cfg).duty, 20);
        // Below the band the P term demands the floor, still slewed.
        assert_eq!(fan_duty(Some(25.0), Some(50), 40, 0, &cfg).duty, 35);
    }

    // v2.0.6 (§7.1): the centi die term stays INSIDE the dead band below the hard line, so it never
    // moves the duty alone -- its role is to hold the cold-side bleed while the die is hot. A skin
    // at 33.5 C bleeds at a cold die; at die 90 C the die term lifts `err` back into the band and
    // the duty HOLDS.
    #[test]
    fn the_die_term_blocks_a_cold_bleed_while_the_die_is_hot() {
        let cfg = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 34,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 20,
            release_bleed_centi_pct: 500,
            die_hard_wind_integral: false,
        };
        // Cold die: 33.5 C is 0.5 C below target -> in-band cold -> bleed one step (40 -> 35).
        assert_eq!(fan_duty(Some(33.5), Some(50), 40, 1000, &cfg).duty, 35);
        // Same skin, die 90 C (inside [88, 92)): die term = (90-88)*100/5 = 40 centi lifts err to
        // +40, back inside the band on the HOT side -> HOLD, no release.
        assert_eq!(fan_duty(Some(33.5), Some(90), 40, 1000, &cfg).duty, 40);
        // The die hard line itself still forces 100 %.
        assert_eq!(fan_duty(Some(33.5), Some(92), 40, 1000, &cfg).duty, 100);
    }

    // v2.0.6 (§7.1/§7.2): the skin hard line compares the RAW reading, so it fires at exactly
    // 43.0 C -- not at the rounded 43 (i.e. raw 42.5) as it did while the fan took a rounded int.
    #[test]
    fn the_skin_hard_line_fires_at_raw_43() {
        let cfg = FanDutyCfg {
            duty_min: 0,
            duty_max: 100,
            target_c: 34,
            deadband_c: 1,
            kp_pct_c: 6,
            rate_pct: 5,
            die_target_c: 88,
            die_scale: 5,
            ki_centi_pct_c: 20,
            release_bleed_centi_pct: 500,
            die_hard_wind_integral: false,
        };
        assert_eq!(fan_duty(Some(43.0), Some(50), 30, 0, &cfg).duty, 100);
        // 42.9 C is below the line: a normal P step, NOT the forced 100 % (35 % here).
        assert_eq!(fan_duty(Some(42.9), Some(50), 30, 0, &cfg).duty, 35);
    }
}
