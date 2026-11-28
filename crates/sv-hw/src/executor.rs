//! The executor loop: turn a decided [`Plan`] into ACPI calls.
//!
//! The mode lives here, not at the call sites, so "shadow cannot write" is a
//! **structural** property: there is exactly one place that consults the mode, and
//! every write action goes through it. A future write action cannot forget it.

use crate::acpi::{Acpi, AcpiAction, AcpiError};
use crate::planner::Plan;
use crate::platform;
use std::collections::BTreeMap;
use sv_ipc::EcState;

pub use sv_core::RunMode;

/// What one run did.
#[derive(Clone, Debug, PartialEq)]
pub struct Execution {
    /// Every read action paired with its result, in plan order.
    pub readings: Vec<(AcpiAction, Result<String, AcpiError>)>,
    /// Rendered payloads that were actually SENT, in plan order: every read (whether or not it
    /// succeeded -- a failed read is still recorded in `readings`) and every live write that
    /// succeeded. A write that FAILED is not here: it is in `failed`.
    pub executed: Vec<String>,
    /// Rendered payloads that were planned but NOT sent, because of the mode.
    pub skipped: Vec<String>,
    /// The raw reply of every live write that SUCCEEDED, in plan order (TASKS S12).
    ///
    /// The mailbox is write-only: this reply is the ONLY thing the EC says back, and until
    /// now it was thrown away. The `--log-raw-writes` diagnostic prints it, so "an empty
    /// answer is the success shape" can be checked against the machine instead of assumed.
    pub write_replies: Vec<(String, String)>,
    /// Writes that were attempted in live mode and **failed**, with the reason.
    ///
    /// This exists because the first version discarded the error (`let _ = acpi.call(...)`)
    /// and still listed the payload as sent — so a write that never reached the EC came
    /// back as an ack. The whole value of this executor is that its answer means something.
    pub failed: Vec<(String, AcpiError)>,
}

/// Decide-and-act.
///
/// Reads always execute (in both modes): reading is how the shadow phase compares
/// against the live executor. Writes execute only in [`RunMode::Live`]; in shadow they
/// are recorded in [`Execution::skipped`] so the caller can report exactly what it
/// would have written.
pub fn run(acpi: &mut dyn Acpi, plan: &Plan, mode: RunMode) -> Execution {
    let mut readings = Vec::new();
    let mut executed = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    let mut write_replies = Vec::new();
    for action in &plan.actions {
        let expr = platform::render(action);
        if action.is_read() {
            let result = acpi.call(&expr);
            readings.push((*action, result));
            executed.push(expr);
            continue;
        }
        if mode == RunMode::Live {
            match acpi.call(&expr) {
                Ok(reply) => {
                    write_replies.push((expr.clone(), reply));
                    executed.push(expr);
                }
                Err(err) => failed.push((expr, err)),
            }
        } else {
            skipped.push(expr);
        }
    }
    Execution {
        readings,
        executed,
        skipped,
        failed,
        write_replies,
    }
}

/// Parse an integer the way `acpi_call` prints them and the deployed Python reads
/// them (`int(raw, 0)`): an optional `0x`/`0X` prefix means hex, otherwise decimal.
///
/// Rust's `from_str` accepts no prefix, so this is not optional politeness -- without
/// it every real reading parses as "no reading".
#[must_use]
pub fn parse_acpi_int(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let (negative, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let value = match body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        Some(hex) => i64::from_str_radix(hex, 16).ok()?,
        None => body.parse::<i64>().ok()?,
    };
    Some(if negative { -value } else { value })
}

/// Deci-Kelvin -> °C, with the validity window the `EC50` AML method itself applies.
///
/// `0xFFFF` and anything at/above `0x1088` mean "no reading"; below `0x0AAC` the AML
/// substitutes `0x0B10`. Faithful to `sv-spec` v1 §4, and to the deployed Python.
#[must_use]
pub fn deci_kelvin_to_c(raw: &str) -> Option<f64> {
    let full = parse_acpi_int(raw)?;
    // TASKS S10 (round 26): the ACPI error sentinels (`0xffff0000`, `0xffffffff`) have all-ones
    // high bits. Truncating to 16 bits first made them look like a 10.05 C reading.
    if (full >> 16) == 0xFFFF {
        return None;
    }
    let value = full & 0xFFFF;
    if value == 0xFFFF || value >= 0x1088 {
        return None;
    }
    let value = if value < 0x0AAC { 0x0B10 } else { value };
    Some(((value as f64 / 10.0 - 273.15) * 100.0).round() / 100.0)
}

/// Assemble the typed telemetry from a plan's readings.
///
/// **Per-sensor, not all-or-nothing (§7.10-C8):** a refused EC register reads as `None` for
/// THAT sensor (unknown) and the rest of the state stays usable, so one bad register no longer
/// blanks every temperature. Root-scope flags degrade to `"unavailable"`.
pub fn state_from_readings(readings: &[(AcpiAction, Result<String, AcpiError>)]) -> EcState {
    let mut temperatures_c: BTreeMap<String, Option<f64>> = BTreeMap::new();
    let mut aml: BTreeMap<String, String> = BTreeMap::new();
    let mut platform_flags: BTreeMap<String, String> = BTreeMap::new();
    for (action, result) in readings {
        match action {
            AcpiAction::Ec50(reg) => {
                let name = platform::TEMPERATURE_REGISTERS
                    .iter()
                    .find(|(_, r)| r == reg)
                    .map_or("unknown", |(n, _)| *n);
                let value = result.as_ref().ok().and_then(|raw| deci_kelvin_to_c(raw));
                temperatures_c.insert(name.to_owned(), value);
            }
            AcpiAction::EcRead(name) => {
                if let Ok(raw) = result {
                    aml.insert((*name).to_owned(), raw.clone());
                }
            }
            AcpiAction::RootRead(name) => {
                let value = match result {
                    Ok(raw) => raw.clone(),
                    Err(_) => "unavailable".to_owned(),
                };
                platform_flags.insert((*name).to_owned(), value);
            }
            _ => {}
        }
    }
    EcState {
        temperatures_c,
        aml,
        platform: platform_flags,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acpi::MockAcpi;
    use crate::planner::{Context, plan};
    use sv_core::{Curve, Spp};
    use sv_ipc::Request;

    #[test]
    fn shadow_executes_reads_and_skips_every_write() {
        let mut acpi = MockAcpi::new();
        let p = plan(
            &Request::ApplySystemPowerProfile { spp: Spp::Balanced },
            &Context::default(),
        );
        let ex = run(&mut acpi, &p, RunMode::Shadow);
        assert_eq!(acpi.calls.len(), ex.executed.len());
        assert!(ex.readings.is_empty(), "a mode change plans no reads");
        assert_eq!(ex.skipped.len(), 4, "release _FSL, SEFM, SEPL, curve");
        assert!(ex.skipped.iter().all(|s| s.contains("EC88")
            || s.contains("SEFM")
            || s.contains("SEPL")
            || s.contains("_FSL")));
    }

    #[test]
    fn live_executes_the_writes_through_the_same_path() {
        let mut acpi = MockAcpi::new();
        let p = plan(
            &Request::ApplySystemPowerProfile { spp: Spp::Balanced },
            &Context::default(),
        );
        let ex = run(&mut acpi, &p, RunMode::Live);
        assert!(ex.skipped.is_empty());
        assert_eq!(ex.executed.len(), acpi.calls.len());
        assert_eq!(acpi.calls.len(), 4);
    }

    #[test]
    fn shadow_still_reads_for_real() {
        let mut acpi = MockAcpi::with_responses(&[
            "0xc16", "0xbf5", "0xFFFF", "0x0aab", "0x1088", "0x1", "0x1", "0xa", "0x0", "0x1",
            "0x0",
        ]);
        let p = plan(&Request::State, &Context::default());
        let ex = run(&mut acpi, &p, RunMode::Shadow);
        assert_eq!(ex.skipped.len(), 0, "a read plan has nothing to skip");
        let state = state_from_readings(&ex.readings);
        assert_eq!(state.temperatures_c["memory"], Some(36.25));
        assert_eq!(state.temperatures_c["skin1"], Some(32.95));
        assert_eq!(
            state.temperatures_c["skin2"], None,
            "0xFFFF is 'no reading'"
        );
        assert_eq!(
            state.temperatures_c["vr"],
            Some(10.05),
            "below the floor clamps"
        );
        assert_eq!(
            state.temperatures_c["charger1"], None,
            ">= 0x1088 is 'no reading'"
        );
        assert_eq!(state.aml["PEN1"], "0xa");
        assert_eq!(state.platform["PWRS"], "0x1");
    }

    #[test]
    fn a_failed_ec_read_yields_per_sensor_none_not_a_whole_failure() {
        let mut acpi = MockAcpi::new();
        acpi.fail = true;
        let p = plan(&Request::State, &Context::default());
        let ex = run(&mut acpi, &p, RunMode::Shadow);
        assert!(
            ex.readings
                .iter()
                .any(|(a, r)| !matches!(a, AcpiAction::RootRead(_)) && r.is_err()),
            "the failed EC read must be visible in `readings`"
        );
        // C8: every refused register reads as `None` for that sensor, but the state is still
        // returned (not a `Refused`), so the governor keeps whatever else it could read.
        let failed = state_from_readings(&ex.readings);
        assert!(failed.temperatures_c.values().all(Option::is_none));
        assert!(failed.aml.is_empty());

        let readings = vec![
            (AcpiAction::Ec50(0x66), Ok("0xc16".to_owned())),
            (
                AcpiAction::RootRead("PWRS"),
                Err(AcpiError::Refused {
                    expr: String::from(r"\PWRS"),
                    response: "Error: AE_NOT_FOUND".to_owned(),
                }),
            ),
        ];
        let state = state_from_readings(&readings);
        assert_eq!(state.platform["PWRS"], "unavailable");
        assert_eq!(state.temperatures_c["memory"], Some(36.25));
    }

    #[test]
    fn a_failed_aml_register_is_omitted_so_the_daemon_can_treat_it_as_unknown() {
        // TASKS S4: only the failed register is dropped; the daemon then refuses to call the
        // incomplete pair a "firmware move".
        let readings = vec![
            (
                AcpiAction::EcRead("CEFM"),
                Err(AcpiError::Refused {
                    expr: String::from(r"\CEFM"),
                    response: "Error: AE_NOT_FOUND".to_owned(),
                }),
            ),
            (AcpiAction::EcRead("EPLE"), Ok("0x1".to_owned())),
        ];
        let state = state_from_readings(&readings);
        assert!(!state.aml.contains_key("CEFM"));
        assert_eq!(state.aml["EPLE"], "0x1");
    }

    #[test]
    fn deci_kelvin_window_matches_the_aml() {
        assert_eq!(deci_kelvin_to_c("0xc16"), Some(36.25));
        assert_eq!(deci_kelvin_to_c("0xFFFF"), None);
        assert_eq!(deci_kelvin_to_c("0x1088"), None);
        assert_eq!(deci_kelvin_to_c("0x0aab"), Some(10.05));
        assert_eq!(deci_kelvin_to_c("0x0aac"), Some(0.05));
        assert_eq!(deci_kelvin_to_c("garbage"), None);
        assert_eq!(deci_kelvin_to_c("0xFFFFFFFF"), None);
        // TASKS S10: the ACPI error form with all-ones high bits is NOT 10.05 C.
        assert_eq!(deci_kelvin_to_c("0xffff0000"), None);
        // Decimal input is accepted too, as `int(raw, 0)` does.
        assert_eq!(deci_kelvin_to_c("3094"), Some(36.25));
        assert_eq!(parse_acpi_int("0xb5"), Some(0xB5));
        assert_eq!(parse_acpi_int("10"), Some(10));
        assert_eq!(parse_acpi_int("0x"), None);
    }

    #[test]
    fn mode_parses_only_the_two_names_and_never_defaults_to_live() {
        assert_eq!(RunMode::parse("shadow"), Ok(RunMode::Shadow));
        assert_eq!(RunMode::parse("live"), Ok(RunMode::Live));
        assert_eq!(RunMode::parse("  shadow "), Ok(RunMode::Shadow));
        for bad in ["", "LIVE", "Live", "on", "true"] {
            assert!(RunMode::parse(bad).is_err(), "{bad:?} must not parse");
        }
        // Round trip, so a config written from `as_str` always reads back.
        for mode in [RunMode::Shadow, RunMode::Live] {
            assert_eq!(RunMode::parse(mode.as_str()), Ok(mode));
        }
    }

    #[test]
    fn curve_writes_are_writes_not_reads() {
        for action in [
            AcpiAction::Fsl(0),
            AcpiAction::Sefm(1),
            AcpiAction::Sepl(1),
            AcpiAction::Ec88 {
                cmd: 0xB5,
                reg: 0x79,
                lo: Curve::Cool.byte(),
                hi: 0,
            },
        ] {
            assert!(!action.is_read(), "{action:?} must be a write");
        }
        for action in [
            AcpiAction::Ec50(0x66),
            AcpiAction::EcRead("CEFM"),
            AcpiAction::RootRead("PWRS"),
        ] {
            assert!(action.is_read(), "{action:?} must be a read");
        }
    }
}
