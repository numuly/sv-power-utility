//! The read-only acpi_call probe (TASKS r129 T222/T223).
//!
//! The executor binds `/proc/acpi/call`; when the acpi_call module is not installed or not
//! loaded there is no EC writer at all, and fan/PL are the firmware's. This module answers
//! exactly one question -- "does the mailbox exist?" -- and never touches the EC: the mailbox
//! is write-then-read and has a single writer.
//!
//! `SV_ACPI_CALL` overrides the path, the same way the sentinel's `SV_SENTINEL_ACPI_CALL`
//! does, so a drill can prove the degradation without unloading a kernel module.

use std::path::PathBuf;

/// Where the acpi_call mailbox normally lives.
pub const DEFAULT_ACPI_CALL: &str = "/proc/acpi/call";

/// The mailbox path for this process (`SV_ACPI_CALL`, else [`DEFAULT_ACPI_CALL`]).
#[must_use]
pub fn call_path() -> PathBuf {
    std::env::var_os("SV_ACPI_CALL").map_or_else(|| PathBuf::from(DEFAULT_ACPI_CALL), Into::into)
}

/// Whether an EC mailbox exists at all.
///
/// The check is EXISTENCE, not "can I open it for reading": the governor runs as the `sv`
/// service account (uid 970) while `/proc/acpi/call` is `0660 root:root`, so a `File::open`
/// here reported "no module" on a machine where the module was loaded and the executor was
/// merely dead. That inverted `Dark`/`Broken` on the first r129 real-machine run (measured
/// 2026-11-18: the governor published the die-only allow while `sv-hw` was stopped with the
/// module present). `metadata` answers the only question this module has; a path that cannot
/// even be stat'ed (missing, or a broken mount) has no writer behind it.
#[must_use]
pub fn writer_present() -> bool {
    std::fs::metadata(call_path()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The override is the documented drill seam: a path that does not exist must read as
    /// "no writer", an existing path as "writer present". The environment is process-global,
    /// so the test pins it and restores it.
    #[test]
    fn the_override_decides_missing_and_present() {
        let _env = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!("sv-acpi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch");
        let mailbox = dir.join("call");
        std::fs::write(&mailbox, "").expect("mailbox");

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_ACPI_CALL", dir.join("absent")) };
        assert_eq!(call_path(), dir.join("absent"));
        assert!(!writer_present(), "a missing path has no writer");

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_ACPI_CALL", &mailbox) };
        assert!(writer_present(), "an existing mailbox has a writer");

        // Presence, not readability: a directory can be stat'ed and cannot be opened for
        // reading as a mailbox. The probe must still say "the module is there" (the
        // uid-970-vs-0660-root:root case above is the same shape).
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_ACPI_CALL", &dir) };
        assert!(
            writer_present(),
            "existence must not depend on read permission"
        );

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_ACPI_CALL") };
        std::fs::remove_dir_all(&dir).ok();
    }
}
