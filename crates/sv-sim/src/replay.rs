//! Evidence replay: fit the plant against recorded runs (task book §4.3, P3/P4).
//!
//! Two record shapes are understood:
//!
//! * `hotfix-*.jsonl` — 5.1 s rows with the actuators (`fan`, `limits`) and all four
//!   temperatures. The plant is driven by the **recorded** actuators (closed loop around the
//!   recorded plant) and compared with the recorded skin/die; this is the model validation.
//! * `soak.jsonl` — 5 min rows of claim/temperatures only. That sampling cannot reconstruct
//!   individual ticks, so it is a *diagnostic*: it can show that a window had no trust loss or
//!   FATAL entries, never that a control decision matched tick-for-tick.
//!
//! The replay never writes a production path; the caller only prints a report.

use serde_json::Value;

use crate::plant::Plant;

/// One `hotfix-*.jsonl` row, reduced to what the replay consumes.
#[derive(Clone, Debug, PartialEq)]
pub struct HotfixRow {
    pub t: f64,
    pub skin1: f64,
    pub skin2: f64,
    pub vr: f64,
    pub die: f64,
    pub duty: u8,
    pub pl_w: u8,
    pub power_w: f64,
}

/// Model fit against one evidence file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackingReport {
    pub rows: usize,
    /// Mean absolute error of the hottest skin sensor, °C.
    pub skin_mae_c: f64,
    /// Worst absolute skin error, °C.
    pub skin_max_c: f64,
    /// Mean absolute die error, °C.
    pub die_mae_c: f64,
    /// Worst absolute die error, °C.
    pub die_max_c: f64,
    /// First row (seconds) where the skin error exceeded 1.5 °C, if any.
    pub first_skin_divergence_s: Option<f64>,
}

/// Parse the `hotfix-*.jsonl` shape.
///
/// # Errors
/// A malformed line, or a row missing an actuator/temperature field.
pub fn parse_hotfix(text: &str) -> Result<Vec<HotfixRow>, String> {
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|err| format!("line {}: not JSON: {err}", index + 1))?;
        let t = number(&value, "t", index)?;
        let fan = value
            .get("fan")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("line {}: missing fan", index + 1))?;
        let duty = fan
            .strip_prefix("override:")
            .and_then(|raw| raw.parse::<u8>().ok())
            .ok_or_else(|| format!("line {}: fan {fan:?} is not override:<n>", index + 1))?;
        let pl_w = value
            .get("limits")
            .and_then(|limits| limits.get("pl1"))
            .and_then(Value::as_u64)
            .and_then(|pl| u8::try_from(pl).ok())
            .ok_or_else(|| format!("line {}: missing limits.pl1", index + 1))?;
        rows.push(HotfixRow {
            t,
            skin1: number(&value, "skin1", index)?,
            skin2: number(&value, "skin2", index)?,
            vr: number(&value, "vr", index)?,
            die: number(&value, "die", index)?,
            duty,
            pl_w,
            power_w: number(&value, "power_watts", index)?,
        });
    }
    if rows.is_empty() {
        return Err("no rows".to_owned());
    }
    Ok(rows)
}

fn number(value: &Value, key: &str, index: usize) -> Result<f64, String> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("line {}: missing numeric {key}", index + 1))
}

/// Drive the plant with the recorded actuators and compare it with the record.
#[must_use]
pub fn track_hotfix(rows: &[HotfixRow], ambient_c: f64) -> TrackingReport {
    let Some(first) = rows.first() else {
        return TrackingReport::default();
    };
    let mut plant = Plant::new(ambient_c, true);
    plant.skin1_c = first.skin1;
    plant.skin2_c = first.skin2;
    plant.vr_c = first.vr;
    plant.die_c = first.die;
    plant.duty = first.duty;
    plant.pl_w = first.pl_w;
    plant.load_w = first.power_w;

    let mut report = TrackingReport {
        rows: rows.len(),
        ..TrackingReport::default()
    };
    let mut skin_sum = 0.0;
    let mut die_sum = 0.0;
    let mut last_t = first.t;
    for row in rows.iter().skip(1) {
        let dt = (row.t - last_t).max(0.0);
        last_t = row.t;
        plant.duty = row.duty;
        plant.pl_w = row.pl_w;
        plant.load_w = row.power_w;
        plant.step(dt);

        let skin_err = (plant.skin1_c.max(plant.skin2_c) - row.skin1.max(row.skin2)).abs();
        let die_err = (plant.die_c - row.die).abs();
        skin_sum += skin_err;
        die_sum += die_err;
        report.skin_max_c = report.skin_max_c.max(skin_err);
        report.die_max_c = report.die_max_c.max(die_err);
        if skin_err > 1.5 && report.first_skin_divergence_s.is_none() {
            report.first_skin_divergence_s = Some(row.t);
        }
    }
    let n = (rows.len() - 1).max(1) as f64;
    report.skin_mae_c = skin_sum / n;
    report.die_mae_c = die_sum / n;
    report
}

/// One `soak.jsonl` row, reduced to the fields worth auditing.
#[derive(Clone, Debug, PartialEq)]
pub struct SoakRow {
    pub at: String,
    pub claim: String,
    pub mode: String,
    pub trust_lost: bool,
    pub journal_errors: u32,
    pub reachable: bool,
}

/// Parse the `soak.jsonl` shape.
///
/// # Errors
/// A malformed line; a missing field is treated as the conservative value except `at`.
pub fn parse_soak(text: &str) -> Result<Vec<SoakRow>, String> {
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|err| format!("line {}: not JSON: {err}", index + 1))?;
        let at = value
            .get("at")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("line {}: missing at", index + 1))?
            .to_owned();
        rows.push(SoakRow {
            at,
            claim: value
                .get("claim")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            mode: value
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            trust_lost: value
                .get("trust_lost")
                .and_then(Value::as_str)
                .is_some_and(|text| text != "0"),
            journal_errors: value
                .get("journal_errors")
                .and_then(Value::as_str)
                .and_then(|text| text.parse().ok())
                .unwrap_or(0),
            reachable: value
                .get("reachable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    if rows.is_empty() {
        return Err("no rows".to_owned());
    }
    Ok(rows)
}

/// Summarise a soak window. A 5 min sample cannot certify per-tick decisions (§4.3).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SoakSummary {
    pub rows: usize,
    pub unreachable_rows: usize,
    pub trust_lost_rows: usize,
    pub journal_error_rows: usize,
    /// Mode changes between consecutive rows (`system` <-> `sv`).
    pub mode_changes: usize,
    /// Claim changes between consecutive rows (a curve write or a firmware move).
    pub claim_changes: usize,
}

#[must_use]
pub fn summarise_soak(rows: &[SoakRow]) -> SoakSummary {
    let mut summary = SoakSummary {
        rows: rows.len(),
        ..SoakSummary::default()
    };
    for (i, row) in rows.iter().enumerate() {
        if !row.reachable {
            summary.unreachable_rows += 1;
        }
        if row.trust_lost {
            summary.trust_lost_rows += 1;
        }
        if row.journal_errors > 0 {
            summary.journal_error_rows += 1;
        }
        if let Some(prev) = i.checked_sub(1).and_then(|p| rows.get(p)) {
            if prev.mode != row.mode {
                summary.mode_changes += 1;
            }
            if prev.claim != row.claim {
                summary.claim_changes += 1;
            }
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_hotfix_run_tracks_its_own_actuators() {
        let text = r#"{"t": 0.0, "skin1": 37.0, "skin2": 36.0, "vr": 42.0, "die": 48.0, "fan": "override:32", "limits": {"pl1": 12, "pl2": 12}, "power_watts": 6.0}
{"t": 5.0, "skin1": 37.2, "skin2": 36.2, "vr": 43.0, "die": 50.0, "fan": "override:32", "limits": {"pl1": 12, "pl2": 12}, "power_watts": 6.0}"#;
        let rows = parse_hotfix(text).expect("parse");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].duty, 32);
        let report = track_hotfix(&rows, 25.0);
        assert_eq!(report.rows, 2);
        assert!(report.skin_mae_c < 5.0);
    }

    #[test]
    fn a_malformed_line_names_itself() {
        let err = parse_hotfix("{\"t\": 0}\n").expect_err("missing fields");
        assert!(err.contains("line 1"), "{err}");
        assert!(parse_soak("{}").is_err());
    }

    #[test]
    fn soak_summary_counts_the_events_that_matter() {
        let text = r#"{"at":"a","claim":"auto:quiet","mode":"sv","trust_lost":"0","journal_errors":"0","reachable":true}
{"at":"b","claim":"auto:cool","mode":"sv","trust_lost":"1","journal_errors":"2","reachable":false}"#;
        let rows = parse_soak(text).expect("parse");
        let s = summarise_soak(&rows);
        assert_eq!(s.rows, 2);
        assert_eq!(s.claim_changes, 1);
        assert_eq!(s.trust_lost_rows, 1);
        assert_eq!(s.journal_error_rows, 1);
        assert_eq!(s.unreachable_rows, 1);
    }
}
