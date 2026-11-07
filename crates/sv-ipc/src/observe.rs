//! The observability vocabulary — re-exported from `sv-core`, plus the raw EC telemetry.
//!
//! The *reduced* status view the governor consumes lives in `sv-core::observe` now (the
//! engine owns it). This module keeps the historical `sv_ipc::observe::*` paths working for
//! the executor and the tray; the wire types and their JSON shape are unchanged.
//!
//! [`EcState`] stays here because the engine does not need it: it is the executor's raw
//! read-only telemetry shape, which only the CLI and the tray consume.

use std::collections::BTreeMap;

pub use sv_core::observe::{
    check_fan_profile_covers_profiles, check_protocol, parse_observed, status_fingerprint,
    ProfileFanConfig, StatusView,
};

/// Decoded `state` response: read-only EC telemetry.
///
/// `temperatures_c` comes from the EC temperature bank (`EC50`); `aml` is the executor's own
/// view of the `CEFM/EPLE/PEN1/PEN2` namespace variables, and `platform` holds the root-scope
/// `PWRS`/`S0IX` flags. A `null` temperature means the register reported invalid (`0xFFFF`), never
/// a guess.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EcState {
    #[serde(default)]
    pub temperatures_c: BTreeMap<String, Option<f64>>,
    #[serde(default)]
    pub aml: BTreeMap<String, String>,
    #[serde(default)]
    pub platform: BTreeMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only: the production `state` path deserializes `EcState` directly from the
    /// executor reply; this keeps the drift cases pinned without a public parser nobody calls.
    fn parse_state(value: &serde_json::Value) -> Option<EcState> {
        value
            .is_object()
            .then(|| serde_json::from_value(value.clone()).ok())
            .flatten()
    }

    #[test]
    fn state_parses_a_well_formed_payload_and_tolerates_drift() {
        let value = serde_json::json!({
            "temperatures_c": {"memory": 40.05, "skin2": null},
            "aml": {"CEFM": "0x1", "PEN1": "0x0"},
            "platform": {"PWRS": "0x1", "S0IX": "0x0"}
        });
        let state = parse_state(&value).expect("well-formed telemetry parses");
        // A null temperature is "register reported invalid", not a missing key.
        assert_eq!(state.temperatures_c.get("skin2"), Some(&None));
        assert_eq!(state.aml.get("PEN1").map(String::as_str), Some("0x0"));
        // Round-trips: `sv sensors` prints exactly this struct.
        let text = serde_json::to_string(&state).unwrap();
        assert_eq!(serde_json::from_str::<EcState>(&text).unwrap(), state);
        // Drift tolerance: never panic, and never invent a reading.
        assert_eq!(
            parse_state(&serde_json::json!({"unexpected": 1})),
            Some(EcState::default())
        );
        for bad in [
            serde_json::json!([]),
            serde_json::json!("nope"),
            serde_json::json!(null),
            serde_json::json!(7),
        ] {
            assert_eq!(parse_state(&bad), None, "for {bad}");
        }
        // A wrong field type is drift, not a partial guess.
        assert_eq!(parse_state(&serde_json::json!({"aml": {"CEFM": 1}})), None);
    }
}
