//! Production implementation of the engine's [`Host`] port.
//!
//! The governor loop is I/O-free (round-20 P2); this is the one place that maps its file and
//! power-supply needs onto the real paths from [`GovernorConfig`]. Every call is best-effort,
//! exactly like the helpers it replaced: a missing file or a failed write is reported to the
//! caller, which journals it and keeps the loop running.

use std::path::PathBuf;

use sv_core::{classify_manual_fan, GovernorConfig, Host, ManualFan, PolicyRead};

use crate::cli::clear_manual_fan;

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

/// The kernel's boot id, or `None` when it cannot be read (the boot-time check still applies).
fn boot_id() -> Option<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = text.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

impl Host for FileHost {
    fn read_mode(&self) -> PolicyRead {
        PolicyRead::from_io(std::fs::read_to_string(&self.mode_file))
    }

    fn read_intent(&self) -> PolicyRead {
        PolicyRead::from_io(std::fs::read_to_string(&self.intent_file))
    }

    fn manual_fan(&self, now: u64) -> ManualFan {
        match std::fs::read_to_string(&self.manual_fan_file) {
            Ok(text) => classify_manual_fan(Some(&text), boot_id().as_deref(), now),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ManualFan::Inactive,
            Err(err) => ManualFan::Invalid(err.to_string()),
        }
    }

    fn clear_manual_fan(&self) -> Result<bool, String> {
        clear_manual_fan(&self.manual_fan_file).map_err(|err| err.to_string())
    }

    fn write_fan_source(&self, source: &str, boot_time: u64) -> Result<(), String> {
        // TASKS S9/S13: the boot id is what lets a reader reject a file from an earlier boot
        // (BOOTTIME alone restarts at zero, so a stamp is not a boot identity).
        let boot_id = boot_id().unwrap_or_default();
        let text = format!("source={source}\nboottime={boot_time}\nboot_id={boot_id}");
        sv_client::policy::write_policy_file(&self.fan_source_file, &text)
            .map_err(|err| format!("{}: {err}", self.fan_source_file.display()))
    }

    fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
        let Some(path) = &self.heartbeat else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        std::fs::write(path, boot_time.to_string())
            .map_err(|err| format!("{}: {err}", path.display()))
    }

    fn on_battery(&self) -> Option<bool> {
        // TASKS S8: the classifier is in `sv-core` so `sv`, `sv-hw` and `sv-epp.sh` cannot
        // disagree, and it keys on `type=Mains` rather than the directory name.
        let entries = std::fs::read_dir("/sys/class/power_supply").ok()?;
        let supplies = entries.flatten().map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = std::fs::read_to_string(path.join("type")).unwrap_or_default();
            let online = std::fs::read_to_string(path.join("online")).ok();
            (name, kind, online)
        });
        sv_core::on_battery_from(supplies)
    }
}
