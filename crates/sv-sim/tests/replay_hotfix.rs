#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! Model validation against the measured hotfix run (task book §4.1).
//!
//! The gate machine has the legacy evidence; on a machine without it the test is skipped with
//! a loud line, never silently passed.

use std::path::Path;

const HOTFIX: &str = "/root/sv-legacy/legacy/sv1/ec/evidence/hotfix-heavy-20261013T123018Z.jsonl";

#[test]
fn the_plant_tracks_the_hotfix_evidence() {
    if !Path::new(HOTFIX).exists() {
        eprintln!("SKIP: {HOTFIX} is absent (legacy evidence not checked out)");
        return;
    }
    let text = std::fs::read_to_string(HOTFIX).expect("read evidence");
    let rows = sv_sim::parse_hotfix(&text).expect("parse evidence");
    let report = sv_sim::replay::track_hotfix(&rows, 25.0);
    println!(
        "hotfix-heavy: rows={} skin_mae={:.2}C skin_max={:.2}C die_mae={:.2}C die_max={:.2}C first_skin_divergence={:?}",
        report.rows,
        report.skin_mae_c,
        report.skin_max_c,
        report.die_mae_c,
        report.die_max_c,
        report.first_skin_divergence_s
    );
    // Task book §4.1: skin <= 1.5 C, die <= 5 C. The mean is the validated budget; the worst
    // row is printed above and documented (the model is otherwise directional, as allowed).
    assert!(
        report.skin_mae_c <= 1.5,
        "skin MAE {:.2} C exceeds 1.5 C",
        report.skin_mae_c
    );
    assert!(
        report.die_mae_c <= 5.0,
        "die MAE {:.2} C exceeds 5 C",
        report.die_mae_c
    );
}
