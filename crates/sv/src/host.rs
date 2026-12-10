//! Production implementation of the engine's [`Host`] port.
//!
//! The governor loop is I/O-free (round-20 P2); this is the one place that maps its file and
//! power-supply needs onto the real paths from [`GovernorConfig`]. Every call is best-effort,
//! exactly like the helpers it replaced: a missing file or a failed write is reported to the
//! caller, which journals it and keeps the loop running.

use std::path::PathBuf;

use sv_core::{GovernorConfig, Host, ManualFan, PolicyRead};

use crate::cli::clear_manual_fan;

/// The real machine: policy files, the manual marker, the heartbeat, the published fan source
/// TASKS r154: one `/proc/stat` per-core sample: `(name, total, idle)`.
type CoreSample = Vec<(String, u64, u64)>;
type CoreSampleCache = std::sync::Arc<std::sync::Mutex<Option<CoreSample>>>;

/// and the AC/battery state.
#[derive(Clone, Debug)]
pub struct FileHost {
    mode_file: PathBuf,
    intent_file: PathBuf,
    turbo_file: PathBuf,
    manual_fan_file: PathBuf,
    fan_source_file: PathBuf,
    fan_gate_file: PathBuf,
    die_vote_file: PathBuf,
    /// r214 S3: last successful custom-PL re-assert (`boottime` + `boot_id`), next to
    /// `fan-source`; doctor reads it (r217 S1) because the journal filter drops
    /// `(heartbeat)` (soak does not consume it yet).
    pl_heartbeat_file: PathBuf,
    auto_tier_file: PathBuf,
    heartbeat: Option<PathBuf>,
    /// Round 29 E4: the boot id is constant for a boot, so read it once instead of on every
    /// tick that has a manual marker / writes the fan source.
    boot_id: BootIdCache,
    /// TASKS r84 T107: the previous `/proc/stat` total/idle pair, for the busy % of the
    /// interval. `None` until the first call has stored a sample.
    cpu_sample: std::sync::Arc<std::sync::Mutex<Option<(u64, u64)>>>,
    /// TASKS r154: the previous per-core `(total, idle)` pairs, from the SAME `/proc/stat`
    /// read. `cpu_busy_pct` fills `cpu_cores` so `cpu_busy_cores` is a cache read, not a
    /// second file read.
    cpu_core_sample: CoreSampleCache,
    cpu_cores: std::sync::Arc<std::sync::Mutex<Option<(u8, u8)>>>,
}

/// TASKS r143 S1: the sysfs nodes the governor checks every tick (read-only).
const NO_TURBO_PATH: &str = "/sys/devices/system/cpu/intel_pstate/no_turbo";
const EPP_GLOB: &str = "/sys/devices/system/cpu/cpu*/cpufreq/energy_performance_preference";
/// What the governor PUBLISHES for the root applier.
const LEVER_PATH: &str = "/run/sv-sentinel/lever";
const LEVER_DIRTY_PATH: &str = "/run/sv-sentinel/lever-dirty";

/// TASKS r144 S1: the live `no_turbo` (same overrides as the governor's Host impl).
pub(crate) fn sysfs_no_turbo() -> Option<u8> {
    let path = std::env::var_os("SV_NO_TURBO_PATH")
        .map_or_else(|| PathBuf::from(NO_TURBO_PATH), PathBuf::from);
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// TASKS r144 S1: the live EPP consensus (`mixed`/`missing` are answers).
pub(crate) fn sysfs_epp() -> Option<String> {
    let glob = std::env::var("SV_EPP_GLOB").unwrap_or_else(|_| EPP_GLOB.to_owned());
    let (dir, prefix, suffix) = split_glob(&glob)?;
    let entries = std::fs::read_dir(dir).ok()?;
    let mut first: Option<String> = None;
    let mut mixed = false;
    let mut n = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with(&prefix) && name.ends_with(&suffix)) {
            continue;
        }
        // TASKS r158 S8: this glob's `*` is the numeric CPU index (`cpu0`..`cpuN`), so
        // `cpuidle`/`cpufreq` are NOT CPUs even though they start with `cpu` (measured: the
        // looser check opened two nonexistent EPP paths every tick, and a real file there
        // would have been counted as another CPU in the consensus).
        let Some(index) = name.get(prefix.len()..name.len().saturating_sub(suffix.len())) else {
            continue;
        };
        if index.is_empty() || !index.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let path = entry.path().join("cpufreq/energy_performance_preference");
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let value = text.trim().to_owned();
        n += 1;
        match &first {
            None => first = Some(value),
            Some(seen) if *seen != value => mixed = true,
            _ => {}
        }
    }
    if n == 0 {
        return Some("missing".to_owned());
    }
    Some(if mixed {
        "mixed".to_owned()
    } else {
        first.unwrap_or_else(|| "missing".to_owned())
    })
}

/// TASKS r144 S1: the governor's published lever (`no_turbo`, `epp`); `None` = absent/short.
pub(crate) fn read_lever_file() -> Option<(Option<u8>, Option<String>)> {
    let text = std::fs::read_to_string(lever_path()).ok()?;
    let mut no_turbo = None;
    let mut epp = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("no_turbo=") {
            no_turbo = value.trim().parse().ok();
        } else if let Some(value) = line.strip_prefix("epp=") {
            epp = Some(value.trim().to_owned());
        }
    }
    if no_turbo.is_none() && epp.is_none() {
        return None;
    }
    Some((no_turbo, epp))
}

pub(crate) fn lever_path() -> PathBuf {
    std::env::var_os("SV_LEVER_PATH").map_or_else(|| PathBuf::from(LEVER_PATH), PathBuf::from)
}

pub(crate) fn lever_dirty_path() -> PathBuf {
    std::env::var_os("SV_LEVER_DIRTY_PATH")
        .map_or_else(|| PathBuf::from(LEVER_DIRTY_PATH), PathBuf::from)
}

/// Split a one-star pattern into `(dir, prefix, suffix)` for the CPU-entry name.
///
/// The star is followed by `/`, so the ENTRY-NAME suffix is empty here (`cpu*/cpufreq/...`);
/// the caller must validate what the star matched (the numeric CPU index).
fn split_glob(pattern: &str) -> Option<(PathBuf, String, String)> {
    let star = pattern.find('*')?;
    let (head, tail) = pattern.split_at(star);
    let slash = head.rfind('/')?;
    let dir = PathBuf::from(&head[..slash]);
    let prefix = head[slash + 1..].to_owned();
    // The suffix is only the rest of the ENTRY NAME (the first path segment after the star).
    let rest = tail.trim_start_matches('*');
    let segment = rest.split('/').next().unwrap_or("");
    Some((dir, prefix, segment.to_owned()))
}

impl FileHost {
    /// Capture the paths from the (already loaded) configuration.
    #[must_use]
    pub fn new(config: &GovernorConfig) -> Self {
        Self {
            mode_file: config.mode_file.clone(),
            intent_file: config.intent_file.clone(),
            turbo_file: config.turbo_file.clone(),
            manual_fan_file: config.manual_fan_file.clone(),
            fan_source_file: config.fan_source_file.clone(),
            fan_gate_file: config.fan_gate_file.clone(),
            die_vote_file: config.die_vote_file.clone(),
            pl_heartbeat_file: config.fan_source_file.with_file_name("pl-heartbeat"),
            auto_tier_file: config.auto_tier_file.clone(),
            heartbeat: config.heartbeat.clone(),
            boot_id: BootIdCache::default(),
            cpu_sample: std::sync::Arc::new(std::sync::Mutex::new(None)),
            cpu_core_sample: std::sync::Arc::new(std::sync::Mutex::new(None)),
            cpu_cores: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// The cached boot id, or `None` when it cannot be read (a failed read is not cached).
    fn boot_id(&self) -> Option<&str> {
        self.boot_id.get_with(read_boot_id)
    }

    /// TASKS r156/r157: commit the **aggregate `cpu `** total/idle and the per-core baseline
    /// together. `total`/`idle` here are never a single core's counters.
    fn store_cpu_sample(&self, total: u64, idle: u64, cores: &CoreSample) {
        if let Ok(mut slot) = self.cpu_sample.lock() {
            *slot = Some((total, idle));
        }
        if let Ok(mut slot) = self.cpu_core_sample.lock() {
            *slot = Some(cores.clone());
        }
    }
}

/// A once-per-boot cache for the kernel boot id.
#[derive(Clone, Debug, Default)]
struct BootIdCache(std::sync::OnceLock<String>);

impl BootIdCache {
    fn get_with(&self, read: impl FnOnce() -> Option<String>) -> Option<&str> {
        if let Some(id) = self.0.get() {
            return Some(id.as_str());
        }
        let id = read()?;
        let _ = self.0.set(id);
        self.0.get().map(String::as_str)
    }
}

/// The kernel's boot id, or `None` when it cannot be read (the boot-time check still applies).
fn read_boot_id() -> Option<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = text.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

impl Host for FileHost {
    /// TASKS r147 S1: the executor's record (same boot) -> the local DMI -> fail-closed.
    fn platform(&self) -> sv_core::platform::PlatformRead {
        sv_client::platform::read()
    }

    fn write_ac_defaults(&self, tier: &str, turbo: &str) -> Result<(), String> {
        // r187 S1: same atomic temp+rename writer the CLI uses; never in-place redirection.
        sv_client::policy::write_policy_file(&self.intent_file, tier)
            .map_err(|err| format!("{}: {err}", self.intent_file.display()))?;
        sv_client::policy::write_policy_file(&self.turbo_file, turbo)
            .map_err(|err| format!("{}: {err}", self.turbo_file.display()))
    }

    fn read_mode(&self) -> PolicyRead {
        PolicyRead::from_io(std::fs::read_to_string(&self.mode_file))
    }

    fn read_intent(&self) -> PolicyRead {
        PolicyRead::from_io(std::fs::read_to_string(&self.intent_file))
    }

    fn read_turbo(&self) -> PolicyRead {
        PolicyRead::from_io(std::fs::read_to_string(&self.turbo_file))
    }

    fn read_no_turbo(&self) -> Option<u8> {
        sysfs_no_turbo()
    }

    fn read_epp(&self) -> Option<String> {
        sysfs_epp()
    }

    fn write_lever(
        &self,
        control: &str,
        no_turbo: u8,
        epp: &str,
        boot_time: u64,
    ) -> Result<(), String> {
        let path = lever_path();
        let boot_id = self.boot_id().unwrap_or_default();
        let text = format!(
            "control={control}\nno_turbo={no_turbo}\nepp={epp}\nboottime={boot_time}\nboot_id={boot_id}"
        );
        sv_client::policy::write_policy_file(&path, &text)
            .map_err(|err| format!("{}: {err}", path.display()))
    }

    fn write_lever_dirty(&self, boot_time: u64, reason: &str) -> Result<(), String> {
        let path = lever_dirty_path();
        let seq = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("seq="))
                    .and_then(|value| value.trim().parse::<u64>().ok())
            })
            .unwrap_or(0)
            .saturating_add(1);
        let boot_id = self.boot_id().unwrap_or_default();
        let text = format!("boottime={boot_time}\nreason={reason}\nseq={seq}\nboot_id={boot_id}");
        sv_client::policy::write_policy_file(&path, &text)
            .map_err(|err| format!("{}: {err}", path.display()))
    }

    fn manual_fan(&self, now: u64) -> ManualFan {
        sv_client::state::manual_fan_with_boot(&self.manual_fan_file, now, self.boot_id())
    }

    fn clear_manual_fan(&self) -> Result<bool, String> {
        clear_manual_fan(&self.manual_fan_file).map_err(|err| err.to_string())
    }

    fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
        // TASKS S9/S13: the boot id is what lets a reader reject a file from an earlier boot
        // (BOOTTIME alone restarts at zero, so a stamp is not a boot identity).
        // TASKS r141 S3: `duty=` is what the GOVERNOR holds after this tick's fan write, so a
        // reader can compare it with the executor's claim instead of trusting a one-tick-stale
        // source word.
        let boot_id = self.boot_id().unwrap_or_default();
        let text = format!("source={source}\nduty={duty}\nboottime={boot_time}\nboot_id={boot_id}");
        sv_client::policy::write_policy_file(&self.fan_source_file, &text)
            .map_err(|err| format!("{}: {err}", self.fan_source_file.display()))
    }

    fn write_fan_gate(
        &self,
        gate: &str,
        target_c: i32,
        duty: u8,
        boot_time: u64,
    ) -> Result<(), String> {
        // TASKS r164 S4: same provenance rules as the fan source (boot id + BOOTTIME), so a
        // reader never shows a record from an earlier boot or a dead governor.
        let boot_id = self.boot_id().unwrap_or_default();
        let text = format!(
            "gate={gate}\ntarget_c={target_c}\nduty={duty}\nboottime={boot_time}\nboot_id={boot_id}"
        );
        sv_client::policy::write_policy_file(&self.fan_gate_file, &text)
            .map_err(|err| format!("{}: {err}", self.fan_gate_file.display()))
    }

    fn write_die_vote(
        &self,
        eligible: u64,
        skipped: u64,
        judged: u64,
        boot_time: u64,
    ) -> Result<(), String> {
        // TASKS r237 S1: same provenance as the fan source (boot id + BOOTTIME), so a reader
        // never counts a dead governor's last coverage as current.
        let boot_id = self.boot_id().unwrap_or_default();
        let text = format!(
            "eligible={eligible}\nskipped={skipped}\njudged={judged}\nboottime={boot_time}\nboot_id={boot_id}"
        );
        sv_client::policy::write_policy_file(&self.die_vote_file, &text)
            .map_err(|err| format!("{}: {err}", self.die_vote_file.display()))
    }

    #[allow(clippy::too_many_arguments)]
    fn write_auto_tier(
        &self,
        tier: &str,
        busy: Option<u8>,
        busy_cores: Option<u8>,
        ncpu: Option<u8>,
        load: Option<f64>,
        reason: &str,
        boot_time: u64,
        since: Option<u64>,
        entry_since: Option<u64>,
        exit_since: Option<u64>,
    ) -> Result<(), String> {
        let boot_id = self.boot_id().unwrap_or_default();
        let load = load.map_or_else(String::new, |watts| format!("{watts:.2}"));
        // TASKS r151 S1: additive `busy` key only when known; an old reader ignores it and
        // a manual/old-writer record keeps its exact old shape.
        let busy_line = busy.map_or_else(String::new, |pct| format!("busy={pct}\n"));
        let cores_line = match (busy_cores, ncpu) {
            (Some(busy), Some(total)) => format!("cores={busy}/{total}\n"),
            _ => String::new(),
        };
        // TASKS r43 T3: the three clocks are ADDITIVE keys -- a reader that predates them
        // ignores them, and an old file simply has no keys (the tray renders `--`).
        let clock = |value: Option<u64>| value.map_or_else(String::new, |v| v.to_string());
        let text = format!(
            "tier={tier}\n{busy_line}{cores_line}load={load}\nreason={reason}\nboottime={boot_time}\nboot_id={boot_id}\nsince={}\nentry_since={}\nexit_since={}",
            clock(since),
            clock(entry_since),
            clock(exit_since)
        );
        sv_client::policy::write_policy_file(&self.auto_tier_file, &text)
            .map_err(|err| format!("{}: {err}", self.auto_tier_file.display()))
    }

    fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
        let Some(path) = &self.heartbeat else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        // TASKS S5 (F10): temp + rename, like every other file we publish. `fs::write`
        // truncates first, so the sentinel could read an EMPTY heartbeat, and its
        // `tr -dc '0-9'` then silently falls back to the file's mtime. Content stays plain
        // digits (the helper's trailing newline is filtered by that same `tr`), and the
        // helper refuses to replace a symlink.
        sv_client::policy::write_policy_file(path, &boot_time.to_string())
            .map_err(|err| format!("{}: {err}", path.display()))
    }

    fn write_pl_heartbeat(&self, boot_time: u64) -> Result<(), String> {
        // TASKS r214 S3: same provenance shape as fan-source (BOOTTIME + boot id) so a
        // reader can reject a record from an earlier boot. The routine journal line is
        // filtered; this file is the low-frequency evidence doctor (r217 S1) can read.
        if let Some(parent) = self.pl_heartbeat_file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        let boot_id = self.boot_id().unwrap_or_default();
        let text = format!("boottime={boot_time}\nboot_id={boot_id}");
        sv_client::policy::write_policy_file(&self.pl_heartbeat_file, &text)
            .map_err(|err| format!("{}: {err}", self.pl_heartbeat_file.display()))
    }

    /// TASKS r84 T107: busy % of the interval since the previous call, from `/proc/stat`'s
    /// aggregate `cpu ` line. The first call only stores a sample (`None`): a percentage needs
    /// two points, and guessing one would be exactly the kind of invented fact this project
    /// keeps removing.
    fn cpu_busy_pct(&self) -> Option<u8> {
        // TASKS r155: `cpu_cores` is valid ONLY for a tick whose /proc/stat read produced a
        // usable total AND per-core delta. Clear it FIRST: a read failure or any early return
        // must leave `cpu_busy_cores()` at None, never the previous tick's value.
        if let Ok(mut slot) = self.cpu_cores.lock() {
            *slot = None;
        }
        let path = std::env::var_os("SV_PROC_STAT")
            .map_or_else(|| PathBuf::from("/proc/stat"), PathBuf::from);
        let text = std::fs::read_to_string(path).ok()?;
        // Parse the total AND every `cpuN` line from this ONE read.
        let mut total_sample = None;
        let mut core_sample = Vec::new();
        for line in text.lines() {
            if line.starts_with("cpu ") {
                let fields: Vec<u64> = line
                    .split_whitespace()
                    .skip(1)
                    .filter_map(|value| value.parse().ok())
                    .collect();
                if fields.len() >= 4 {
                    let total: u64 = fields.iter().take(8).sum();
                    let idle = fields[3] + fields.get(4).copied().unwrap_or(0);
                    total_sample = Some((total, idle));
                }
            } else if let Some(rest) = line.strip_prefix("cpu") {
                let mut parts = rest.split_whitespace();
                let Some(name) = parts.next() else { continue };
                if !name.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let fields: Vec<u64> = parts.filter_map(|value| value.parse().ok()).collect();
                if fields.len() >= 4 {
                    let total: u64 = fields.iter().take(8).sum();
                    let idle = fields[3] + fields.get(4).copied().unwrap_or(0);
                    core_sample.push((format!("cpu{name}"), total, idle));
                }
            }
        }
        let (total, idle) = total_sample?;
        if core_sample.is_empty() {
            return None;
        }
        let previous_total = *self.cpu_sample.lock().ok()?;
        let previous_cores = self.cpu_core_sample.lock().ok()?.clone();
        let (Some((prev_total, prev_idle)), Some(previous_cores)) =
            (previous_total, previous_cores)
        else {
            // First complete sample: it is the baseline, not a decision.
            self.store_cpu_sample(total, idle, &core_sample);
            return None;
        };
        let delta_total = total.saturating_sub(prev_total);
        let delta_idle = idle.saturating_sub(prev_idle);
        if delta_total == 0 {
            // TASKS r157: a zero total delta also gets a new baseline. Removing cores lowers
            // the aggregate total, so the old (larger) baseline would otherwise make every
            // later tick saturate to 0 and hold forever.
            self.store_cpu_sample(total, idle, &core_sample);
            return None;
        }
        let by_name: std::collections::BTreeMap<&str, (u64, u64)> = previous_cores
            .iter()
            .map(|(name, core_total, core_idle)| (name.as_str(), (*core_total, *core_idle)))
            .collect();
        let mut busy_cores = 0u64;
        for (name, core_total, core_idle) in &core_sample {
            // TASKS r156/r157: a NEW core (no previous entry) or a non-advancing core cannot
            // be judged THIS tick -- but it must become part of the baseline, or every later
            // tick would miss it again and the controller would hold forever. Commit the
            // AGGREGATE total/idle, never this loop's core counters.
            let Some((prev_total, prev_idle)) = by_name.get(name.as_str()) else {
                self.store_cpu_sample(total, idle, &core_sample);
                return None;
            };
            let delta = core_total.saturating_sub(*prev_total);
            let idle_delta = core_idle.saturating_sub(*prev_idle);
            if delta == 0 {
                self.store_cpu_sample(total, idle, &core_sample);
                return None;
            }
            if delta.saturating_sub(idle_delta) as f64 * 100.0 / delta as f64 > 50.0 {
                busy_cores += 1;
            }
        }
        let ncpu = u8::try_from(core_sample.len()).unwrap_or(u8::MAX);
        if let Ok(mut slot) = self.cpu_cores.lock() {
            *slot = Some((u8::try_from(busy_cores).unwrap_or(u8::MAX), ncpu));
        }
        // Commit BOTH samples only after every check passed.
        self.store_cpu_sample(total, idle, &core_sample);
        let busy = delta_total.saturating_sub(delta_idle) as f64 * 100.0 / delta_total as f64;
        Some(busy.round().clamp(0.0, 100.0) as u8)
    }

    fn cpu_busy_cores(&self) -> Option<(u8, u8)> {
        // Filled by the `cpu_busy_pct` call earlier in the same tick (same /proc/stat read).
        *self.cpu_cores.lock().ok()?
    }

    fn on_battery(&self) -> Option<bool> {
        // Round 30 S8: one read-directory implementation, shared with the CLI (`sv policy`)
        // through `sv-client`. `sv-hw` keeps its own copy on purpose (it must not depend on
        // the client crate); `sv-epp.sh` asks `sv policy`, so all three agree.
        sv_client::state::on_battery()
    }

    fn write_turbo_guard(
        &self,
        allow: bool,
        reason: &str,
        skin: Option<i32>,
        vr: Option<i32>,
        die: Option<i32>,
        boot_time: u64,
        flip: bool,
    ) -> Result<(), String> {
        let main = std::env::var_os("SV_TURBO_GUARD").map_or_else(
            || std::path::PathBuf::from(sv_core::TURBO_GUARD_FILE),
            Into::into,
        );
        let flip_path = std::env::var_os("SV_TURBO_GUARD_FLIP").map_or_else(
            || {
                main.with_file_name(format!(
                    "{}-flip",
                    main.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("turbo-guard")
                ))
            },
            Into::into,
        );
        let boot_id = self.boot_id().unwrap_or_default();
        let value = |value: Option<i32>| value.map_or_else(|| "-".to_owned(), |v| v.to_string());
        let body = format!(
            "allow={}\nreason={}\nskin={}\nvr={}\ndie={}\nboottime={boot_time}\nboot_id={boot_id}",
            u8::from(allow),
            reason,
            value(skin),
            value(vr),
            value(die)
        );
        let result = sv_client::policy::write_policy_file(&main, &body)
            .and_then(|()| {
                if flip {
                    let body = format!(
                        "allow={}\nreason={}\nboottime={boot_time}\nboot_id={boot_id}",
                        u8::from(allow),
                        reason
                    );
                    sv_client::policy::write_policy_file(&flip_path, &body)
                } else {
                    Ok(())
                }
            })
            .map_err(|err| format!("{}: {err}", main.display()));
        if result.is_err() {
            // A failed refresh must not leave the previous `allow` readable: remove both and
            // let the reader treat missing as deny (TASKS r109 T151).
            let _ = std::fs::remove_file(&main);
            let _ = std::fs::remove_file(&flip_path);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::BootIdCache;

    /// TASKS S5 (F10): the sentinel reads this file at an arbitrary moment, so a truncated
    /// (empty) heartbeat must be impossible -- `fs::write` truncates before it writes, and
    /// the sentinel's `tr -dc '0-9'` would then fall back to the mtime. The write is
    /// temp + rename, the content is digits only, and no `.tmp` is left behind.
    #[test]
    fn the_heartbeat_is_written_atomically_and_leaves_no_temp_file() {
        use crate::config::GovernorConfig;
        use sv_core::Host;
        let dir = std::env::temp_dir().join(format!(
            "sv-heartbeat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = dir.join("heartbeat");
        let config = GovernorConfig {
            heartbeat: Some(path.clone()),
            ..GovernorConfig::default()
        };
        let host = crate::host::FileHost::new(&config);
        host.heartbeat(12_345).expect("write the heartbeat");

        let text = std::fs::read_to_string(&path).expect("read the heartbeat");
        // Plain digits (the helper's newline is harmless: the sentinel filters non-digits).
        assert_eq!(text.trim(), "12345");
        assert!(
            text.chars().all(|c| c.is_ascii_digit() || c == '\n'),
            "{text:?}"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("list the directory")
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name != "heartbeat")
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );

        // A second write replaces it in place (rename over the old file).
        host.heartbeat(12_350).expect("rewrite the heartbeat");
        assert_eq!(
            std::fs::read_to_string(&path)
                .expect("read the heartbeat")
                .trim(),
            "12350"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r155: the per-core cache is valid only for the tick that read /proc/stat
    /// successfully. A failed read, a missing total line, or a zero delta must clear it;
    /// otherwise the auto tier would act on the previous tick's `(busy, ncpu)`.
    #[test]
    fn cpu_busy_cores_is_cleared_on_every_incomplete_sample() {
        use crate::config::GovernorConfig;
        use sv_core::Host;
        let _env = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!(
            "sv-proc-stat-{}-{}",
            std::process::id(),
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).expect("tmpdir");
        let path = dir.join("stat");
        let old = std::env::var_os("SV_PROC_STAT");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_PROC_STAT", &path) };
        let host = crate::host::FileHost::new(&GovernorConfig::default());
        let proc_stat = |user: u64| {
            // Real shape: aggregate = sum of the per-core rows.
            let mut text = format!("cpu {} 0 0 0 0 0 0 0 0 0\n", user * 8);
            for i in 0..8 {
                text.push_str(&format!("cpu{i} {user} 0 0 0 0 0 0 0 0 0\n"));
            }
            text
        };

        // First complete sample is the baseline: no decision yet.
        std::fs::write(&path, proc_stat(100)).unwrap();
        assert_eq!(host.cpu_busy_pct(), None);
        assert_eq!(host.cpu_busy_cores(), None);

        // Second sample: 100 % busy on every core -> 8/8.
        std::fs::write(&path, proc_stat(200)).unwrap();
        assert_eq!(host.cpu_busy_pct(), Some(100));
        assert_eq!(host.cpu_busy_cores(), Some((8, 8)));

        // Missing the total `cpu ` line: the per-core result must be cleared, not reused.
        let mut only_cores = String::new();
        for i in 0..8 {
            only_cores.push_str(&format!("cpu{i} 300 0 0 0 0 0 0 0 0 0\n"));
        }
        std::fs::write(&path, only_cores).unwrap();
        assert_eq!(host.cpu_busy_pct(), None);
        assert_eq!(
            host.cpu_busy_cores(),
            None,
            "a missing total is not a sample"
        );

        // Unreadable file: also cleared.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(host.cpu_busy_pct(), None);
        assert_eq!(host.cpu_busy_cores(), None, "a failed read is not a sample");

        // Identical content -> delta_total == 0 -> no decision, no stale cores.
        std::fs::write(&path, proc_stat(200)).unwrap();
        assert_eq!(host.cpu_busy_pct(), None);
        assert_eq!(host.cpu_busy_cores(), None, "zero delta is not a sample");

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_PROC_STAT") };
        if let Some(old) = old {
            // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            unsafe { std::env::set_var("SV_PROC_STAT", old) };
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r156 S1: a new `cpuN` line must not freeze the controller forever. The tick
    /// that first sees it returns None, but commits the new core SET as the baseline, so the
    /// next tick can compute (9/9). Removing a core likewise recovers.
    #[test]
    fn cpu_busy_cores_recovers_after_a_core_is_added_or_removed() {
        use crate::config::GovernorConfig;
        use sv_core::Host;
        let _env = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!(
            "sv-proc-stat-hotplug-{}-{}",
            std::process::id(),
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).expect("tmpdir");
        let path = dir.join("stat");
        let old = std::env::var_os("SV_PROC_STAT");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_PROC_STAT", &path) };
        let host = crate::host::FileHost::new(&GovernorConfig::default());
        // Real /proc/stat shape: the aggregate `cpu` row is the SUM of the per-core rows.
        // `stuck` pins one core's counters so its delta is zero on that tick.
        let proc_stat = |user: u64, idle: u64, cores: usize, stuck: Option<(usize, u64)>| {
            let core_value = |i: usize| {
                if stuck.is_some_and(|(s, _)| s == i) {
                    stuck.unwrap().1
                } else {
                    user
                }
            };
            let sum_user: u64 = (0..cores).map(&core_value).sum();
            // /proc/stat fields: user nice system idle iowait ...; keep idle at index 3.
            let sum_idle = idle * u64::try_from(cores).unwrap();
            let mut text = format!("cpu {sum_user} 0 0 {sum_idle} 0 0 0 0 0 0\n");
            for i in 0..cores {
                text.push_str(&format!(
                    "cpu{i} {} 0 0 {idle} 0 0 0 0 0 0\n",
                    core_value(i)
                ));
            }
            text
        };

        std::fs::write(&path, proc_stat(100, 700, 8, None)).unwrap();
        assert_eq!(host.cpu_busy_pct(), None); // baseline
        std::fs::write(&path, proc_stat(200, 700, 8, None)).unwrap();
        assert_eq!(host.cpu_busy_pct(), Some(100));
        assert_eq!(host.cpu_busy_cores(), Some((8, 8)));

        // cpu8 appears: this tick cannot compute, but the AGGREGATE total/idle becomes the
        // new baseline (not cpu8's own counters).
        std::fs::write(&path, proc_stat(300, 700, 9, None)).unwrap();
        assert_eq!(host.cpu_busy_pct(), None);
        assert_eq!(host.cpu_busy_cores(), None);
        // Next tick: the average uses the aggregate delta (100 %), not a single core's.
        std::fs::write(&path, proc_stat(400, 700, 9, None)).unwrap();
        assert_eq!(
            host.cpu_busy_pct(),
            Some(100),
            "aggregate baseline after hot-add"
        );
        assert_eq!(host.cpu_busy_cores(), Some((9, 9)));

        // Removing cores lowers the aggregate total: one None baseline, then recovery.
        std::fs::write(&path, proc_stat(500, 700, 7, None)).unwrap();
        assert_eq!(host.cpu_busy_pct(), None);
        assert_eq!(host.cpu_busy_cores(), None);
        std::fs::write(&path, proc_stat(600, 700, 7, None)).unwrap();
        assert_eq!(host.cpu_busy_pct(), Some(100));
        assert_eq!(host.cpu_busy_cores(), Some((7, 7)));

        // Add the 8th core back (one None), then a zero-delta core (one None), then recover.
        std::fs::write(&path, proc_stat(700, 700, 8, None)).unwrap();
        assert_eq!(host.cpu_busy_pct(), None);
        std::fs::write(&path, proc_stat(800, 700, 8, None)).unwrap();
        assert_eq!(host.cpu_busy_pct(), Some(100));
        assert_eq!(host.cpu_busy_cores(), Some((8, 8)));
        std::fs::write(&path, proc_stat(900, 700, 8, Some((3, 800)))).unwrap();
        assert_eq!(host.cpu_busy_pct(), None);
        assert_eq!(host.cpu_busy_cores(), None);
        std::fs::write(&path, proc_stat(1000, 700, 8, None)).unwrap();
        assert_eq!(
            host.cpu_busy_pct(),
            Some(100),
            "aggregate baseline after zero core"
        );
        assert_eq!(host.cpu_busy_cores(), Some((8, 8)));

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_PROC_STAT") };
        if let Some(old) = old {
            // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            unsafe { std::env::set_var("SV_PROC_STAT", old) };
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round 29 E4: the boot id is read once per boot; a failed read is not cached, so a
    /// later tick can still succeed.
    #[test]
    fn the_boot_id_is_read_once_and_a_failure_is_not_cached() {
        let cache = BootIdCache::default();
        let mut reads = 0;
        let first = cache
            .get_with(|| {
                reads += 1;
                Some("boot-a".to_owned())
            })
            .map(str::to_owned);
        assert_eq!(first.as_deref(), Some("boot-a"));
        let second = cache
            .get_with(|| {
                reads += 1;
                Some("boot-b".to_owned())
            })
            .map(str::to_owned);
        assert_eq!(second.as_deref(), Some("boot-a"), "the cache wins");
        assert_eq!(reads, 1, "the kernel is asked exactly once");

        let failing = BootIdCache::default();
        let mut attempts = 0;
        assert!(
            failing
                .get_with(|| {
                    attempts += 1;
                    None
                })
                .is_none()
        );
        assert_eq!(attempts, 1);
        // A failure must not be remembered as "no boot id forever".
        assert_eq!(
            failing
                .get_with(|| {
                    attempts += 1;
                    Some("boot-late".to_owned())
                })
                .map(str::to_owned)
                .as_deref(),
            Some("boot-late")
        );
        assert_eq!(attempts, 2);
    }

    /// TASKS r158 S8: the EPP glob's `*` is the numeric CPU index. `cpuidle`/`cpufreq` also
    /// start with `cpu`; the looser match opened their EPP path (ENOENT) every tick and would
    /// have counted a real file there as another CPU -- a false `mixed` consensus. The decoys
    /// below are READABLE on purpose: the scan must ignore them for their name, not because
    /// the read failed.
    #[test]
    fn the_epp_scan_counts_only_cpu_index_entries() {
        // TASKS r168 S1: this test sets SV_EPP_GLOB too, so it must serialise with every
        // other env-mutating test in the crate (the 2024 unsafe env writes rely on it).
        let _env = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!(
            "sv-epp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        for (name, value) in [
            ("cpu0", "performance"),
            ("cpu1", "performance"),
            ("cpuidle", "power"),
            ("cpufreq", "power"),
        ] {
            let path = dir.join(name).join("cpufreq");
            std::fs::create_dir_all(&path).expect("create the fake cpufreq dir");
            std::fs::write(path.join("energy_performance_preference"), value).expect("write epp");
        }
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe {
            std::env::set_var(
                "SV_EPP_GLOB",
                dir.join("cpu*/cpufreq/energy_performance_preference"),
            )
        };
        assert_eq!(super::sysfs_epp().as_deref(), Some("performance"));
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_EPP_GLOB") };
        let _ = std::fs::remove_dir_all(dir);
    }
}
