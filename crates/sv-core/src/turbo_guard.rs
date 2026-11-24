//! The turbo guard (TASKS r109 T151): one last, narrow gate in front of `no_turbo=0`.
//!
//! It is NOT a second controller. The PL/fan loop still owns the machine; this state machine
//! only answers "may turbo be on right now?" from the skin/VR/die temperatures, the power
//! source, the mode file's validity and executor reachability. The governor publishes the
//! answer to `/run/sv-sentinel/turbo-guard`; `sv-epp.sh` is still the only root writer.

use crate::PolicySource;

/// Skin hard line: `skin1/skin2` at or above this denies turbo. Reuses the fan's 100 % line.
pub const TURBO_GUARD_SKIN_DENY_C: i32 = crate::SKIN_HARD_LINE_C;
/// VR hard line: at or above this denies turbo. Reuses the VR 100 % line.
pub const TURBO_GUARD_VR_DENY_C: i32 = crate::VR_HARD_C;
/// Die line: 3 °C before the PL pressure line, leaving the PL a margin.
pub const TURBO_GUARD_DIE_DENY_C: i32 = 85;

/// A thermal deny is released only below this skin temperature.
pub const TURBO_GUARD_SKIN_ALLOW_C: i32 = 40;
/// ... below this VR temperature.
pub const TURBO_GUARD_VR_ALLOW_C: i32 = 48;
/// ... below this die temperature.
pub const TURBO_GUARD_DIE_ALLOW_C: i32 = 78;
/// All three must stay safe for this long before turbo is allowed again.
pub const TURBO_GUARD_RECOVER_S: u64 = 30;
/// The governor refreshes the guard file this often.
pub const TURBO_GUARD_REFRESH_S: u64 = 5;
/// A reader rejects a guard record older than this (BOOTTIME seconds).
pub const TURBO_GUARD_MAX_AGE_S: u64 = 15;

/// The main guard file the governor publishes.
pub const TURBO_GUARD_FILE: &str = "/run/sv-sentinel/turbo-guard";
/// The flip file, written only when `allow` changes (the path unit watches this, not the 5 s file).
pub const TURBO_GUARD_FLIP_FILE: &str = "/run/sv-sentinel/turbo-guard-flip";

/// The reader's view of a guard record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TurboGuard {
    /// Fresh, valid, and turbo is allowed.
    Allow,
    /// Fresh and valid, but turbo is denied; the string is the reason.
    Deny(String),
    /// A record exists but is too old or from another boot.
    Stale(String),
    /// No record (or a garbled one): deny.
    #[default]
    Missing,
}

impl TurboGuard {
    /// `allow|deny|stale|missing`, for the CLI/JSON.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            TurboGuard::Allow => "allow",
            TurboGuard::Deny(_) => "deny",
            TurboGuard::Stale(_) => "stale",
            TurboGuard::Missing => "missing",
        }
    }

    /// The reason (empty only for `Allow`).
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            TurboGuard::Allow => "ok",
            TurboGuard::Deny(reason) | TurboGuard::Stale(reason) => reason,
            TurboGuard::Missing => "missing",
        }
    }

    /// Whether turbo is allowed by the guard.
    #[must_use]
    pub const fn is_allow(&self) -> bool {
        matches!(self, TurboGuard::Allow)
    }
}

/// Everything one guard evaluation needs. `None` means unknown/missing, never zero.
#[derive(Clone, Copy, Debug)]
pub struct TurboGuardInput {
    pub now: u64,
    /// `None` = the AC state could not be read (treated as deny).
    pub on_battery: Option<bool>,
    /// r186 S1: only `sv` + a manual tier may ask for turbo on battery. The guard still
    /// applies every thermal/sensor/executor test below for that case.
    pub sv_manual_tier: bool,
    pub mode_source: PolicySource,
    pub skin1: Option<i32>,
    pub skin2: Option<i32>,
    pub vr: Option<i32>,
    pub die: Option<i32>,
    /// The executor answered this tick.
    pub executor_ok: bool,
    /// TASKS r129 T223: the executor did not answer AND there is no EC mailbox at all
    /// (`/proc/acpi/call` missing: acpi_call not installed or not loaded). Fan and PL are the
    /// firmware's; turbo then follows a die-only safety line because the executor's skin/VR
    /// sensors do not exist. A mailbox that EXISTS but does not answer is `Broken`, not this.
    pub no_ec_writer: bool,
}

/// The state machine's answer for one tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurboGuardOutcome {
    pub allow: bool,
    pub reason: String,
    pub skin: Option<i32>,
    pub vr: Option<i32>,
    pub die: Option<i32>,
    /// When a thermal recovery window started (BOOTTIME), for diagnostics.
    pub recover_since: Option<u64>,
}

/// The hysteresis state: `blocked` means a thermal line was crossed and the 30 s window must
/// run before allow. Non-thermal denies never start that window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurboGuardState {
    blocked: bool,
    recover_since: Option<u64>,
}

impl TurboGuardState {
    /// TASKS r143 S1: the state the last `step` decided (a fresh process starts allowing --
    /// the lever step runs before any guard verdict and must not force turbo off).
    #[must_use]
    pub fn is_allow(&self) -> bool {
        !self.blocked
    }

    /// Evaluate one tick. Pure: no clock, no file.
    pub fn step(&mut self, input: TurboGuardInput) -> TurboGuardOutcome {
        let skin = match (input.skin1, input.skin2) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let denied = |reason: String, recover_since: Option<u64>| TurboGuardOutcome {
            allow: false,
            reason,
            skin,
            vr: input.vr,
            die: input.die,
            recover_since,
        };
        // r186 S1: battery is no longer a blanket deny. Only a manual tier under sv may
        // ask for turbo there; auto tier and mode=system keep the old hard refusal.
        if input.on_battery == Some(true) && !input.sv_manual_tier {
            return denied("battery".to_owned(), self.recover_since);
        }
        if input.on_battery.is_none() {
            return denied("ac unknown".to_owned(), self.recover_since);
        }
        if input.mode_source == PolicySource::Invalid {
            return denied("mode invalid".to_owned(), self.recover_since);
        }
        // TASKS r129 T223: no EC writer at all (acpi_call missing) is not a failure. The
        // firmware owns fan/PL and the executor's skin/VR sensors cannot be read, so turbo
        // follows a die-only line: the CPU package temperature is a LOCAL sysfs read. A
        // mailbox that exists but nobody answers is still `Broken` below and keeps denying.
        if input.no_ec_writer {
            let Some(die) = input.die else {
                return denied("sensor missing".to_owned(), self.recover_since);
            };
            let allow = || TurboGuardOutcome {
                allow: true,
                reason: format!("ok (acpi_call not found: CPU temperature {die}C)"),
                skin,
                vr: input.vr,
                die: Some(die),
                recover_since: None,
            };
            if die >= TURBO_GUARD_DIE_DENY_C {
                self.blocked = true;
                self.recover_since = None;
                return denied(format!("die {die}C >= {TURBO_GUARD_DIE_DENY_C}C"), None);
            }
            // Never crossed the die line since start: allow straight away, even in the band.
            if !self.blocked {
                self.recover_since = None;
                return allow();
            }
            // After a die deny, the die alone must stay below its re-allow line for 30 s.
            if die > TURBO_GUARD_DIE_ALLOW_C {
                self.recover_since = None;
                return denied(format!("cooling (die {die}C)"), None);
            }
            let since = *self.recover_since.get_or_insert(input.now);
            return if input.now.saturating_sub(since) >= TURBO_GUARD_RECOVER_S {
                self.blocked = false;
                self.recover_since = None;
                allow()
            } else {
                denied(
                    format!(
                        "cooling {}s/{}s",
                        input.now.saturating_sub(since),
                        TURBO_GUARD_RECOVER_S
                    ),
                    Some(since),
                )
            };
        }
        if !input.executor_ok {
            return denied("executor unreachable".to_owned(), self.recover_since);
        }
        let (Some(skin), Some(vr), Some(die)) = (skin, input.vr, input.die) else {
            return denied("sensor missing".to_owned(), self.recover_since);
        };

        // Any hard line crossed: deny immediately and restart the recovery window.
        let hard = if skin >= TURBO_GUARD_SKIN_DENY_C {
            Some(format!("skin {skin}C >= {TURBO_GUARD_SKIN_DENY_C}C"))
        } else if vr >= TURBO_GUARD_VR_DENY_C {
            Some(format!("vr {vr}C >= {TURBO_GUARD_VR_DENY_C}C"))
        } else if die >= TURBO_GUARD_DIE_DENY_C {
            Some(format!("die {die}C >= {TURBO_GUARD_DIE_DENY_C}C"))
        } else {
            None
        };
        if let Some(reason) = hard {
            self.blocked = true;
            self.recover_since = None;
            return denied(reason, None);
        }

        // Never crossed a thermal line since start: allow straight away, even in the band
        // between the deny and re-allow lines (TASKS r109 T151: no 30 s warm-up).
        if !self.blocked {
            self.recover_since = None;
            return TurboGuardOutcome {
                allow: true,
                reason: "ok".to_owned(),
                skin: Some(skin),
                vr: Some(vr),
                die: Some(die),
                recover_since: None,
            };
        }

        // After a thermal deny, all three must sit below the RE-ALLOW lines for 30 s. In
        // between (above allow, below deny) it is still cooling and the timer is not running.
        let safe = skin <= TURBO_GUARD_SKIN_ALLOW_C
            && vr <= TURBO_GUARD_VR_ALLOW_C
            && die <= TURBO_GUARD_DIE_ALLOW_C;
        if !safe {
            self.recover_since = None;
            return denied(format!("cooling (skin {skin}C vr {vr}C die {die}C)"), None);
        }
        let since = *self.recover_since.get_or_insert(input.now);
        if input.now.saturating_sub(since) >= TURBO_GUARD_RECOVER_S {
            self.blocked = false;
            self.recover_since = None;
            TurboGuardOutcome {
                allow: true,
                reason: "ok".to_owned(),
                skin: Some(skin),
                vr: Some(vr),
                die: Some(die),
                recover_since: None,
            }
        } else {
            denied(
                format!(
                    "cooling {}s/{}s",
                    input.now.saturating_sub(since),
                    TURBO_GUARD_RECOVER_S
                ),
                Some(since),
            )
        }
    }
}

/// Parse the governor's guard file.
///
/// A record is usable only when it has `allow=`, `boottime=` and `boot_id=` and the boot id
/// matches the caller's current boot and the age is at most [`TURBO_GUARD_MAX_AGE_S`]. Anything
/// garbled is [`TurboGuard::Missing`] (deny); an old/other-boot record is
/// [`TurboGuard::Stale`] (deny). `now` is BOOTTIME seconds; `None` means it cannot be judged.
#[must_use]
pub fn parse_turbo_guard(
    text: &str,
    current_boot_id: Option<&str>,
    now: Option<u64>,
) -> (TurboGuard, String, Option<u64>) {
    let mut allow = None;
    let mut reason = String::new();
    let mut boottime = None;
    let mut boot_id = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "allow" => allow = value.trim().parse::<u8>().ok(),
            "reason" => reason = value.trim().to_owned(),
            "boottime" => boottime = value.trim().parse::<u64>().ok(),
            "boot_id" => boot_id = (!value.trim().is_empty()).then(|| value.trim().to_owned()),
            _ => {}
        }
    }
    let (Some(allow), Some(boottime), Some(record_boot)) = (allow, boottime, boot_id.as_deref())
    else {
        return (TurboGuard::Missing, "missing".to_owned(), None);
    };
    let Some(now) = now else {
        return (
            TurboGuard::Stale("boottime unavailable".to_owned()),
            reason,
            None,
        );
    };
    // TASKS r118 T204: a stamp in the FUTURE cannot be from this boot, exactly like
    // `classify_auto_tier`/`classify_fan_source_read`: `now - then` would saturate to 0 and the
    // record would look perfectly fresh (a forged guard file would read `allow` for 90 s).
    if boottime > now.saturating_add(2) {
        return (
            TurboGuard::Stale(format!("boottime {boottime} is in the future (now {now})")),
            reason,
            None,
        );
    }
    let age = now.saturating_sub(boottime);
    let reason = if reason.is_empty() {
        if allow == 1 {
            "ok".to_owned()
        } else {
            "denied".to_owned()
        }
    } else {
        reason
    };
    if current_boot_id != Some(record_boot) {
        return (
            TurboGuard::Stale("boot_id mismatched".to_owned()),
            reason,
            Some(age),
        );
    }
    if age > TURBO_GUARD_MAX_AGE_S {
        return (TurboGuard::Stale("stale".to_owned()), reason, Some(age));
    }
    if allow == 1 {
        (TurboGuard::Allow, reason, Some(age))
    } else {
        (TurboGuard::Deny(reason.clone()), reason, Some(age))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(now: u64, skin: Option<i32>, vr: Option<i32>, die: Option<i32>) -> TurboGuardInput {
        TurboGuardInput {
            now,
            on_battery: Some(false),
            sv_manual_tier: false,
            mode_source: PolicySource::File,
            skin1: skin,
            skin2: skin,
            vr,
            die,
            executor_ok: true,
            no_ec_writer: false,
        }
    }

    /// TASKS r129 T223: the executor is gone AND the mailbox is gone (acpi_call missing).
    /// Skin/VR come from the executor, so this shape only has the local die temperature.
    fn dark(now: u64, die: Option<i32>) -> TurboGuardInput {
        TurboGuardInput {
            no_ec_writer: true,
            executor_ok: false,
            skin1: None,
            skin2: None,
            vr: None,
            ..input(now, None, None, die)
        }
    }

    #[test]
    fn without_an_ec_writer_turbo_follows_the_die_only_line() {
        // Below the die line: allow at once, and the reason says which line was used.
        let mut state = TurboGuardState::default();
        let out = state.step(dark(100, Some(60)));
        assert!(out.allow, "{out:?}");
        assert!(out.reason.contains("acpi_call not found"), "{out:?}");
        assert_eq!(out.die, Some(60));

        // Skin/VR do not exist without the executor: a hot value in that shape is ignored.
        let mut hot = dark(100, Some(60));
        hot.skin1 = Some(90);
        hot.skin2 = Some(90);
        hot.vr = Some(99);
        assert!(TurboGuardState::default().step(hot).allow);

        // The die hard line starts the SAME 30 s window; in between is still cooling.
        assert!(!state.step(dark(101, Some(85))).allow);
        let out = state.step(dark(110, Some(80)));
        assert!(!out.allow, "{out:?}");
        assert!(out.reason.contains("cooling"), "{out:?}");
        assert!(!state.step(dark(120, Some(78))).allow);
        assert!(!state.step(dark(149, Some(78))).allow);
        let out = state.step(dark(150, Some(78)));
        assert!(out.allow, "30 s below the die re-allow line: {out:?}");
        assert!(out.reason.contains("acpi_call not found"), "{out:?}");

        // Missing die, battery and an invalid mode still deny (they are not about the EC).
        assert_eq!(
            TurboGuardState::default().step(dark(100, None)).reason,
            "sensor missing"
        );
        let mut battery = dark(100, Some(60));
        battery.on_battery = Some(true);
        battery.sv_manual_tier = false;
        assert_eq!(TurboGuardState::default().step(battery).reason, "battery");
        let mut invalid = dark(100, Some(60));
        invalid.mode_source = PolicySource::Invalid;
        assert_eq!(
            TurboGuardState::default().step(invalid).reason,
            "mode invalid"
        );
    }

    #[test]
    fn a_safe_machine_is_allowed_immediately() {
        let mut state = TurboGuardState::default();
        let out = state.step(input(100, Some(42), Some(51), Some(84)));
        assert!(out.allow, "{out:?}");
        assert_eq!(out.reason, "ok");
    }

    #[test]
    fn every_hard_line_denies_and_a_single_sensor_can_deny() {
        let mut state = TurboGuardState::default();
        assert!(!state.step(input(1, Some(43), Some(40), Some(50))).allow);
        let mut state = TurboGuardState::default();
        assert!(!state.step(input(1, Some(40), Some(52), Some(50))).allow);
        let mut state = TurboGuardState::default();
        assert!(!state.step(input(1, Some(40), Some(40), Some(85))).allow);
        // skin2 alone is enough (max of the pair).
        let mut state = TurboGuardState::default();
        let mut hot = input(1, Some(30), Some(40), Some(50));
        hot.skin2 = Some(43);
        assert!(!state.step(hot).allow);
    }

    #[test]
    fn non_thermal_denies_are_immediate_and_clear_immediately() {
        for (label, mutate) in [
            (
                "battery",
                (|i: &mut TurboGuardInput| i.on_battery = Some(true)) as fn(&mut TurboGuardInput),
            ),
            ("ac unknown", |i: &mut TurboGuardInput| i.on_battery = None),
            ("mode invalid", |i: &mut TurboGuardInput| {
                i.mode_source = PolicySource::Invalid
            }),
            ("executor unreachable", |i: &mut TurboGuardInput| {
                i.executor_ok = false
            }),
            ("sensor missing", |i: &mut TurboGuardInput| i.vr = None),
        ] {
            let mut state = TurboGuardState::default();
            let mut i = input(100, Some(30), Some(40), Some(50));
            mutate(&mut i);
            let out = state.step(i);
            assert!(!out.allow, "{label}");
            assert!(
                out.reason.contains(label.split(' ').next().unwrap()),
                "{label}: {out:?}"
            );
            // Clearing the condition allows at once (no 30 s wait).
            let out = state.step(input(101, Some(30), Some(40), Some(50)));
            assert!(out.allow, "{label} cleared: {out:?}");
        }
    }

    #[test]
    fn thermal_recovery_needs_thirty_seconds_below_the_allow_lines() {
        let mut state = TurboGuardState::default();
        assert!(!state.step(input(100, Some(44), Some(40), Some(50))).allow);
        // Back below the deny line but above the allow line: still cooling, timer resets.
        assert!(!state.step(input(110, Some(41), Some(40), Some(50))).allow);
        assert!(!state.step(input(111, Some(40), Some(48), Some(78))).allow);
        assert!(!state.step(input(140, Some(40), Some(48), Some(78))).allow);
        let out = state.step(input(141, Some(40), Some(48), Some(78)));
        assert!(out.allow, "30 s after the timer started: {out:?}");
    }

    #[test]
    fn a_rise_during_recovery_restarts_the_window() {
        let mut state = TurboGuardState::default();
        assert!(!state.step(input(100, Some(44), Some(40), Some(50))).allow);
        assert!(!state.step(input(101, Some(40), Some(40), Some(50))).allow);
        // Rise above the allow line at 120 s: restart.
        assert!(!state.step(input(120, Some(41), Some(40), Some(50))).allow);
        assert!(!state.step(input(130, Some(40), Some(40), Some(50))).allow);
        assert!(!state.step(input(159, Some(40), Some(40), Some(50))).allow);
        assert!(state.step(input(160, Some(40), Some(40), Some(50))).allow);
    }

    #[test]
    fn parsing_rejects_missing_garbled_stale_and_other_boot_records() {
        let now = 100;
        let boot = Some("boot-a");
        let good = "allow=1\nreason=ok\nboottime=95\nboot_id=boot-a";
        assert_eq!(
            super::parse_turbo_guard(good, boot, Some(now)).0,
            TurboGuard::Allow
        );
        let deny = "allow=0\nreason=battery\nboottime=95\nboot_id=boot-a";
        assert_eq!(
            super::parse_turbo_guard(deny, boot, Some(now)).0,
            TurboGuard::Deny("battery".to_owned())
        );
        assert_eq!(
            super::parse_turbo_guard("", boot, Some(now)).0,
            TurboGuard::Missing
        );
        assert_eq!(
            super::parse_turbo_guard("allow=1\nboottime=95", boot, Some(now)).0,
            TurboGuard::Missing
        );
        let old = "allow=1\nreason=ok\nboottime=80\nboot_id=boot-a";
        assert!(matches!(
            super::parse_turbo_guard(old, boot, Some(now)).0,
            TurboGuard::Stale(_)
        ));
        assert!(matches!(
            super::parse_turbo_guard(good, Some("boot-b"), Some(now)).0,
            TurboGuard::Stale(_)
        ));
        assert!(matches!(
            super::parse_turbo_guard(good, boot, None).0,
            TurboGuard::Stale(_)
        ));
        // TASKS r118 T204: a FUTURE stamp must not read as fresh (`now - then` saturates to 0).
        let future = "allow=1\nreason=ok\nboottime=500\nboot_id=boot-a";
        let (guard, _, age) = super::parse_turbo_guard(future, boot, Some(now));
        assert!(
            matches!(guard, TurboGuard::Stale(_)),
            "a future boottime must be stale, got {guard:?}"
        );
        assert_eq!(age, None, "no age can be computed for a future stamp");
    }

    /// r186 S1: battery is only relaxed for a manual tier under sv. Every thermal/sensor
    /// deny stays in force for that shape.
    #[test]
    fn a_manual_tier_on_battery_keeps_the_thermal_guard() {
        let mut manual = input(100, Some(30), Some(40), Some(60));
        manual.on_battery = Some(true);
        manual.sv_manual_tier = true;
        let out = TurboGuardState::default().step(manual);
        assert!(out.allow, "cool manual tier on battery: {out:?}");

        let mut hot = manual;
        hot.skin1 = Some(45);
        hot.skin2 = Some(40);
        assert!(
            !TurboGuardState::default().step(hot).allow,
            "the skin hard line still denies on battery"
        );

        let mut no_sensor = manual;
        no_sensor.skin1 = None;
        no_sensor.skin2 = None;
        assert!(
            !TurboGuardState::default().step(no_sensor).allow,
            "missing skin sensors still deny"
        );

        let mut system = manual;
        system.mode_source = PolicySource::Invalid;
        assert!(
            !TurboGuardState::default().step(system).allow,
            "an invalid mode file still denies"
        );
    }
}
