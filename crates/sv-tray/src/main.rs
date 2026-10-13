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
//! Degraded path (docs/archive/UI-DESIGN.md §6.4): a desktop with no StatusNotifierItem host cannot show a
//! tray at all. The tray menu is the whole UI (TASKS T7): there is no separate panel window,
//! so no second binary and no GUI toolkit dependency.

use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CONF: &str = "/etc/sv.conf";
/// The user-tier intent file the governor reads (TASKS T3). The tray is a *policy client*:
/// it expresses an intent here and the governor -- the single decision maker -- turns it into
/// curves and limits. The tray never writes the executor's hardware directly.
const INTENT: &str = "/var/lib/sv/tier";
/// The control-mode file (TASKS A): `system` hands the fan/PL/EPP back to the firmware / PPD,
/// `sv` runs the closed loop. The tray writes it; the governor reads it each tick.
const MODE: &str = "/var/lib/sv/mode";
const REFRESH: Duration = Duration::from_secs(3);
/// The three tiers' wire names, in menu order.
const TIERS: [&str; 3] = ["power-saver", "balanced", "performance"];

/// UI strings, chosen from the environment so the tray follows the system language (the
/// retired panel did the same; HISTORY gui commits). English is the fallback.
#[derive(Clone, Copy)]
struct Text {
    unreachable: &'static str,
    unreachable_prefix: &'static str,
    governor: &'static str,
    manual: &'static str,
    control: &'static str,
    mode: &'static str,
    control_mode: &'static str,
    power: &'static str,
    tier: &'static str,
    /// Prefix for the effective tier when it differs from the user's choice (SV-TASKS §7.2).
    effective: &'static str,
    max_temp: &'static str,
    pl_cap: &'static str,
    firmware_default: &'static str,
    tier_labels: [&'static str; 3],
    mode_labels: [&'static str; 2],
    quit: &'static str,
}

const EN: Text = Text {
    unreachable: "unreachable",
    unreachable_prefix: "executor unreachable",
    governor: "governor",
    manual: "manual",
    control: "control",
    mode: "mode",
    control_mode: "Control mode",
    power: "power",
    tier: "tier",
    effective: "effective",
    max_temp: "max temp",
    pl_cap: "PL cap",
    firmware_default: "firmware default",
    tier_labels: ["Best power efficiency", "Balanced", "Best performance"],
    mode_labels: ["System default", "Smart control"],
    quit: "Quit tray",
};

const ZH: Text = Text {
    unreachable: "不可达",
    unreachable_prefix: "执行器不可达",
    governor: "治理器",
    manual: "手动",
    control: "控制",
    mode: "模式",
    control_mode: "控制方式",
    power: "电源",
    tier: "档位",
    effective: "实际",
    max_temp: "最高温",
    pl_cap: "功耗上限",
    firmware_default: "固件默认",
    tier_labels: ["最佳能效", "平衡", "最佳性能"],
    mode_labels: ["系统默认", "智能调节（推荐）"],
    quit: "退出托盘",
};

fn text_for(lang: &str) -> Text {
    if lang.to_ascii_lowercase().starts_with("zh") {
        ZH
    } else {
        EN
    }
}

fn text() -> Text {
    let lang = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    text_for(&lang)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tray_follows_the_system_language() {
        assert_eq!(text_for("zh_CN.UTF-8").quit, ZH.quit);
        assert_eq!(text_for("zh_TW").quit, ZH.quit);
        assert_eq!(text_for("en_US.UTF-8").quit, EN.quit);
        assert_eq!(
            text_for("").quit,
            EN.quit,
            "unknown language falls back to English"
        );
        assert_ne!(ZH.quit, EN.quit);
        assert_eq!(ZH.tier_labels.len(), 3);
    }

    #[test]
    fn the_control_mode_and_tier_map_to_radio_indices() {
        assert_eq!(mode_index("system"), 0);
        assert_eq!(mode_index("sv"), 1);
        assert_eq!(
            mode_index(""),
            0,
            "no mode file means the safe system default"
        );
        assert_eq!(tier_index("power-saver"), 0);
        assert_eq!(tier_index("performance"), 2);
        assert_eq!(tier_index(""), 1, "no intent means balanced");
        assert_eq!(text_for("zh_CN").control_mode, ZH.control_mode);
    }

    #[test]
    fn a_live_instance_refuses_a_second_claim_and_releases_on_exit() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sv-tray-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = dir.join("sv-tray.lock");

        assert!(
            claim_single_instance(&token),
            "the first claim wins the token"
        );
        assert!(
            !claim_single_instance(&token),
            "a live holder refuses a second claim"
        );
        // The holder exiting unlinks its socket; the token is then reclaimable, so a crash never
        // wedges the tray permanently.
        std::fs::remove_file(&token).unwrap();
        assert!(
            claim_single_instance(&token),
            "a released token is reclaimable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// What the tray displays. One struct, so the tooltip and the menu cannot disagree.
#[derive(Clone, Debug, Default)]
struct View {
    claim: String,
    mode: String,
    spp: String,
    /// The user tier in force, read from the intent file (TASKS T3).
    intent: String,
    /// The tier the OS lever is actually following (SV-TASKS §7.2), read from the status:
    /// the same as `intent` on AC, but `power-saver` on battery. Empty when unreported.
    effective_tier: String,
    /// The control mode in force, read from the mode file (TASKS A): `system` or `sv`.
    control_mode: String,
    t_max: Option<f64>,
    limits: Option<(u8, u8)>,
    reachable: bool,
    error: String,
}

impl View {
    /// The tier line to show: the user's choice, plus the effective tier when they differ
    /// (SV-TASKS §7.2). On battery the tier file still says e.g. `performance` while the OS
    /// lever is forced to `power-saver`, so showing only the choice would be a lie.
    fn tier_line(&self, t: &Text) -> String {
        let chosen = if self.intent.is_empty() {
            "balanced"
        } else {
            &self.intent
        };
        if self.effective_tier.is_empty() || self.effective_tier == chosen {
            chosen.to_owned()
        } else {
            format!("{chosen} ({}: {})", t.effective, self.effective_tier)
        }
    }

    fn control(&self, t: &Text) -> String {
        if !self.reachable {
            return t.unreachable.to_owned();
        }
        if self.claim.starts_with("auto:") {
            format!("{} ({})", t.governor, self.claim)
        } else if self.claim.starts_with("override") {
            format!("{} ({})", t.manual, self.claim)
        } else {
            self.claim.clone()
        }
    }
}

fn socket_of() -> PathBuf {
    // Use the shared INI parser (sv_core::Ini) so the [section] structure is honoured, not a
    // section-blind "any line starting with socket" scan that could pick up a stray key (§7.1 #19).
    let found = std::fs::read_to_string(CONF).ok().and_then(|text| {
        sv_core::Ini::parse(&text)
            .get("governor", "socket")
            .map(str::to_owned)
    });
    PathBuf::from(found.unwrap_or_else(|| "/run/sv/control.sock".to_owned()))
}

fn ask(socket: &Path, payload: &str) -> Result<serde_json::Value, String> {
    let stream = UnixStream::connect(socket).map_err(|e| format!("connect: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .map_err(|e| e.to_string())?;
    {
        let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
        writer
            .write_all(payload.as_bytes())
            .map_err(|e| e.to_string())?;
        writer.write_all(b"\n").map_err(|e| e.to_string())?;
        let _ = writer.shutdown(std::net::Shutdown::Write);
    }
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|e| e.to_string())
}

fn read_intent() -> String {
    std::fs::read_to_string(INTENT)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// Express the user's tier: write the intent file the governor reads (TASKS T3).
///
/// **Write-then-rename**, not in place: the intent file may be owned by root (the soak driver
/// maintains it), and an in-place write then needs write permission on THAT FILE, which the
/// desktop user does not have -- the buttons silently did nothing. The DIRECTORY is
/// group-writable (panafanpwr), so creating our own temp file there and renaming over the
/// target needs only directory write, and the rename is atomic for the governor reading it.
fn set_intent(tier: &str) {
    if let Err(err) = write_intent(std::path::Path::new(INTENT), tier) {
        eprintln!("sv-tray: cannot set intent {INTENT}: {err}");
    }
}

fn write_intent(path: &std::path::Path, tier: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let tmp = dir.join(format!(".intent.{}.tmp", std::process::id()));
    let result =
        std::fs::write(&tmp, format!("{tier}\n")).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn read_mode() -> String {
    std::fs::read_to_string(MODE)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// Express the control mode (TASKS A): a policy input the governor reads, never a hardware
/// write. Same write-then-rename as the intent, for the same directory-permission reason.
fn write_mode(mode: &str) {
    if let Err(err) = write_intent(std::path::Path::new(MODE), mode) {
        eprintln!("sv-tray: cannot set mode {MODE}: {err}");
    }
}

/// Menu index of the control mode: 0 = system default, 1 = smart (sv). Anything that is not
/// exactly `sv` is the default `system` (TASKS T1).
fn mode_index(mode: &str) -> usize {
    usize::from(mode == "sv")
}

/// Menu index of the tier; an unrecorded intent falls back to balanced (index 1).
fn tier_index(intent: &str) -> usize {
    TIERS.iter().position(|&x| x == intent).unwrap_or(1)
}

fn read_view(socket: &Path) -> View {
    let mut view = View {
        intent: read_intent(),
        control_mode: read_mode(),
        ..View::default()
    };
    match ask(socket, r#"{"command":"status"}"#) {
        Ok(status) => {
            view.claim = status["fan"].as_str().unwrap_or("?").to_owned();
            view.mode = status["mode"].as_str().unwrap_or("?").to_owned();
            view.spp = status["ppd"].as_str().unwrap_or("-").to_owned();
            view.limits = status["limits"].as_object().and_then(|limits| {
                Some((
                    u8::try_from(limits["pl1"].as_u64()?).ok()?,
                    u8::try_from(limits["pl2"].as_u64()?).ok()?,
                ))
            });
            view.effective_tier = status["effective_tier"].as_str().unwrap_or("").to_owned();
            view.reachable = true;
        }
        Err(err) => {
            view.error = err;
            return view;
        }
    }
    if let Ok(state) = ask(socket, r#"{"command":"state"}"#) {
        let temps = &state["state"]["temperatures_c"];
        view.t_max = temps
            .as_object()
            .map(|map| {
                map.values()
                    .filter_map(serde_json::Value::as_f64)
                    .fold(f64::MIN, f64::max)
            })
            .filter(|value| *value > f64::MIN);
    }
    view
}

struct Tray {
    view: Arc<Mutex<View>>,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Tray {
    fn refresh(&self) {
        if let Ok(mut view) = self.view.lock() {
            *view = read_view(&self.socket);
        }
    }

    /// Express a tier (TASKS T3): a policy preset for the governor, not a hardware write.
    fn set_tier(&mut self, tier: &str) {
        set_intent(tier);
        self.refresh();
    }

    /// Express the control mode (TASKS A): hand everything back (`system`) or run the loop.
    fn set_mode(&mut self, mode: &str) {
        write_mode(mode);
        self.refresh();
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

fn radio(label: &str, enabled: bool) -> RadioItem {
    RadioItem {
        label: label.to_owned(),
        enabled,
        ..Default::default()
    }
}

impl ksni::Tray for Tray {
    // A left click opens the menu rather than doing something invisible: the tray's whole
    // job is to make the state and the four actions reachable in one gesture.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "sv-tray".to_owned()
    }

    fn title(&self) -> String {
        "SV Power Utility".to_owned()
    }

    fn icon_name(&self) -> String {
        "temperature-normal".to_owned()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let view = self.view.lock().map(|v| v.clone()).unwrap_or_default();
        let t = text();
        let description = if !view.reachable {
            format!("{}: {}", t.unreachable_prefix, view.error)
        } else {
            format!(
                "{}: {}\n{}: {}   {}: {}\n{}: {}\n{}: {}\n{}: {}",
                t.control,
                view.control(&t),
                t.mode,
                view.mode,
                t.power,
                view.spp,
                t.tier,
                view.tier_line(&t),
                t.max_temp,
                view.t_max
                    .map_or_else(|| "-".to_owned(), |x| format!("{x:.1} C")),
                t.pl_cap,
                view.limits.map_or_else(
                    || t.firmware_default.to_owned(),
                    |(a, b)| format!("{a}/{b} W")
                )
            )
        };
        ksni::ToolTip {
            title: "SV Power Utility".to_owned(),
            description,
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let view = self.view.lock().map(|v| v.clone()).unwrap_or_default();
        let t = text();
        // The tiers are the CLOSED LOOP's knobs: inert while the firmware owns the fan/PL/EPP
        // (`system`), so gray them out rather than let a click look effective (TASKS T3).
        let smart = view.control_mode == "sv";
        vec![
            item(
                format!("{}: {}", t.control, view.control(&t)),
                false,
                |_| {},
            ),
            item(
                format!(
                    "{}: {}",
                    t.max_temp,
                    view.t_max
                        .map_or_else(|| "-".to_owned(), |x| format!("{x:.1} C"))
                ),
                false,
                |_| {},
            ),
            MenuItem::Separator,
            item(
                format!(
                    "{}: {}",
                    t.pl_cap,
                    view.limits.map_or_else(
                        || t.firmware_default.to_owned(),
                        |(a, b)| format!("{a}/{b} W")
                    )
                ),
                false,
                |_| {},
            ),
            MenuItem::Separator,
            // The control mode (TASKS A): a top-level switch, kept apart from the tiers.
            item(t.control_mode, false, |_| {}),
            RadioGroup {
                selected: mode_index(&view.control_mode),
                select: Box::new(|tray: &mut Tray, i: usize| {
                    tray.set_mode(if i == 0 { "system" } else { "sv" });
                }),
                options: vec![radio(t.mode_labels[0], true), radio(t.mode_labels[1], true)],
            }
            .into(),
            MenuItem::Separator,
            // The three tiers are POLICY PRESETS (TASKS T3): each writes the intent the
            // governor reads, so the tray never becomes a second strategy source.
            item(format!("{}: {}", t.tier, view.tier_line(&t)), false, |_| {}),
            RadioGroup {
                selected: tier_index(&view.intent),
                select: Box::new(|tray: &mut Tray, i: usize| tray.set_tier(TIERS[i])),
                options: TIERS
                    .iter()
                    .zip(t.tier_labels.iter())
                    .map(|(_, label)| radio(label, smart))
                    .collect(),
            }
            .into(),
            MenuItem::Separator,
            item(t.quit, true, |tray| {
                tray.stop.store(true, Ordering::SeqCst);
                std::process::exit(0);
            }),
        ]
    }
}

/// The per-user runtime directory (or the temp dir when `XDG_RUNTIME_DIR` is unset), where the
/// single-instance token lives.
fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Claim the single-instance token at `path` by binding a unix socket there. `bind` is atomic, so
/// of two racing starts exactly one wins; the loser gets `false` and the caller exits 0 -- no
/// second tray icon and no error. A STALE socket left by a crash (bind fails, nothing listening)
/// is reclaimed, so a crash never wedges the tray. The token is best-effort: any other error still
/// returns `true` (never refuse to run just because the token could not be created). The bound
/// listener is leaked so the socket stays owned for the whole process lifetime.
fn claim_single_instance(path: &Path) -> bool {
    match UnixListener::bind(path) {
        Ok(listener) => {
            std::mem::forget(listener);
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                return false;
            }
            let _ = std::fs::remove_file(path);
            match UnixListener::bind(path) {
                Ok(listener) => {
                    std::mem::forget(listener);
                    true
                }
                Err(_) => false,
            }
        }
        Err(_) => true,
    }
}

fn main() {
    if let Some(arg) = std::env::args().nth(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "sv-tray — SV Power Utility tray menu\n\n  Left click opens the menu: \
                     tier presets (policy) and quit."
                );
                return;
            }
            other => {
                eprintln!("sv-tray: unknown argument {other:?}");
                std::process::exit(2);
            }
        }
    }

    let token = runtime_dir().join("sv-tray.lock");
    if !claim_single_instance(&token) {
        eprintln!(
            "sv-tray: already running (single-instance token {} is held); exiting",
            token.display()
        );
        std::process::exit(0);
    }

    let socket = socket_of();
    let view = Arc::new(Mutex::new(read_view(&socket)));
    let stop = Arc::new(AtomicBool::new(false));
    let tray = Tray {
        view: Arc::clone(&view),
        socket: socket.clone(),
        stop: Arc::clone(&stop),
    };
    let handle = match tray.spawn() {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("sv-tray: no StatusNotifierItem host ({err}); the tray menu needs one");
            std::process::exit(1);
        }
    };
    println!(
        "sv-tray: registered on the session bus, following {}",
        socket.display()
    );

    let refresher = Arc::clone(&view);
    let refresher_socket = socket;
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(REFRESH);
            if let Ok(mut slot) = refresher.lock() {
                *slot = read_view(&refresher_socket);
            }
            let _ = handle.update(|_tray| {});
        }
    });

    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}
