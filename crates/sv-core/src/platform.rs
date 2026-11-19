//! TASKS r147 S1: the ONE platform decision, shared by every writer and every surface.
//!
//! The Rust implementation drives the CF-SV1 EC contract only (`sv-spec.md` is frozen for
//! it): the AML paths, command byte, registers, temperature table and action order are all
//! hard-coded. `[platform.<id>.profile.*]` selects a `fan_profile` NAME; it does not define
//! hardware semantics, so importing a config cannot add a model.
//!
//! This module is the single allowlist. `sv-hw` (the EC writer), `sv` (the governor),
//! `sv-epp` and the CLI/tray all call it; no other file may compare the prefix.

/// The only platform family this build drives. Change it HERE and nowhere else.
pub const SUPPORTED_PREFIX: &str = "CFSV1";

/// Whether `name` (a DMI `product_name`) is a model this build drives.
#[must_use]
pub fn platform_support(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && name.starts_with(SUPPORTED_PREFIX)
}

/// Where a [`PlatformRead`] came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlatformSource {
    /// The executor's record for this boot.
    Record,
    /// Read from `/sys/class/dmi/id/product_name` (or its override).
    Dmi,
    /// Nothing could be read: fail-closed.
    #[default]
    Unknown,
}

impl PlatformSource {
    /// The wire/display word (`record|dmi|unknown`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Record => "record",
            Self::Dmi => "dmi",
            Self::Unknown => "unknown",
        }
    }
}

/// The decision every writer and surface consumes.
///
/// `supported` is the TRUTH (the model matches the allowlist); `forced` is the operator's
/// `--force-platform`. A forced start proceeds but is never shown as supported. `None` means
/// unknown -> fail-closed (no writes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlatformRead {
    pub id: Option<String>,
    pub supported: Option<bool>,
    pub forced: bool,
    pub source: PlatformSource,
}

impl PlatformRead {
    /// A record/DMI answer.
    #[must_use]
    pub fn new(id: impl Into<String>, forced: bool, source: PlatformSource) -> Self {
        let id = id.into();
        Self {
            supported: Some(platform_support(&id)),
            id: Some(id),
            forced,
            source,
        }
    }

    /// The executor could not be asked and the DMI is unreadable.
    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            id: None,
            supported: None,
            forced: false,
            source: PlatformSource::Unknown,
        }
    }

    /// A test double's default: it models an SV1 (the sim has no DMI), so the loop stays
    /// active exactly as before this module existed.
    #[must_use]
    pub fn assumed() -> Self {
        Self {
            id: Some(format!("{SUPPORTED_PREFIX}-test")),
            supported: Some(true),
            forced: false,
            source: PlatformSource::Unknown,
        }
    }

    /// May the machine be driven? Only an explicit `supported=yes`, or a forced start.
    #[must_use]
    pub fn may_drive(&self) -> bool {
        self.supported == Some(true) || self.forced
    }

    /// The id for display (never guessed).
    #[must_use]
    pub fn id_text(&self) -> &str {
        self.id.as_deref().unwrap_or("unknown")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_allowlist_is_the_cfsv1_family_only() {
        assert!(platform_support("CFSV1-2"));
        assert!(platform_support("CFSV1-1"));
        assert!(platform_support(" CFSV1-2\n"));
        assert!(!platform_support("CFSV2-1"));
        assert!(!platform_support("XPS-13"));
        assert!(!platform_support(""));
        assert!(!platform_support("sv1"));
    }

    #[test]
    fn unknown_and_mismatch_are_fail_closed_but_forced_may_drive() {
        assert!(!PlatformRead::unknown().may_drive());
        let other = PlatformRead::new("XPS-13", false, PlatformSource::Dmi);
        assert_eq!(other.supported, Some(false));
        assert!(!other.may_drive());
        let forced = PlatformRead::new("XPS-13", true, PlatformSource::Record);
        assert!(forced.may_drive(), "forced proceeds");
        assert_eq!(
            forced.supported,
            Some(false),
            "but is never shown as supported"
        );
        assert!(PlatformRead::assumed().may_drive());
        assert_eq!(PlatformRead::unknown().id_text(), "unknown");
    }
}
