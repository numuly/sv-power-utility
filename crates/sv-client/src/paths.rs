//! The one place the shared paths and the small policy vocabulary live.
//!
//! The constants themselves stay in `sv-core::config` (the engine's `GovernorConfig::default`
//! needs them and core cannot depend on a client). This module re-exports them for the CLI
//! and the tray, so neither binary spells `/var/lib/sv/...` again.

use std::path::{Path, PathBuf};
use sv_core::{Ini, PolicyRead};

pub use sv_core::config::{
    DEFAULT_FAN_SOURCE_FILE, DEFAULT_GOVERNOR_CONFIG, DEFAULT_INTENT_FILE, DEFAULT_MANUAL_FAN_FILE,
    DEFAULT_MODE_FILE, DEFAULT_SOCKET,
};

/// The three tiers in menu order (`power-saver` .. `performance`).
pub const TIERS: [&str; 3] = ["power-saver", "balanced", "performance"];

/// Menu index of the control mode: 0 = `system` (firmware), 1 = `sv` (closed loop).
///
/// Anything that is not exactly `sv` is the default `system`, matching the governor.
#[must_use]
pub fn mode_index(mode: &str) -> usize {
    usize::from(mode == "sv")
}

/// Menu index of the tier; an unrecorded intent falls back to balanced (index 1).
#[must_use]
pub fn tier_index(intent: &str) -> usize {
    TIERS.iter().position(|&tier| tier == intent).unwrap_or(1)
}

/// The control socket from a governor config file, falling back to [`DEFAULT_SOCKET`].
///
/// Parsed with [`Ini`] so the `[section]` structure is honoured, not a section-blind scan
/// that could pick up a stray `socket` key.
#[must_use]
pub fn socket_from_config(config: &Path) -> PathBuf {
    let found = std::fs::read_to_string(config).ok().and_then(|text| {
        Ini::parse(&text)
            .get("governor", "socket")
            .map(str::to_owned)
    });
    PathBuf::from(found.unwrap_or_else(|| DEFAULT_SOCKET.to_owned()))
}

/// Read a policy file's trimmed text; `None` when it is missing or unreadable.
#[must_use]
pub fn read_policy(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

/// Read a policy file as the shared three-state value (round 22).
///
/// Not-found is `Missing` (the normal default); empty, unreadable and garbage text are
/// `Invalid`, so the caller can show `unknown` instead of quietly pretending it is the default.
#[must_use]
pub fn read_policy_state(path: &Path) -> PolicyRead {
    PolicyRead::from_io(std::fs::read_to_string(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_is_an_invalid_read_not_missing() {
        let dir = std::env::temp_dir().join(format!(
            "sv-client-policy-dir-{}",
            crate::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let read = read_policy_state(&dir);
        assert!(
            matches!(read, PolicyRead::Invalid(_)),
            "a directory must be invalid, got {read:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
