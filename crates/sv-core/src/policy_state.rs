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
pub const AUTO_ENTRY_W: f64 = 13.0;
pub const AUTO_EXIT_W: f64 = 7.0;
/// How long the load must stay above entry before the upgrade (round 33.2 S1: 30 s -> 5 s;
/// a false upgrade is accepted, waiting 30 s for a real load is not).
pub const AUTO_ENTRY_S: u64 = 5;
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
    /// The package power the decision used, when readable.
    pub load: Option<f64>,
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
    }

    /// `auto` was just selected: start from the safe `balanced`.
    pub fn reset_auto(&mut self) {
        self.tier = Spp::Balanced;
        self.since = None;
        self.clear_timers();
        self.reason = "auto".to_owned();
        self.load = None;
    }

    /// One tick of the AC-load controller. `manual` is the fixed tier when the intent is not
    /// `auto`; `power` is the GOVERNOR's telemetry value (not the display one).
    pub fn step(
        &mut self,
        now: BootTime,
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
        // Hold on unknown/unsafe evidence: never upgrade from a missing reading, a sensor
        // loss or while the governor is dormant in `system` mode.
        if control == ControlMode::System || sensor_down || power.is_none() {
            self.clear_timers();
            self.reason = if control == ControlMode::System {
                "hold (mode=system)"
            } else if sensor_down {
                "hold (sensor lost)"
            } else {
                "hold (no power)"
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
        let load = power.unwrap_or(0.0);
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
                if load >= AUTO_ENTRY_W {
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
                    self.reason = if load < AUTO_EXIT_W {
                        "idle".to_owned()
                    } else {
                        "between".to_owned()
                    };
                }
            }
            Spp::Performance => {
                if load < AUTO_EXIT_W {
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
        power: Option<f64>,
        battery: Option<bool>,
        sensor_down: bool,
        journal: &mut J,
    ) -> AutoOutcome {
        let manual = self.intent.manual();
        let outcome = self.auto.step(
            now,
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

    fn step(auto: &mut AutoTier, t: u64, power: Option<f64>) -> AutoOutcome {
        auto.step(at(t), power, None, false, ControlMode::Sv, false)
    }

    #[test]
    fn auto_upgrades_after_the_five_second_entry_window() {
        let mut auto = AutoTier::default();
        // Idle: stays balanced.
        assert_eq!(step(&mut auto, 0, Some(3.0)).tier, Spp::Balanced);
        // Above entry for 4 s: still balanced (round 33.2 S1: entry is 5 s).
        assert_eq!(step(&mut auto, 10, Some(14.0)).tier, Spp::Balanced);
        assert_eq!(step(&mut auto, 14, Some(14.0)).tier, Spp::Balanced);
        // 5 s above entry: performance (within two 5 s ticks of the load arriving).
        let out = step(&mut auto, 15, Some(14.0));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
        assert_eq!(out.reason, "load");
    }

    #[test]
    fn auto_reenters_within_ten_seconds_after_a_sixty_second_pause() {
        let mut auto = AutoTier::default();
        // Enter performance after 5 s of load.
        assert_eq!(step(&mut auto, 0, Some(20.0)).tier, Spp::Balanced);
        assert_eq!(step(&mut auto, 5, Some(20.0)).tier, Spp::Performance);
        // Pause: below exit for 60 s -> balanced (the downgrade dwell is 60 s).
        assert_eq!(step(&mut auto, 10, Some(3.0)).tier, Spp::Performance);
        assert_eq!(step(&mut auto, 70, Some(3.0)).tier, Spp::Balanced);
        // The game resumes: the 60 s pause must NOT cost another downgrade dwell. The load is
        // back at t=75; entry 5 s + one tick -> performance at t=80 (not t=135).
        assert_eq!(step(&mut auto, 75, Some(20.0)).tier, Spp::Balanced);
        let out = step(&mut auto, 80, Some(20.0));
        assert_eq!(
            out.tier,
            Spp::Performance,
            "a resumed load must re-enter fast"
        );
        assert!(out.changed);
    }

    #[test]
    fn auto_downgrade_keeps_the_sixty_second_anti_flap() {
        let mut auto = AutoTier::default();
        assert_eq!(step(&mut auto, 0, Some(20.0)).tier, Spp::Balanced);
        assert_eq!(step(&mut auto, 5, Some(20.0)).tier, Spp::Performance);
        // A one-tick dip must not downgrade; 59 s below exit still holds, 60 s drops.
        assert_eq!(step(&mut auto, 10, Some(3.0)).tier, Spp::Performance);
        assert_eq!(step(&mut auto, 69, Some(3.0)).tier, Spp::Performance);
        assert_eq!(step(&mut auto, 70, Some(3.0)).tier, Spp::Balanced);
    }

    #[test]
    fn auto_downgrades_only_after_exit_sustained_and_dwell() {
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(14.0));
        step(&mut auto, 30, Some(14.0));
        assert_eq!(auto.tier(), Spp::Performance);
        // Below exit for 59 s: still performance.
        assert_eq!(step(&mut auto, 61, Some(5.0)).tier, Spp::Performance);
        assert_eq!(step(&mut auto, 119, Some(5.0)).tier, Spp::Performance);
        // 59 s below exit: still performance; 60 s: balanced.
        assert_eq!(step(&mut auto, 120, Some(5.0)).tier, Spp::Performance);
        let out = step(&mut auto, 121, Some(5.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert!(out.changed);
        assert_eq!(out.reason, "idle");
    }

    #[test]
    fn auto_holds_between_the_thresholds_and_on_unknown_evidence() {
        let mut auto = AutoTier::default();
        // 7-13 W is the dead band: no upgrade, no downgrade.
        assert_eq!(step(&mut auto, 0, Some(9.0)).tier, Spp::Balanced);
        assert_eq!(step(&mut auto, 100, Some(9.0)).tier, Spp::Balanced);
        // A missing reading must not upgrade (it holds the current tier).
        assert_eq!(step(&mut auto, 200, None).tier, Spp::Balanced);
        assert_eq!(step(&mut auto, 201, None).reason, "hold (no power)");
        // A sensor loss holds too.
        let out = auto.step(at(300), Some(20.0), None, false, ControlMode::Sv, true);
        assert_eq!(out.tier, Spp::Balanced);
        assert!(!out.changed);
        assert_eq!(out.reason, "hold (sensor lost)");
        // `mode=system` holds.
        let out = auto.step(at(400), Some(20.0), None, false, ControlMode::System, false);
        assert_eq!(out.reason, "hold (mode=system)");
    }

    /// TASKS r43 T3: every outcome carries the scheduler's clocks, so the published
    /// `auto-tier` record can say `entry 3/5 s` / `exit 45/60 s` without the reader guessing.
    #[test]
    fn the_auto_outcome_carries_the_dwell_clocks() {
        let mut auto = AutoTier::default();

        // Balanced, below entry: no pending timer, no tier start.
        let out = step(&mut auto, 0, Some(3.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(
            (out.since, out.entry_since, out.exit_since),
            (None, None, None)
        );

        // The load crosses entry: the pending dwell starts at this tick (no tier change yet).
        let out = step(&mut auto, 10, Some(14.0));
        assert_eq!(out.reason, "load (entry pending)");
        assert_eq!(out.entry_since, Some(at(10)));
        assert_eq!(out.since, None);

        // Five seconds later the tier flips: `since` is stamped, the pending timer cleared.
        let out = step(&mut auto, 15, Some(14.0));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
        assert_eq!(out.entry_since, None);
        assert_eq!(out.since, Some(at(15)));

        // The load falls below exit: the exit dwell starts, `since` keeps the tier start.
        let out = step(&mut auto, 30, Some(5.0));
        assert_eq!(out.reason, "idle (exit pending)");
        assert_eq!(out.exit_since, Some(at(30)));
        assert_eq!(out.since, Some(at(15)));

        // Sixty seconds of that: back to balanced with a fresh `since`.
        let out = step(&mut auto, 90, Some(5.0));
        assert_eq!(out.tier, Spp::Balanced);
        assert_eq!(out.exit_since, None);
        assert_eq!(out.since, Some(at(90)));

        // A hold (no power) clears the pending timers but keeps the tier's start.
        let out = step(&mut auto, 120, None);
        assert_eq!(out.reason, "hold (no power)");
        assert_eq!(out.entry_since, None);
        assert_eq!(out.exit_since, None);
        assert_eq!(out.since, Some(at(90)));

        // Battery clears them too; the AC tier is kept for the next plug.
        let out = auto.step(at(150), Some(20.0), None, true, ControlMode::Sv, false);
        assert_eq!(out.reason, "battery");
        assert_eq!((out.entry_since, out.exit_since), (None, None));

        // A manual intent resets the whole controller: no clocks at all.
        let out = auto.step(
            at(160),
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
    fn auto_holds_performance_while_the_vr_suppressed_load_is_still_above_exit() {
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(20.0));
        step(&mut auto, 30, Some(20.0));
        assert_eq!(auto.tier(), Spp::Performance);
        // The VR envelope drops the cap to 12 W: still above the 7 W exit, so the tier holds.
        assert_eq!(step(&mut auto, 60, Some(12.0)).tier, Spp::Performance);
        assert_eq!(step(&mut auto, 200, Some(12.0)).tier, Spp::Performance);
    }

    #[test]
    fn auto_never_upgrades_on_battery_and_manual_wins() {
        let mut auto = AutoTier::default();
        let out = auto.step(at(0), Some(20.0), None, true, ControlMode::Sv, false);
        assert_eq!(out.tier, Spp::Balanced);
        assert!(!out.changed);
        assert_eq!(out.reason, "battery");
        // A manual intent bypasses the machine entirely.
        let out = auto.step(
            at(0),
            Some(20.0),
            Some(Spp::PowerSaver),
            false,
            ControlMode::Sv,
            false,
        );
        assert_eq!(out.tier, Spp::PowerSaver);
        assert_eq!(out.reason, "manual");
    }

    /// TASKS r66 T73: the three-state AC signal is folded the SAFE way at its two entry
    /// points -- an unknown reading must not become AC (performance tier, no battery cap).
    #[test]
    fn an_unknown_power_source_reads_as_battery_not_as_ac() {
        let mut state = PolicyState {
            intent: Intent::Manual(Spp::Performance),
            mode: ControlMode::Sv,
            ..PolicyState::default()
        };
        assert_eq!(
            state.effective_tier(None),
            Spp::PowerSaver,
            "unknown is not AC: no performance tier without a reading"
        );
        assert_eq!(state.effective_tier(Some(false)), Spp::Performance);
        assert_eq!(state.effective_tier(Some(true)), Spp::PowerSaver);

        // `step_auto` sees the same folded answer: the auto controller holds the AC tier and
        // never upgrades while the power source is unreadable.
        state.intent = Intent::Auto;
        let mut journal = SilentJournal;
        let out = state.step_auto(at(0), Some(20.0), None, false, &mut journal);
        assert!(!out.changed);
        assert_eq!(out.reason, "battery");
        assert_eq!(out.tier, Spp::Balanced);
    }

    #[test]
    fn auto_does_not_flap_on_ac_battery_bounces() {
        let mut auto = AutoTier::default();
        // Load is high enough to upgrade, but AC->battery->AC bounces every 2 s (inside the
        // 5 s entry window) must each clear the timer, so the tier never leaves balanced.
        for (i, battery) in [false, true, false, true, false, true, false]
            .into_iter()
            .enumerate()
        {
            let out = auto.step(
                at(u64::try_from(i).unwrap() * 2),
                Some(20.0),
                None,
                battery,
                ControlMode::Sv,
                false,
            );
            assert_eq!(out.tier, Spp::Balanced, "bounce {i} must not upgrade");
            assert!(!out.changed);
        }
        // A sustained AC load after the last edge upgrades within the 5 s window.
        let out = step(&mut auto, 20, Some(20.0));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
    }

    #[test]
    fn auto_does_not_flap_on_threshold_jitter() {
        let mut auto = AutoTier::default();
        // 13 W is the entry edge: +-0.5 W jitter for 5 min must not cross it often enough to
        // upgrade (the timer clears on every dip below 13).
        let mut t = 0;
        while t < 300 {
            let load = if (t / 5) % 2 == 0 { 13.5 } else { 12.5 };
            let out = step(&mut auto, t, Some(load));
            assert_eq!(out.tier, Spp::Balanced, "jitter at {t}s must not upgrade");
            t += 5;
        }
        // Same on the exit side: a performance tier at 7 W +-0.5 W must not downgrade early.
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(20.0));
        step(&mut auto, 30, Some(20.0));
        assert_eq!(auto.tier(), Spp::Performance);
        let mut t = 31;
        while t < 300 {
            let load = if (t / 5) % 2 == 0 { 6.5 } else { 7.5 };
            let out = step(&mut auto, t, Some(load));
            assert_eq!(out.tier, Spp::Performance, "exit jitter at {t}s must hold");
            t += 5;
        }
    }

    #[test]
    fn auto_survives_zero_negative_and_absurd_power_readings() {
        // The RAPL read can glitch to 0, a negative value or an absurd spike. None of them may
        // panic, and only a sustained HIGH reading may upgrade: 0/negative look idle, a spike
        // must be sustained for the entry window like any other load.
        let mut auto = AutoTier::default();
        assert_eq!(step(&mut auto, 0, Some(0.0)).tier, Spp::Balanced);
        assert_eq!(step(&mut auto, 10, Some(-5.0)).tier, Spp::Balanced);
        // A one-tick 1e9 spike must not upgrade on its own.
        assert_eq!(step(&mut auto, 20, Some(1e9)).tier, Spp::Balanced);
        assert_eq!(step(&mut auto, 30, Some(3.0)).tier, Spp::Balanced);
        // A sustained 1e9 is a load like any other: entry 5 s (the test steps 30 s at a
        // time, so the upgrade shows up at the next sample) then performance.
        assert_eq!(step(&mut auto, 40, Some(1e9)).tier, Spp::Balanced);
        let out = step(&mut auto, 70, Some(1e9));
        assert_eq!(out.tier, Spp::Performance);
        assert!(out.changed);
        // A jump back to idle must not downgrade before the 60 s exit window.
        assert_eq!(step(&mut auto, 80, Some(3.0)).tier, Spp::Performance);
        assert_eq!(step(&mut auto, 140, Some(3.0)).tier, Spp::Balanced);
    }

    #[test]
    fn auto_holds_under_mode_system_even_with_load() {
        let mut auto = AutoTier::default();
        let out = auto.step(at(0), Some(20.0), None, false, ControlMode::System, false);
        assert_eq!(out.tier, Spp::Balanced);
        assert!(!out.changed);
        assert_eq!(out.reason, "hold (mode=system)");
    }

    #[test]
    fn auto_min_dwell_blocks_a_fast_bounce() {
        let mut auto = AutoTier::default();
        step(&mut auto, 0, Some(14.0));
        step(&mut auto, 30, Some(14.0));
        assert_eq!(auto.tier(), Spp::Performance);
        // Drop below exit immediately: the 60 s dwell blocks the downgrade at 60 s.
        assert_eq!(step(&mut auto, 61, Some(5.0)).tier, Spp::Performance);
        // The exit timer started at 61; 60 s later (121) but the dwell (since 30) is met at 90,
        // so the switch happens at 121.
        assert_eq!(step(&mut auto, 121, Some(5.0)).tier, Spp::Balanced);
    }
}
