//! Optional M4 strong-typed protocol (DESIGN.md §4.7).
//!
//! Only the recommended landing point (M1–M3) is deployed; these types exist so
//! `nagi-hw`, should it ever be built, shares one contract with the CLI.

use nagi_core::{Curve, Event, Spp};
use serde::de::{self, DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A fan speed percentage. Construction validates the 0–100 range, so an
/// out-of-range value cannot be represented (`make illegal states
/// unrepresentable`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct FanSpeed(u8);

/// Why a fan speed was rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
#[error("fan speed {0} is out of range (expected 0–100)")]
pub struct FanSpeedOutOfRange(pub u8);

impl TryFrom<u8> for FanSpeed {
    type Error = FanSpeedOutOfRange;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value <= 100 {
            Ok(Self(value))
        } else {
            Err(FanSpeedOutOfRange(value))
        }
    }
}

impl From<FanSpeed> for u8 {
    fn from(value: FanSpeed) -> Self {
        value.0
    }
}

impl FanSpeed {
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// A request to the (M4) executor.
///
/// `Serialize` is a plain internally-tagged enum; `Deserialize` is hand-written
/// so unknown fields are rejected (serde's `deny_unknown_fields` is not honored
/// for internally-tagged enums). Protocol drift must fail loudly, never be
/// silently ignored (DESIGN.md §4.7, §10.1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "command", rename_all = "kebab-case")]
pub enum Request {
    Status,
    SetFanProfile { name: Curve },
    ReleaseFanSpeed,
    SetFanSpeed { value: FanSpeed },
    PowerModes,
    FanProfiles,
    ApplySystemPowerProfile { spp: Spp },
    Reset,
    Resume,
}

fn ensure_keys<E: de::Error>(
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), E> {
    for key in obj.keys() {
        if key != "command" && !allowed.contains(&key.as_str()) {
            return Err(E::custom(format!("unknown field {key:?} for this command")));
        }
    }
    Ok(())
}

fn field<T: DeserializeOwned, E: de::Error>(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<T, E> {
    let value = obj
        .get(key)
        .cloned()
        .ok_or_else(|| E::custom(format!("missing field {key:?}")))?;
    serde_json::from_value(value).map_err(E::custom)
}

impl<'de> Deserialize<'de> for Request {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(d)?;
        let obj = value
            .as_object()
            .ok_or_else(|| de::Error::custom("request must be a JSON object"))?;
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| de::Error::custom("missing string field \"command\""))?;
        let request = match command {
            "status" => {
                ensure_keys(obj, &[])?;
                Request::Status
            }
            "set-fan-profile" => {
                ensure_keys(obj, &["name"])?;
                Request::SetFanProfile {
                    name: field(obj, "name")?,
                }
            }
            "release-fan-speed" => {
                ensure_keys(obj, &[])?;
                Request::ReleaseFanSpeed
            }
            "set-fan-speed" => {
                ensure_keys(obj, &["value"])?;
                Request::SetFanSpeed {
                    value: field(obj, "value")?,
                }
            }
            "power-modes" => {
                ensure_keys(obj, &[])?;
                Request::PowerModes
            }
            "fan-profiles" => {
                ensure_keys(obj, &[])?;
                Request::FanProfiles
            }
            "apply-system-power-profile" => {
                ensure_keys(obj, &["spp"])?;
                Request::ApplySystemPowerProfile {
                    spp: field(obj, "spp")?,
                }
            }
            "reset" => {
                ensure_keys(obj, &[])?;
                Request::Reset
            }
            "resume" => {
                ensure_keys(obj, &[])?;
                Request::Resume
            }
            other => return Err(de::Error::custom(format!("unknown command {other:?}"))),
        };
        Ok(request)
    }
}

/// A server push. Wraps the shared [`Event`] so there is exactly one event
/// enum in the system (DESIGN.md §4.7).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "push")]
pub enum Push {
    Event(Event),
}
