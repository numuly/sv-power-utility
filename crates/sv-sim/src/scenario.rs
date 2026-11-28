//! Scenario files: a deliberately tiny TOML subset.
//!
//! The offline registry has no TOML crate, and the scenario language is a handful of scalar
//! keys plus `[[events]]`/`[[assert]]` tables (task book §4.2). This parser accepts exactly
//! that subset — `key = value`, `[init]`, `[[events]]`, `[[assert]]`, comments — and rejects
//! anything else with a line number, so a typo cannot silently produce a scenario that asserts
//! nothing.
//!
//! It is **not** a general TOML parser: no arrays, no inline tables, no dotted keys.

use std::fmt;

/// One scenario event.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub at: Option<u64>,
    /// `load`, `sensor_loss`, `ec_refuse`, `suspend`, `ac_off`, `ac_on`, `ppd`,
    /// `firmware_move`, `manual_fan`.
    pub kind: String,
    /// Load in watts (`load`).
    pub watts: Option<f64>,
    /// How long an `ec_refuse`/`sensor_loss` lasts, seconds.
    pub seconds: Option<u64>,
}

/// One assertion, evaluated after the run.
#[derive(Clone, Debug, PartialEq)]
pub struct Assert {
    /// When set, the value assertions look at the sample at (or immediately after) this time.
    pub at: Option<u64>,
    /// TASKS r139 S3: how long after `at` a `*_after` assertion may wait for the expected
    /// state. Unset = 10 s. A correction that only lands later must FAIL: "happens at some
    /// point" was how a 60 s delay passed the claim-mismatch trace.
    pub within: Option<u64>,
    pub kind: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub text: Option<String>,
}

/// Initial machine state.
#[derive(Clone, Debug, PartialEq)]
pub struct Init {
    pub ac: bool,
    pub mode: String,
    pub tier: String,
    pub fan_continuous: bool,
    pub pl_per_tier: bool,
    /// TASKS r141 S4: the CPU-busy sample the governor sees. `None` (default) = the sim has
    /// no sampler, which keeps the 0xFF staging gate closed exactly as before; a vendor
    /// scenario sets it so the busy gate can open.
    pub busy_pct: Option<u8>,
    /// TASKS r154: how many cores are >50 % busy (the sim is an 8-CPU machine).
    pub busy_cores: Option<u8>,
    /// TASKS r141 S4: enable the 0xFF vendor path (the shipped config deliberately has it
    /// off, so only scenarios that model it turn it on).
    pub vendor_perf: bool,
}

impl Default for Init {
    fn default() -> Self {
        Self {
            ac: true,
            mode: "sv".to_owned(),
            tier: "balanced".to_owned(),
            fan_continuous: true,
            pl_per_tier: false,
            busy_pct: None,
            busy_cores: None,
            vendor_perf: false,
        }
    }
}

/// A parsed scenario.
#[derive(Clone, Debug, PartialEq)]
pub struct Scenario {
    pub duration: u64,
    pub ambient_c: f64,
    pub init: Init,
    pub events: Vec<Event>,
    pub asserts: Vec<Assert>,
}

impl Default for Scenario {
    fn default() -> Self {
        Self {
            duration: 1200,
            ambient_c: 25.0,
            init: Init::default(),
            events: Vec::new(),
            asserts: Vec::new(),
        }
    }
}

/// A parse failure, always carrying the source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Root,
    Init,
    Event(usize),
    Assert(usize),
}

/// Parse a scenario document.
///
/// # Errors
/// Returns [`ParseError`] for an unknown key, a malformed value or a missing required field.
pub fn parse(text: &str) -> Result<Scenario, ParseError> {
    let mut scenario = Scenario::default();
    let mut section = Section::Root;
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = strip_comment(trimmed);
        let err = |message: &str| ParseError {
            line,
            message: message.to_owned(),
        };
        match trimmed {
            "[init]" => {
                section = Section::Init;
                continue;
            }
            "[[events]]" => {
                scenario.events.push(Event {
                    at: None,
                    kind: String::new(),
                    watts: None,
                    seconds: None,
                });
                section = Section::Event(scenario.events.len() - 1);
                continue;
            }
            "[[assert]]" => {
                scenario.asserts.push(Assert {
                    at: None,
                    within: None,
                    kind: String::new(),
                    min: None,
                    max: None,
                    text: None,
                });
                section = Section::Assert(scenario.asserts.len() - 1);
                continue;
            }
            _ => {}
        }
        let Some((key, raw_value)) = trimmed.split_once('=') else {
            return Err(err("expected `key = value`, a section header or a comment"));
        };
        let key = key.trim();
        let value =
            Value::parse(raw_value.trim()).map_err(|message| err(&format!("{key}: {message}")))?;
        match section {
            Section::Root => match key {
                "duration" => {
                    scenario.duration = value
                        .as_u64()
                        .ok_or_else(|| err("duration must be a positive integer"))?
                }
                "ambient_c" => {
                    scenario.ambient_c = value
                        .as_f64()
                        .ok_or_else(|| err("ambient_c must be a number"))?
                }
                _ => return Err(err(&format!("unknown top-level key `{key}`"))),
            },
            Section::Init => {
                let init = &mut scenario.init;
                match key {
                    "ac" => init.ac = value.as_bool().ok_or_else(|| err("ac must be a boolean"))?,
                    "mode" => {
                        init.mode = value
                            .as_str()
                            .ok_or_else(|| err("mode must be a string"))?
                            .to_owned()
                    }
                    "tier" => {
                        init.tier = value
                            .as_str()
                            .ok_or_else(|| err("tier must be a string"))?
                            .to_owned()
                    }
                    "fan_continuous" => {
                        init.fan_continuous = value
                            .as_bool()
                            .ok_or_else(|| err("fan_continuous must be a boolean"))?
                    }
                    "pl_per_tier" => {
                        init.pl_per_tier = value
                            .as_bool()
                            .ok_or_else(|| err("pl_per_tier must be a boolean"))?
                    }
                    "vendor_perf" => {
                        init.vendor_perf = value
                            .as_bool()
                            .ok_or_else(|| err("vendor_perf must be a boolean"))?
                    }
                    "busy_pct" => {
                        let pct = value
                            .as_u64()
                            .ok_or_else(|| err("busy_pct must be an integer"))?;
                        if pct > 100 {
                            return Err(err("busy_pct must be 0-100"));
                        }
                        init.busy_pct = Some(pct as u8);
                    }
                    "busy_cores" => {
                        let cores = value
                            .as_u64()
                            .ok_or_else(|| err("busy_cores must be an integer"))?;
                        if cores > 8 {
                            return Err(err("busy_cores must be 0-8"));
                        }
                        init.busy_cores = Some(cores as u8);
                    }
                    _ => return Err(err(&format!("unknown [init] key `{key}`"))),
                }
            }
            Section::Event(i) => {
                let event = &mut scenario.events[i];
                match key {
                    "at" => {
                        event.at = Some(
                            value
                                .as_u64()
                                .ok_or_else(|| err("at must be a non-negative integer"))?,
                        )
                    }
                    "kind" => {
                        event.kind = value
                            .as_str()
                            .ok_or_else(|| err("kind must be a string"))?
                            .to_owned()
                    }
                    "watts" => {
                        event.watts = Some(
                            value
                                .as_f64()
                                .ok_or_else(|| err("watts must be a number"))?,
                        )
                    }
                    "seconds" => {
                        event.seconds = Some(
                            value
                                .as_u64()
                                .ok_or_else(|| err("seconds must be a non-negative integer"))?,
                        )
                    }
                    _ => return Err(err(&format!("unknown [[events]] key `{key}`"))),
                }
            }
            Section::Assert(i) => {
                let assert = &mut scenario.asserts[i];
                match key {
                    "at" => {
                        assert.at = Some(
                            value
                                .as_u64()
                                .ok_or_else(|| err("at must be a non-negative integer"))?,
                        )
                    }
                    "kind" => {
                        assert.kind = value
                            .as_str()
                            .ok_or_else(|| err("kind must be a string"))?
                            .to_owned()
                    }
                    "within" => {
                        assert.within = Some(
                            value
                                .as_u64()
                                .ok_or_else(|| err("within must be a non-negative integer"))?,
                        )
                    }
                    "min" => {
                        assert.min =
                            Some(value.as_f64().ok_or_else(|| err("min must be a number"))?)
                    }
                    "max" => {
                        assert.max =
                            Some(value.as_f64().ok_or_else(|| err("max must be a number"))?)
                    }
                    "text" => {
                        assert.text = Some(
                            value
                                .as_str()
                                .ok_or_else(|| err("text must be a string"))?
                                .to_owned(),
                        )
                    }
                    _ => return Err(err(&format!("unknown [[assert]] key `{key}`"))),
                }
            }
        }
    }

    for (i, event) in scenario.events.iter().enumerate() {
        if event.kind.is_empty() {
            return Err(ParseError {
                line: 0,
                message: format!("events[{i}] has no kind"),
            });
        }
        if event.at.is_none() {
            return Err(ParseError {
                line: 0,
                message: format!("events[{i}] has no at"),
            });
        }
    }
    for (i, assert) in scenario.asserts.iter().enumerate() {
        if assert.kind.is_empty() {
            return Err(ParseError {
                line: 0,
                message: format!("assert[{i}] has no kind"),
            });
        }
    }
    if scenario.duration == 0 {
        return Err(ParseError {
            line: 0,
            message: "duration must be > 0".to_owned(),
        });
    }
    Ok(scenario)
}

/// Cut a `#` comment that is outside a quoted string.
fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => in_string = !in_string,
            '#' if !in_string => return line[..index].trim_end(),
            _ => {}
        }
    }
    line
}

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

impl Value {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("missing value".to_owned());
        }
        if let Some(rest) = raw.strip_prefix('"') {
            let Some(body) = rest.strip_suffix('"') else {
                return Err("unterminated string".to_owned());
            };
            if body.contains('"') {
                return Err("embedded quotes are not supported".to_owned());
            }
            return Ok(Self::Str(body.to_owned()));
        }
        match raw {
            "true" => return Ok(Self::Bool(true)),
            "false" => return Ok(Self::Bool(false)),
            _ => {}
        }
        if let Ok(value) = raw.parse::<i64>() {
            return Ok(Self::Int(value));
        }
        raw.parse::<f64>()
            .map(Self::Float)
            .map_err(|_| format!("not a number, boolean or quoted string: {raw:?}"))
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Int(v) if *v >= 0 => u64::try_from(*v).ok(),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(v) => Some(*v as f64),
            Self::Float(v) => Some(*v),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(v) => Some(v),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
duration = 1200
ambient_c = 25
[init]
ac = true
mode = "sv"
tier = "performance"
fan_continuous = true

[[events]]
at = 60
kind = "load"
watts = 25

[[events]]
at = 900
kind = "load"
watts = 0

[[assert]]
at = 600
kind = "duty_between"
min = 20
max = 100

[[assert]]
kind = "journal_not_contains"
text = "trust lost"
"#;

    #[test]
    fn parses_the_task_book_example() {
        let s = parse(EXAMPLE).expect("example must parse");
        assert_eq!(s.duration, 1200);
        assert_eq!(s.ambient_c, 25.0);
        assert!(s.init.ac);
        assert_eq!(s.init.tier, "performance");
        assert_eq!(s.events.len(), 2);
        assert_eq!(s.events[0].kind, "load");
        assert_eq!(s.events[0].at, Some(60));
        assert_eq!(s.events[0].watts, Some(25.0));
        assert_eq!(s.asserts.len(), 2);
        assert_eq!(s.asserts[0].at, Some(600));
        assert_eq!(s.asserts[1].text.as_deref(), Some("trust lost"));
    }

    #[test]
    fn a_typo_is_an_error_with_a_line_number() {
        let err =
            parse("duration = 10\n[init]\nmode = \"sv\"\nac = maybe\n").expect_err("must fail");
        assert_eq!(err.line, 4);
        assert!(err.message.contains("ac"), "{err}");
        assert!(parse("duration = 10\nnoise = 1\n").is_err());
        assert!(parse("[[events]]\nat = 1\n").is_err(), "missing kind");
        assert!(parse("duration = 0\n").is_err());
    }

    #[test]
    fn unknown_sections_and_keys_are_rejected() {
        assert!(parse("duration = 10\n[other]\nx = 1\n").is_err());
        assert!(parse("duration = 10\n[init]\nfan_continuos = true\n").is_err());
        assert!(parse("duration = 10\n[[events]]\nkind = \"load\"\nwatts = 5\n").is_err());
    }

    #[test]
    fn a_comment_is_ignored() {
        let s = parse("# top\nduration = 10 # not inline\n").expect("comment");
        assert_eq!(s.duration, 10);
    }
}
