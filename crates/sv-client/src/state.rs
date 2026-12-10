//! The ONE reader of the policy files (TASKS C1).
//!
//! Every surface that used to parse `/var/lib/sv/{mode,tier}`, the manual marker, the fan
//! source and the AC node itself now calls [`read_policy_snapshot`] (through `sv policy`).
//! The reader is deliberately the only module in the tree that does this I/O, and
//! `scripts/check-policy-single-source.sh` enforces that.
//!
//! It is read-only: no EC access, no writes, no root.

use std::path::Path;

use sv_core::{
    FAN_SOURCE_MAX_AGE_S, GovernorConfig, ManualFanState, PolicyRead, PolicySnapshot,
    classify_control, classify_fan_gate_read, classify_fan_source_read, classify_tier,
    on_battery_from,
};

/// `CLOCK_BOOTTIME` in whole seconds; `None` when `/proc/uptime` cannot be read.
#[must_use]
pub fn uptime_seconds() -> Option<u64> {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        .map(|seconds| seconds as u64)
}

/// The kernel's boot id; `None` when it cannot be read.
#[must_use]
pub fn boot_id() -> Option<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = text.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

/// The power-supply class dir. Overridable ONLY so the isolated drills can run on a stub
/// (`SV_POWER_SUPPLY_DIR`); production never sets it.
fn power_supply_dir() -> std::path::PathBuf {
    std::env::var_os("SV_POWER_SUPPLY_DIR").map_or_else(
        || std::path::PathBuf::from("/sys/class/power_supply"),
        Into::into,
    )
}

/// Whether the machine is on battery, from `/sys/class/power_supply`.
///
/// `None` = unknown. The CONTROL path treats it as battery (`sv_core::battery_failsafe`, the
/// safe direction: 10 W cap, power-saver, no vendor 0xFF); the DISPLAY keeps the real
/// three-state (`on_ac=unknown`), so nothing claims the machine is on battery.
#[must_use]
pub fn on_battery() -> Option<bool> {
    let entries = std::fs::read_dir(power_supply_dir()).ok()?;
    let supplies = entries.flatten().map(|entry| {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = std::fs::read_to_string(path.join("type")).unwrap_or_default();
        let online = std::fs::read_to_string(path.join("online")).ok();
        (name, kind, online)
    });
    on_battery_from(supplies)
}

/// Read one policy file, three-state.
fn read(path: &Path) -> PolicyRead {
    PolicyRead::from_io(std::fs::read_to_string(path))
}

/// The manual-fan marker's truth table, from the file on disk (TASKS C2).
///
/// The CLI and the governor both called this "read a file, then classify"; keeping the read
/// here means the marker has one reader and the CLI no longer touches policy files itself.
#[must_use]
pub fn manual_fan(path: &Path, now: u64) -> sv_core::ManualFan {
    manual_fan_with_boot(path, now, boot_id().as_deref())
}

/// [`manual_fan`] with the boot id supplied by the caller (round 29 E4: the governor caches
/// it, because it is constant for a boot).
#[must_use]
pub fn manual_fan_with_boot(path: &Path, now: u64, boot: Option<&str>) -> sv_core::ManualFan {
    match read(path) {
        PolicyRead::Missing => sv_core::ManualFan::Inactive,
        PolicyRead::Value(text) => sv_core::classify_manual_fan(Some(&text), boot, now),
        PolicyRead::Invalid(reason) => sv_core::ManualFan::Invalid(reason),
    }
}

/// Build the snapshot every consumer shares.
///
/// Missing files are the normal defaults, invalid ones fall back to the safe value AND carry
/// their error, and the `*_source` fields say which of the two happened -- so a shell script
/// can log the problem without deciding a policy of its own.
/// TASKS r109 T151: read the governor's turbo guard. `SV_TURBO_GUARD` overrides the path for
/// drills; production uses `/run/sv-sentinel/turbo-guard`.
#[must_use]
pub fn read_turbo_guard() -> (sv_core::TurboGuard, String, Option<u64>) {
    let path = std::env::var_os("SV_TURBO_GUARD").map_or_else(
        || std::path::PathBuf::from(sv_core::TURBO_GUARD_FILE),
        Into::into,
    );
    let text = std::fs::read_to_string(path).ok();
    let now = uptime_seconds();
    let boot = boot_id();
    text.map_or_else(
        || (sv_core::TurboGuard::Missing, "missing".to_owned(), None),
        |text| sv_core::parse_turbo_guard(&text, boot.as_deref(), now),
    )
}

pub fn read_policy_snapshot(config: &GovernorConfig) -> PolicySnapshot {
    let control = classify_control(read(&config.mode_file));
    // TASKS r98 T135: missing = auto (the documented default), never a guessed pin.
    // TASKS r114 T169: invalid is NOT auto -- it is `off` and carries the reason.
    let turbo = sv_core::classify_turbo(read(&config.turbo_file));
    let intent = classify_tier(read(&config.intent_file));
    let now = uptime_seconds();
    let boot = boot_id();
    // TASKS r118 T204: `.ok()` turned a permission/I-O error into "no marker", i.e. a silent
    // `inactive` -- the snapshot then said the governor owns a fan the human may still hold.
    // The shared reader maps every I/O failure to `Invalid`, which is visible.
    let manual = manual_fan_with_boot(&config.manual_fan_file, now.unwrap_or(0), boot.as_deref());
    let fan_source = classify_fan_source_read(
        read(&config.fan_source_file),
        boot.as_deref(),
        now,
        Some(FAN_SOURCE_MAX_AGE_S),
    );
    // TASKS r164 S4: the gate record carries the same provenance, so the reader rejects a
    // dead governor's last decision the same way it rejects a stale fan source.
    let fan_gate = classify_fan_gate_read(
        read(&config.fan_gate_file),
        boot.as_deref(),
        now,
        Some(FAN_SOURCE_MAX_AGE_S),
    );
    // TASKS r237 S1: the die-envelope vote coverage, same provenance rules as the fan gate.
    let die_vote = sv_core::policy::classify_die_vote_read(
        read(&config.die_vote_file),
        boot.as_deref(),
        now,
        Some(FAN_SOURCE_MAX_AGE_S),
    );
    let power = on_battery();
    let intent_value = intent.effective();
    let control_mode = control.effective();
    // Round 33 S3: with `intent=auto` the governor publishes the tier it selected; read that
    // (current boot, fresh) and fall back to the safe fixed `balanced` when absent/stale.
    let auto = if intent_value == sv_core::Intent::Auto {
        sv_core::classify_auto_tier(
            read(&config.auto_tier_file),
            boot.as_deref(),
            now,
            Some(sv_core::policy::AUTO_TIER_MAX_AGE_S),
        )
    } else {
        sv_core::AutoTierRead {
            tier: None,
            load: None,
            busy: None,
            cores: None,
            reason: None,
            source: sv_core::PolicySource::Missing,
            error: None,
            since: None,
            entry_since: None,
            exit_since: None,
            age: None,
        }
    };
    let ac_tier = match intent_value {
        sv_core::Intent::Manual(tier) => tier,
        sv_core::Intent::Auto => auto.tier.unwrap_or(sv_core::Spp::Balanced),
    };
    let (turbo_guard, turbo_guard_reason, _) = read_turbo_guard();
    let (epp_applied, epp_actual_no_turbo, epp_actual_epp) =
        std::fs::read_to_string(sv_core::policy::EPP_APPLIED_FILE)
            .map(|text| sv_core::policy::parse_epp_applied(&text))
            .unwrap_or((None, None, None));
    // TASKS r43 T3: the elapsed values are computed HERE, at read time, so every surface
    // (tray/tooltip/`sv policy`) agrees and no caller has to re-read `/proc/uptime`.
    let elapsed =
        |since: Option<u64>| now.and_then(|now| since.map(|since| now.saturating_sub(since)));
    PolicySnapshot {
        control: control.effective(),
        control_source: control.source,
        control_error: control.error,
        intent: intent_value,
        intent_source: intent.source,
        intent_error: intent.error,
        // TASKS r67 T85: the same fold as the control path (`battery_failsafe`), or the
        // snapshot would say "performance" while EPP/the cap already behave as battery.
        effective_tier: sv_core::effective_tier(
            ac_tier,
            sv_core::battery_failsafe(power),
            control_mode,
        ),
        auto_load: auto.load,
        auto_busy: auto.busy,
        auto_cores: auto.cores,
        auto_reason: auto.reason,
        auto_source: auto.source,
        auto_error: auto.error,
        auto_since: auto.since,
        auto_entry_since: auto.entry_since,
        auto_exit_since: auto.exit_since,
        auto_since_elapsed: elapsed(auto.since),
        auto_entry_elapsed: elapsed(auto.entry_since),
        auto_exit_elapsed: elapsed(auto.exit_since),
        auto_age: auto.age,
        manual_fan: ManualFanState::from_manual(&manual),
        fan_source: fan_source
            .value
            .as_deref()
            .and_then(sv_core::FanSource::parse),
        fan_source_duty: fan_source.duty,
        fan_source_source: fan_source.source,
        fan_source_error: fan_source.error,
        fan_gate: fan_gate.gate,
        fan_gate_target_c: fan_gate.target_c,
        fan_gate_duty: fan_gate.duty,
        fan_gate_source: fan_gate.source,
        fan_gate_error: fan_gate.error,
        die_vote,
        on_ac: power.map(|on_battery| !on_battery),
        epp_applied,
        epp_actual_no_turbo,
        epp_actual_epp,
        turbo: turbo.value,
        turbo_source: turbo.source,
        turbo_error: turbo.error,
        turbo_guard,
        turbo_guard_reason,
        socket: config.socket.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn config(dir: &Path) -> GovernorConfig {
        GovernorConfig {
            mode_file: dir.join("mode"),
            intent_file: dir.join("tier"),
            turbo_file: dir.join("turbo"),
            manual_fan_file: dir.join("manual-fan"),
            fan_source_file: dir.join("fan-source"),
            auto_tier_file: dir.join("auto-tier"),
            socket: PathBuf::from("/run/sv/control.sock"),
            ..GovernorConfig::default()
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sv-state-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    /// TASKS C1/C2: the cross-surface matrix. Missing = the normal default, valid = the value,
    /// invalid/empty = the documented fallback PLUS its source and error -- never a silent
    /// third answer.
    #[test]
    fn the_snapshot_covers_missing_valid_invalid_and_empty() {
        let dir = scratch("matrix");
        let cfg = config(&dir);

        // missing
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.control.name(), "system");
        assert_eq!(snap.control_source, sv_core::PolicySource::Missing);
        assert_eq!(snap.control_error, None);
        assert_eq!(snap.intent.name(), "auto");
        assert_eq!(snap.intent_source, sv_core::PolicySource::Missing);
        assert_eq!(snap.manual_fan, sv_core::ManualFanState::Inactive);
        assert_eq!(snap.fan_source, None);

        // valid
        std::fs::write(dir.join("mode"), "sv\n").unwrap();
        std::fs::write(dir.join("tier"), "performance\n").unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.control.name(), "sv");
        assert_eq!(snap.control_source, sv_core::PolicySource::File);
        assert_eq!(snap.intent.name(), "performance");
        assert_eq!(snap.intent_source, sv_core::PolicySource::File);

        // invalid (garbage, not empty)
        std::fs::write(dir.join("mode"), "s v\n").unwrap();
        std::fs::write(dir.join("tier"), "turbo\n").unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(
            snap.control.name(),
            "system",
            "an invalid mode falls back to the safe direction"
        );
        assert_eq!(snap.control_source, sv_core::PolicySource::Invalid);
        assert!(snap.control_error.is_some());
        assert_eq!(snap.intent.name(), "balanced");
        assert_eq!(snap.intent_source, sv_core::PolicySource::Invalid);
        assert!(snap.intent_error.is_some());

        // TASKS r118 T204: an UNREADABLE marker (a directory here; a permission error on the
        // machine) must be `Invalid` -- visible -- not a silent `inactive`.
        std::fs::create_dir_all(dir.join("manual-fan")).unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(
            snap.manual_fan,
            sv_core::ManualFanState::Invalid,
            "an unreadable manual marker must not read as inactive"
        );
        std::fs::remove_dir_all(dir.join("manual-fan")).unwrap();

        // empty
        std::fs::write(dir.join("mode"), "  \n").unwrap();
        std::fs::write(dir.join("tier"), "\n").unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.control.name(), "system");
        assert_eq!(snap.control_source, sv_core::PolicySource::Invalid);
        assert_eq!(snap.intent.name(), "balanced");
        assert_eq!(snap.intent_source, sv_core::PolicySource::Invalid);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A fan source from another boot, or one nobody refreshed, is `unknown` -- the exact
    /// reason `sv status` stopped claiming a dead loop was running (TASKS S9).
    #[test]
    fn a_stale_or_foreign_fan_source_reads_as_unknown() {
        let dir = scratch("source");
        let cfg = config(&dir);
        std::fs::write(dir.join("mode"), "sv\n").unwrap();
        std::fs::write(
            dir.join("fan-source"),
            "source=continuous\nboottime=1\nboot_id=old-boot\n",
        )
        .unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.fan_source, None);
        assert_eq!(snap.fan_source_source, sv_core::PolicySource::Missing);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// TASKS r43 T3: the three clocks are additive keys. A new record yields them plus the
    /// elapsed seconds at READ time; an OLD record (no keys) yields `None`, never 0.
    #[test]
    fn the_auto_record_carries_the_dwell_clocks_and_their_age() {
        let dir = scratch("auto-clock");
        let cfg = config(&dir);
        std::fs::write(dir.join("mode"), "sv\n").unwrap();
        std::fs::write(dir.join("tier"), "auto\n").unwrap();
        let now = uptime_seconds().expect("uptime");
        let boot = boot_id().expect("boot id");
        std::fs::write(
            dir.join("auto-tier"),
            format!(
                "tier=performance\nload=14.00\nreason=load\nboot_id={boot}\nboottime={}\nsince={}\nentry_since={}\nexit_since=\n",
                now.saturating_sub(2),
                now.saturating_sub(10),
                now.saturating_sub(8)
            ),
        )
        .unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.auto_source, sv_core::PolicySource::File);
        assert_eq!(snap.auto_since, Some(now.saturating_sub(10)));
        assert_eq!(snap.auto_entry_since, Some(now.saturating_sub(8)));
        assert_eq!(snap.auto_exit_since, None);
        assert!(
            snap.auto_since_elapsed
                .is_some_and(|seconds| (9..=12).contains(&seconds)),
            "{:?}",
            snap.auto_since_elapsed
        );
        assert!(
            snap.auto_entry_elapsed
                .is_some_and(|seconds| (7..=10).contains(&seconds)),
            "{:?}",
            snap.auto_entry_elapsed
        );
        assert_eq!(snap.auto_exit_elapsed, None);
        // The record's own age comes from its `boottime` (2 s here), not from `since`.
        assert!(
            snap.auto_age
                .is_some_and(|seconds| (1..=4).contains(&seconds)),
            "{:?}",
            snap.auto_age
        );

        // TASKS r66 T76: a record with no boot identity is not "an old writer's record" --
        // it cannot be shown to be from THIS boot, so it drives nothing and the clocks are
        // unknown (not 0).
        std::fs::write(
            dir.join("auto-tier"),
            "tier=balanced\nload=3.00\nreason=idle\n",
        )
        .unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.auto_source, sv_core::PolicySource::Invalid);
        assert_eq!(
            (
                snap.auto_since,
                snap.auto_entry_since,
                snap.auto_exit_since,
                snap.auto_since_elapsed,
                snap.auto_entry_elapsed,
                snap.auto_exit_elapsed
            ),
            (None, None, None, None, None, None)
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Round 33 S3: `intent=auto` uses the governor's published tier for the effective tier
    /// and the OS lever, so `sv-epp` writes the EPP that matches the PL actually applied.
    /// Pin the machine on AC for this test: `read_policy_snapshot` reads the REAL
    /// power-supply nodes, and the suite may run on a battery (the effective tier would then
    /// correctly fold to power-saver, turning a green test red on an unplugged laptop). The
    /// `SV_POWER_SUPPLY_DIR` override is the documented drill seam; the fake node reports AC.
    struct AcOnly(std::path::PathBuf);
    impl Drop for AcOnly {
        fn drop(&mut self) {
            // SAFETY: AcOnly is created only by tests holding crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            unsafe { std::env::remove_var("SV_POWER_SUPPLY_DIR") };
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    /// Point `SV_POWER_SUPPLY_DIR` at a fake node; the caller must hold [`crate::test_env::lock`].
    fn pin_ac(dir: &Path) -> AcOnly {
        let supply = dir.join("power");
        let ac = supply.join("AC");
        std::fs::create_dir_all(&ac).expect("fake AC node");
        std::fs::write(ac.join("type"), "Mains\n").expect("type");
        std::fs::write(ac.join("online"), "1\n").expect("online");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_POWER_SUPPLY_DIR", &supply) };
        AcOnly(supply)
    }

    #[test]
    fn auto_uses_the_published_tier_for_the_lever() {
        let _env = crate::test_env::lock();
        let dir = scratch("auto");
        let cfg = config(&dir);
        let _ac = pin_ac(&dir);
        std::fs::write(dir.join("mode"), "sv\n").unwrap();
        std::fs::write(dir.join("tier"), "auto\n").unwrap();
        let now = uptime_seconds().expect("uptime");
        std::fs::write(
            dir.join("auto-tier"),
            format!(
                "tier=performance\nload=14.00\nreason=load\nboot_id={}\nboottime={}\n",
                boot_id().expect("boot id"),
                now.saturating_sub(2)
            ),
        )
        .unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.intent.name(), "auto");
        assert_eq!(snap.effective_tier.name(), "performance");
        assert_eq!(snap.lever(), (0, "performance"));
        assert_eq!(snap.auto_load, Some(14.0));
        assert_eq!(snap.auto_reason.as_deref(), Some("load"));

        // No published tier: the safe fixed `balanced` (never a guess).
        std::fs::remove_file(dir.join("auto-tier")).unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.intent.name(), "auto");
        assert_eq!(snap.effective_tier.name(), "balanced");
        assert_eq!(snap.lever(), (0, "balance_performance"));

        // A record from another boot is unknown, not trusted.
        std::fs::write(
            dir.join("auto-tier"),
            "tier=performance\nboot_id=another-boot\n",
        )
        .unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.effective_tier.name(), "balanced");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// TASKS r67 T85: an unreadable AC state must not be displayed as the performance tier.
    /// The fake node has `type=Mains` but no `online` file -- `on_battery()` says unknown, the
    /// control path already treats that as battery, and the snapshot must agree.
    #[test]
    fn battery_unknown_is_not_displayed_as_ac() {
        let _env = crate::test_env::lock();
        let dir = scratch("unknown-ac");
        let cfg = config(&dir);
        let supply = dir.join("power");
        let ac = supply.join("AC");
        std::fs::create_dir_all(&ac).expect("fake AC node");
        std::fs::write(ac.join("type"), "Mains\n").expect("type");
        // No `online` file: the state is unreadable.
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_POWER_SUPPLY_DIR", &supply) };
        let _guard = AcOnly(supply);
        std::fs::write(dir.join("mode"), "sv\n").unwrap();
        std::fs::write(dir.join("tier"), "performance\n").unwrap();

        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.on_ac, None, "the display keeps the three-state");
        assert_eq!(
            snap.effective_tier.name(),
            "power-saver",
            "unknown folds like the control path (battery), not like AC"
        );
        let (no_turbo, epp) = snap.lever();
        assert_eq!((no_turbo, epp), (1, "power"));

        // A readable AC state still reports the user's tier...
        std::fs::write(ac.join("online"), "1\n").unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.on_ac, Some(true));
        assert_eq!(snap.effective_tier.name(), "performance");
        assert_eq!(snap.lever(), (0, "performance"));

        // ...and a real battery still folds to power-saver.
        std::fs::write(ac.join("online"), "0\n").unwrap();
        let snap = read_policy_snapshot(&cfg);
        assert_eq!(snap.on_ac, Some(false));
        assert_eq!(snap.effective_tier.name(), "power-saver");

        std::fs::remove_dir_all(&dir).ok();
    }
}
