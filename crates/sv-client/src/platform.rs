//! TASKS r147 S1: read the platform decision the EXECUTOR recorded, falling back to the same
//! DMI + allowlist the executor uses. Every surface (status, overview, menu, tray, doctor)
//! reads through here, so they cannot disagree about whether this machine is supported.
//!
//! The allowlist itself is [`sv_core::platform::platform_support`]; this module is only I/O.

use std::path::PathBuf;

use sv_core::platform::{PlatformRead, PlatformSource};

/// The executor's record (0644, world-readable, written before it drops privileges).
pub const RECORD_PATH: &str = "/run/sv-platform/platform";

fn override_path(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| PathBuf::from(default), PathBuf::from)
}

/// The record path (`SV_PLATFORM_RECORD` for tests/drills).
#[must_use]
pub fn record_path() -> PathBuf {
    override_path("SV_PLATFORM_RECORD", RECORD_PATH)
}

/// The DMI directory (`SV_DMI_DIR`, then `SV_HW_DMI_DIR` for drills, else the real one).
#[must_use]
pub fn dmi_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SV_DMI_DIR") {
        return PathBuf::from(dir);
    }
    override_path("SV_HW_DMI_DIR", "/sys/class/dmi/id")
}

/// The platform decision for this machine: a same-boot record, else the DMI, else unknown
/// (fail-closed). Never a guess.
#[must_use]
pub fn read() -> PlatformRead {
    read_record().unwrap_or_else(read_dmi)
}

/// The executor's record, when it is for THIS boot and complete.
fn read_record() -> Option<PlatformRead> {
    let text = std::fs::read_to_string(record_path()).ok()?;
    let (mut id, mut supported, mut forced, mut boot_id) = (None, None, None, None);
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "id" => id = Some(value.to_owned()),
            "supported" => supported = Some(value == "yes"),
            "forced" => forced = Some(value == "yes"),
            "boot_id" => boot_id = Some(value.to_owned()),
            _ => {}
        }
    }
    // Same rule as fan-source/auto-tier: a record without a boot id, or from another boot,
    // is not evidence about THIS machine.
    let boot_id = boot_id.filter(|id| !id.is_empty())?;
    if sv_client_boot()?.as_str() != boot_id.as_str() {
        return None;
    }
    Some(PlatformRead {
        id: id.filter(|id| !id.is_empty()),
        supported,
        forced: forced.unwrap_or(false),
        source: PlatformSource::Record,
    })
}

/// The local DMI answer (the same predicate the executor uses).
fn read_dmi() -> PlatformRead {
    let path = dmi_dir().join("product_name");
    let Ok(text) = std::fs::read_to_string(path) else {
        return PlatformRead::unknown();
    };
    let name = text.trim();
    if name.is_empty() {
        return PlatformRead::unknown();
    }
    PlatformRead::new(name, false, PlatformSource::Dmi)
}

fn sv_client_boot() -> Option<String> {
    crate::state::boot_id()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &std::path::Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).expect("parent");
        std::fs::write(path, text).expect("write");
    }

    /// TASKS r147 S1: the record wins when it is THIS boot; an old-boot record is ignored and
    /// the DMI is used; an unreadable DMI is unknown (fail-closed).
    #[test]
    fn the_record_wins_only_for_this_boot() {
        let _env = crate::test_env::lock();
        let dir =
            std::env::temp_dir().join(format!("sv-platform-{}", crate::policy::unique_suffix()));
        let record = dir.join("platform");
        let dmi = dir.join("dmi");
        write(&dmi.join("product_name"), "CFSV1-2\n");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_PLATFORM_RECORD", &record) };
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_DMI_DIR", &dmi) };

        // No record -> the DMI.
        let read = super::read();
        assert_eq!(read.source, PlatformSource::Dmi);
        assert_eq!(read.id.as_deref(), Some("CFSV1-2"));
        assert_eq!(read.supported, Some(true));

        // A current-boot record wins, including its forced flag.
        let boot = crate::state::boot_id().expect("boot id");
        write(
            &record,
            &format!("id=XPS-13\nsupported=no\nforced=no\nboot_id={boot}\n"),
        );
        let read = super::read();
        assert_eq!(read.source, PlatformSource::Record);
        assert_eq!(read.supported, Some(false));
        assert_eq!(read.id.as_deref(), Some("XPS-13"));

        // An OLD boot's record is ignored.
        write(
            &record,
            "id=XPS-13\nsupported=no\nforced=no\nboot_id=00000000-0000-0000-0000-000000000000\n",
        );
        let read = super::read();
        assert_eq!(
            read.source,
            PlatformSource::Dmi,
            "an old record is not evidence"
        );

        // No record, no DMI -> unknown (fail-closed).
        std::fs::remove_file(record).ok();
        std::fs::remove_file(dmi.join("product_name")).ok();
        let read = super::read();
        assert_eq!(read.source, PlatformSource::Unknown);
        assert_eq!(read.supported, None);
        assert!(!read.may_drive());

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_PLATFORM_RECORD") };
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_DMI_DIR") };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
