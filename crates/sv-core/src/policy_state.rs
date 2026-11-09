//! The policy-file state (round 30 S4): intent, mode and the manual-fan marker.
//!
//! Three-state reads (missing/invalid/valid) with once-per-change journalling, plus the manual
//! edge the fan controller needs. The files are still read every tick (page-cache reads are
//! cheap and the task book keeps them), but the *state* lives in one struct so the loop cannot
//! grow a second copy of "which tier/mode are we in".

use crate::port::{Host, Journal};
use crate::{ControlMode, ManualFan, PolicySource, Spp};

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
    /// The user's tier (policy preset), read from the intent file each tick.
    pub intent: Spp,
    /// The last classified tier read, so a steady file is not re-decided.
    last_tier: Option<(PolicySource, Option<Spp>, Option<String>)>,
    /// The effective tier last journalled (display only).
    last_effective: Option<Spp>,
    /// The control mode, read from the mode file each tick.
    pub mode: ControlMode,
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
            intent: Spp::Balanced,
            last_tier: None,
            last_effective: None,
            mode: ControlMode::default(),
            last_control: None,
            last_manual: None,
            manual_active: false,
            battery_unknown: false,
        }
    }
}

impl PolicyState {
    /// Read the user's tier, three-state (round 22).
    ///
    /// Missing means "go back to the default `balanced`" (journalled once); invalid does the
    /// same and warns once. A valid file keeps the transition-only logging.
    pub fn refresh_intent<H: Host, J: Journal>(&mut self, host: &H, journal: &mut J) {
        let read = crate::classify_tier(host.read_intent());
        let signature = (read.source, read.value, read.error.clone());
        if self.last_tier.as_ref() == Some(&signature) {
            return;
        }
        self.last_tier = Some(signature);
        match read.source {
            PolicySource::Missing => {
                self.intent = Spp::Balanced;
                journal.event("intent: balanced (default)");
            }
            PolicySource::Invalid => {
                self.intent = Spp::Balanced;
                if let Some(error) = &read.error {
                    journal.warn(&format!("{error}; using balanced (default)"));
                }
            }
            PolicySource::File => {
                let tier = read.effective();
                if tier != self.intent {
                    self.intent = tier;
                    journal.event(&format!("intent: {tier}"));
                }
            }
        }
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

    /// Journal the effective tier (SV-TASKS §7.2): the tier whose OS lever is actually in
    /// force. On AC it is the user's tier; on battery the lever is forced to power-saver.
    /// Journalled on transitions only.
    pub fn note_effective_tier<J: Journal>(&mut self, battery: Option<bool>, journal: &mut J) {
        if battery.is_none() && !self.battery_unknown {
            self.battery_unknown = true;
            journal.warn(
                "power-supply state unreadable; assuming AC (the battery cap is NOT applied)",
            );
        }
        let effective = crate::effective_tier(self.intent, battery.unwrap_or(false), self.mode);
        if self.last_effective == Some(effective) {
            return;
        }
        self.last_effective = Some(effective);
        if effective != self.intent {
            let why = if self.mode == ControlMode::System {
                "mode=system: EPP is handed back to PPD (balance_performance)"
            } else {
                "on battery; the OS lever is forced to the power-saver personality"
            };
            journal.event(&format!(
                "effective tier: {effective} (user {} -- {why})",
                self.intent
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
