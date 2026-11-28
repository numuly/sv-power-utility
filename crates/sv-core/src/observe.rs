//! What the governor *reads* out of an executor's status — the engine-side view.
//!
//! These types and functions used to live in `sv-ipc` (and, before that, in the governor's
//! `legacy` module taking a raw JSON `Value`). The engine now lives in this crate and must
//! stay free of protocol plumbing, so the *reduced* view lives here; `sv-ipc` re-exports the
//! same names, and its wire types are unchanged.
//!
//! The **vocabulary is unchanged on purpose** (`ROADMAP §16.5`): the governor's behaviour
//! depends on these strings, so they are ported verbatim, not re-invented.

use core::num::NonZeroU16;
use std::collections::BTreeMap;

use crate::model::Observed;

/// One system power profile's fan configuration, as an executor's `status` reports it.
///
/// This is part of the wire shape too (`sv-ipc::typed` re-exports it for `Reply::Status`),
/// but the engine only sees this reduced map, so the definition lives beside [`StatusView`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProfileFanConfig {
    /// The curve this profile pins. `None`/empty is the dangerous case the governor warns
    /// about: on a switch the firmware's REFM pass overwrites `0x79`.
    #[serde(default)]
    pub fan_profile: Option<String>,
}

/// The executor's PL regime, as `status` reports it (TASKS r67 T84).
///
/// `mode` is the executor's own record of what it last WROTE (`envelope` / `vendor` /
/// `none`), and `known` is whether it can name the EC state at all. A governor that restarts
/// while the executor is still alive can rebuild its own regime from this: the writer
/// outlives the decider, so this is evidence, not a claim.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlStateView {
    /// `vendor` (firmware 0xFF), `envelope` (a custom cap) or `none` (cleared).
    pub mode: Option<String>,
    /// Whether the executor has confirmed a write since it started.
    pub known: bool,
}

/// The part of an executor's `status` the governor actually consumes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusView {
    /// The executor's claim about the EC fan state: `auto:<curve>`, `override:<n>`, or
    /// bare `auto`.
    pub fan: String,
    /// Every configured system power profile and the fan profile it pins.
    pub profile_config: BTreeMap<String, ProfileFanConfig>,
    /// The executor's PL regime (TASKS r67 T84). `None` = the client does not model it (an
    /// old reply, or a test double), which must stay INERT: a default must never make every
    /// test start writing power limits.
    pub pl: Option<PlStateView>,
}

impl StatusView {
    #[must_use]
    pub fn new(fan: impl Into<String>, profile_config: BTreeMap<String, ProfileFanConfig>) -> Self {
        Self {
            fan: fan.into(),
            profile_config,
            pl: None,
        }
    }

    /// Attach the executor's PL regime (TASKS r67 T84).
    #[must_use]
    pub fn with_pl(self, mode: Option<String>, known: bool) -> Self {
        Self {
            pl: Some(PlStateView { mode, known }),
            ..self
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
        return match n.parse::<NonZeroU16>() {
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
            Observed::Manual(NonZeroU16::new(60).unwrap())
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
}
