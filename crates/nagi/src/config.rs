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
    /// Non-fatal parse problems collected during [`GovernorConfig::load`]
    /// (e.g. an unparseable value keeps its default). Empty when clean.
    pub warnings: Vec<String>,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            params: Params::default(),
            socket: PathBuf::from(DEFAULT_SOCKET),
            dry_run: false,
            max_ticks: None,
            heartbeat: None,
            warnings: Vec::new(),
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
                // Lower-case option names, matching configparser's optionxform
                // (so `HIGH = 60` is not silently ignored).
                sections
                    .entry(current.clone())
                    .or_default()
                    .insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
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
    ///
    /// Values that are present but unparseable keep their default and record a
    /// warning (visible via [`GovernorConfig::warnings`]); semantic mistakes are
    /// caught by [`GovernorConfig::validate`].
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let ini = Ini::load(path);
        let mut cfg = Self::default();
        let mut warnings = Vec::new();
        {
            let p = &mut cfg.params;
            set_int(&ini, "high", &mut p.high, &mut warnings);
            set_int(&ini, "low", &mut p.low, &mut warnings);
            set_int(&ini, "reset_band", &mut p.reset_band, &mut warnings);
            set_u64(&ini, "quiet_hold", &mut p.quiet_hold, &mut warnings);
            set_u64(&ini, "interval", &mut p.interval, &mut warnings);
            set_u64(&ini, "gap_reset", &mut p.gap_reset, &mut warnings);
            set_u64(&ini, "reassert_cool", &mut p.reassert_cool, &mut warnings);
            set_u64(&ini, "reassert_quiet", &mut p.reassert_quiet, &mut warnings);
            if let Some(raw) = ini.get("governor", "bootstrap_at") {
                if raw.trim().is_empty() {
                    // Explicitly empty = disable cold-boot compensation.
                    p.bootstrap_at = Vec::new();
                } else {
                    match parse_list(raw) {
                        Some(list) => p.bootstrap_at = list,
                        None => warnings.push(format!(
                            "[governor] bootstrap_at={raw:?} is not a list of integers; \
                             keeping {:?}",
                            p.bootstrap_at
                        )),
                    }
                }
            }
        }
        if let Some(v) = ini.get("governor", "socket") {
            cfg.socket = PathBuf::from(v);
        }
        if let Some(v) = ini.get("governor", "heartbeat") {
            cfg.heartbeat = Some(PathBuf::from(v));
        }
        if let Some(v) = ini.get("governor", "dry_run") {
            match parse_bool(v) {
                Some(b) => cfg.dry_run = b,
                None => warnings.push(format!(
                    "[governor] dry_run={v:?} is not a boolean; keeping {}",
                    cfg.dry_run
                )),
            }
        }
        cfg.warnings = warnings;
        cfg
    }

    /// Validate the loaded configuration. Returns every problem found.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = self.params.validate().err().unwrap_or_default();
        if self.socket.as_os_str().is_empty() {
            errors.push("socket path must not be empty".to_owned());
        }
        if matches!(&self.heartbeat, Some(p) if p.as_os_str().is_empty()) {
            errors.push("heartbeat path must not be empty when set".to_owned());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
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

fn set_int(ini: &Ini, key: &str, field: &mut i32, warnings: &mut Vec<String>) {
    if let Some(raw) = ini.get("governor", key) {
        match raw.trim().parse::<i32>() {
            Ok(v) => *field = v,
            Err(_) => warnings.push(format!(
                "[governor] {key}={raw:?} is not an integer; keeping {field}"
            )),
        }
    }
}

fn set_u64(ini: &Ini, key: &str, field: &mut u64, warnings: &mut Vec<String>) {
    if let Some(raw) = ini.get("governor", key) {
        match raw.trim().parse::<u64>() {
            Ok(v) => *field = v,
            Err(_) => warnings.push(format!(
                "[governor] {key}={raw:?} is not a non-negative integer; keeping {field}"
            )),
        }
    }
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
