//! What the governor *reads* out of an executor's status — over the **typed** contract.
//!
//! These four functions used to live in `crate::legacy` and take a raw JSON `Value`,
//! because the only executor was the Python one and its `status.value` was the only
//! shape. The typed contract now carries the same information as real fields
//! (`fan`, `profile_config`), so the consumers read a type instead of poking at JSON —
//! and a missing field is a compile error rather than a runtime `Unknown`.
//!
//! The **vocabulary is unchanged on purpose** (`ROADMAP §16.5`): the governor's behaviour
//! depends on these strings, so they are ported verbatim, not re-invented.

use std::collections::BTreeMap;
use sv_core::Observed;

use crate::typed::ProfileFanConfig;

/// The part of an executor's `status` the governor actually consumes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusView {
    /// The executor's claim about the EC fan state: `auto:<curve>`, `override:<n>`, or
    /// bare `auto`.
    pub fan: String,
    /// Every configured system power profile and the fan profile it pins.
    pub profile_config: BTreeMap<String, ProfileFanConfig>,
}

impl StatusView {
    #[must_use]
    pub fn new(fan: impl Into<String>, profile_config: BTreeMap<String, ProfileFanConfig>) -> Self {
        Self {
            fan: fan.into(),
            profile_config,
        }
    }
}

/// Parse the executor's *claim* about the current curve.
///
/// Ported from Python `profile_of` (DESIGN.md §4.3, erratum B1/B3): only `auto:<curve>` is
/// a curve claim; bare `auto` and `override:0` are `Unknown`; a positive `override:<n>` is
/// `Manual`.
#[must_use]
pub fn parse_observed(status: &StatusView) -> Observed {
    let fan = status.fan.as_str();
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
        // `override:<n>` (n > 0) is manual; `override`, `override:`, `override:0` are all
        // "not manual" -> Unknown (B3). Non-numeric drift also maps to Unknown, which is
        // the safe direction: it forces a reconcile.
        let n = rest.strip_prefix(':').unwrap_or("");
        return match n.parse::<core::num::NonZeroU16>() {
            Ok(speed) => Observed::Manual(speed),
            Err(_) => Observed::Unknown,
        };
    }
    Observed::Unknown
}

/// Handshake: is the claim still in the vocabulary the governor depends on?
///
/// Ported from Python `check_protocol`. Failing this must stop the governor loudly rather
/// than let it silently drive the wrong curve. (The typed decoder already rejects unknown
/// *fields*; this checks the *value* vocabulary, which no decoder can.)
///
/// # Errors
/// Returns why the claim is not usable.
pub fn check_protocol(status: &StatusView) -> Result<(), String> {
    let fan = status.fan.as_str();
    let fan_ok = fan == "auto" || fan.starts_with("auto:") || fan.starts_with("override");
    if !fan_ok {
        return Err(format!("unexpected status.fan={fan:?}"));
    }
    Ok(())
}

/// Safety precondition: every configured system power profile must pin a `fan_profile`,
/// else a switch lets firmware REFM overwrite EC `0x79`.
///
/// Returns `(covered, missing_profiles)`. `missing` is sorted for determinism.
#[must_use]
pub fn check_fan_profile_covers_profiles(status: &StatusView) -> (bool, Vec<String>) {
    if status.profile_config.is_empty() {
        return (false, Vec::new());
    }
    let mut missing: Vec<String> = Vec::new();
    for (spp, cfg) in &status.profile_config {
        if cfg.fan_profile.as_deref().is_none_or(str::is_empty) {
            missing.push(spp.clone());
        }
    }
    missing.sort();
    (missing.is_empty(), missing)
}

/// A stable fingerprint of the safety-relevant part of the status (`profile_config`), used
/// to re-run the self-check when the configuration changes.
#[must_use]
pub fn status_fingerprint(status: &StatusView) -> String {
    serde_json::to_string(&status.profile_config).unwrap_or_else(|_| "null".into())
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

    fn view(fan: &str) -> StatusView {
        StatusView::new(fan, BTreeMap::new())
    }

    fn covered(pairs: &[(&str, Option<&str>)]) -> StatusView {
        StatusView::new(
            "auto:cool",
            pairs
                .iter()
                .map(|(spp, fp)| {
                    (
                        (*spp).to_owned(),
                        ProfileFanConfig {
                            fan_profile: fp.map(str::to_owned),
                        },
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn only_auto_colon_curve_is_a_curve_claim() {
        assert_eq!(parse_observed(&view("auto:quiet")), Observed::Quiet);
        assert_eq!(parse_observed(&view("auto:cool")), Observed::Cool);
        // Bare `auto` is Unknown (B1), and so is anything not in the vocabulary.
        assert_eq!(parse_observed(&view("auto")), Observed::Unknown);
        assert_eq!(parse_observed(&view("auto:turbo")), Observed::Unknown);
        assert_eq!(parse_observed(&view("")), Observed::Unknown);
        assert_eq!(parse_observed(&view("quiet")), Observed::Unknown);
    }

    #[test]
    fn override_is_manual_only_for_a_positive_number() {
        assert_eq!(
            parse_observed(&view("override:60")),
            Observed::Manual(core::num::NonZeroU16::new(60).unwrap())
        );
        for bad in ["override", "override:", "override:0", "override:abc"] {
            assert_eq!(parse_observed(&view(bad)), Observed::Unknown, "{bad}");
        }
    }

    #[test]
    fn protocol_check_accepts_the_vocabulary_and_rejects_drift() {
        for ok in ["auto", "auto:quiet", "auto:cool", "override:60"] {
            assert!(check_protocol(&view(ok)).is_ok(), "{ok}");
        }
        for bad in ["", "quiet", "Cool", "manual:60"] {
            let err = check_protocol(&view(bad)).expect_err("must be rejected");
            assert!(err.contains("unexpected status.fan"), "{err}");
        }
    }

    #[test]
    fn every_profile_must_pin_a_fan_profile() {
        let (covered_ok, missing) = check_fan_profile_covers_profiles(&covered(&[
            ("performance", Some("cool")),
            ("balanced", Some("cool")),
        ]));
        assert!(covered_ok);
        assert!(missing.is_empty());

        // A profile with none (absent or empty) is the dangerous case, and it is NAMED.
        let (ok, missing) = check_fan_profile_covers_profiles(&covered(&[
            ("performance", Some("cool")),
            ("balanced", None),
            ("power-saver", Some("")),
        ]));
        assert!(!ok);
        assert_eq!(missing, vec!["balanced", "power-saver"]);
    }

    #[test]
    fn an_empty_profile_config_is_not_coverage() {
        let (ok, missing) = check_fan_profile_covers_profiles(&view("auto:cool"));
        assert!(!ok, "no profiles at all cannot be 'covered'");
        assert!(
            missing.is_empty(),
            "nothing to name, and the caller warns differently"
        );
    }

    #[test]
    fn the_fingerprint_changes_only_with_the_configuration() {
        let a = covered(&[("balanced", Some("cool"))]);
        let b = covered(&[("balanced", Some("quiet"))]);
        assert_eq!(status_fingerprint(&a), status_fingerprint(&a.clone()));
        assert_ne!(status_fingerprint(&a), status_fingerprint(&b));
        // The fan claim is deliberately NOT part of it: a curve change is not a config
        // change, and re-running the self-check on every curve write would be noise.
        let mut c = a.clone();
        c.fan = "override:60".to_owned();
        assert_eq!(status_fingerprint(&a), status_fingerprint(&c));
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
