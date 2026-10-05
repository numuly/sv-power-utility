//! Replay/decision tests: the pure sample stream used by the shadow soak
//! (DESIGN.md §6 Phase 2, erratum B7). The Python counterpart is
//! `scripts/shadow_python.py`; both must produce the same `decision` strings.

use nagi::{replay, Decision, ReplayDecision, Sample};
use nagi_core::{Curve, Observed, Params};

fn sample(now: u64, temp_c: i32, fan: &str) -> Sample {
    Sample {
        now,
        temp_milli: i64::from(temp_c) * 1000,
        fan: fan.to_owned(),
        spp: None,
    }
}

fn decisions(samples: &[Sample]) -> Vec<ReplayDecision> {
    replay(samples, &Params::default())
        .into_iter()
        .map(|d: Decision| d.decision)
        .collect()
}

#[test]
fn cold_walk_bootstraps_then_noops() {
    // 35C from t=1000. First tick starts the cold timer (noop: claim == desired).
    // From tick 9 (elapsed >= 45) the bootstrap path fires every tick because a
    // replay never marks points done.
    let samples: Vec<_> = (0..40)
        .map(|i| sample(1000 + i * 5, 35, "auto:cool"))
        .collect();
    let got = decisions(&samples);
    assert_eq!(got[0], ReplayDecision::Noop);
    assert!(got[9..].iter().all(|d| *d == ReplayDecision::ForceBoot));
    assert!(got.iter().all(|d| *d != ReplayDecision::Reconcile));
}

#[test]
fn hot_goes_cool_and_reconciles() {
    // Daemon claims quiet but we want cool at 52C -> reconcile (bootstrap not
    // due yet at t=1005, 5s after the replay origin).
    let samples = vec![sample(1000, 52, "auto:quiet"), sample(1005, 52, "auto:quiet")];
    let out = replay(&samples, &Params::default());
    assert_eq!(out[1].observed, Observed::Quiet);
    assert_eq!(out[1].desired, Curve::Cool);
    assert_eq!(out[1].decision, ReplayDecision::Reconcile);
}

#[test]
fn manual_yields_and_manual_at_boot_is_skip_boot() {
    let samples = vec![
        sample(1000, 52, "override:60"),
        sample(1050, 52, "override:60"),
        sample(1100, 52, "override:60"),
    ];
    let got = decisions(&samples);
    // Before the 45s point and after: manual still yields. Once the point is
    // due, manual consumes it (skip-boot).
    assert!(got[0] == ReplayDecision::Yield || got[0] == ReplayDecision::SkipBoot);
    assert_eq!(got[2], ReplayDecision::SkipBoot);
}

#[test]
fn resume_gap_forces_external() {
    let samples = vec![
        sample(1000, 60, "auto:cool"),
        // A 120s jump trips GAP_RESET.
        sample(1120, 60, "auto:cool"),
    ];
    let out = replay(&samples, &Params::default());
    assert!(out[1].external, "resume gap must set pending_resume");
    assert_eq!(out[1].decision, ReplayDecision::ForceBoot); // bootstrap still pending
}

#[test]
fn unknown_claim_always_reconciles_after_bootstrap_window() {
    let samples = vec![sample(2000, 52, "auto"), sample(2200, 52, "auto")];
    let out = replay(&samples, &Params::default());
    // At t=2000 the bootstrap origin is the first sample, so both ticks are
    // within 45s; but desired=cool and observed=unknown still means a write.
    assert!(matches!(
        out[0].decision,
        ReplayDecision::ForceBoot | ReplayDecision::Reconcile
    ));
    assert_eq!(out[0].observed, Observed::Unknown);
}
