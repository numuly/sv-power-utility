//! The engine's ports: every side effect the governor needs, as a trait.
//!
//! The governor loop lives in [`crate::engine`] and is deliberately I/O-free: it reads the
//! time, the temperature and the executor, and it writes the journal and the policy files,
//! only through these traits. `sv` supplies the production adapters (a `/proc/uptime` clock,
//! the sysfs sensors, the UNIX-socket client, the journal and the file host); `sv-sim`
//! supplies scripted fakes. This is what makes the whole loop replayable offline.
//!
//! These traits used to live in the `sv` binary crate (`clock.rs`, `journal.rs`,
//! `client.rs`, `daemon.rs`); they moved here unchanged so `sv-core` can own the loop.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::model::{BootTime, Curve, PowerLimits};
use crate::observe::StatusView;

/// Outcome of an attempted hardware write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub ok: bool,
    /// Human-readable warnings to surface through the [`Journal`].
    pub warnings: Vec<String>,
}

/// One consistent per-tick snapshot of the executor: its status plus the EC temperatures the
/// governor reads (SKIN-THERMAL §9.1/§11.3). §10③: the loop used to make four round trips per
/// tick (`status`, then `state` three times, the skin read twice); this is ONE `status` + ONE
/// `state`, so every field comes from the same instant and the loop makes two calls, not four.
#[derive(Clone, Debug, PartialEq)]
pub struct Telemetry {
    /// The executor's status, reduced to what the governor consumes.
    pub status: StatusView,
    /// Package power in watts (RAPL), from the same status reply.
    pub power_watts: Option<f64>,
    /// The PEAK package power the executor saw inside this tick's interval, in watts
    /// (TASKS r233 S1). The average above smooths a 1-2 s vendor excursion (22-28 W) down to
    /// ~18 W, which hid the spike from the skin-trust domain guard; the executor's 1 s RAPL
    /// sampler reports the interval maximum here. Used only by the trust vote.
    pub power_peak_w: Option<f64>,
    /// First skin sensor (SEN2).
    pub skin1: Option<i32>,
    /// Second skin sensor (SEN3).
    pub skin2: Option<i32>,
    /// The RAW (unrounded) max of the two skin sensors, °C, for the continuous-fan controller
    /// (v2.0.6). The rounded integers above stay for the curve decision and the journal; the fan
    /// needs the sub-degree resolution because the rounded value put its release edge at
    /// `target - 1.5` and self-locked the loop (see `[governor] fan_release_bleed_centi_pct`).
    pub skin_raw_c: Option<f32>,
    /// EC VR (SEN4).
    pub vr_c: Option<i32>,
    /// The EC0 AML state variables (`CEFM`/`EPLE`/`PEN1`/`PEN2`) from the same `state` reply,
    /// or `None` when that `state` read FAILED. The governor tracks `CEFM`/`EPLE` to detect a
    /// firmware re-derivation (OWNERSHIP.md §2.4); `None` means "unknown", never "moved"
    /// (§7.1 #1).
    pub aml: Option<BTreeMap<String, String>>,
}

/// A time source the daemon can be tested against.
pub trait Clock: Send + Sync {
    /// Seconds since boot, including suspended time (`CLOCK_BOOTTIME`).
    fn boot_time(&self) -> BootTime;

    /// Seconds on a clock that **stops while the machine is suspended**
    /// (`CLOCK_MONOTONIC`), or `None` when the adapter cannot provide one.
    ///
    /// This is not the loop's time base (that is [`boot_time`](Self::boot_time)); it exists
    /// only so the engine can tell a *slow tick* from a *suspend shorter than `gap_reset`*:
    /// BOOTTIME advances across a 22 s s2idle cycle while MONOTONIC does not. Defaulted to
    /// `None` so every mock/sim keeps the historical BOOTTIME-only behaviour.
    fn monotonic_time(&self) -> Option<u64> {
        None
    }

    /// Sleep for `d`. Test clocks may instead advance a fake timeline.
    fn sleep(&self, d: Duration);

    /// Test hook: when this returns `true` the main loop exits cleanly.
    fn should_stop(&self) -> bool {
        false
    }
}

/// Temperature source (read-only).
pub trait TempSource: Send + Sync {
    fn read(&self) -> Option<i32>;
}

/// What the governor needs from the hardware side. Implemented by the real socket client and
/// mocked in tests.
pub trait HwClient: Send + Sync {
    /// The executor's status, already reduced to what the governor consumes
    /// ([`StatusView`]) — so a missing field is a compile error rather than a runtime
    /// `Unknown`.
    fn status(&self) -> Option<StatusView>;

    /// One consistent per-tick snapshot of everything the governor reads (§10③).
    ///
    /// Defaulted to `None` so a mock that does not model the batched read leaves the loop
    /// inert rather than inventing a snapshot.
    fn telemetry(&self) -> Option<Telemetry> {
        None
    }

    /// TASKS r129 T223: whether this machine still has an EC mailbox (`/proc/acpi/call`,
    /// overridable with `SV_ACPI_CALL`).
    ///
    /// This reads the FILESYSTEM (presence, not read permission), not the EC: it answers
    /// "could an executor be here at all?", never "what is the EC doing". Defaulted to `true` so every mock, replay and sim keeps the
    /// strict skin/VR guard; only the real socket client probes the path. A `false` selects the
    /// die-only turbo line because the executor's skin/VR sensors cannot be read without it.
    fn ec_writer_present(&self) -> bool {
        true
    }

    /// Release `_FSL` then select `curve`, then sanity-check the post-state.
    fn apply_profile(&self, curve: Curve) -> ApplyOutcome;

    /// Write guarded custom power limits (ROADMAP Stage A4).
    ///
    /// Required rather than defaulted: a mock that silently "succeeds" without
    /// writing would let a PL test pass while asserting nothing.
    fn set_power_limits(&self, limits: PowerLimits) -> ApplyOutcome;

    /// Set the fan-speed override in percent (0-100); `0` releases it back to the curve
    /// (`0x77` / `_FSL`, SKIN-THERMAL §12 Stage 2). Defaulted to a refusal so a mock executor
    /// cannot silently claim it moved the fan.
    fn set_fan_speed(&self, _pct: u8) -> ApplyOutcome {
        ApplyOutcome {
            ok: false,
            warnings: vec!["set-fan-speed is not supported by this client".to_owned()],
        }
    }

    /// Clear the custom power limits, re-deriving them from the firmware profile (TASKS A:
    /// the `system` mode's PL release), and re-assert `curve` as the durable fan policy
    /// (TASKS S1). Defaulted to a refusal so a mock cannot silently claim it restored the
    /// firmware table.
    fn clear_power_limits(&self, _curve: Option<Curve>) -> ApplyOutcome {
        ApplyOutcome {
            ok: false,
            warnings: vec!["clear-power-limits is not supported by this client".to_owned()],
        }
    }

    /// Enter the firmware's own performance policy (`SEPL(0)` -> 0xFF), the only way to get
    /// more than the executor's 20 W cap (TASKS r38 S1). Defaulted to a refusal so a mock
    /// cannot silently claim the package was unlocked.
    fn enter_vendor_perf(&self) -> ApplyOutcome {
        ApplyOutcome {
            ok: false,
            warnings: vec!["vendor performance is not supported by this client".to_owned()],
        }
    }

    /// Pin the durable fan policy to `CEFM=0` (OWNERSHIP.md §2.3). Defaulted to a refusal so a
    /// mock cannot silently claim it pinned the firmware.
    fn pin_durable_curve(&self) -> ApplyOutcome {
        ApplyOutcome {
            ok: false,
            warnings: vec!["pin-durable-curve is not supported by this client".to_owned()],
        }
    }
}

/// Everything the engine needs from the machine that is neither the EC nor the clock: the
/// policy/intent files, the manual-fan marker, the heartbeat, the published fan source and the
/// AC/battery state. `sv`'s `FileHost` implements this over the real paths; `sv-sim` implements
/// it over a scripted world (round-20 P2).
///
/// Every method is best-effort by design: a missing or unreadable file is "no intent"/"the
/// default mode", never a reason to stop the loop (`Option`/`Result` keep the distinction so a
/// warning can still be journalled).
pub trait Host: Send + Sync {
    /// TASKS r147 S1: the platform decision for this machine. Defaulted to an assumed SV1 so
    /// every existing test/sim double stays ACTIVE (the sim models the SV1 hardware); the real
    /// host reads the executor's record, then the DMI, and fails closed.
    fn platform(&self) -> crate::platform::PlatformRead {
        crate::platform::PlatformRead::assumed()
    }

    /// TASKS r143 S1: the user's turbo policy, for the expected OS lever. Defaulted to
    /// `Missing` (= `auto`) so every existing test/sim Host keeps its current behaviour.
    fn read_turbo(&self) -> crate::PolicyRead {
        crate::PolicyRead::Missing
    }

    /// TASKS r143 S1: the actual `intel_pstate/no_turbo` value. `None` = unreadable.
    fn read_no_turbo(&self) -> Option<u8> {
        None
    }

    /// TASKS r143 S1: the actual EPP consensus (`mixed`/`missing` are real answers, not
    /// `None`; `None` = the reads themselves failed).
    fn read_epp(&self) -> Option<String> {
        None
    }

    /// TASKS r143 S1: publish the lever the governor wants (`/run/sv-sentinel/lever`).
    /// Defaulted to a no-op so mocks do not need a file system.
    ///
    /// # Errors
    /// The file could not be written.
    fn write_lever(
        &self,
        _control: &str,
        _no_turbo: u8,
        _epp: &str,
        _boot_time: u64,
    ) -> Result<(), String> {
        Ok(())
    }

    /// TASKS r143 S1: ask the root applier to run because the machine disagrees with the
    /// lever (`/run/sv-sentinel/lever-dirty`).
    ///
    /// # Errors
    /// The file could not be written.
    fn write_lever_dirty(&self, _boot_time: u64, _reason: &str) -> Result<(), String> {
        Ok(())
    }

    /// r187 S1: persist the manual-tier defaults on a real AC/battery edge. The governor
    /// detects the edge; the production host writes both policy files atomically. Defaulted
    /// to a no-op so mocks/sim stay unchanged.
    ///
    /// # Errors
    /// Either policy file could not be written.
    fn write_ac_defaults(&self, _tier: &str, _turbo: &str) -> Result<(), String> {
        Ok(())
    }

    /// The control-mode file, classified (missing / value / invalid).
    fn read_mode(&self) -> crate::PolicyRead;

    /// The user's tier file, classified (missing / value / invalid).
    fn read_intent(&self) -> crate::PolicyRead;

    /// The manual-fan marker's truth table for this boot at `now` (BOOTTIME seconds).
    fn manual_fan(&self, now: u64) -> crate::ManualFan;

    /// Remove the manual-fan marker. `Ok(true)` = removed, `Ok(false)` = there was none.
    ///
    /// # Errors
    /// The marker exists but could not be removed (the caller journals a warning).
    fn clear_manual_fan(&self) -> Result<bool, String>;

    /// Publish the read-only fan source (`continuous|manual|released|ec`) with the boot time,
    /// so a reader can reject a file from an earlier boot.
    ///
    /// # Errors
    /// The file could not be written (the caller journals a warning).
    fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String>;

    /// TASKS r164 S4: publish the idle/load gate, the target in force and the duty, next to the
    /// fan source. A test/sim mock that models no files inherits the no-op: "the mock cannot
    /// write" must not look like a failed publish.
    ///
    /// # Errors
    /// The file could not be written (the caller journals a warning).
    fn write_fan_gate(
        &self,
        _gate: &str,
        _target_c: i32,
        _duty: u8,
        _boot_time: u64,
    ) -> Result<(), String> {
        Ok(())
    }
    /// Publish the auto controller's chosen tier for `sv-epp`/the CLI (round 33 S3), with the
    /// measured power, the reason and the boot time.
    ///
    /// # Errors
    /// The file could not be written (the caller journals a warning).
    // Seven parameters on purpose: the three clocks are additive keys in the same record,
    // and grouping them in a struct would change every Host implementation for no gain.
    #[allow(clippy::too_many_arguments)]
    fn write_auto_tier(
        &self,
        tier: &str,
        busy: Option<u8>,
        busy_cores: Option<u8>,
        ncpu: Option<u8>,
        load: Option<f64>,
        reason: &str,
        boot_time: u64,
        since: Option<u64>,
        entry_since: Option<u64>,
        exit_since: Option<u64>,
    ) -> Result<(), String>;

    /// Publish the die-envelope vote coverage counters (TASKS r237 S1): `eligible`, of which
    /// `skipped` had a non-steady die and `judged` a steady one. Additive: a mock that writes
    /// no files inherits the no-op.
    ///
    /// # Errors
    /// The file could not be written (the caller journals a warning).
    fn write_die_vote(
        &self,
        _eligible: u64,
        _skipped: u64,
        _judged: u64,
        _boot_time: u64,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Touch the liveness beacon with the current BOOTTIME, when one is configured.
    ///
    /// # Errors
    /// The beacon could not be written. The caller journals it once (the failure mode
    /// otherwise is the sentinel restarting the governor 150 s later with no log entry,
    /// TASKS S6), but a missing beacon never stops the loop.
    fn heartbeat(&self, boot_time: u64) -> Result<(), String>;

    /// TASKS r214 S3: record the last **successful** custom-PL re-assert (BOOTTIME + boot id)
    /// in a low-frequency file, so a human/script can prove the 60 s heartbeat happened even
    /// though the journal filter drops the routine `pl=... (heartbeat)` line (doctor reads it
    /// in r217 S1; soak does not).
    ///
    /// Defaulted to a no-op so mocks/sim do not need a filesystem.
    ///
    /// # Errors
    /// The record could not be written (the caller journals a warning; the loop continues).
    fn write_pl_heartbeat(&self, _boot_time: u64) -> Result<(), String> {
        Ok(())
    }

    /// Whether the machine is on battery. `None` = the supply state could not be read; the
    /// caller treats that as BATTERY (fail-safe: 10 W cap, no vendor 0xFF, turbo deny).
    /// r199 A5: the old comment claimed "AC"; that would skip the cap on an unreadable supply.
    fn on_battery(&self) -> Option<bool>;

    /// TASKS r84 T107: CPU busy % over the interval since the previous call (0-100), or `None`
    /// when there is no reading yet (the first call caches a sample), the platform does not
    /// expose it, or a mock does not model it.
    ///
    /// Defaulted to `None` so a Host that does not implement it keeps the OLD behaviour out of
    /// the picture entirely: with the staging gate, `None` means "do not stage", never "assume
    /// busy" (a silent `Some(100)` would let every test and every old platform stage again).
    fn cpu_busy_pct(&self) -> Option<u8> {
        None
    }

    /// TASKS r154: `(cores with >50 % busy, total cores)` over the interval since the previous
    /// `cpu_busy_pct` call. The default is `None`: every test/sim Host keeps the old
    /// behaviour, and the auto tier holds instead of guessing.
    fn cpu_busy_cores(&self) -> Option<(u8, u8)> {
        None
    }

    /// TASKS r109 T151: publish the turbo guard. The governor writes the main file every 5 s
    /// and the `-flip` file only when `allow` changes (the path unit watches the flip). A
    /// default no-op keeps every test/sim Host out of the picture; production overrides it.
    ///
    /// # Errors
    /// The main or flip file could not be written. The caller journals a warning and tries to
    /// remove the stale pair (a reader treats missing as deny).
    #[allow(clippy::too_many_arguments)]
    fn write_turbo_guard(
        &self,
        _allow: bool,
        _reason: &str,
        _skin: Option<i32>,
        _vr: Option<i32>,
        _die: Option<i32>,
        _boot_time: u64,
        _flip: bool,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// Where the governor's audit trail goes.
pub trait Journal: Send + Sync {
    /// A routine, expected event (transitions, reconciles, bootstrap points).
    fn event(&self, msg: &str);
    /// Something surprising but survivable (protocol warnings, failed writes).
    fn warn(&self, msg: &str);
    /// A condition that stops the governor (protocol mismatch).
    fn fatal(&self, msg: &str);
}
