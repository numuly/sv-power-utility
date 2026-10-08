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
    SetFanProfile {
        name: Curve,
    },
    ReleaseFanSpeed,
    SetFanSpeed {
        value: FanSpeed,
    },
    PowerModes,
    FanProfiles,
    ApplySystemPowerProfile {
        spp: Spp,
    },
    Reset,
    Resume,
    /// Read-only EC telemetry (`ROADMAP §8`): `EC50` temperatures, the EC0 AML
    /// state variables, and the root-scope `\PWRS`/`\S0IX` flags.
    State,
    /// Guarded custom power limits (`ROADMAP §9`). Carried as raw watts on purpose:
    /// the privileged side re-validates the envelope and **refuses with a reason**
    /// rather than clamping, so an out-of-range pair must be representable in order
    /// to be refused explicitly (DESIGN.md §4.7; sv1-spec v1 §10).
    SetPowerLimits {
        pl1: u8,
        pl2: u8,
    },
    /// Hand `0xCA/0xCB` back to the firmware's own table.
    ///
    /// Added because `set-power-limits` has no inverse in the deployed Python's semantics:
    /// `reset` and a mode change both RE-ASSERT the cap (a SEPL re-derive must be followed by
    /// a rewrite), so without this a client can set a cap and never drop it. Additive on
    /// purpose -- every Python-era command keeps its exact behaviour.
    ClearPowerLimits,
}

/// One system power profile's fan configuration, as `Reply::Status` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileFanConfig {
    /// The curve this profile pins. `None`/empty is the dangerous case the governor warns
    /// about: on a switch the firmware's REFM pass overwrites `0x79`.
    #[serde(default)]
    pub fan_profile: Option<String>,
}

/// The custom power limits in force, as `Reply::Status` reports them.
///
/// Both are the value written to `0xCA`/`0xCB`; `min(pl1, pl2)` is what governs the steady
/// state (sv1-spec §3), so a client that shows only one of them can mislead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitsInForce {
    pub pl1: u8,
    pub pl2: u8,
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
            "state" => {
                ensure_keys(obj, &[])?;
                Request::State
            }
            "set-power-limits" => {
                ensure_keys(obj, &["pl1", "pl2"])?;
                Request::SetPowerLimits {
                    pl1: field(obj, "pl1")?,
                    pl2: field(obj, "pl2")?,
                }
            }
            "clear-power-limits" => Request::ClearPowerLimits,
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

/// A typed reply (M4).
///
/// The M1–M3 bridge answers with the legacy `{ok,item,value,note}` envelope;
/// this is the shape the *fused* system speaks (criterion E1). Every refusal
/// carries a reason, and the wording is deliberately the same sentence the
/// privileged side produces, so an operator reading either log sees one story.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "kebab-case")]
pub enum Reply {
    /// The actions were performed. Whether the EC *honoured* them is a separate
    /// question: the control registers are write-only (DESIGN.md §4.3/B1).
    Ack,
    /// **Shadow mode**: the plan was decided but **not** executed.
    ///
    /// Carries the exact rendered payloads it would have written, because the whole
    /// point of the shadow phase (DESIGN.md §13.5 step 1) is comparing what the Rust
    /// executor *would* do against what the live Python executor *does*. An `Ack`
    /// cannot express that distinction, and a silent one would be worse.
    Shadow { planned: Vec<String> },
    /// Read-only telemetry, assembled from the read actions' results.
    State { state: crate::EcState },
    /// Who the responder is, and whether it owns the EC.
    ///
    /// During the shadow phase (DESIGN §13.5 step 1) this must answer
    /// `authoritative: false`: the Rust executor is deciding, but the deployed
    /// Python executor is still the only writer. A status that could not express
    /// that would be actively misleading.
    Status {
        mode: String,
        authoritative: bool,
        /// The system profile the PPD observer last read (DESIGN §13.4).
        ///
        /// `None` means PPD is not enabled in this build/run -- not "no profile".
        ppd: Option<String>,
        /// Why the last PPD read failed, if it did. Kept separate from `ppd` so a
        /// broken bus cannot masquerade as "PPD absent".
        ppd_error: Option<String>,
        /// The executor's **claim** about the EC's fan state, in the exact vocabulary the
        /// governor parses (`legacy::parse_observed`): `auto:<curve>`, `override:<n>`, or
        /// bare `auto`. The governor's reconcile loop reads nothing else from status, so
        /// without this field the typed contract cannot replace the legacy one -- and a
        /// claim that is *guessed* rather than tracked would be worse than none.
        fan: String,
        /// Every configured system power profile and the fan profile it pins.
        ///
        /// Carries a **safety precondition**, not just a fingerprint: a profile with no
        /// `fan_profile` lets firmware REFM overwrite `0x79` on a profile switch
        /// (`legacy::check_fan_profile_covers_profiles`).
        profile_config: std::collections::BTreeMap<String, ProfileFanConfig>,
        /// The custom power limits **currently in force**, or `None` when the firmware's
        /// own table governs `0xCA/0xCB`.
        ///
        /// Absent until now, which meant no client could show the cap it had set -- the GUI
        /// exposed the gap: a panel with a "PL W" control and no way to say what is actually
        /// in force invites the operator to guess, or to set it again from memory.
        limits: Option<LimitsInForce>,
        /// The power mode **this executor last applied**: `perf` or `eco`.
        ///
        /// Distinct from `ppd`, which is what power-profiles-daemon reports -- the executor
        /// follows PPD at startup but a client can apply a mode directly, and then the two
        /// disagree. Reporting the applied one is what lets a UI show what is in force.
        power_mode: Option<String>,
        /// Package power in watts, measured by the executor from RAPL.
        ///
        /// Measured there rather than in the client because `energy_uj` is `0400 root:root`:
        /// an unprivileged UI cannot read it at all. A rate needs two samples and a time
        /// delta, which a long-lived process has and a one-shot client does not.
        power_watts: Option<f64>,
    },
    /// A name -> description table (power modes, fan profiles).
    Table {
        entries: std::collections::BTreeMap<String, String>,
    },
    /// Refused, with the reason. Never silent, and never a clamp.
    Refused { note: String },
}
