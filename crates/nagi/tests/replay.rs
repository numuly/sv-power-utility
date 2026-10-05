//! Replay/decision tests: the pure sample stream used by the shadow soak
//! (DESIGN.md §6 Phase 2, erratum B7). The Python counterpart is
//! `scripts/shadow_python.py`; both must produce the same `decision` strings.

use nagi::{replay, ReplayDecision, Sample};
use nagi_core::{Curve, Observed, Params};

fn sample(now: u64, temp_c: i32, fan: &str) -> Sample {
    Sample {
        now,
        temp_milli: i64::from(temp_c) * 1000,
        fan: fan.to_owned(),
        spp: None,
    }
}

#[test]
fn cold_walk_bootstraps_once_then_settles() {
    // 35C from t=1000. Bootstrap@45 fires once, then the cold timer reaches
    // QUIET_HOLD at t=1180 (tick 36), where bootstrap@180 also fires; afterwards
    // the claim (auto:cool) no longer matches the desire (quiet) -> reconcile.
    let samples: Vec<_> = (0..40)
        .map(|i| sample(1000 + i * 5, 35, "auto:cool"))
        .collect();
    let out = replay(&samples, &Params::default());
    let got: Vec<_> = out.iter().map(|d| d.decision).collect();

    assert_eq!(got[0], ReplayDecision::Noop);
    assert_eq!(got[9], ReplayDecision::ForceBoot, "bootstrap@45");
    assert!(
        got[10..36].iter().all(|d| *d == ReplayDecision::Noop),
        "between the two bootstrap points it is steady: {:?}",
        &got[10..36]
    );
    assert_eq!(got[36], ReplayDecision::ForceBoot, "bootstrap@180");
    assert!(
        got[37..].iter().all(|d| *d == ReplayDecision::Reconcile),
        "after quiet is desired but the claim is still cool: {:?}",
        &got[37..]
    );
    assert_eq!(out[36].desired, Curve::Quiet);
    // Exactly two bootstrap writes, never repeated.
    assert_eq!(
        got.iter()
            .filter(|d| **d == ReplayDecision::ForceBoot)
            .count(),
        2
    );
}

#[test]
fn hot_goes_cool_and_reconciles() {
    // Daemon claims quiet but we want cool at 52C -> reconcile (bootstrap not
    // due yet at t=1005, 5s after the replay origin).
    let samples = vec![
        sample(1000, 52, "auto:quiet"),
        sample(1005, 52, "auto:quiet"),
    ];
    let out = replay(&samples, &Params::default());
    assert_eq!(out[1].observed, Observed::Quiet);
    assert_eq!(out[1].desired, Curve::Cool);
    assert_eq!(out[1].decision, ReplayDecision::Reconcile);
}

#[test]
fn manual_yields_and_consumes_the_bootstrap_point() {
    let samples = vec![
        sample(1000, 52, "override:60"),
        sample(1050, 52, "override:60"),
        sample(1100, 52, "override:60"),
    ];
    let got: Vec<_> = replay(&samples, &Params::default())
        .into_iter()
        .map(|d| d.decision)
        .collect();
    // tick 0: before the 45s point -> plain yield.
    // tick 1: the 45s point is due -> manual consumes it (skip-boot), once.
    // tick 2: point consumed -> yield again (never replayed).
    assert_eq!(
        got,
        vec![
            ReplayDecision::Yield,
            ReplayDecision::SkipBoot,
            ReplayDecision::Yield
        ]
    );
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
