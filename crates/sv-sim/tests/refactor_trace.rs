#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! Round 30 S1: the characterization trace.
//!
//! Eleven scenarios that together cover the defect classes the refactor touches (load step,
//! external release, sensor loss, claim mismatch, corrupt policy, battery clamp, and the
//! `mode=system` hand-back/resume). The trace is
//! generated from the REAL `sv_core::engine::run` through the sim ports, so a refactor that
//! changes a decision, a journal line, a write or a sample fails here even when every named
//! assertion still passes.
//!
//! `UPDATE_TRACE=1 cargo test -p sv-sim refactor_trace` regenerates the fixtures. That is
//! explicit on purpose: an automatic rewrite would let a regression "update" itself away.

use std::path::Path;

use sv_sim::{parse, trace};

const CASES: [&str; 13] = [
    "load-step",
    "external-release",
    "sensor-loss",
    "claim-mismatch",
    "corrupt-policy",
    "battery-clamp",
    "system-handback",
    "auto-load",
    "auto-battery",
    "auto-manual",
    "auto-telemetry-none",
    "vendor-refusal",
    "firmware-eple",
];

fn scenario_text(name: &str) -> &'static str {
    match name {
        "load-step" => include_str!("../scenarios/load-step.toml"),
        "external-release" => include_str!("../scenarios/external-release.toml"),
        "sensor-loss" => include_str!("../scenarios/sensor-loss.toml"),
        "claim-mismatch" => include_str!("../scenarios/claim-mismatch.toml"),
        "corrupt-policy" => include_str!("../scenarios/corrupt-policy.toml"),
        "battery-clamp" => include_str!("../scenarios/battery-clamp.toml"),
        "system-handback" => include_str!("../scenarios/system-handback.toml"),
        "auto-load" => include_str!("../scenarios/auto-load.toml"),
        "auto-battery" => include_str!("../scenarios/auto-battery.toml"),
        "auto-manual" => include_str!("../scenarios/auto-manual.toml"),
        "auto-telemetry-none" => include_str!("../scenarios/auto-telemetry-none.toml"),
        "vendor-refusal" => include_str!("../scenarios/vendor-refusal.toml"),
        "firmware-eple" => include_str!("../scenarios/firmware-eple.toml"),
        other => panic!("unknown trace scenario {other}"),
    }
}

fn fixture_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("traces")
        .join(format!("{name}.json"))
}

#[test]
fn refactor_trace_matches_the_baseline() {
    let update = std::env::var("UPDATE_TRACE").as_deref() == Ok("1");
    let mut changed = Vec::new();
    for name in CASES {
        let scenario = parse(scenario_text(name)).unwrap_or_else(|err| panic!("{name}: {err}"));
        let rendered = trace::render(name, &scenario).unwrap_or_else(|err| panic!("{name}: {err}"));
        // The trace must be deterministic: the same scenario renders byte-identically twice.
        let again = trace::render(name, &scenario).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(rendered, again, "{name}: the trace is not deterministic");

        let path = fixture_path(name);
        if update {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &rendered).unwrap();
            eprintln!("updated {}", path.display());
            continue;
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        if rendered != expected {
            changed.push(name);
        }
    }
    assert!(
        changed.is_empty(),
        "the characterization trace changed for {changed:?}; review the diff against the task \
         book's intentional-change list before running UPDATE_TRACE=1"
    );
}
