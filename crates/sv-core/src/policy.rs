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

/// Interpret the governor's published fan source.
///
/// `now` is `CLOCK_BOOTTIME`; a stamp in the future is stale (a writer from an earlier boot),
/// so it is treated as "not published this boot" (`Missing`), not as a corrupt file.
#[must_use]
pub fn classify_fan_source_read(read: PolicyRead, now: Option<u64>) -> FanSourceRead {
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
            let mut boottime = None;
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("source=") {
                    source = Some(value.trim().to_owned());
                } else if let Some(value) = line.strip_prefix("boottime=") {
                    boottime = value.trim().parse::<u64>().ok();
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
            if let (Some(stamp), Some(now)) = (boottime, now) {
                if stamp > now.saturating_add(2) {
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
            classify_manual_fan(Some("boottime=200\n"), None, 100),
            ManualFan::Inactive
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
    fn fan_source_is_three_state_and_rejects_garbage() {
        assert_eq!(
            classify_fan_source_read(PolicyRead::Missing, None).source,
            PolicySource::Missing
        );
        assert_eq!(
            classify_fan_source_read(PolicyRead::from_text(""), None).source,
            PolicySource::Invalid
        );
        assert_eq!(
            classify_fan_source_read(PolicyRead::from_text("source=nonsense"), None).source,
            PolicySource::Invalid
        );
        let valid =
            classify_fan_source_read(PolicyRead::from_text("source=ec\nboottime=10"), Some(20));
        assert_eq!(valid.value.as_deref(), Some("ec"));
        assert_eq!(valid.source, PolicySource::File);
        // A stamp from the future is stale, not corrupt.
        let stale =
            classify_fan_source_read(PolicyRead::from_text("source=ec\nboottime=999"), Some(20));
        assert_eq!(stale.source, PolicySource::Missing);
        assert_eq!(stale.value, None);
    }
}
