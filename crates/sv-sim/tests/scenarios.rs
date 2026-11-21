#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! The sim-able defect classes (task book §4.4): each scenario drives the real
//! `sv_core::engine::run` through the scripted world and fails on a named assertion.
//!
//! These are the defect classes that a millisecond test can catch (#1, #2, #8, #9, #11, #12);
//! the rest stay on the machine and are listed in the task book.

use sv_sim::{Outcome, parse, run_scenario};

fn check(name: &str, text: &str) -> Outcome {
    let scenario = parse(text).unwrap_or_else(|err| panic!("{name}: {err}"));
    let outcome = run_scenario(&scenario).unwrap_or_else(|err| panic!("{name}: {err}"));
    assert!(
        outcome.passed(),
        "{name} failed: {:#?}\nsamples (every 30th): {:#?}\njournal:\n{}",
        outcome.failures,
        outcome.samples.iter().step_by(30).collect::<Vec<_>>(),
        outcome.journal
    );
    outcome
}

#[test]
fn load_step_is_judged_against_the_skin_lag() {
    check("load-step", include_str!("../scenarios/load-step.toml"));
}

#[test]
fn a_heavy_load_trips_skin_trust_at_most_once_and_never_latches() {
    let outcome = check(
        "load-step-heavy",
        include_str!("../scenarios/load-step-heavy.toml"),
    );
    let lost: Vec<_> = outcome
        .journal_events
        .iter()
        .filter(|event| event.text.contains("skin trust lost"))
        .collect();
    let restored: Vec<_> = outcome
        .journal_events
        .iter()
        .filter(|event| event.text.contains("skin trust restored"))
        .collect();
    println!(
        "heavy: trust_lost={:?} restored={:?} max_duty={}",
        lost.iter().map(|e| e.at).collect::<Vec<_>>(),
        restored.iter().map(|e| e.at).collect::<Vec<_>>(),
        outcome.samples.iter().map(|s| s.duty).max().unwrap_or(0)
    );
}

#[test]
fn battery_clamps_the_power_envelope() {
    check(
        "battery-clamp",
        include_str!("../scenarios/battery-clamp.toml"),
    );
}

#[test]
fn a_firmware_move_is_re_asserted_without_a_flip_flop() {
    check(
        "firmware-move",
        include_str!("../scenarios/firmware-move.toml"),
    );
}

/// TASKS S1 (F1): the continuous fan hides the curve write, so a firmware drift used to
/// wait for the 60 s PL heartbeat. The drift itself must be the trigger.
#[test]
fn a_firmware_move_is_re_asserted_while_the_continuous_fan_holds_the_fan() {
    let outcome = check(
        "firmware-move-fan",
        include_str!("../scenarios/firmware-move-fan.toml"),
    );
    let drift: Vec<_> = outcome
        .journal_events
        .iter()
        .filter(|event| event.text.contains("(firmware drift)"))
        .collect();
    // 1-2: the re-pin of CEFM moves the observed AML once more, which is a second drift.
    assert!(
        (1..=2).contains(&drift.len()),
        "one write per move, not a loop: {:#?}",
        outcome.journal
    );
    assert!(drift[0].at <= 410, "re-asserted late: {:?}", drift[0]);
}

#[test]
fn a_lying_claim_is_never_treated_as_truth() {
    check(
        "claim-mismatch",
        include_str!("../scenarios/claim-mismatch.toml"),
    );
}

#[test]
fn an_unreachable_executor_is_survived_and_reconciled() {
    check("unreachable", include_str!("../scenarios/unreachable.toml"));
}

/// TASKS r141 S4: a refused 0xFF entry is bounded and keeps the staged fan (the r138 S2
/// defect class, now characterised offline instead of only in a unit test).
#[test]
fn a_refused_vendor_entry_is_bounded_and_keeps_the_fan() {
    let outcome = check(
        "vendor-refusal",
        include_str!("../scenarios/vendor-refusal.toml"),
    );
    assert_eq!(outcome.vendor_calls, 0, "every entry was refused");
    assert!(
        outcome.vendor_refusals <= 6,
        "refusals must be bounded, got {}",
        outcome.vendor_refusals
    );
}

/// TASKS r141 S4: the pin records the EPLE it observed; a third party moving `EPLE` on the
/// next tick is a drift, not silence (the r139 S1 defect class).
#[test]
fn a_third_party_eple_change_after_the_pin_is_a_drift() {
    let outcome = check(
        "firmware-eple",
        include_str!("../scenarios/firmware-eple.toml"),
    );
    let moved = outcome
        .journal_events
        .iter()
        .filter(|event| event.text.contains("firmware policy moved"))
        .count();
    assert_eq!(
        moved, 1,
        "one external move, one line: {:#?}",
        outcome.journal
    );
}

#[test]
fn a_ppd_switch_re_asserts_the_curve() {
    check("ppd-change", include_str!("../scenarios/ppd-change.toml"));
}

#[test]
fn corrupt_policy_files_fall_back_once_and_never_fatal() {
    check(
        "corrupt-policy",
        include_str!("../scenarios/corrupt-policy.toml"),
    );
}

#[test]
fn a_missing_sensor_skips_the_tick_and_recovers() {
    check("sensor-loss", include_str!("../scenarios/sensor-loss.toml"));
}

#[test]
fn every_scenario_keeps_the_run_under_the_time_budget() {
    // The whole `cargo test -p sv-sim` budget is <10 s (task book P3); this guards the
    // scenario interpreter itself from becoming quadratic in ticks.
    let start = std::time::Instant::now();
    for text in [
        include_str!("../scenarios/load-step.toml"),
        include_str!("../scenarios/battery-clamp.toml"),
        include_str!("../scenarios/unreachable.toml"),
    ] {
        let scenario = parse(text).expect("scenario");
        run_scenario(&scenario).expect("run");
    }
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

/// TASKS S4 (round 26): an external release must be noticed and re-acquired, not silently
/// forgotten. The `external-release` scenario also checks the duty is back within 10 s.
#[test]
fn an_external_fsl_release_is_reacquired() {
    check(
        "external-release",
        include_str!("../scenarios/external-release.toml"),
    );
}
