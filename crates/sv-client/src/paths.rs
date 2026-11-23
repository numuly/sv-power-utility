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

// TASKS r176 S1/S3: ONE read point for the packaging path overrides. Defaults are this
// machine's single-node layout; a package may point them at %{_bindir}, %{_libexecdir}, etc.
// Empty values fall back to the default, so `SV_BINDIR=` cannot silently disable the layout.
const DEFAULT_BINDIR: &str = "/usr/local/bin";
const DEFAULT_LIBEXECDIR: &str = "/usr/local/lib/sv";
const DEFAULT_DOCDIR: &str = "/usr/local/share/doc/sv";
const DEFAULT_DEPLOY_MANIFEST: &str = "/usr/local/lib/sv/manifest.sha256";

fn path_override(key: &str, default: impl Into<PathBuf>) -> PathBuf {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| default.into())
}

/// Directory holding `sv`, `sv-hw`, `sv-tray` and the soak helpers (`SV_BINDIR`).
#[must_use]
pub fn bindir() -> PathBuf {
    path_override("SV_BINDIR", DEFAULT_BINDIR)
}

/// Directory holding the three helper scripts and the deploy manifest (`SV_LIBEXECDIR`).
#[must_use]
pub fn libexecdir() -> PathBuf {
    path_override("SV_LIBEXECDIR", DEFAULT_LIBEXECDIR)
}

/// Directory holding the design doc named in the units' `Documentation=` (`SV_DOCDIR`).
#[must_use]
pub fn docdir() -> PathBuf {
    path_override("SV_DOCDIR", DEFAULT_DOCDIR)
}

/// The installed tray binary written into its user unit and desktop entry.
/// `SV_TRAY_INSTALLED_BIN` wins, then `SV_BINDIR/sv-tray`, then the default layout.
/// `SV_TRAY_BIN` is a separate test/drill override and is deliberately NOT read here.
#[must_use]
pub fn installed_tray_bin() -> PathBuf {
    path_override("SV_TRAY_INSTALLED_BIN", bindir().join("sv-tray"))
}

/// The deploy manifest read by `sv doctor` (`SV_DEPLOY_MANIFEST`).
#[must_use]
pub fn deploy_manifest() -> PathBuf {
    path_override("SV_DEPLOY_MANIFEST", DEFAULT_DEPLOY_MANIFEST)
}

/// The three tiers in menu order (`power-saver` .. `performance`).
/// The tier menu: `auto` (round 33 S3) plus the three fixed presets.
pub const TIERS: [&str; 4] = ["auto", "power-saver", "balanced", "performance"];

/// Menu index of the control mode: 0 = `system` (firmware), 1 = `sv` (closed loop).
///
/// Anything that is not exactly `sv` is the default `system`, matching the governor.
#[must_use]
pub fn mode_index(mode: &str) -> usize {
    usize::from(mode == "sv")
}

/// Menu index of the tier; an unrecorded intent falls back to balanced.
#[must_use]
pub fn tier_index(intent: &str) -> usize {
    TIERS
        .iter()
        .position(|&tier| tier == intent)
        .unwrap_or_else(|| {
            TIERS
                .iter()
                .position(|&tier| tier == "balanced")
                .unwrap_or(0)
        })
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

    /// TASKS r176 S1/S3: defaults are unchanged and each override has one reader.
    #[test]
    fn packaging_path_overrides_and_precedence() {
        let _env = crate::test_env::lock();
        let keys = [
            "SV_BINDIR",
            "SV_LIBEXECDIR",
            "SV_DOCDIR",
            "SV_TRAY_INSTALLED_BIN",
            "SV_DEPLOY_MANIFEST",
        ];
        let saved: Vec<_> = keys
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe {
            for key in keys {
                std::env::remove_var(key);
            }
        }
        assert_eq!(bindir(), PathBuf::from("/usr/local/bin"));
        assert_eq!(libexecdir(), PathBuf::from("/usr/local/lib/sv"));
        assert_eq!(docdir(), PathBuf::from("/usr/local/share/doc/sv"));
        assert_eq!(
            installed_tray_bin(),
            PathBuf::from("/usr/local/bin/sv-tray")
        );
        assert_eq!(
            deploy_manifest(),
            PathBuf::from("/usr/local/lib/sv/manifest.sha256")
        );

        // SAFETY: same lock and mitigation as above.
        unsafe {
            std::env::set_var("SV_BINDIR", "/tmp/opencode/bin");
            std::env::set_var("SV_LIBEXECDIR", "/tmp/opencode/lib");
            std::env::set_var("SV_DOCDIR", "/tmp/opencode/doc");
            std::env::set_var("SV_DEPLOY_MANIFEST", "/tmp/opencode/manifest.sha256");
            std::env::set_var("SV_BINDIR", ""); // empty must fall back, not become "."
        }
        assert_eq!(bindir(), PathBuf::from("/usr/local/bin"));
        // SAFETY: same lock and mitigation as above.
        unsafe { std::env::set_var("SV_BINDIR", "/tmp/opencode/bin") };
        assert_eq!(bindir(), PathBuf::from("/tmp/opencode/bin"));
        assert_eq!(libexecdir(), PathBuf::from("/tmp/opencode/lib"));
        assert_eq!(docdir(), PathBuf::from("/tmp/opencode/doc"));
        assert_eq!(
            deploy_manifest(),
            PathBuf::from("/tmp/opencode/manifest.sha256")
        );
        assert_eq!(
            installed_tray_bin(),
            PathBuf::from("/tmp/opencode/bin/sv-tray")
        );
        // SAFETY: same lock and mitigation as above.
        unsafe { std::env::set_var("SV_TRAY_INSTALLED_BIN", "/tmp/opencode/other-tray") };
        assert_eq!(
            installed_tray_bin(),
            PathBuf::from("/tmp/opencode/other-tray")
        );

        // SAFETY: same lock and mitigation as above.
        unsafe {
            for (key, value) in saved {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}
