//! Ported protocol/claim tests (DESIGN.md §7): the original `test_fan_gov.py`
//! `profile_of`, `test_preconditions.py`, and `test_robustness.py` A3/A11.

use nagi_core::Observed;
use nagi_ipc::{
    check_fan_profile_covers_profiles, check_protocol, parse_observed, parse_state,
    status_fingerprint, ClientCommand, EcState,
};
#[cfg(feature = "m4")]
use nagi_ipc::{FanSpeed, Push, Request};
use serde_json::json;

#[test]
fn profile_of_port() {
    let cases = [
        (json!({"fan": "auto:quiet"}), Observed::Quiet),
        (json!({"fan": "auto:cool"}), Observed::Cool),
        (json!({"fan": "auto:weird"}), Observed::Unknown),
        (json!({"fan": "auto"}), Observed::Unknown),
        (json!({"fan": "override:0"}), Observed::Unknown),
        (
            json!({"fan": "override:80"}),
            Observed::Manual(80.try_into().unwrap()),
        ),
        (
            json!({"fan": "override:100"}),
            Observed::Manual(100.try_into().unwrap()),
        ),
        (json!({"fan": "override:"}), Observed::Unknown),
        (json!({"fan": ""}), Observed::Unknown),
        (json!({}), Observed::Unknown),
        (json!({"fan": 0}), Observed::Unknown),
    ];
    for (value, want) in cases {
        assert_eq!(parse_observed(&value), want, "for {value}");
    }
}

#[test]
fn coverage_precondition_port() {
    let all = json!({"profile_config": {
        "performance": {"fan_profile": "cool"},
        "balanced": {"fan_profile": "cool"},
        "power-saver": {"fan_profile": "cool"},
    }});
    assert_eq!(check_fan_profile_covers_profiles(&all), (true, vec![]));

    let one_missing = json!({"profile_config": {
        "performance": {"fan_profile": "cool"},
        "balanced": {},
        "power-saver": {"fan_profile": "cool"},
    }});
    assert_eq!(
        check_fan_profile_covers_profiles(&one_missing),
        (false, vec!["balanced".to_owned()])
    );

    let fan_speed_not_coverage = json!({"profile_config": {
        "performance": {"fan_profile": "cool"},
        "balanced": {"fan_speed": 0},
        "power-saver": {"fan_profile": "cool"},
    }});
    assert_eq!(
        check_fan_profile_covers_profiles(&fan_speed_not_coverage),
        (false, vec!["balanced".to_owned()])
    );

    assert_eq!(
        check_fan_profile_covers_profiles(&json!({"mode": "eco", "fan": "auto:cool"})),
        (false, vec![])
    );
    assert_eq!(
        check_fan_profile_covers_profiles(&json!({"fan": "auto:cool", "profile_config": {}})),
        (false, vec![])
    );

    // A3: a non-object profile value must be reported, not crash.
    let drifted = json!({"profile_config": {
        "performance": {"fan_profile": "cool"},
        "balanced": "cool",
    }});
    assert_eq!(
        check_fan_profile_covers_profiles(&drifted),
        (false, vec!["balanced".to_owned()])
    );
}

#[test]
fn protocol_handshake_port() {
    assert!(check_protocol(
        &json!({"fan": "auto:cool", "profile_config": {"balanced": {"fan_profile": "cool"}}})
    )
    .is_ok());
    assert!(check_protocol(&json!({"fan": "override:80", "profile_config": {}})).is_ok());
    assert!(check_protocol(&json!({"fan": "override:0", "profile_config": {}})).is_ok());
    assert!(check_protocol(&json!({"fan": "auto", "profile_config": {}})).is_ok());
    assert!(check_protocol(&json!({"fan": 5})).is_err());
    assert!(check_protocol(&json!({})).is_err());
    assert!(check_protocol(&json!("not a dict")).is_err());
    assert!(check_protocol(&json!({"fan": "auto:cool", "profile_config": "nope"})).is_err());
}

/// Stage A4: the guarded power-limit command's wire shape.
#[test]
fn set_power_limits_command_wire() {
    assert_eq!(
        serde_json::to_string(&ClientCommand::SetPowerLimits { pl1: 6, pl2: 8 }).unwrap(),
        r#"{"command":"set-power-limits","pl1":6,"pl2":8}"#
    );
}

/// Stage A3: the read-only `state` command — wire shape and tolerant parse.
#[test]
fn state_command_wire_and_parse() {
    assert_eq!(
        serde_json::to_string(&ClientCommand::State).unwrap(),
        r#"{"command":"state"}"#
    );

    let value = json!({
        "temperatures_c": {"memory": 40.05, "skin2": null},
        "aml": {"CEFM": "0x1", "PEN1": "0x0"},
        "platform": {"PWRS": "0x1", "S0IX": "0x0"}
    });
    let state = parse_state(&value).expect("well-formed telemetry parses");
    assert_eq!(state.temperatures_c.get("memory"), Some(&Some(40.05)));
    // A null temperature is "register reported invalid", not a missing key.
    assert_eq!(state.temperatures_c.get("skin2"), Some(&None));
    assert_eq!(state.aml.get("PEN1").map(String::as_str), Some("0x0"));
    assert_eq!(state.platform.get("PWRS").map(String::as_str), Some("0x1"));

    // Round-trips: `nagi sensors` prints exactly this struct.
    let text = serde_json::to_string(&state).unwrap();
    assert_eq!(serde_json::from_str::<EcState>(&text).unwrap(), state);

    // Drift tolerance: never panic, and never invent a reading.
    assert_eq!(
        parse_state(&json!({"unexpected": 1})),
        Some(EcState::default())
    );
    for bad in [json!([]), json!("nope"), json!(null), json!(7)] {
        assert_eq!(parse_state(&bad), None, "for {bad}");
    }
    // A wrong field type is drift, not a partial guess.
    assert_eq!(parse_state(&json!({"aml": {"CEFM": 1}})), None);
}

#[test]
fn fingerprint_port() {
    let a =
        status_fingerprint(&json!({"profile_config": {"performance": {"fan_profile": "cool"}}}));
    let b = status_fingerprint(&json!({"profile_config": {
        "performance": {"fan_profile": "cool"},
        "balanced": {"fan_profile": "cool"},
    }}));
    assert_ne!(a, b);

    // Order-independent (serde_json maps are sorted by default).
    assert_eq!(
        status_fingerprint(&json!({"profile_config": {"a": 1, "b": 2}})),
        status_fingerprint(&json!({"profile_config": {"b": 2, "a": 1}}))
    );
    assert_eq!(a, a);
    assert!(status_fingerprint(&json!({"profile_config": ["x"]})).contains('['));
    assert!(!status_fingerprint(&json!({})).is_empty());
}

#[test]
#[cfg(feature = "m4")]
fn typed_protocol_roundtrips() {
    let req = Request::SetFanSpeed {
        value: FanSpeed::try_from(100).unwrap(),
    };
    let text = serde_json::to_string(&req).unwrap();
    assert_eq!(text, r#"{"command":"set-fan-speed","value":100}"#);
    let back: Request = serde_json::from_str(&text).unwrap();
    assert_eq!(back, req);

    // Out-of-range is unrepresentable.
    assert!(FanSpeed::try_from(101).is_err());
    assert!(serde_json::from_str::<Request>(r#"{"command":"set-fan-speed","value":200}"#).is_err());
    // Unknown fields are rejected (protocol drift fails loudly).
    assert!(serde_json::from_str::<Request>(r#"{"command":"status","extra":1}"#).is_err());
}

/// `parse_observed` parity with Python `profile_of`, plus the *intentional*
/// divergence on malformed override suffixes (README "偏差 6").
///
/// The real daemon only ever emits `override:<decimal>` with the value in
/// 0..=100, so malformed forms are unreachable on the wire. Python maps any
/// non-empty non-"0" suffix to `manual`; Rust maps a non-`NonZeroU16` suffix to
/// `Unknown`, the fail-safe direction (the governor keeps control instead of
/// yielding to a bogus "manual speed"). This locks that in so a future
/// "align with Python" change cannot silently regress it.
#[test]
fn parse_observed_matches_python_with_locked_divergence() {
    let text = include_str!("../../nagi-core/tests/fixtures/oracle.json");
    let fx: serde_json::Value = serde_json::from_str(text).unwrap();
    for case in fx["profile_of"].as_array().unwrap() {
        let fan = &case["fan"]; // may be null or a number
        let python = case["python"].as_str().unwrap();
        let value = match fan.as_str() {
            Some(s) => json!({ "fan": s }),
            None => json!({ "fan": fan.clone() }),
        };
        let got = parse_observed(&value);

        if is_malformed_override(fan.as_str()) {
            // Python says manual; Rust must stay Unknown (locked divergence).
            assert_eq!(python, "manual", "fixture marker drifted: {value}");
            assert_eq!(
                got,
                Observed::Unknown,
                "intentional-divergence regression for {value}: Rust must stay Unknown"
            );
            continue;
        }

        // Well-formed inputs agree exactly with Python.
        match python {
            "quiet" => assert_eq!(got, Observed::Quiet, "parity mismatch for {value}"),
            "cool" => assert_eq!(got, Observed::Cool, "parity mismatch for {value}"),
            "manual" => assert!(
                matches!(got, Observed::Manual(_)),
                "parity mismatch for {value}: expected a manual class"
            ),
            _ => assert_eq!(got, Observed::Unknown, "parity mismatch for {value}"),
        }
    }
}

/// The M4 push wrapper must round-trip too (it wraps the shared `Event`).
#[test]
#[cfg(feature = "m4")]
fn push_wraps_event_roundtrip() {
    use nagi_core::{BootTime, Curve, Event, WriteCause};
    let push = Push::Event(Event::Wrote {
        curve: Curve::Cool,
        at: BootTime(5),
        cause: WriteCause::Reconcile,
    });
    let text = serde_json::to_string(&push).unwrap();
    let back: Push = serde_json::from_str(&text).unwrap();
    assert_eq!(back, push, "roundtrip for {text}");
}

/// A suffix Python's `profile_of` accepts as manual but Rust rejects because it
/// is not a plain non-zero `u16`.
fn is_malformed_override(fan: Option<&str>) -> bool {
    let Some(fan) = fan else { return false };
    let Some(rest) = fan.strip_prefix("override") else {
        return false;
    };
    let suffix = rest.strip_prefix(':').unwrap_or(rest);
    !suffix.is_empty() && suffix != "0" && suffix.parse::<u16>().map_or(true, |n| n == 0)
}
