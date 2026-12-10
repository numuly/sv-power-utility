//! Configuration schema and parsing (DESIGN.md §4.6).
//!
//! The default config is `/etc/sv.conf` (the governor's own file); the upstream
//! `panafanpwrd.conf` can still be read by passing `--config`.
//!
//! Round-20 P2: the schema, the parser and the validation live here, with no filesystem
//! access (the reader is the `sv` crate's `load`). The INI parser itself is
//! [`crate::ini`], shared with `sv-hw` so the config surfaces cannot drift into three
//! dialects.

use std::path::{Path, PathBuf};

use crate::{Params, PowerLimits};

pub use crate::Ini;

/// Default control socket.
pub const DEFAULT_SOCKET: &str = "/run/sv/control.sock";

/// Default governor config path — the file the shipped `sv.service` points at with
/// `--config`.
///
/// The CLI loads this by default so a bare `sv status` / `sv sensors` reaches the same
/// control socket the daemon was told about (TASKS T4), instead of falling back to the dead
/// upstream `/run/panafanpwr.sock`.
pub const DEFAULT_GOVERNOR_CONFIG: &str = "/etc/sv.conf";

/// Default location of the user-tier intent file (TASKS T3).
///
/// The governor reads the tier here and the panel writes it; the directory is group
/// (`sv-ctl`)-writable so the unprivileged panel can express an intent without a
/// second channel to the executor.
pub const DEFAULT_INTENT_FILE: &str = "/var/lib/sv/tier";

/// Where the "control mode" is read from each tick (TASKS A). `system` hands the fan, PL and
/// EPP back to the firmware/PPD; `sv` runs the closed loop. Written by the tray / `sv mode`.
pub const DEFAULT_MODE_FILE: &str = "/var/lib/sv/mode";
/// TASKS r98 T135: the user's turbo override. Missing/invalid reads as `auto`.
pub const DEFAULT_TURBO_FILE: &str = "/var/lib/sv/turbo";

/// Where the governor publishes the read-only fan source (2026-11-07 R2). Under `/run`, which
/// `sv.service` can already write (the heartbeat lives there), so no sandbox change is needed.
pub const DEFAULT_FAN_SOURCE_FILE: &str = "/run/sv-sentinel/fan-source";

/// TASKS r164 S4: where the governor publishes the idle/load gate and the target it used, so
/// `sv status` can show the decision instead of letting an operator infer it from the duty
/// timeline. Same directory and write rules as the fan source.
pub const DEFAULT_FAN_GATE_FILE: &str = "/run/sv-sentinel/fan-gate";
/// TASKS r237 S1: the die-envelope vote coverage counters (eligible/skipped/judged) the
/// governor publishes for `sv status`, the soak sampler and the verdict.
pub const DEFAULT_DIE_VOTE_FILE: &str = "/run/sv-sentinel/die-vote";

/// Where `sv fan-speed` records a manual override (2026-11-07 H3).
///
/// The executor's claim cannot tell a manual duty from the governor's own continuous duty when
/// the two numbers match, so the CLI leaves this marker and the governor reads it. It lives in
/// `/run/sv-sentinel` (`sv:sv-ctl 0755`, the same directory as the heartbeat and fan source):
/// the CLI's write commands run as root/`sv`, and the governor's `ExecStopPost`
/// (`fan-profile cool`, `User=sv`) can clear it. The group can only read (r114 T168).
/// `/var/lib/sv` is on `/`, which `ProtectSystem=strict` makes
/// read-only for the governor, so a clear there failed with EROFS and logged a journal warning
/// (2026-11-07). `/run` is also cleared on reboot, so no marker survives a power cycle.
pub const DEFAULT_MANUAL_FAN_FILE: &str = "/run/sv-sentinel/manual-fan";

/// Config keys accepted for compatibility but no longer stored or read (retired 2026-10-12).
/// One list keeps the warning and the parser from drifting apart.
const RETIRED_KEYS: [&str; 7] = [
    "high",
    "reset_band",
    "quiet_hold",
    "skin_band_c",
    "ambient_gain_pct",
    "ambient_ref_c",
    "ambient_sysfs",
];

/// Keys `[governor]` actually reads. Anything else is a warning: a typo like
/// `fan_continuos` must not look like it took effect (TASKS S5). Retired keys are checked
/// separately, since they warn with a different message. Keep this in sync with `load`.
const KNOWN_GOVERNOR_KEYS: &[&str] = &[
    "low",
    "interval",
    "gap_reset",
    "reassert_cool",
    "reassert_quiet",
    "pl_reassert",
    "pl_step_interval",
    "bootstrap_at",
    "socket",
    "intent_file",
    "mode_file",
    "turbo_file",
    "heartbeat",
    "pl_watts",
    "pl_per_tier",
    "fan_continuous",
    "dry_run",
    "skin_trust",
    "skin_gate_c",
    "skin_gate_hyst_c",
    "die_reflex_c",
    "fan_duty_min",
    "fan_duty_max",
    "fan_kp_pct_c",
    "fan_ki_centi_pct_c",
    "fan_release_bleed_centi_pct",
    "fan_rate_pct",
    "fan_target_c",
    "fan_target_c_balanced",
    "fan_target_c_performance",
    "fan_deadband_c",
    "fan_die_target_c",
    "fan_die_scale",
    "fan_target_idle_c",
    "fan_idle_power_w",
    "fan_load_power_w",
    "fan_idle_dwell_s",
    "fan_load_dwell_s",
    "fan_load_kick_pct",
    "vendor_perf",
    "vendor_vr_fallback_c",
    "vendor_min_busy_pct",
];

/// The control mode (TASKS A): who owns the fan, PL and EPP. `System` returns everything to the
/// firmware / PPD; `Sv` is the closed loop. Absent or unknown mode text is treated as `System`
/// by the governor, so a fresh machine stays dormant (the firmware keeps owning the fan/PL/EPP).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlMode {
    /// Hand the fan, PL and EPP back to the firmware / PPD (the neutral state).
    System,
    /// The SV closed loop owns the fan, PL and EPP.
    Sv,
}

impl ControlMode {
    /// The wire/display name (`system` | `sv`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ControlMode::System => "system",
            ControlMode::Sv => "sv",
        }
    }

    /// Parse the mode file's text; `None` for anything that is not exactly `system`/`sv`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "system" => Some(ControlMode::System),
            "sv" => Some(ControlMode::Sv),
            _ => None,
        }
    }
}

impl Default for ControlMode {
    /// The safe default for a fresh install: hand everything back to the firmware (`system`)
    /// until the user explicitly asks for the closed loop (TASKS T1).
    fn default() -> Self {
        ControlMode::System
    }
}

/// Everything the governor needs to run.
// NOTE: no `Eq` -- the idle gate has f64 power thresholds (TASKS r36 S1). Nothing keys a map
// by this type, and `assert_eq!` only needs `PartialEq`.
#[derive(Clone, Debug, PartialEq)]
pub struct GovernorConfig {
    pub params: Params,
    pub socket: PathBuf,
    /// Where the user's tier (policy preset) is read from each tick (TASKS T3).
    ///
    /// The panel writes this file; the governor turns the tier into its own decision. The
    /// panel never writes the executor directly, so there is exactly one strategy source.
    pub intent_file: PathBuf,
    /// Where the control mode (`system`/`sv`) is read from each tick (TASKS A). Missing or
    /// empty = `system` (dormant: the firmware keeps owning the fan/PL/EPP).
    pub mode_file: PathBuf,
    /// TASKS r98 T135: the user's turbo override (`auto|on|off`). Written by `sv turbo`/the
    /// menu (unprivileged, the directory is group-writable), read by `sv policy`/`sv-epp`.
    pub turbo_file: PathBuf,
    /// Where the governor publishes its read-only fan source (`continuous|manual|released|ec`)
    /// for `sv status` and the soak sampler (2026-11-07 R2). Not an INI key; tests override it
    /// so a replay cannot write the production path.
    pub fan_source_file: PathBuf,
    /// TASKS r164 S4: where the governor publishes the idle/load gate + the target in force
    /// (`/run/sv-sentinel/fan-gate`). Not an INI key; tests override it.
    pub fan_gate_file: PathBuf,
    /// TASKS r237 S1: the die vote coverage record.
    pub die_vote_file: PathBuf,
    /// Where the governor publishes the auto tier it selected (round 33 S3), read by
    /// `sv policy`/`sv-epp`. Not an INI key; tests override it.
    pub auto_tier_file: PathBuf,
    /// Where `sv fan-speed` records a manual override (2026-11-07 H3). Not an INI key; tests
    /// override it so a replay can never pick up (or clear) the production marker.
    pub manual_fan_file: PathBuf,
    /// Shadow mode: decide but never write (DESIGN.md §6 Phase 2).
    pub dry_run: bool,
    /// Optional cap on ticks, for tests and `--max-ticks` (the sim uses it).
    pub max_ticks: Option<u64>,
    /// Set only by `--once`: stop after the first tick WITHOUT sleeping (TASKS r114 T171).
    /// Kept separate from `max_ticks` on purpose -- `sv-sim`'s characterization traces depend
    /// on the old `max_ticks` path still taking its final sleep.
    pub once: bool,
    /// If set, touch this file every tick so the external sentinel can detect a
    /// hung-but-alive process (DESIGN.md §11.3(a)). `None` disables it.
    pub heartbeat: Option<PathBuf>,
    /// Optional custom power limit in whole watts (ROADMAP Stage A4).
    ///
    /// `None` (the default) leaves PL1/PL2 entirely alone — the governor never
    /// writes `0xCA`/`0xCB` unless an operator opts in. A value sets **both**
    /// limits, which is the shape the safe envelope was measured in; the
    /// per-limit matrix (G1) was cut from the roadmap. The envelope itself is
    /// enforced by [`PowerLimits`], so an out-of-range value is a startup error,
    /// not a clamped surprise.
    pub pl_watts: Option<u8>,
    /// Per-tier PL envelope (SKIN-THERMAL §12.1-4): when true the power cap IS the tier's
    /// envelope (10/15/20 W), so the tiers differ in watts and the VR/die constraint gets an
    /// actuator. Off by default; mutually exclusive with `pl_watts`.
    pub pl_per_tier: bool,
    /// Continuous-fan mode (SKIN-THERMAL §12 Stage 2): drive the fan with `0x77` (`_FSL`)
    /// instead of the 2-curve `0x79`, so the skin can settle on a target and the fan can be
    /// quiet at idle. OFF by default: `_FSL!=0` takes the fan from the EC's policy, so the
    /// sentinel must be able to release it (measured: the EC HOLDS `_FSL` if the writer dies).
    pub fan_continuous: bool,
    /// Fan controller: idle floor (%), cap (%), P gain (duty-% per °C), slew (%/step).
    pub fan_duty_min: u8,
    pub fan_duty_max: u8,
    pub fan_kp_pct_c: i32,
    /// Integral gain for the continuous fan, in hundredths of a duty-percent per °C per tick
    /// (hotfix v2.0.1; SKIN-THERMAL §12). Drives the pure P law's steady-state error to zero so
    /// the skin settles on `fan_target_c`. `0` = pure P (the pre-hotfix behaviour, the rollback).
    pub fan_ki_centi_pct_c: i32,
    /// Cold-side release bleed (v2.0.6; SKIN-THERMAL §12): hundredths of a duty-percent bled off
    /// per tick while the skin is BELOW `fan_target_c`. The dead band otherwise HOLDS the duty on
    /// both sides, and because the running fan cools the skin into the band the loop self-locked
    /// (target 34: duty held at 14-20 % for 600 s with the skin at 32.55 °C). `0` = the old
    /// both-sides HOLD, i.e. the exact rollback.
    pub fan_release_bleed_centi_pct: u16,
    pub fan_rate_pct: u8,
    /// The fan controller's skin target in °C.
    pub fan_target_c: i32,
    /// The continuous fan's target when the EFFECTIVE tier is `performance` (round 33 S2).
    /// The S1 measurement showed 32 °C keeps the 15 W/20 W envelope cooler (VR 51.8 vs 52.8)
    /// without the skin-trust false trips the 34 °C runs produced. Other tiers keep
    /// `fan_target_c` (the idle/battery noise is not re-tuned here).
    pub fan_target_c_performance: i32,
    /// The continuous fan's target when the EFFECTIVE tier is `balanced` on AC (round 33.1 S2).
    /// The S1 measurement showed the 34 °C balanced target also produced one skin-trust false
    /// trip per 15/18/20 W run; 32 °C produced none and held 15 W with a cooler VR (48-49 vs
    /// 48-52). Battery/power-saver keep `fan_target_c` (idle/battery noise unchanged; the A/B
    /// showed both targets release to 0 % at idle).
    pub fan_target_c_balanced: i32,
    /// TASKS r36 S1: the target used while the machine is IDLE (>= the idle skin), so the
    /// cold-side bleed can walk the duty to 0 and hand the fan back to the EC curve.
    pub fan_target_idle_c: i32,
    /// Idle gate: below this package power (and with the skin at/below `idle_target - deadband`)
    /// for `fan_idle_dwell_s` the loop declares Idle (TASKS r36 S1).
    pub fan_idle_power_w: f64,
    /// Idle gate: at/above this package power for `fan_load_dwell_s` the loop declares Load.
    pub fan_load_power_w: f64,
    /// Idle gate dwell before Idle -> Load (seconds).
    pub fan_load_dwell_s: u64,
    /// Idle gate dwell before Load -> Idle (seconds).
    pub fan_idle_dwell_s: u64,
    /// The duty written once when the gate leaves Idle (TASKS r36 S1: the load-edge kick).
    pub fan_load_kick_pct: u8,
    /// TASKS r38 S1: let the performance tier use the firmware's own 0xFF policy (`SEPL(0)`)
    /// instead of a tier envelope. Default false; only AC + `intent=performance`.
    pub vendor_perf: bool,
    /// TASKS r39.1: the VR line that trips the vendor eco fallback (°C). Production 55; a
    /// drill may lower it (52) to exercise the cut without waiting for a real overheat.
    pub vendor_vr_fallback_c: i32,
    /// TASKS r84 T107: minimum CPU busy % before `staging` for the 0xFF path starts (0-100).
    ///
    /// `vendor_perf` used to stage on every performance-tier tick, kick the fan to 100 % and
    /// clear the PL even for a 13 W video machine. Package power cannot tell the two apart
    /// (the envelope holds both at ~17 W), CPU occupancy can. `0` = the old behaviour (stage
    /// on the first tick, no occupancy requirement).
    pub vendor_min_busy_pct: u8,
    /// Hold the fan duty while the error is within this many °C (stops target chatter).
    pub fan_deadband_c: i32,
    /// The fan controller's die target/scale (the fast term).
    pub fan_die_target_c: i32,
    pub fan_die_scale: i32,
    /// Trust the EC skin readings only while the validity votes pass (SKIN-THERMAL §9.1). On a
    /// lost vote the fan falls back to the die-based conservative envelope. ON by default: a
    /// safety net that is off when it matters is not a safety net.
    pub skin_trust: bool,
    /// Non-fatal parse problems collected while reading the config file (the loader itself
    /// lives in the `sv` binary: `sv::config::load`)
    /// (e.g. an unparseable value keeps its default). Empty when clean.
    pub warnings: Vec<String>,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            params: Params::default(),
            socket: PathBuf::from(DEFAULT_SOCKET),
            intent_file: PathBuf::from(DEFAULT_INTENT_FILE),
            mode_file: PathBuf::from(DEFAULT_MODE_FILE),
            turbo_file: PathBuf::from(DEFAULT_TURBO_FILE),
            fan_source_file: PathBuf::from(DEFAULT_FAN_SOURCE_FILE),
            fan_gate_file: PathBuf::from(DEFAULT_FAN_GATE_FILE),
            die_vote_file: PathBuf::from(DEFAULT_DIE_VOTE_FILE),
            auto_tier_file: PathBuf::from(crate::policy::AUTO_TIER_FILE),
            manual_fan_file: PathBuf::from(DEFAULT_MANUAL_FAN_FILE),
            dry_run: false,
            max_ticks: None,
            once: false,
            heartbeat: None,
            pl_watts: None,
            pl_per_tier: false,
            fan_continuous: false,
            fan_duty_min: 0,
            fan_duty_max: 100,
            fan_kp_pct_c: 4,
            fan_ki_centi_pct_c: 0,
            fan_release_bleed_centi_pct: 0,
            fan_rate_pct: 5,
            fan_target_c: 41,
            fan_target_c_performance: 34,
            fan_target_c_balanced: 34,
            // Above the PROGRAM default load targets (34), so the default config is valid too;
            // the shipped example (load 28) sets 34 explicitly.
            fan_target_idle_c: 36,
            fan_idle_power_w: 5.0,
            fan_load_power_w: 10.0,
            fan_load_dwell_s: 5,
            fan_idle_dwell_s: 30,
            fan_load_kick_pct: 30,
            vendor_perf: false,
            vendor_vr_fallback_c: 55,
            vendor_min_busy_pct: 50,
            fan_deadband_c: 1,
            fan_die_target_c: 88,
            fan_die_scale: 5,
            skin_trust: true,
            warnings: Vec::new(),
        }
    }
}

// The INI parser lives in `crate::ini` (shared with `sv-hw`, so the config surfaces cannot
// drift into three dialects). Only the file read stays in `sv`, because this crate's contract
// forbids filesystem access.

// Remove `#`/`;` comments, including inline ones preceded by whitespace, moved with the
// parser into `sv_core::ini` (which is why this is a plain comment, not a doc one).

/// The configuration this build SHIPS (TASKS C4).
///
/// `GovernorConfig::default()` is a conservative *program* default (curve mode, pure P); the
/// machine runs the measured loop (continuous fan + PI + per-tier envelope). Before this,
/// `deploy.sh` installed `systemd/sv.conf.example` only when `/etc/sv.conf` was absent, and the
/// example was the conservative default -- so a fresh install silently ran a different control
/// law than the one the evidence belongs to. This is the example itself, parsed at build time.
#[must_use]
pub fn shipped() -> GovernorConfig {
    parse_shipped(include_str!("../../../systemd/sv.conf.example"))
}

/// Parse the shipped example (split out so a test can check it against [`shipped`]).
#[must_use]
pub fn parse_shipped(text: &str) -> GovernorConfig {
    GovernorConfig::from_ini(&Ini::parse(text), None)
}

impl GovernorConfig {
    /// Parse governor tunables from an INI document, falling back to defaults.
    ///
    /// Values that are present but unparseable keep their default and record a
    /// warning (visible via [`GovernorConfig::warnings`]); semantic mistakes are
    /// caught by [`GovernorConfig::validate`]. `read_warning` is the caller's file-read
    /// error (if any), so an unreadable file is never mistaken for a clean default config.
    #[must_use]
    pub fn from_ini(ini: &Ini, read_warning: Option<String>) -> Self {
        let mut cfg = Self::default();
        let mut warnings: Vec<String> = read_warning.into_iter().collect();
        {
            let p = &mut cfg.params;
            set_int(ini, "low", &mut p.low, &mut warnings);
            set_int(
                ini,
                "skin_gate_hyst_c",
                &mut p.skin_gate_hyst_c,
                &mut warnings,
            );
            set_u64(ini, "interval", &mut p.interval, &mut warnings);
            set_u64(ini, "gap_reset", &mut p.gap_reset, &mut warnings);
            set_u64(ini, "reassert_cool", &mut p.reassert_cool, &mut warnings);
            set_u64(ini, "reassert_quiet", &mut p.reassert_quiet, &mut warnings);
            set_u64(ini, "pl_reassert", &mut p.pl_reassert, &mut warnings);
            set_u64(
                ini,
                "pl_step_interval",
                &mut p.pl_step_interval,
                &mut warnings,
            );
            set_int(ini, "die_reflex_c", &mut p.die_reflex_c, &mut warnings);
            if let Some(raw) = ini.get("governor", "bootstrap_at") {
                if raw.trim().is_empty() {
                    // Explicitly empty = disable cold-boot compensation.
                    p.bootstrap_at = Vec::new();
                } else {
                    match parse_list(raw) {
                        Some(list) => p.bootstrap_at = list,
                        None => warnings.push(format!(
                            "[governor] bootstrap_at={raw:?} is not a list of integers; \
                             keeping {:?}",
                            p.bootstrap_at
                        )),
                    }
                }
            }
        }
        if let Some(v) = ini.get("governor", "socket") {
            cfg.socket = PathBuf::from(v);
        }
        if let Some(v) = ini.get("governor", "intent_file") {
            cfg.intent_file = PathBuf::from(v);
        }
        if let Some(v) = ini.get("governor", "mode_file") {
            cfg.mode_file = PathBuf::from(v);
        }
        if let Some(v) = ini.get("governor", "turbo_file") {
            cfg.turbo_file = PathBuf::from(v);
        }
        // TASKS S7 / r42 S3: every consumer now follows these paths. `sv-tray` uses the shared
        // loader (`sv_client::config::governor_config`), and `sv-epp.sh`, the soak sampler and
        // the sentinel read the policy through `sv policy`, which loads this same file. The ONE
        // exception is the sentinel's documented emergency fallback: when `sv policy` itself
        // cannot run it reads /var/lib/sv/mode directly, so a non-default `mode_file` still
        // degrades that safety net (and only that).
        if cfg.mode_file != Path::new(DEFAULT_MODE_FILE) {
            warnings.push(format!(
                "[governor] mode_file is not the default: the governor, sv-tray, sv-epp.sh, the \
                 soak sampler and the sentinel's `sv policy` read all follow it, but the \
                 sentinel's emergency direct read (used only when `sv policy` fails) still looks \
                 at {DEFAULT_MODE_FILE}"
            ));
        }
        // TASKS r177: `sv-epp.path` watches the three DEFAULT paths. A custom intent/turbo
        // path still works through the 5 s timer, but the sub-second event trigger is lost --
        // say so instead of leaving the user to discover the extra latency.
        if cfg.intent_file != Path::new(DEFAULT_INTENT_FILE) {
            warnings.push(format!(
                "[governor] intent_file is not the default: sv-epp.path watches \
                 {DEFAULT_INTENT_FILE}, so a tier change on this path only reaches EPP \
                 through the 5 s sv-epp.timer fallback"
            ));
        }
        if cfg.turbo_file != Path::new(DEFAULT_TURBO_FILE) {
            warnings.push(format!(
                "[governor] turbo_file is not the default: sv-epp.path watches \
                 {DEFAULT_TURBO_FILE}, so a turbo change on this path only reaches EPP \
                 through the 5 s sv-epp.timer fallback"
            ));
        }
        set_bool(ini, "pl_per_tier", &mut cfg.pl_per_tier, &mut warnings);
        set_bool(
            ini,
            "fan_continuous",
            &mut cfg.fan_continuous,
            &mut warnings,
        );
        // Retired knobs (2026-11-05). The temperature hysteresis and the skin band/ambient bias
        // were retired with the cold timer and the continuous-fan redesign. Accept the keys so an
        // existing /etc/sv.conf keeps loading, but do not store or read them; say so once.
        // `low`, `skin_gate_c` and `skin_gate_hyst_c` are live and deliberately NOT in the list.
        for key in RETIRED_KEYS {
            if ini.get("governor", key).is_some() {
                warnings.push(format!(
                    "[governor] {key} is retired and has no effect (the hysteresis and the \
                     skin band/ambient bias were removed; the fan loop and the skin red line \
                     own the hot side)"
                ));
            }
        }
        // A key the loader never reads is worse than a typo: the operator believes it is in
        // effect. Name it once (TASKS S5).
        for key in ini.keys("governor") {
            if KNOWN_GOVERNOR_KEYS.contains(&key) || RETIRED_KEYS.contains(&key) {
                continue;
            }
            warnings.push(format!(
                "[governor] {key} is not a recognised option and has no effect"
            ));
        }

        cfg.fan_duty_min = get_u8(ini, "fan_duty_min", cfg.fan_duty_min, &mut warnings);
        cfg.fan_duty_max = get_u8(ini, "fan_duty_max", cfg.fan_duty_max, &mut warnings);
        cfg.fan_kp_pct_c = get_i32(ini, "fan_kp_pct_c", cfg.fan_kp_pct_c, &mut warnings);
        cfg.fan_ki_centi_pct_c = get_i32(
            ini,
            "fan_ki_centi_pct_c",
            cfg.fan_ki_centi_pct_c,
            &mut warnings,
        );
        cfg.fan_release_bleed_centi_pct = get_u16(
            ini,
            "fan_release_bleed_centi_pct",
            cfg.fan_release_bleed_centi_pct,
            &mut warnings,
        );
        cfg.fan_rate_pct = get_u8(ini, "fan_rate_pct", cfg.fan_rate_pct, &mut warnings);
        cfg.fan_target_c = get_i32(ini, "fan_target_c", cfg.fan_target_c, &mut warnings);
        cfg.fan_target_c_performance = get_i32(
            ini,
            "fan_target_c_performance",
            cfg.fan_target_c_performance,
            &mut warnings,
        );
        cfg.fan_target_c_balanced = get_i32(
            ini,
            "fan_target_c_balanced",
            cfg.fan_target_c_balanced,
            &mut warnings,
        );
        cfg.fan_target_idle_c = get_i32(
            ini,
            "fan_target_idle_c",
            cfg.fan_target_idle_c,
            &mut warnings,
        );
        cfg.fan_idle_power_w =
            get_f64(ini, "fan_idle_power_w", cfg.fan_idle_power_w, &mut warnings);
        cfg.fan_load_power_w =
            get_f64(ini, "fan_load_power_w", cfg.fan_load_power_w, &mut warnings);
        cfg.fan_load_dwell_s = get_u16(
            ini,
            "fan_load_dwell_s",
            cfg.fan_load_dwell_s as u16,
            &mut warnings,
        ) as u64;
        cfg.fan_idle_dwell_s = get_u16(
            ini,
            "fan_idle_dwell_s",
            cfg.fan_idle_dwell_s as u16,
            &mut warnings,
        ) as u64;
        cfg.fan_load_kick_pct = get_u8(
            ini,
            "fan_load_kick_pct",
            cfg.fan_load_kick_pct,
            &mut warnings,
        );
        cfg.fan_deadband_c = get_i32(ini, "fan_deadband_c", cfg.fan_deadband_c, &mut warnings);
        cfg.fan_die_target_c =
            get_i32(ini, "fan_die_target_c", cfg.fan_die_target_c, &mut warnings);
        cfg.fan_die_scale = get_i32(ini, "fan_die_scale", cfg.fan_die_scale, &mut warnings);
        set_bool(ini, "skin_trust", &mut cfg.skin_trust, &mut warnings);
        set_bool(ini, "vendor_perf", &mut cfg.vendor_perf, &mut warnings);
        cfg.vendor_min_busy_pct = get_u8(
            ini,
            "vendor_min_busy_pct",
            cfg.vendor_min_busy_pct,
            &mut warnings,
        );
        cfg.vendor_vr_fallback_c = get_i32(
            ini,
            "vendor_vr_fallback_c",
            cfg.vendor_vr_fallback_c,
            &mut warnings,
        );
        if let Some(raw) = ini.get("governor", "skin_gate_c") {
            let raw = raw.trim();
            if raw.is_empty() {
                cfg.params.skin_gate_c = None;
            } else {
                match raw.parse::<i32>() {
                    Ok(v) => cfg.params.skin_gate_c = Some(v),
                    Err(_) => {
                        let current = cfg
                            .params
                            .skin_gate_c
                            .map_or("off".to_owned(), |g| format!("{g}C"));
                        warnings.push(format!(
                            "[governor] skin_gate_c={raw:?} is not an integer; keeping {current}"
                        ));
                    }
                }
            }
        }
        if let Some(v) = ini.get("governor", "heartbeat") {
            cfg.heartbeat = Some(PathBuf::from(v));
        }
        if let Some(raw) = ini.get("governor", "pl_watts") {
            let raw = raw.trim();
            if raw.is_empty() {
                // Explicitly empty = PL control off (the default).
                cfg.pl_watts = None;
            } else {
                match raw.parse::<u8>() {
                    Ok(v) => cfg.pl_watts = Some(v),
                    Err(_) => warnings.push(format!(
                        "[governor] pl_watts={raw:?} is not an integer 0-255; \
                         keeping PL control off"
                    )),
                }
            }
        }
        set_bool(ini, "dry_run", &mut cfg.dry_run, &mut warnings);
        cfg.warnings = warnings;
        cfg
    }

    /// The continuous-fan target for an EFFECTIVE tier (round 33.1 S2).
    ///
    /// `performance` and AC `balanced` have their own targets (32 °C, measured: cooler VR, no
    /// trust false trips); `power-saver` keeps the global target, which is also what battery
    /// folds to (`effective_tier`), so idle/battery noise is unchanged.
    #[must_use]
    pub fn fan_target_for(&self, tier: crate::Spp) -> i32 {
        match tier {
            crate::Spp::Performance => self.fan_target_c_performance,
            crate::Spp::Balanced => self.fan_target_c_balanced,
            crate::Spp::PowerSaver => self.fan_target_c,
        }
    }

    /// Validate the loaded configuration. Returns every problem found.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = self.params.validate().err().unwrap_or_default();
        if self.socket.as_os_str().is_empty() {
            errors.push("socket path must not be empty".to_owned());
        }
        if matches!(&self.heartbeat, Some(p) if p.as_os_str().is_empty()) {
            errors.push("heartbeat path must not be empty when set".to_owned());
        }
        if let Some(watts) = self.pl_watts {
            // Refuse at startup rather than clamp at write time: a limit outside
            // the measured envelope is an operator mistake, and the governor
            // must not "helpfully" do something else with the machine's power.
            if let Err(e) = PowerLimits::new(watts, watts) {
                errors.push(format!("[governor] pl_watts={watts} is invalid: {e}"));
            }
        }
        if self.pl_per_tier && self.pl_watts.is_some() {
            errors.push(
                "[governor] pl_per_tier is mutually exclusive with pl_watts: \
                 both would drive 0xCA/0xCB"
                    .to_owned(),
            );
        }
        // TASKS r41 S8: the vendor path leaves 0xFF for the tier envelope (`eco -> 17/20`).
        // Without `pl_per_tier` there is no envelope to re-assert, so the exit would leave the
        // firmware's eco (~10 W) or 0xFF in force indefinitely. Refuse the combination at
        // startup rather than run a policy with no way back.
        if self.vendor_min_busy_pct > 100 {
            errors.push(format!(
                "[governor] vendor_min_busy_pct must be 0-100, got {}",
                self.vendor_min_busy_pct
            ));
        }
        if self.vendor_perf && !self.pl_per_tier {
            errors.push(
                "[governor] vendor_perf requires pl_per_tier: leaving vendor perf has no tier \
                 envelope to re-assert (the exit would stay at the firmware's eco/0xFF)"
                    .to_owned(),
            );
        }
        // TASKS S6: the continuous fan is a control loop; a single typo here can stop the fan
        // (`rate=0`), make every write be refused (`duty_max>100`), or pin the duty
        // (`min>max`). Refuse at startup instead of discovering it on a hot machine.
        if !(0..=100).contains(&self.fan_kp_pct_c) {
            errors.push(format!(
                "[governor] fan_kp_pct_c={} must be in 0..=100 (duty-% per degree; a larger \
                 gain is a typo, not tuning)",
                self.fan_kp_pct_c
            ));
        }
        if !(0..=10_000).contains(&self.fan_ki_centi_pct_c) {
            errors.push(format!(
                "[governor] fan_ki_centi_pct_c={} must be in 0..=10000",
                self.fan_ki_centi_pct_c
            ));
        }
        if self.fan_release_bleed_centi_pct > 10_000 {
            errors.push(format!(
                "[governor] fan_release_bleed_centi_pct={} must be <= 10000",
                self.fan_release_bleed_centi_pct
            ));
        }
        if !(1..=100).contains(&self.fan_rate_pct) {
            errors.push(format!(
                "[governor] fan_rate_pct={} must be in 1..=100",
                self.fan_rate_pct
            ));
        }
        // TASKS r36 S1: the idle gate must be sane, or the fan either never releases or never
        // comes back. The idle target must sit ABOVE the load targets -- that is the whole
        // point (the cold-side bleed only runs while the skin is below the target).
        if !(1..=60).contains(&self.fan_target_idle_c) {
            errors.push(format!(
                "[governor] fan_target_idle_c={} must be in 1..=60 C",
                self.fan_target_idle_c
            ));
        }
        if self.fan_target_idle_c <= self.fan_target_c_balanced
            || self.fan_target_idle_c <= self.fan_target_c_performance
        {
            errors.push(format!(
                "[governor] fan_target_idle_c={} must be ABOVE the load targets ({}/{}) or the \
                 idle bleed can never trigger",
                self.fan_target_idle_c, self.fan_target_c_balanced, self.fan_target_c_performance
            ));
        }
        if !(self.fan_idle_power_w >= 0.0 && self.fan_idle_power_w < self.fan_load_power_w) {
            errors.push(format!(
                "[governor] fan_idle_power_w={} must be < fan_load_power_w={} (otherwise the gate \
                 is ambiguous)",
                self.fan_idle_power_w, self.fan_load_power_w
            ));
        }
        if self.fan_idle_dwell_s == 0 || self.fan_idle_dwell_s > 600 {
            errors.push(format!(
                "[governor] fan_idle_dwell_s={} must be in 1..=600 s",
                self.fan_idle_dwell_s
            ));
        }
        if self.fan_load_dwell_s > 600 {
            errors.push(format!(
                "[governor] fan_load_dwell_s={} must be <= 600 s",
                self.fan_load_dwell_s
            ));
        }
        if self.fan_load_kick_pct > 100 {
            errors.push(format!(
                "[governor] fan_load_kick_pct={} must be <= 100",
                self.fan_load_kick_pct
            ));
        }
        if !(0..=10).contains(&self.fan_deadband_c) {
            errors.push(format!(
                "[governor] fan_deadband_c={} must be in 0..=10 C",
                self.fan_deadband_c
            ));
        }
        if !(1..=100).contains(&self.fan_die_scale) {
            errors.push(format!(
                "[governor] fan_die_scale={} must be in 1..=100",
                self.fan_die_scale
            ));
        }
        if self.fan_duty_max > 100 {
            errors.push(format!(
                "[governor] fan_duty_max={} must be <= 100 (FanSpeed refuses anything higher)",
                self.fan_duty_max
            ));
        }
        if self.fan_duty_min > self.fan_duty_max {
            errors.push(format!(
                "[governor] fan_duty_min={} must be <= fan_duty_max={} (otherwise the duty is \
                 pinned)",
                self.fan_duty_min, self.fan_duty_max
            ));
        }
        if !(5..=60).contains(&self.fan_target_c) {
            errors.push(format!(
                "[governor] fan_target_c={} must be in 5..=60 C",
                self.fan_target_c
            ));
        }
        if !(5..=60).contains(&self.fan_target_c_performance) {
            errors.push(format!(
                "[governor] fan_target_c_performance={} must be in 5..=60 C",
                self.fan_target_c_performance
            ));
        }
        if !(5..=60).contains(&self.fan_target_c_balanced) {
            errors.push(format!(
                "[governor] fan_target_c_balanced={} must be in 5..=60 C",
                self.fan_target_c_balanced
            ));
        }
        if !(60..=110).contains(&self.fan_die_target_c) {
            errors.push(format!(
                "[governor] fan_die_target_c={} must be in 60..=110 C",
                self.fan_die_target_c
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Runtime knobs from the command line override the file.
    pub fn apply_cli(
        &mut self,
        dry_run: bool,
        socket: Option<PathBuf>,
        heartbeat: Option<PathBuf>,
        once: bool,
    ) {
        if dry_run {
            self.dry_run = true;
        }
        if let Some(socket) = socket {
            self.socket = socket;
        }
        if let Some(heartbeat) = heartbeat {
            self.heartbeat = Some(heartbeat);
        }
        if once {
            self.once = true;
        }
    }
}

fn set_int(ini: &Ini, key: &str, field: &mut i32, warnings: &mut Vec<String>) {
    if let Some(raw) = ini.get("governor", key) {
        match raw.trim().parse::<i32>() {
            Ok(v) => *field = v,
            Err(_) => warnings.push(format!(
                "[governor] {key}={raw:?} is not an integer; keeping {field}"
            )),
        }
    }
}

fn set_u64(ini: &Ini, key: &str, field: &mut u64, warnings: &mut Vec<String>) {
    if let Some(raw) = ini.get("governor", key) {
        match raw.trim().parse::<u64>() {
            Ok(v) => *field = v,
            Err(_) => warnings.push(format!(
                "[governor] {key}={raw:?} is not a non-negative integer; keeping {field}"
            )),
        }
    }
}

/// Read an optional integer, keeping `default` and warning on a typo.
fn get_i32(ini: &Ini, key: &str, default: i32, warnings: &mut Vec<String>) -> i32 {
    match ini.get("governor", key) {
        None => default,
        Some(raw) => match raw.trim().parse::<i32>() {
            Ok(v) => v,
            Err(_) => {
                warnings.push(format!(
                    "[governor] {key}={raw:?} is not an integer; keeping {default}"
                ));
                default
            }
        },
    }
}

/// Read an optional byte-sized integer, keeping `default` and warning on a typo.
fn get_u8(ini: &Ini, key: &str, default: u8, warnings: &mut Vec<String>) -> u8 {
    match ini.get("governor", key) {
        None => default,
        Some(raw) => match raw.trim().parse::<u8>() {
            Ok(v) => v,
            Err(_) => {
                warnings.push(format!(
                    "[governor] {key}={raw:?} is not an integer 0-255; keeping {default}"
                ));
                default
            }
        },
    }
}

/// Read an optional float, keeping `default` and warning on a typo.
fn get_f64(ini: &Ini, key: &str, default: f64, warnings: &mut Vec<String>) -> f64 {
    match ini.get("governor", key) {
        None => default,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(v) => v,
            Err(_) => {
                warnings.push(format!(
                    "[governor] {key}={raw:?} is not a number; keeping {default}"
                ));
                default
            }
        },
    }
}

/// Read an optional unsigned integer up to 65535, keeping `default` and warning on a typo.
fn get_u16(ini: &Ini, key: &str, default: u16, warnings: &mut Vec<String>) -> u16 {
    match ini.get("governor", key) {
        None => default,
        Some(raw) => match raw.trim().parse::<u16>() {
            Ok(v) => v,
            Err(_) => {
                warnings.push(format!(
                    "[governor] {key}={raw:?} is not an integer 0-65535; keeping {default}"
                ));
                default
            }
        },
    }
}

/// Parse a boolean config value: one dialect for `sv` and `sv-hw` (TASKS S10).
///
/// An empty value is an **error, not `false`**. It used to fall into the same arm as `false`
/// for three keys, so `skin_trust =` (a line half-deleted by hand) silently turned the skin
/// safety net off. The caller keeps the current default and warns instead.
///
/// # Errors
/// Returns the reason when the value is empty or not a boolean spelling.
pub fn parse_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        "" => Err("is empty (an empty value keeps the current default)".to_owned()),
        other => Err(format!("{other:?} is not a boolean")),
    }
}

/// Apply a boolean key, keeping the current value and warning on anything unusable.
fn set_bool(ini: &Ini, key: &str, field: &mut bool, warnings: &mut Vec<String>) {
    let Some(raw) = ini.get("governor", key) else {
        return;
    };
    match parse_bool(raw) {
        Ok(value) => *field = value,
        Err(reason) => warnings.push(format!(
            "[governor] {key}={raw:?} {reason}; keeping {field}"
        )),
    }
}

fn parse_list(s: &str) -> Option<Vec<u64>> {
    let mut out = Vec::new();
    for part in s.split([',', ' ', '\t']).filter(|p| !p.is_empty()) {
        out.push(part.trim().parse().ok()?);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TASKS r114 T177: a non-default intent/turbo path is legal but loses the `sv-epp.path`
    /// event trigger (the 5 s timer is the remaining backstop). The warning must name the key
    /// and the watched default.
    #[test]
    fn custom_intent_and_turbo_paths_are_warned_about() {
        let cfg = parse_shipped("[governor]\nintent_file=/tmp/x/tier\nturbo_file=/tmp/x/turbo\n");
        let warnings = cfg.warnings.join("\n");
        assert!(
            warnings.contains("intent_file is not the default"),
            "{warnings}"
        );
        assert!(
            warnings.contains("turbo_file is not the default"),
            "{warnings}"
        );
        assert!(warnings.contains("sv-epp.path"), "{warnings}");
        assert!(warnings.contains("5 s sv-epp.timer"), "{warnings}");
        assert_eq!(cfg.intent_file, Path::new("/tmp/x/tier"));
        assert_eq!(cfg.turbo_file, Path::new("/tmp/x/turbo"));
    }

    /// TASKS C4: a fresh install must run the MEASURED loop, not the conservative program
    /// default. These are the production values `/etc/sv.conf` carries on the CF-SV1.
    #[test]
    fn the_shipped_config_is_the_production_control_law() {
        let cfg = shipped();
        assert!(
            cfg.fan_continuous,
            "the continuous fan is what production runs"
        );
        assert!(
            cfg.pl_per_tier,
            "the per-tier envelope is what production runs"
        );
        assert_eq!(cfg.fan_kp_pct_c, 6);
        assert_eq!(cfg.fan_ki_centi_pct_c, 20);
        assert_eq!(cfg.fan_target_c, 34);
        assert_eq!(cfg.fan_target_c_performance, 28);
        assert_eq!(cfg.fan_target_c_balanced, 28);
        assert_eq!(cfg.fan_release_bleed_centi_pct, 500);
        assert!(cfg.skin_trust);
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
    }

    /// Round 33.1 S2: the target follows the EFFECTIVE tier; battery folds to power-saver, so
    /// it keeps the global target (the idle/battery noise is not re-tuned).
    /// TASKS r36 S1: the idle gate's shipped values and its one hard invariant (the idle
    /// target must sit ABOVE the load targets, or the idle bleed can never trigger).
    #[test]
    fn the_idle_gate_is_shipped_sane() {
        let cfg = shipped();
        assert_eq!(cfg.fan_target_idle_c, 34);
        assert_eq!(cfg.fan_idle_power_w, 7.0);
        assert_eq!(cfg.fan_load_power_w, 10.0);
        assert_eq!(cfg.fan_idle_dwell_s, 30);
        assert_eq!(cfg.fan_load_dwell_s, 5);
        assert_eq!(cfg.fan_load_kick_pct, 30);
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());

        let bad = GovernorConfig {
            fan_target_idle_c: 28,
            ..shipped()
        };
        let errs = bad.validate().unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("fan_target_idle_c")),
            "{errs:?}"
        );
        let bad = GovernorConfig {
            fan_idle_power_w: 12.0,
            ..shipped()
        };
        assert!(bad.validate().is_err(), "idle >= load must be refused");
    }

    /// TASKS r114 T174: `fan_die_scale=0` trips the 1..=100 rule; it must not also produce a
    /// second, redundant message (the old `== 0` check did).
    #[test]
    fn a_zero_die_scale_is_reported_once() {
        let bad = GovernorConfig {
            fan_die_scale: 0,
            ..shipped()
        };
        let errs = bad.validate().unwrap_err();
        let die: Vec<&String> = errs
            .iter()
            .filter(|error| error.contains("fan_die_scale"))
            .collect();
        assert_eq!(die.len(), 1, "{errs:?}");
        assert!(die[0].contains("1..=100"), "{errs:?}");
    }

    /// TASKS r41 S8: `vendor_perf` without the per-tier envelope has no exit. Refuse it at
    /// startup instead of running a policy whose way back is the firmware's own table.
    #[test]
    fn vendor_perf_without_the_tier_envelope_is_refused() {
        let ok = GovernorConfig {
            vendor_perf: true,
            ..shipped()
        };
        assert!(ok.validate().is_ok(), "{:?}", ok.validate());

        let bad = GovernorConfig {
            vendor_perf: true,
            pl_per_tier: false,
            ..shipped()
        };
        let errs = bad.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("vendor_perf requires pl_per_tier")),
            "{errs:?}"
        );
    }

    #[test]
    fn the_fan_target_follows_the_effective_tier() {
        let cfg = parse_shipped(include_str!("../../../systemd/sv.conf.example"));
        assert_eq!(cfg.fan_target_for(crate::Spp::Performance), 28);
        assert_eq!(cfg.fan_target_for(crate::Spp::Balanced), 28);
        assert_eq!(cfg.fan_target_for(crate::Spp::PowerSaver), 34);
        // A battery run folds to power-saver before this call, so 34 is the battery target.
        assert_eq!(
            cfg.fan_target_for(crate::effective_tier(
                crate::Spp::Performance,
                true,
                crate::ControlMode::Sv
            )),
            34
        );
    }

    /// Every key in the shipped example must be one the parser knows: a documented knob that
    /// silently does nothing is worse than no knob (TASKS S5/C4).
    #[test]
    fn every_shipped_key_is_recognised() {
        let ini = Ini::parse(include_str!("../../../systemd/sv.conf.example"));
        for key in ini.keys("governor") {
            assert!(
                KNOWN_GOVERNOR_KEYS.contains(&key) || RETIRED_KEYS.contains(&key),
                "the example documents an unknown key: {key}"
            );
        }
        let cfg = parse_shipped(include_str!("../../../systemd/sv.conf.example"));
        assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
    }
}
