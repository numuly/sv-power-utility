//! Configuration (DESIGN.md §4.6).
//!
//! The recommended default is to keep reading `/etc/panafanpwrd.conf` so the
//! governor's tunables live beside the executor's, in an `[governor]` section.
//! We hand-write a tiny INI reader because the offline registry has no
//! `rust-ini`; configparser's surface we need is small (sections, `key = value`,
//! `#`/`;` comments including inline, integer/list/bool values).

use sv_core::{Params, PlControl, PowerLimits};

// Re-exported so callers (and the ported tests) keep naming `sv::config::Ini`.
use std::path::{Path, PathBuf};
pub use sv_core::Ini;

/// Default config path (shared with the upstream executor).
pub const DEFAULT_CONFIG: &str = "/etc/panafanpwrd.conf";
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
/// (`panafanpwr`)-writable so the unprivileged panel can express an intent without a
/// second channel to the executor.
pub const DEFAULT_INTENT_FILE: &str = "/var/lib/sv/tier";

/// Where the "control mode" is read from each tick (TASKS A). `system` hands the fan, PL and
/// EPP back to the firmware/PPD; `sv` runs the closed loop. Written by the tray / `sv mode`.
pub const DEFAULT_MODE_FILE: &str = "/var/lib/sv/mode";

/// The control mode (TASKS A): who owns the fan, PL and EPP. `System` returns everything to the
/// firmware / PPD; `Sv` is the closed loop. Absent or unknown mode text is treated as `Sv` by
/// the governor, so a fresh machine keeps the current behaviour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Hand the fan, PL and EPP back to the firmware / PPD (the neutral state).
    System,
    /// The SV closed loop owns the fan, PL and EPP.
    Sv,
}

impl Mode {
    /// The wire/display name (`system` | `sv`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Mode::System => "system",
            Mode::Sv => "sv",
        }
    }

    /// Parse the mode file's text; `None` for anything that is not exactly `system`/`sv`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "system" => Some(Mode::System),
            "sv" => Some(Mode::Sv),
            _ => None,
        }
    }
}

impl Default for Mode {
    /// The safe default for a fresh install: hand everything back to the firmware (`system`)
    /// until the user explicitly asks for the closed loop (TASKS T1).
    fn default() -> Self {
        Mode::System
    }
}

/// Everything the governor needs to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GovernorConfig {
    pub params: Params,
    pub socket: PathBuf,
    /// Where the user's tier (policy preset) is read from each tick (TASKS T3).
    ///
    /// The panel writes this file; the governor turns the tier into its own decision. The
    /// panel never writes the executor directly, so there is exactly one strategy source.
    pub intent_file: PathBuf,
    /// Where the control mode (`system`/`sv`) is read from each tick (TASKS A). Missing or
    /// empty = `sv` (the closed loop), so a fresh machine keeps the current behaviour.
    pub mode_file: PathBuf,
    /// Where to read an ambient/chassis temperature from, if any (risk R6/R8). `None` = no
    /// ambient input, so the tier target is not biased by the environment.
    pub ambient_sysfs: Option<std::path::PathBuf>,
    /// Shadow mode: decide but never write (DESIGN.md §6 Phase 2).
    pub dry_run: bool,
    /// Optional cap on ticks, for `--once`/tests.
    pub max_ticks: Option<u64>,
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
    /// Closed-loop PL control (ROADMAP Stage B). `None` = no loop.
    ///
    /// Set by `pl_target_c` plus optional overrides; the loop then *derives* PL from
    /// the measured temperature instead of holding a fixed cap. Mutually exclusive
    /// with [`Self::pl_watts`] (a fixed cap and a loop would fight over the same
    /// register), which [`Self::validate`] enforces.
    pub pl_control: Option<PlControl>,
    /// Per-tier PL envelope (SKIN-THERMAL §12.1-4): when true the power cap IS the tier's
    /// envelope (10/15/20 W), so the tiers differ in watts and the VR/die constraint gets an
    /// actuator. Off by default; mutually exclusive with `pl_watts` and `pl_control`.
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
    pub fan_rate_pct: u8,
    /// The fan controller's skin target in °C.
    pub fan_target_c: i32,
    /// Hold the fan duty while the error is within this many °C (stops target chatter).
    pub fan_deadband_c: i32,
    /// The fan controller's die target/scale (the fast term).
    pub fan_die_target_c: i32,
    pub fan_die_scale: i32,
    /// Trust the EC skin readings only while the validity votes pass (SKIN-THERMAL §9.1). On a
    /// lost vote the fan falls back to the die-based conservative envelope. ON by default: a
    /// safety net that is off when it matters is not a safety net.
    pub skin_trust: bool,
    /// Non-fatal parse problems collected during [`GovernorConfig::load`]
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
            ambient_sysfs: None,
            dry_run: false,
            max_ticks: None,
            heartbeat: None,
            pl_watts: None,
            pl_control: None,
            pl_per_tier: false,
            fan_continuous: false,
            fan_duty_min: 0,
            fan_duty_max: 100,
            fan_kp_pct_c: 4,
            fan_rate_pct: 5,
            fan_target_c: 41,
            fan_deadband_c: 1,
            fan_die_target_c: 88,
            fan_die_scale: 5,
            skin_trust: true,
            warnings: Vec::new(),
        }
    }
}

// The INI parser lives in `sv_core::ini` (shared with `sv-hw`, so the config
// surfaces cannot drift into three dialects). Only the file read stays here, because
// `sv-core`'s contract forbids filesystem access.

/// Read an INI file into the shared parser.
#[must_use]
pub fn load_ini(path: &Path) -> Ini {
    match std::fs::read_to_string(path) {
        Ok(text) => Ini::parse(&text),
        Err(_) => Ini::default(),
    }
}

// Remove `#`/`;` comments, including inline ones preceded by whitespace, moved with the
// parser into `sv_core::ini` (which is why this is a plain comment, not a doc one).

impl GovernorConfig {
    /// Load governor tunables from an INI file, falling back to defaults.
    ///
    /// Values that are present but unparseable keep their default and record a
    /// warning (visible via [`GovernorConfig::warnings`]); semantic mistakes are
    /// caught by [`GovernorConfig::validate`].
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let ini = load_ini(path);
        let mut cfg = Self::default();
        let mut warnings = Vec::new();
        {
            let p = &mut cfg.params;
            set_int(&ini, "high", &mut p.high, &mut warnings);
            set_int(&ini, "low", &mut p.low, &mut warnings);
            set_int(&ini, "reset_band", &mut p.reset_band, &mut warnings);
            set_u64(&ini, "quiet_hold", &mut p.quiet_hold, &mut warnings);
            set_u64(&ini, "interval", &mut p.interval, &mut warnings);
            set_u64(&ini, "gap_reset", &mut p.gap_reset, &mut warnings);
            set_u64(&ini, "reassert_cool", &mut p.reassert_cool, &mut warnings);
            set_u64(&ini, "reassert_quiet", &mut p.reassert_quiet, &mut warnings);
            set_u64(&ini, "pl_reassert", &mut p.pl_reassert, &mut warnings);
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
        if let Some(raw) = ini.get("governor", "skin_first") {
            let raw = raw.trim().to_ascii_lowercase();
            match raw.as_str() {
                "" | "false" | "0" | "no" | "off" => cfg.params.skin_first = false,
                "true" | "1" | "yes" | "on" => cfg.params.skin_first = true,
                _ => warnings.push(format!(
                    "[governor] skin_first={raw:?} is not a boolean; keeping it off"
                )),
            }
        }
        if let Some(v) = ini.get("governor", "ambient_sysfs") {
            let v = v.trim();
            cfg.ambient_sysfs = if v.is_empty() {
                None
            } else {
                Some(PathBuf::from(v))
            };
        }
        cfg.params.ambient_gain_pct = get_i32(
            &ini,
            "ambient_gain_pct",
            cfg.params.ambient_gain_pct,
            &mut warnings,
        );
        cfg.params.ambient_ref_c = get_i32(
            &ini,
            "ambient_ref_c",
            cfg.params.ambient_ref_c,
            &mut warnings,
        );
        if let Some(raw) = ini.get("governor", "pl_per_tier") {
            let raw = raw.trim().to_ascii_lowercase();
            match raw.as_str() {
                "" | "false" | "0" | "no" | "off" => cfg.pl_per_tier = false,
                "true" | "1" | "yes" | "on" => cfg.pl_per_tier = true,
                _ => warnings.push(format!(
                    "[governor] pl_per_tier={raw:?} is not a boolean; keeping it off"
                )),
            }
        }
        if let Some(raw) = ini.get("governor", "fan_continuous") {
            let raw = raw.trim().to_ascii_lowercase();
            match raw.as_str() {
                "" | "false" | "0" | "no" | "off" => cfg.fan_continuous = false,
                "true" | "1" | "yes" | "on" => cfg.fan_continuous = true,
                _ => warnings.push(format!(
                    "[governor] fan_continuous={raw:?} is not a boolean; keeping it off"
                )),
            }
        }
        cfg.fan_duty_min = get_u8(&ini, "fan_duty_min", cfg.fan_duty_min, &mut warnings);
        cfg.fan_duty_max = get_u8(&ini, "fan_duty_max", cfg.fan_duty_max, &mut warnings);
        cfg.fan_kp_pct_c = get_i32(&ini, "fan_kp_pct_c", cfg.fan_kp_pct_c, &mut warnings);
        cfg.fan_rate_pct = get_u8(&ini, "fan_rate_pct", cfg.fan_rate_pct, &mut warnings);
        cfg.fan_target_c = get_i32(&ini, "fan_target_c", cfg.fan_target_c, &mut warnings);
        cfg.fan_deadband_c = get_i32(&ini, "fan_deadband_c", cfg.fan_deadband_c, &mut warnings);
        cfg.fan_die_target_c = get_i32(
            &ini,
            "fan_die_target_c",
            cfg.fan_die_target_c,
            &mut warnings,
        );
        cfg.fan_die_scale = get_i32(&ini, "fan_die_scale", cfg.fan_die_scale, &mut warnings);
        if let Some(raw) = ini.get("governor", "skin_trust") {
            let raw = raw.trim().to_ascii_lowercase();
            match raw.as_str() {
                "" | "false" | "0" | "no" | "off" => cfg.skin_trust = false,
                "true" | "1" | "yes" | "on" => cfg.skin_trust = true,
                _ => warnings.push(format!(
                    "[governor] skin_trust={raw:?} is not a boolean; keeping {}",
                    cfg.skin_trust
                )),
            }
        }
        if let Some(raw) = ini.get("governor", "skin_gate_c") {
            let raw = raw.trim();
            if raw.is_empty() {
                cfg.params.skin_gate_c = None;
            } else {
                match raw.parse::<i32>() {
                    Ok(v) => cfg.params.skin_gate_c = Some(v),
                    Err(_) => warnings.push(format!(
                        "[governor] skin_gate_c={raw:?} is not an integer; keeping the skin gate off"
                    )),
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
        if let Some(raw) = ini.get("governor", "pl_target_c") {
            let raw = raw.trim();
            if raw.is_empty() {
                cfg.pl_control = None; // explicitly empty = loop off
            } else {
                match raw.parse::<i32>() {
                    Ok(target_c) => {
                        cfg.pl_control = Some(PlControl {
                            target_c,
                            deadband_c: get_i32(&ini, "pl_deadband_c", 1, &mut warnings),
                            max_step_w: get_u8(&ini, "pl_max_step_w", 1, &mut warnings),
                            ceiling_c: get_i32(&ini, "pl_ceiling_c", 85, &mut warnings),
                            baseline_w: get_u8(&ini, "pl_baseline_w", 10, &mut warnings),
                        });
                    }
                    Err(_) => warnings.push(format!(
                        "[governor] pl_target_c={raw:?} is not an integer; \
                         keeping closed-loop PL off"
                    )),
                }
            }
        }
        if let Some(v) = ini.get("governor", "dry_run") {
            match parse_bool(v) {
                Some(b) => cfg.dry_run = b,
                None => warnings.push(format!(
                    "[governor] dry_run={v:?} is not a boolean; keeping {}",
                    cfg.dry_run
                )),
            }
        }
        cfg.warnings = warnings;
        cfg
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
        if self.pl_per_tier && (self.pl_watts.is_some() || self.pl_control.is_some()) {
            errors.push(
                "[governor] pl_per_tier is mutually exclusive with pl_watts / pl_target_c: \
                 they would all drive 0xCA/0xCB"
                    .to_owned(),
            );
        }
        if self.pl_watts.is_some() && self.pl_control.is_some() {
            errors.push(
                "[governor] pl_watts (a fixed cap) and pl_target_c (a closed loop) are \
                 mutually exclusive: they would both drive 0xCA/0xCB"
                    .to_owned(),
            );
        }
        if let Some(control) = self.pl_control {
            if let Err(more) = control.validate() {
                errors.extend(more);
            }
            // A target the envelope cannot reach would saturate silently, so say so at
            // startup. Reachability is load-dependent (measured 40-60 C at full load,
            // ROADMAP §10), so this only rejects the clearly hopeless.
            if control.target_c < 35 {
                errors.push(format!(
                    "[governor] pl_target_c={} is below the measured reachable range \
                     (full load floors around 40 C); the loop would sit at the floor",
                    control.target_c
                ));
            }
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
            self.max_ticks = Some(1);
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

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_list(s: &str) -> Option<Vec<u64>> {
    let mut out = Vec::new();
    for part in s.split([',', ' ', '\t']).filter(|p| !p.is_empty()) {
        out.push(part.trim().parse().ok()?);
    }
    (!out.is_empty()).then_some(out)
}
