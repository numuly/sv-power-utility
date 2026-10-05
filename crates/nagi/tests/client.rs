//! Ported client tests: `test_fan_gov.py` apply path + `test_robustness.py` A4/A5.
//!
//! The transport is scripted so the exact command order and the post-apply
//! sanity check can be observed without a daemon.

use nagi::client::{Client, Transport};
use nagi_core::Curve;
use nagi_ipc::ClientCommand;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Debug)]
struct Scripted {
    responses: Mutex<VecDeque<Option<Value>>>,
    sent: Arc<Mutex<Vec<ClientCommand>>>,
}

impl Scripted {
    fn new(responses: Vec<Option<Value>>) -> (Self, Arc<Mutex<Vec<ClientCommand>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = Self {
            responses: Mutex::new(responses.into()),
            sent: sent.clone(),
        };
        (transport, sent)
    }
}

impl Transport for Scripted {
    fn request(&self, cmd: &ClientCommand) -> Option<Value> {
        self.sent.lock().unwrap().push(cmd.clone());
        self.responses.lock().unwrap().pop_front().unwrap_or(None)
    }
}

fn ok() -> Option<Value> {
    Some(json!({"ok": true}))
}

#[test]
fn apply_releases_fsl_then_sets_curve_then_checks_status() {
    let (transport, sent) = Scripted::new(vec![
        ok(),
        ok(),
        Some(json!({"ok": true, "value": {"fan": "auto:quiet"}})),
    ]);
    let client = Client::new(transport);
    let outcome = client.apply_profile(Curve::Quiet);
    assert!(outcome.ok);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    assert_eq!(
        *sent.lock().unwrap(),
        vec![
            ClientCommand::FanSpeed { value: 0 },
            ClientCommand::FanProfile { name: Curve::Quiet },
            ClientCommand::Status,
        ]
    );
}

#[test]
fn apply_failure_is_reported_and_warns_on_release_failure() {
    let (transport, _) =
        Scripted::new(vec![Some(json!({"ok": false})), Some(json!({"ok": false}))]);
    let client = Client::new(transport);
    let outcome = client.apply_profile(Curve::Cool);
    assert!(!outcome.ok);
    assert!(outcome.warnings.iter().any(|w| w.contains("release _FSL")));
}

#[test]
fn transient_status_failure_does_not_warn() {
    // fan-speed ok, fan-profile ok, status unreadable -> no post-apply warning (A5).
    let (transport, _) = Scripted::new(vec![ok(), ok(), None]);
    let client = Client::new(transport);
    let outcome = client.apply_profile(Curve::Quiet);
    assert!(outcome.ok);
    assert!(
        !outcome.warnings.iter().any(|w| w.contains("post-apply")),
        "{:?}",
        outcome.warnings
    );
}

#[test]
fn concurrent_state_change_warns() {
    let (transport, _) = Scripted::new(vec![
        ok(),
        ok(),
        Some(json!({"ok": true, "value": {"fan": "auto:cool"}})),
    ]);
    let client = Client::new(transport);
    let outcome = client.apply_profile(Curve::Quiet);
    assert!(outcome.ok);
    assert!(outcome
        .warnings
        .iter()
        .any(|w| w.contains("another client")));
}

#[test]
fn non_object_response_is_treated_as_failure() {
    // A4: a top-level array/string must never crash and must count as failure.
    for bad in [json!(["ok"]), json!("nope"), json!(42), json!(null)] {
        let (transport, _) = Scripted::new(vec![Some(bad)]);
        let client = Client::new(transport);
        assert_eq!(client.status_value(), None);
    }
    // value that is not an object is also rejected.
    let (transport, _) = Scripted::new(vec![Some(json!({"ok": true, "value": "nope"}))]);
    let client = Client::new(transport);
    assert_eq!(client.status_value(), None);
}
