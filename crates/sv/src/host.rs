//! Production implementation of the engine's [`Host`] port.
//!
//! The governor loop is I/O-free (round-20 P2); this is the one place that maps its file and
//! power-supply needs onto the real paths from [`GovernorConfig`]. Every call is best-effort,
//! exactly like the helpers it replaced: a missing file or a failed write is reported to the
//! caller, which journals it and keeps the loop running.

use std::path::PathBuf;

use sv_core::{GovernorConfig, Host};

use crate::cli::{clear_manual_fan, manual_fan_active};

/// The real machine: policy files, the manual marker, the heartbeat, the published fan source
/// and the AC/battery state.
#[derive(Clone, Debug)]
pub struct FileHost {
    mode_file: PathBuf,
    intent_file: PathBuf,
    manual_fan_file: PathBuf,
    fan_source_file: PathBuf,
    heartbeat: Option<PathBuf>,
}

impl FileHost {
    /// Capture the paths from the (already loaded) configuration.
    #[must_use]
    pub fn new(config: &GovernorConfig) -> Self {
        Self {
            mode_file: config.mode_file.clone(),
            intent_file: config.intent_file.clone(),
            manual_fan_file: config.manual_fan_file.clone(),
            fan_source_file: config.fan_source_file.clone(),
            heartbeat: config.heartbeat.clone(),
        }
    }
}

impl Host for FileHost {
    fn read_mode(&self) -> Option<String> {
        std::fs::read_to_string(&self.mode_file)
            .ok()
            .map(|text| text.trim().to_owned())
    }

    fn read_intent(&self) -> Option<String> {
        std::fs::read_to_string(&self.intent_file)
            .ok()
            .map(|text| text.trim().to_owned())
    }

    fn manual_fan(&self, now: u64) -> bool {
        manual_fan_active(&self.manual_fan_file, now)
    }

    fn clear_manual_fan(&self) -> Result<bool, String> {
        clear_manual_fan(&self.manual_fan_file).map_err(|err| err.to_string())
    }

    fn write_fan_source(&self, source: &str, boot_time: u64) -> Result<(), String> {
        let text = format!("source={source}\nboottime={boot_time}");
        sv_client::policy::write_policy_file(&self.fan_source_file, &text)
            .map_err(|err| format!("{}: {err}", self.fan_source_file.display()))
    }

    fn heartbeat(&self, boot_time: u64) {
        let Some(path) = &self.heartbeat else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, boot_time.to_string());
    }

    fn on_battery(&self) -> Option<bool> {
        let entries = std::fs::read_dir("/sys/class/power_supply").ok()?;
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with("AC") {
                continue;
            }
            if let Ok(value) = std::fs::read_to_string(entry.path().join("online")) {
                if value.trim() == "0" {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
}
