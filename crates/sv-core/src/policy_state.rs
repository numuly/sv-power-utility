//! The policy-file state (round 30 S4): intent, mode and the manual-fan marker.
//!
//! Three-state reads (missing/invalid/valid) with once-per-change journalling, plus the manual
//! edge the fan controller needs. The files are still read every tick (page-cache reads are
//! cheap and the task book keeps them), but the *state* lives in one struct so the loop cannot
//! grow a second copy of "which tier/mode are we in".

use crate::port::{Host, Journal};
use crate::{BootTime, ControlMode, Intent, ManualFan, PolicySource, Spp};

/// Auto-tier thresholds (round 33 S1 calibration, 2026-11-09).
///
/// The measured AC distribution: idle ~3 W, video ~8 W (peak 12.5), incremental compile
/// ~6-9 W, 8-thread/3D 12-20 W. The entry sits above the video peak and the exit above idle,
/// with a 6 W gap so a VR-limited power drop does not look like "load gone".
// TASKS r154: the tier follows "how many cores are busy", not the average. Average busy
// ranked a real 8T ffmpeg (8 cores at 66-76 %) BELOW a 7T stress (7 cores at 100 %), but
// the real wall-clock gain is +8.6 % for 8T ffmpeg and only +2 % for 7T. The per-core rule
// is: all cores busy for 10 s -> performance; any core free for 60 s -> balanced. The
// average is kept for display/diagnostics (`auto_busy`), never for this decision.
/// How long the busy must stay above entry before the upgrade (TASKS r152: 5 s -> 10 s, so a
/// 5 s burst is covered by balanced turbo; a sustained load still upgrades in one to two ticks).
pub const AUTO_ENTRY_S: u64 = 10;
/// How long the load must stay below exit before the downgrade.
pub const AUTO_EXIT_S: u64 = 60;
/// Minimum time on a tier before an UPGRADE. Split from the downgrade dwell (round 33.2 S1):
/// after performance -> balanced a resumed game must re-enter within 5 s + one tick, not wait
/// the 60 s downgrade dwell again (the old global dwell made a pause cost 65 s).
pub const AUTO_MIN_UP_S: u64 = 5;
/// Minimum time on a tier before a DOWNGRADE (anti-flap; the exit window is 60 s anyway).
pub const AUTO_MIN_DOWN_S: u64 = 60;

/// What the auto controller decided this tick.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoOutcome {
    /// The AC tier the controller wants (`balanced`/`performance`; battery is applied later).
    pub tier: Spp,
    pub changed: bool,
    pub reason: String,
    /// The package power the decision used, when readable (display/PL, not the threshold).
    pub load: Option<f64>,
    /// The CPU busy % (display/diagnostics; r154 does NOT use it for the threshold).
    pub busy: Option<u8>,
    /// How many cores were >50 % busy, and the core count (r154's threshold).
    pub busy_cores: Option<u8>,
    pub ncpu: Option<u8>,
    /// TASKS r43 T3: when the current tier began (BOOTTIME). `None` = never decided yet.
    /// Additive: the auto-tier file grew these three keys; readers that predate them see
    /// `None` and the tray renders `--`.
    pub since: Option<BootTime>,
    /// When the pending entry dwell began (load >= entry, waiting for `AUTO_ENTRY_S`).
    pub entry_since: Option<BootTime>,
    /// When the pending exit dwell began (load < exit, waiting for `AUTO_EXIT_S`).
    pub exit_since: Option<BootTime>,
}

/// The AC-load auto-tier state machine (round 33 S3).
///
/// It only chooses between `balanced` and `performance` on AC; battery is forced to
/// `power-saver` by [`crate::effective_tier`], and a manual intent bypasses the machine
/// entirely. `mode=system`, a missing power reading and a sensor loss HOLD the current tier
/// (never upgrade on unknown evidence).
#[derive(Clone, Debug)]
pub struct AutoTier {
    tier: Spp,
    /// When `tier` last changed.
    since: Option<BootTime>,
    entry_since: Option<BootTime>,
    exit_since: Option<BootTime>,
    reason: String,
    load: Option<f64>,
    busy: Option<u8>,
    busy_cores: Option<u8>,
    ncpu: Option<u8>,
}

impl Default for AutoTier {
    fn default() -> Self {
        Self {
            tier: Spp::Balanced,
            since: None,
            entry_since: None,
            exit_since: None,
            reason: "idle".to_owned(),
            load: None,
            busy: None,
            busy_cores: None,
            ncpu: None,
        }
    }
}

impl AutoTier {
    #[must_use]
    pub fn tier(&self) -> Spp {
        self.tier
    }

    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }

    #[must_use]
    pub fn load(&self) -> Option<f64> {
        self.load
    }

    /// TASKS r43 T3: the scheduler's clocks, for the published `auto-tier` record (the tray
    /// turns them into `entry 3/5 s` / `exit 45/60 s` / `下一步 2 s 后`).
    #[must_use]
    pub fn since(&self) -> Option<BootTime> {
        self.since
    }

    #[must_use]
    pub fn entry_since(&self) -> Option<BootTime> {
        self.entry_since
    }

    #[must_use]
    pub fn exit_since(&self) -> Option<BootTime> {
        self.exit_since
    }

    /// One outcome with the current clocks attached (TASKS r43 T3): every return path must
    /// carry them, or the tray would show a stale/absent timer.
    fn outcome(&self, tier: Spp, changed: bool, reason: String, load: Option<f64>) -> AutoOutcome {
        AutoOutcome {
            tier,
            changed,
            reason,
            load,
            busy: self.busy,
            busy_cores: self.busy_cores,
            ncpu: self.ncpu,
            since: self.since,
            entry_since: self.entry_since,
            exit_since: self.exit_since,
        }
    }

    fn clear_timers(&mut self) {
        self.entry_since = None;
        self.exit_since = None;
    }

    /// A manual intent: the controller yields and the manual tier stands.
    pub fn reset_manual(&mut self, tier: Spp) {
        self.tier = tier;
        self.since = None;
        self.clear_timers();
        self.reason = "manual".to_owned();
        self.load = None;
        self.busy = None;
        self.busy_cores = None;
        self.ncpu = None;
    }

    /// `auto` was just selected: start from the safe `balanced`.
    pub fn reset_auto(&mut self) {
        self.tier = Spp::Balanced;
        self.since = None;
        self.clear_timers();
        self.reason = "auto".to_owned();
        self.load = None;
        self.busy = None;
        self.busy_cores = None;
        self.ncpu = None;
    }

    /// One tick of the AC-load controller. `manual` is the fixed tier when the intent is not
    /// `auto`; `busy` is the CPU busy % (THE threshold) and `power` the governor's package
    /// watts (display + PL only).
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        now: BootTime,
        busy: Option<u8>,
        busy_cores: Option<u8>,
        ncpu: Option<u8>,
        power: Option<f64>,
        manual: Option<Spp>,
        battery: bool,
        control: ControlMode,
        sensor_down: bool,
    ) -> AutoOutcome {
        if let Some(tier) = manual {
            self.reset_manual(tier);
            return self.outcome(tier, false, "manual".to_owned(), None);
        }
        self.load = power;
        self.busy = busy;
        self.busy_cores = busy_cores;
        self.ncpu = ncpu;
        // Hold on unknown/unsafe evidence: never upgrade from a missing reading, a sensor
        // loss or while the governor is dormant in `system` mode. TASKS r154: the threshold
        // needs BOTH the per-core count and a non-zero core count.
        if control == ControlMode::System
            || sensor_down
            || busy.is_none()
            || busy_cores.is_none()
            || ncpu.is_none_or(|cores| cores == 0)
        {
            self.clear_timers();
            self.reason = if control == ControlMode::System {
                "hold (mode=system)"
            } else if sensor_down {
                "hold (sensor lost)"
            } else if busy.is_none() {
                "hold (no busy)"
            } else {
                "hold (no cores)"
            }
            .to_owned();
            return self.outcome(self.tier, false, self.reason.clone(), power);
        }
        if battery {
            // The AC tier is kept for the next AC plug; `effective_tier` forces power-saver.
            self.clear_timers();
            self.reason = "battery".to_owned();
            return self.outcome(self.tier, false, self.reason.clone(), power);
        }
        let busy_cores = busy_cores.unwrap_or(0);
        let ncpu = ncpu.unwrap_or(0);
        let all_busy = busy_cores == ncpu;
        // Split dwells: an upgrade may follow a recent downgrade quickly (a game resumed after
        // a pause must not wait a minute), a downgrade keeps the anti-flap 60 s.
        let up_dwell_ok = self
            .since
            .is_none_or(|since| now.saturating_since(since) >= AUTO_MIN_UP_S);
        let down_dwell_ok = self
            .since
            .is_none_or(|since| now.saturating_since(since) >= AUTO_MIN_DOWN_S);
        let mut changed = false;
        match self.tier {
            Spp::Balanced => {
                if all_busy {
                    let since = *self.entry_since.get_or_insert(now);
                    self.exit_since = None;
                    if up_dwell_ok && now.saturating_since(since) >= AUTO_ENTRY_S {
                        self.tier = Spp::Performance;
                        self.since = Some(now);
                        self.entry_since = None;
                        self.reason = "load".to_owned();
                        changed = true;
                    } else {
                        self.reason = "load (entry pending)".to_owned();
                    }
                } else {
                    self.entry_since = None;
                    self.reason = if !all_busy {
                        "idle".to_owned()
                    } else {
                        "between".to_owned()
                    };
                }
            }
            Spp::Performance => {
                if !all_busy {
                    let since = *self.exit_since.get_or_insert(now);
                    self.entry_since = None;
                    if down_dwell_ok && now.saturating_since(since) >= AUTO_EXIT_S {
                        self.tier = Spp::Balanced;
                        self.since = Some(now);
                        self.exit_since = None;
                        self.reason = "idle".to_owned();
                        changed = true;
                    } else {
                        self.reason = "idle (exit pending)".to_owned();
                    }
                } else {
                    self.exit_since = None;
                    self.reason = "load".to_owned();
                }
            }
            // The auto controller never selects these on AC; keep the state honest.
            Spp::PowerSaver => {
                self.tier = Spp::Balanced;
                self.since = Some(now);
                self.reason = "idle".to_owned();
            }
        }
        self.outcome(self.tier, changed, self.reason.clone(), power)
    }
}

/// What a manual-marker refresh did at an edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManualEdge {
    /// No change this tick.
    None,
    /// The marker stopped owning the fan (the human released it): the fan controller must
    /// discard its stale duty and force one explicit re-acquire.
    Cleared,
}

/// The classified policy files plus their dedup signatures.
#[derive(Clone, Debug)]
pub struct PolicyState {
    /// The user's intent (`auto` or a fixed tier), read from the intent file each tick.
    pub intent: Intent,
    /// The last classified intent read, so a steady file is not re-decided.
    last_tier: Option<(PolicySource, Option<Intent>, Option<String>)>,
    /// The AC-load auto controller (used when `intent == Auto`).
    pub auto: AutoTier,
    /// The effective tier last journalled (display only).
    last_effective: Option<Spp>,
    /// The control mode, read from the mode file each tick.
    pub mode: ControlMode,
    /// The mode file's provenance (TASKS r109 T151): `Invalid` must reach the turbo guard,
    /// because an unreadable mode is an error even though the effective mode is `system`.
    pub mode_source: PolicySource,
    /// The last classified control read.
    last_control: Option<(PolicySource, Option<ControlMode>, Option<String>)>,
    /// The last manual-marker classification, so an invalid marker warns once.
    last_manual: Option<ManualFan>,
    /// Whether a valid current-boot marker owns the fan this tick.
    pub manual_active: bool,
    /// Whether the unreadable power-supply state has been reported (TASKS S8).
    battery_unknown: bool,
}

impl Default for PolicyState {
    fn default() -> Self {
        Self {
            // The pre-first-read value; the file (or its absence) decides on the first tick.
            // A fixed `balanced` here keeps a steady manual file from logging a spurious
            // transition (the trace's manual scenarios stay byte-identical).
            intent: Intent::Manual(Spp::Balanced),
            last_tier: None,
            auto: AutoTier::default(),
            last_effective: None,
            mode: ControlMode::default(),
            mode_source: PolicySource::Missing,
            last_control: None,
            last_manual: None,
            manual_active: false,
            battery_unknown: false,
        }
    }
}

impl PolicyState {
    /// Read the user's tier, three-state (round 22; default `auto` since round 33 S3).
    ///
    /// Missing means "`auto`" (the governor then picks a tier from the AC load), journalled
    /// once; invalid falls back to the conservative fixed `balanced` and warns once. A valid
    /// file keeps the transition-only logging.
    pub fn refresh_intent<H: Host, J: Journal>(&mut self, host: &H, journal: &mut J) {
        let read = crate::classify_tier(host.read_intent());
        let signature = (read.source, read.value, read.error.clone());
        if self.last_tier.as_ref() == Some(&signature) {
            return;
        }
        self.last_tier = Some(signature);
        match read.source {
            PolicySource::Missing => {
                self.intent = Intent::Auto;
                self.auto.reset_auto();
                journal.event("intent: auto (default)");
            }
            PolicySource::Invalid => {
                // A corrupt intent file must never silently become `performance` (or auto):
                // fall back to the fixed, conservative `balanced` and say so once.
                self.intent = Intent::Manual(Spp::Balanced);
                self.auto.reset_manual(Spp::Balanced);
                if let Some(error) = &read.error {
                    journal.warn(&format!(
                        "{error}; using balanced (the conservative fallback, not the intent \
                         default)"
                    ));
                }
            }
            PolicySource::File => {
                let intent = read.effective();
                if intent != self.intent {
                    self.intent = intent;
                    match intent {
                        Intent::Manual(tier) => self.auto.reset_manual(tier),
                        Intent::Auto => self.auto.reset_auto(),
                    }
                    journal.event(&format!("intent: {intent}"));
                }
            }
        }
    }

    /// The AC tier currently in force: the manual tier, or the auto controller's choice.
    #[must_use]
    pub fn ac_tier(&self) -> Spp {
        self.intent.manual().unwrap_or_else(|| self.auto.tier())
    }

    /// The effective tier for PL/EPP: battery forces power-saver, `system` folds to balanced.
    ///
    /// TASKS r66 T73: an UNKNOWN AC state is not AC. It is fed through
    /// [`crate::battery_failsafe`], i.e. treated as battery -- the fail-safe direction.
    #[must_use]
    pub fn effective_tier(&self, battery: Option<bool>) -> Spp {
        crate::effective_tier(self.ac_tier(), crate::battery_failsafe(battery), self.mode)
    }

    /// Run the auto controller for this tick and journal the tier decision once per change.
    ///
    /// Returns the outcome; the caller publishes it for `sv-epp`/the CLI.
    #[allow(clippy::too_many_arguments)]
    pub fn step_auto<J: Journal>(
        &mut self,
        now: BootTime,
        busy: Option<u8>,
        busy_cores: Option<u8>,
        ncpu: Option<u8>,
        power: Option<f64>,
        battery: Option<bool>,
        sensor_down: bool,
        journal: &mut J,
    ) -> AutoOutcome {
        let manual = self.intent.manual();
        let outcome = self.auto.step(
            now,
            busy,
            busy_cores,
            ncpu,
            power,
            manual,
            // TASKS r66 T73: unknown AC state -> the battery branch (no upgrade to
            // performance); the auto controller must never trade a missing reading for watts.
            crate::battery_failsafe(battery),
            self.mode,
            sensor_down,
        );
        if outcome.changed {
            let load = outcome
                .load
                .map_or_else(|| "?".to_owned(), |watts| format!("{watts:.1}"));
            journal.event(&format!(
                "auto: {} (load {load}W; {})",
                outcome.tier, outcome.reason
            ));
        }
        // The effective-tier journal stays in `run()` (same place as before the auto layer);
        // the `auto:` line above is the decision itself.
        outcome
    }

    /// Read the control mode, three-state (round 22). Missing means the normal default
    /// (`system`); invalid means `system` **and one warning** (the safe direction).
    pub fn refresh_mode<H: Host, J: Journal>(&mut self, host: &H, journal: &mut J) {
        let read = crate::classify_control(host.read_mode());
        let signature = (read.source, read.value, read.error.clone());
        if self.last_control.as_ref() == Some(&signature) {
            return;
        }
        self.last_control = Some(signature);
        self.mode_source = read.source;
        let previous = self.mode;
        match read.source {
            PolicySource::Invalid => {
                self.mode = ControlMode::System;
                if previous != ControlMode::System {
                    journal.event("mode: system");
                }
                if let Some(error) = &read.error {
                    journal.warn(&format!("{error}; driving system mode (fail-safe)"));
                }
            }
            PolicySource::Missing => {
                self.mode = ControlMode::System;
                if previous != ControlMode::System {
                    journal.event("mode: system (default; no mode file)");
                }
            }
            PolicySource::File => {
                self.mode = read.effective();
                if self.mode != previous {
                    journal.event(&format!("mode: {}", self.mode.name()));
                }
            }
        }
    }

    /// Refresh the manual-marker truth table once per tick (round 22 S4).
    ///
    /// Only a marker from the current boot counts. An empty/malformed/unreadable marker is
    /// **not** manual: the governor keeps owning the fan (heat-safe) and says so once. Doing
    /// this every tick (not only where the fan is written) also covers `system` mode.
    pub fn refresh_manual<H: Host, J: Journal>(
        &mut self,
        host: &H,
        now: u64,
        journal: &mut J,
    ) -> ManualEdge {
        let read = host.manual_fan(now);
        if self.last_manual.as_ref() != Some(&read) {
            if let ManualFan::Invalid(reason) = &read {
                journal.warn(&format!(
                    "manual-fan marker invalid ({reason}); the governor keeps the fan"
                ));
            }
            self.last_manual = Some(read.clone());
        }
        let active = read.is_active();
        let edge = if self.manual_active && !active {
            ManualEdge::Cleared
        } else {
            ManualEdge::None
        };
        self.manual_active = active;
        edge
    }

    /// The active manual marker's duty (TASKS r120 T209).
    ///
    /// The governor needs it to keep the human's fan while it leaves the firmware 0xFF: the
    /// exit's first action is `Fsl(0)`, which drops the manual override.
    #[must_use]
    pub fn manual_speed(&self) -> Option<u8> {
        self.last_manual.as_ref().and_then(crate::ManualFan::speed)
    }

    /// Journal the effective tier (SV-TASKS §7.2): the tier whose OS lever is actually in
    /// force. On AC it is the user's tier; on battery the lever is forced to power-saver.
    /// Journalled on transitions only.
    pub fn note_effective_tier<J: Journal>(&mut self, battery: Option<bool>, journal: &mut J) {
        // TASKS r66 T73: once per EDGE, and the safe way round. The old line assumed AC,
        // which is exactly the case that may apply 0xFF or skip the 10 W cap.
        if battery.is_none() && !self.battery_unknown {
            self.battery_unknown = true;
            journal.warn(
                "power-supply state unreadable; failing SAFE as if on battery (10 W cap, \
                 power-saver lever, no vendor 0xFF) -- NOT assuming AC",
            );
        } else if battery.is_some() && self.battery_unknown {
            self.battery_unknown = false;
            let state = if battery == Some(true) {
                "battery"
            } else {
                "AC"
            };
            journal.event(&format!("power-supply state readable again: {state}"));
        }
        let effective = self.effective_tier(battery);
        if self.last_effective == Some(effective) {
            return;
        }
        self.last_effective = Some(effective);
        let base = self.ac_tier();
        if effective != base {
            let why = if self.mode == ControlMode::System {
                "mode=system: EPP is handed back to PPD (balance_performance)"
            } else {
                "on battery; the OS lever is forced to the power-saver personality"
            };
            journal.event(&format!(
                "effective tier: {effective} (base {base} -- {why})"
            ));
        } else {
            journal.event(&format!("effective tier: {effective}"));
        }
    }

    /// Drop the CLI's manual-fan marker on entering `system` (TASKS S1). Best-effort; a dry
    /// run touches no state at all.
    pub fn clear_manual_marker<H: Host, J: Journal>(
        &self,
        host: &H,
        journal: &mut J,
        dry_run: bool,
    ) {
        if dry_run {
            return;
        }
        if let Err(err) = host.clear_manual_fan() {
            journal.warn(&format!("cannot clear the manual-fan marker: {err}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The journal is not what this module's tests assert; swallow it.
    struct SilentJournal;
    impl Journal for SilentJournal {
        fn event(&self, _msg: &str) {}
        fn warn(&self, _msg: &str) {}
        fn fatal(&self, _msg: &str) {}
    }

    fn at(seconds: u64) -> BootTime {
        BootTime(1000 + seconds)
    }

    /// Drive one tick with a per-core shape (the r154 threshold). `power`/`busy` are display.
    fn step_c(
        auto: &mut AutoTier,
        t: u64,
        busy_cores: Option<u8>,
        ncpu: Option<u8>,
        power: Option<f64>,
    ) -> AutoOutcome {
        auto.step(
            at(t),
            Some(50),
            busy_cores,
            ncpu,
            power,
            None,
            false,
            ControlMode::Sv,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn step_ctx(
        auto: &mut AutoTier,
        t: u64,
        busy_cores: Option<u8>,
        ncpu: Option<u8>,
        power: Option<f64>,
        battery: bool,
        control: ControlMode,
        sensor_down: bool,
    ) -> AutoOutcome {
        auto.step(
            at(t),
            Some(50),
            busy_cores,
            ncpu,
            power,
            None,
            battery,
            control,
            sensor_down,
        )
    }

    /// TASKS r154: 1..7 busy cores stay balanced for 60 s; only 8/8 upgrades.
    #[test]
    fn one_to_seven_busy_cores_stay_balanced_and_eight_enters() {
        for cores in 1..=7 {
            let mut auto = AutoTier::default();
            for t in (0..=60).step_by(5) {
                assert_eq!(
                    step_c(&mut auto, t, Some(cores), Some(8), Some(12.0)).tier,
                    Spp::Balanced,
                    "{cores}/8 at {t}s must stay balanced"
                );
            }
        }
        let mut auto = AutoTier::default();
        assert_eq!(
            step_c(&mut auto, 0, Some(8), Some(8), Some(17.0)).tier,
            Spp::Balanced
        );
        assert_eq!(
            step_c(&mut auto, 5, Some(8), Some(8), Some(17.0)).tier,
            Spp::Balanced
        );
        let out = step_c(&mut auto, 10, Some(8), Some(8), Some(17.0));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
        assert_eq!(out.reason, "load");
        assert_eq!(out.busy_cores, Some(8));
        assert_eq!(out.ncpu, Some(8));
    }

    /// TASKS r154: once in performance, 7/8 (one core free) exits after 60 s.
    #[test]
    fn eight_to_seven_cores_exits_after_sixty_seconds() {
        let mut auto = AutoTier::default();
        step_c(&mut auto, 0, Some(8), Some(8), Some(17.0));
        step_c(&mut auto, 10, Some(8), Some(8), Some(17.0));
        assert_eq!(auto.tier(), Spp::Performance);
        assert_eq!(
            step_c(&mut auto, 15, Some(7), Some(8), Some(12.0)).tier,
            Spp::Performance
        );
        assert_eq!(
            step_c(&mut auto, 74, Some(7), Some(8), Some(12.0)).tier,
            Spp::Performance
        );
        let out = step_c(&mut auto, 75, Some(7), Some(8), Some(12.0));
        assert_eq!(out.tier, Spp::Balanced, "60 s with a free core downgrades");
        assert!(out.changed);
        assert_eq!(out.reason, "idle");
    }

    /// 8T -> 6/5/4/3/2/1 all exit after the same 60 s window.
    #[test]
    fn eight_to_six_or_lower_exits_after_sixty_seconds() {
        for cores in 1..=6 {
            let mut auto = AutoTier::default();
            step_c(&mut auto, 0, Some(8), Some(8), Some(17.0));
            step_c(&mut auto, 10, Some(8), Some(8), Some(17.0));
            assert_eq!(auto.tier(), Spp::Performance);
            assert_eq!(
                step_c(&mut auto, 15, Some(cores), Some(8), Some(12.0)).tier,
                Spp::Performance
            );
            assert_eq!(
                step_c(&mut auto, 74, Some(cores), Some(8), Some(12.0)).tier,
                Spp::Performance
            );
            assert_eq!(
                step_c(&mut auto, 75, Some(cores), Some(8), Some(12.0)).tier,
                Spp::Balanced,
                "{cores}/8 must exit after 60 s"
            );
        }
    }

    /// A missing core reading (or a zero core count) holds, never upgrades.
    #[test]
    fn missing_cores_hold_instead_of_upgrading() {
        let mut auto = AutoTier::default();
        let out = step_c(&mut auto, 0, None, None, Some(20.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(out.reason, "hold (no cores)");
        let out = step_c(&mut auto, 10, Some(1), Some(0), Some(20.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(out.reason, "hold (no cores)");
        // A performance tier also holds when the next reading is missing.
        step_c(&mut auto, 20, Some(8), Some(8), Some(17.0));
        step_c(&mut auto, 30, Some(8), Some(8), Some(17.0));
        assert_eq!(auto.tier(), Spp::Performance);
        let out = step_c(&mut auto, 35, None, None, Some(17.0));
        assert_eq!(out.tier, Spp::Performance);
        assert_eq!(out.reason, "hold (no cores)");
    }

    #[test]
    fn battery_system_sensor_loss_and_manual_still_win_over_cores() {
        let mut auto = AutoTier::default();
        let out = step_ctx(
            &mut auto,
            0,
            Some(8),
            Some(8),
            Some(20.0),
            true,
            ControlMode::Sv,
            false,
        );
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(out.reason, "battery");
        let out = step_ctx(
            &mut auto,
            10,
            Some(8),
            Some(8),
            Some(20.0),
            false,
            ControlMode::System,
            false,
        );
        assert_eq!(out.reason, "hold (mode=system)");
        let out = step_ctx(
            &mut auto,
            20,
            Some(8),
            Some(8),
            Some(20.0),
            false,
            ControlMode::Sv,
            true,
        );
        assert_eq!(out.reason, "hold (sensor lost)");
        let out = auto.step(
            at(30),
            Some(50),
            Some(8),
            Some(8),
            Some(20.0),
            Some(Spp::PowerSaver),
            false,
            ControlMode::Sv,
            false,
        );
        assert_eq!(out.tier, Spp::PowerSaver);
        assert_eq!(out.reason, "manual");
    }

    /// TASKS r43 T3: every outcome carries the scheduler's clocks.
    #[test]
    fn the_auto_outcome_carries_the_dwell_clocks() {
        let mut auto = AutoTier::default();
        let out = step_c(&mut auto, 0, Some(1), Some(8), Some(3.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(
            (out.since, out.entry_since, out.exit_since),
            (None, None, None)
        );

        let out = step_c(&mut auto, 10, Some(8), Some(8), Some(17.0));
        assert_eq!(out.reason, "load (entry pending)");
        assert_eq!(out.entry_since, Some(at(10)));
        assert_eq!(out.since, None);

        let out = step_c(&mut auto, 20, Some(8), Some(8), Some(17.0));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
        assert_eq!(out.entry_since, None);
        assert_eq!(out.since, Some(at(20)));

        let out = step_c(&mut auto, 30, Some(7), Some(8), Some(12.0));
        assert_eq!(out.reason, "idle (exit pending)");
        assert_eq!(out.exit_since, Some(at(30)));
        assert_eq!(out.since, Some(at(20)));

        let out = step_c(&mut auto, 90, Some(7), Some(8), Some(12.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(out.exit_since, None);
        assert_eq!(out.since, Some(at(90)));

        let out = step_c(&mut auto, 130, None, None, Some(12.0));
        assert_eq!(out.reason, "hold (no cores)");
        assert_eq!(out.entry_since, None);
        assert_eq!(out.exit_since, None);
        assert_eq!(out.since, Some(at(90)));

        let out = step_ctx(
            &mut auto,
            150,
            Some(8),
            Some(8),
            Some(20.0),
            true,
            ControlMode::Sv,
            false,
        );
        assert_eq!(out.reason, "battery");
        assert_eq!((out.entry_since, out.exit_since), (None, None));

        let out = auto.step(
            at(160),
            Some(50),
            Some(8),
            Some(8),
            Some(20.0),
            Some(Spp::PowerSaver),
            false,
            ControlMode::Sv,
            false,
        );
        assert_eq!(out.reason, "manual");
        assert_eq!(
            (out.since, out.entry_since, out.exit_since),
            (None, None, None)
        );
    }

    #[test]
    fn a_resumed_load_reenters_within_ten_seconds_after_a_pause() {
        let mut auto = AutoTier::default();
        assert_eq!(
            step_c(&mut auto, 0, Some(8), Some(8), Some(20.0)).tier,
            Spp::Balanced
        );
        assert_eq!(
            step_c(&mut auto, 10, Some(8), Some(8), Some(20.0)).tier,
            Spp::Performance
        );
        assert_eq!(
            step_c(&mut auto, 15, Some(1), Some(8), Some(3.0)).tier,
            Spp::Performance
        );
        assert_eq!(
            step_c(&mut auto, 75, Some(1), Some(8), Some(3.0)).tier,
            Spp::Balanced
        );
        assert_eq!(
            step_c(&mut auto, 80, Some(8), Some(8), Some(20.0)).tier,
            Spp::Balanced
        );
        let out = step_c(&mut auto, 90, Some(8), Some(8), Some(20.0));
        assert_eq!(out.tier, Spp::Performance, "a resumed load re-enters fast");
        assert!(out.changed);
    }

    #[test]
    fn core_jitter_does_not_flap() {
        // Balanced: alternate 7/8 and 8/8 every 5 s. The 7 clears the entry timer before
        // the 10 s window is met, so the tier stays balanced.
        let mut auto = AutoTier::default();
        let mut t = 0;
        while t < 300 {
            let cores = if (t / 5) % 2 == 0 { 8 } else { 7 };
            assert_eq!(
                step_c(&mut auto, t, Some(cores), Some(8), Some(17.0)).tier,
                Spp::Balanced
            );
            t += 5;
        }
        // Performance: 7/8 and 8/8 alternate; the 8 clears the exit timer before 60 s.
        let mut auto = AutoTier::default();
        step_c(&mut auto, 0, Some(8), Some(8), Some(17.0));
        step_c(&mut auto, 20, Some(8), Some(8), Some(17.0));
        assert_eq!(auto.tier(), Spp::Performance);
        let mut t = 21;
        while t < 300 {
            let cores = if (t / 5) % 2 == 0 { 8 } else { 7 };
            assert_eq!(
                step_c(&mut auto, t, Some(cores), Some(8), Some(17.0)).tier,
                Spp::Performance
            );
            t += 5;
        }
    }

    #[test]
    fn vr_suppressed_power_keeps_performance_while_all_cores_are_busy() {
        let mut auto = AutoTier::default();
        step_c(&mut auto, 0, Some(8), Some(8), Some(20.0));
        step_c(&mut auto, 10, Some(8), Some(8), Some(20.0));
        assert_eq!(auto.tier(), Spp::Performance);
        for t in [30, 60, 120] {
            assert_eq!(
                step_c(&mut auto, t, Some(8), Some(8), Some(12.0)).tier,
                Spp::Performance,
                "8 cores busy with only 12 W is still all busy"
            );
        }
    }

    #[test]
    fn auto_min_dwell_blocks_a_fast_bounce() {
        let mut auto = AutoTier::default();
        step_c(&mut auto, 0, Some(8), Some(8), Some(17.0));
        step_c(&mut auto, 30, Some(8), Some(8), Some(17.0));
        assert_eq!(auto.tier(), Spp::Performance);
        assert_eq!(
            step_c(&mut auto, 61, Some(1), Some(8), Some(12.0)).tier,
            Spp::Performance
        );
        assert_eq!(
            step_c(&mut auto, 121, Some(1), Some(8), Some(12.0)).tier,
            Spp::Balanced
        );
    }

    /// TASKS r155: the average busy is not a threshold, but it IS the trust gate: it comes
    /// from the same /proc/stat read as the core count. A missing average means the tick's
    /// sample is unusable -> hold, even if a core count happens to be present.
    #[test]
    fn a_missing_average_busy_holds_even_with_cores() {
        let mut auto = AutoTier::default();
        let out = auto.step(
            at(0),
            None,
            Some(8),
            Some(8),
            Some(17.0),
            None,
            false,
            ControlMode::Sv,
            false,
        );
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(out.reason, "hold (no busy)");
        let out = auto.step(
            at(10),
            None,
            Some(8),
            Some(8),
            Some(17.0),
            None,
            false,
            ControlMode::Sv,
            false,
        );
        assert_eq!(out.tier, Spp::Balanced);
        // With a valid average, the same 8/8 upgrades after the 10 s window.
        step_c(&mut auto, 20, Some(8), Some(8), Some(17.0));
        let out = step_c(&mut auto, 30, Some(8), Some(8), Some(17.0));
        assert_eq!(out.tier, Spp::Performance);
    }

    #[test]
    fn auto_holds_under_mode_system_even_with_all_cores_busy() {
        let mut auto = AutoTier::default();
        let out = step_ctx(
            &mut auto,
            0,
            Some(8),
            Some(8),
            Some(20.0),
            false,
            ControlMode::System,
            false,
        );
        assert_eq!(out.tier, Spp::Balanced);
        assert!(!out.changed);
        assert_eq!(out.reason, "hold (mode=system)");
    }

    /// TASKS r66 T73: the unknown AC state is still folded to battery.
    #[test]
    fn an_unknown_power_source_reads_as_battery_not_as_ac() {
        let mut state = PolicyState {
            intent: Intent::Manual(Spp::Performance),
            mode: ControlMode::Sv,
            ..PolicyState::default()
        };
        assert_eq!(state.effective_tier(None), Spp::PowerSaver);
        assert_eq!(state.effective_tier(Some(false)), Spp::Performance);
        assert_eq!(state.effective_tier(Some(true)), Spp::PowerSaver);

        state.intent = Intent::Auto;
        let mut journal = SilentJournal;
        let out = state.step_auto(
            at(0),
            Some(50),
            Some(8),
            Some(8),
            None,
            None,
            false,
            &mut journal,
        );
        assert!(!out.changed);
        assert_eq!(out.reason, "battery");
        assert_eq!(out.tier, Spp::Balanced);
    }
}
