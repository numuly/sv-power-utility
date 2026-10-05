//! The M1–M3 legacy JSON protocol adapter.
//!
//! Wire shape (upstream `panafanpwrd`):
//!
//! * request: one JSON object per line, `{"command": "...", ...}`.
//! * response: one JSON object, `{"ok": bool, "item": str?, "value": any?, "note": str?}`.
//!
//! The original governor parsed `status.value` with ad-hoc `isinstance` checks.
//! Here every parse goes through these functions, which return typed
//! [`nagi_core::Observed`] values and never panic on protocol drift.

use nagi_core::{Curve, NonZeroU16, Observed, Spp};
use serde::Serialize;
use serde_json::Value;

/// A command the governor/CLI can send on the legacy socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "command", rename_all = "kebab-case")]
pub enum ClientCommand {
    Status,
    FanSpeed { value: u8 },
    FanProfile { name: Curve },
    PowerModes,
    FanProfiles,
    PowerMode { name: String },
    ApplySystemPowerProfile { profile: Spp },
    Reset,
    Resume,
}

/// Decoded legacy response envelope.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct LegacyResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub item: Option<String>,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(default)]
    pub note: Option<String>,
}

/// Parse the executor's *claim* about the current curve from `status.value`.
///
/// Ported from Python `profile_of` (DESIGN.md §4.3, erratum B1/B3):
/// only `auto:<curve>` is a curve claim; bare `auto` and `override:0` are
/// `Unknown`; a positive `override:<n>` is `Manual`.
#[must_use]
pub fn parse_observed(value: &Value) -> Observed {
    let Some(fan) = value.get("fan").and_then(Value::as_str) else {
        return Observed::Unknown;
    };
    if let Some(name) = fan.strip_prefix("auto:") {
        return match name {
            "quiet" => Observed::Quiet,
            "cool" => Observed::Cool,
            _ => Observed::Unknown,
        };
    }
    if fan == "auto" {
        return Observed::Unknown;
    }
    if let Some(rest) = fan.strip_prefix("override") {
        // `override:<n>` (n > 0) is manual; `override`, `override:`, `override:0`
        // are all "not manual" -> Unknown (B3). Non-numeric drift also maps to
        // Unknown, which is the safe direction: it forces a reconcile.
        let n = rest.strip_prefix(':').unwrap_or("");
        return match n.parse::<NonZeroU16>() {
            Ok(speed) => Observed::Manual(speed),
            Err(_) => Observed::Unknown,
        };
    }
    Observed::Unknown
}

/// Parse the active system power profile, if present and recognised.
#[must_use]
pub fn parse_spp(value: &Value) -> Option<Spp> {
    match value.get("system_power_profile").and_then(Value::as_str) {
        Some("performance") => Some(Spp::Performance),
        Some("balanced") => Some(Spp::Balanced),
        Some("power-saver") => Some(Spp::PowerSaver),
        _ => None,
    }
}

/// Handshake: does `status.value` still have the shape the governor depends on?
///
/// Ported from Python `check_protocol`. Failing this must stop the governor
/// loudly rather than let it silently drive the wrong curve.
pub fn check_protocol(value: &Value) -> Result<(), String> {
    let Some(obj) = value.as_object() else {
        return Err("status.value is not a JSON object".into());
    };
    let Some(fan) = obj.get("fan") else {
        return Err("status.value.fan missing".into());
    };
    let Some(fan) = fan.as_str() else {
        return Err("status.value.fan is not a string".into());
    };
    let fan_ok = fan == "auto" || fan.starts_with("auto:") || fan.starts_with("override");
    if !fan_ok {
        return Err(format!("unexpected status.value.fan={fan:?}"));
    }
    if let Some(pc) = obj.get("profile_config") {
        if !pc.is_object() {
            return Err("status.value.profile_config is not an object".into());
        }
    }
    Ok(())
}

/// Safety precondition: every configured system power profile must pin a
/// `fan_profile`, else a switch lets firmware REFM overwrite EC 0x79.
///
/// Returns `(covered, missing_profiles)`. `missing` is sorted for determinism.
#[must_use]
pub fn check_fan_profile_covers_profiles(value: &Value) -> (bool, Vec<String>) {
    let Some(pc) = value.get("profile_config").and_then(Value::as_object) else {
        return (false, Vec::new());
    };
    if pc.is_empty() {
        return (false, Vec::new());
    }
    let mut missing: Vec<String> = pc
        .iter()
        .filter(|(_, act)| {
            act.as_object()
                .and_then(|o| o.get("fan_profile"))
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        })
        .map(|(sp, _)| sp.clone())
        .collect();
    missing.sort();
    (missing.is_empty(), missing)
}

/// A stable fingerprint of the safety-relevant part of `status.value`
/// (`profile_config`), used to re-run the self-check when config changes.
#[must_use]
pub fn status_fingerprint(value: &Value) -> String {
    let pc = value.get("profile_config").cloned().unwrap_or(Value::Null);
    serde_json::to_string(&pc).unwrap_or_else(|_| "null".into())
}
