//! sv1-tray — the SV1 Power Utility tray icon.
//!
//! Thin client: it speaks to the executor's socket and nothing else. It never touches
//! /proc/acpi/call, because the EC has exactly one serialized accessor and a tray poking the
//! mailbox would be a second one (UI-DESIGN §0, hard constraint 1).
//!
//! Degraded path (UI-DESIGN §6.4): a desktop with no StatusNotifierItem host cannot show a
//! tray at all, so `--window` starts the panel directly and exits. The utility stays usable
//! either way -- the tray is an entry point, not the only one.

use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CONF: &str = "/etc/nagi.conf";
const PANEL: &str = "/usr/local/bin/sv1-panel";
const REFRESH: Duration = Duration::from_secs(3);

/// What the tray displays. One struct, so the tooltip and the menu cannot disagree.
#[derive(Clone, Debug, Default)]
struct View {
    claim: String,
    mode: String,
    spp: String,
    t_max: Option<f64>,
    limits: Option<(u8, u8)>,
    reachable: bool,
    error: String,
}

impl View {
    fn control(&self) -> String {
        if !self.reachable {
            return "unreachable".to_owned();
        }
        if self.claim.starts_with("auto:") {
            format!("governor ({})", self.claim)
        } else if self.claim.starts_with("override") {
            format!("manual ({})", self.claim)
        } else {
            self.claim.clone()
        }
    }
}

fn socket_of() -> PathBuf {
    let found = std::fs::read_to_string(CONF).ok().and_then(|text| {
        text.lines()
            .filter_map(|line| line.trim().strip_prefix("socket"))
            .filter_map(|rest| rest.trim().strip_prefix('='))
            .map(|value| value.trim().to_owned())
            .next_back()
    });
    PathBuf::from(found.unwrap_or_else(|| "/run/nagi-hw/nagi.sock".to_owned()))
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

fn read_view(socket: &Path) -> View {
    let mut view = View::default();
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
    /// The quick actions, all of them socket writes -- identical to the CLI's.
    fn send(&self, payload: &str) {
        if let Err(err) = ask(&self.socket, payload) {
            eprintln!("sv1-tray: {err}");
        }
        self.refresh();
    }

    fn refresh(&self) {
        if let Ok(mut view) = self.view.lock() {
            *view = read_view(&self.socket);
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

impl ksni::Tray for Tray {
    // A left click opens the menu rather than doing something invisible: the tray's whole
    // job is to make the state and the four actions reachable in one gesture.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "sv1-tray".to_owned()
    }

    fn title(&self) -> String {
        "SV1 Power Utility".to_owned()
    }

    fn icon_name(&self) -> String {
        "temperature-normal".to_owned()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let view = self.view.lock().map(|v| v.clone()).unwrap_or_default();
        let description = if !view.reachable {
            format!("executor unreachable: {}", view.error)
        } else {
            format!(
                "control: {}\nmode: {}   power: {}\nmax temp: {}\nPL cap: {}",
                view.control(),
                view.mode,
                view.spp,
                view.t_max
                    .map_or_else(|| "-".to_owned(), |t| format!("{t:.1} C")),
                view.limits.map_or_else(
                    || "firmware default".to_owned(),
                    |(a, b)| format!("{a}/{b} W")
                )
            )
        };
        ksni::ToolTip {
            title: "SV1 Power Utility".to_owned(),
            description,
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let view = self.view.lock().map(|v| v.clone()).unwrap_or_default();
        vec![
            item(format!("control: {}", view.control()), false, |_| {}),
            item(
                format!(
                    "max temp: {}",
                    view.t_max
                        .map_or_else(|| "-".to_owned(), |t| format!("{t:.1} C"))
                ),
                false,
                |_| {},
            ),
            MenuItem::Separator,
            item(
                format!(
                    "PL cap: {}",
                    view.limits.map_or_else(
                        || "firmware default".to_owned(),
                        |(a, b)| format!("{a}/{b} W")
                    )
                ),
                false,
                |_| {},
            ),
            item("Curve: quiet", view.reachable, |tray| {
                tray.send(r#"{"command":"set-fan-profile","name":"quiet"}"#)
            }),
            item("Curve: cool", view.reachable, |tray| {
                tray.send(r#"{"command":"set-fan-profile","name":"cool"}"#)
            }),
            item("Fan: release to governor", view.reachable, |tray| {
                tray.send(r#"{"command":"release-fan-speed"}"#)
            }),
            item("Power limits: reset", view.reachable, |tray| {
                tray.send(r#"{"command":"reset"}"#)
            }),
            MenuItem::Separator,
            item("Open panel…", true, |_| {
                if let Err(err) = std::process::Command::new(PANEL).spawn() {
                    eprintln!("sv1-tray: cannot start {PANEL}: {err}");
                }
            }),
            item("Quit", true, |tray| {
                tray.stop.store(true, Ordering::SeqCst);
                std::process::exit(0);
            }),
        ]
    }
}

fn main() {
    let mut window_only = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--window" => window_only = true,
            "-h" | "--help" => {
                println!(
                    "sv1-tray [--window]\n\n  --window   no tray host? start the panel directly and exit"
                );
                return;
            }
            other => {
                eprintln!("sv1-tray: unknown argument {other:?}");
                std::process::exit(2);
            }
        }
    }

    if window_only {
        match std::process::Command::new(PANEL).spawn() {
            Ok(_) => return,
            Err(err) => {
                eprintln!("sv1-tray: cannot start {PANEL}: {err}");
                std::process::exit(1);
            }
        }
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
            eprintln!("sv1-tray: no StatusNotifierItem host ({err}); try --window");
            std::process::exit(1);
        }
    };
    println!(
        "sv1-tray: registered on the session bus, following {}",
        socket.display()
    );

    let refresher = Arc::clone(&view);
    let refresher_socket = socket.clone();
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
