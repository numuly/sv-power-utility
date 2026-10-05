//! Configuration (DESIGN.md §4.6).
//!
//! The recommended default is to keep reading `/etc/panafanpwrd.conf` so the
//! governor's tunables live beside the executor's, in an `[governor]` section.
//! We hand-write a tiny INI reader because the offline registry has no
//! `rust-ini`; configparser's surface we need is small (sections, `key = value`,
//! `#`/`;` comments including inline, integer/list/bool values).

use nagi_core::Params;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Default config path (shared with the upstream executor).
pub const DEFAULT_CONFIG: &str = "/etc/panafanpwrd.conf";
/// Default control socket.
pub const DEFAULT_SOCKET: &str = "/run/panafanpwr.sock";

/// Everything the governor needs to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GovernorConfig {
    pub params: Params,
    pub socket: PathBuf,
    /// Shadow mode: decide but never write (DESIGN.md §6 Phase 2).
    pub dry_run: bool,
    /// Optional cap on ticks, for `--once`/tests.
    pub max_ticks: Option<u64>,
    /// If set, touch this file every tick so the external sentinel can detect a
    /// hung-but-alive process (DESIGN.md §11.3(a)). `None` disables it.
    pub heartbeat: Option<PathBuf>,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            params: Params::default(),
            socket: PathBuf::from(DEFAULT_SOCKET),
            dry_run: false,
            max_ticks: None,
            heartbeat: None,
        }
    }
}

/// A minimal INI document.
#[derive(Clone, Debug, Default)]
pub struct Ini {
    sections: BTreeMap<String, BTreeMap<String, String>>,
}

impl Ini {
    /// Parse INI text with configparser-compatible comment handling.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut current = String::new();
        sections.entry(current.clone()).or_default();
        for raw in text.lines() {
            let line = strip_inline_comment(raw).trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(name) = rest.strip_suffix(']') {
                    current = name.trim().to_owned();
                    sections.entry(current.clone()).or_default();
                    continue;
                }
            }
            if let Some((key, value)) = line.split_once('=') {
                sections
                    .entry(current.clone())
                    .or_default()
                    .insert(key.trim().to_owned(), value.trim().to_owned());
            }
        }
        Self { sections }
    }

    /// Load and parse a file; empty document if unreadable.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::default(),
        }
    }

    #[must_use]
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .get(section)
            .and_then(|s| s.get(key))
            .map(String::as_str)
    }
}

/// Remove `#`/`;` comments, including inline ones preceded by whitespace
/// (matches `configparser(inline_comment_prefixes=("#",))` closely enough).
fn strip_inline_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut prev_ws = true; // start-of-line counts as "preceded by whitespace"
    for (i, &b) in bytes.iter().enumerate() {
        if (b == b'#' || b == b';') && prev_ws {
            return &line[..i];
        }
        prev_ws = b == b' ' || b == b'\t';
    }
    line
}

impl GovernorConfig {
    /// Load governor tunables from an INI file, falling back to defaults.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let ini = Ini::load(path);
        let mut cfg = Self::default();
        let p = &mut cfg.params;
        if let Some(v) = ini.get("governor", "high").and_then(parse_int) {
            p.high = v;
        }
        if let Some(v) = ini.get("governor", "low").and_then(parse_int) {
            p.low = v;
        }
        if let Some(v) = ini.get("governor", "reset_band").and_then(parse_int) {
            p.reset_band = v;
        }
        if let Some(v) = ini.get("governor", "quiet_hold").and_then(parse_u64) {
            p.quiet_hold = v;
        }
        if let Some(v) = ini.get("governor", "interval").and_then(parse_u64) {
            p.interval = v;
        }
        if let Some(v) = ini.get("governor", "gap_reset").and_then(parse_u64) {
            p.gap_reset = v;
        }
        if let Some(v) = ini.get("governor", "reassert_cool").and_then(parse_u64) {
            p.reassert_cool = v;
        }
        if let Some(v) = ini.get("governor", "reassert_quiet").and_then(parse_u64) {
            p.reassert_quiet = v;
        }
        if let Some(v) = ini.get("governor", "bootstrap_at") {
            if let Some(list) = parse_list(v) {
                p.bootstrap_at = list;
            }
        }
        if let Some(v) = ini.get("governor", "socket") {
            cfg.socket = PathBuf::from(v);
        }
        if let Some(v) = ini.get("governor", "heartbeat") {
            cfg.heartbeat = Some(PathBuf::from(v));
        }
        if let Some(v) = ini.get("governor", "dry_run").and_then(parse_bool) {
            cfg.dry_run = v;
        }
        cfg
    }

    /// Runtime knobs from the command line override the file.
    pub fn apply_cli(
        &mut self,
        dry_run: bool,
        socket: Option<PathBuf>,
        heartbeat: Option<PathBuf>,
        once: bool,
    ) {
        if dry_run {
            self.dry_run = true;
        }
        if let Some(socket) = socket {
            self.socket = socket;
        }
        if let Some(heartbeat) = heartbeat {
            self.heartbeat = Some(heartbeat);
        }
        if once {
            self.max_ticks = Some(1);
        }
    }
}

fn parse_int(s: &str) -> Option<i32> {
    s.trim().parse().ok()
}

fn parse_u64(s: &str) -> Option<u64> {
    s.trim().parse().ok()
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_list(s: &str) -> Option<Vec<u64>> {
    let mut out = Vec::new();
    for part in s.split([',', ' ', '\t']).filter(|p| !p.is_empty()) {
        out.push(part.trim().parse().ok()?);
    }
    (!out.is_empty()).then_some(out)
}
