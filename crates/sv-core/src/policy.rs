//! Three-state reads of the small policy files (round 22).
//!
//! "The file is absent" is the **normal default**; "the file exists but cannot be read or does
//! not parse" is **unknown**, and must be visible as such instead of silently collapsing into
//! the default. One classifier per family, shared by the engine, the CLI, the tray and
//! `doctor`, so the four surfaces cannot drift apart again.

use crate::config::ControlMode;
use crate::model::Spp;

/// Where a policy read came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicySource {
    /// No file: the normal default.
    Missing,
    /// A readable, non-empty file.
    File,
    /// The file exists but is empty, unreadable or does not parse.
    Invalid,
}

impl PolicySource {
    /// The JSON/display word (`file`/`missing`/`invalid`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::File => "file",
            Self::Invalid => "invalid",
        }
    }
}

/// One policy-file read, before it is interpreted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyRead {
    Missing,
    /// Trimmed, non-empty text.
    Value(String),
    /// Why it cannot be used (empty, unreadable, garbage).
    Invalid(String),
}

impl PolicyRead {
    /// Classify file text: empty/whitespace is `Invalid("empty")`, never `Missing`.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            Self::Invalid("empty".to_owned())
        } else {
            Self::Value(trimmed.to_owned())
        }
    }

    /// Classify a filesystem read: not-found is `Missing`, every other error is `Invalid`.
    ///
    /// This is the only place the I/O error kinds are mapped, so a directory, a permission
    /// failure and a bad encoding all become the same visible "invalid" state.
    #[must_use]
    pub fn from_io(result: std::io::Result<String>) -> Self {
        match result {
            Ok(text) => Self::from_text(&text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(err) => Self::Invalid(err.to_string()),
        }
    }
}

/// The control mode with its provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlRead {
    /// `None` only when the file is invalid; missing resolves to the safe default (`system`).
    pub value: Option<ControlMode>,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for ControlRead {
    fn default() -> Self {
        Self {
            value: Some(ControlMode::System),
            source: PolicySource::Missing,
            error: None,
        }
    }
}

impl ControlRead {
    /// The mode the governor will actually run (`system` when unknown).
    #[must_use]
    pub fn effective(&self) -> ControlMode {
        self.value.unwrap_or(ControlMode::System)
    }

    /// The display/JSON name, or `None` for `unknown`.
    #[must_use]
    pub fn name(&self) -> Option<&'static str> {
        self.value.map(ControlMode::name)
    }
}

/// The user tier with its provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierRead {
    /// `None` only when the file is invalid; missing resolves to the safe default (`balanced`).
    pub value: Option<Spp>,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for TierRead {
    fn default() -> Self {
        Self {
            value: Some(Spp::Balanced),
            source: PolicySource::Missing,
            error: None,
        }
    }
}

impl TierRead {
    /// The tier the governor will actually use (`balanced` when unknown).
    #[must_use]
    pub fn effective(&self) -> Spp {
        self.value.unwrap_or(Spp::Balanced)
    }

    #[must_use]
    pub fn name(&self) -> Option<&'static str> {
        self.value.map(Spp::name)
    }
}

/// The published fan source with its provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FanSourceRead {
    /// One of `continuous|manual|released|ec`; `None` when missing/invalid.
    pub value: Option<String>,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for FanSourceRead {
    fn default() -> Self {
        Self {
            value: None,
            source: PolicySource::Missing,
            error: None,
        }
    }
}

/// Interpret a control-mode read.
#[must_use]
pub fn classify_control(read: PolicyRead) -> ControlRead {
    match read {
        PolicyRead::Missing => ControlRead {
            value: Some(ControlMode::System),
            source: PolicySource::Missing,
            error: None,
        },
        PolicyRead::Invalid(reason) => ControlRead {
            value: None,
            source: PolicySource::Invalid,
            error: Some(format!("mode file invalid: {reason}")),
        },
        PolicyRead::Value(raw) => match ControlMode::parse(&raw) {
            Some(mode) => ControlRead {
                value: Some(mode),
                source: PolicySource::File,
                error: None,
            },
            None => ControlRead {
                value: None,
                source: PolicySource::Invalid,
                error: Some(format!("mode file invalid: {raw:?}")),
            },
        },
    }
}

/// Interpret a tier read.
#[must_use]
pub fn classify_tier(read: PolicyRead) -> TierRead {
    match read {
        PolicyRead::Missing => TierRead {
            value: Some(Spp::Balanced),
            source: PolicySource::Missing,
            error: None,
        },
        PolicyRead::Invalid(reason) => TierRead {
            value: None,
            source: PolicySource::Invalid,
            error: Some(format!("intent file invalid: {reason}")),
        },
        PolicyRead::Value(raw) => match Spp::parse(&raw) {
            Ok(tier) => TierRead {
                value: Some(tier),
                source: PolicySource::File,
                error: None,
            },
            Err(reason) => TierRead {
                value: None,
                source: PolicySource::Invalid,
                error: Some(format!("intent file invalid: {reason}")),
            },
        },
    }
}

/// How long a published fan source may go without a refresh before it is `unknown`
/// (TASKS S9). The governor rewrites it at least every [`FAN_SOURCE_REFRESH_S`] seconds, so a
/// file older than this can only mean the writer is gone.
pub const FAN_SOURCE_MAX_AGE_S: u64 = 180;

/// How often the governor re-writes the fan source even when its value has not changed
/// (TASKS S9). Must be well under [`FAN_SOURCE_MAX_AGE_S`], or a live governor would be
/// classified as dead between refreshes.
pub const FAN_SOURCE_REFRESH_S: u64 = 60;

/// Interpret the governor's published fan source.
///
/// Every stamp is checked (TASKS S9/S13), because a stale file reads exactly like a live one:
///
/// * `boottime` (CLOCK_BOOTTIME) must be present and not in the future;
/// * `boot_id` must be present and, when the caller knows it, from THIS boot;
/// * `max_age` bounds how old the stamp may be, so `systemctl stop sv` stops claiming the
///   closed loop is running.
///
/// A file that fails one of these is `Missing` (the writer is not alive); one that is
/// malformed is `Invalid`. Neither is ever reported as a live source.
#[must_use]
pub fn classify_fan_source_read(
    read: PolicyRead,
    current_boot_id: Option<&str>,
    now: Option<u64>,
    max_age: Option<u64>,
) -> FanSourceRead {
    match read {
        PolicyRead::Missing => FanSourceRead {
            value: None,
            source: PolicySource::Missing,
            error: None,
        },
        PolicyRead::Invalid(reason) => FanSourceRead {
            value: None,
            source: PolicySource::Invalid,
            error: Some(format!("fan source file invalid: {reason}")),
        },
        PolicyRead::Value(text) => {
            let mut source = None;
            let mut boottime: Option<Result<u64, ()>> = None;
            let mut boot_id = None;
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("source=") {
                    source = Some(value.trim().to_owned());
                } else if let Some(value) = line.strip_prefix("boottime=") {
                    boottime = Some(value.trim().parse::<u64>().map_err(|_| ()));
                } else if let Some(value) = line.strip_prefix("boot_id=") {
                    let value = value.trim();
                    boot_id = (!value.is_empty()).then(|| value.to_owned());
                }
            }
            let Some(source) = source else {
                return FanSourceRead {
                    value: None,
                    source: PolicySource::Invalid,
                    error: Some("fan source file invalid: missing source".to_owned()),
                };
            };
            if !matches!(source.as_str(), "continuous" | "manual" | "released" | "ec") {
                return FanSourceRead {
                    value: None,
                    source: PolicySource::Invalid,
                    error: Some(format!(
                        "fan source file invalid: unknown source {source:?}"
                    )),
                };
            }
            let Some(boottime) = boottime else {
                return FanSourceRead {
                    value: None,
                    source: PolicySource::Invalid,
                    error: Some("fan source file invalid: no boottime".to_owned()),
                };
            };
            let Ok(boottime) = boottime else {
                return FanSourceRead {
                    value: None,
                    source: PolicySource::Invalid,
                    error: Some("fan source file invalid: bad boottime".to_owned()),
                };
            };
            if boot_id.is_none() {
                return FanSourceRead {
                    value: None,
                    source: PolicySource::Invalid,
                    error: Some("fan source file invalid: no boot_id".to_owned()),
                };
            }
            if let Some(now) = now {
                if boottime > now.saturating_add(2) {
                    return FanSourceRead {
                        value: None,
                        source: PolicySource::Missing,
                        error: None,
                    };
                }
            }
            if let (Some(stamp), Some(current)) = (boot_id.as_deref(), current_boot_id) {
                if stamp != current {
                    return FanSourceRead {
                        value: None,
                        source: PolicySource::Missing,
                        error: None,
                    };
                }
            }
            if let (Some(now), Some(max_age)) = (now, max_age) {
                if now.saturating_sub(boottime) > max_age {
                    return FanSourceRead {
                        value: None,
                        source: PolicySource::Missing,
                        error: None,
                    };
                }
            }
            FanSourceRead {
                value: Some(source),
                source: PolicySource::File,
                error: None,
            }
        }
    }
}

/// Whether the machine is on battery, from the power-supply nodes it exposes (TASKS S8).
///
/// `supplies` yields `(name, type, online)` for each `/sys/class/power_supply/*` entry, with
/// `None` for a value that could not be read. Returns `Some(true)` on battery, `Some(false)`
/// on AC, and `None` when the state cannot be determined.
///
/// **`type` is the authority, not the name.** The old code matched the directory name against
/// `AC*`, so an adapter called `ADP1`/`ACAD` silently disappeared and the governor kept
/// applying a power cap on battery. The name prefixes are only a fallback for kernels that do
/// not report `Mains`.
///
/// A `Mains` node whose `online` cannot be read is **unknown**, not AC: guessing AC there is
/// exactly the "silently apply the cap on battery" failure, so the caller decides (and warns).
#[must_use]
pub fn on_battery_from<I>(supplies: I) -> Option<bool>
where
    I: IntoIterator<Item = (String, String, Option<String>)>,
{
    let supplies: Vec<(String, String, Option<String>)> = supplies.into_iter().collect();
    let adapter = supplies
        .iter()
        .find(|(_, kind, _)| kind.trim().eq_ignore_ascii_case("Mains"))
        .or_else(|| {
            supplies.iter().find(|(name, _, _)| {
                let name = name.trim().to_ascii_uppercase();
                name.starts_with("AC") || name.starts_with("ADP")
            })
        });
    match adapter {
        Some((_, _, online)) => match online.as_deref().map(str::trim) {
            Some("0") => Some(true),
            Some("1") => Some(false),
            _ => None,
        },
        // No adapter node at all. If the machine reports a battery it is necessarily running
        // on it; with neither an adapter nor a battery nothing can be said.
        None => supplies
            .iter()
            .any(|(_, kind, _)| kind.trim().eq_ignore_ascii_case("Battery"))
            .then_some(true),
    }
}

/// The manual-fan marker's truth table (round 22 S4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManualFan {
    /// A valid marker from the current boot: a human owns the fan.
    Active,
    /// No marker, or a marker from an earlier boot / with a future stamp.
    Inactive,
    /// The marker exists but is empty or malformed: do not own the fan, warn once.
    Invalid(String),
}

impl ManualFan {
    #[must_use]
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }
}

/// Classify a manual-marker document.
///
/// `text` is `None` when the file does not exist (or could not be read; the caller passes the
/// I/O error through [`ManualFan::Invalid`] in that case). `current_boot_id` is `None` when it
/// cannot be read, in which case the boot-id check is skipped (the boot-time stamp still
/// rejects a future marker).
#[must_use]
pub fn classify_manual_fan(
    text: Option<&str>,
    current_boot_id: Option<&str>,
    now: u64,
) -> ManualFan {
    let Some(text) = text else {
        return ManualFan::Inactive;
    };
    if text.trim().is_empty() {
        return ManualFan::Invalid("empty".to_owned());
    }
    let mut boottime = None;
    let mut boot_id = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("boottime=") {
            boottime = Some(value.trim().parse::<u64>());
        } else if let Some(value) = line.strip_prefix("boot_id=") {
            let value = value.trim();
            boot_id = (!value.is_empty()).then(|| value.to_owned());
        }
    }
    let Some(boottime) = boottime else {
        return ManualFan::Invalid("no boottime".to_owned());
    };
    let Ok(boottime) = boottime else {
        return ManualFan::Invalid("bad boottime".to_owned());
    };
    if boottime > now.saturating_add(2) {
        return ManualFan::Inactive;
    }
    // TASKS S13: without a boot id the marker cannot be proven to be from this boot (BOOTTIME
    // restarts at zero, so an old marker's stamp can easily be smaller than today's). That is
    // NOT a manual fan: the governor keeps the fan (heat-safe) and warns.
    if boot_id.is_none() {
        return ManualFan::Invalid("no boot_id".to_owned());
    }
    if let (Some(stamp), Some(current)) = (boot_id.as_deref(), current_boot_id) {
        if stamp != current {
            return ManualFan::Inactive;
        }
    }
    ManualFan::Active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_reads_cover_missing_empty_garbage_valid_and_unreadable() {
        let missing = classify_control(PolicyRead::from_io(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "gone",
        ))));
        assert_eq!(missing.source, PolicySource::Missing);
        assert_eq!(missing.name(), Some("system"));
        assert_eq!(missing.error, None);

        let empty = classify_control(PolicyRead::from_text("  \n"));
        assert_eq!(empty.source, PolicySource::Invalid);
        assert_eq!(empty.name(), None);
        assert!(empty.error.unwrap().contains("mode file invalid"));

        let garbage = classify_control(PolicyRead::from_text("s v"));
        assert_eq!(garbage.source, PolicySource::Invalid);

        let valid = classify_control(PolicyRead::from_text("sv\n"));
        assert_eq!(valid.source, PolicySource::File);
        assert_eq!(valid.name(), Some("sv"));

        let unreadable = classify_control(PolicyRead::from_io(Err(std::io::Error::other(
            "is a directory",
        ))));
        assert_eq!(unreadable.source, PolicySource::Invalid);
        assert!(unreadable.error.unwrap().contains("is a directory"));
    }

    #[test]
    fn tier_reads_follow_the_same_three_states() {
        let missing = classify_tier(PolicyRead::Missing);
        assert_eq!(missing.effective(), Spp::Balanced);
        assert_eq!(missing.source, PolicySource::Missing);
        assert_eq!(
            classify_tier(PolicyRead::from_text("")).source,
            PolicySource::Invalid
        );
        assert_eq!(
            classify_tier(PolicyRead::from_text("turbo")).source,
            PolicySource::Invalid
        );
        let valid = classify_tier(PolicyRead::from_text("performance"));
        assert_eq!(valid.effective(), Spp::Performance);
        assert_eq!(valid.source, PolicySource::File);
    }

    #[test]
    fn the_manual_marker_has_six_cases() {
        // missing
        assert_eq!(
            classify_manual_fan(None, Some("boot"), 100),
            ManualFan::Inactive
        );
        // empty
        assert!(matches!(
            classify_manual_fan(Some("  \n"), Some("boot"), 100),
            ManualFan::Invalid(_)
        ));
        // bad value
        assert!(matches!(
            classify_manual_fan(Some("boottime=soon\n"), Some("boot"), 100),
            ManualFan::Invalid(_)
        ));
        // another boot
        assert_eq!(
            classify_manual_fan(Some("boottime=50\nboot_id=old\n"), Some("new"), 100),
            ManualFan::Inactive
        );
        // future stamp
        assert_eq!(
            classify_manual_fan(Some("boottime=200\nboot_id=now\n"), None, 100),
            ManualFan::Inactive
        );
        // TASKS S13: a stamp without a boot id cannot be proven to be from this boot.
        assert_eq!(
            classify_manual_fan(Some("boottime=50\n"), Some("now"), 100),
            ManualFan::Invalid("no boot_id".to_owned())
        );
        // valid marker
        assert_eq!(
            classify_manual_fan(
                Some("speed=50\nboottime=50\nboot_id=now\n"),
                Some("now"),
                100
            ),
            ManualFan::Active
        );
    }

    #[test]
    fn the_charger_is_found_by_type_not_by_its_directory_name() {
        let supply = |name: &str, kind: &str, online: Option<&str>| {
            (name.to_owned(), kind.to_owned(), online.map(str::to_owned))
        };
        // The production shape: `type=Mains` (the machine's AC node is in fact named AC, but
        // a rename must not change the answer).
        assert_eq!(
            on_battery_from([supply("AC", "Mains", Some("1\n"))]),
            Some(false)
        );
        assert_eq!(
            on_battery_from([supply("ADP1", "Mains", Some("0\n"))]),
            Some(true)
        );
        // No Mains type: fall back to the historical names, not to every node.
        assert_eq!(
            on_battery_from([
                supply("BAT1", "Battery", None),
                supply("ACAD", "Unknown", Some("0"))
            ]),
            Some(true)
        );
        // A battery and no adapter: it must be running on it.
        assert_eq!(
            on_battery_from([supply("BAT1", "Battery", None)]),
            Some(true)
        );
        // Nothing that looks like a power supply: unknown, never a guess.
        assert_eq!(on_battery_from([]), None);
        // An unreadable `online` is unknown, even when the name matches.
        assert_eq!(
            on_battery_from([
                supply("BAT1", "Battery", None),
                supply("ADP1", "Mains", None)
            ]),
            None
        );
        // A battery's `online` never stands in for the adapter's (BAT1 reports 0 while
        // discharging on some firmware, and 1 while charging on others).
        assert_eq!(
            on_battery_from([
                supply("BAT1", "Battery", Some("1")),
                supply("ADP1", "Mains", Some("1"))
            ]),
            Some(false)
        );
    }

    #[test]
    fn fan_source_is_three_state_and_rejects_garbage() {
        let read = |text: &str| PolicyRead::from_text(text);
        let boot = Some("boot");
        assert_eq!(
            classify_fan_source_read(PolicyRead::Missing, boot, Some(20), None).source,
            PolicySource::Missing
        );
        assert_eq!(
            classify_fan_source_read(read(""), boot, Some(20), None).source,
            PolicySource::Invalid
        );
        assert_eq!(
            classify_fan_source_read(read("source=nonsense"), boot, Some(20), None).source,
            PolicySource::Invalid
        );
        // TASKS S13: both stamps are required; a file without them is not evidence.
        let no_boottime = classify_fan_source_read(read("source=ec"), boot, Some(20), None);
        assert_eq!(no_boottime.source, PolicySource::Invalid);
        assert!(no_boottime.error.unwrap().contains("no boottime"));
        let no_boot_id =
            classify_fan_source_read(read("source=ec\nboottime=10"), boot, Some(20), None);
        assert_eq!(no_boot_id.source, PolicySource::Invalid);
        assert!(no_boot_id.error.unwrap().contains("no boot_id"));
        let bad = classify_fan_source_read(
            read("source=ec\nboottime=soon\nboot_id=boot"),
            boot,
            Some(20),
            None,
        );
        assert_eq!(bad.source, PolicySource::Invalid);
        assert!(bad.error.unwrap().contains("bad boottime"));

        let valid = classify_fan_source_read(
            read("source=ec\nboottime=10\nboot_id=boot"),
            boot,
            Some(20),
            None,
        );
        assert_eq!(valid.value.as_deref(), Some("ec"));
        assert_eq!(valid.source, PolicySource::File);

        // A stamp from the future is stale, not corrupt.
        let future = classify_fan_source_read(
            read("source=ec\nboottime=999\nboot_id=boot"),
            boot,
            Some(20),
            None,
        );
        assert_eq!(future.source, PolicySource::Missing);
        assert_eq!(future.value, None);

        // TASKS S9: another boot is not this boot, however plausible the stamp.
        let other = classify_fan_source_read(
            read("source=continuous\nboottime=10\nboot_id=old"),
            boot,
            Some(20),
            None,
        );
        assert_eq!(other.source, PolicySource::Missing);
        assert_eq!(other.value, None);

        // TASKS S9: a file the writer stopped refreshing is `unknown`, not a live claim.
        let stale = classify_fan_source_read(
            read("source=continuous\nboottime=10\nboot_id=boot"),
            boot,
            Some(1000),
            Some(FAN_SOURCE_MAX_AGE_S),
        );
        assert_eq!(stale.source, PolicySource::Missing);
        let fresh = classify_fan_source_read(
            read("source=continuous\nboottime=900\nboot_id=boot"),
            boot,
            Some(1000),
            Some(FAN_SOURCE_MAX_AGE_S),
        );
        assert_eq!(fresh.source, PolicySource::File);
    }
}
