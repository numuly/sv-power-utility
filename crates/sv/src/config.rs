//! Configuration loading (DESIGN.md §4.6).
//!
//! The schema, the parser and the validation live in `sv_core::config` (round-20 P2), so the
//! engine can own its configuration without touching the filesystem. This module is the
//! thin reader: it reads `/etc/sv.conf` into the shared INI parser and hands the document to
//! [`GovernorConfig::from_ini`].

use std::path::Path;

pub use sv_core::config::{
    ControlMode, GovernorConfig, DEFAULT_FAN_SOURCE_FILE, DEFAULT_GOVERNOR_CONFIG,
    DEFAULT_INTENT_FILE, DEFAULT_MANUAL_FAN_FILE, DEFAULT_MODE_FILE, DEFAULT_SOCKET,
};
pub use sv_core::Ini;

/// Read an INI file into the shared parser, plus a warning when the file EXISTS but cannot be
/// read (TASKS S5). Not-found is the normal "use defaults" case; any other error must not look
/// like a clean, default config -- the operator would believe their file is in effect.
#[must_use]
pub fn load_ini(path: &Path) -> (Ini, Option<String>) {
    match std::fs::read_to_string(path) {
        Ok(text) => (Ini::parse(&text), None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Ini::default(), None),
        Err(err) => (
            Ini::default(),
            Some(format!(
                "cannot read {}: {err} -- using built-in defaults",
                path.display()
            )),
        ),
    }
}

/// Load governor tunables from an INI file, falling back to defaults.
///
/// The pure parsing/validation is [`GovernorConfig::from_ini`]; this is only the file read.
#[must_use]
pub fn load(path: &Path) -> GovernorConfig {
    let (ini, read_warning) = load_ini(path);
    GovernorConfig::from_ini(&ini, read_warning)
}
