//! `sv-hw`'s configuration surface.
//!
//! Deliberately small — exactly the knobs the executor has today — and parsed with
//! `sv_core::Ini`, the same dialect the governor and the upstream daemon read, so the
//! three config surfaces cannot drift into three dialects.
//!
//! **Unknown keys are reported, not ignored.** `sv-hw` is meant to be able to read the
//! deployed `/etc/sv-profiles.conf` as a drop-in, and that file carries options this
//! slice does not implement yet (`platform_id_override`, `experimental`, `report_*`, the
//! `[platform.*]` sections …). Refusing them would make drop-in impossible; silently
//! dropping them would let an operator believe they are in effect. Naming them in
//! `warnings` is the honest middle, and the caller decides whether to care.

use crate::executor::RunMode;
use std::path::{Path, PathBuf};
use sv_core::Ini;
use sv_ipc::typed::ProfileFanConfig;

/// Where the executor looks for its configuration by default.
pub const DEFAULT_PATH: &str = "/etc/sv-hw.conf";
/// The section the executor reads (same name the upstream daemon uses).
const SECTION: &str = "daemon";
/// Keys this slice implements. Anything else in `[daemon]` becomes a warning.
const KNOWN: [&str; 8] = [
    "socket",
    "acpi",
    "log",
    "mode",
    "other_executor_socket",
    "socket_group",
    "run_as",
    "platform_id_override",
];

/// Keys that used to be understood and are now deliberately retired (TASKS S6/F2).
///
/// `ppd` is kept so an existing `/etc/sv-hw.conf` says what happened instead of looking like
/// a typo: the executor no longer observes power-profiles-daemon (the unprivileged side reads
/// it with `busctl`, and PPD never fed a control decision).
const RETIRED: [&str; 1] = ["ppd"];

/// Everything `sv-hw` can be told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub socket: PathBuf,
    pub acpi: PathBuf,
    /// `None` means stderr.
    pub log: Option<PathBuf>,
    pub mode: RunMode,
    /// The OTHER executor's socket. In live mode this is checked at startup: if it
    /// answers, another writer is live and this process must not start (the
    /// single-accessor invariant, enforced rather than documented).
    pub other_executor_socket: PathBuf,
    /// The group the control socket is published to (mode 0660). The governor is not
    /// root: it runs in this group, which is how it reached the deployed executor.
    pub socket_group: String,
    /// The user to drop to once the EC mailbox is open and the socket is published
    /// (ROADMAP §13.4). `None` keeps root; production sets `run_as = sv-hw` and `commit()`
    /// refuses a live executor that would stay root. The historical Python executor ran as
    /// root, which is exactly what this knob exists to stop.
    pub run_as: Option<String>,
    /// TASKS r145 S2: pick `[platform.<id>.profile.*]` by this id instead of the detected
    /// DMI model (a drill/development seam; it does NOT bypass the platform check --
    /// `--force-platform` does that).
    pub platform_id_override: Option<String>,
    /// Options that were present but not implemented (or mistyped).
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            socket: PathBuf::from("/run/sv/control.sock"),
            acpi: PathBuf::from("/proc/acpi/call"),
            log: None,
            mode: RunMode::Shadow,
            // The single-writer guard (§7.1 #2) defaults to the LEGACY executor socket, so
            // live mode always checks it at startup. A leftover/foreign writer there touches
            // the same mailbox, so the default must not be "off". Override with
            // `other_executor_socket` or `--other-socket`.
            other_executor_socket: PathBuf::from("/run/panafanpwr.sock"),
            socket_group: "sv-ctl".to_owned(),
            run_as: None,
            platform_id_override: None,
            warnings: Vec::new(),
        }
    }
}

/// Values given on the command line. Each is `None` unless the operator said it, so a
/// flag always wins over the file regardless of argument order.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    pub socket: Option<PathBuf>,
    pub acpi: Option<PathBuf>,
    pub log: Option<PathBuf>,
    pub mode: Option<RunMode>,
    pub other_socket: Option<PathBuf>,
}

impl Config {
    /// Read a file (missing or unreadable = defaults, which is what the upstream daemon
    /// does too) and apply the command-line overrides on top.
    #[must_use]
    pub fn resolve(path: &Path, overrides: &Overrides) -> Self {
        let mut cfg = Self::from_ini(&load_ini(path));
        if let Some(socket) = &overrides.socket {
            cfg.socket = socket.clone();
        }
        if let Some(acpi) = &overrides.acpi {
            cfg.acpi = acpi.clone();
        }
        if overrides.log.is_some() {
            cfg.log = overrides.log.clone();
        }
        if let Some(mode) = overrides.mode {
            cfg.mode = mode;
        }
        if let Some(other) = &overrides.other_socket {
            cfg.other_executor_socket = other.clone();
        }
        cfg
    }

    #[must_use]
    pub fn from_ini(ini: &Ini) -> Self {
        let mut cfg = Self::default();
        if let Some(v) = ini.get(SECTION, "socket") {
            if !v.is_empty() {
                cfg.socket = PathBuf::from(v);
            }
        }
        if let Some(v) = ini.get(SECTION, "acpi") {
            if !v.is_empty() {
                cfg.acpi = PathBuf::from(v);
            }
        }
        if let Some(v) = ini.get(SECTION, "log") {
            // An explicitly empty value means "stderr", same as absent.
            cfg.log = if v.is_empty() {
                None
            } else {
                Some(PathBuf::from(v))
            };
        }
        if let Some(v) = ini.get(SECTION, "mode") {
            match RunMode::parse(v) {
                Ok(mode) => cfg.mode = mode,
                Err(err) => cfg.warnings.push(format!("[daemon] {err}")),
            }
        }
        for key in RETIRED {
            if ini.get(SECTION, key).is_some() {
                cfg.warnings.push(format!(
                    "[daemon] {key} is retired and has no effect: sv-hw no longer observes \
                     power-profiles-daemon (the unprivileged side reads it with busctl; PPD \
                     never fed a control decision). Remove the key."
                ));
            }
        }
        if let Some(v) = ini.get(SECTION, "other_executor_socket") {
            if !v.is_empty() {
                cfg.other_executor_socket = PathBuf::from(v);
            }
        }
        if let Some(v) = ini.get(SECTION, "socket_group") {
            if !v.is_empty() {
                cfg.socket_group = v.to_owned();
            }
        }
        if let Some(v) = ini.get(SECTION, "run_as") {
            if !v.is_empty() {
                cfg.run_as = Some(v.to_owned());
            }
        }
        if let Some(v) = ini.get(SECTION, "platform_id_override") {
            if !v.is_empty() {
                cfg.platform_id_override = Some(v.to_owned());
            }
        }
        for key in ini.keys(SECTION) {
            if !KNOWN.contains(&key) && !RETIRED.contains(&key) {
                cfg.warnings.push(format!(
                    "[daemon] {key} is not implemented by sv-hw (ignored); this slice reads {}",
                    KNOWN.join(", ")
                ));
            }
        }
        cfg
    }

    /// Refuse to start on a configuration that cannot mean anything.
    ///
    /// # Errors
    /// Returns every problem, not just the first.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.socket.as_os_str().is_empty() {
            errors.push("[daemon] socket must not be empty".to_owned());
        }
        if self.acpi.as_os_str().is_empty() {
            errors.push("[daemon] acpi must not be empty".to_owned());
        }
        // TASKS S11 (round 26): `run_as=root` keeps Uid 0, so the fd drop is a no-op and
        // CapEff stays non-zero. Refuse it loudly instead of pretending to de-privilege.
        if self
            .run_as
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case("root"))
        {
            errors.push(
                "[daemon] run_as=root makes the privilege drop a no-op (CapEff must be 0); \
                 choose an unprivileged user such as sv-hw"
                    .to_owned(),
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Read an INI file into the shared parser (the read stays out of `sv-core`).
fn load_ini(path: &Path) -> Ini {
    match std::fs::read_to_string(path) {
        Ok(text) => Ini::parse(&text),
        // Not-found is the normal "use defaults" case. Any OTHER error (a present-but-unreadable
        // file) must not silently drop `run_as` and leave the executor as root (SV-TASKS §7.3).
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ini::default(),
        Err(err) => {
            eprintln!(
                "sv-hw: cannot read {}: {err} -- using defaults (this may drop run_as!)",
                path.display()
            );
            Ini::default()
        }
    }
}

/// Read the profile -> fan-profile map the executor reports in `status`.
///
/// It comes from the file the operator already edits (`[platform.<id>.profile.<spp>]
/// fan_profile = ...`), read **read-only**: writing into another program's config is what
/// broke this machine once already (`ROADMAP §15.5` defect 7), and the settings
/// legitimately live there.
///
/// This map is a **safety input**, not decoration: a profile with no `fan_profile` lets
/// firmware REFM overwrite `0x79` on a profile switch, and the governor warns loudly
/// about it.
#[must_use]
pub fn load_profile_config(
    path: &Path,
    platform_id: Option<&str>,
) -> std::collections::BTreeMap<String, ProfileFanConfig> {
    profile_config_from(&load_ini(path), platform_id)
}

/// The governor's policy-file paths (`intent`, `mode`) for the executor's DISPLAY-only
/// `effective_tier` field (TASKS r66 T75).
///
/// Hardcoding the default pair made the field disagree with `sv --config <other>`: the
/// governor would read/write one pair while `sv status` and the tray showed a tier derived
/// from the other. The paths come from the governor's own config, so a custom path moves
/// both; an unreadable file is the shipped default (never an error: this is a display field,
/// and the control decisions do not live here).
#[must_use]
pub fn governor_policy_paths(path: &Path) -> (PathBuf, PathBuf) {
    let ini = match std::fs::read_to_string(path) {
        Ok(text) => Ini::parse(&text),
        Err(_) => Ini::default(),
    };
    let governor = sv_core::config::GovernorConfig::from_ini(&ini, None);
    (governor.intent_file, governor.mode_file)
}

/// The pure part, so the mapping is testable without a file.
#[must_use]
pub fn profile_config_from(
    ini: &Ini,
    platform_id: Option<&str>,
) -> std::collections::BTreeMap<String, ProfileFanConfig> {
    let mut map = std::collections::BTreeMap::new();
    for section in ini.sections() {
        let Some(rest) = section.strip_prefix("platform.") else {
            continue;
        };
        let Some((id, spp)) = rest.split_once(".profile.") else {
            continue;
        };
        // TASKS r145 S2: the id used to be DROPPED, so every `[platform.*]` section merged
        // by Spp and the last one won. Select the detected/overridden model only; `None`
        // (a forced/dev start with no id) keeps the historical all-sections behaviour so a
        // drill is not left with an empty map.
        if let Some(wanted) = platform_id {
            if !id.eq_ignore_ascii_case(wanted) {
                continue;
            }
        }
        // An absent or empty value is reported as `None` -- the dangerous case must be
        // visible, never smoothed over into a default.
        let fan_profile = ini
            .get(section, "fan_profile")
            .map(str::to_owned)
            .filter(|s| !s.is_empty());
        map.insert(spp.to_owned(), ProfileFanConfig { fan_profile });
    }
    map
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn reads_every_profile_the_operator_configured() {
        let ini = Ini::parse(
            "[daemon]\nsocket = /run/x\n\n\
             [platform.CFSV1-2.profile.performance]\nfan_profile = cool\n\n\
             [platform.CFSV1-2.profile.balanced]\nfan_profile = cool\n\n\
             [platform.CFSV1-2.profile.power-saver]\nfan_profile = cool\n",
        );
        let map = profile_config_from(&ini, None);
        assert_eq!(map.len(), 3, "{map:?}");
        assert_eq!(map["performance"].fan_profile.as_deref(), Some("cool"));
        assert_eq!(map["power-saver"].fan_profile.as_deref(), Some("cool"));
    }

    #[test]
    fn a_profile_with_no_fan_profile_is_reported_as_none_not_defaulted() {
        // The dangerous case: on a switch the firmware's REFM pass overwrites 0x79. It
        // must reach the governor as `None` so its check fires.
        let ini = Ini::parse(
            "[platform.CFSV1-2.profile.performance]\npower_mode = perf\n\n\
             [platform.CFSV1-2.profile.balanced]\nfan_profile = \n",
        );
        let map = profile_config_from(&ini, None);
        assert_eq!(map["performance"].fan_profile, None, "absent");
        assert_eq!(map["balanced"].fan_profile, None, "empty string");
    }

    /// TASKS r145 S2: the platform id used to be dropped, so two models' sections merged
    /// and the last one won. A detected id must select exactly its own sections.
    #[test]
    fn selects_only_the_detected_platform() {
        let ini = Ini::parse(
            "[platform.CFSV1-2.profile.performance]\nfan_profile = cool\n\n\
             [platform.CFSV1-2.profile.balanced]\nfan_profile = cool\n\n\
             [platform.OTHER-1.profile.performance]\nfan_profile = quiet\n\n\
             [platform.OTHER-1.profile.balanced]\nfan_profile = quiet\n",
        );
        let mine = profile_config_from(&ini, Some("CFSV1-2"));
        assert_eq!(mine.len(), 2, "{mine:?}");
        assert_eq!(mine["performance"].fan_profile.as_deref(), Some("cool"));
        let other = profile_config_from(&ini, Some("OTHER-1"));
        assert_eq!(other["performance"].fan_profile.as_deref(), Some("quiet"));
        // A forced/dev start with no id keeps the historical all-sections behaviour.
        assert_eq!(profile_config_from(&ini, None).len(), 2);
    }

    #[test]
    fn ignores_sections_that_are_not_a_platform_profile() {
        let ini = Ini::parse("[daemon]\nfan_profile = cool\n[platform.x]\nfan_profile = cool\n");
        assert!(profile_config_from(&ini, None).is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TASKS r66 T75: the executor's display field follows the governor's config, not the
    /// two default paths; an unreadable file falls back to those defaults.
    #[test]
    fn the_power_state_paths_follow_the_governor_config() {
        let dir = std::env::temp_dir().join(format!("sv-hw-governor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sv.conf");
        std::fs::write(
            &path,
            format!(
                "[governor]\nmode_file = {}/custom-mode\nintent_file = {}/custom-tier\n",
                dir.display(),
                dir.display()
            ),
        )
        .unwrap();
        let (tier, mode) = governor_policy_paths(&path);
        assert_eq!(tier, dir.join("custom-tier"));
        assert_eq!(mode, dir.join("custom-mode"));

        let (tier, mode) = governor_policy_paths(&dir.join("missing.conf"));
        assert_eq!(
            tier,
            std::path::PathBuf::from(sv_core::config::DEFAULT_INTENT_FILE)
        );
        assert_eq!(
            mode,
            std::path::PathBuf::from(sv_core::config::DEFAULT_MODE_FILE)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cfg(text: &str) -> Config {
        Config::from_ini(&Ini::parse(text))
    }

    #[test]
    fn run_as_root_is_refused() {
        let c = cfg("[daemon]\nrun_as = root\n");
        let errors = c.validate().expect_err("run_as=root must not start");
        assert!(
            errors.iter().any(|e| e.contains("run_as=root")),
            "{errors:?}"
        );
        // The deployed user is fine.
        let ok = cfg("[daemon]\nrun_as = sv-hw\n");
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn empty_or_missing_config_is_the_documented_default() {
        let c = cfg("");
        assert_eq!(c, Config::default());
        assert_eq!(c.mode, RunMode::Shadow, "shadow is the safe default");
        assert_eq!(c.socket, PathBuf::from("/run/sv/control.sock"));
        assert_eq!(c.acpi, PathBuf::from("/proc/acpi/call"));
        assert!(c.validate().is_ok());
    }

    #[test]
    fn the_single_writer_guard_defaults_to_the_legacy_socket() {
        // §7.1 #2: the guard must be ON by default, so live mode checks the legacy socket.
        let c = cfg("");
        assert_eq!(
            c.other_executor_socket,
            PathBuf::from("/run/panafanpwr.sock"),
            "the single-writer guard must default to the legacy socket, not empty"
        );
    }

    #[test]
    fn reads_every_implemented_key() {
        let c = cfg(
            "[daemon]\nsocket = /run/x.sock\nacpi = /tmp/acpi\nlog = /tmp/x.log\nmode = live\n",
        );
        assert_eq!(c.socket, PathBuf::from("/run/x.sock"));
        assert_eq!(c.acpi, PathBuf::from("/tmp/acpi"));
        assert_eq!(c.log, Some(PathBuf::from("/tmp/x.log")));
        assert_eq!(c.mode, RunMode::Live);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn an_unimplemented_key_is_named_not_silently_dropped() {
        // The deployed upstream config carries these; a drop-in must still start, but
        // the operator must be able to see they are not in effect.
        let c = cfg("[daemon]\nsocket = /run/x.sock\nplatform_id_override = CFSV1-2\nexperimental = false\n");
        assert_eq!(c.socket, PathBuf::from("/run/x.sock"));
        // TASKS r145 S2: `platform_id_override` is IMPLEMENTED now; only `experimental`
        // still warns.
        assert_eq!(c.platform_id_override.as_deref(), Some("CFSV1-2"));
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        assert!(c.warnings.iter().any(|w| w.contains("experimental")));
        assert!(
            c.validate().is_ok(),
            "an unknown key must not block startup"
        );
    }

    #[test]
    fn a_bad_value_is_reported_and_the_default_is_kept() {
        let c = cfg("[daemon]\nmode = turbo\n");
        assert_eq!(
            c.mode,
            RunMode::Shadow,
            "an unparsable mode must not become live"
        );
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        assert!(c.warnings.iter().any(|w| w.contains("turbo")));

        // TASKS S6: `ppd` is retired, not a typo -- it must say what happened.
        let retired = cfg("[daemon]\nppd = true\n");
        assert!(
            retired.warnings.iter().any(|w| w.contains("retired")),
            "{:?}",
            retired.warnings
        );
        assert!(
            retired.validate().is_ok(),
            "a retired key must not block startup"
        );
    }

    #[test]
    fn an_empty_socket_is_a_startup_error() {
        // An empty socket path cannot mean anything; refuse rather than guess a path.
        let c = Config {
            socket: PathBuf::new(),
            ..Config::default()
        };
        let errs = c.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("socket")), "{errs:?}");
    }

    #[test]
    fn command_line_overrides_win_regardless_of_order() {
        let dir = std::env::temp_dir().join(format!("sv-hw-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sv-hw.conf");
        std::fs::write(
            &path,
            "[daemon]\nsocket = /run/from-file.sock\nmode = shadow\n",
        )
        .unwrap();

        let overrides = Overrides {
            socket: Some(PathBuf::from("/run/from-cli.sock")),
            mode: Some(RunMode::Shadow),
            ..Overrides::default()
        };
        let c = Config::resolve(&path, &overrides);
        assert_eq!(c.socket, PathBuf::from("/run/from-cli.sock"));
        // ... and a file value survives when the CLI says nothing.
        assert_eq!(c.acpi, PathBuf::from("/proc/acpi/call"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
