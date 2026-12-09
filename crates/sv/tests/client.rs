#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! Ported client tests: `test_fan_gov.py` apply path + `test_robustness.py` A4/A5.
//!
//! The transport is scripted so the exact request order and the post-apply
//! sanity check can be observed without a daemon.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use sv::client::{Client, Transport};
use sv_core::{Curve, PowerLimits};
use sv_ipc::EcState;
use sv_ipc::typed::{ProfileFanConfig, Reply, Request};

#[derive(Debug)]
struct Scripted {
    responses: Mutex<VecDeque<Option<Reply>>>,
    sent: Arc<Mutex<Vec<Request>>>,
}

impl Scripted {
    fn new(responses: Vec<Option<Reply>>) -> (Self, Arc<Mutex<Vec<Request>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = Self {
            responses: Mutex::new(responses.into()),
            sent: sent.clone(),
        };
        (transport, sent)
    }
}

impl Transport for Scripted {
    fn request(&self, request: &Request) -> Option<Reply> {
        self.sent.lock().unwrap().push(request.clone());
        self.responses.lock().unwrap().pop_front().unwrap_or(None)
    }
}

fn ack() -> Option<Reply> {
    Some(Reply::Ack)
}

fn status_with_fan(fan: &str) -> Option<Reply> {
    Some(Reply::Status {
        mode: "live".to_owned(),
        authoritative: true,
        ppd: None,
        ppd_error: None,
        fan: fan.to_owned(),
        profile_config: BTreeMap::new(),
        limits: None,
        pl_mode: None,
        power_mode: None,
        power_watts: None,
        power_peak_w: None,
        effective_tier: None,
        power_window_s: None,
        limits_known: false,
    })
}

fn state_fixture() -> EcState {
    let mut temperatures_c: BTreeMap<String, Option<f64>> = BTreeMap::new();
    temperatures_c.insert("memory".to_owned(), Some(40.05));
    temperatures_c.insert("skin1".to_owned(), Some(36.4));
    temperatures_c.insert("skin2".to_owned(), None);
    let mut aml: BTreeMap<String, String> = BTreeMap::new();
    aml.insert("CEFM".to_owned(), "0x1".to_owned());
    let mut platform: BTreeMap<String, String> = BTreeMap::new();
    platform.insert("PWRS".to_owned(), "0x1".to_owned());
    EcState {
        temperatures_c,
        aml,
        platform,
    }
}

#[test]
fn apply_sends_exactly_one_set_fan_profile() {
    // Round 26 S13 removed the extra `ReleaseFanSpeed`; round 30 S8 removed the post-apply
    // `Status` read. A curve write is one request, and `ok` is the executor's Ack.
    let (transport, sent) = Scripted::new(vec![ack()]);
    let client = Client::new(transport);
    let outcome = client.apply_profile(Curve::Quiet);
    assert!(outcome.ok);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    assert_eq!(
        *sent.lock().unwrap(),
        vec![Request::SetFanProfile { name: Curve::Quiet }]
    );
}

#[test]
fn apply_carries_the_refusal_reason() {
    // Round 31 S9: the write gate refuses `SetFanProfile` for an unprivileged peer; the CLI
    // must print the reason, not an empty bracket.
    let refused = Some(Reply::Refused {
        note: "write request refused: requires root or the sv service account".to_owned(),
    });
    let (transport, _) = Scripted::new(vec![refused]);
    let client = Client::new(transport);
    let outcome = client.apply_profile(Curve::Quiet);
    assert!(!outcome.ok);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.contains("requires root or the sv service account")),
        "{:?}",
        outcome.warnings
    );
}

#[test]
fn apply_failure_is_reported() {
    let refused = Some(Reply::Refused {
        note: "nope".to_owned(),
    });
    let (transport, _) = Scripted::new(vec![refused]);
    let client = Client::new(transport);
    let outcome = client.apply_profile(Curve::Cool);
    assert!(!outcome.ok);
}

#[test]
fn a_third_party_claim_change_is_left_to_the_next_tick() {
    // Round 30 S8: `apply_profile` no longer reads the status back. A third party moving the
    // claim between ticks is caught by the governor's next telemetry read (the sim
    // `external-release` scenario proves the re-acquire); the client must not turn it into a
    // post-apply warning, and must not issue a second request.
    let (transport, sent) = Scripted::new(vec![ack(), status_with_fan("auto:cool")]);
    let client = Client::new(transport);
    let outcome = client.apply_profile(Curve::Quiet);
    assert!(outcome.ok);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    assert_eq!(
        *sent.lock().unwrap(),
        vec![Request::SetFanProfile { name: Curve::Quiet }],
        "no read-back request"
    );
}

#[test]
fn a_reply_that_is_not_a_status_is_treated_as_failure() {
    // A4: a drifted response must never crash and must count as failure. The typed
    // decoder makes a non-object reply unreachable at the transport (it becomes `None`),
    // so the drift this pins is "an answer that is not a status".
    for bad in [
        None,
        Some(Reply::Ack),
        Some(Reply::Refused {
            note: "no".to_owned(),
        }),
        Some(Reply::Table {
            entries: BTreeMap::new(),
        }),
    ] {
        let (transport, _) = Scripted::new(vec![bad]);
        assert_eq!(Client::new(transport).status(), None);
    }
}

/// Stage A4: `set_power_limits` sends the validated pair, and surfaces the
/// executor's refusal reason verbatim rather than inventing its own wording.
#[test]
fn set_power_limits_sends_the_pair_and_surfaces_a_refusal() {
    let (transport, sent) = Scripted::new(vec![ack()]);
    let client = Client::new(transport);
    let outcome = client.set_power_limits(PowerLimits::new(6, 8).unwrap());
    assert!(outcome.ok);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    assert_eq!(
        *sent.lock().unwrap(),
        vec![Request::SetPowerLimits { pl1: 6, pl2: 8 }]
    );

    // A refusal must carry the privileged side's own sentence.
    let (transport, _) = Scripted::new(vec![Some(Reply::Refused {
        note: "pl1=2 W is outside the safe envelope [3, 20] W; refused".to_owned(),
    })]);
    let outcome = Client::new(transport).set_power_limits(PowerLimits::new(6, 6).unwrap());
    assert!(!outcome.ok);
    assert!(
        outcome.warnings[0].contains("outside the safe envelope"),
        "{:?}",
        outcome.warnings
    );

    // Unreachable, or a reply of the wrong type, is a refusal -- never a silent success.
    // (A non-object reply cannot reach here any more: the typed transport turns it into
    // `None`, which is the first case.)
    for bad in [
        None,
        Some(Reply::State {
            state: state_fixture(),
        }),
    ] {
        let (transport, _) = Scripted::new(vec![bad]);
        let outcome = Client::new(transport).set_power_limits(PowerLimits::new(3, 20).unwrap());
        assert!(!outcome.ok);
        assert!(!outcome.warnings.is_empty());
    }
}

/// Stage A3: `state` returns telemetry, and degrades to `None` (never an error,
/// never a guess) when the executor cannot answer.
#[test]
fn state_reads_telemetry_and_degrades_when_unavailable() {
    let (transport, sent) = Scripted::new(vec![Some(Reply::State {
        state: state_fixture(),
    })]);
    let client = Client::new(transport);
    let state = client.state().expect("telemetry");
    assert_eq!(state.temperatures_c.get("memory"), Some(&Some(40.05)));
    assert_eq!(state.temperatures_c.get("skin2"), Some(&None));
    assert_eq!(*sent.lock().unwrap(), vec![Request::State]);

    // Unreachable / non-state responses must not panic or fabricate a reading.
    for bad in [
        None,
        Some(Reply::Ack),
        Some(Reply::Refused {
            note: "expected {command: str}".to_owned(),
        }),
    ] {
        let (transport, _) = Scripted::new(vec![bad]);
        assert_eq!(Client::new(transport).state(), None);
    }
}

/// The profile map reaches the governor through `status`, and the safety check it feeds
/// (`check_fan_profile_covers_profiles`) sees a profile with no `fan_profile`.
#[test]
fn status_carries_the_profile_map_the_governor_checks() {
    let mut profile_config = BTreeMap::new();
    profile_config.insert(
        "performance".to_owned(),
        ProfileFanConfig {
            fan_profile: Some("cool".to_owned()),
        },
    );
    profile_config.insert(
        "balanced".to_owned(),
        ProfileFanConfig { fan_profile: None },
    );
    let (transport, _) = Scripted::new(vec![Some(Reply::Status {
        mode: "live".to_owned(),
        authoritative: true,
        ppd: Some("power-saver".to_owned()),
        ppd_error: None,
        fan: "auto:cool".to_owned(),
        profile_config,
        limits: None,
        pl_mode: None,
        power_mode: None,
        power_watts: None,
        power_peak_w: None,
        effective_tier: None,
        power_window_s: None,
        limits_known: false,
    })]);
    let status = Client::new(transport).status().expect("status");
    assert_eq!(status.fan, "auto:cool");
    let (covered, missing) = sv_ipc::observe::check_fan_profile_covers_profiles(&status);
    assert!(!covered);
    assert_eq!(missing, vec!["balanced"]);
}

/// §P5 + round 26 S12: the per-tick read is ONE lean `StateTelemetry` round trip.
#[test]
fn telemetry_takes_one_lean_round_trip() {
    let snapshot = Reply::Snapshot {
        status: Box::new(status_with_fan("auto:cool").unwrap()),
        state: state_fixture(),
    };
    let (transport, sent) = Scripted::new(vec![Some(snapshot)]);
    let telemetry = Client::new(transport).telemetry().expect("telemetry");
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 1, "one request, not two: {sent:?}");
    assert_eq!(sent[0], Request::StateTelemetry);
    assert_eq!(telemetry.status.fan, "auto:cool");
    assert_eq!(
        telemetry.skin2, None,
        "a null register is unknown, not zero"
    );
    assert_eq!(telemetry.skin1, Some(36));
    assert_eq!(telemetry.aml.as_ref().unwrap().get("CEFM").unwrap(), "0x1");
}

/// A rolling deploy can leave the CLI talking to an executor that predates `Snapshot`; the
/// old two requests must still work (and the fallback must not pretend to have skin data).
#[test]
fn telemetry_falls_back_to_status_and_state_on_an_old_executor() {
    let (transport, sent) = Scripted::new(vec![
        // The lean request does not exist on the old executor...
        Some(Reply::Refused {
            note: "unknown command".to_owned(),
        }),
        // ...nor does Snapshot...
        Some(Reply::Refused {
            note: "unknown command".to_owned(),
        }),
        // ...so the two original requests answer.
        status_with_fan("auto:quiet"),
        Some(Reply::State {
            state: state_fixture(),
        }),
    ]);
    let telemetry = Client::new(transport)
        .telemetry()
        .expect("fallback telemetry");
    let sent = sent.lock().unwrap();
    assert_eq!(sent[0], Request::StateTelemetry);
    assert_eq!(sent[1], Request::Snapshot);
    assert_eq!(sent[2], Request::Status);
    assert_eq!(sent[3], Request::State);
    assert_eq!(telemetry.status.fan, "auto:quiet");
    // Round 27 S10: the two-request fallback keeps the temperatures (same reducer).
    assert_eq!(telemetry.skin1, Some(36));
    assert_eq!(telemetry.vr_c, None, "the fixture has no vr register");
}
