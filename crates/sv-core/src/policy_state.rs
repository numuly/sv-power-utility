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
// TASKS r151/r152: the tier follows CPU BUSY, not package watts. Power is a coupled, lagging
// signal kept for display and the PL ceiling. Measured 2026-11-20 (AC, turbo auto=0):
// 1T 13.6 %, 2T 26.0 %, 3T 37.5 %, 4T 50.6 %, 8T 100 %.
//
// r152 measured a REAL 4-thread load (ffmpeg 1080p transcode, 2 runs per tier):
// sustained 29.55 s (balanced) vs 28.80 s (performance) = +2.6 % (below 5 %), and a 5 s
// burst 358 vs 369 frames = +3.1 % (below 5 %). r153 repeated the real wall clock for
// 3T/4T/5T/6T/7T: +2.1/+2.6/+1.8/+1.8/+2.0 %, all below 5 %. Only a saturating 8T
// (stress busy 100 %) is worth performance: 4 real ffmpeg 8T runs were 27.56 s vs
// 25.18 s median (+8.6 %). So entry 90 / exit 80: 8T enters; 7T (87.5) holds only when
// already in performance; 6T and below leave after 60 s. Entry window 10 s keeps a 5 s
// burst on balanced turbo.
pub const AUTO_ENTRY_BUSY: u8 = 90;
pub const AUTO_EXIT_BUSY: u8 = 80;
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
    /// The CPU busy % the decision used, when readable (TASKS r151: THE threshold).
    pub busy: Option<u8>,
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
    }

    /// `auto` was just selected: start from the safe `balanced`.
    pub fn reset_auto(&mut self) {
        self.tier = Spp::Balanced;
        self.since = None;
        self.clear_timers();
        self.reason = "auto".to_owned();
        self.load = None;
        self.busy = None;
    }

    /// One tick of the AC-load controller. `manual` is the fixed tier when the intent is not
    /// `auto`; `busy` is the CPU busy % (THE threshold) and `power` the governor's package
    /// watts (display + PL only).
    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        now: BootTime,
        busy: Option<u8>,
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
        // Hold on unknown/unsafe evidence: never upgrade from a missing reading, a sensor
        // loss or while the governor is dormant in `system` mode. TASKS r151: a missing BUSY
        // reading holds exactly like a missing power reading (never "assume idle").
        if control == ControlMode::System || sensor_down || busy.is_none() {
            self.clear_timers();
            self.reason = if control == ControlMode::System {
                "hold (mode=system)"
            } else if sensor_down {
                "hold (sensor lost)"
            } else {
                "hold (no busy)"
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
        let busy = busy.unwrap_or(0);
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
                if busy >= AUTO_ENTRY_BUSY {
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
                    self.reason = if busy < AUTO_EXIT_BUSY {
                        "idle".to_owned()
                    } else {
                        "between".to_owned()
                    };
                }
            }
            Spp::Performance => {
                if busy < AUTO_EXIT_BUSY {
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
    pub fn step_auto<J: Journal>(
        &mut self,
        now: BootTime,
        busy: Option<u8>,
        power: Option<f64>,
        battery: Option<bool>,
        sensor_down: bool,
        journal: &mut J,
    ) -> AutoOutcome {
        let manual = self.intent.manual();
        let outcome = self.auto.step(
            now,
            busy,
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

    fn step(auto: &mut AutoTier, t: u64, busy: Option<u8>, power: Option<f64>) -> AutoOutcome {
        auto.step(at(t), busy, power, None, false, ControlMode::Sv, false)
    }

    fn step_ctx(
        auto: &mut AutoTier,
        t: u64,
        busy: Option<u8>,
        power: Option<f64>,
        battery: bool,
        control: ControlMode,
        sensor_down: bool,
    ) -> AutoOutcome {
        auto.step(at(t), busy, power, None, battery, control, sensor_down)
    }

    /// TASKS r151 S1: the old power threshold (13 W) fired on a single thread because
    /// 12.65 W sits on it; busy 13 % must stay balanced for 45 s.
    #[test]
    fn one_thread_stays_balanced_for_45_seconds() {
        let mut auto = AutoTier::default();
        for t in (0..=45).step_by(5) {
            let out = step(&mut auto, t, Some(13), Some(12.65));
            assert_eq!(out.tier, Spp::Balanced, "1T at {t}s must stay balanced");
            assert_eq!(out.busy, Some(13), "the decision records the busy it used");
        }
    }

    /// TASKS r153: entry is 90 %, so 1T..7T (13..87 %) stay balanced; only 8T (100 %)
    /// enters after the 10 s window.
    #[test]
    fn one_to_seven_threads_stay_balanced_and_eight_enters() {
        let mut auto = AutoTier::default();
        for busy in [13, 25, 37, 50, 62, 75, 87] {
            for t in (0..=60).step_by(5) {
                assert_eq!(
                    step(&mut auto, t, Some(busy), Some(16.9)).tier,
                    Spp::Balanced,
                    "{busy}% at {t}s must stay balanced (entry 90)"
                );
            }
        }
        assert_eq!(
            step(&mut auto, 65, Some(100), Some(16.9)).tier,
            Spp::Balanced
        );
        assert_eq!(
            step(&mut auto, 75, Some(100), Some(16.9)).tier,
            Spp::Performance
        );
    }

    /// 4T -> 1T: 60 s below exit (20) returns to balanced; the old 7 W exit could not.
    #[test]
    fn four_to_one_thread_exits_after_sixty_seconds() {
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(100), Some(16.9));
        step(&mut auto, 10, Some(100), Some(16.9));
        assert_eq!(auto.tier(), Spp::Performance);
        assert_eq!(
            step(&mut auto, 15, Some(13), Some(12.65)).tier,
            Spp::Performance
        );
        assert_eq!(
            step(&mut auto, 74, Some(13), Some(12.65)).tier,
            Spp::Performance
        );
        let out = step(&mut auto, 75, Some(13), Some(12.65));
        assert_eq!(out.tier, Spp::Balanced, "60 s below exit downgrades");
        assert!(out.changed);
        assert_eq!(out.reason, "idle");
    }

    /// VR can suppress package power to 12 W while all cores are 100 % busy: power is not
    /// the threshold any more, the tier must stay performance.
    #[test]
    fn vr_suppressed_power_keeps_performance_while_busy_is_high() {
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(100), Some(20.0));
        step(&mut auto, 10, Some(100), Some(20.0));
        assert_eq!(auto.tier(), Spp::Performance);
        for t in [30, 60, 120] {
            assert_eq!(
                step(&mut auto, t, Some(100), Some(12.0)).tier,
                Spp::Performance,
                "a 12 W VR-suppressed machine is still 100 % busy"
            );
        }
    }

    #[test]
    fn a_missing_busy_holds_instead_of_upgrading() {
        let mut auto = AutoTier::default();
        let out = step(&mut auto, 0, None, Some(20.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(out.reason, "hold (no busy)");
        assert!(!out.changed);
        // A performance tier also holds when the next reading is missing.
        step(&mut auto, 10, Some(100), Some(16.9));
        step(&mut auto, 20, Some(100), Some(16.9));
        assert_eq!(auto.tier(), Spp::Performance);
        let out = step(&mut auto, 25, None, Some(16.9));
        assert_eq!(out.tier, Spp::Performance);
        assert_eq!(out.reason, "hold (no busy)");
    }

    #[test]
    fn battery_system_sensor_loss_and_manual_still_win_over_busy() {
        let mut auto = AutoTier::default();
        let out = step_ctx(
            &mut auto,
            0,
            Some(100),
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
            Some(100),
            Some(20.0),
            false,
            ControlMode::System,
            false,
        );
        assert_eq!(out.reason, "hold (mode=system)");
        let out = step_ctx(
            &mut auto,
            20,
            Some(100),
            Some(20.0),
            false,
            ControlMode::Sv,
            true,
        );
        assert_eq!(out.reason, "hold (sensor lost)");
        let out = auto.step(
            at(30),
            Some(100),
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
        let out = step(&mut auto, 0, Some(10), Some(3.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(
            (out.since, out.entry_since, out.exit_since),
            (None, None, None)
        );

        let out = step(&mut auto, 10, Some(100), Some(16.9));
        assert_eq!(out.reason, "load (entry pending)");
        assert_eq!(out.entry_since, Some(at(10)));
        assert_eq!(out.since, None);

        let out = step(&mut auto, 20, Some(100), Some(16.9));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
        assert_eq!(out.entry_since, None);
        assert_eq!(out.since, Some(at(20)));

        let out = step(&mut auto, 30, Some(10), Some(12.0));
        assert_eq!(out.reason, "idle (exit pending)");
        assert_eq!(out.exit_since, Some(at(30)));
        assert_eq!(out.since, Some(at(20)));

        let out = step(&mut auto, 90, Some(10), Some(12.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(out.exit_since, None);
        assert_eq!(out.since, Some(at(90)));

        let out = step(&mut auto, 120, None, Some(12.0));
        assert_eq!(out.reason, "hold (no busy)");
        assert_eq!(out.entry_since, None);
        assert_eq!(out.exit_since, None);
        assert_eq!(out.since, Some(at(90)));

        let out = step_ctx(
            &mut auto,
            150,
            Some(100),
            Some(20.0),
            true,
            ControlMode::Sv,
            false,
        );
        assert_eq!(out.reason, "battery");
        assert_eq!((out.entry_since, out.exit_since), (None, None));

        let out = auto.step(
            at(160),
            Some(100),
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
            step(&mut auto, 0, Some(100), Some(20.0)).tier,
            Spp::Balanced
        );
        assert_eq!(
            step(&mut auto, 10, Some(100), Some(20.0)).tier,
            Spp::Performance
        );
        assert_eq!(
            step(&mut auto, 15, Some(10), Some(3.0)).tier,
            Spp::Performance
        );
        assert_eq!(step(&mut auto, 75, Some(10), Some(3.0)).tier, Spp::Balanced);
        assert_eq!(
            step(&mut auto, 80, Some(100), Some(20.0)).tier,
            Spp::Balanced
        );
        let out = step(&mut auto, 90, Some(100), Some(20.0));
        assert_eq!(out.tier, Spp::Performance, "a resumed load re-enters fast");
        assert!(out.changed);
    }

    #[test]
    fn threshold_jitter_does_not_flap() {
        let mut auto = AutoTier::default();
        // Entry 90: alternate 89/91 every 5 s. The 89 clears the pending timer before the
        // 10 s window is ever met, so the tier stays balanced.
        let mut t = 0;
        while t < 300 {
            let busy = if (t / 5) % 2 == 0 { 91 } else { 89 };
            assert_eq!(
                step(&mut auto, t, Some(busy), Some(16.9)).tier,
                Spp::Balanced
            );
            t += 5;
        }
        // Exit 80: a performance tier with 81/79 jitter must not downgrade early.
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(100), Some(16.9));
        step(&mut auto, 20, Some(100), Some(16.9));
        assert_eq!(auto.tier(), Spp::Performance);
        let mut t = 31;
        while t < 300 {
            let busy = if (t / 5) % 2 == 0 { 81 } else { 79 };
            assert_eq!(
                step(&mut auto, t, Some(busy), Some(16.9)).tier,
                Spp::Performance
            );
            t += 5;
        }
    }

    /// TASKS r153: once in performance, 7T (87.5 %) holds; 6T (75 %) leaves after 60 s.
    #[test]
    fn seven_threads_hold_and_six_threads_exit() {
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(100), Some(16.9));
        step(&mut auto, 10, Some(100), Some(16.9));
        assert_eq!(auto.tier(), Spp::Performance);
        for t in (15..=135).step_by(5) {
            assert_eq!(
                step(&mut auto, t, Some(87), Some(16.9)).tier,
                Spp::Performance,
                "7T at {t}s must hold (87 > exit 80)"
            );
        }
        // 6T is below exit: the 60 s window starts now, and it holds for 59 s.
        assert_eq!(
            step(&mut auto, 140, Some(75), Some(16.9)).tier,
            Spp::Performance
        );
        assert_eq!(
            step(&mut auto, 199, Some(75), Some(16.9)).tier,
            Spp::Performance
        );
        assert_eq!(
            step(&mut auto, 200, Some(75), Some(16.9)).tier,
            Spp::Balanced
        );
    }

    #[test]
    fn busy_zero_and_full_are_plain_readings() {
        let mut auto = AutoTier::default();
        assert_eq!(step(&mut auto, 0, Some(0), Some(3.0)).tier, Spp::Balanced);
        assert_eq!(
            step(&mut auto, 10, Some(100), Some(20.0)).tier,
            Spp::Balanced
        );
        assert_eq!(step(&mut auto, 20, Some(0), Some(3.0)).tier, Spp::Balanced);
        assert_eq!(
            step(&mut auto, 40, Some(100), Some(20.0)).tier,
            Spp::Balanced
        );
        let out = step(&mut auto, 70, Some(100), Some(20.0));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
        assert_eq!(
            step(&mut auto, 80, Some(0), Some(3.0)).tier,
            Spp::Performance
        );
        assert_eq!(step(&mut auto, 140, Some(0), Some(3.0)).tier, Spp::Balanced);
    }

    #[test]
    fn auto_min_dwell_blocks_a_fast_bounce() {
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(100), Some(16.9));
        step(&mut auto, 30, Some(100), Some(16.9));
        assert_eq!(auto.tier(), Spp::Performance);
        assert_eq!(
            step(&mut auto, 61, Some(10), Some(12.0)).tier,
            Spp::Performance
        );
        assert_eq!(
            step(&mut auto, 121, Some(10), Some(12.0)).tier,
            Spp::Balanced
        );
    }

    /// TASKS r66 T73: the three-state AC signal is folded the SAFE way at its two entry
    /// points -- an unknown reading must not become AC.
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
        let out = state.step_auto(at(0), Some(100), Some(20.0), None, false, &mut journal);
        assert!(!out.changed);
        assert_eq!(out.reason, "battery");
        assert_eq!(out.tier, Spp::Balanced);
    }

    #[test]
    fn auto_does_not_flap_on_ac_battery_bounces() {
        let mut auto = AutoTier::default();
        for (i, battery) in [false, true, false, true, false, true, false]
            .into_iter()
            .enumerate()
        {
            let out = step_ctx(
                &mut auto,
                u64::try_from(i).unwrap() * 2,
                Some(100),
                Some(20.0),
                battery,
                ControlMode::Sv,
                false,
            );
            assert_eq!(out.tier, Spp::Balanced, "bounce {i} must not upgrade");
            assert!(!out.changed);
        }
        let out = step(&mut auto, 25, Some(100), Some(20.0));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
    }

    #[test]
    fn auto_holds_under_mode_system_even_with_busy() {
        let mut auto = AutoTier::default();
        let out = step_ctx(
            &mut auto,
            0,
            Some(100),
            Some(20.0),
            false,
            ControlMode::System,
            false,
        );
        assert_eq!(out.tier, Spp::Balanced);
        assert!(!out.changed);
        assert_eq!(out.reason, "hold (mode=system)");
    }
}
