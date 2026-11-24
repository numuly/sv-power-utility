// TASKS S5 (F10): the binaries are where an unsafe block could hide; the lib crates
// already forbid it, so the entry points must not be the exception.
// TASKS r168 S1: production builds forbid unsafe; only `cfg(test)` may use the
// NOTIFY_ENV-serialised unsafe env writes in this module's tests.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! sv-tray — the SV Power Utility tray icon.
//!
//! A **policy client** (docs/archive/UI-DESIGN.md §6.4): it READS status/state from the executor's socket to
//! display them, and its only WRITE is the governor's intent file. It never sends the executor
//! a command, so it cannot become a second strategy source -- and it never touches
//! /proc/acpi/call, because the EC has exactly one serialized accessor and a tray poking the
//! mailbox would be a second one (docs/archive/UI-DESIGN.md §0, hard constraint 1).
//!
//! ## Show / hide / quit
//!
//! The tray process exists **only while the icon is showing** (2026-11-07): there is no
//! "hidden but resident" state. Hiding is "remember `hidden=1` and exit"; the remembered flag
//! is what `--at-login` reads, so the next login stays quiet. Showing is the same path as
//! starting: spawn the item. The menu therefore has a single exit item, `Quit tray`.
//!
//! The single-instance token is a unix socket, so a second launch can forward a command to
//! the instance that already owns the icon:
//!
//! * `sv-tray`             — manual launch: show the icon (and remember "visible")
//! * `sv-tray --at-login`  — the autostart entry: exit immediately when hidden was remembered
//! * `sv-tray --show`      — no-op when running, otherwise start visible
//! * `sv-tray --hide`      — remember hidden and stop the running tray (or just remember it)
//! * `sv-tray --quit`      — stop the tray; the remembered state is unchanged
//! * `sv-tray --status`    — running / not running (hidden|visible at next login)
//! * `sv-tray autostart on|off|status` — the per-user login entry (and the app-menu entry);
//!   `off` only affects the next login, `--quit` stops the tray that is running now
//!
//! The hidden state lives in `$XDG_STATE_HOME/sv/tray.state` (usually
//! `~/.local/state/sv/tray.state`): per user, no root, and independent of the system units.
//!
//! Degraded path (docs/archive/UI-DESIGN.md §6.4): a desktop with no StatusNotifierItem host cannot show a
//! tray at all. The tray menu is the whole UI (TASKS T7): there is no separate panel window,
//! so no second binary and no GUI toolkit dependency.

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use sv_client::paths::{installed_tray_bin, tier_index};
use sv_client::present::{self, Text, View, text};

/// Sentinel index for "no radio item is selected" (TASKS S14).
///
/// `ksni::menu::RadioGroup` carries a plain `usize`, so there is no `None`; an index past the
/// end selects nothing, which is what an INVALID policy file must show. Highlighting a
/// fallback while the label says `invalid` claims a state the file does not have.
const NO_SELECTION: usize = usize::MAX;
use sv_client::paths::DEFAULT_GOVERNOR_CONFIG as CONF;
use sv_client::policy::write_policy_file;
use sv_client::{TIERS, governor_config};
use sv_core::{GovernorConfig, PolicySource};

/// How often a visible tray refreshes its view. The loop blocks on a channel in between, so
/// this is the only thing that wakes it -- there is no polling tick. 5 s is the documented
/// upper bound: ksni has no hover event, so the tooltip still needs a periodic refresh.
const REFRESH: Duration = Duration::from_secs(5);
/// Per-request deadline for the menu-open refresh (2026-11-07 A1). Two requests at most
/// (status + state), so a silent executor costs <= 280 ms and the menu still opens.
const MENU_REFRESH_TIMEOUT: Duration = Duration::from_millis(140);
/// Deadline for the refresh that runs after a menu CLICK (TASKS r42 S2). The `RadioGroup`
/// callbacks run on the ksni task that serves the handle, so the 8 s `read_view` deadline used
/// to freeze the menu when the executor was wedged. Same budget as the menu-open hook: the
/// point is to notice the change and get out, not to wait for a dead executor.
const CLICK_REFRESH_TIMEOUT: Duration = MENU_REFRESH_TIMEOUT;
/// How long the tray may keep showing the last temperature while `state` keeps failing.
///
/// 30 s is six 5 s refreshes: enough to ride out a single transient, short enough that a
/// permanently broken `state` path stops the temperature from being a status lie (round 18
/// S1). The timestamp lives in the main loop, NOT in [`View`]: `View` equality drives the
/// "no change, no update" A1 optimization and a per-tick timestamp would defeat it.
const TEMP_STALE_AFTER: Duration = Duration::from_secs(30);
/// TASKS r43.3 T10: how long a missing power READING may reuse the last measured watts.
///
/// Three refresh periods: the executor can legitimately return `null` for one frame (two
/// display reads closer than its 0.5 s RAPL window), so a single empty frame must not blank the
/// header; a permanently broken RAPL path ends at no `W` instead of an old number.
const POWER_STALE_AFTER: Duration = Duration::from_secs(15);
/// The installed tray path written into the user unit and the desktop entry. Never use
/// `current_exe()` here: `autostart on` from a development build would bake in
/// `target/release/...` (r43.3 T10). r176 S1: the shared reader honours
/// `SV_TRAY_INSTALLED_BIN`, then `SV_BINDIR`, then the single-node default.
fn deployed_bin() -> String {
    installed_tray_bin().to_string_lossy().into_owned()
}

#[cfg(test)]
mod trip_watch_tests {
    use super::*;

    /// `SV_NOTIFY_SEND` is process-global: serialize the tests that set it.
    static NOTIFY_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn scratch(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-trip-{name}-{}",
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        (dir.clone(), dir.join("last_trip"))
    }

    /// A fake `notify-send` that appends its arguments to a log; `FAKE_NOTIFY_FAIL=1` makes
    /// it exit non-zero.
    fn fake_notify(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let log = dir.join("notify.log");
        let bin = dir.join("notify-send");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/bash\necho \"$*\" >> {}\n[ -n \"${{FAKE_NOTIFY_FAIL:-}}\" ] && exit 1\nexit 0\n",
                log.display()
            ),
        )
        .expect("fake notify");
        let mut perms = std::fs::metadata(&bin).expect("stat").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&bin, perms).expect("chmod");
        (bin, log)
    }

    /// TASKS r89 T114: the first read is only a baseline; a change notifies exactly once.
    #[test]
    fn notify_only_on_a_change_after_the_baseline() {
        let (dir, path) = scratch("baseline");
        let (notify, log) = fake_notify(&dir);
        let _guard = NOTIFY_ENV.lock().unwrap_or_else(|err| err.into_inner());
        // SAFETY: serialized by the NOTIFY_ENV mutex in this module, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_NOTIFY_SEND", &notify) };
        let text = sv_client::present::text_for("en_US.UTF-8");
        let mut watch = TripWatch::default();

        std::fs::write(&path, "1000\n").expect("trip");
        assert_eq!(watch.observe(&path), None, "the first read is a baseline");
        assert!(!log.exists(), "no notification for a historical trip");

        assert_eq!(watch.observe(&path), None, "same content: no repeat");
        // TASKS r118 T200: a realistic epoch, and the body must show a TIME, not the number.
        std::fs::write(&path, "1794911134\n").expect("trip");
        let trip = watch.observe(&path).expect("a change is reported");
        assert_eq!(trip, "1794911134");
        watch.notify(&text, &trip);
        let lines = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(lines.lines().count(), 1, "{lines}");
        assert!(lines.contains("thermal sentinel tripped"), "{lines}");
        assert!(
            lines.contains("2026-") && lines.contains(':'),
            "the trip time must be formatted: {lines}"
        );
        assert!(!lines.contains("1794911134"), "{lines}");

        // The same trip again (a writer that rewrites the same time) is not announced twice.
        assert_eq!(watch.observe(&path), None);
        // SAFETY: serialized by the NOTIFY_ENV mutex in this module, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_NOTIFY_SEND") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failing notifier is logged once and never retried per tick.
    #[test]
    fn notify_failure_is_logged_once() {
        let (dir, path) = scratch("failure");
        let (notify, _log) = fake_notify(&dir);
        let _guard = NOTIFY_ENV.lock().unwrap_or_else(|err| err.into_inner());
        // SAFETY: serialized by the NOTIFY_ENV mutex in this module, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_NOTIFY_SEND", &notify) };
        // SAFETY: serialized by the NOTIFY_ENV mutex in this module, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("FAKE_NOTIFY_FAIL", "1") };
        let text = sv_client::present::text_for("en_US.UTF-8");
        let mut watch = TripWatch::default();
        std::fs::write(&path, "1\n").expect("trip");
        assert_eq!(watch.observe(&path), None);
        std::fs::write(&path, "2\n").expect("trip");
        let trip = watch.observe(&path).expect("change");
        watch.notify(&text, &trip);
        assert!(watch.logged_failure, "the failure must be recorded once");
        // SAFETY: serialized by the NOTIFY_ENV mutex in this module, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_NOTIFY_SEND") };
        // SAFETY: serialized by the NOTIFY_ENV mutex in this module, and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("FAKE_NOTIFY_FAIL") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing trip file is not a trip.
    #[test]
    fn notify_ignores_a_missing_or_empty_file() {
        let (dir, path) = scratch("missing");
        let mut watch = TripWatch::default();
        assert_eq!(watch.observe(&path), None);
        std::fs::write(&path, "  \n").expect("empty trip");
        assert_eq!(watch.observe(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tier radio's index order is `TIERS` (r43: the only radio axis left).
    #[test]
    fn the_tiers_map_to_the_radio_indices() {
        assert_eq!(tier_index("auto"), 0);
        assert_eq!(tier_index("power-saver"), 1);
        assert_eq!(tier_index("balanced"), 2);
        assert_eq!(tier_index("performance"), 3);
        assert_eq!(tier_index(""), 2, "no intent means balanced");
    }

    /// TASKS r114 T176: the tray's turbo row shares the terminal menu's five-state rule.
    #[test]
    fn the_tray_turbo_row_cycles_or_says_why_not() {
        let mut view = View {
            reachable: true,
            on_ac: Some(true),
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned())),
            turbo: sv_core::Turbo::On,
            ..View::default()
        };
        assert_eq!(turbo_action(&view), TurboAction::Cycle);

        view.control = sv_core::classify_control(sv_core::PolicyRead::Value("nonsense".to_owned()));
        assert_eq!(
            turbo_action(&view),
            TurboAction::Inert(TurboInert::ModeInvalid)
        );

        // r186 S1: a manual tier under sv keeps the two-way choice on battery.
        view.control = sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned()));
        view.on_ac = Some(false);
        assert_eq!(turbo_action(&view), TurboAction::Cycle);

        view.tier = sv_core::classify_tier(sv_core::PolicyRead::Value("auto".to_owned()));
        assert!(
            matches!(turbo_action(&view), TurboAction::Inert(_)),
            "the auto tier stays hidden on battery"
        );
        view.tier = sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned()));

        view.on_ac = None;
        assert_eq!(turbo_action(&view), TurboAction::Inert(TurboInert::Unknown));
        view.on_ac = Some(true);
        view.reachable = false;
        assert_eq!(turbo_action(&view), TurboAction::Inert(TurboInert::Unknown));

        view.reachable = true;
        view.tier = sv_core::classify_tier(sv_core::PolicyRead::Value("auto".to_owned()));
        assert_eq!(
            turbo_action(&view),
            TurboAction::Inert(TurboInert::AutoTier)
        );

        // Firmware mode can still pin it (r110 T156); the label shows the current value.
        view.control = sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned()));
        view.tier = sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned()));
        assert_eq!(turbo_action(&view), TurboAction::Cycle);
        let text = sv_client::present::text();
        assert_eq!(
            turbo_menu_label(&view, &text),
            format!("{}: {}", text.turbo_label, text.on_word)
        );

        // An inert label carries the reason (no transient notification in ksni).
        view.on_ac = Some(false);
        let label = turbo_menu_label(&view, &text);
        assert_eq!(label, text.turbo_note_battery);
    }

    /// TASKS r132 T228: no acpi_call is not "unknown". The turbo row still cycles (policy
    /// file + die-only line), while the firmware switch is checked-but-disabled, labelled
    /// only `由固件管理` (r173 S1: no redundant `(不适用)` on a greyed row), and a stale
    /// click writes nothing.
    #[test]
    fn a_dark_tray_cycles_turbo_and_disables_the_firmware_switch() {
        use ksni::Tray as _;
        let mut view = View {
            reachable: false,
            no_ec_writer: true,
            on_ac: Some(true),
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned())),
            turbo: sv_core::Turbo::Auto,
            ..View::default()
        };
        assert_eq!(turbo_action(&view), TurboAction::Cycle);
        view.tier = sv_core::classify_tier(sv_core::PolicyRead::Value("auto".to_owned()));
        assert_eq!(
            turbo_action(&view),
            TurboAction::Inert(TurboInert::AutoTier)
        );
        view.tier = sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned()));

        let dir = std::env::temp_dir().join(format!(
            "sv-tray-dark-{}-{}",
            std::process::id(),
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: dir.join("control.sock"),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            ..GovernorConfig::default()
        };
        std::fs::write(&config.mode_file, "sv\n").unwrap();
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::new(Mutex::new(view)),
            config: config.clone(),
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
        };

        let (label, checked, enabled, activate) = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Checkmark(item) => {
                    Some((item.label, item.checked, item.enabled, item.activate))
                }
                _ => None,
            })
            .expect("the firmware toggle");
        assert_eq!(label, text().menu_firmware);
        assert!(
            !label.contains(text().not_applicable),
            "the disabled row must not repeat `{}`: {label:?}",
            text().not_applicable
        );
        assert!(checked, "the firmware already owns fan/PL");
        assert!(!enabled, "the switch has nothing to do");
        (activate)(&mut tray);
        assert_eq!(
            std::fs::read_to_string(&config.mode_file).unwrap(),
            "sv\n",
            "a dark click must not write the mode file"
        );

        // A silent executor WITH a mailbox keeps the old behaviour: enabled, unchecked.
        let broken = View {
            reachable: false,
            no_ec_writer: false,
            ..tray.snapshot()
        };
        *tray.view.lock().unwrap() = broken;
        let (_, checked, enabled, _) = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Checkmark(item) => Some((item.label, item.checked, item.enabled, ())),
                _ => None,
            })
            .expect("the firmware toggle");
        assert!(!checked);
        assert!(enabled);

        // The real READER must carry the policy fields too: the bug that made the live tray
        // say "unknown" was the Err branch dropping `on_ac`/`turbo`, not the menu builder.
        std::fs::write(&config.turbo_file, "on\n").unwrap();
        std::fs::write(&config.intent_file, "performance\n").unwrap();
        let read = read_view_with_timeout(&config, Duration::from_millis(50));
        assert!(!read.reachable);
        assert_eq!(read.turbo, sv_core::Turbo::On);
        assert_eq!(read.tier.name(), Some("performance"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r118 T199: the firmware toggle must WRITE what it shows. An invalid mode file
    /// is displayed as firmware, so its click repairs to `system`; a missing file is the
    /// default `system`, so its click opens the closed loop (`sv`).
    #[test]
    fn the_firmware_toggle_writes_what_it_shows() {
        let dir = std::env::temp_dir().join(format!("sv-tray-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mode");

        let invalid = sv_core::classify_control(sv_core::PolicyRead::Invalid("garbage".to_owned()));
        assert!(present::firmware_on(&invalid), "invalid shows as firmware");
        write_policy_file(&path, present::firmware_toggle_write(&invalid)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "system\n");

        std::fs::remove_file(&path).unwrap();
        let missing = sv_core::classify_control(sv_core::PolicyRead::Missing);
        assert!(
            present::firmware_on(&missing),
            "missing is the system default"
        );
        write_policy_file(&path, present::firmware_toggle_write(&missing)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "sv\n");

        let managed = sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned()));
        assert!(!present::firmware_on(&managed));
        assert_eq!(present::firmware_toggle_write(&managed), "system");
        let firmware = sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned()));
        assert!(present::firmware_on(&firmware));
        assert_eq!(present::firmware_toggle_write(&firmware), "sv");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r118 T200: the trip notification must show a TIME, not the raw epoch.
    #[test]
    fn the_trip_notification_formats_the_epoch() {
        let stamp = TripWatch::trip_stamp("1794911134");
        assert!(
            stamp.contains("2026-") && stamp.contains(':'),
            "expected a formatted time, got {stamp:?}"
        );
        assert!(!stamp.contains("1794911134"));
        // Garbage (or a future format) is passed through unchanged, never invented.
        assert_eq!(TripWatch::trip_stamp("not-a-time"), "not-a-time");
    }

    #[test]
    fn a_live_instance_refuses_a_second_claim_and_releases_on_exit() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sv-tray-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = dir.join("sv-tray.lock");

        // Keep the first listener alive for the duration of the check: dropping it would
        // release the address and make the second claim succeed.
        let first = claim_single_instance(&token);
        assert!(
            matches!(first, Claim::Started(_)),
            "the first claim wins the token"
        );
        assert!(
            matches!(claim_single_instance(&token), Claim::Running),
            "a live holder refuses a second claim"
        );
        // The holder exiting unlinks its socket; the token is then reclaimable, so a crash never
        // wedges the tray permanently.
        std::fs::remove_file(&token).unwrap();
        assert!(
            matches!(claim_single_instance(&token), Claim::Started(_)),
            "a released token is reclaimable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Express the user's tier: write the intent file the governor reads (TASKS T3).
///
/// **Write-then-rename**, not in place: the intent file may be owned by root (the soak driver
/// maintains it), and an in-place write then needs write permission on THAT FILE, which the
/// desktop user does not have -- the buttons silently did nothing. The DIRECTORY is
/// group-writable (sv-ctl), so creating our own temp file there and renaming over the
/// target needs only directory write, and the rename is atomic for the governor reading it.
fn set_intent(config: &GovernorConfig, tier: &str) -> Result<(), String> {
    // r184 S1: a tier boundary crossing pins the effective turbo once, then the intent.
    let snapshot = sv_client::read_policy_snapshot(config);
    let parsed = sv_core::Intent::parse(tier).map_err(|err| format!("cannot set intent {err}"))?;
    let turbo_write = sv_core::policy::turbo_for_tier_change(snapshot.intent, parsed, &snapshot);
    write_policy_file(&config.intent_file, tier)
        .map_err(|err| format!("cannot set intent {}: {err}", config.intent_file.display()))?;
    if let Some(turbo) = turbo_write {
        write_policy_file(&config.turbo_file, turbo.name()).map_err(|err| {
            format!(
                "tier changed, but writing the turbo file {}: {err}",
                config.turbo_file.display()
            )
        })?;
    }
    Ok(())
}

fn read_view(config: &GovernorConfig) -> View {
    read_view_with_timeout(config, Duration::from_secs(8))
}

/// Read one `Snapshot` with the caller's deadline. The typed decoder (and the fallback for an
/// executor that predates `Snapshot`) lives in `sv-client`, so the tray never parses JSON.
///
/// TASKS r43.2 T7: the tray does NOT read PPD any more (no `busctl` child every 5 s); the
/// system power profile lives in `sv status`.
fn read_view_with_timeout(config: &GovernorConfig, timeout: Duration) -> View {
    // TASKS C2: the tray reads the policy through the ONE snapshot reader, with the SAME
    // governor config the CLI uses (TASKS r42 S3: socket, intent_file, mode_file, ...).
    let policy = sv_client::read_policy_snapshot(config);
    // Round 29 E3: full status + the LEAN EC state (7 reads instead of 11). An older executor
    // refuses `snapshot-lean` and the client falls back to `snapshot`.
    let mut view = match sv_client::snapshot::read_lean(&config.socket, timeout) {
        // TASKS r44 T19: the words/layout come from the shared presenter; the tray only reads.
        // The tray never shows the PPD row; it reads no PPD.
        Ok(snapshot) => sv_client::present::view(&snapshot, &policy, None),
        Err(err) => View {
            tier: policy.tier_read(),
            control: policy.control_read(),
            error: err,
            // TASKS r130 T225: no mailbox at all is "the firmware owns the fan", not
            // "the executor went silent". A mailbox that EXISTS keeps the old sentence.
            no_ec_writer: !sv_client::acpi::writer_present(),
            // TASKS r132 T228: the same fields the terminal menu carries; without `on_ac`
            // the turbo row wrongly reads "unknown" in the dark.
            on_ac: policy.on_ac,
            turbo: policy.turbo,
            ..View::default()
        },
    };
    // TASKS r95 T129: the CPU package temperature is local sysfs, not an executor field; read
    // it here and keep `present::view` pure.
    view.cpu_c = sv_client::cpu_temp_c();
    view
}

/// A complete refresh for the menu-open hook: `None` means "keep the cached view".
///
/// A status answer without a state answer is not enough for the menu (the temperature line
/// would go blank), and a timeout is exactly the "executor wedged" case the hook must survive.
fn read_view_fresh(config: &GovernorConfig, timeout: Duration) -> Option<View> {
    let view = read_view_with_timeout(config, timeout);
    // TASKS r43.4 T13: reachable is enough. A missing temperature/power is filled by the
    // shared carry merge (30 s / 15 s); requiring `t_max.is_some()` here made a single failed
    // `state` read (or a fresh RAPL baseline) skip the merge entirely.
    view.reachable.then_some(view)
}

/// When the last successful temperature/power read happened (TASKS r43.4 T13).
///
/// Kept OUTSIDE [`View`] on purpose: [`View`] equality drives the A1 "no change, no update"
/// rule, and a per-tick timestamp would defeat it.
#[derive(Clone, Copy, Debug, Default)]
struct CarryStamps {
    temp: Option<Instant>,
    power: Option<Instant>,
}

/// Note which display values a FRESH read actually carried (never the merged ones).
///
/// An unreachable read clears both stamps: an outage must not let old values come back.
fn note_fresh(stamps: &mut CarryStamps, fresh: &View, now: Instant) {
    if !fresh.reachable {
        *stamps = CarryStamps::default();
        return;
    }
    if fresh.t_max.is_some() {
        stamps.temp = Some(now);
    }
    if fresh.power_w.is_some() {
        stamps.power = Some(now);
    }
}

/// Fill a REACHABLE fresh view's missing display values from the cache, within the bounds.
///
/// TASKS r43.4 T13: ONE merge for all three read paths (the 5 s tick, the menu-open hook and a
/// menu click). They used to diverge: the menu/click path replaced the view outright and could
/// drop the watts for a tick even though the 5 s path carried them. A missing temperature is
/// filled for 30 s (one failed `state` read), a missing power for 15 s (the executor's RAPL
/// window) -- and a permanently broken path ends at `-`/no `W`, not an old number.
fn merge_carry(fresh: &mut View, cached: &View, stamps: &CarryStamps, now: Instant) {
    if !fresh.reachable {
        return;
    }
    if fresh.t_max.is_none()
        && stamps
            .temp
            .is_some_and(|at| now.saturating_duration_since(at) < TEMP_STALE_AFTER)
    {
        fresh.t_max = cached.t_max;
        // TASKS r95 T129: the top row names the hottest EC PART, so carry the sensor map
        // with the scalar; carrying only `t_max` would leave the part name unknown.
        fresh.temps = cached.temps.clone();
    }
    if fresh.power_w.is_none()
        && stamps
            .power
            .is_some_and(|at| now.saturating_duration_since(at) < POWER_STALE_AFTER)
    {
        fresh.power_w = cached.power_w;
    }
}

/// Store `fresh` only when it differs, returning the A1 "should update the SNI" signal.
///
/// [`View`] deliberately carries no timestamp (round 18 S1), so a carried temperature is
/// identical on the next tick and this returns `false`: the "no change, no update" property
/// survives the stale bound.
fn replace_if_changed(cached: &mut View, fresh: View) -> bool {
    if *cached == fresh {
        false
    } else {
        *cached = fresh;
        true
    }
}

/// Cross-thread requests. The menu callback and the IPC listener **send** one of these; the
/// main loop performs the action. Calling `Handle::shutdown()` from inside a menu callback
/// would deadlock -- ksni runs the callback on the same task that serves the handle.
///
/// A channel (not a 100 ms polling tick) is what makes a click immediate and an idle tray
/// completely quiet: the loop blocks in `recv_timeout()`.
///
/// `Quit` is the only signal (2026-11-07): a tray that is not showing the icon has no reason
/// to exist, so "hide" is "remember hidden, then quit" rather than a resident hidden state.
///
/// TASKS r59: the source is carried so a normal exit leaves a trace (`quit (menu|ipc)`) --
/// the tray used to vanish without a single log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Quit(QuitSource),
}

/// Who asked the tray to quit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitSource {
    /// The menu's last item.
    Menu,
    /// `sv-tray --quit` / `--hide` over the single-instance socket.
    Ipc,
}

impl QuitSource {
    const fn as_str(self) -> &'static str {
        match self {
            QuitSource::Menu => "menu",
            QuitSource::Ipc => "ipc",
        }
    }
}

struct Tray {
    view: Arc<Mutex<View>>,
    /// The governor config this tray follows: the executor socket AND the policy-file paths
    /// (TASKS r42 S3 -- a custom `intent_file`/`mode_file` must reach the buttons too).
    config: GovernorConfig,
    signals: Sender<Signal>,
    /// Shared with the main loop (TASKS r43.4 T13): the menu-open/click paths must carry the
    /// same display values as the 5 s tick instead of replacing the view outright.
    stamps: Arc<Mutex<CarryStamps>>,
    /// TASKS r146 S1: the last policy-write failure, shown as a disabled menu row (an
    /// eprintln alone is invisible to someone clicking a radio button).
    last_error: Arc<Mutex<Option<String>>>,
    /// TASKS r147 S2: tests pin the platform decision (the production tray reads the same
    /// record -> DMI chain as `sv`); `None` = read it.
    platform_override: Option<sv_core::platform::PlatformRead>,
}

impl Tray {
    /// Note what a fresh read carried, then fill what it lacked from the cache (T13).
    fn absorb(&self, mut fresh: View) -> View {
        let now = Instant::now();
        let stamps = {
            let mut stamps = self
                .stamps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            note_fresh(&mut stamps, &fresh, now);
            *stamps
        };
        let cached = self.snapshot();
        merge_carry(&mut fresh, &cached, &stamps, now);
        fresh
    }

    fn refresh(&self) {
        // TASKS r42 S2: a click runs on the ksni task, so the 8 s `read_view` deadline would
        // freeze the menu. A short deadline + "keep the cached view" is enough; the 5 s loop
        // refreshes everything else. (Same rule as the menu-open hook.)
        let Some(fresh) = read_view_fresh(&self.config, CLICK_REFRESH_TIMEOUT) else {
            return;
        };
        let fresh = self.absorb(fresh);
        match self.view.lock() {
            Ok(mut view) => *view = fresh,
            // TASKS S16: a poisoned lock (a panic while another thread held it) must not be
            // papered over with a default view -- keep what the guard still holds and say so.
            Err(err) => {
                let mut view = err.into_inner();
                view.reachable = false;
                view.error = "state lock poisoned".to_owned();
            }
        }
    }

    /// The view for rendering. A poisoned lock keeps the last known values and carries the
    /// error, instead of silently turning into an empty "unreachable" panel (TASKS S16).
    fn snapshot(&self) -> View {
        match self.view.lock() {
            Ok(view) => view.clone(),
            Err(err) => {
                let mut view = err.into_inner().clone();
                view.reachable = false;
                view.error = "state lock poisoned".to_owned();
                view
            }
        }
    }

    /// TASKS r146 S1: remember a failed policy write so the menu can SHOW it.
    fn note_write(&self, result: Result<(), String>) {
        let mut slot = self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match result {
            Ok(()) => *slot = None,
            Err(err) => {
                eprintln!("sv-tray: {err}");
                *slot = Some(err);
            }
        }
    }

    /// The current write failure, for the menu row.
    fn write_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Express a tier (TASKS T3): a policy preset for the governor, not a hardware write.
    fn set_tier(&mut self, tier: &str) {
        let result = set_intent(&self.config, tier);
        self.note_write(result);
        self.refresh();
    }

    /// The firmware toggle (r43 §2): checked means `mode=system`; clicking flips it.
    ///
    /// It is a POLICY write like `sv mode`, so it stays available when the executor is
    /// unreachable -- the file takes effect when the executor/the loop is back.
    fn toggle_firmware(&mut self) {
        let view = self.snapshot();
        // TASKS r132 T228: the item is disabled in the dark, and this guard keeps a stale
        // click from writing the mode file anyway.
        if present::firmware_inert(&view, &text()).is_some() {
            self.refresh();
            return;
        }
        // TASKS r118 T199: what is DISPLAYED decides what the click writes. An invalid mode
        // file shows "firmware" and must repair to `system`; a missing file is the default
        // `system` and its click opens the closed loop (`sv`).
        let mode = present::firmware_toggle_write(&view.control);
        self.set_mode(mode);
    }

    /// TASKS r147 S2: the menu callbacks go through these. The plain `set_tier`/`set_mode`
    /// stay unguarded (tests drive them directly); the CLICK path refuses on an unsupported
    /// platform, so a disabled item plus a stale click cannot write a policy file.
    fn set_tier_guarded(&mut self, tier: &str) {
        if let Some(notice) = self.platform_refusal() {
            self.note_write(Err(notice));
            self.refresh();
            return;
        }
        self.set_tier(tier);
    }

    fn toggle_firmware_guarded(&mut self) {
        if let Some(notice) = self.platform_refusal() {
            self.note_write(Err(notice));
            self.refresh();
            return;
        }
        self.toggle_firmware();
    }

    /// r184 S1: a manual-tier radio choice writes on/off directly; no three-state cycle.
    fn set_turbo_guarded(&mut self, value: &'static str) {
        if let Some(notice) = self.platform_refusal() {
            self.note_write(Err(notice));
            self.refresh();
            return;
        }
        let result = write_policy_file(&self.config.turbo_file, value).map_err(|err| {
            format!(
                "cannot set turbo {}: {err}",
                self.config.turbo_file.display()
            )
        });
        self.note_write(result);
        self.refresh();
    }

    /// The platform decision (test override, else the real chain).
    fn platform_state(&self) -> sv_core::platform::PlatformRead {
        self.platform_override
            .clone()
            .unwrap_or_else(sv_client::platform::read)
    }

    /// The platform sentence when this build may not drive the machine.
    fn platform_refusal(&self) -> Option<String> {
        let platform = self.platform_state();
        (!platform.may_drive()).then(|| {
            present::platform_notice(&platform, &text())
                .unwrap_or_else(|| "unsupported-platform".to_owned())
        })
    }

    /// Express the control mode (TASKS A): hand everything back (`system`) or run the loop.
    fn set_mode(&mut self, mode: &str) {
        let result = write_policy_file(&self.config.mode_file, mode)
            .map_err(|err| format!("cannot set mode {}: {err}", self.config.mode_file.display()));
        self.note_write(result);
        self.refresh();
    }

    /// Ask the main loop to do something. A send error means the loop is gone (shutdown),
    /// which is not worth reporting from a menu callback.
    fn signal(&self, signal: Signal) {
        let _ = self.signals.send(signal);
    }
}

// ---------------------------------------------------------------------------
// TASKS r89 T114: the sentinel's trip -> a desktop notification
// ---------------------------------------------------------------------------

/// Watch the sentinel's trip file. The tray is the only process next to the user's session,
/// so it is the one that can raise a notification (a root service cannot reach the session
/// bus reliably).
///
/// Rules: the FIRST read only records a baseline (a tray started after a trip must not
/// replay it), identical content is never notified twice, and a failed `notify-send` is
/// logged ONCE and then dropped -- no per-tick retry, no error dialog.
#[derive(Debug, Default)]
struct TripWatch {
    last: Option<String>,
    logged_failure: bool,
}

impl TripWatch {
    /// Read the trip file; `Some(content)` when it CHANGED after the baseline was recorded.
    fn observe(&mut self, path: &Path) -> Option<String> {
        let content = std::fs::read_to_string(path).ok()?.trim().to_owned();
        if content.is_empty() {
            return None;
        }
        if self.last.as_deref() == Some(content.as_str()) {
            return None;
        }
        let first = self.last.is_none();
        self.last = Some(content.clone());
        if first {
            return None;
        }
        Some(content)
    }

    /// Format the trip file's EPOCH for people: `2026-11-17 18:25`.
    ///
    /// TASKS r118 T200: the file's content is a Unix epoch used for the sentinel's cooldown
    /// arithmetic, so it must stay numeric on disk; only the notification formats it. Users
    /// saw "the fan was handed back to cool at 1794911134".
    fn trip_stamp(raw: &str) -> String {
        let raw = raw.trim();
        let Ok(epoch) = raw.parse::<i64>() else {
            return raw.to_owned();
        };
        let formatted = std::process::Command::new("date")
            .args(["-d", &format!("@{epoch}"), "+%F %H:%M"])
            .output();
        match formatted {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if text.is_empty() {
                    raw.to_owned()
                } else {
                    text
                }
            }
            // No usable `date`: keep the raw value rather than inventing a time.
            _ => raw.to_owned(),
        }
    }

    /// Raise one notification for `trip` (the "at …" part comes from the file's content).
    fn notify(&mut self, text: &Text, trip: &str) {
        let program = std::env::var("SV_NOTIFY_SEND").unwrap_or_else(|_| "notify-send".to_owned());
        let stamp = Self::trip_stamp(trip);
        let body = text.trip_body.replace("{}", &stamp);
        let result = std::process::Command::new(&program)
            .arg(text.trip_title)
            .arg(&body)
            .status();
        let failed = match result {
            Ok(status) => !status.success(),
            Err(_) => true,
        };
        if failed && !self.logged_failure {
            self.logged_failure = true;
            eprintln!("sv-tray: notify-send failed; trip {trip} was not announced");
        }
    }
}

/// Where the sentinel keeps `last_trip` (`SV_SENTINEL_STATE` is the drill/test override).
fn sentinel_state_dir() -> std::path::PathBuf {
    std::env::var_os("SV_SENTINEL_STATE")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/run/sv-sentinel"))
}

/// Why the tray's turbo row will not change anything (TASKS r114 T176).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurboInert {
    ModeInvalid,
    Battery,
    Unknown,
    AutoTier,
}

/// What a click on the tray's turbo row should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurboAction {
    /// `auto -> on -> off -> auto`, writing only the turbo file.
    Cycle,
    /// Refused: show the reason in the label instead of pretending a write happened.
    Inert(TurboInert),
}

/// The ONE rule for the tray's turbo row, shared with the terminal menu's `run_turbo`
/// semantics: a policy-file write only, never an executor request. Five states are covered:
/// mode invalid, battery, power unknown/unreachable, the sv+auto tier, and the cycling case.
fn turbo_action(view: &View) -> TurboAction {
    if view.control.source == PolicySource::Invalid {
        return TurboAction::Inert(TurboInert::ModeInvalid);
    }
    // r186 S1: a manual tier under sv may choose on/off on battery; auto tier and mode=system
    // keep the old battery refusal. The temperature guard still decides whether `on` applies.
    let sv_manual =
        view.control.name() == Some("sv") && view.tier.name().is_some_and(|name| name != "auto");
    if view.on_ac == Some(false) && !sv_manual {
        return TurboAction::Inert(TurboInert::Battery);
    }
    // TASKS r132 T228: the turbo policy file (plus the die-only safety line) still works
    // with no acpi_call; only a silent executor with a mailbox present is unknown.
    if (!view.reachable && !view.no_ec_writer) || view.on_ac.is_none() {
        return TurboAction::Inert(TurboInert::Unknown);
    }
    // TASKS r105 T145: with the auto tier sv manages turbo; a manual pin is inert until 2-4.
    if view.control.name() == Some("sv") && view.tier.name() == Some("auto") {
        return TurboAction::Inert(TurboInert::AutoTier);
    }
    TurboAction::Cycle
}

/// The turbo row's label as tested under r174/r183. r184 S1 replaced the single cycling row
/// with a two-option radio group, so this helper is test-only now.
#[cfg(test)]
fn turbo_menu_label(view: &View, t: &Text) -> String {
    match turbo_action(view) {
        TurboAction::Inert(TurboInert::ModeInvalid) => t.turbo_note_mode_invalid.to_owned(),
        TurboAction::Inert(TurboInert::Battery) => t.turbo_note_battery.to_owned(),
        TurboAction::Inert(TurboInert::Unknown) => t.turbo_note_unknown.to_owned(),
        TurboAction::Inert(TurboInert::AutoTier) => t.turbo_note_auto_tier.to_owned(),
        TurboAction::Cycle => {
            let word = match view.turbo {
                sv_core::Turbo::Auto => t.turbo_auto,
                sv_core::Turbo::On => t.on_word,
                sv_core::Turbo::Off => t.off_word,
            };
            format!("{}: {word}", t.turbo_label)
        }
    }
}

fn item(label: impl Into<String>, enabled: bool, f: fn(&mut Tray)) -> MenuItem<Tray> {
    MenuItem::Standard(StandardItem {
        label: label.into(),
        enabled,
        activate: Box::new(f),
        ..Default::default()
    })
}

/// A read-only, informative row (the header and every details row).
///
/// `Disposition::Informative` is what tells the host "this is a state, not an action"; the
/// starred TASKS r43 layout keeps exactly one such row at the top and the rest in the submenu.
fn info(label: impl Into<String>) -> MenuItem<Tray> {
    MenuItem::Standard(StandardItem {
        label: label.into(),
        enabled: false,
        disposition: ksni::menu::Disposition::Informative,
        ..Default::default()
    })
}

fn radio(label: impl Into<String>, enabled: bool) -> RadioItem {
    RadioItem {
        label: label.into(),
        enabled,
        ..Default::default()
    }
}

fn submenu(label: impl Into<String>, submenu: Vec<MenuItem<Tray>>) -> MenuItem<Tray> {
    MenuItem::SubMenu(ksni::menu::SubMenu {
        label: label.into(),
        submenu,
        ..Default::default()
    })
}

/// The `详情` submenu: diagnostics only. Nothing here is actionable (r43 §2).
fn details(view: &View, t: &Text) -> Vec<MenuItem<Tray>> {
    // TASKS r44 T19: the rows are the presenter's; this only wraps them as read-only items.
    sv_client::present::details_rows(view, t)
        .into_iter()
        .map(info)
        .collect()
}

impl ksni::Tray for Tray {
    // A left click opens the menu rather than doing something invisible: the tray's whole
    // job is to make the state and the actions reachable in one gesture.
    const MENU_ON_ACTIVATE: bool = true;

    /// Refresh right before the menu opens (2026-11-07 A1), with a deadline short enough that
    /// a wedged executor cannot delay the menu. On any timeout/incomplete answer the cached
    /// view stays, so the menu still opens in <= 300 ms.
    fn menu_about_to_show(&mut self) {
        if let Some(fresh) = read_view_fresh(&self.config, MENU_REFRESH_TIMEOUT) {
            // TASKS r43.4 T13: the menu path goes through the same carry merge as the 5 s
            // tick, so a just-restarted executor (no RAPL baseline yet) cannot drop the `W`.
            let fresh = self.absorb(fresh);
            if let Ok(mut view) = self.view.lock() {
                *view = fresh;
            }
        }
    }

    fn id(&self) -> String {
        "sv-tray".to_owned()
    }

    fn title(&self) -> String {
        "SV Power Utility".to_owned()
    }

    /// The five state icons (r43 §4). The names exist in breeze; a host with another theme
    /// falls back to its own generic icon by name, which is why the normal state is the last
    /// arm rather than a lookup that could fail.
    /// r43.1 (owner): the icon is FIXED. The state is text (header/tooltip), so the icon does
    /// not flicker between five glyphs as the machine moves between tiers.
    fn icon_name(&self) -> String {
        "temperature-normal".to_owned()
    }

    /// Three lines at most: the state line, the fan claim, the PL/PPD line (r43 §3). The claim
    /// is a CLAIM (0x79 is write-only) and the tooltip never presents it as a read-back.
    /// ONE line (r43.2, owner's final call): the current tier only (`自动 → 平衡`, `性能`,
    /// `省电(电池)`, `固件管理`, `手动 · 45 %`, `执行器不可达`, `自动 → 平衡(记录过期)`).
    /// Power/temperature/fan/PL/PPD/rules/next live in the header, the details or the CLI.
    fn tool_tip(&self) -> ksni::ToolTip {
        let view = self.snapshot();
        ksni::ToolTip {
            title: "SV Power Utility".to_owned(),
            description: sv_client::present::tooltip_line(&view, &text()),
            ..Default::default()
        }
    }

    /// The r43 layout: one status line, ONE tier axis, the firmware toggle, the details
    /// submenu and quit. Diagnostics live in `详情`; the tiers are inert while the firmware
    /// owns the machine (the same rule as before, just one axis instead of two).
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let view = self.snapshot();
        let t = text();
        // TASKS r147 S2: ONE platform decision (the executor's record -> DMI -> unknown),
        // the same module the terminal and `sv status` use.
        let platform = self.platform_state();
        let platform_ok = platform.may_drive();
        let platform_notice = present::platform_notice(&platform, &t);
        let smart = view.control.source == PolicySource::File && view.control.name() == Some("sv");
        // TASKS r118 T199: the SAME predicate as the click below, so a checked box cannot
        // write "sv" (they used to disagree for an invalid mode file).
        // TASKS r132 T228: no acpi_call -> the firmware already owns fan/PL; show the switch
        // as checked-but-not-applicable instead of pretending it controls the fan.
        let firmware_inert = present::firmware_inert(&view, &t).is_some();
        let firmware = firmware_inert || present::firmware_on(&view.control);
        // TASKS r173 S1: the row is already greyed out (enabled=false); the nested `(n/a)` made
        // the disabled state say the same thing twice in a proportional font.
        let firmware_label = if firmware_inert {
            t.menu_firmware.to_owned()
        } else {
            t.firmware_toggle.to_owned()
        };
        let selected = if view.tier.source == PolicySource::Invalid {
            NO_SELECTION
        } else {
            tier_index(view.tier.name().unwrap_or("balanced"))
        };
        // TASKS r58 T45: the top gray status row is gone; the menu starts with the radio
        // group. The tooltip (one tier line) and the details submenu are unchanged.
        let mut items: Vec<MenuItem<Self>> = Vec::new();
        // TASKS r146 S1: a failed tier/mode/turbo write is visible here, not only on stderr.
        if let Some(err) = self.write_error() {
            items.push(item(format!("⚠ {err}"), false, |_| {}));
        }
        // TASKS r147 S2: the reason stays visible; the write items below are disabled.
        if let Some(notice) = &platform_notice {
            items.push(info(notice.clone()));
        }
        items.extend(vec![
            RadioGroup {
                selected,
                select: Box::new(|tray: &mut Tray, i: usize| {
                    if let Some(tier) = TIERS.get(i) {
                        tray.set_tier_guarded(tier);
                    }
                }),
                options: TIERS
                    .iter()
                    .zip(t.tier_labels.iter())
                    .enumerate()
                    .map(|(i, (_, label))| {
                        // English wants a space before the parenthesis (`Auto (recommended)`);
                        // Chinese does not (`自动(推荐)`). Same rule as the terminal menu.
                        let text = if i == 0 {
                            format!("{label}{}({})", t.paren_gap, t.recommended)
                        } else {
                            (*label).to_owned()
                        };
                        radio(text, smart && platform_ok)
                    })
                    .collect(),
            }
            .into(),
            MenuItem::Checkmark(ksni::menu::CheckmarkItem {
                label: firmware_label,
                checked: firmware,
                enabled: !firmware_inert && platform_ok,
                activate: Box::new(Tray::toggle_firmware_guarded),
                ..Default::default()
            }),
        ]);
        // TASKS r174 S1: an inert turbo row is a greyed explanation the owner does not want.
        // r184 S1: when it IS actionable, manual tiers get a plain two-way on/off radio;
        // `auto` is an auto-tier state and is never offered as a choice.
        if matches!(turbo_action(&view), TurboAction::Cycle) && platform_ok {
            let current = view.effective_turbo_onoff();
            items.push(
                RadioGroup {
                    selected: usize::from(current == sv_core::Turbo::Off),
                    select: Box::new(|tray: &mut Tray, i: usize| {
                        tray.set_turbo_guarded(if i == 0 { "on" } else { "off" });
                    }),
                    options: vec![
                        radio(format!("{}: {}", t.turbo_label, t.on_word), true),
                        radio(format!("{}: {}", t.turbo_label, t.off_word), true),
                    ],
                }
                .into(),
            );
        }
        items.extend(vec![
            MenuItem::Separator,
            submenu(t.details, {
                let mut rows = details(&view, &t);
                if let Some(notice) = &platform_notice {
                    rows.insert(0, info(notice.clone()));
                }
                rows
            }),
            item(t.quit, true, |tray| {
                tray.signal(Signal::Quit(QuitSource::Menu))
            }),
        ]);
        items
    }
}

// ---------------------------------------------------------------------------
// Persistent hidden state
// ---------------------------------------------------------------------------

/// One XDG base directory: the variable when set and non-empty, else `$HOME/<fallback>`,
/// else the temp dir (headless fallback).
///
/// Keeping the three bases in one function is deliberate: the app entry once went to
/// `~/.config/applications` because "config" and "data" were confused, and a second copy of
/// this logic would let them drift again.
fn xdg_dir(variable: &str, fallback: &str) -> PathBuf {
    if let Some(value) = std::env::var_os(variable)
        && !value.is_empty()
    {
        return PathBuf::from(value);
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(fallback);
    }
    std::env::temp_dir()
}

/// `$XDG_STATE_HOME/sv`, else `~/.local/state/sv`, else the temp dir.
fn state_dir() -> PathBuf {
    xdg_dir("XDG_STATE_HOME", ".local/state").join("sv")
}

fn state_path() -> PathBuf {
    state_dir().join("tray.state")
}

/// Read the remembered hidden flag. A missing or unreadable file means visible: the icon
/// appearing is the safe default (hiding is the surprise, not showing).
fn read_hidden(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .any(|line| line.trim() == "hidden=1" || line.trim() == "hidden=true")
        })
        .unwrap_or(false)
}

/// Persist the hidden flag through the shared user-file writer (TASKS S4, round 24):
/// 0644, `create_new` temp, symlink refusal, parent creation. The local temp+rename here was
/// a second implementation of the same thing, and it would follow a symlink planted at the
/// state path (the file lives under the user's own config dir, which other local processes
/// can write).
/// `hidden=<0|1>` plus, only right after a quit, `quit=<menu|ipc>` and
/// `quit_at=<BOOTTIME seconds>` (TASKS r59). Writing the state without those two keys is how
/// a start clears the previous exit record.
fn write_state(path: &Path, hidden: bool, quit: Option<(QuitSource, u64)>) -> std::io::Result<()> {
    let mut body = format!("hidden={}\n", u8::from(hidden));
    if let Some((source, at)) = quit {
        body.push_str(&format!("quit={}\nquit_at={at}\n", source.as_str()));
        // TASKS r138 S5: `quit_at` is CLOCK_BOOTTIME, so it is only meaningful within the
        // boot that wrote it. Record which boot that was; `--status` must not print an old
        // boot's instant as "now".
        if let Some(boot) = sv_client::state::boot_id() {
            body.push_str(&format!("boot_id={boot}\n"));
        }
    }
    sv_client::policy::write_user_file(path, &body)
}

/// The last clean exit, when the state file still has it (cleared on the next start).
fn read_quit(path: &Path) -> Option<(String, u64, Option<String>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut source = None;
    let mut at = None;
    let mut boot = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("quit=") {
            if !value.is_empty() {
                source = Some(value.to_owned());
            }
        } else if let Some(value) = line.strip_prefix("quit_at=") {
            at = value.parse::<u64>().ok();
        } else if let Some(value) = line.strip_prefix("boot_id=")
            && !value.is_empty()
        {
            boot = Some(value.to_owned());
        }
    }
    Some((source?, at?, boot))
}

/// TASKS r138 S5: when the last exit happened, in words. `quit_at` is BOOTTIME; comparing it
/// across boots with `saturating_sub` produced 0 and printed the CURRENT time as the quit
/// time. A record without a boot id (older file) is caught by `quit_at > uptime`, which this
/// boot cannot have produced.
fn quit_when(at: u64, recorded_boot: Option<&str>) -> String {
    let current = sv_client::state::boot_id();
    let same_boot = match recorded_boot {
        Some(boot) => current.as_deref() == Some(boot),
        None => sv_client::state::uptime_seconds().is_some_and(|now| at <= now),
    };
    if same_boot {
        wall_clock(at)
    } else {
        "previous boot (time not comparable)".to_owned()
    }
}

fn persist(hidden: bool) {
    persist_at(&state_path(), hidden);
}

/// Start/manual runs clear a previous quit record: the tray is coming back.
fn persist_at(path: &Path, hidden: bool) {
    if let Err(err) = write_state(path, hidden, None) {
        eprintln!(
            "sv-tray: cannot record the hidden state at {}: {err}",
            path.display()
        );
    }
}

/// Leave a trace before exiting (TASKS r59): one journal line plus the reason/time in the
/// state file, so `--status` can say why the icon went away.
fn record_quit(source: QuitSource) {
    println!("sv-tray: quit ({})", source.as_str());
    let path = state_path();
    if let Err(err) = record_quit_at(&path, source) {
        eprintln!(
            "sv-tray: cannot record the quit at {}: {err}",
            path.display()
        );
    }
}

/// Write the quit record next to the hidden flag (the testable half of `record_quit`).
fn record_quit_at(path: &Path, source: QuitSource) -> std::io::Result<()> {
    let hidden = read_hidden(path);
    let at = sv_client::state::uptime_seconds().unwrap_or(0);
    write_state(path, hidden, Some((source, at)))
}

/// `HH:MM` for a BOOTTIME instant, in the machine's local time. `date` is the only
/// timezone-aware formatter available without a dependency; if it fails the age is shown.
///
/// Only `--status` reaches this (TASKS r61: measured ~5 ms), never the tray's 5 s loop, so
/// one small subprocess is cheaper than carrying a timezone table.
fn wall_clock(boot_at: u64) -> String {
    let now_boot = sv_client::state::uptime_seconds().unwrap_or(0);
    let age = now_boot.saturating_sub(boot_at);
    let wall = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(age))
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_secs());
    let Some(epoch) = wall else {
        return format!("{age} s ago");
    };
    let output = std::process::Command::new("date")
        .arg("-d")
        .arg(format!("@{epoch}"))
        .arg("+%H:%M")
        .output();
    match output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => format!("{age} s ago"),
    }
}

/// The three `--status` forms (TASKS r59): running, a remembered quit, or never run.
fn status_line(running: bool, hidden: bool, quit: Option<(&str, &str)>) -> String {
    if running {
        return "running".to_owned();
    }
    // TASKS r146 S1: `--hide` and the last quit are independent facts; the old code returned
    // the quit as soon as one existed and dropped "hidden at next login".
    let quit = quit.map(|(source, at)| format!("quit: {source} at {at}"));
    match (hidden, quit) {
        (true, Some(quit)) => format!("not running (hidden at next login; {quit})"),
        (true, None) => "not running (hidden at next login)".to_owned(),
        (false, Some(quit)) => format!("not running ({quit})"),
        (false, None) => "not running (visible at next login)".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Single instance + IPC
// ---------------------------------------------------------------------------

/// The result of trying to own the single-instance token.
#[derive(Debug)]
enum Claim {
    /// We own the socket; the listener serves `show`/`hide`/`quit`/`status`.
    Started(UnixListener),
    /// Another instance is alive and answering.
    Running,
    /// The token could not be created; the tray still runs, just without IPC.
    Unavailable(std::io::Error),
}

/// The per-user runtime directory (or the temp dir when `XDG_RUNTIME_DIR` is unset), where the
/// single-instance token lives.
fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Claim the single-instance token at `path` by binding a unix socket. `bind` is atomic, so of
/// two racing starts exactly one wins; the loser gets [`Claim::Running`] and the caller exits 0.
/// A STALE socket left by a crash (bind fails, nothing listening) is reclaimed, so a crash
/// never wedges the tray. Any other bind error still lets the tray run: losing IPC is not worth
/// refusing to show the icon.
fn claim_single_instance(path: &Path) -> Claim {
    match UnixListener::bind(path) {
        Ok(listener) => Claim::Started(listener),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                return Claim::Running;
            }
            let _ = std::fs::remove_file(path);
            match UnixListener::bind(path) {
                Ok(listener) => Claim::Started(listener),
                Err(err) => Claim::Unavailable(err),
            }
        }
        Err(err) => Claim::Unavailable(err),
    }
}

/// Forward one command to the instance that owns the token.
fn send_command(token: &Path, command: &str) -> Option<String> {
    let stream = UnixStream::connect(token).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    {
        let mut writer = stream.try_clone().ok()?;
        writer.write_all(command.as_bytes()).ok()?;
        writer.write_all(b"\n").ok()?;
    }
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    Some(line.trim().to_owned())
}

/// Serve commands on the single-instance socket until the process exits.
///
/// `hide` is the whole hidden state (2026-11-07): remember `hidden=1` here, then ask the main
/// loop to quit. `quit` leaves the remembered state alone. `status` just proves an instance is
/// running. Signals are sent, not performed here: the main loop owns the ksni handle, which
/// keeps this thread free of the deadlock described on [`Signal`].
fn serve(token_listener: UnixListener, signals: Sender<Signal>, hidden_state: PathBuf) {
    for stream in token_listener.incoming() {
        let Ok(stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
        let mut line = String::new();
        if BufReader::new(&stream).read_line(&mut line).is_err() {
            continue;
        }
        let reply = match line.trim() {
            "hide" => {
                persist_at(&hidden_state, true);
                let _ = signals.send(Signal::Quit(QuitSource::Ipc));
                "ok"
            }
            "quit" => {
                let _ = signals.send(Signal::Quit(QuitSource::Ipc));
                "ok"
            }
            "status" => "running",
            _ => "unknown",
        };
        let mut writer = stream;
        let _ = writer.write_all(reply.as_bytes());
        let _ = writer.write_all(b"\n");
    }
}

// ---------------------------------------------------------------------------
// Autostart entries (per user)
// ---------------------------------------------------------------------------

fn autostart_path() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("autostart/sv-tray.desktop")
}

/// The persistent per-user unit (TASKS r59): a user unit is what makes the tray come back
/// after a crash, without reviving a normal quit.
fn user_unit_path() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("systemd/user/sv-tray.service")
}

/// `Restart=on-failure`, never `always`: a clean quit (the menu item) must stay quit.
fn unit_body() -> String {
    format!(
        "[Unit]\n\
         Description=SV Power Utility tray\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} --at-login\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        deployed_bin()
    )
}

/// Run `systemctl --user …` for an ACTION (`enable`/`disable`/`start`/`stop`): return its
/// stdout only on exit 0. A failed action must never look successful.
fn systemctl_user(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Run `systemctl --user …` for a READ (`is-enabled`/`is-active`): return stdout whenever it
/// is non-empty, **whatever the exit code**. `is-enabled` prints `disabled`/`masked` and
/// exits 1, and `is-active` prints `inactive` and exits 3; the strict action helper used to
/// turn those real answers into "not-installed" (TASKS r113 T163). Empty stdout means systemd
/// could not answer (no user bus) -> `None`, and the caller falls back to the unit file.
fn systemctl_user_read(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// The `unit:` word for `autostart status` (TASKS r113 T163).
///
/// systemd answers `disabled`/`masked`/`enabled`/`static`/`not-found`; `not-found` and a
/// missing answer both mean systemd cannot name a usable unit, so fall back to the file.
/// A mask is a symlink to `/dev/null`, which `is_file()` rejects, hence `symlink_metadata`.
fn tray_unit_word(answer: Option<String>, unit: &std::path::Path) -> String {
    match answer.as_deref() {
        Some(word) if word != "not-found" => word.to_owned(),
        _ if std::fs::symlink_metadata(unit).is_ok() => "installed".to_owned(),
        _ => "not-installed".to_owned(),
    }
}

/// The application menu is DATA, not CONFIG: `$XDG_DATA_HOME/applications`, never
/// `$XDG_CONFIG_HOME/applications`.
fn app_menu_path() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share").join("applications/sv-tray.desktop")
}

/// A tray has no window and never sends the "startup finished" handshake, so the desktop
/// launcher would keep its busy cursor spinning forever. Both entries declare that they do
/// not participate in startup notification; KDE reads the `X-KDE-` variant.
const NO_STARTUP_NOTIFY: &str = "StartupNotify=false\nX-KDE-StartupNotify=false\n";

fn app_entry() -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=SV Power Utility\n\
         Comment=Show the SV tray icon\n\
         Exec={}\n\
         Icon=temperature-normal\n\
         Terminal=false\n\
         {NO_STARTUP_NOTIFY}",
        deployed_bin()
    )
}

/// `sv-tray autostart on|off|status`: the per-user login entry, plus an app-menu entry.
///
/// `off` removes only the LOGIN entries and leaves the running tray alone (TASKS r93 T122);
/// stop it with `sv-tray --quit`. The app-menu entry stays, because starting the tray by hand
/// is exactly how a hidden icon comes back.
/// The three per-user entry points the autostart verbs own.
struct AutostartPaths {
    unit: PathBuf,
    login: PathBuf,
    app: PathBuf,
}

impl AutostartPaths {
    fn production() -> Self {
        Self {
            unit: user_unit_path(),
            login: autostart_path(),
            app: app_menu_path(),
        }
    }

    /// The `default.target.wants` link `systemctl --user enable` creates. TASKS r112 T161:
    /// `on` verifies it and `off` removes it explicitly, so a failed `disable` cannot leave a
    /// dangling login unit.
    fn wants(&self) -> std::path::PathBuf {
        self.unit
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("default.target.wants/sv-tray.service")
    }
}

/// `sv-tray autostart on|off|status`: the persistent user unit (TASKS r59), plus the app-menu
/// entry. `on` removes the old login `.desktop` so the tray cannot start twice and restarts
/// the tray once into the unit; `off` disables the unit (`disable`, no `--now`) so the tray
/// keeps running until `--quit`/logout (TASKS r93 T122).
///
/// `run` is the strict `systemctl --user` ACTION runner; `read` is the read-only one that
/// keeps `disabled`/`masked`/`inactive` despite their non-zero exit codes (TASKS r113 T163).
/// Both are injected in tests.
fn autostart_with(
    paths: &AutostartPaths,
    verb: &str,
    run: &mut dyn FnMut(&[&str]) -> Option<String>,
    read: &mut dyn FnMut(&[&str]) -> Option<String>,
    quit: &mut dyn FnMut(),
    out: &mut dyn Write,
) -> Result<(), String> {
    match verb {
        "status" => {
            let enabled = tray_unit_word(read(&["is-enabled", "sv-tray"]), &paths.unit);
            let active = read(&["is-active", "sv-tray"]).unwrap_or_else(|| "inactive".into());
            writeln!(
                out,
                "unit:        {enabled} / {active} ({})",
                paths.unit.display()
            )
            .map_err(|err| err.to_string())?;
            writeln!(
                out,
                "login entry: {} ({})",
                if paths.login.is_file() {
                    "present"
                } else {
                    "missing"
                },
                paths.login.display()
            )
            .map_err(|err| err.to_string())?;
            writeln!(
                out,
                "app entry:   {} ({})",
                if paths.app.is_file() {
                    "present"
                } else {
                    "missing"
                },
                paths.app.display()
            )
            .map_err(|err| err.to_string())?;
            Ok(())
        }
        "on" => {
            // TASKS r60: retire the instance that is running NOW, or the unit we are about
            // to start would just print "already running" and exit. The unit stop is a
            // no-op on a first install; the socket quit covers a hand-started tray.
            let _ = run(&["stop", "sv-tray"]);
            quit();
            sv_client::policy::write_user_file(&paths.unit, &unit_body())
                .and_then(|()| sv_client::policy::write_user_file(&paths.app, &app_entry()))
                .map_err(|err| format!("cannot write the autostart entries: {err}"))?;
            // One entry only: the unit owns the login start now.
            let _ = std::fs::remove_file(&paths.login);
            if run(&["daemon-reload"]).is_none() {
                return Err("systemctl --user daemon-reload failed".to_owned());
            }
            if run(&["enable", "--now", "sv-tray"]).is_none() {
                return Err("systemctl --user enable --now sv-tray failed".to_owned());
            }
            // TASKS r112 T161: a successful-looking enable that did not create the wants link
            // would not survive the next login; do not report success.
            if !paths.wants().is_symlink() {
                return Err(format!(
                    "systemctl --user enable did not create {}",
                    paths.wants().display()
                ));
            }
            writeln!(out, "autostart enabled (unit: {})", paths.unit.display())
                .map_err(|err| err.to_string())?;
            Ok(())
        }
        "off" => {
            // TASKS r93 T122: `off` is about the NEXT LOGIN only. `disable --now` also stopped
            // the tray the user is looking at, which contradicted the menu's own note; stop the
            // current tray with `sv-tray --quit` instead.
            let _ = run(&["disable", "sv-tray"]);
            // TASKS r112 T161: do not rely on disable having removed the link. A failed/no-bus
            // disable would otherwise leave a dangling wants link that still starts the tray.
            match std::fs::remove_file(paths.wants()) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(format!("cannot remove {}: {err}", paths.wants().display()));
                }
            }
            match std::fs::remove_file(&paths.unit) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(format!("cannot remove {}: {err}", paths.unit.display())),
            }
            let _ = std::fs::remove_file(&paths.login);
            let _ = run(&["daemon-reload"]);
            // The app-menu entry stays: starting the tray by hand is how a hidden icon returns.
            writeln!(out, "autostart disabled (unit: {})", paths.unit.display())
                .map_err(|err| err.to_string())?;
            Ok(())
        }
        other => Err(format!("autostart takes on|off|status, got {other:?}")),
    }
}

fn autostart(verb: Option<&str>) -> Result<(), String> {
    let mut out = std::io::stdout();
    let token = runtime_dir().join("sv-tray.lock");
    let mut quit = || {
        let _ = send_command(&token, "quit");
    };
    autostart_with(
        &AutostartPaths::production(),
        verb.unwrap_or("status"),
        &mut systemctl_user,
        &mut systemctl_user_read,
        &mut quit,
        &mut out,
    )
}

/// What `--show` should do (TASKS r59): the unit owns the start when it is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShowAction {
    Already,
    Service,
    Direct,
}

fn show_action(unit_installed: bool, running: bool) -> ShowAction {
    if running {
        ShowAction::Already
    } else if unit_installed {
        ShowAction::Service
    } else {
        ShowAction::Direct
    }
}

/// What `--quit` should do: a unit means `systemctl --user stop`, else the socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitAction {
    Service,
    Ipc,
    Nothing,
}

fn quit_action(unit_installed: bool, running: bool) -> QuitAction {
    // TASKS r60: the socket first -- that path writes `quit=ipc` and exits cleanly; the
    // unit stop is only the fallback when nothing answers on the socket.
    if running {
        QuitAction::Ipc
    } else if unit_installed {
        QuitAction::Service
    } else {
        QuitAction::Nothing
    }
}

// ---------------------------------------------------------------------------
// Invocation
// ---------------------------------------------------------------------------

/// How this process was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Launch {
    /// The user launched it (app menu, command line): show the icon.
    Manual,
    /// The login entry: honour the remembered hidden state.
    Login,
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Run(Launch),
    Show,
    Hide,
    Quit,
    Status,
    Autostart(Option<String>),
    Help,
    Version,
}

const USAGE: &str = "\
sv-tray — SV Power Utility tray menu

USAGE
    sv-tray                 start and show the icon
    sv-tray --at-login      start unless the remembered state is hidden (autostart entry)
    sv-tray --show          start and show the icon (no-op if already running)
    sv-tray --hide          remember hidden and stop the tray
    sv-tray --quit          stop the tray (remembered state unchanged)
    sv-tray --status        running / why it is not (quit source+time, or login state)
    sv-tray autostart [on|off|status]
                            manage the per-user systemd unit (Restart=on-failure) and the
                            app-menu entry; `on` starts it at login, `off` makes the NEXT
                            login skip it (the running tray is left alone: use --quit)
    sv-tray help            this text
    sv-tray --version       print the version
";

fn parse_args(args: &[String]) -> Result<Invocation, String> {
    match args {
        [] => Ok(Invocation::Run(Launch::Manual)),
        [flag] if flag == "--at-login" => Ok(Invocation::Run(Launch::Login)),
        [flag] if flag == "--show" => Ok(Invocation::Show),
        [flag] if flag == "--hide" => Ok(Invocation::Hide),
        [flag] if flag == "--quit" => Ok(Invocation::Quit),
        [flag] if flag == "--status" => Ok(Invocation::Status),
        [flag] if flag == "-h" || flag == "--help" || flag == "help" => Ok(Invocation::Help),
        [flag] if flag == "-V" || flag == "--version" => Ok(Invocation::Version),
        [verb] if verb == "autostart" => Ok(Invocation::Autostart(None)),
        [verb, action] if verb == "autostart" => {
            if matches!(action.as_str(), "on" | "off" | "status") {
                Ok(Invocation::Autostart(Some(action.clone())))
            } else {
                Err(format!("autostart takes on|off|status, got {action:?}"))
            }
        }
        [other, ..] => Err(format!("unknown argument {other:?}")),
    }
}

/// The visibility a fresh process should start with.
fn start_visible(launch: Launch, persisted_hidden: bool) -> bool {
    match launch {
        // The user just asked for the app: always show it, and forget the hidden state.
        Launch::Manual => true,
        Launch::Login => !persisted_hidden,
    }
}

fn spawn_tray(
    view: Arc<Mutex<View>>,
    config: GovernorConfig,
    signals: Sender<Signal>,
    stamps: Arc<Mutex<CarryStamps>>,
) -> Result<Handle<Tray>, String> {
    Tray {
        view,
        config,
        signals,
        stamps,
        last_error: Arc::new(Mutex::new(None)),
        platform_override: None,
    }
    .spawn()
    .map_err(|err| err.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let invocation = match parse_args(&args) {
        Ok(invocation) => invocation,
        Err(err) => {
            eprintln!("sv-tray: {err}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    let token = runtime_dir().join("sv-tray.lock");
    match invocation {
        Invocation::Help => {
            print!("{USAGE}");
        }
        Invocation::Version => {
            println!("sv-tray {}", env!("CARGO_PKG_VERSION"));
        }
        Invocation::Autostart(verb) => {
            if let Err(err) = autostart(verb.as_deref()) {
                eprintln!("sv-tray: {err}");
                std::process::exit(2);
            }
        }
        Invocation::Status => {
            let running = send_command(&token, "status").is_some();
            let path = state_path();
            let quit =
                read_quit(&path).map(|(source, at, boot)| (source, quit_when(at, boot.as_deref())));
            let quit = quit
                .as_ref()
                .map(|(source, at)| (source.as_str(), at.as_str()));
            println!("{}", status_line(running, read_hidden(&path), quit));
        }
        Invocation::Show => {
            let running = send_command(&token, "status").is_some();
            match show_action(user_unit_path().is_file(), running) {
                ShowAction::Already => println!("already running"),
                ShowAction::Service => {
                    // Asking to show it means "not hidden any more": the unit starts with
                    // `--at-login`, which would otherwise honour a `--hide` and exit.
                    persist(false);
                    if systemctl_user(&["start", "sv-tray"]).is_none() {
                        eprintln!("sv-tray: systemctl --user start sv-tray failed");
                        std::process::exit(1);
                    }
                }
                ShowAction::Direct => run(Launch::Manual, &token),
            }
        }
        Invocation::Hide => {
            if send_command(&token, "hide").is_some() {
                println!("hidden; the tray is stopping");
            } else {
                // No instance: remember it, so a later `--at-login` stays quiet.
                persist(true);
                println!("hidden (no running instance)");
            }
        }
        Invocation::Quit => {
            let running = send_command(&token, "status").is_some();
            match quit_action(user_unit_path().is_file(), running) {
                QuitAction::Service => {
                    let _ = systemctl_user(&["stop", "sv-tray"]);
                }
                QuitAction::Ipc => {
                    let _ = send_command(&token, "quit");
                }
                QuitAction::Nothing => {}
            }
        }
        Invocation::Run(launch) => run(launch, &token),
    }
}

fn run(launch: Launch, token: &Path) {
    run_at(launch, token, &state_path());
}

fn run_at(launch: Launch, token: &Path, hidden_state: &Path) {
    // The login entry must not keep a hidden tray resident (2026-11-07): hidden means
    // "remember it and stay out of the way", so there is no process at all.
    if !start_visible(launch, read_hidden(hidden_state)) {
        println!("sv-tray: hidden at next login; not starting (use `sv-tray --show`)");
        return;
    }

    let (signals, requests) = mpsc::channel();

    match claim_single_instance(token) {
        Claim::Running => {
            println!("sv-tray: already running");
            return;
        }
        Claim::Started(listener) => {
            let signals = signals.clone();
            let hidden_state = hidden_state.to_path_buf();
            std::thread::spawn(move || serve(listener, signals, hidden_state));
        }
        Claim::Unavailable(err) => {
            eprintln!(
                "sv-tray: warning: no IPC token at {} ({err}); \
                 `sv-tray --show/--hide/--quit` will not reach this instance",
                token.display()
            );
        }
    }

    // TASKS r42 S3: ONE loader for the socket AND the policy-file paths the CLI uses.
    let config = governor_config(Path::new(CONF));
    if launch == Launch::Manual {
        // The user asked for the app: the remembered state must not fight the next login.
        persist_at(hidden_state, false);
    }
    // Read the executor once before registering the icon, so the FIRST menu/tooltip frame is
    // already correct (it used to show the defaults until the first refresh).
    let initial = read_view(&config);
    // TASKS r43.4 T13: the carry stamps are SHARED with the menu-open/click callbacks, so all
    // three read paths agree on how old the displayed values are.
    let stamps = Arc::new(Mutex::new(CarryStamps::default()));
    {
        let mut stamps = stamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        note_fresh(&mut stamps, &initial, Instant::now());
    }
    let view = Arc::new(Mutex::new(initial));

    let handle = match spawn_tray(
        Arc::clone(&view),
        config.clone(),
        signals,
        Arc::clone(&stamps),
    ) {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("sv-tray: no StatusNotifierItem host ({err}); the tray menu needs one");
            std::process::exit(1);
        }
    };
    println!(
        "sv-tray: registered on the session bus, following {}",
        config.socket.display()
    );

    let mut trip_watch = TripWatch::default();
    loop {
        // The icon is the process: while it is up, keep the view current every REFRESH and
        // act on the one signal that exists. A disconnected channel means the sender (and
        // therefore the tray) is gone, so quit too.
        match requests.recv_timeout(REFRESH) {
            Ok(Signal::Quit(source)) => {
                record_quit(source);
                break;
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                // TASKS r89 T114: one trip check per tick (cheap file read). The first read
                // is only a baseline, so a fresh tray never replays an old trip.
                if let Some(trip) = trip_watch.observe(&sentinel_state_dir().join("last_trip")) {
                    let text = text();
                    trip_watch.notify(&text, &trip);
                }
                let now = Instant::now();
                let mut fresh = read_view(&config);
                // One merge for every read path (T13): note what this read carried, then fill
                // a missing temperature/power from the cache within its bound. An unreachable
                // read clears the stamps, so an outage never shows old values.
                let stamps_now = {
                    let mut stamps = stamps
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    note_fresh(&mut stamps, &fresh, now);
                    *stamps
                };
                let cached = view.lock().ok().map(|cached| cached.clone());
                if let Some(cached) = &cached {
                    merge_carry(&mut fresh, cached, &stamps_now, now);
                }
                // Recompute/update only when something visible changed (2026-11-07 A1).
                // ksni already diffs the D-Bus signal; this saves the view replacement and
                // the handle call on an idle machine.
                let changed = view
                    .lock()
                    .is_ok_and(|mut cached| replace_if_changed(&mut cached, fresh));
                // The SNI service closing must still end the process even when the view did
                // not change (there would be no `update` call to notice it otherwise).
                if handle.is_closed() {
                    println!("sv-tray: SNI host went away; exiting");
                    break;
                }
                if changed && handle.update(|_tray| {}).is_none() {
                    println!("sv-tray: SNI host went away; exiting");
                    break;
                }
            }
        }
    }

    handle.shutdown().wait();
    let _ = std::fs::remove_file(token);
}

#[cfg(test)]
mod invocation_tests {
    use super::*;
    use sv_client::policy::unique_suffix;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn invocations_parse_without_touching_the_session() {
        assert_eq!(parse_args(&[]).unwrap(), Invocation::Run(Launch::Manual));
        assert_eq!(
            parse_args(&args(&["--at-login"])).unwrap(),
            Invocation::Run(Launch::Login)
        );
        assert_eq!(parse_args(&args(&["--show"])).unwrap(), Invocation::Show);
        assert_eq!(parse_args(&args(&["--hide"])).unwrap(), Invocation::Hide);
        assert_eq!(parse_args(&args(&["--quit"])).unwrap(), Invocation::Quit);
        assert_eq!(
            parse_args(&args(&["--status"])).unwrap(),
            Invocation::Status
        );
        assert_eq!(
            parse_args(&args(&["autostart", "on"])).unwrap(),
            Invocation::Autostart(Some("on".to_owned()))
        );
        assert_eq!(
            parse_args(&args(&["autostart"])).unwrap(),
            Invocation::Autostart(None)
        );
        assert!(parse_args(&args(&["autostart", "maybe"])).is_err());
        assert!(parse_args(&args(&["--nope"])).is_err());
    }

    #[test]
    fn a_manual_launch_always_shows_and_forgets_hidden() {
        assert!(start_visible(Launch::Manual, false));
        assert!(start_visible(Launch::Manual, true));
    }

    #[test]
    fn the_login_entry_honours_the_persisted_state() {
        assert!(start_visible(Launch::Login, false));
        assert!(!start_visible(Launch::Login, true));
    }

    #[test]
    fn the_hidden_state_round_trips() {
        let dir = std::env::temp_dir().join(format!("sv-tray-state-{}", std::process::id()));
        let path = dir.join("tray.state");
        assert!(!read_hidden(&path), "missing state means visible");
        write_state(&path, true, None).unwrap();
        assert!(read_hidden(&path));
        write_state(&path, false, None).unwrap();
        assert!(!read_hidden(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r59: the quit source/time are additive keys, and a start clears them.
    #[test]
    fn the_quit_record_round_trips_and_a_start_clears_it() {
        let dir = scratch_dir("quit-state");
        let path = dir.join("tray.state");
        assert_eq!(read_quit(&path), None);
        write_state(&path, false, Some((QuitSource::Menu, 1234))).unwrap();
        let recorded = read_quit(&path).expect("a quit record");
        assert_eq!(recorded.0, "menu");
        assert_eq!(recorded.1, 1234);
        assert!(!read_hidden(&path), "hidden= is unchanged");
        write_state(&path, true, Some((QuitSource::Ipc, 9))).unwrap();
        let recorded = read_quit(&path).expect("a quit record");
        assert_eq!(recorded.0, "ipc");
        assert_eq!(recorded.1, 9);
        assert!(read_hidden(&path));
        write_state(&path, false, None).unwrap();
        assert_eq!(read_quit(&path), None, "a start clears the record");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r138 S5: `quit_at` is CLOCK_BOOTTIME and only comparable within one boot. The
    /// old code did `uptime.saturating_sub(quit_at)` -> 0 and printed the CURRENT time as the
    /// quit time of a previous boot.
    #[test]
    fn a_quit_from_an_earlier_boot_does_not_print_the_current_time() {
        let stale = "previous boot (time not comparable)";
        // A record that names a different boot.
        assert_eq!(quit_when(u64::MAX - 1, Some("some-old-boot-id")), stale);
        // An older record with no boot id: `quit_at` in the future of this boot is proof.
        assert_eq!(quit_when(u64::MAX - 1, None), stale);
        // The current boot still gets a real time, never the stale phrase.
        if let (Some(boot), Some(now)) = (
            sv_client::state::boot_id(),
            sv_client::state::uptime_seconds(),
        ) {
            assert_ne!(quit_when(now, Some(&boot)), stale);
        }
    }

    /// TASKS r59: `--status` has three not-running forms.
    #[test]
    fn status_has_three_forms() {
        assert_eq!(status_line(true, false, None), "running");
        assert_eq!(
            status_line(false, false, Some(("menu", "21:13"))),
            "not running (quit: menu at 21:13)"
        );
        assert_eq!(
            status_line(false, true, None),
            "not running (hidden at next login)"
        );
        // TASKS r146 S1: hidden AND a quit record are both shown.
        assert_eq!(
            status_line(false, true, Some(("ipc", "21:13"))),
            "not running (hidden at next login; quit: ipc at 21:13)"
        );
        assert_eq!(
            status_line(false, false, None),
            "not running (visible at next login)"
        );
    }

    /// TASKS r60: the IPC quit path leaves `quit=ipc` behind for `--status`.
    #[test]
    fn an_ipc_quit_is_recorded() {
        let dir = scratch_dir("quit-ipc");
        let path = dir.join("tray.state");
        write_state(&path, false, None).unwrap();
        record_quit_at(&path, QuitSource::Ipc).unwrap();
        let (source, at, boot) = read_quit(&path).expect("a quit record");
        assert_eq!(source, "ipc");
        assert!(at > 0, "the boottime is recorded");
        assert_eq!(
            boot,
            sv_client::state::boot_id(),
            "the record names the boot it belongs to"
        );
        assert!(!read_hidden(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r113 T163: `is-enabled`/`is-active` exit non-zero for `disabled`/`masked`/
    /// `inactive`, but their stdout is the real answer; status must not collapse those into
    /// `not-installed`. With no answer at all it falls back to the unit file.
    #[test]
    fn autostart_status_reads_disabled_and_masked_from_systemd() {
        let dir = scratch_dir("autostart-status");
        let paths = AutostartPaths {
            unit: dir.join("systemd/user/sv-tray.service"),
            login: dir.join("autostart/sv-tray.desktop"),
            app: dir.join("applications/sv-tray.desktop"),
        };
        std::fs::create_dir_all(paths.unit.parent().unwrap()).unwrap();
        std::fs::write(&paths.unit, "unit").unwrap();

        let status = |enabled: Option<&str>| {
            let mut read = |args: &[&str]| match args.first().copied() {
                Some("is-enabled") => enabled.map(str::to_owned),
                Some("is-active") => Some("inactive".to_owned()),
                _ => None,
            };
            let mut run = |_args: &[&str]| None;
            let mut quit = || {};
            let mut out = Vec::new();
            autostart_with(&paths, "status", &mut run, &mut read, &mut quit, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };

        let disabled = status(Some("disabled"));
        let masked = status(Some("masked"));
        let installed = status(None);
        // Printed for the r113 evidence run (`cargo test ... -- --nocapture`).
        println!("fake disabled:\n{disabled}");
        println!("fake masked:\n{masked}");
        println!("no bus, unit file present:\n{installed}");
        assert!(
            disabled.contains("unit:        disabled / inactive"),
            "disabled must not become not-installed"
        );
        assert!(masked.contains("unit:        masked / inactive"));
        assert!(status(Some("enabled")).contains("unit:        enabled / inactive"));
        // No bus / no answer: the unit file is the truth.
        assert!(installed.contains("unit:        installed / inactive"));
        // systemd says not-found but the file exists (daemon-reload not run yet).
        assert!(status(Some("not-found")).contains("unit:        installed / inactive"));

        std::fs::remove_file(&paths.unit).unwrap();
        assert!(status(None).contains("unit:        not-installed / inactive"));
        assert!(status(Some("not-found")).contains("unit:        not-installed / inactive"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r59: the persistent unit restarts a crash but NOT a clean quit.
    #[test]
    fn the_unit_restarts_only_failures() {
        let unit = unit_body();
        assert!(unit.contains("Restart=on-failure"), "{unit}");
        assert!(!unit.contains("Restart=always"), "{unit}");
        assert!(unit.contains("RestartSec=5"), "{unit}");
        assert!(unit.contains("WantedBy=default.target"), "{unit}");
        assert!(
            unit.contains(&format!("ExecStart={} --at-login", deployed_bin())),
            "{unit}"
        );
    }

    /// `autostart on` writes the unit, removes the login desktop, and enables it.
    #[test]
    fn autostart_on_installs_the_unit_and_drops_the_login_desktop() {
        let dir = scratch_dir("autostart-on");
        let paths = AutostartPaths {
            unit: dir.join("systemd/user/sv-tray.service"),
            login: dir.join("autostart/sv-tray.desktop"),
            app: dir.join("applications/sv-tray.desktop"),
        };
        std::fs::create_dir_all(paths.login.parent().unwrap()).unwrap();
        std::fs::write(&paths.login, "old login entry").unwrap();
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let mut run = |args: &[&str]| {
            calls.borrow_mut().push(args.join(" "));
            if args.first() == Some(&"enable") {
                let wants = paths.unit.parent().unwrap().join("default.target.wants");
                std::fs::create_dir_all(&wants).unwrap();
                let link = wants.join("sv-tray.service");
                let _ = std::fs::remove_file(&link);
                std::os::unix::fs::symlink(&paths.unit, &link).unwrap();
            }
            Some(String::new())
        };
        let mut quit = || calls.borrow_mut().push("quit".to_owned());
        let mut out = Vec::new();
        autostart_with(
            &paths,
            "on",
            &mut run,
            &mut |_args| None,
            &mut quit,
            &mut out,
        )
        .unwrap();
        let calls = calls.into_inner();
        assert!(paths.unit.is_file(), "the unit is written");
        assert!(paths.app.is_file(), "the app entry is written");
        assert!(!paths.login.exists(), "the login desktop is removed");
        let wants = paths.unit.parent().unwrap().join("default.target.wants");
        assert!(
            wants.join("sv-tray.service").is_symlink(),
            "enable creates the default.target.wants link"
        );
        assert!(
            calls.iter().any(|call| call == "daemon-reload"),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|call| call == "enable --now sv-tray"),
            "{calls:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r112 T161: a "successful" enable that did not create the wants link is an error.
    #[test]
    fn autostart_on_fails_when_enable_does_not_create_the_wants_link() {
        let dir = scratch_dir("autostart-on-nolink");
        let paths = AutostartPaths {
            unit: dir.join("systemd/user/sv-tray.service"),
            login: dir.join("autostart/sv-tray.desktop"),
            app: dir.join("applications/sv-tray.desktop"),
        };
        let mut run = |_args: &[&str]| Some(String::new());
        let mut quit = || {};
        let mut out = Vec::new();
        let err = autostart_with(
            &paths,
            "on",
            &mut run,
            &mut |_args| None,
            &mut quit,
            &mut out,
        )
        .expect_err("a missing wants link must fail");
        assert!(err.contains("did not create"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r93 T122: `autostart off` disables (no `--now`), removes the unit + login entry,
    /// keeps the app entry, and does NOT quit the tray that is running now.
    #[test]
    fn autostart_off_removes_the_unit() {
        let dir = scratch_dir("autostart-off");
        let paths = AutostartPaths {
            unit: dir.join("sv-tray.service"),
            login: dir.join("sv-tray.desktop"),
            app: dir.join("app.desktop"),
        };
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&paths.unit, "unit").unwrap();
        std::fs::write(&paths.login, "login").unwrap();
        std::fs::write(&paths.app, "app").unwrap();
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let mut run = |args: &[&str]| {
            calls.borrow_mut().push(args.join(" "));
            // Deliberately do NOT remove the wants link: the code must clean it even when
            // `systemctl --user disable` could not (TASKS r112 T161).
            Some(String::new())
        };
        let mut quit = || calls.borrow_mut().push("quit".to_owned());
        let mut out = Vec::new();
        autostart_with(
            &paths,
            "off",
            &mut run,
            &mut |_args| None,
            &mut quit,
            &mut out,
        )
        .unwrap();
        let calls = calls.into_inner();
        assert!(!paths.unit.exists());
        assert!(!paths.login.exists());
        assert!(
            !paths
                .unit
                .parent()
                .unwrap()
                .join("default.target.wants/sv-tray.service")
                .exists(),
            "disable removes the wants link"
        );
        assert!(paths.app.exists(), "the app entry keeps working");
        assert!(
            calls.iter().any(|call| call == "disable sv-tray"),
            "`off` disables the unit: {calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.contains("--now")),
            "`off` must not stop the running tray (`disable --now`): {calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call == "quit"),
            "`off` leaves the current tray alone (`--quit` owns that): {calls:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r59: `--show`/`--quit` route through the unit when it is installed.
    #[test]
    fn show_and_quit_prefer_the_unit() {
        assert_eq!(show_action(true, true), ShowAction::Already);
        assert_eq!(show_action(true, false), ShowAction::Service);
        assert_eq!(show_action(false, false), ShowAction::Direct);
        assert_eq!(quit_action(true, true), QuitAction::Ipc, "socket first");
        assert_eq!(quit_action(true, false), QuitAction::Service);
        assert_eq!(quit_action(false, true), QuitAction::Ipc);
        assert_eq!(quit_action(false, false), QuitAction::Nothing);
    }

    #[test]
    fn the_entries_live_in_their_xdg_bases() {
        assert!(autostart_path().ends_with("autostart/sv-tray.desktop"));
        // DATA, not CONFIG: the app menu must never land in `~/.config/applications`.
        assert!(app_menu_path().ends_with("applications/sv-tray.desktop"));
        assert!(!app_menu_path().to_string_lossy().contains("/.config/"));
    }

    #[test]
    fn the_app_entry_starts_the_deployed_binary() {
        let app = app_entry();
        assert!(app.contains(&deployed_bin()));
        assert!(!app.contains("--at-login"), "the app entry always shows");
        assert!(!app.contains("panafanpwr"));
    }

    /// The launcher must not wait for a startup handshake this program never sends: a tray
    /// has no window, so without these two keys KDE spins its busy cursor forever.
    #[test]
    fn the_app_entry_declares_no_startup_notification() {
        let entry = app_entry();
        let lines: Vec<&str> = entry.lines().collect();
        assert!(lines.contains(&"StartupNotify=false"), "{entry}");
        assert!(lines.contains(&"X-KDE-StartupNotify=false"), "{entry}");
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    /// 2026-11-07: `--hide` remembers hidden and asks the tray to quit; `--quit` must not
    /// touch the remembered state.
    #[test]
    fn hide_remembers_and_quits_while_quit_leaves_state_alone() {
        let dir = scratch_dir("serve");
        let token = dir.join("tray.lock");
        let state = dir.join("tray.state");
        write_state(&state, false, None).unwrap();

        let listener = UnixListener::bind(&token).unwrap();
        let (sender, signals) = mpsc::channel();
        let state_for_serve = state.clone();
        std::thread::spawn(move || serve(listener, sender, state_for_serve));

        assert_eq!(
            send_command(&token, "status").as_deref(),
            Some("running"),
            "status proves an instance is running"
        );
        assert_eq!(send_command(&token, "quit").as_deref(), Some("ok"));
        assert!(
            matches!(
                signals.recv_timeout(Duration::from_secs(2)),
                Ok(Signal::Quit(QuitSource::Ipc))
            ),
            "quit must ask the loop to stop"
        );
        assert!(!read_hidden(&state), "--quit must not change the state");

        assert_eq!(send_command(&token, "hide").as_deref(), Some("ok"));
        assert!(
            matches!(
                signals.recv_timeout(Duration::from_secs(2)),
                Ok(Signal::Quit(QuitSource::Ipc))
            ),
            "hide must also ask the loop to stop"
        );
        assert!(read_hidden(&state), "--hide must remember hidden=1");
    }

    /// 2026-11-07: a hidden login start must exit without claiming the token (no process).
    #[test]
    fn a_hidden_login_start_does_not_claim_or_spawn() {
        let dir = scratch_dir("login-hidden");
        let token = dir.join("tray.lock");
        let state = dir.join("tray.state");
        write_state(&state, true, None).unwrap();

        run_at(Launch::Login, &token, &state);

        assert!(!token.exists(), "no token means no process was spawned");
        assert!(read_hidden(&state), "the remembered state is unchanged");
    }
}

#[cfg(test)]
mod menu_refresh_tests {
    use super::*;
    use ksni::Tray as _;
    use sv_client::policy::unique_suffix;

    /// The config the test tray follows: the test listener's socket plus the documented policy
    /// paths (read-only in these tests). TASKS r42 S3 moved these paths INTO the config.
    fn test_config(socket: &Path) -> GovernorConfig {
        GovernorConfig {
            socket: socket.to_path_buf(),
            ..GovernorConfig::default()
        }
    }

    /// A listener that accepts one connection and never answers: the "executor wedged" case.
    fn silent_socket(tag: &str) -> (PathBuf, std::thread::JoinHandle<()>) {
        let path = std::env::temp_dir().join(format!(
            "sv-tray-silent-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let listener = UnixListener::bind(&path).expect("bind the silent socket");
        let server = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_millis(600));
            }
        });
        (path, server)
    }

    /// A listener that answers `status` but never answers `state`: the single failed read that
    /// must not blank the temperature (TASKS S2, round 16).
    fn status_only_socket(tag: &str) -> (PathBuf, std::thread::JoinHandle<()>) {
        let path = std::env::temp_dir().join(format!(
            "sv-tray-status-only-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let listener = UnixListener::bind(&path).expect("bind the status-only socket");
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut line = String::new();
                if let Ok(clone) = stream.try_clone() {
                    let _ = BufReader::new(clone).read_line(&mut line);
                }
                let status = r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,"ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,"power_mode":null,"power_watts":4.0,"effective_tier":null}"#;
                let reply = if line.contains("snapshot") {
                    // The current wire: the status works, the state read leaves no temperature
                    // (every register unknown), which is what this test needs to see.
                    format!(
                        r#"{{"reply":"snapshot","status":{status},"state":{{"temperatures_c":{{}},"aml":{{}},"platform":{{}}}}}}"#
                    )
                } else {
                    status.to_owned()
                };
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(b"\n");
            }
            // A second connection would mean the old two-request path. Give it a moment to
            // show up, without blocking the join when the snapshot path is the one taken.
            let _ = listener.set_nonblocking(true);
            std::thread::sleep(Duration::from_millis(300));
            if let Ok((_stream, _)) = listener.accept() {
                // Nothing to answer: the test only cares that it should not happen.
            }
        });
        (path, server)
    }

    /// A listener that answers one `snapshot-lean`: a status with NO `power_watts` (the
    /// just-restarted-executor frame) plus one skin temperature.
    fn snapshot_without_power(tag: &str) -> (PathBuf, std::thread::JoinHandle<()>) {
        let path = std::env::temp_dir().join(format!(
            "sv-tray-nopower-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let listener = UnixListener::bind(&path).expect("bind the snapshot socket");
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut line = String::new();
                if let Ok(clone) = stream.try_clone() {
                    let _ = BufReader::new(clone).read_line(&mut line);
                }
                let status = r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,"ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,"power_mode":null,"power_watts":null,"effective_tier":null}"#;
                let reply = format!(
                    r#"{{"reply":"snapshot","status":{status},"state":{{"temperatures_c":{{"skin1":41.5}},"aml":{{}},"platform":{{}}}}}}"#
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(b"\n");
            }
        });
        (path, server)
    }

    /// Menu labels from a view, without needing a session bus (ksni's menu types are plain).
    fn tray_with(view: View, socket: &Path) -> Tray {
        let (signals, _rx) = mpsc::channel();
        Tray {
            view: Arc::new(Mutex::new(view)),
            config: test_config(socket),
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
        }
    }

    /// TASKS r147 S2: the tray reads the same decision as the terminal. Unsupported disables
    /// every write item (tiers / firmware / turbo), keeps details+quit, and names the model;
    /// forced keeps the items enabled but shows a permanent note.
    #[test]
    fn an_unsupported_platform_disables_the_write_items() {
        use sv_core::platform::{PlatformRead, PlatformSource};
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-platform-{}-{}",
            std::process::id(),
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut tray = tray_with(
            View {
                tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
                effective_tier: "balanced".to_owned(),
                ..view_at(true)
            },
            &dir.join("none.sock"),
        );
        tray.config.intent_file = dir.join("tier");
        tray.platform_override = Some(PlatformRead::new("XPS-13", false, PlatformSource::Dmi));

        let items = tray.menu();
        let labels = top_labels(&tray);
        assert!(
            labels
                .iter()
                .any(|label| label.contains("unsupported-platform") && label.contains("XPS-13")),
            "{labels:?}"
        );
        let group = items
            .iter()
            .find_map(|item| match item {
                MenuItem::RadioGroup(group) => Some(group),
                _ => None,
            })
            .expect("the tier radio");
        assert!(
            group.options.iter().all(|option| !option.enabled),
            "every tier is disabled"
        );
        let firmware = items
            .iter()
            .find_map(|item| match item {
                MenuItem::Checkmark(item) => Some(item),
                _ => None,
            })
            .expect("the firmware toggle");
        assert!(!firmware.enabled, "firmware is disabled");
        assert!(
            !labels
                .iter()
                .any(|label| label.contains(text().turbo_label)),
            "an inert turbo row is omitted: {labels:?}"
        );
        // The click path is guarded too: a stale callback cannot write the intent file.
        tray.set_tier_guarded("performance");
        assert!(!tray.config.intent_file.exists(), "no intent write");

        // forced: drives, but the note stays and the items are enabled.
        tray.platform_override = Some(PlatformRead::new("XPS-13", true, PlatformSource::Record));
        let labels = top_labels(&tray);
        assert!(
            labels.iter().any(|label| label.contains("forced platform")),
            "{labels:?}"
        );
        let turbo = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::RadioGroup(group)
                    if group
                        .options
                        .iter()
                        .any(|option| option.label.contains(text().turbo_label)) =>
                {
                    Some(group)
                }
                _ => None,
            })
            .expect("a driven platform keeps the clickable turbo choice");
        assert_eq!(turbo.options.len(), 2, "manual turbo is on/off only");
        assert!(
            turbo.options.iter().all(|option| option.enabled),
            "the turbo choices are clickable"
        );
        let group = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::RadioGroup(group) => Some(group),
                _ => None,
            })
            .expect("the tier radio");
        assert!(group.options.iter().all(|option| option.enabled));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every visible TOP-LEVEL label, with the radio options flattened (r43: the menu is now a
    /// tree; the old helper only saw `Standard` rows and would miss the whole action block).
    /// TASKS r146 S1: a failed policy write is a menu row, not just an eprintln; a later
    /// successful write clears it.
    #[test]
    fn a_failed_policy_write_is_visible_in_the_menu() {
        let dir = std::env::temp_dir().join(format!("sv-tray-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmpdir");
        let mut tray = tray_with(View::default(), &dir.join("none.sock"));
        tray.config.intent_file = PathBuf::from("/proc/sv-tray-no-write/tier");
        tray.config.turbo_file = dir.join("turbo");
        tray.config.mode_file = dir.join("mode");
        tray.set_tier("performance");
        let labels = top_labels(&tray);
        assert!(
            labels
                .iter()
                .any(|label| label.contains("cannot set intent")),
            "{labels:?}"
        );
        // The mode file lives in the temp dir: this write succeeds and clears the row.
        tray.set_mode("sv");
        let labels = top_labels(&tray);
        assert!(
            !labels.iter().any(|label| label.contains("cannot set")),
            "{labels:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn top_labels(tray: &Tray) -> Vec<String> {
        let mut out = Vec::new();
        for item in tray.menu() {
            match item {
                MenuItem::Standard(item) => out.push(item.label),
                MenuItem::Checkmark(item) => out.push(item.label),
                MenuItem::SubMenu(item) => out.push(item.label),
                MenuItem::RadioGroup(group) => {
                    out.extend(group.options.into_iter().map(|option| option.label));
                }
                MenuItem::Separator => {}
            }
        }
        out
    }

    /// The labels of the `详情` submenu's read-only rows.
    fn details_labels(tray: &Tray) -> Vec<String> {
        let details = text().details;
        tray.menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::SubMenu(sub) if sub.label == details => Some(
                    sub.submenu
                        .into_iter()
                        .filter_map(|child| match child {
                            MenuItem::Standard(row) => Some(row.label),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// Round 16: one failed `state` read keeps the last temperature. Round 18 S1: only for
    /// TEMP_STALE_AFTER (30 s); after that the menu must render `-`, and a recovery shows at
    /// once. The timestamp stays outside `View`, so the A1 no-change suppression still works.
    #[test]
    fn a_missing_state_read_carries_temperature_only_for_a_bounded_time() {
        let (path, server) = status_only_socket("temp");
        let fresh = read_view_with_timeout(&test_config(&path), MENU_REFRESH_TIMEOUT);
        assert!(
            fresh.reachable,
            "status answered, so the executor is reachable"
        );
        assert!(
            fresh.t_max.is_none(),
            "the silent state read leaves no temperature"
        );

        // The last SUCCESSFUL temperature read was 29 s ago.
        let now = Instant::now();
        let last = now - Duration::from_secs(29);
        let mut cached = fresh.clone();
        cached.t_max = Some(41.5);
        // r186 S2: the body row reads skin sensors, so carry a skin reading here too.
        cached.temps = [
            ("vr".to_owned(), Some(41.5)),
            ("skin1".to_owned(), Some(41.5)),
            ("skin2".to_owned(), Some(40.0)),
        ]
        .into_iter()
        .collect();

        // < 30 s: carry the value, and the carried view equals the cache, so the A1
        // "no change -> no handle update" path still sees equality.
        let stamps = CarryStamps {
            temp: Some(last),
            power: None,
        };
        let mut within = fresh.clone();
        merge_carry(&mut within, &cached, &stamps, now);
        assert_eq!(
            within, cached,
            "inside the bound the carried view must equal the cache"
        );
        let mut store = cached.clone();
        assert!(
            !replace_if_changed(&mut store, within.clone()),
            "A1: an unchanged view must not trigger a handle update"
        );
        // TASKS r54: the readings live in the details rows, not the status line.
        let details = details_labels(&tray_with(within.clone(), &path));
        assert!(
            details
                .iter()
                .any(|line| line.contains(&format!("{} °C", 42))),
            "the carried temperature must show in the details: {details:?}"
        );
        let labels = top_labels(&tray_with(within.clone(), &path));
        assert!(
            labels.first().is_some_and(|line| !line.contains("°C")),
            "the status line has no temperature: {labels:?}"
        );

        // > 30 s: the cache expires; the menu shows `-` instead of an old number.
        let stale_at = last + TEMP_STALE_AFTER + Duration::from_secs(1);
        let mut stale = fresh.clone();
        merge_carry(&mut stale, &cached, &stamps, stale_at);
        assert_eq!(stale.t_max, None, "a stale value must be dropped");
        let details = details_labels(&tray_with(stale.clone(), &path));
        assert!(
            details
                .get(3)
                .is_some_and(|line| line.contains("-") && !line.contains("41.5")),
            "a stale temperature must not be shown as current: {details:?}"
        );

        // Recovery: a real reading wins immediately, no waiting for more ticks.
        let recovered_at = stale_at + Duration::from_secs(5);
        let mut recovered = stale;
        recovered.t_max = Some(32.0);
        recovered.temps = [
            ("vr".to_owned(), Some(32.0)),
            ("skin1".to_owned(), Some(32.0)),
            ("skin2".to_owned(), Some(31.0)),
        ]
        .into_iter()
        .collect();
        merge_carry(&mut recovered, &cached, &stamps, recovered_at);
        assert_eq!(recovered.t_max, Some(32.0));
        let details = details_labels(&tray_with(recovered, &path));
        assert!(
            details.get(3).is_some_and(|line| line.contains("32 °C")),
            "a real reading wins immediately: {details:?}"
        );

        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    fn view_at(reachable: bool) -> View {
        View {
            reachable,
            claim: "auto:quiet".to_owned(),
            effective_tier: "balanced".to_owned(),
            t_max: Some(27.0),
            power_w: Some(3.0),
            on_ac: Some(true),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Missing),
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            ..View::default()
        }
    }

    /// r43 T1: the top level is FOUR tiers + the firmware toggle + details + quit; a pinned
    /// tier (2-4) on AC adds the turbo row (r174 S1: auto omits it, so the count is 7 or 8).
    #[test]
    fn the_top_level_menu_has_one_axis_and_at_most_eight_labels() {
        let tray = tray_with(view_at(true), Path::new("/tmp/does-not-matter"));
        let labels = top_labels(&tray);
        // TASKS r58 T45: no gray status row any more -- the menu starts with the radios.
        assert_eq!(
            labels.len(),
            7,
            "4 tiers + 1 firmware + 1 details + 1 quit (auto has no turbo row): {labels:?}"
        );
        assert!(
            labels[0].starts_with(text().tier_labels[0]),
            "the auto tier is the first choice: {labels:?}"
        );
        assert_eq!(&labels[1..4], &text().tier_labels[1..], "one tier axis");
        assert!(labels[0].contains(text().recommended), "{labels:?}");
        assert_eq!(labels[4], text().firmware_toggle);
        assert!(
            !labels
                .iter()
                .any(|label| label.contains(text().turbo_label)),
            "the auto tier omits the inert turbo row: {labels:?}"
        );
        assert_eq!(labels[5], text().details);
        assert_eq!(labels[6], text().quit);
        // The menu ITEM count (separators included) also stays inside the design's bound.
        assert!(tray.menu().len() <= 9, "{} items", tray.menu().len());
    }

    /// TASKS r174 S1: the turbo row exists only when a click would cycle it. An inert row
    /// used to be inserted disabled with the reason in its label; the owner wants it gone.
    #[test]
    fn the_turbo_row_is_omitted_when_it_would_not_cycle() {
        let turbo = text().turbo_label;
        let pinned = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
            effective_tier: "balanced".to_owned(),
            ..view_at(true)
        };

        // Pinned 2-4 on AC: two turbo choices, so 4 tiers + firmware + on/off + details +
        // quit = 9 labels.
        let tray = tray_with(pinned.clone(), Path::new("/tmp/does-not-matter"));
        let labels = top_labels(&tray);
        assert_eq!(labels.len(), 9, "{labels:?}");
        assert!(labels[5].contains(turbo), "{labels:?}");
        let group = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::RadioGroup(group)
                    if group
                        .options
                        .iter()
                        .any(|option| option.label.contains(turbo)) =>
                {
                    Some(group)
                }
                _ => None,
            })
            .expect("the manual tier has a two-way turbo choice");
        assert_eq!(
            group.options.len(),
            2,
            "no auto option on a manual tier: {labels:?}"
        );

        // Auto: sv owns turbo, so the row is omitted and the top level has 7 labels.
        let auto = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("auto".to_owned())),
            effective_tier: "auto".to_owned(),
            ..pinned.clone()
        };
        let tray = tray_with(auto, Path::new("/tmp/does-not-matter"));
        let labels = top_labels(&tray);
        assert_eq!(labels.len(), 7, "{labels:?}");
        assert!(
            !labels.iter().any(|label| label.contains(turbo)),
            "{labels:?}"
        );

        // r186 S1: a manual tier on battery is actionable, so the two options stay.
        let battery = View {
            on_ac: Some(false),
            ..pinned.clone()
        };
        let tray = tray_with(battery, Path::new("/tmp/does-not-matter"));
        let labels = top_labels(&tray);
        assert_eq!(labels.len(), 9, "{labels:?}");
        assert_eq!(
            labels.iter().filter(|label| label.contains(turbo)).count(),
            2,
            "battery manual offers on/off only: {labels:?}"
        );

        // Unsupported platform: no turbo row; the platform notice is its own row.
        let mut tray = tray_with(pinned, Path::new("/tmp/does-not-matter"));
        tray.platform_override = Some(sv_core::platform::PlatformRead::new(
            "XPS-13",
            false,
            sv_core::platform::PlatformSource::Dmi,
        ));
        let labels = top_labels(&tray);
        assert!(
            !labels.iter().any(|label| label.contains(turbo)),
            "{labels:?}"
        );
        let without_notice: Vec<_> = labels
            .iter()
            .filter(|label| !label.contains("unsupported-platform"))
            .collect();
        assert_eq!(without_notice.len(), 7, "{labels:?}");
    }

    /// r43.1 (owner): the icon NEVER changes. Every state returns the same name -- the state
    /// is text in the header/tooltip, so the tray does not flicker as the tiers move.
    #[test]
    fn the_icon_is_stable() {
        let base = view_at(true);
        let states = [
            base.clone(),
            View {
                reachable: false,
                ..base.clone()
            },
            View {
                control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
                ..base.clone()
            },
            View {
                manual: true,
                ..base.clone()
            },
            View {
                effective_tier: "performance".to_owned(),
                ..base.clone()
            },
            View {
                on_ac: Some(false),
                ..base.clone()
            },
            View {
                t_max: Some(44.0),
                ..base.clone()
            },
            View {
                temps: [("vr".to_owned(), Some(53.0))].into_iter().collect(),
                ..base.clone()
            },
        ];
        for state in states {
            assert_eq!(
                tray_with(state, Path::new("/tmp/x")).icon_name(),
                "temperature-normal"
            );
        }
    }

    /// r184 S1: a manual tier's turbo is a plain on/off radio, selected by the value actually
    /// in force, and a click writes that value without any three-state cycle.
    #[test]
    fn the_manual_turbo_radio_is_two_way_and_writes_the_choice() {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-turbo-radio-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: dir.join("control.sock"),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            ..GovernorConfig::default()
        };
        std::fs::write(&config.turbo_file, "on\n").unwrap();
        let pinned = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("balanced".to_owned())),
            effective_tier: "balanced".to_owned(),
            on_ac: Some(true),
            reachable: true,
            turbo: sv_core::Turbo::On,
            ..View::default()
        };
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::new(Mutex::new(pinned)),
            config: config.clone(),
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
        };
        let group = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::RadioGroup(group)
                    if group
                        .options
                        .iter()
                        .any(|opt| opt.label.contains(text().turbo_label)) =>
                {
                    Some(group)
                }
                _ => None,
            })
            .expect("a two-way turbo group");
        assert_eq!(group.options.len(), 2);
        assert_eq!(group.selected, 0, "on is selected");
        assert!(
            group
                .options
                .iter()
                .all(|opt| !opt.label.contains(text().turbo_auto)),
            "no auto option in a manual tier"
        );
        (group.select)(&mut tray, 1);
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).unwrap(),
            "off\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// r186 S1: a manual tier on battery still shows the two-way turbo choice.
    #[test]
    fn a_manual_tier_shows_turbo_on_battery_but_auto_does_not() {
        let manual = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("sv".to_owned())),
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("performance".to_owned())),
            effective_tier: "power-saver".to_owned(),
            on_ac: Some(false),
            reachable: true,
            turbo: sv_core::Turbo::Off,
            ..view_at(true)
        };
        let labels = top_labels(&tray_with(
            manual.clone(),
            Path::new("/tmp/does-not-matter"),
        ));
        assert_eq!(
            labels
                .iter()
                .filter(|label| label.contains(text().turbo_label))
                .count(),
            2,
            "manual tier on battery keeps on/off: {labels:?}"
        );

        let auto = View {
            tier: sv_core::classify_tier(sv_core::PolicyRead::Value("auto".to_owned())),
            ..manual
        };
        let labels = top_labels(&tray_with(auto, Path::new("/tmp/does-not-matter")));
        assert!(
            !labels
                .iter()
                .any(|label| label.contains(text().turbo_label)),
            "auto tier on battery stays hidden: {labels:?}"
        );
    }

    /// r184 S1: crossing the auto/manual boundary writes the effective turbo once; staying
    /// within one kind of tier writes nothing.
    #[test]
    fn a_tier_click_pins_turbo_only_on_the_boundary() {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-tier-turbo-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: dir.join("control.sock"),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            ..GovernorConfig::default()
        };
        std::fs::write(&config.mode_file, "sv\n").unwrap();
        std::fs::write(&config.intent_file, "auto\n").unwrap();
        std::fs::write(&config.turbo_file, "off\n").unwrap(); // stale pin, ignored while auto
        let ac = dir.join("power");
        std::fs::create_dir_all(ac.join("AC")).unwrap();
        std::fs::write(ac.join("AC/type"), "Mains\n").unwrap();
        std::fs::write(ac.join("AC/online"), "1\n").unwrap();
        let old_ac = std::env::var_os("SV_POWER_SUPPLY_DIR");
        // SAFETY: the gate runs tests with --test-threads=1; this is a test-only env write,
        // restored before the test ends. No production code touches the environment.
        unsafe { std::env::set_var("SV_POWER_SUPPLY_DIR", &ac) };
        let mut tray = tray_with(view_at(true), &config.socket);
        tray.config = config.clone();
        tray.set_tier("balanced"); // auto -> manual on AC: effective was on
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).unwrap(),
            "balanced\n"
        );
        assert_eq!(std::fs::read_to_string(&config.turbo_file).unwrap(), "on\n");

        tray.set_tier("performance"); // manual -> manual: no turbo write
        assert_eq!(std::fs::read_to_string(&config.turbo_file).unwrap(), "on\n");

        tray.set_tier("auto"); // manual -> auto: restore the internal auto state
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).unwrap(),
            "auto\n"
        );
        // SAFETY: same mitigation as above.
        unsafe {
            match old_ac {
                Some(value) => std::env::set_var("SV_POWER_SUPPLY_DIR", value),
                None => std::env::remove_var("SV_POWER_SUPPLY_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// r43 §2: the tier radio writes the intent and is inert in firmware mode; the firmware
    /// toggle writes the mode. Both are the two policy files -- nothing else.
    #[test]
    fn the_tier_radio_and_the_firmware_toggle_write_the_policy_files() {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-r43-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: dir.join("control.sock"),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            ..GovernorConfig::default()
        };
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::new(Mutex::new(view_at(false))),
            config,
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
        };

        let groups: Vec<RadioGroup<Tray>> = tray
            .menu()
            .into_iter()
            .filter_map(|item| match item {
                MenuItem::RadioGroup(group) => Some(group),
                _ => None,
            })
            .collect();
        assert_eq!(groups.len(), 1, "ONE radio axis (the tiers)");
        assert_eq!(groups[0].selected, 0, "auto is selected");
        assert!(groups[0].options.iter().all(|option| option.enabled));
        (groups[0].select)(&mut tray, 3);
        assert_eq!(
            std::fs::read_to_string(dir.join("tier")).unwrap().trim(),
            "performance"
        );

        // The firmware toggle reflects `mode=system` and flips it.
        let firmware = View {
            control: sv_core::classify_control(sv_core::PolicyRead::Value("system".to_owned())),
            ..view_at(true)
        };
        let mut tray = Tray {
            view: Arc::new(Mutex::new(firmware)),
            config: tray.config.clone(),
            signals: tray.signals.clone(),
            stamps: Arc::clone(&tray.stamps),
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
        };
        let checked = |tray: &Tray| {
            tray.menu()
                .into_iter()
                .find_map(|item| match item {
                    MenuItem::Checkmark(item) => Some(item.checked),
                    _ => None,
                })
                .unwrap()
        };
        assert!(checked(&tray));
        let activate = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Checkmark(item) => Some(item.activate),
                _ => None,
            })
            .unwrap();
        (activate)(&mut tray);
        assert_eq!(
            std::fs::read_to_string(dir.join("mode")).unwrap().trim(),
            "sv",
            "unchecking the firmware toggle writes mode=sv"
        );

        // In firmware mode the tier radio is disabled (the closed loop is not running).
        let smart = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::RadioGroup(group) => Some(group.options),
                _ => None,
            })
            .unwrap();
        assert!(
            smart.iter().all(|option| !option.enabled),
            "firmware mode grays the tiers out"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// r43.1/43.2: the details submenu is read-only and bounded (3 rows, 4 with one hint).
    /// The WORDS are the presenter's (tested in `sv_client::present`); this checks the menu.
    #[test]
    fn the_details_are_read_only_and_bounded() {
        let tray = tray_with(
            View {
                temps: [("skin1".to_owned(), Some(33.0))].into_iter().collect(),
                auto_load: Some(3.5),
                auto_reason: Some("idle".to_owned()),
                ..view_at(true)
            },
            Path::new("/tmp/does-not-matter"),
        );
        let rows = details_labels(&tray);
        assert_eq!(rows.len(), 5, "{rows:?}");

        // Every child is an informative, non-clickable Standard row.
        let sub = tray
            .menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::SubMenu(sub) => Some(sub),
                _ => None,
            })
            .expect("a details submenu");
        assert!(
            sub.submenu.iter().all(|child| match child {
                MenuItem::Separator => true,
                MenuItem::Standard(row) =>
                    !row.enabled && row.disposition == ksni::menu::Disposition::Informative,
                _ => false,
            }),
            "details are read-only (a separator is the only non-row child allowed)"
        );

        // An abnormal policy file keeps the same five rows: the `状态:` row says why.
        let invalid = tray_with(
            View {
                tier: sv_core::classify_tier(sv_core::PolicyRead::Value("turbo".to_owned())),
                ..view_at(true)
            },
            Path::new("/tmp/x"),
        );
        let rows = details_labels(&invalid);
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(rows[0].contains("档位文件无效"), "{rows:?}");
    }

    /// r43.4 T12: the MENU labels are half-width too (the presenter's own strings are
    /// covered by `sv_client::present`).
    #[test]
    fn the_menu_labels_use_half_width_punctuation() {
        let tray = tray_with(view_at(true), Path::new("/tmp/x"));
        let mut labels = top_labels(&tray);
        labels.push(text().firmware_toggle.to_owned());
        labels.push(text().recommended.to_owned());
        for label in labels {
            assert!(
                !label.chars().any(|c| "（）：，；".contains(c)),
                "full-width punctuation in {label:?}"
            );
        }
    }

    /// TASKS r43.4 T13: the menu-open path must go through the same carry as the 5 s tick. A
    /// fresh executor (no RAPL baseline yet) answers without `power_watts`; the cached watts
    /// must survive, and an expired stamp or an outage must not resurrect them.
    #[test]
    fn the_menu_hook_carries_the_power_across_a_fresh_read() {
        let (path, server) = snapshot_without_power("menu-power");
        let cached = View {
            claim: "auto:quiet".to_owned(),
            reachable: true,
            t_max: Some(30.0),
            power_w: Some(3.8),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached.clone()));
        let (signals, _rx) = mpsc::channel();
        let now = Instant::now();
        let stamps = Arc::new(Mutex::new(CarryStamps {
            temp: Some(now),
            power: Some(now),
        }));
        let mut tray = Tray {
            view: Arc::clone(&view),
            config: test_config(&path),
            signals,
            stamps,
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
        };
        tray.menu_about_to_show();
        {
            let refreshed = view.lock().unwrap();
            assert!(refreshed.reachable);
            assert_eq!(refreshed.t_max, Some(41.5), "the fresh temperature wins");
            assert_eq!(
                refreshed.power_w,
                Some(3.8),
                "a fresh read without RAPL power must keep the cached watts"
            );
        }
        server.join().unwrap();

        // The same helper with an EXPIRED power stamp does not carry.
        let (path, server) = snapshot_without_power("menu-power-old");
        let mut tray = Tray {
            view: Arc::new(Mutex::new(cached.clone())),
            config: test_config(&path),
            signals: mpsc::channel().0,
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
            stamps: Arc::new(Mutex::new(CarryStamps {
                temp: Some(Instant::now()),
                power: Some(Instant::now() - POWER_STALE_AFTER - Duration::from_secs(1)),
            })),
        };
        let stale_view = Arc::clone(&tray.view);
        tray.menu_about_to_show();
        assert_eq!(
            stale_view.lock().unwrap().power_w,
            None,
            "an expired power stamp must not carry"
        );
        server.join().unwrap();
    }

    /// TASKS r43.4 T13: the click path has the same merge as the menu hook.
    #[test]
    fn a_click_carries_the_power_across_a_fresh_read() {
        let (path, server) = snapshot_without_power("click-power");
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-click-power-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: path.clone(),
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            ..GovernorConfig::default()
        };
        let cached = View {
            claim: "auto:quiet".to_owned(),
            reachable: true,
            t_max: Some(30.0),
            power_w: Some(3.8),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached));
        let (signals, _rx) = mpsc::channel();
        let now = Instant::now();
        let mut tray = Tray {
            view: Arc::clone(&view),
            config,
            signals,
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
            stamps: Arc::new(Mutex::new(CarryStamps {
                temp: Some(now),
                power: Some(now),
            })),
        };
        tray.set_tier("performance");
        assert_eq!(
            view.lock().unwrap().power_w,
            Some(3.8),
            "a click must not drop the watts either"
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS S16: a poisoned view lock must keep the last values and say so, not render a
    /// default panel that looks like a dead executor.
    /// TASKS r43.3 T10: one `null` power frame (two display reads inside the executor's 0.5 s
    /// RAPL window) reuses the last measured watts for 15 s; an outage clears it. The header
    /// keeps its `W` for that bounded time and drops it afterwards, and the carried value is
    /// identical to the cache, so the A1 "no change, no update" rule still holds.
    #[test]
    fn a_missing_power_read_carries_the_last_watts_for_a_bounded_time() {
        let t = text();
        let no_power = View {
            power_w: None,
            ..view_at(true)
        };
        let cached = 3.8;
        let now = Instant::now();
        let last = now - Duration::from_secs(14);

        let cached_view = View {
            power_w: Some(cached),
            ..no_power.clone()
        };
        let stamps = CarryStamps {
            temp: None,
            power: Some(last),
        };
        let mut within = no_power.clone();
        merge_carry(&mut within, &cached_view, &stamps, now);
        assert_eq!(within.power_w, Some(cached));
        let details = sv_client::present::details_rows(&within, &t);
        assert!(
            details[1].contains("3.8 W"),
            "the details keep the watts: {details:?}"
        );

        let mut store = within.clone();
        assert!(
            !replace_if_changed(&mut store, within.clone()),
            "a carried value must not trigger an SNI update"
        );

        let mut stale = no_power.clone();
        let at = last + POWER_STALE_AFTER + Duration::from_secs(1);
        merge_carry(&mut stale, &cached_view, &stamps, at);
        assert_eq!(stale.power_w, None, "an old value must not be repeated");
        let details = sv_client::present::details_rows(&stale, &t);
        assert!(
            details[1].ends_with('-') && !details[1].contains("3.8"),
            "no stale watts: {details:?}"
        );

        let mut down = View {
            reachable: false,
            ..no_power
        };
        merge_carry(&mut down, &cached_view, &stamps, now);
        assert_eq!(down.power_w, None, "an outage never shows old watts");
        assert!(
            sv_client::present::details_rows(&down, &t)[1].ends_with('-'),
            "{:?}",
            sv_client::present::details_rows(&down, &t)
        );
    }

    #[test]
    fn a_poisoned_view_keeps_the_last_values_and_says_so() {
        let (signals, _rx) = mpsc::channel();
        let view = Arc::new(Mutex::new(View {
            reachable: true,
            ..View::default()
        }));
        let poison = Arc::clone(&view);
        let _ = std::thread::spawn(move || {
            let _guard = poison.lock().expect("fresh lock");
            panic!("poison the view lock");
        })
        .join();
        let tray = Tray {
            view,
            config: test_config(Path::new("/tmp/does-not-matter")),
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
        };
        let snap = tray.snapshot();
        assert!(!snap.reachable);
        assert!(snap.error.contains("poisoned"), "{}", snap.error);
        // Rendering must still work (no panic, no empty menu).
        assert!(!tray.menu().is_empty());
    }

    /// TASKS S4: the hidden-state write refuses a symlink at the state path. The old local
    /// temp+rename would have followed it and replaced the target.
    #[test]
    fn the_hidden_state_refuses_a_planted_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "sv-tray-hidden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch");
        let target = dir.join("target");
        std::fs::write(&target, "keep me\n").expect("target");
        let path = dir.join("state");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");

        assert!(
            write_state(&path, true, None).is_err(),
            "must refuse the symlink"
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("target"),
            "keep me\n",
            "the symlink target must not be replaced"
        );

        std::fs::remove_file(&path).expect("unlink");
        write_state(&path, true, None).expect("a plain file is written");
        assert_eq!(std::fs::read_to_string(&path).expect("state"), "hidden=1\n");
        assert!(read_hidden(&path));
        write_state(&path, false, None).expect("update");
        assert!(!read_hidden(&path));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_silent_executor_costs_at_most_the_menu_deadline() {
        let (path, server) = silent_socket("view");
        let start = Instant::now();
        let view = read_view_with_timeout(&test_config(&path), MENU_REFRESH_TIMEOUT);
        let elapsed = start.elapsed();
        assert!(!view.reachable, "a silent executor is unreachable");
        assert!(
            elapsed < Duration::from_millis(300),
            "read_view took {elapsed:?}, the menu would be delayed"
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    /// TASKS r41 S7: the menu hook refreshes the executor state within its deadline but keeps
    /// the PPD profile from the slow path -- the hook must not spawn `busctl`.
    #[test]
    fn the_menu_hook_keeps_the_cached_view_when_the_refresh_times_out() {
        let (path, server) = silent_socket("menu");
        let cached = View {
            claim: "auto:quiet".to_owned(),
            reachable: true,
            t_max: Some(42.0),
            ..View::default()
        };
        let view = Arc::new(Mutex::new(cached.clone()));
        let (signals, _rx) = mpsc::channel();
        let mut tray = Tray {
            view: Arc::clone(&view),
            config: test_config(&path),
            signals,
            stamps: Arc::new(Mutex::new(CarryStamps::default())),
            last_error: Arc::new(Mutex::new(None)),
            platform_override: Some(sv_core::platform::PlatformRead::assumed()),
        };

        let start = Instant::now();
        tray.menu_about_to_show();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(300),
            "the menu hook took {elapsed:?}"
        );
        assert_eq!(
            *view.lock().unwrap(),
            cached,
            "a timed-out refresh must not replace the cached view"
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
