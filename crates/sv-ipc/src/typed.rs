//! The strong-typed protocol `sv`, `sv-hw` and `sv-tray` share over
//! `/run/sv/control.sock` (DESIGN.md §4.7).

use serde::de::{self, DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sv_core::{Curve, Spp};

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

/// A request to the executor.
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
    /// **One instant, one round trip**: the status and the EC telemetry together (round-20 P5).
    ///
    /// `Status` and `State` remain separate, unchanged requests; this one only removes the
    /// second round trip (and the torn read between the two) for clients that need both. The
    /// reply's `status`/`state` fields have exactly the shapes of the old replies.
    Snapshot,
    /// The governor's LEAN read (round 26 S12): the 5 EC temperatures plus `CEFM`/`EPLE`.
    ///
    /// `Snapshot` also reads `PEN1`/`PEN2` and the root flags, which the governor never uses.
    /// The reply is the same `Snapshot` shape (with the unread fields absent), so an older
    /// executor simply refuses it and the client falls back to `Snapshot`.
    StateTelemetry,
    /// The tray/soak read (round 29 E3): the FULL status plus the governor's lean state (5
    /// temperatures + `CEFM`/`EPLE` = 7 EC reads instead of 11).
    ///
    /// Additive: an older executor refuses the unknown command and the client falls back to
    /// `Snapshot`. The reply is the same `Snapshot` shape, with the unread fields absent.
    SnapshotLean,
    /// Guarded custom power limits (`ROADMAP §9`). Carried as raw watts on purpose:
    /// the privileged side re-validates the envelope and **refuses with a reason**
    /// rather than clamping, so an out-of-range pair must be representable in order
    /// to be refused explicitly (DESIGN.md §4.7; sv-spec v1 §10).
    SetPowerLimits {
        pl1: u8,
        pl2: u8,
    },
    /// Hand `0xCA/0xCB` back to the firmware's own table, re-asserting `curve` as the durable
    /// fan policy (TASKS S1).
    ///
    /// Added because `set-power-limits` has no inverse in the deployed Python's semantics:
    /// `reset` and a mode change both RE-ASSERT the cap (a SEPL re-derive must be followed by
    /// a rewrite), so without this a client can set a cap and never drop it. Additive on
    /// purpose -- every Python-era command keeps its exact behaviour.
    ///
    /// `curve: None` keeps whatever curve the executor is already re-asserting (the CLI's
    /// `sv pl --clear`); `Some(Cool)` is what `mode=system` sends, so handing the registers
    /// back can never leave the machine on the quieter curve. Omitted on the wire when
    /// `None`, so an older peer sees exactly the request it always did.
    ClearPowerLimits {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        curve: Option<Curve>,
    },
    /// Pin the durable fan policy to `CEFM=0` (OWNERSHIP.md §2.3): the firmware then re-derives
    /// `0x79` to `0x00` (cool) on every `WAK`/`SEFM`, so the worst case after any re-derivation
    /// is the safe curve. `SEPL` is deliberately NOT touched (a `SEPL(0)` re-derive would set
    /// `EPLE=0` -> the firmware's `0xFF` unlimited PL). The caller re-applies its own curve and
    /// custom limits afterwards through the normal paths.
    PinDurableCurve,
}

/// One system power profile's fan configuration, as `Reply::Status` reports it.
///
/// Defined in `sv-core::observe` beside [`sv_core::observe::StatusView`] (the governor's
/// reduced view uses the same shape); re-exported here so the wire-type path is unchanged.
pub use sv_core::observe::ProfileFanConfig;

/// The custom power limits in force, as `Reply::Status` reports them.
///
/// Both are the value written to `0xCA`/`0xCB`; `min(pl1, pl2)` is what governs the steady
/// state (sv-spec §3), so a client that shows only one of them can mislead.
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
            "snapshot" => {
                ensure_keys(obj, &[])?;
                Request::Snapshot
            }
            "state-telemetry" => {
                ensure_keys(obj, &[])?;
                Request::StateTelemetry
            }
            "snapshot-lean" => {
                ensure_keys(obj, &[])?;
                Request::SnapshotLean
            }
            "set-power-limits" => {
                ensure_keys(obj, &["pl1", "pl2"])?;
                Request::SetPowerLimits {
                    pl1: field(obj, "pl1")?,
                    pl2: field(obj, "pl2")?,
                }
            }
            "clear-power-limits" => {
                ensure_keys(obj, &["curve"])?;
                Request::ClearPowerLimits {
                    curve: match obj.get("curve") {
                        None => None,
                        Some(value) => {
                            Some(serde_json::from_value(value.clone()).map_err(de::Error::custom)?)
                        }
                    },
                }
            }
            "pin-durable-curve" => {
                ensure_keys(obj, &[])?;
                Request::PinDurableCurve
            }
            other => return Err(de::Error::custom(format!("unknown command {other:?}"))),
        };
        Ok(request)
    }
}

/// A typed reply.
///
/// Every refusal carries a reason, and the wording is deliberately the same sentence the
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
    /// point of a shadow run is comparing what this executor *would* do against what the
    /// deployed executor (`sv-hw`, the only EC writer) actually does. (Historically the
    /// comparison was against the Python executor, retired.) An `Ack` cannot express that
    /// distinction, and a silent one would be worse.
    Shadow { planned: Vec<String> },
    /// Read-only telemetry, assembled from the read actions' results.
    State { state: crate::EcState },
    /// **One instant, one round trip**: a `Status` reply and a `State` reply taken under the
    /// same executor lock (round-20 P5). Both nested values keep their old wire shapes, so a
    /// client that understands `Status`/`State` can read them unchanged; `Status` and `State`
    /// themselves remain available to old clients.
    Snapshot {
        status: Box<Reply>,
        state: crate::EcState,
    },
    /// Who the responder is, and whether it owns the EC.
    ///
    /// `authoritative: false` means this responder is deciding but not writing. The deployed
    /// Rust executor (`sv-hw`) is the only EC writer; the historical migration note is that a
    /// shadow run used to coexist with the Python executor, which has since been retired. A
    /// status that could not express "not the writer" would still be misleading.
    Status {
        mode: String,
        authoritative: bool,
        /// **Legacy wire field: constant `None` in v2.** The executor no longer observes
        /// PPD (TASKS S6/F2); the field stays in the shape for wire compatibility. The
        /// current value is the unprivileged client's `ppd_local` (a `busctl` read; its
        /// failure is reported separately as `ppd_local_error`).
        ppd: Option<String>,
        /// Why the last PPD read failed. **Constant `None` in v2** for the same reason as
        /// `ppd`; read the client's `ppd_local_error` instead.
        ppd_error: Option<String>,
        /// The executor's **claim** about the EC's fan state, in the exact vocabulary the
        /// governor parses (`observe::parse_observed`): `auto:<curve>`, `override:<n>`, or
        /// bare `auto`. The governor's reconcile loop reads nothing else from status, so
        /// without this field the typed contract cannot replace the legacy one -- and a
        /// claim that is *guessed* rather than tracked would be worse than none.
        fan: String,
        /// Every configured system power profile and the fan profile it pins.
        ///
        /// Carries a **safety precondition**, not just a fingerprint: a profile with no
        /// `fan_profile` lets firmware REFM overwrite `0x79` on a profile switch
        /// (`observe::check_fan_profile_covers_profiles`).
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
        /// The PEAK package power inside the interval `power_watts` was averaged over, in watts
        /// (TASKS r233 S1, additive).
        ///
        /// `energy_uj` is a counter sampled once per request, so `power_watts` is a MEAN over
        /// the whole gap (5 s for a governor tick) and a 1-2 s vendor excursion to 22-28 W
        /// averages down to ~18 W. The executor keeps a 1 s RAPL sampler and reports the
        /// interval's maximum here, so the skin-trust domain guard can see the spike.
        /// `None` on an executor that predates the field, and on a window with no samples.
        #[serde(default)]
        power_peak_w: Option<f64>,
        /// The window `power_watts` was averaged over, in seconds (TASKS S4, F7).
        ///
        /// `energy_uj` is a cumulative counter, so every rate is an average since the previous
        /// sample. After a suspend that window is minutes; the number is still real, but it is
        /// not "current power", and a UI must be able to say so (`power 3.4 W (avg 240s)`).
        /// `None` when there is no rate (never sampled, a counter reset, or a window longer
        /// than the 300 s cap, which is refused and rebased).
        #[serde(default)]
        power_window_s: Option<f64>,
        /// The tier whose OS lever (EPP/turbo) is actually in force after the power-state rule
        /// (SV-TASKS §7.2): the user's tier on AC, but `power-saver` on battery, where the OS
        /// lever is forced to `no_turbo=1` + `epp=power` whatever the tier file says.
        ///
        /// Distinct from the tier FILE, which always keeps the user's choice -- this is what a
        /// UI should show so it does not display `performance` while EPP is forced to `power`.
        /// `None` when the tier cannot be read (truth-or-unknown, never a guess).
        effective_tier: Option<String>,
        /// Which power-limit regime the executor is in (TASKS r38 S1, additive):
        /// `envelope` = a tier value was written, `vendor` = the firmware's own 0xFF policy
        /// (`SEPL(0)`, no custom cap), `none` = cleared. `None` = an executor that predates the
        /// field (unknown, never "firmware default").
        #[serde(default)]
        pl_mode: Option<String>,
        /// Whether **this executor process** has confirmed a power limit at least once
        /// (TASKS S2, F3): a successful `SetPowerLimits` or `ClearPowerLimits` makes it true,
        /// a restart or a partial write makes it false.
        ///
        /// `limits: None` alone is ambiguous -- "no custom cap" and "I was just restarted and
        /// have not written one yet" looked the same, so a client printed `firmware default`
        /// while the EC still held the previous cap. `#[serde(default)]` keeps an old reply
        /// readable (an executor that predates the field is `unknown`).
        #[serde(default)]
        limits_known: bool,
    },
    /// A name -> description table (power modes, fan profiles).
    Table {
        entries: std::collections::BTreeMap<String, String>,
    },
    /// Refused, with the reason. Never silent, and never a clamp.
    Refused { note: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Request, serde_json::Error> {
        serde_json::from_str(s)
    }

    #[test]
    fn request_wire_shapes_are_stable() {
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#"{"command":"status"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::ClearPowerLimits { curve: None }).unwrap(),
            r#"{"command":"clear-power-limits"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::ClearPowerLimits {
                curve: Some(Curve::Cool)
            })
            .unwrap(),
            r#"{"command":"clear-power-limits","curve":"cool"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Snapshot).unwrap(),
            r#"{"command":"snapshot"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::StateTelemetry).unwrap(),
            r#"{"command":"state-telemetry"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::SnapshotLean).unwrap(),
            r#"{"command":"snapshot-lean"}"#
        );
        assert_eq!(
            parse(r#"{"command":"snapshot-lean"}"#).unwrap(),
            Request::SnapshotLean
        );
        assert_eq!(
            serde_json::to_string(&Request::SetPowerLimits { pl1: 6, pl2: 8 }).unwrap(),
            r#"{"command":"set-power-limits","pl1":6,"pl2":8}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::SetFanSpeed {
                value: FanSpeed::try_from(100).unwrap()
            })
            .unwrap(),
            r#"{"command":"set-fan-speed","value":100}"#
        );
    }

    #[test]
    fn request_round_trips() {
        let req = Request::SetFanSpeed {
            value: FanSpeed::try_from(60).unwrap(),
        };
        let text = serde_json::to_string(&req).unwrap();
        assert_eq!(parse(&text).unwrap(), req);
        assert_eq!(
            parse(r#"{"command":"snapshot"}"#).unwrap(),
            Request::Snapshot
        );
        // TASKS S1: the optional curve rides along only when it is set, and both shapes parse.
        assert_eq!(
            parse(r#"{"command":"clear-power-limits"}"#).unwrap(),
            Request::ClearPowerLimits { curve: None }
        );
        assert_eq!(
            parse(r#"{"command":"clear-power-limits","curve":"cool"}"#).unwrap(),
            Request::ClearPowerLimits {
                curve: Some(Curve::Cool)
            }
        );
    }

    #[test]
    fn an_old_status_reply_without_limits_known_reads_as_unknown() {
        // TASKS S2: the field is additive. An executor that predates it must still parse, and
        // the honest answer for it is "not confirmed" -- never "the firmware default governs".
        let raw = r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,
            "ppd_error":null,"fan":"auto:cool","profile_config":{},"limits":null,
            "power_mode":null,"power_watts":null,"effective_tier":null}"#;
        let reply: Reply = serde_json::from_str(raw).expect("an old status must parse");
        let Reply::Status { limits_known, .. } = reply else {
            panic!("expected a status reply");
        };
        assert!(!limits_known);
        // TASKS r38 S1: `pl_mode` is additive too; an old reply is "unknown", not "none".
        let Reply::Status { pl_mode, .. } = reply else {
            panic!("expected a status reply");
        };
        assert_eq!(pl_mode, None);
        // And a new reply carries it explicitly.
        let raw = raw.replace(
            r#""effective_tier":null"#,
            r#""effective_tier":null,"limits_known":true"#,
        );
        let reply: Reply = serde_json::from_str(&raw).expect("a new status must parse");
        let Reply::Status { limits_known, .. } = reply else {
            panic!("expected a status reply");
        };
        assert!(limits_known);
    }

    #[test]
    fn a_snapshot_reply_nests_the_old_shapes_unchanged() {
        let reply = Reply::Snapshot {
            status: Box::new(Reply::Status {
                mode: "live".to_owned(),
                authoritative: true,
                ppd: None,
                ppd_error: None,
                fan: "auto:cool".to_owned(),
                profile_config: std::collections::BTreeMap::new(),
                limits: None,
                pl_mode: None,
                power_mode: None,
                power_watts: Some(3.5),
                power_peak_w: None,
                power_window_s: None,
                effective_tier: None,
                limits_known: false,
            }),
            state: crate::EcState::default(),
        };
        let text = serde_json::to_string(&reply).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["reply"], "snapshot");
        assert_eq!(value["status"]["reply"], "status");
        assert_eq!(value["status"]["fan"], "auto:cool");
        assert_eq!(value["state"]["temperatures_c"], serde_json::json!({}));
        assert_eq!(serde_json::from_str::<Reply>(&text).unwrap(), reply);
    }

    #[test]
    fn unknown_fields_are_rejected_for_every_command() {
        // The decoder must reject drift loudly (DESIGN.md §4.7). clear-power-limits is
        // listed explicitly: it was the one command that once accepted extras (A2).
        for bad in [
            r#"{"command":"status","extra":1}"#,
            r#"{"command":"clear-power-limits","extra":1}"#,
            r#"{"command":"set-fan-speed","value":60,"extra":1}"#,
            r#"{"command":"set-power-limits","pl1":6,"pl2":8,"extra":1}"#,
            r#"{"command":"reset","x":0}"#,
            r#"{"command":"snapshot","extra":1}"#,
        ] {
            assert!(parse(bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn a_missing_or_unknown_command_fails_loudly() {
        assert!(parse(r#"{"pl1":6}"#).is_err(), "no command");
        assert!(
            parse(r#"{"command":"teleport"}"#).is_err(),
            "unknown command"
        );
        assert!(
            parse(r#"{"command":"set-power-limits","pl1":6}"#).is_err(),
            "missing field"
        );
    }

    #[test]
    fn a_fan_speed_above_100_is_unrepresentable() {
        assert!(FanSpeed::try_from(101).is_err());
        assert!(parse(r#"{"command":"set-fan-speed","value":200}"#).is_err());
        assert!(FanSpeed::try_from(100).is_ok());
    }
}
