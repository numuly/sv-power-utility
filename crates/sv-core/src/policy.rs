//! Three-state reads of the small policy files (round 22).
//!
//! "The file is absent" is the **normal default**; "the file exists but cannot be read or does
//! not parse" is **unknown**, and must be visible as such instead of silently collapsing into
//! the default. One classifier per family, shared by the engine, the CLI, the tray and
//! `doctor`, so the four surfaces cannot drift apart again.

use crate::config::ControlMode;
use crate::model::{Intent, Spp};
use crate::skin_trust::FanSource;
use std::path::PathBuf;

/// Where a policy read came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicySource {
    /// No file: the normal default.
    Missing,
    /// A readable, non-empty file.
    File,
    /// The file exists but is empty, unreadable or does not parse.
    Invalid,
}

impl PolicySource {
    /// The JSON/display word (`file`/`missing`/`invalid`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::File => "file",
            Self::Invalid => "invalid",
        }
    }
}

/// One policy-file read, before it is interpreted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyRead {
    Missing,
    /// Trimmed, non-empty text.
    Value(String),
    /// Why it cannot be used (empty, unreadable, garbage).
    Invalid(String),
}

impl PolicyRead {
    /// Classify file text: empty/whitespace is `Invalid("empty")`, never `Missing`.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            Self::Invalid("empty".to_owned())
        } else {
            Self::Value(trimmed.to_owned())
        }
    }

    /// Classify a filesystem read: not-found is `Missing`, every other error is `Invalid`.
    ///
    /// This is the only place the I/O error kinds are mapped, so a directory, a permission
    /// failure and a bad encoding all become the same visible "invalid" state.
    #[must_use]
    pub fn from_io(result: std::io::Result<String>) -> Self {
        match result {
            Ok(text) => Self::from_text(&text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(err) => Self::Invalid(err.to_string()),
        }
    }
}

/// The control mode with its provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlRead {
    /// `None` only when the file is invalid; missing resolves to the safe default (`system`).
    pub value: Option<ControlMode>,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for ControlRead {
    fn default() -> Self {
        Self {
            value: Some(ControlMode::System),
            source: PolicySource::Missing,
            error: None,
        }
    }
}

impl ControlRead {
    /// The mode the governor will actually run (`system` when unknown).
    #[must_use]
    pub fn effective(&self) -> ControlMode {
        self.value.unwrap_or(ControlMode::System)
    }

    /// The display/JSON name, or `None` for `unknown`.
    #[must_use]
    pub fn name(&self) -> Option<&'static str> {
        self.value.map(ControlMode::name)
    }
}

/// The user intent with its provenance (round 33 S3: `auto` is a fourth intent value).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierRead {
    /// `None` only when the file is invalid; missing resolves to the safe default (`auto`).
    pub value: Option<Intent>,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for TierRead {
    fn default() -> Self {
        Self {
            value: Some(Intent::Auto),
            source: PolicySource::Missing,
            error: None,
        }
    }
}

impl TierRead {
    /// The intent the governor will actually use. An invalid file falls back to the
    /// conservative fixed `balanced` (never an automatic upgrade from a corrupt file).
    #[must_use]
    pub fn effective(&self) -> Intent {
        self.value.unwrap_or(Intent::Manual(Spp::Balanced))
    }

    #[must_use]
    pub fn name(&self) -> Option<&'static str> {
        self.value.map(Intent::name)
    }
}

/// The published fan source with its provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FanSourceRead {
    /// One of `continuous|manual|released|ec`; `None` when missing/invalid.
    pub value: Option<String>,
    /// TASKS r141 S3: the duty the governor held when it wrote the record. `None` for a file
    /// written before this key existed (additive: an old file still classifies).
    pub duty: Option<u8>,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for FanSourceRead {
    fn default() -> Self {
        Self {
            value: None,
            duty: None,
            source: PolicySource::Missing,
            error: None,
        }
    }
}

/// The published fan gate with its provenance (TASKS r164 S4).
///
/// All three values are additive: an old `fan-gate` file (or one written by a reader that
/// understands only a subset of the keys) simply reports `None` for the missing halves. A
/// missing/stale/foreign-boot record reports `Missing` and no values, exactly like the fan
/// source, so a stopped governor never claims a decision it is not making.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FanGateRead {
    pub gate: Option<String>,
    pub target_c: Option<i32>,
    pub duty: Option<u8>,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for FanGateRead {
    fn default() -> Self {
        Self {
            gate: None,
            target_c: None,
            duty: None,
            source: PolicySource::Missing,
            error: None,
        }
    }
}

/// The die-envelope vote coverage record (TASKS r237 S1).
///
/// All three counters are additive and `None` on a record that predates them, so a reader must
/// degrade to "not measured" rather than to "0 judged".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DieVoteRead {
    pub eligible: Option<u64>,
    pub skipped: Option<u64>,
    pub judged: Option<u64>,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for DieVoteRead {
    fn default() -> Self {
        Self {
            eligible: None,
            skipped: None,
            judged: None,
            source: PolicySource::Missing,
            error: None,
        }
    }
}

/// Interpret a die-vote read: same freshness rules as the fan source (boot id + BOOTTIME).
#[must_use]
pub fn classify_die_vote_read(
    read: PolicyRead,
    current_boot_id: Option<&str>,
    now: Option<u64>,
    max_age: Option<u64>,
) -> DieVoteRead {
    match read {
        PolicyRead::Missing => DieVoteRead::default(),
        PolicyRead::Invalid(reason) => DieVoteRead {
            source: PolicySource::Invalid,
            error: Some(format!("die vote file invalid: {reason}")),
            ..DieVoteRead::default()
        },
        PolicyRead::Value(text) => {
            let mut eligible = None;
            let mut skipped = None;
            let mut judged = None;
            let mut boottime: Option<Result<u64, ()>> = None;
            let mut boot_id = None;
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("eligible=") {
                    eligible = value.trim().parse::<u64>().ok();
                } else if let Some(value) = line.strip_prefix("skipped=") {
                    skipped = value.trim().parse::<u64>().ok();
                } else if let Some(value) = line.strip_prefix("judged=") {
                    judged = value.trim().parse::<u64>().ok();
                } else if let Some(value) = line.strip_prefix("boottime=") {
                    boottime = Some(value.trim().parse::<u64>().map_err(|_| ()));
                } else if let Some(value) = line.strip_prefix("boot_id=") {
                    let value = value.trim();
                    boot_id = (!value.is_empty()).then(|| value.to_owned());
                }
            }
            let invalid = |reason: &str| DieVoteRead {
                source: PolicySource::Invalid,
                error: Some(format!("die vote file invalid: {reason}")),
                ..DieVoteRead::default()
            };
            let Some(Ok(boottime)) = boottime else {
                return invalid("missing/invalid boottime");
            };
            let Some(file_boot) = boot_id else {
                return invalid("missing boot_id");
            };
            if current_boot_id.is_some_and(|boot| boot != file_boot) {
                return invalid("record is from an earlier boot");
            }
            if let (Some(now), Some(max_age)) = (now, max_age)
                && now.saturating_sub(boottime) > max_age
            {
                return invalid("record is stale");
            }
            DieVoteRead {
                eligible,
                skipped,
                judged,
                source: PolicySource::File,
                error: None,
            }
        }
    }
}

/// Interpret a fan-gate read. The freshness rules are deliberately the fan source's:
/// `boottime` present and not in the future, `boot_id` from this boot, age <= `max_age`.
#[must_use]
pub fn classify_fan_gate_read(
    read: PolicyRead,
    current_boot_id: Option<&str>,
    now: Option<u64>,
    max_age: Option<u64>,
) -> FanGateRead {
    match read {
        PolicyRead::Missing => FanGateRead::default(),
        PolicyRead::Invalid(reason) => FanGateRead {
            source: PolicySource::Invalid,
            error: Some(format!("fan gate file invalid: {reason}")),
            ..FanGateRead::default()
        },
        PolicyRead::Value(text) => {
            let mut gate = None;
            let mut target_c = None;
            let mut duty = None;
            let mut boottime: Option<Result<u64, ()>> = None;
            let mut boot_id = None;
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("gate=") {
                    gate = Some(value.trim().to_owned());
                } else if let Some(value) = line.strip_prefix("target_c=") {
                    target_c = value.trim().parse::<i32>().ok();
                } else if let Some(value) = line.strip_prefix("boottime=") {
                    boottime = Some(value.trim().parse::<u64>().map_err(|_| ()));
                } else if let Some(value) = line.strip_prefix("boot_id=") {
                    let value = value.trim();
                    boot_id = (!value.is_empty()).then(|| value.to_owned());
                } else if let Some(value) = line.strip_prefix("duty=") {
                    duty = value.trim().parse::<u8>().ok().filter(|duty| *duty <= 100);
                }
            }
            let invalid = |reason: &str| FanGateRead {
                source: PolicySource::Invalid,
                error: Some(format!("fan gate file invalid: {reason}")),
                ..FanGateRead::default()
            };
            let Some(gate) = gate else {
                return invalid("missing gate");
            };
            if gate != "idle" && gate != "load" {
                return invalid(&format!("unknown gate {gate:?}"));
            }
            let Some(boottime) = boottime else {
                return invalid("no boottime");
            };
            let Ok(boottime) = boottime else {
                return invalid("bad boottime");
            };
            if boot_id.is_none() {
                return invalid("no boot_id");
            }
            if now.is_some_and(|now| boottime > now.saturating_add(2))
                || boot_id
                    .as_deref()
                    .zip(current_boot_id)
                    .is_some_and(|(stamp, current)| stamp != current)
                || now
                    .zip(max_age)
                    .is_some_and(|(now, max_age)| now.saturating_sub(boottime) > max_age)
            {
                return FanGateRead::default();
            }
            FanGateRead {
                gate: Some(gate),
                target_c,
                duty,
                source: PolicySource::File,
                error: None,
            }
        }
    }
}

/// Interpret a control-mode read.
#[must_use]
pub fn classify_control(read: PolicyRead) -> ControlRead {
    match read {
        PolicyRead::Missing => ControlRead {
            value: Some(ControlMode::System),
            source: PolicySource::Missing,
            error: None,
        },
        PolicyRead::Invalid(reason) => ControlRead {
            value: None,
            source: PolicySource::Invalid,
            error: Some(format!("mode file invalid: {reason}")),
        },
        PolicyRead::Value(raw) => match ControlMode::parse(&raw) {
            Some(mode) => ControlRead {
                value: Some(mode),
                source: PolicySource::File,
                error: None,
            },
            None => ControlRead {
                value: None,
                source: PolicySource::Invalid,
                error: Some(format!("mode file invalid: {raw:?}")),
            },
        },
    }
}

/// Interpret a tier read.
#[must_use]
pub fn classify_tier(read: PolicyRead) -> TierRead {
    match read {
        PolicyRead::Missing => TierRead {
            // Round 33 S3: the new default is `auto`; the policy layer then picks a tier from
            // the AC load (on battery it is still forced to power-saver).
            value: Some(Intent::Auto),
            source: PolicySource::Missing,
            error: None,
        },
        PolicyRead::Invalid(reason) => TierRead {
            value: None,
            source: PolicySource::Invalid,
            error: Some(format!("intent file invalid: {reason}")),
        },
        PolicyRead::Value(raw) => match Intent::parse(&raw) {
            Ok(intent) => TierRead {
                value: Some(intent),
                source: PolicySource::File,
                error: None,
            },
            Err(reason) => TierRead {
                value: None,
                source: PolicySource::Invalid,
                error: Some(format!("intent file invalid: {reason}")),
            },
        },
    }
}

/// How long a published fan source may go without a refresh before it is `unknown`
/// (TASKS S9). The governor rewrites it at least every [`FAN_SOURCE_REFRESH_S`] seconds, so a
/// file older than this can only mean the writer is gone.
pub const FAN_SOURCE_MAX_AGE_S: u64 = 180;

/// The auto controller's published choice (round 33 S3): the tier it selected from the AC
/// load, with the measured power and the reason. `sv-epp` and the CLI read this (via
/// `sv policy`) so the OS lever follows the tier the governor actually applied.
pub const AUTO_TIER_FILE: &str = "/run/sv-sentinel/auto-tier";
/// How old the published auto choice may be before a reader treats it as `unknown` (the
/// governor refreshes it every tick while the intent is `auto`).
pub const AUTO_TIER_MAX_AGE_S: u64 = 180;

/// The published auto choice, with provenance (round 33 S3).
#[derive(Clone, Debug, PartialEq)]
pub struct AutoTierRead {
    /// The AC tier the governor picked; `None` = no usable record (fall back to balanced).
    pub tier: Option<Spp>,
    /// The package power the decision used, when recorded (display/PL).
    pub load: Option<f64>,
    /// The CPU busy % the decision used (TASKS r151; display only since r154). `None` = old writer.
    pub busy: Option<u8>,
    /// TASKS r154: `<busy_cores>/<ncpu>` (e.g. `8/8`). `None` = an old writer.
    pub cores: Option<String>,
    /// Why (`idle`/`load`/`hold`/`battery`/`manual`), when recorded.
    pub reason: Option<String>,
    pub source: PolicySource,
    pub error: Option<String>,
    /// TASKS r43 T3: the scheduler's clocks (BOOTTIME seconds), additive keys in the same
    /// record. `None` = the writer predates them (or the record is unusable), never a guess.
    pub since: Option<u64>,
    pub entry_since: Option<u64>,
    pub exit_since: Option<u64>,
    /// How old the published RECORD is at read time (`now - boottime`). Distinct from `since`
    /// (when the tier began): the file is re-written every 60 s, so its age is what "记录（N s
    /// 前）" must mean.
    pub age: Option<u64>,
}

/// Parse and validate the governor's auto-tier file.
///
/// A record from another boot or older than `max_age` is `Invalid` (not a guess): the reader
/// then falls back to the safe fixed `balanced`, exactly like a missing file.
#[must_use]
pub fn classify_auto_tier(
    read: PolicyRead,
    boot: Option<&str>,
    now: Option<u64>,
    max_age: Option<u64>,
) -> AutoTierRead {
    let invalid = |reason: String| AutoTierRead {
        tier: None,
        load: None,
        busy: None,
        cores: None,
        reason: None,
        source: PolicySource::Invalid,
        error: Some(format!("auto-tier file invalid: {reason}")),
        since: None,
        entry_since: None,
        exit_since: None,
        age: None,
    };
    match read {
        PolicyRead::Missing => AutoTierRead {
            tier: None,
            load: None,
            busy: None,
            cores: None,
            reason: None,
            source: PolicySource::Missing,
            error: None,
            since: None,
            entry_since: None,
            exit_since: None,
            age: None,
        },
        PolicyRead::Invalid(reason) => invalid(reason),
        PolicyRead::Value(text) => {
            let (mut tier, mut load, mut busy, mut cores, mut reason, mut boot_id, mut boottime) =
                (None, None, None, None, None, None, None);
            let (mut since, mut entry_since, mut exit_since) = (None, None, None);
            for line in text.lines() {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                match key.trim() {
                    "tier" => tier = Spp::parse(value).ok(),
                    "load" => load = value.trim().parse::<f64>().ok(),
                    // TASKS r151 S1: additive; an old file has no busy and reads as `None`.
                    "busy" => busy = value.trim().parse::<u8>().ok(),
                    // TASKS r154: additive `cores=8/8`; an old file has no key.
                    "cores" => cores = Some(value.trim().to_owned()).filter(|v| !v.is_empty()),
                    "reason" => reason = Some(value.trim().to_owned()),
                    "boot_id" => boot_id = Some(value.trim().to_owned()),
                    "boottime" => boottime = value.trim().parse::<u64>().ok(),
                    // TASKS r43 T3: a missing/empty key is `None` (an old writer), never 0.
                    "since" => since = value.trim().parse::<u64>().ok(),
                    "entry_since" => entry_since = value.trim().parse::<u64>().ok(),
                    "exit_since" => exit_since = value.trim().parse::<u64>().ok(),
                    _ => {}
                }
            }
            let Some(tier) = tier else {
                return invalid("missing or unknown tier".to_owned());
            };
            // TASKS r66 T76: a "current" record needs BOTH boot keys. The old code only
            // checked them `if let (Some, Some)`, so a truncated/hand-edited file carrying
            // just `tier=performance` was accepted as today's pick -- and then drove the tray
            // and `sv-epp`. Same rules as `classify_fan_source_read`: no key = invalid, an
            // empty `boot_id` counts as absent.
            let Some(boot_id) = boot_id.filter(|id| !id.is_empty()) else {
                return invalid("no boot_id".to_owned());
            };
            let Some(boottime) = boottime else {
                return invalid("no boottime".to_owned());
            };
            if let Some(now) = now {
                // A stamp in the future cannot be from this boot: reject it rather than let
                // `now - then` saturate to 0 and look perfectly fresh.
                if boottime > now.saturating_add(2) {
                    return invalid(format!("boottime {boottime} is in the future (now {now})"));
                }
            }
            if let Some(want) = boot
                && want != boot_id
            {
                return invalid("different boot".to_owned());
            }
            if let (Some(now), Some(max_age)) = (now, max_age)
                && now.saturating_sub(boottime) > max_age
            {
                return invalid(format!("stale ({}s old)", now.saturating_sub(boottime)));
            }
            AutoTierRead {
                tier: Some(tier),
                load,
                busy,
                cores,
                reason,
                source: PolicySource::File,
                error: None,
                since,
                entry_since,
                exit_since,
                age: now.map(|now| now.saturating_sub(boottime)),
            }
        }
    }
}

/// How often the governor re-writes the fan source even when its value has not changed
/// (TASKS S9). Must be well under [`FAN_SOURCE_MAX_AGE_S`], or a live governor would be
/// classified as dead between refreshes.
pub const FAN_SOURCE_REFRESH_S: u64 = 60;

/// Interpret the governor's published fan source.
///
/// Every stamp is checked (TASKS S9/S13), because a stale file reads exactly like a live one:
///
/// * `boottime` (CLOCK_BOOTTIME) must be present and not in the future;
/// * `boot_id` must be present and, when the caller knows it, from THIS boot;
/// * `max_age` bounds how old the stamp may be, so `systemctl stop sv` stops claiming the
///   closed loop is running.
///
/// A file that fails one of these is `Missing` (the writer is not alive); one that is
/// malformed is `Invalid`. Neither is ever reported as a live source.
#[must_use]
pub fn classify_fan_source_read(
    read: PolicyRead,
    current_boot_id: Option<&str>,
    now: Option<u64>,
    max_age: Option<u64>,
) -> FanSourceRead {
    match read {
        PolicyRead::Missing => FanSourceRead {
            value: None,
            duty: None,
            source: PolicySource::Missing,
            error: None,
        },
        PolicyRead::Invalid(reason) => FanSourceRead {
            value: None,
            duty: None,
            source: PolicySource::Invalid,
            error: Some(format!("fan source file invalid: {reason}")),
        },
        PolicyRead::Value(text) => {
            let mut source = None;
            let mut boottime: Option<Result<u64, ()>> = None;
            let mut boot_id = None;
            let mut duty = None;
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("source=") {
                    source = Some(value.trim().to_owned());
                } else if let Some(value) = line.strip_prefix("boottime=") {
                    boottime = Some(value.trim().parse::<u64>().map_err(|_| ()));
                } else if let Some(value) = line.strip_prefix("boot_id=") {
                    let value = value.trim();
                    boot_id = (!value.is_empty()).then(|| value.to_owned());
                } else if let Some(value) = line.strip_prefix("duty=") {
                    duty = value.trim().parse::<u8>().ok().filter(|duty| *duty <= 100);
                }
            }
            let Some(source) = source else {
                return FanSourceRead {
                    value: None,
                    duty: None,
                    source: PolicySource::Invalid,
                    error: Some("fan source file invalid: missing source".to_owned()),
                };
            };
            if FanSource::parse(&source).is_none() {
                return FanSourceRead {
                    value: None,
                    duty: None,
                    source: PolicySource::Invalid,
                    error: Some(format!(
                        "fan source file invalid: unknown source {source:?}"
                    )),
                };
            }
            let Some(boottime) = boottime else {
                return FanSourceRead {
                    value: None,
                    duty: None,
                    source: PolicySource::Invalid,
                    error: Some("fan source file invalid: no boottime".to_owned()),
                };
            };
            let Ok(boottime) = boottime else {
                return FanSourceRead {
                    value: None,
                    duty: None,
                    source: PolicySource::Invalid,
                    error: Some("fan source file invalid: bad boottime".to_owned()),
                };
            };
            if boot_id.is_none() {
                return FanSourceRead {
                    value: None,
                    duty: None,
                    source: PolicySource::Invalid,
                    error: Some("fan source file invalid: no boot_id".to_owned()),
                };
            }
            if let Some(now) = now
                && boottime > now.saturating_add(2)
            {
                return FanSourceRead {
                    value: None,
                    duty: None,
                    source: PolicySource::Missing,
                    error: None,
                };
            }
            if let (Some(stamp), Some(current)) = (boot_id.as_deref(), current_boot_id)
                && stamp != current
            {
                return FanSourceRead {
                    value: None,
                    duty: None,
                    source: PolicySource::Missing,
                    error: None,
                };
            }
            if let (Some(now), Some(max_age)) = (now, max_age)
                && now.saturating_sub(boottime) > max_age
            {
                return FanSourceRead {
                    value: None,
                    duty: None,
                    source: PolicySource::Missing,
                    error: None,
                };
            }
            FanSourceRead {
                value: Some(source),
                duty,
                source: PolicySource::File,
                error: None,
            }
        }
    }
}

/// How long the sentinel waits before calling the governor stale, in seconds (TASKS C5).
///
/// One number, printed by `sv policy`, so the sentinel's hardcoded default cannot drift from
/// the governor's own heartbeat.
pub const HEARTBEAT_STALE_S: u64 = 150;

/// The sentinel's post-resume grace window, in seconds (TASKS C5). Must stay below
/// [`HEARTBEAT_STALE_S`].
pub const GRACE_S: u64 = 90;

/// The tier's OS lever (EPP + turbo) for one control mode / tier / power state (TASKS C1).
///
/// This was three case statements in `sv-epp.sh`; moving it here is what lets the shell stop
/// reading the policy files itself. `system` hands EPP back to PPD once (the neutral value),
/// and the battery rule overrides the tier: a performance tier must not run flat out against
/// a 10 W battery cap.
#[must_use]
/// The user's turbo override (TASKS r98 T135): `auto` follows the tier, `on`/`off` pin
/// `no_turbo`. The policy file is `/var/lib/sv/turbo`; missing reads as `auto`, an invalid
/// file as `off` (TASKS r114 T169).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Turbo {
    #[default]
    Auto,
    On,
    Off,
}

impl Turbo {
    /// The file/display word (`auto|on|off`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Turbo::Auto => "auto",
            Turbo::On => "on",
            Turbo::Off => "off",
        }
    }

    /// Parse the policy file; `None` for anything that is not exactly `auto|on|off`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "auto" => Some(Turbo::Auto),
            "on" => Some(Turbo::On),
            "off" => Some(Turbo::Off),
            _ => None,
        }
    }
}

/// The user's turbo override with its provenance (TASKS r114 T169).
///
/// `value` is the EFFECTIVE turbo policy: an invalid file is `Off`, never a silent `auto`.
/// The safe direction is "do not boost"; the error stays visible next to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurboRead {
    pub value: Turbo,
    pub source: PolicySource,
    pub error: Option<String>,
}

impl Default for TurboRead {
    fn default() -> Self {
        Self {
            value: Turbo::Auto,
            source: PolicySource::Missing,
            error: None,
        }
    }
}

/// Interpret a turbo-policy read. A missing file is the normal `auto`; anything unreadable or
/// unparsable falls back to `off` (the cooler direction) and carries the reason.
#[must_use]
pub fn classify_turbo(read: PolicyRead) -> TurboRead {
    match read {
        PolicyRead::Missing => TurboRead::default(),
        PolicyRead::Invalid(reason) => TurboRead {
            value: Turbo::Off,
            source: PolicySource::Invalid,
            error: Some(format!("turbo file invalid: {reason}")),
        },
        PolicyRead::Value(raw) => match Turbo::parse(&raw) {
            Some(value) => TurboRead {
                value,
                source: PolicySource::File,
                error: None,
            },
            None => TurboRead {
                value: Turbo::Off,
                source: PolicySource::Invalid,
                error: Some(format!("turbo file invalid: {raw:?}")),
            },
        },
    }
}

/// The OS lever `(no_turbo, epp)` for the control mode, tier, power state and turbo policy.
///
/// TASKS r98 T135: a turbo override applies ONLY when sv owns the lever on AC. `mode=system`
/// hand-back and the battery safe direction ignore it: those two paths must stay predictable.
#[must_use]
pub fn epp_for(control: ControlMode, intent: Spp, on_ac: bool, turbo: Turbo) -> (u8, &'static str) {
    epp_for_tier_choice(control, intent, on_ac, turbo, false)
}

/// r186 S1: the same EPP rule with the auto/manual tier distinction. Only a manual tier
/// under `sv` may keep a requested turbo `on` on battery; EPP stays `"power"` there.
fn epp_for_tier_choice(
    control: ControlMode,
    tier: Spp,
    on_ac: bool,
    turbo: Turbo,
    manual_tier: bool,
) -> (u8, &'static str) {
    match control {
        // TASKS r105 T147 (owner's B): handing the lever back does not mean pinning turbo
        // off on AC. The firmware/PPD/CPU decide boost, with our PL/temperature/fan limits
        // around them; on battery the safe direction stays off.
        ControlMode::System => {
            // TASKS r110 T156: in firmware mode sv still owns ONLY the turbo bit. `off` pins
            // 1; auto/on allow it on AC; battery/unknown always 1. EPP stays handed back.
            let no_turbo = match turbo {
                Turbo::Off => 1,
                Turbo::On | Turbo::Auto if on_ac => 0,
                Turbo::On | Turbo::Auto => 1,
            };
            (no_turbo, "balance_performance")
        }
        ControlMode::Sv if !on_ac => {
            let no_turbo = if manual_tier && turbo == Turbo::On {
                0
            } else {
                1
            };
            (no_turbo, "power")
        }
        ControlMode::Sv => {
            let epp = match tier {
                Spp::Performance => "performance",
                Spp::PowerSaver => "power",
                Spp::Balanced => "balance_performance",
            };
            let no_turbo = match turbo {
                Turbo::On => 0,
                Turbo::Off => 1,
                // TASKS r150 S1 (owner, 2026-11-20): the tier's own default unlocks turbo on
                // AC for balanced AND performance; only power-saver keeps it off. Measured
                // on this CF-SV1: balance_performance + no_turbo=0 boosts single-thread
                // ~4.4 GHz vs 2.6 GHz with `off` (evidence r150-balanced-turbo).
                Turbo::Auto => u8::from(tier == Spp::PowerSaver),
            };
            (no_turbo, epp)
        }
    }
}

/// Resolve the turbo choice that is actually in force to the on/off a manual tier can store.
/// `Auto` is only an auto-tier state: the effective tier decides it through [`epp_for`]
/// (r150: AC balanced/performance open turbo, power-saver and battery close it).
fn resolve_turbo_onoff(control: ControlMode, tier: Spp, on_ac: bool, effective: Turbo) -> Turbo {
    match effective {
        Turbo::On | Turbo::Off => effective,
        Turbo::Auto => {
            let (no_turbo, _) = epp_for(control, tier, on_ac, Turbo::Auto);
            if no_turbo == 0 { Turbo::On } else { Turbo::Off }
        }
    }
}

/// r184 S1: the turbo value to persist when the user changes tier. `None` means "do not
/// write" (auto→auto, manual→manual): only a boundary crossing touches the turbo file,
/// and only once per click -- never on a governor tick.
pub fn turbo_for_tier_change(old: Intent, new: Intent, snapshot: &PolicySnapshot) -> Option<Turbo> {
    match (old, new) {
        (Intent::Auto, Intent::Manual(_)) => Some(snapshot.effective_turbo_onoff()),
        (Intent::Manual(_), Intent::Auto) => Some(Turbo::Auto),
        _ => None,
    }
}

/// The on/off resolution for callers that have a raw policy snapshot (tray/menu).
pub fn effective_turbo_onoff(
    control: ControlMode,
    intent: Intent,
    effective_tier: Spp,
    on_ac: bool,
    turbo: Turbo,
    turbo_source: PolicySource,
) -> Turbo {
    let effective = if turbo_source == PolicySource::Invalid {
        Turbo::Off
    } else if control == ControlMode::Sv && intent == Intent::Auto {
        Turbo::Auto
    } else {
        turbo
    };
    resolve_turbo_onoff(control, effective_tier, on_ac, effective)
}

/// TASKS r143 S1 / r144 S1: the ONE expected-lever algorithm.
///
/// `PolicySnapshot::lever()` and the governor's per-tick check both call this; r143 had a
/// second copy in `engine::lever_step` that used the RAW turbo file, so at the time
/// (`turbo=on` residue + `intent=auto` + `balanced`) the governor published `no_turbo=0`
/// while `sv policy` said 1 -- turbo was opened by accident. (r150 changed the expected
/// value for that shape to 0; the ONE-algorithm rule is what this test protects.)
///
/// `tier` is the effective tier, `on_ac` already has the battery fail-safe applied.
#[must_use]
pub fn desired_lever(
    control: ControlMode,
    control_source: PolicySource,
    intent: Intent,
    tier: Spp,
    on_ac: bool,
    turbo: Turbo,
    turbo_source: PolicySource,
) -> (u8, &'static str) {
    // TASKS r108 T150: an invalid/empty mode file is an ERROR, not a hand-back.
    if control_source == PolicySource::Invalid {
        return (1, "balance_performance");
    }
    // TASKS r105 T145: on the auto tier sv owns turbo (the effective tier decides); a manual
    // on/off is preserved in the file but ignored. TASKS r114 T169: an INVALID file is not a
    // request -- forced off, even on the auto tier.
    let turbo = if turbo_source == PolicySource::Invalid {
        Turbo::Off
    } else if control == ControlMode::Sv && intent == Intent::Auto {
        Turbo::Auto
    } else {
        turbo
    };
    // r186 S1: the ONLY extra freedom is a manual-tier turbo pin on battery; EPP unchanged.
    let manual_tier = intent != Intent::Auto;
    epp_for_tier_choice(control, tier, on_ac, turbo, manual_tier)
}

/// TASKS r143 S1: what the OS lever should be, and whether the machine disagrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeverCheck {
    pub desired_no_turbo: u8,
    pub desired_epp: &'static str,
    /// `Some("no_turbo")` / `Some("epp")` when the actual machine disagrees (or is unknown).
    pub dirty: Option<&'static str>,
}

/// TASKS r143 S1: compare a desired lever with the machine. `desired.0` must already be the
/// guarded value the lever publishes. `mode=system` compares `no_turbo` only.
#[must_use]
pub fn lever_check(
    control: ControlMode,
    desired: (u8, &'static str),
    actual_no_turbo: Option<u8>,
    actual_epp: Option<&str>,
) -> LeverCheck {
    let (no_turbo, epp) = desired;
    let dirty = if actual_no_turbo != Some(no_turbo) {
        Some("no_turbo")
    } else if control == ControlMode::Sv && actual_epp.is_none_or(|actual| actual != epp) {
        Some("epp")
    } else {
        None
    };
    LeverCheck {
        desired_no_turbo: no_turbo,
        desired_epp: epp,
        dirty,
    }
}

/// The manual-fan marker's state, flattened for the snapshot vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManualFanState {
    Inactive,
    Active,
    Invalid,
}

impl ManualFanState {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Active => "active",
            Self::Invalid => "invalid",
        }
    }

    #[must_use]
    pub fn from_manual(read: &ManualFan) -> Self {
        match read {
            ManualFan::Active(_) => Self::Active,
            ManualFan::Inactive => Self::Inactive,
            ManualFan::Invalid(_) => Self::Invalid,
        }
    }
}

/// Everything the policy files say, in ONE read-only snapshot (TASKS C1).
///
/// Every consumer that used to parse `/var/lib/sv/{mode,tier}`, `/run/sv-sentinel/fan-source`
/// and the AC node itself now goes through `sv policy`, which builds this. The values are the
/// EFFECTIVE ones (invalid → the safe fallback), so a shell script never decides a fallback.
#[derive(Clone, Debug, PartialEq)]
pub struct PolicySnapshot {
    pub control: ControlMode,
    pub control_source: PolicySource,
    pub control_error: Option<String>,
    pub intent: Intent,
    pub intent_source: PolicySource,
    pub intent_error: Option<String>,
    /// The tier whose OS lever is actually in force (on battery: `power-saver`). For `auto`
    /// this is the tier the governor picked from the load (see `auto_load`/`auto_reason`).
    pub effective_tier: Spp,
    /// The package power the auto controller last used, when the intent is `auto`.
    pub auto_load: Option<f64>,
    /// The CPU busy % the auto controller used (TASKS r151; display since r154).
    pub auto_busy: Option<u8>,
    /// TASKS r154: `busy_cores/ncpu` (e.g. `8/8`); `None` = old record.
    pub auto_cores: Option<String>,
    /// Why the auto controller is on `effective_tier` (`idle`/`load`/`hold`/...).
    pub auto_reason: Option<String>,
    /// TASKS r43 T3: the auto record's provenance (`file`/`missing`/`invalid`) and reason, so
    /// the tray can say "记录过期" instead of showing a stale tier as current.
    pub auto_source: PolicySource,
    pub auto_error: Option<String>,
    /// The scheduler's clocks (BOOTTIME seconds) and the elapsed seconds at READ time.
    /// `None` = unknown (an old writer, or a record that cannot be trusted).
    pub auto_since: Option<u64>,
    pub auto_entry_since: Option<u64>,
    pub auto_exit_since: Option<u64>,
    pub auto_since_elapsed: Option<u64>,
    pub auto_entry_elapsed: Option<u64>,
    pub auto_exit_elapsed: Option<u64>,
    /// How old the auto record itself is (its `boottime`), not how long the tier has held.
    pub auto_age: Option<u64>,
    pub manual_fan: ManualFanState,
    pub fan_source: Option<FanSource>,
    /// TASKS r141 S3: the duty the governor held when it wrote `fan-source` (additive;
    /// `None` for an old file, so a reader must degrade, not guess).
    pub fan_source_duty: Option<u8>,
    pub fan_source_source: PolicySource,
    pub fan_source_error: Option<String>,
    /// TASKS r164 S4: the idle/load gate, the target and the duty from `/run/sv-sentinel/fan-gate`.
    /// All additive: `None` when the record is missing/stale/old (a reader must degrade).
    pub fan_gate: Option<String>,
    pub fan_gate_target_c: Option<i32>,
    pub fan_gate_duty: Option<u8>,
    pub fan_gate_source: PolicySource,
    pub fan_gate_error: Option<String>,
    /// TASKS r237 S1: the die-vote coverage record (eligible/skipped/judged), raw so the
    /// CLI can add it to `sv status --json` without inventing values.
    pub die_vote: DieVoteRead,

    /// `None` = unknown. TASKS r66 T73: the CONTROL path treats unknown as battery (10 W,
    /// power-saver, no vendor 0xFF) and the lever falls to the battery one; the field itself
    /// stays `None` so the display never claims the machine is on battery.
    pub on_ac: Option<bool>,
    /// The applier's own read-back (round 26 S7, extended round 27 S2). `None` = never
    /// written; `Error` = it ran and the nodes did not take the value.
    pub epp_applied: Option<EppApplied>,
    /// What `no_turbo` actually read after the write, when the applier recorded it.
    pub epp_actual_no_turbo: Option<String>,
    /// The EPP consensus actually read (`mixed`/`missing` are possible).
    pub epp_actual_epp: Option<String>,
    /// TASKS r98 T135: the user's turbo override (`/var/lib/sv/turbo`); **missing = `auto`,
    /// invalid = `off` + `turbo_error`** (TASKS r114 T169). It is ignored by `mode=system` and
    /// on battery (the lever function decides).
    pub turbo: Turbo,
    /// Provenance of `turbo` (`file`/`missing`/`invalid`).
    pub turbo_source: PolicySource,
    /// Why the turbo file could not be used, when `turbo_source` is `invalid`.
    pub turbo_error: Option<String>,
    /// TASKS r109 T151: the published turbo guard (allow/deny/stale/missing).
    pub turbo_guard: crate::TurboGuard,
    /// Its reason (`ok`, `battery`, `skin 44C >= 43C`, `stale`, ...).
    pub turbo_guard_reason: String,
    pub socket: PathBuf,
}

/// The applier's read-back file (round 26 S7); written by `scripts/sv-epp.sh`.
pub const EPP_APPLIED_FILE: &str = "/run/sv-sentinel/epp-applied";

/// The applier's read-back status (round 27 S2). `Delegated` is `system` mode: EPP was handed
/// back to PPD, so the actual value may legitimately differ from the neutral one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EppApplied {
    Ok,
    Delegated,
    Error,
}

impl EppApplied {
    /// The KV/JSON word (`ok|delegated|error`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Delegated => "delegated",
            Self::Error => "error",
        }
    }
}

/// Parse `/run/sv-sentinel/epp-applied` into `(status, no_turbo, epp)`.
///
/// Missing/unknown keys stay `None`: this is evidence, never a guess. An old file with only
/// `applied=ok|error` parses exactly as before.
#[must_use]
pub fn parse_epp_applied(text: &str) -> (Option<EppApplied>, Option<String>, Option<String>) {
    let (mut status, mut no_turbo, mut epp) = (None, None, None);
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "applied" => {
                status = match value.trim() {
                    "ok" => Some(EppApplied::Ok),
                    "delegated" => Some(EppApplied::Delegated),
                    "error" => Some(EppApplied::Error),
                    _ => None,
                }
            }
            "no_turbo" => no_turbo = Some(value.trim().to_owned()),
            "epp" => epp = Some(value.trim().to_owned()),
            _ => {}
        }
    }
    (status, no_turbo, epp)
}

impl PolicySnapshot {
    /// The tier half as the older three-state view, for the renderers that predate the
    /// snapshot (they are gradually moving; the READ is already single-source).
    #[must_use]
    pub fn tier_read(&self) -> TierRead {
        TierRead {
            // An invalid file has no value in the classifier's vocabulary; the snapshot
            // stores the effective fallback, so the invalid state must be reconstructed.
            value: (self.intent_source != PolicySource::Invalid).then_some(self.intent),
            source: self.intent_source,
            error: self.intent_error.clone(),
        }
    }

    /// The control-mode half, same reason.
    #[must_use]
    pub fn control_read(&self) -> ControlRead {
        ControlRead {
            value: (self.control_source != PolicySource::Invalid).then_some(self.control),
            source: self.control_source,
            error: self.control_error.clone(),
        }
    }

    /// The fan-source half, same reason.
    #[must_use]
    pub fn fan_source_read(&self) -> FanSourceRead {
        FanSourceRead {
            value: self.fan_source.map(|source| source.as_str().to_owned()),
            duty: self.fan_source_duty,
            source: self.fan_source_source,
            error: self.fan_source_error.clone(),
        }
    }

    /// TASKS r237 S1: the die-vote coverage record for the additive status fields.
    #[must_use]
    pub fn die_vote_read(&self) -> DieVoteRead {
        self.die_vote.clone()
    }

    /// The fan-gate half, TASKS r164 S4.
    #[must_use]
    pub fn fan_gate_read(&self) -> FanGateRead {
        FanGateRead {
            gate: self.fan_gate.clone(),
            target_c: self.fan_gate_target_c,
            duty: self.fan_gate_duty,
            source: self.fan_gate_source,
            error: self.fan_gate_error.clone(),
        }
    }

    /// The turbo policy that is actually in force (TASKS r114 T169).
    ///
    /// An invalid file is forced `off`; on the `sv` + `auto` tier sv manages turbo itself, so
    /// a manual pin is preserved in the file but not in force until tiers 2-4.
    pub fn effective_turbo(&self) -> Turbo {
        if self.turbo_source == PolicySource::Invalid {
            Turbo::Off
        } else if self.control == ControlMode::Sv && self.intent == Intent::Auto {
            Turbo::Auto
        } else {
            self.turbo
        }
    }

    /// The `auto` choice resolved to the on/off a manual tier can persist (r184 S1).
    /// Uses the effective tier and AC state, never the turbo guard (which is in-memory only).
    pub fn effective_turbo_onoff(&self) -> Turbo {
        effective_turbo_onoff(
            self.control,
            self.intent,
            self.effective_tier,
            self.on_ac.unwrap_or(false),
            self.turbo,
            self.turbo_source,
        )
    }

    /// The OS lever this snapshot implies: `(no_turbo, epp)`.
    #[must_use]
    pub fn lever(&self) -> (u8, &'static str) {
        // TASKS r144 S1: ONE algorithm, shared with the governor's per-tick check.
        desired_lever(
            self.control,
            self.control_source,
            self.intent,
            self.effective_tier,
            self.on_ac.unwrap_or(false),
            self.turbo,
            self.turbo_source,
        )
    }

    /// TASKS r109 T151: the lever with the guard applied. A requested `no_turbo=0` becomes 1
    /// unless the guard is fresh and allows turbo; a lever already 1 stays 1.
    #[must_use]
    pub fn no_turbo_guarded(&self) -> u8 {
        let (no_turbo, _) = self.lever();
        if no_turbo == 0 && !self.turbo_guard.is_allow() {
            1
        } else {
            no_turbo
        }
    }

    /// One `key=value` line per field, for the shell (TASKS C1).
    ///
    /// Values never contain a newline (an error is collapsed to one line first), so
    /// `while IFS='=' read -r k v` is enough -- no `eval`, no quoting rules.
    #[must_use]
    pub fn kv_lines(&self) -> Vec<(String, String)> {
        let oneline = |value: &Option<String>| {
            value
                .as_deref()
                .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default()
        };
        let (no_turbo, epp) = self.lever();
        vec![
            ("control".to_owned(), self.control.name().to_owned()),
            (
                "control_source".to_owned(),
                self.control_source.as_str().to_owned(),
            ),
            ("control_error".to_owned(), oneline(&self.control_error)),
            ("intent".to_owned(), self.intent.name().to_owned()),
            (
                "intent_source".to_owned(),
                self.intent_source.as_str().to_owned(),
            ),
            ("intent_error".to_owned(), oneline(&self.intent_error)),
            (
                "effective_tier".to_owned(),
                self.effective_tier.name().to_owned(),
            ),
            (
                "auto_load".to_owned(),
                self.auto_load
                    .map_or_else(String::new, |watts| format!("{watts:.2}")),
            ),
            (
                "auto_busy".to_owned(),
                self.auto_busy
                    .map_or_else(String::new, |pct| pct.to_string()),
            ),
            (
                "auto_cores".to_owned(),
                self.auto_cores.clone().unwrap_or_default(),
            ),
            (
                "auto_reason".to_owned(),
                self.auto_reason.clone().unwrap_or_default(),
            ),
            (
                "auto_source".to_owned(),
                self.auto_source.as_str().to_owned(),
            ),
            ("auto_error".to_owned(), oneline(&self.auto_error)),
            (
                "auto_since".to_owned(),
                self.auto_since.map_or_else(String::new, |v| v.to_string()),
            ),
            (
                "auto_entry_since".to_owned(),
                self.auto_entry_since
                    .map_or_else(String::new, |v| v.to_string()),
            ),
            (
                "auto_exit_since".to_owned(),
                self.auto_exit_since
                    .map_or_else(String::new, |v| v.to_string()),
            ),
            (
                "auto_since_elapsed".to_owned(),
                self.auto_since_elapsed
                    .map_or_else(String::new, |v| v.to_string()),
            ),
            (
                "auto_entry_elapsed".to_owned(),
                self.auto_entry_elapsed
                    .map_or_else(String::new, |v| v.to_string()),
            ),
            (
                "auto_exit_elapsed".to_owned(),
                self.auto_exit_elapsed
                    .map_or_else(String::new, |v| v.to_string()),
            ),
            (
                "auto_age".to_owned(),
                self.auto_age.map_or_else(String::new, |v| v.to_string()),
            ),
            ("manual_fan".to_owned(), self.manual_fan.name().to_owned()),
            (
                "fan_source".to_owned(),
                self.fan_source
                    .map_or_else(|| "unknown".to_owned(), |s| s.as_str().to_owned()),
            ),
            (
                "fan_source_duty".to_owned(),
                self.fan_source_duty
                    .map_or_else(String::new, |duty| duty.to_string()),
            ),
            (
                "fan_source_source".to_owned(),
                self.fan_source_source.as_str().to_owned(),
            ),
            (
                "fan_source_error".to_owned(),
                oneline(&self.fan_source_error),
            ),
            (
                "fan_gate".to_owned(),
                self.fan_gate.clone().unwrap_or_default(),
            ),
            (
                "fan_gate_target_c".to_owned(),
                self.fan_gate_target_c
                    .map_or_else(String::new, |target| target.to_string()),
            ),
            (
                "fan_gate_duty".to_owned(),
                self.fan_gate_duty
                    .map_or_else(String::new, |duty| duty.to_string()),
            ),
            (
                "fan_gate_source".to_owned(),
                self.fan_gate_source.as_str().to_owned(),
            ),
            ("fan_gate_error".to_owned(), oneline(&self.fan_gate_error)),
            (
                "on_ac".to_owned(),
                match self.on_ac {
                    Some(true) => "true".to_owned(),
                    Some(false) => "false".to_owned(),
                    None => "unknown".to_owned(),
                },
            ),
            ("turbo".to_owned(), self.turbo.name().to_owned()),
            (
                "turbo_source".to_owned(),
                self.turbo_source.as_str().to_owned(),
            ),
            ("turbo_error".to_owned(), oneline(&self.turbo_error)),
            ("turbo_guard".to_owned(), self.turbo_guard.name().to_owned()),
            (
                "turbo_guard_reason".to_owned(),
                self.turbo_guard_reason.clone(),
            ),
            (
                "no_turbo_guarded".to_owned(),
                self.no_turbo_guarded().to_string(),
            ),
            ("no_turbo".to_owned(), no_turbo.to_string()),
            ("epp".to_owned(), epp.to_owned()),
            (
                "epp_applied".to_owned(),
                self.epp_applied
                    .map_or_else(|| "missing".to_owned(), |s| s.as_str().to_owned()),
            ),
            (
                "epp_actual_no_turbo".to_owned(),
                self.epp_actual_no_turbo.clone().unwrap_or_default(),
            ),
            (
                "epp_actual_epp".to_owned(),
                self.epp_actual_epp.clone().unwrap_or_default(),
            ),
            ("socket".to_owned(), self.socket.display().to_string()),
            ("heartbeat_stale".to_owned(), HEARTBEAT_STALE_S.to_string()),
            ("grace".to_owned(), GRACE_S.to_string()),
        ]
    }
}

impl serde::Serialize for PolicySnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let (no_turbo, epp) = self.lever();
        let mut st = serializer.serialize_struct("PolicySnapshot", 41)?;
        st.serialize_field("control", self.control.name())?;
        st.serialize_field("control_source", self.control_source.as_str())?;
        st.serialize_field("control_error", &self.control_error)?;
        st.serialize_field("intent", self.intent.name())?;
        st.serialize_field("intent_source", self.intent_source.as_str())?;
        st.serialize_field("intent_error", &self.intent_error)?;
        st.serialize_field("effective_tier", self.effective_tier.name())?;
        st.serialize_field("auto_load", &self.auto_load)?;
        st.serialize_field("auto_busy", &self.auto_busy)?;
        st.serialize_field("auto_cores", &self.auto_cores)?;
        st.serialize_field("auto_reason", &self.auto_reason)?;
        // TASKS r43 T3: additive fields; an older `sv policy --json` consumer ignores them.
        st.serialize_field("auto_source", self.auto_source.as_str())?;
        st.serialize_field("auto_error", &self.auto_error)?;
        st.serialize_field("auto_since", &self.auto_since)?;
        st.serialize_field("auto_entry_since", &self.auto_entry_since)?;
        st.serialize_field("auto_exit_since", &self.auto_exit_since)?;
        st.serialize_field("auto_since_elapsed", &self.auto_since_elapsed)?;
        st.serialize_field("auto_entry_elapsed", &self.auto_entry_elapsed)?;
        st.serialize_field("auto_exit_elapsed", &self.auto_exit_elapsed)?;
        st.serialize_field("auto_age", &self.auto_age)?;
        st.serialize_field("manual_fan", self.manual_fan.name())?;
        st.serialize_field("fan_source", &self.fan_source.map(|source| source.as_str()))?;
        st.serialize_field("fan_source_duty", &self.fan_source_duty)?;
        st.serialize_field("fan_source_source", self.fan_source_source.as_str())?;
        st.serialize_field("fan_source_error", &self.fan_source_error)?;
        st.serialize_field("fan_gate", &self.fan_gate)?;
        st.serialize_field("fan_gate_target_c", &self.fan_gate_target_c)?;
        st.serialize_field("fan_gate_duty", &self.fan_gate_duty)?;
        st.serialize_field("fan_gate_source", self.fan_gate_source.as_str())?;
        st.serialize_field("fan_gate_error", &self.fan_gate_error)?;
        st.serialize_field("on_ac", &self.on_ac)?;
        st.serialize_field("turbo", self.turbo.name())?;
        st.serialize_field("turbo_source", self.turbo_source.as_str())?;
        st.serialize_field("turbo_error", &self.turbo_error)?;
        st.serialize_field("turbo_guard", self.turbo_guard.name())?;
        st.serialize_field("turbo_guard_reason", &self.turbo_guard_reason)?;
        st.serialize_field("no_turbo_guarded", &self.no_turbo_guarded())?;
        st.serialize_field("no_turbo", &no_turbo)?;
        st.serialize_field("epp", epp)?;
        st.serialize_field(
            "epp_applied",
            &self.epp_applied.map_or("missing", EppApplied::as_str),
        )?;
        st.serialize_field("epp_actual_no_turbo", &self.epp_actual_no_turbo)?;
        st.serialize_field("epp_actual_epp", &self.epp_actual_epp)?;
        st.serialize_field("socket", &self.socket.display().to_string())?;
        st.serialize_field("heartbeat_stale", &HEARTBEAT_STALE_S)?;
        st.serialize_field("grace", &GRACE_S)?;
        st.end()
    }
}

/// Whether the machine is on battery, from the power-supply nodes it exposes (TASKS S8).
///
/// `supplies` yields `(name, type, online)` for each `/sys/class/power_supply/*` entry, with
/// `None` for a value that could not be read. Returns `Some(true)` on battery, `Some(false)`
/// on AC, and `None` when the state cannot be determined.
///
/// **`type` is the authority, not the name.** The old code matched the directory name against
/// `AC*`, so an adapter called `ADP1`/`ACAD` silently disappeared and the governor kept
/// applying a power cap on battery. The name prefixes are only a fallback for kernels that do
/// not report `Mains`.
///
/// A `Mains` node whose `online` cannot be read is **unknown**, not AC: guessing AC there is
/// exactly the "silently apply the cap on battery" failure, so the caller decides (and warns).
#[must_use]
pub fn on_battery_from<I>(supplies: I) -> Option<bool>
where
    I: IntoIterator<Item = (String, String, Option<String>)>,
{
    let supplies: Vec<(String, String, Option<String>)> = supplies.into_iter().collect();
    let adapter = supplies
        .iter()
        .find(|(_, kind, _)| kind.trim().eq_ignore_ascii_case("Mains"))
        .or_else(|| {
            supplies.iter().find(|(name, _, _)| {
                let name = name.trim().to_ascii_uppercase();
                name.starts_with("AC") || name.starts_with("ADP")
            })
        });
    match adapter {
        Some((_, _, online)) => match online.as_deref().map(str::trim) {
            Some("0") => Some(true),
            Some("1") => Some(false),
            _ => None,
        },
        // No adapter node at all. If the machine reports a battery it is necessarily running
        // on it; with neither an adapter nor a battery nothing can be said.
        None => supplies
            .iter()
            .any(|(_, kind, _)| kind.trim().eq_ignore_ascii_case("Battery"))
            .then_some(true),
    }
}

/// The manual-fan marker's truth table (round 22 S4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManualFan {
    /// A valid marker from the current boot: a human owns the fan at this duty (the marker's
    /// `speed=`). TASKS r120 T209: the governor needs the duty to KEEP the manual fan while it
    /// leaves the firmware 0xFF (the exit's `Fsl(0)` would otherwise drop it).
    Active(u8),
    /// No marker, or a marker from an earlier boot / with a future stamp.
    Inactive,
    /// The marker exists but is empty or malformed: do not own the fan, warn once.
    Invalid(String),
}

impl ManualFan {
    #[must_use]
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Active(_))
    }

    /// The marker's duty, `None` when nobody owns the fan.
    #[must_use]
    pub fn speed(&self) -> Option<u8> {
        match self {
            Self::Active(speed) => Some(*speed),
            Self::Inactive | Self::Invalid(_) => None,
        }
    }
}

/// Classify a manual-marker document.
///
/// `text` is `None` when the file does not exist (or could not be read; the caller passes the
/// I/O error through [`ManualFan::Invalid`] in that case). `current_boot_id` is `None` when it
/// cannot be read, in which case the boot-id check is skipped (the boot-time stamp still
/// rejects a future marker).
#[must_use]
pub fn classify_manual_fan(
    text: Option<&str>,
    current_boot_id: Option<&str>,
    now: u64,
) -> ManualFan {
    let Some(text) = text else {
        return ManualFan::Inactive;
    };
    if text.trim().is_empty() {
        return ManualFan::Invalid("empty".to_owned());
    }
    let mut boottime = None;
    let mut boot_id = None;
    let mut speed = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("boottime=") {
            boottime = Some(value.trim().parse::<u64>());
        } else if let Some(value) = line.strip_prefix("boot_id=") {
            let value = value.trim();
            boot_id = (!value.is_empty()).then(|| value.to_owned());
        } else if let Some(value) = line.strip_prefix("speed=") {
            speed = Some(value.trim().parse::<u8>());
        }
    }
    let Some(boottime) = boottime else {
        return ManualFan::Invalid("no boottime".to_owned());
    };
    let Ok(boottime) = boottime else {
        return ManualFan::Invalid("bad boottime".to_owned());
    };
    if boottime > now.saturating_add(2) {
        return ManualFan::Inactive;
    }
    // TASKS S13: without a boot id the marker cannot be proven to be from this boot (BOOTTIME
    // restarts at zero, so an old marker's stamp can easily be smaller than today's). That is
    // NOT a manual fan: the governor keeps the fan (heat-safe) and warns.
    if boot_id.is_none() {
        return ManualFan::Invalid("no boot_id".to_owned());
    }
    if let (Some(stamp), Some(current)) = (boot_id.as_deref(), current_boot_id)
        && stamp != current
    {
        return ManualFan::Inactive;
    }
    // TASKS r120 T209: the duty is what lets the governor re-take the fan after leaving 0xFF.
    // A marker without a usable duty cannot be honoured -- treat it as invalid (the safe
    // direction: the governor keeps the fan) instead of guessing 0 %.
    match speed {
        Some(Ok(speed @ 1..=100)) => ManualFan::Active(speed),
        Some(Ok(0)) | Some(Err(_)) => ManualFan::Invalid("bad speed".to_owned()),
        Some(Ok(_)) => ManualFan::Invalid("speed out of range".to_owned()),
        None => ManualFan::Invalid("no speed".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ControlMode;

    /// TASKS r164 S4: the gate record classifies exactly like the fan source -- the SAME
    /// boot id, a non-future stamp, and within the freshness window. A reader that shows a
    /// dead governor's last decision is worse than one that shows nothing.
    #[test]
    fn fan_gate_reads_cover_valid_stale_foreign_boot_and_invalid() {
        let valid = classify_fan_gate_read(
            PolicyRead::from_text("gate=idle\ntarget_c=34\nduty=0\nboottime=100\nboot_id=boot-a\n"),
            Some("boot-a"),
            Some(105),
            Some(180),
        );
        assert_eq!(valid.source, PolicySource::File);
        assert_eq!(valid.gate.as_deref(), Some("idle"));
        assert_eq!(valid.target_c, Some(34));
        assert_eq!(valid.duty, Some(0));

        // Old record (no target/duty keys) still classifies -- additive.
        let old = classify_fan_gate_read(
            PolicyRead::from_text("gate=load\nboottime=100\nboot_id=boot-a\n"),
            Some("boot-a"),
            Some(105),
            Some(180),
        );
        assert_eq!(old.gate.as_deref(), Some("load"));
        assert_eq!(old.target_c, None);

        for read in [
            PolicyRead::Missing,
            PolicyRead::from_text("gate=idle\nboottime=200\nboot_id=boot-a\n"), // future
            PolicyRead::from_text("gate=idle\nboottime=100\nboot_id=boot-b\n"), // other boot
        ] {
            let classified = classify_fan_gate_read(read, Some("boot-a"), Some(105), Some(180));
            assert_eq!(classified.source, PolicySource::Missing);
            assert_eq!(classified.gate, None, "no ghost decision");
        }
        let stale = classify_fan_gate_read(
            PolicyRead::from_text("gate=idle\nboottime=10\nboot_id=boot-a\n"),
            Some("boot-a"),
            Some(105),
            Some(20),
        );
        assert_eq!(stale.source, PolicySource::Missing);
        assert_eq!(
            stale.gate, None,
            "a dead governor's decision is not current"
        );
        for (text, why) in [
            (
                "gate=nonsense\nboottime=100\nboot_id=boot-a\n",
                "unknown gate",
            ),
            (
                "target_c=34\nboottime=100\nboot_id=boot-a\n",
                "missing gate",
            ),
            ("gate=idle\nboot_id=boot-a\n", "no boottime"),
            ("gate=idle\nboottime=x\nboot_id=boot-a\n", "bad boottime"),
            ("gate=idle\nboottime=100\n", "no boot_id"),
        ] {
            let classified = classify_fan_gate_read(
                PolicyRead::from_text(text),
                Some("boot-a"),
                Some(105),
                Some(180),
            );
            assert_eq!(classified.source, PolicySource::Invalid, "{why}");
            assert!(
                classified.error.as_deref().is_some_and(|e| e.contains(why)),
                "{text}: {classified:?}"
            );
        }
    }

    #[test]
    fn control_reads_cover_missing_empty_garbage_valid_and_unreadable() {
        let missing = classify_control(PolicyRead::from_io(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "gone",
        ))));
        assert_eq!(missing.source, PolicySource::Missing);
        assert_eq!(missing.name(), Some("system"));
        assert_eq!(missing.error, None);

        let empty = classify_control(PolicyRead::from_text("  \n"));
        assert_eq!(empty.source, PolicySource::Invalid);
        assert_eq!(empty.name(), None);
        assert!(empty.error.unwrap().contains("mode file invalid"));

        let garbage = classify_control(PolicyRead::from_text("s v"));
        assert_eq!(garbage.source, PolicySource::Invalid);

        let valid = classify_control(PolicyRead::from_text("sv\n"));
        assert_eq!(valid.source, PolicySource::File);
        assert_eq!(valid.name(), Some("sv"));

        let unreadable = classify_control(PolicyRead::from_io(Err(std::io::Error::other(
            "is a directory",
        ))));
        assert_eq!(unreadable.source, PolicySource::Invalid);
        assert!(unreadable.error.unwrap().contains("is a directory"));
    }

    /// TASKS r66 T76: the auto-tier record is only "current" when it NAMES this boot and
    /// carries a plausible clock. The old `if let (Some, Some)` checks accepted a file with
    /// just `tier=performance` -- which then drove the tray and `sv-epp`.
    #[test]
    fn auto_tier_needs_both_boot_keys_and_a_sane_clock() {
        let read = |text: &str| {
            classify_auto_tier(
                PolicyRead::from_text(text),
                Some("boot-a"),
                Some(1000),
                Some(AUTO_TIER_MAX_AGE_S),
            )
        };

        // The normal record, plus the "legacy but explainable" shape: no scheduler clocks.
        let good =
            read("tier=performance\nboot_id=boot-a\nboottime=950\nload=20.0\nbusy=50\ncores=8/8\n");
        assert_eq!(good.tier, Some(Spp::Performance));
        assert_eq!(good.source, PolicySource::File);
        assert_eq!(good.busy, Some(50), "display busy is recorded");
        assert_eq!(
            good.cores.as_deref(),
            Some("8/8"),
            "r154 threshold is recorded"
        );
        assert_eq!(good.age, Some(50));
        // Old writer (no busy): None, not 0.
        let old = read("tier=performance\nboot_id=boot-a\nboottime=950\nload=20.0\n");
        assert_eq!(old.busy, None, "an old record has no busy");
        assert_eq!(old.cores, None, "an old record has no cores");
        assert_eq!(old.tier, Some(Spp::Performance));
        assert_eq!(good.since, None, "an old writer has no scheduler clock");
        assert!(good.error.is_none());

        for (text, needle) in [
            ("tier=performance\nboottime=950\n", "boot_id"),
            ("tier=performance\nboot_id=   \nboottime=950\n", "boot_id"),
            ("tier=performance\nboot_id=boot-a\n", "boottime"),
            // Future stamps used to look perfectly fresh (`now - then` saturates to 0).
            (
                "tier=performance\nboot_id=boot-a\nboottime=5000\n",
                "future",
            ),
            // ...and the two rules that already existed must not regress.
            (
                "tier=performance\nboot_id=boot-b\nboottime=950\n",
                "different boot",
            ),
            ("tier=performance\nboot_id=boot-a\nboottime=100\n", "stale"),
        ] {
            let got = read(text);
            assert_eq!(got.tier, None, "{text:?} must not drive anything");
            assert_eq!(got.source, PolicySource::Invalid, "{text:?}");
            let error = got.error.unwrap_or_default();
            assert!(error.contains(needle), "{text:?} said {error:?}");
            assert_eq!(got.age, None);
        }
    }

    #[test]
    fn tier_reads_follow_the_same_three_states() {
        let missing = classify_tier(PolicyRead::Missing);
        assert_eq!(missing.effective(), Intent::Auto, "the default is auto");
        assert_eq!(missing.source, PolicySource::Missing);
        assert_eq!(
            classify_tier(PolicyRead::from_text("")).source,
            PolicySource::Invalid
        );
        assert_eq!(
            classify_tier(PolicyRead::from_text("turbo")).source,
            PolicySource::Invalid
        );
        let valid = classify_tier(PolicyRead::from_text("performance"));
        assert_eq!(valid.effective(), Intent::Manual(Spp::Performance));
        assert_eq!(valid.source, PolicySource::File);
        let auto = classify_tier(PolicyRead::from_text("auto"));
        assert_eq!(auto.effective(), Intent::Auto);
        assert_eq!(auto.source, PolicySource::File);
    }

    /// TASKS r114 T169: an invalid turbo file is `off` (safe: no boost) and keeps its reason;
    /// a missing file is the normal `auto`; a valid file is passed through.
    #[test]
    fn turbo_reads_cover_missing_valid_and_invalid() {
        let missing = classify_turbo(PolicyRead::Missing);
        assert_eq!(missing.value, Turbo::Auto);
        assert_eq!(missing.source, PolicySource::Missing);
        assert_eq!(missing.error, None);

        let valid = classify_turbo(PolicyRead::from_text("on\n"));
        assert_eq!(valid.value, Turbo::On);
        assert_eq!(valid.source, PolicySource::File);
        assert_eq!(valid.error, None);

        for read in [
            PolicyRead::from_text("of"),
            PolicyRead::from_text("  \n"),
            PolicyRead::from_io(Err(std::io::Error::other("is a directory"))),
        ] {
            let invalid = classify_turbo(read);
            assert_eq!(invalid.value, Turbo::Off, "invalid must not boost");
            assert_eq!(invalid.source, PolicySource::Invalid);
            assert!(
                invalid
                    .error
                    .unwrap_or_default()
                    .contains("turbo file invalid")
            );
        }
    }

    /// TASKS r114 T169: the invalid file forces `no_turbo=1` even on the sv+auto tier, where
    /// a *valid* manual pin is deliberately inert.
    #[test]
    fn an_invalid_turbo_file_forces_turbo_off_on_every_tier() {
        let mut snapshot = bare_snapshot();
        snapshot.control = ControlMode::Sv;
        snapshot.intent = Intent::Auto;
        snapshot.effective_tier = Spp::Performance;
        snapshot.on_ac = Some(true);
        snapshot.turbo = Turbo::Off;
        snapshot.turbo_source = PolicySource::Invalid;
        snapshot.turbo_error = Some("turbo file invalid: \"of\"".to_owned());
        assert_eq!(snapshot.effective_turbo(), Turbo::Off);
        assert_eq!(snapshot.lever(), (1, "performance"));

        snapshot.turbo_source = PolicySource::File;
        snapshot.turbo = Turbo::On;
        assert_eq!(snapshot.effective_turbo(), Turbo::Auto);
        assert_eq!(snapshot.lever(), (0, "performance"));
    }

    /// r184 S1: switching out of auto pins what auto was actually doing, computed from the
    /// effective tier (not from the ignored manual pin), exactly once per tier click.
    #[test]
    fn a_tier_switch_pins_the_effective_turbo_once() {
        let mut snapshot = bare_snapshot();
        snapshot.control = ControlMode::Sv;
        snapshot.intent = Intent::Auto;
        snapshot.effective_tier = Spp::Balanced;
        snapshot.on_ac = Some(true);
        snapshot.turbo = Turbo::Off; // a stale manual pin, ignored while auto owns turbo
        assert_eq!(snapshot.effective_turbo_onoff(), Turbo::On);

        let balanced = Intent::Manual(Spp::Balanced);
        assert_eq!(
            turbo_for_tier_change(Intent::Auto, balanced, &snapshot),
            Some(Turbo::On)
        );
        snapshot.effective_tier = Spp::PowerSaver;
        snapshot.on_ac = Some(false);
        assert_eq!(snapshot.effective_turbo_onoff(), Turbo::Off);
        assert_eq!(
            turbo_for_tier_change(Intent::Auto, balanced, &snapshot),
            Some(Turbo::Off)
        );
        assert_eq!(
            turbo_for_tier_change(balanced, Intent::Auto, &snapshot),
            Some(Turbo::Auto)
        );
        assert_eq!(
            turbo_for_tier_change(balanced, Intent::Manual(Spp::Performance), &snapshot),
            None
        );
        assert_eq!(
            turbo_for_tier_change(Intent::Auto, Intent::Auto, &snapshot),
            None
        );

        // An invalid file is forced off even while auto owns the lever.
        snapshot.turbo_source = PolicySource::Invalid;
        assert_eq!(snapshot.effective_turbo_onoff(), Turbo::Off);
    }

    /// TASKS r114 T175: the compatibility views (`control_read`/`tier_read`/
    /// `fan_source_read`) must reconstruct EXACTLY what the classifiers said, in all three
    /// states. The snapshot stores the effective value + provenance; a drift here would make
    /// the CLI/doctor/present disagree with the governor.
    #[test]
    fn the_compatibility_views_match_the_classifiers_in_all_three_states() {
        let now = Some(1000);
        let boot = Some("boot-a");
        let cases = [
            (
                PolicyRead::Missing,
                PolicyRead::Missing,
                PolicyRead::Missing,
            ),
            (
                PolicyRead::from_text("sv\n"),
                PolicyRead::from_text("performance\n"),
                PolicyRead::from_text("source=ec\nboottime=990\nboot_id=boot-a\n"),
            ),
            (
                PolicyRead::from_text("v s\n"),
                PolicyRead::from_text("turbo\n"),
                PolicyRead::from_text("source=bogus\nboottime=990\nboot_id=boot-a\n"),
            ),
        ];

        for (mode_read, tier_read, source_read) in cases {
            let mode = classify_control(mode_read.clone());
            let tier = classify_tier(tier_read.clone());
            let source = classify_fan_source_read(
                source_read.clone(),
                boot,
                now,
                Some(FAN_SOURCE_MAX_AGE_S),
            );

            let mut snapshot = bare_snapshot();
            snapshot.control = mode.effective();
            snapshot.control_source = mode.source;
            snapshot.control_error = mode.error.clone();
            snapshot.intent = tier.effective();
            snapshot.intent_source = tier.source;
            snapshot.intent_error = tier.error.clone();
            snapshot.fan_source = source.value.as_deref().and_then(FanSource::parse);
            snapshot.fan_source_duty = source.duty;
            snapshot.fan_source_source = source.source;
            snapshot.fan_source_error = source.error.clone();

            assert_eq!(snapshot.control_read(), mode, "{mode_read:?}");
            assert_eq!(snapshot.tier_read(), tier, "{tier_read:?}");
            assert_eq!(snapshot.fan_source_read(), source, "{source_read:?}");
        }
    }

    #[test]
    fn the_manual_marker_has_six_cases() {
        // missing
        assert_eq!(
            classify_manual_fan(None, Some("boot"), 100),
            ManualFan::Inactive
        );
        // empty
        assert!(matches!(
            classify_manual_fan(Some("  \n"), Some("boot"), 100),
            ManualFan::Invalid(_)
        ));
        // bad value
        assert!(matches!(
            classify_manual_fan(Some("boottime=soon\n"), Some("boot"), 100),
            ManualFan::Invalid(_)
        ));
        // another boot
        assert_eq!(
            classify_manual_fan(Some("boottime=50\nboot_id=old\n"), Some("new"), 100),
            ManualFan::Inactive
        );
        // future stamp
        assert_eq!(
            classify_manual_fan(Some("boottime=200\nboot_id=now\n"), None, 100),
            ManualFan::Inactive
        );
        // TASKS S13: a stamp without a boot id cannot be proven to be from this boot.
        assert_eq!(
            classify_manual_fan(Some("boottime=50\n"), Some("now"), 100),
            ManualFan::Invalid("no boot_id".to_owned())
        );
        // valid marker
        assert_eq!(
            classify_manual_fan(
                Some("speed=50\nboottime=50\nboot_id=now\n"),
                Some("now"),
                100
            ),
            ManualFan::Active(50)
        );
    }

    #[test]
    fn the_os_lever_never_runs_performance_on_battery() {
        use crate::config::ControlMode;
        assert_eq!(
            epp_for(ControlMode::Sv, Spp::Performance, true, Turbo::Auto),
            (0, "performance")
        );
        assert_eq!(
            epp_for(ControlMode::Sv, Spp::Performance, false, Turbo::Auto),
            (1, "power"),
            "a performance tier against a 10 W battery cap is exactly what the rule prevents"
        );
        assert_eq!(
            epp_for(ControlMode::Sv, Spp::PowerSaver, true, Turbo::Auto),
            (1, "power")
        );
        assert_eq!(
            epp_for(ControlMode::Sv, Spp::Balanced, true, Turbo::Auto),
            (0, "balance_performance"),
            "TASKS r150: balanced on AC opens turbo (power-saver stays off)"
        );
        assert_eq!(
            epp_for(ControlMode::System, Spp::Performance, true, Turbo::Auto),
            (0, "balance_performance"),
            "system + AC lets the firmware decide boost (TASKS r105 T147)"
        );
        assert_eq!(
            epp_for(ControlMode::System, Spp::Performance, false, Turbo::Auto),
            (1, "balance_performance"),
            "system + battery stays off"
        );

        // r186 S1: `epp_for` keeps the auto-tier rule; the manual freedom lives in desired_lever.
        assert_eq!(
            epp_for(ControlMode::Sv, Spp::Performance, false, Turbo::Auto),
            (1, "power")
        );
        assert_eq!(
            desired_lever(
                ControlMode::Sv,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                Spp::PowerSaver,
                false,
                Turbo::On,
                PolicySource::File,
            ),
            (0, "power"),
            "manual tier on battery: on opens turbo, EPP stays power"
        );
        assert_eq!(
            desired_lever(
                ControlMode::Sv,
                PolicySource::File,
                Intent::Auto,
                Spp::PowerSaver,
                false,
                Turbo::On,
                PolicySource::File,
            ),
            (1, "power"),
            "auto tier on battery stays off even with a stale pin"
        );
    }

    /// TASKS r98 T135 / r110 T156: the full turbo matrix. In firmware mode sv owns only the
    /// turbo bit; sv+auto ignores the manual file; battery is always off.
    #[test]
    fn the_turbo_policy_follows_the_mode_power_and_tier() {
        use crate::config::ControlMode;
        for turbo in [Turbo::Auto, Turbo::On] {
            assert_eq!(
                epp_for(ControlMode::System, Spp::Performance, true, turbo),
                (0, "balance_performance"),
                "system + AC allows turbo={turbo:?}"
            );
        }
        assert_eq!(
            epp_for(ControlMode::System, Spp::Performance, true, Turbo::Off),
            (1, "balance_performance"),
            "system + AC + off pins turbo off"
        );
        for turbo in [Turbo::Auto, Turbo::On, Turbo::Off] {
            assert_eq!(
                epp_for(ControlMode::System, Spp::Performance, false, turbo),
                (1, "balance_performance"),
                "system + battery is off whatever turbo={turbo:?}"
            );
            assert_eq!(
                epp_for(ControlMode::Sv, Spp::Performance, false, turbo),
                (1, "power"),
                "battery ignores turbo={turbo:?}"
            );
        }
        // AC + sv: the tier picks EPP, turbo picks no_turbo.
        for (intent, epp) in [
            (Spp::PowerSaver, "power"),
            (Spp::Balanced, "balance_performance"),
            (Spp::Performance, "performance"),
        ] {
            assert_eq!(
                epp_for(ControlMode::Sv, intent, true, Turbo::On),
                (0, epp),
                "turbo on unlocks no_turbo"
            );
            assert_eq!(
                epp_for(ControlMode::Sv, intent, true, Turbo::Off),
                (1, epp),
                "turbo off pins no_turbo"
            );
            let auto = if intent == Spp::PowerSaver { 1 } else { 0 };
            assert_eq!(
                epp_for(ControlMode::Sv, intent, true, Turbo::Auto),
                (auto, epp),
                "auto follows the tier"
            );
        }
    }

    #[test]
    fn the_snapshot_has_one_kv_line_per_field_and_no_newlines() {
        let snapshot = PolicySnapshot {
            control: ControlMode::Sv,
            control_source: PolicySource::File,
            control_error: None,
            intent: Intent::Manual(Spp::PowerSaver),
            intent_source: PolicySource::Invalid,
            intent_error: Some("intent file invalid: bad\nvalue".to_owned()),
            effective_tier: Spp::PowerSaver,
            auto_load: None,
            auto_busy: None,
            auto_cores: None,
            auto_reason: None,
            auto_source: PolicySource::Missing,
            auto_error: None,
            auto_since: None,
            auto_entry_since: None,
            auto_exit_since: None,
            auto_since_elapsed: None,
            auto_entry_elapsed: None,
            auto_exit_elapsed: None,
            auto_age: None,
            manual_fan: ManualFanState::Inactive,
            fan_source: Some(crate::skin_trust::FanSource::Released),
            fan_source_duty: Some(0),
            fan_source_source: PolicySource::File,
            fan_source_error: None,
            fan_gate: None,
            fan_gate_target_c: None,
            fan_gate_duty: None,
            fan_gate_source: PolicySource::Missing,
            fan_gate_error: None,
            die_vote: DieVoteRead::default(),
            on_ac: Some(true),
            epp_applied: Some(EppApplied::Ok),
            epp_actual_no_turbo: Some("1".to_owned()),
            epp_actual_epp: Some("performance".to_owned()),
            turbo: Turbo::Auto,
            turbo_source: PolicySource::File,
            turbo_error: None,
            turbo_guard: crate::TurboGuard::Allow,
            turbo_guard_reason: "ok".to_owned(),
            socket: std::path::PathBuf::from("/run/sv/control.sock"),
        };
        let kv = snapshot.kv_lines();
        let keys: Vec<&str> = kv.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "control",
                "control_source",
                "control_error",
                "intent",
                "intent_source",
                "intent_error",
                "effective_tier",
                "auto_load",
                "auto_busy",
                "auto_cores",
                "auto_reason",
                "auto_source",
                "auto_error",
                "auto_since",
                "auto_entry_since",
                "auto_exit_since",
                "auto_since_elapsed",
                "auto_entry_elapsed",
                "auto_exit_elapsed",
                "auto_age",
                "manual_fan",
                "fan_source",
                "fan_source_duty",
                "fan_source_source",
                "fan_source_error",
                "fan_gate",
                "fan_gate_target_c",
                "fan_gate_duty",
                "fan_gate_source",
                "fan_gate_error",
                "on_ac",
                "turbo",
                "turbo_source",
                "turbo_error",
                "turbo_guard",
                "turbo_guard_reason",
                "no_turbo_guarded",
                "no_turbo",
                "epp",
                "epp_applied",
                "epp_actual_no_turbo",
                "epp_actual_epp",
                "socket",
                "heartbeat_stale",
                "grace"
            ]
        );
        for (key, value) in &kv {
            assert!(!value.contains('\n'), "{key} must stay one line: {value:?}");
        }
        assert_eq!(
            kv.iter()
                .find(|(key, _)| key == "intent_error")
                .map(|(_, value)| value.as_str()),
            Some("intent file invalid: bad value"),
            "a broken file is reported on one line, not dropped"
        );
        assert_eq!(
            kv.iter()
                .find(|(key, _)| key == "heartbeat_stale")
                .map(|(_, value)| value.as_str()),
            Some("150")
        );
    }

    #[test]
    fn the_snapshot_serialises_the_documented_schema() {
        let snapshot = PolicySnapshot {
            control: ControlMode::System,
            control_source: PolicySource::Missing,
            control_error: None,
            intent: Intent::Auto,
            intent_source: PolicySource::Missing,
            intent_error: None,
            effective_tier: Spp::Balanced,
            auto_load: Some(3.5),
            auto_busy: Some(41),
            auto_cores: Some("8/8".to_owned()),
            auto_reason: Some("idle".to_owned()),
            auto_source: PolicySource::File,
            auto_error: None,
            auto_since: Some(100),
            auto_entry_since: None,
            auto_exit_since: None,
            auto_since_elapsed: Some(4),
            auto_entry_elapsed: None,
            auto_exit_elapsed: None,
            auto_age: Some(4),
            manual_fan: ManualFanState::Invalid,
            fan_source: None,
            fan_source_duty: None,
            fan_source_source: PolicySource::Missing,
            fan_source_error: None,
            fan_gate: None,
            fan_gate_target_c: None,
            fan_gate_duty: None,
            fan_gate_source: PolicySource::Missing,
            fan_gate_error: None,
            die_vote: DieVoteRead::default(),
            on_ac: None,
            epp_applied: None,
            epp_actual_no_turbo: None,
            epp_actual_epp: None,
            turbo: Turbo::Auto,
            turbo_source: PolicySource::File,
            turbo_error: None,
            turbo_guard: crate::TurboGuard::Allow,
            turbo_guard_reason: "ok".to_owned(),
            socket: std::path::PathBuf::from("/run/sv/control.sock"),
        };
        let value = serde_json::to_value(&snapshot).expect("serialises");
        assert_eq!(value["control"], "system");
        assert_eq!(value["control_source"], "missing");
        assert!(value["control_error"].is_null());
        assert_eq!(value["intent"], "auto");
        assert_eq!(value["effective_tier"], "balanced");
        assert_eq!(value["auto_load"], 3.5);
        assert_eq!(value["auto_busy"], 41);
        assert_eq!(value["auto_cores"], "8/8");
        assert_eq!(value["auto_reason"], "idle");
        assert_eq!(value["auto_source"], "file");
        assert_eq!(value["auto_since"], 100);
        assert_eq!(value["auto_since_elapsed"], 4);
        assert_eq!(value["auto_age"], 4);
        assert_eq!(value["manual_fan"], "invalid");
        assert!(value["fan_source"].is_null(), "unknown is null, not a word");
        assert!(value["on_ac"].is_null());
        assert_eq!(value["no_turbo"], 1);
        assert_eq!(value["epp"], "balance_performance");
        assert_eq!(value["socket"], "/run/sv/control.sock");
        assert_eq!(value["heartbeat_stale"], 150);
        assert_eq!(value["grace"], 90);
    }

    /// A snapshot with every field present, for tests that only vary a couple of them.
    fn bare_snapshot() -> PolicySnapshot {
        PolicySnapshot {
            control: ControlMode::Sv,
            control_source: PolicySource::File,
            control_error: None,
            intent: Intent::Manual(Spp::Performance),
            intent_source: PolicySource::File,
            intent_error: None,
            effective_tier: Spp::Performance,
            auto_load: None,
            auto_busy: None,
            auto_cores: None,
            auto_reason: None,
            auto_source: PolicySource::Missing,
            auto_error: None,
            auto_since: None,
            auto_entry_since: None,
            auto_exit_since: None,
            auto_since_elapsed: None,
            auto_entry_elapsed: None,
            auto_exit_elapsed: None,
            auto_age: None,
            manual_fan: ManualFanState::Inactive,
            fan_source: Some(FanSource::Released),
            fan_source_duty: Some(0),
            fan_source_source: PolicySource::File,
            fan_source_error: None,
            fan_gate: None,
            fan_gate_target_c: None,
            fan_gate_duty: None,
            fan_gate_source: PolicySource::Missing,
            fan_gate_error: None,
            die_vote: DieVoteRead::default(),
            on_ac: None,
            epp_applied: None,
            epp_actual_no_turbo: None,
            epp_actual_epp: None,
            turbo: Turbo::Auto,
            turbo_source: PolicySource::File,
            turbo_error: None,
            turbo_guard: crate::TurboGuard::Allow,
            turbo_guard_reason: "ok".to_owned(),
            socket: PathBuf::from("/run/sv/control.sock"),
        }
    }

    /// TASKS r109 T151: the guard only ever turns a requested 0 into 1.
    /// TASKS r145 S1: the matrix -- `PolicySnapshot::lever()` and the governor's
    /// `desired_lever` must agree for every control / AC / turbo / intent / guard shape.
    #[test]
    fn the_snapshot_lever_is_the_single_algorithm_across_the_matrix() {
        // (control, on_ac, turbo, turbo_source, intent, guard_allow, tier)
        let cases = [
            (
                ControlMode::Sv,
                Some(true),
                Turbo::Auto,
                PolicySource::File,
                Intent::Auto,
                true,
                Spp::Balanced,
            ),
            (
                ControlMode::Sv,
                Some(true),
                Turbo::On,
                PolicySource::File,
                Intent::Auto,
                true,
                Spp::Balanced,
            ),
            (
                ControlMode::Sv,
                Some(true),
                Turbo::On,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                true,
                Spp::Balanced,
            ),
            (
                ControlMode::Sv,
                Some(true),
                Turbo::Off,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                true,
                Spp::Balanced,
            ),
            (
                ControlMode::Sv,
                Some(true),
                Turbo::On,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                true,
                Spp::Performance,
            ),
            (
                ControlMode::Sv,
                Some(false),
                Turbo::On,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                true,
                Spp::PowerSaver,
            ),
            (
                ControlMode::Sv,
                None,
                Turbo::On,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                true,
                Spp::Performance,
            ),
            (
                ControlMode::Sv,
                Some(true),
                Turbo::On,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                false,
                Spp::Balanced,
            ),
            (
                ControlMode::Sv,
                Some(true),
                Turbo::On,
                PolicySource::Invalid,
                Intent::Manual(Spp::Performance),
                true,
                Spp::Performance,
            ),
            (
                ControlMode::System,
                Some(true),
                Turbo::Auto,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                true,
                Spp::Balanced,
            ),
            (
                ControlMode::System,
                Some(false),
                Turbo::Off,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                true,
                Spp::Balanced,
            ),
            (
                ControlMode::System,
                Some(true),
                Turbo::Off,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                true,
                Spp::Balanced,
            ),
        ];
        for (control, on_ac, turbo, turbo_source, intent, guard_allow, tier) in cases {
            let mut snap = bare_snapshot();
            snap.control = control;
            snap.control_source = PolicySource::File;
            snap.intent = intent;
            snap.effective_tier = tier;
            snap.on_ac = on_ac;
            snap.turbo = turbo;
            snap.turbo_source = turbo_source;
            snap.turbo_guard = if guard_allow {
                crate::TurboGuard::Allow
            } else {
                crate::TurboGuard::Deny("test".to_owned())
            };
            let expected = desired_lever(
                control,
                PolicySource::File,
                intent,
                tier,
                on_ac.unwrap_or(false),
                turbo,
                turbo_source,
            );
            assert_eq!(
                snap.lever(),
                expected,
                "{control:?} {intent:?} {turbo:?} {on_ac:?}"
            );
            let guarded = if expected.0 == 0 && !guard_allow {
                1
            } else {
                expected.0
            };
            assert_eq!(
                snap.no_turbo_guarded(),
                guarded,
                "{control:?} {intent:?} {turbo:?} guard={guard_allow}"
            );
        }
    }

    /// TASKS r143 S1: the computed lever and the mismatch classification (incl. the guard,
    /// unknown reads and the `mode=system` EPP hand-back).
    /// TASKS r143 S1 / r144 S1: the computed lever and the mismatch classification (incl.
    /// the guard, unknown reads and the `mode=system` EPP hand-back).
    #[test]
    fn the_lever_check_names_the_disagreeing_half() {
        use ControlMode::{Sv, System};
        let desired = |control, turbo| {
            desired_lever(
                control,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                Spp::Balanced,
                true,
                turbo,
                PolicySource::File,
            )
        };
        assert_eq!(desired(Sv, Turbo::Auto), (0, "balance_performance"));
        assert_eq!(desired(Sv, Turbo::On), (0, "balance_performance"));
        // The live machine's r143 combination: auto tier + a residual `turbo=on` file.
        assert_eq!(
            desired_lever(
                Sv,
                PolicySource::File,
                Intent::Auto,
                Spp::Balanced,
                true,
                Turbo::On,
                PolicySource::File,
            ),
            (0, "balance_performance"),
            "auto tier ignores the manual on/off"
        );
        // An invalid mode file is the neutral direction.
        assert_eq!(
            desired_lever(
                Sv,
                PolicySource::Invalid,
                Intent::Auto,
                Spp::Balanced,
                true,
                Turbo::On,
                PolicySource::File,
            ),
            (1, "balance_performance")
        );
        // An invalid turbo file is not a request.
        assert_eq!(
            desired_lever(
                Sv,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                Spp::Performance,
                true,
                Turbo::On,
                PolicySource::Invalid,
            )
            .0,
            1
        );
        // r186 S1: manual tier + battery follows the user's turbo pin; EPP stays "power".
        assert_eq!(
            desired_lever(
                Sv,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                Spp::Performance,
                false,
                Turbo::On,
                PolicySource::File,
            ),
            (0, "power")
        );

        let check =
            |control, desired, no_turbo, epp| lever_check(control, desired, no_turbo, Some(epp));
        assert_eq!(
            check(
                Sv,
                (1, "balance_performance"),
                Some(1),
                "balance_performance"
            )
            .dirty,
            None
        );
        assert_eq!(
            check(
                Sv,
                (1, "balance_performance"),
                Some(0),
                "balance_performance"
            )
            .dirty,
            Some("no_turbo")
        );
        assert_eq!(
            check(Sv, (1, "balance_performance"), None, "balance_performance").dirty,
            Some("no_turbo")
        );
        assert_eq!(
            lever_check(Sv, (1, "balance_performance"), Some(1), None).dirty,
            Some("epp")
        );
        assert_eq!(
            check(Sv, (1, "balance_performance"), Some(1), "mixed").dirty,
            Some("epp")
        );
        // system mode: EPP belongs to PPD, no_turbo is still ours.
        assert_eq!(
            check(System, (0, "balance_performance"), Some(0), "power").dirty,
            None
        );
        assert_eq!(
            check(System, (0, "balance_performance"), Some(1), "power").dirty,
            Some("no_turbo")
        );
    }

    #[test]
    fn the_guarded_lever_only_denies() {
        let mut snapshot = bare_snapshot();
        snapshot.control = ControlMode::Sv;
        snapshot.on_ac = Some(true);
        snapshot.intent = Intent::Manual(Spp::Performance);
        snapshot.effective_tier = Spp::Performance;
        snapshot.turbo = Turbo::Auto;
        assert_eq!(snapshot.lever(), (0, "performance"));
        snapshot.turbo_guard = crate::TurboGuard::Allow;
        assert_eq!(snapshot.no_turbo_guarded(), 0);
        for guard in [
            crate::TurboGuard::Deny("battery".to_owned()),
            crate::TurboGuard::Stale("stale".to_owned()),
            crate::TurboGuard::Missing,
        ] {
            snapshot.turbo_guard = guard;
            assert_eq!(snapshot.no_turbo_guarded(), 1);
        }
        snapshot.turbo_guard = crate::TurboGuard::Allow;
        snapshot.intent = Intent::Manual(Spp::Balanced);
        snapshot.effective_tier = Spp::Balanced;
        assert_eq!(snapshot.lever(), (0, "balance_performance"));
        assert_eq!(snapshot.no_turbo_guarded(), 0);
        // The guard still forces a balanced request back to 1.
        snapshot.turbo_guard = crate::TurboGuard::Deny("skin 44C >= 43C".to_owned());
        assert_eq!(snapshot.no_turbo_guarded(), 1);
    }

    /// TASKS r110 T156: in system mode the auto tier does NOT ignore the manual turbo; only
    /// sv + auto does.
    #[test]
    fn system_mode_still_uses_the_manual_turbo_on_the_auto_tier() {
        let mut snapshot = bare_snapshot();
        snapshot.control = ControlMode::System;
        snapshot.intent = Intent::Auto;
        snapshot.effective_tier = Spp::Performance;
        snapshot.on_ac = Some(true);
        snapshot.turbo = Turbo::Off;
        assert_eq!(snapshot.lever(), (1, "balance_performance"));
        snapshot.turbo = Turbo::On;
        assert_eq!(snapshot.lever(), (0, "balance_performance"));
        snapshot.turbo = Turbo::Auto;
        assert_eq!(snapshot.lever(), (0, "balance_performance"));
    }

    /// TASKS r108 T150: an invalid/empty mode file is an error, not a valid hand-back;
    /// turbo must stay off. A MISSING file is the documented `system` default and follows B.
    #[test]
    fn an_invalid_mode_file_keeps_turbo_off() {
        let mut snapshot = bare_snapshot();
        snapshot.control = ControlMode::System;
        snapshot.on_ac = Some(true);
        snapshot.control_source = PolicySource::Invalid;
        assert_eq!(snapshot.lever(), (1, "balance_performance"));
        snapshot.control_source = PolicySource::File;
        assert_eq!(snapshot.lever(), (0, "balance_performance"));
        snapshot.control_source = PolicySource::Missing;
        assert_eq!(
            snapshot.lever(),
            (0, "balance_performance"),
            "missing = the normal system default (T147 B)"
        );
        snapshot.on_ac = Some(false);
        snapshot.control_source = PolicySource::File;
        assert_eq!(snapshot.lever(), (1, "balance_performance"));
        snapshot.control_source = PolicySource::Invalid;
        assert_eq!(snapshot.lever(), (1, "balance_performance"));
    }

    /// TASKS r105 T145: the auto tier ignores the manual turbo request; tiers 2-4 use it.
    #[test]
    fn the_auto_tier_ignores_the_manual_turbo_request() {
        let mut snapshot = bare_snapshot();
        snapshot.control = ControlMode::Sv;
        snapshot.on_ac = Some(true);
        snapshot.intent = Intent::Manual(Spp::Balanced);
        snapshot.effective_tier = Spp::Balanced;
        snapshot.turbo = Turbo::On;
        assert_eq!(
            snapshot.lever(),
            (0, "balance_performance"),
            "tier 3 + manual on pins no_turbo=0"
        );
        snapshot.turbo = Turbo::Off;
        assert_eq!(snapshot.lever(), (1, "balance_performance"));

        snapshot.intent = Intent::Auto;
        for turbo in [Turbo::On, Turbo::Off] {
            snapshot.turbo = turbo;
            assert_eq!(
                snapshot.lever(),
                (0, "balance_performance"),
                "tier auto ignores the saved manual {turbo:?}; balanced on AC opens turbo"
            );
        }
        snapshot.effective_tier = Spp::Performance;
        assert_eq!(
            snapshot.lever(),
            (0, "performance"),
            "tier auto lets the effective performance tier unlock turbo"
        );
        snapshot.effective_tier = Spp::PowerSaver;
        assert_eq!(snapshot.lever(), (1, "power"));
    }

    /// TASKS r66 T73: an unknown AC state must not produce the performance lever
    /// (`no_turbo=0` + `epp=performance`) just because `None` used to read as AC. The control
    /// path is conservative; the field itself still reports unknown.
    #[test]
    fn an_unknown_ac_state_never_yields_the_performance_lever() {
        let mut snapshot = bare_snapshot();
        assert_eq!(snapshot.on_ac, None, "the display keeps the three-state");
        assert_eq!(
            snapshot.lever(),
            (1, "power"),
            "unknown -> the battery lever"
        );
        snapshot.on_ac = Some(true);
        assert_eq!(
            snapshot.lever(),
            (0, "performance"),
            "a known AC still works"
        );
        snapshot.on_ac = Some(false);
        assert_eq!(snapshot.lever(), (1, "power"));
    }

    #[test]
    fn the_charger_is_found_by_type_not_by_its_directory_name() {
        let supply = |name: &str, kind: &str, online: Option<&str>| {
            (name.to_owned(), kind.to_owned(), online.map(str::to_owned))
        };
        // The production shape: `type=Mains` (the machine's AC node is in fact named AC, but
        // a rename must not change the answer).
        assert_eq!(
            on_battery_from([supply("AC", "Mains", Some("1\n"))]),
            Some(false)
        );
        assert_eq!(
            on_battery_from([supply("ADP1", "Mains", Some("0\n"))]),
            Some(true)
        );
        // No Mains type: fall back to the historical names, not to every node.
        assert_eq!(
            on_battery_from([
                supply("BAT1", "Battery", None),
                supply("ACAD", "Unknown", Some("0"))
            ]),
            Some(true)
        );
        // A battery and no adapter: it must be running on it.
        assert_eq!(
            on_battery_from([supply("BAT1", "Battery", None)]),
            Some(true)
        );
        // Nothing that looks like a power supply: unknown, never a guess.
        assert_eq!(on_battery_from([]), None);
        // An unreadable `online` is unknown, even when the name matches.
        assert_eq!(
            on_battery_from([
                supply("BAT1", "Battery", None),
                supply("ADP1", "Mains", None)
            ]),
            None
        );
        // A battery's `online` never stands in for the adapter's (BAT1 reports 0 while
        // discharging on some firmware, and 1 while charging on others).
        assert_eq!(
            on_battery_from([
                supply("BAT1", "Battery", Some("1")),
                supply("ADP1", "Mains", Some("1"))
            ]),
            Some(false)
        );
    }

    #[test]
    fn fan_source_is_three_state_and_rejects_garbage() {
        let read = |text: &str| PolicyRead::from_text(text);
        let boot = Some("boot");
        assert_eq!(
            classify_fan_source_read(PolicyRead::Missing, boot, Some(20), None).source,
            PolicySource::Missing
        );
        assert_eq!(
            classify_fan_source_read(read(""), boot, Some(20), None).source,
            PolicySource::Invalid
        );
        assert_eq!(
            classify_fan_source_read(read("source=nonsense"), boot, Some(20), None).source,
            PolicySource::Invalid
        );
        // TASKS S13: both stamps are required; a file without them is not evidence.
        let no_boottime = classify_fan_source_read(read("source=ec"), boot, Some(20), None);
        assert_eq!(no_boottime.source, PolicySource::Invalid);
        assert!(no_boottime.error.unwrap().contains("no boottime"));
        let no_boot_id =
            classify_fan_source_read(read("source=ec\nboottime=10"), boot, Some(20), None);
        assert_eq!(no_boot_id.source, PolicySource::Invalid);
        assert!(no_boot_id.error.unwrap().contains("no boot_id"));
        let bad = classify_fan_source_read(
            read("source=ec\nboottime=soon\nboot_id=boot"),
            boot,
            Some(20),
            None,
        );
        assert_eq!(bad.source, PolicySource::Invalid);
        assert!(bad.error.unwrap().contains("bad boottime"));

        let valid = classify_fan_source_read(
            read("source=ec\nboottime=10\nboot_id=boot"),
            boot,
            Some(20),
            None,
        );
        assert_eq!(valid.value.as_deref(), Some("ec"));
        assert_eq!(valid.source, PolicySource::File);

        // A stamp from the future is stale, not corrupt.
        let future = classify_fan_source_read(
            read("source=ec\nboottime=999\nboot_id=boot"),
            boot,
            Some(20),
            None,
        );
        assert_eq!(future.source, PolicySource::Missing);
        assert_eq!(future.value, None);

        // TASKS S9: another boot is not this boot, however plausible the stamp.
        let other = classify_fan_source_read(
            read("source=continuous\nboottime=10\nboot_id=old"),
            boot,
            Some(20),
            None,
        );
        assert_eq!(other.source, PolicySource::Missing);
        assert_eq!(other.value, None);

        // TASKS S9: a file the writer stopped refreshing is `unknown`, not a live claim.
        let stale = classify_fan_source_read(
            read("source=continuous\nboottime=10\nboot_id=boot"),
            boot,
            Some(1000),
            Some(FAN_SOURCE_MAX_AGE_S),
        );
        assert_eq!(stale.source, PolicySource::Missing);
        let fresh = classify_fan_source_read(
            read("source=continuous\nboottime=900\nboot_id=boot"),
            boot,
            Some(1000),
            Some(FAN_SOURCE_MAX_AGE_S),
        );
        assert_eq!(fresh.source, PolicySource::File);
    }

    /// Round 27 S2: the pre-round-27 file (`applied=ok|error` only) must still parse, and the
    /// new `delegated` word must be distinct from `ok`.
    #[test]
    fn the_epp_applied_file_accepts_old_and_new_words() {
        let (status, turbo, epp) = parse_epp_applied("applied=ok\nno_turbo=1\nepp=power\n");
        assert_eq!(status, Some(EppApplied::Ok));
        assert_eq!(turbo.as_deref(), Some("1"));
        assert_eq!(epp.as_deref(), Some("power"));
        let (status, _, _) = parse_epp_applied("applied=error\n");
        assert_eq!(status, Some(EppApplied::Error));
        let (status, _, _) = parse_epp_applied("applied=delegated\nno_turbo=0\nepp=performance\n");
        assert_eq!(status, Some(EppApplied::Delegated));
        let (status, _, _) = parse_epp_applied("applied=nonsense\n");
        assert_eq!(status, None);
    }
}
