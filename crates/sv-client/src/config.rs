//! The ONE governor-config loader (TASKS r42 S3).
//!
//! The CLI and the tray must agree on where the policy files live. They did not: the tray read
//! `/etc/sv.conf` only for the **socket** and then built `GovernorConfig::default()` for
//! everything else, while `set_intent`/`set_mode` wrote the compiled-in `/var/lib/sv/{tier,mode}`.
//! With a custom `intent_file`/`mode_file` in the config, `sv intent` worked and the tray's
//! buttons silently did nothing (and its display showed the wrong tier).
//!
//! The parsing itself stays in `sv_core::config::GovernorConfig::from_ini` (the engine owns the
//! schema); this module is the file read both binaries share.

use std::path::Path;

use sv_core::Ini;
use sv_core::config::GovernorConfig;

/// Read an INI file into the shared parser, plus a warning when the file EXISTS but cannot be
/// read. Not-found is the normal "use defaults" case; any other error must not look like a
/// clean, default config -- the operator would believe their file is in effect.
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

/// Load the governor tunables (socket + every policy-file path) from an INI file, falling back
/// to the documented defaults when it is missing.
///
/// This is the loader `sv --config` and the tray both use, so a custom path in `/etc/sv.conf`
/// is honoured by both surfaces.
#[must_use]
pub fn governor_config(path: &Path) -> GovernorConfig {
    let (ini, read_warning) = load_ini(path);
    GovernorConfig::from_ini(&ini, read_warning)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sv-client-config-{tag}-{}-{}",
            std::process::id(),
            crate::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A custom policy path in the file must reach the struct (this is what the tray's buttons
    /// and display now follow instead of the compiled-in defaults).
    #[test]
    fn a_custom_policy_path_is_honoured() {
        let dir = scratch("custom");
        let path = dir.join("sv.conf");
        std::fs::write(
            &path,
            format!(
                "[governor]\nsocket = {}/control.sock\nintent_file = {}/tier\nmode_file = {}/mode\n",
                dir.display(),
                dir.display(),
                dir.display()
            ),
        )
        .unwrap();
        let config = governor_config(&path);
        assert_eq!(config.socket, dir.join("control.sock"));
        assert_eq!(config.intent_file, dir.join("tier"));
        assert_eq!(config.mode_file, dir.join("mode"));
        // TASKS r114 T177: a custom mode path warns twice -- the sentinel's emergency direct
        // read AND the sv-epp.path trigger (which only watches the defaults).
        assert_eq!(config.warnings.len(), 2, "{:?}", config.warnings);
        assert!(
            config
                .warnings
                .iter()
                .any(|warning| warning.contains("emergency direct read")),
            "{:?}",
            config.warnings
        );
        assert!(
            config
                .warnings
                .iter()
                .any(|warning| warning.contains("sv-epp.path")),
            "{:?}",
            config.warnings
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r114 T177: every consumer follows the intent path, but `sv-epp.path` does not --
    /// a custom value loses the event trigger and must warn about the 5 s timer.
    #[test]
    fn a_custom_intent_path_warns_about_the_lost_trigger() {
        let dir = scratch("intent");
        let path = dir.join("sv.conf");
        std::fs::write(
            &path,
            format!("[governor]\nintent_file = {}/tier\n", dir.display()),
        )
        .unwrap();
        let config = governor_config(&path);
        assert_eq!(config.intent_file, dir.join("tier"));
        assert_eq!(config.warnings.len(), 1, "{:?}", config.warnings);
        assert!(
            config.warnings[0].contains("5 s sv-epp.timer"),
            "{:?}",
            config.warnings
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing file is the documented defaults, not an error (and no warning).
    #[test]
    fn a_missing_file_is_the_default_config() {
        let dir = scratch("missing");
        let config = governor_config(&dir.join("absent.conf"));
        assert_eq!(config.socket, GovernorConfig::default().socket);
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
