//! Characterization trace (round 30 S1): a canonical, deterministic record of what the real
//! engine did in one scenario.
//!
//! The refactor must not change behaviour, so the trace is the referee: every stage compares
//! its output with the committed fixture and the test fails on any difference. Regeneration is
//! explicit (`UPDATE_TRACE=1`) and the resulting diff must be reviewed against the task book's
//! "intentional changes" list -- never auto-accepted.

use serde_json::{Value, json};

use crate::scenario::Scenario;
use crate::world::run_scenario;

/// Render the trace of one scenario as pretty JSON (stable field order, no timestamps).
///
/// # Errors
/// The scenario itself is invalid (unknown event kind, poisoned world).
pub fn render(name: &str, scenario: &Scenario) -> Result<String, String> {
    let outcome = run_scenario(scenario)?;
    // The trace is only meaningful for a scenario whose own assertions hold; otherwise a
    // refactor could keep the bytes while breaking the intent.
    if !outcome.passed() {
        return Err(format!(
            "scenario assertions failed: {:?}",
            outcome.failures
        ));
    }
    let samples: Vec<Value> = outcome
        .samples
        .iter()
        .map(|sample| {
            json!({
                "at": sample.at,
                "duty": sample.duty,
                "pl_w": sample.pl_w,
                "skin1_c": sample.skin1_c,
                "skin2_c": sample.skin2_c,
                "die_c": sample.die_c,
                "claim": sample.claim,
                "ec_curve": sample.ec_curve.name(),
                "mode": sample.mode,
            })
        })
        .collect();
    let journal: Vec<Value> = outcome
        .journal_events
        .iter()
        .map(|event| json!({"at": event.at, "text": event.text}))
        .collect();
    let applies: Vec<&str> = outcome.applies.iter().map(|curve| curve.name()).collect();
    let doc = json!({
        "scenario": name,
        "journal": journal,
        "samples": samples,
        "fan_calls": outcome.fan_calls,
        "pl_writes": outcome.pl_writes,
        "clear_curves": outcome
            .clear_curves
            .iter()
            .map(|curve| curve.map(|curve| curve.name()))
            .collect::<Vec<_>>(),
        "applies": applies,
        "fan_source": outcome.fan_source,
        "heartbeat_writes": outcome.heartbeat_writes,
    });
    serde_json::to_string_pretty(&doc).map_err(|err| err.to_string())
}
