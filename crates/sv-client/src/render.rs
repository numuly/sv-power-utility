//! Small formatting helpers shared by the CLI and the tray.
//!
//! The full human status rendering still lives in the `sv` binary (it is CLI-specific); this
//! module only holds the rules both surfaces must agree on.

use std::collections::BTreeMap;

/// The hottest valid EC temperature, ignoring `None` registers (an invalid register is not a
/// zero). `None` when every sensor is unknown.
#[must_use]
pub fn max_temperature(temperatures: &BTreeMap<String, Option<f64>>) -> Option<f64> {
    temperatures
        .values()
        .filter_map(|value| *value)
        .fold(None, |acc: Option<f64>, value| {
            Some(acc.map_or(value, |acc| acc.max(value)))
        })
}
