//! Small formatting helpers shared by the CLI and the tray.
//!
//! The full human status rendering still lives in the `sv` binary (it is CLI-specific); this
//! module only holds the rules both surfaces must agree on.

use std::collections::BTreeMap;

/// The hottest valid EC temperature, ignoring `None` registers (an invalid register is not a
/// zero). `None` when every sensor is unknown.
///
/// TASKS D3: this is `sv_core::hottest` over the map's values -- one fold, not a second copy
/// that could drift from the governor's own maximum.
#[must_use]
pub fn max_temperature(temperatures: &BTreeMap<String, Option<f64>>) -> Option<f64> {
    temperatures
        .values()
        .filter_map(|value| *value)
        .fold(None, |acc: Option<f64>, value| {
            sv_core::hottest(acc, Some(value))
        })
}
