//! Configuration loading (DESIGN.md §4.6).
//!
//! The schema, the parser and the validation live in `sv_core::config` (round-20 P2), so the
//! engine can own its configuration without touching the filesystem. This module is the
//! thin reader: it reads `/etc/sv.conf` into the shared INI parser and hands the document to
//! [`GovernorConfig::from_ini`].

use std::path::Path;

pub use sv_core::Ini;
pub use sv_core::config::{
    ControlMode, DEFAULT_FAN_SOURCE_FILE, DEFAULT_GOVERNOR_CONFIG, DEFAULT_INTENT_FILE,
    DEFAULT_MANUAL_FAN_FILE, DEFAULT_MODE_FILE, DEFAULT_SOCKET, GovernorConfig,
};

/// Read an INI file into the shared parser, plus a warning when the file EXISTS but cannot be
/// read (TASKS S5). The implementation moved to `sv-client` in TASKS r42 S3 so the tray uses
/// the same loader; this path stays for the existing callers.
pub use sv_client::config::load_ini;

/// Load governor tunables from an INI file, falling back to defaults.
///
/// The pure parsing/validation is [`GovernorConfig::from_ini`]; this is only the file read.
#[must_use]
pub fn load(path: &Path) -> GovernorConfig {
    sv_client::config::governor_config(path)
}
