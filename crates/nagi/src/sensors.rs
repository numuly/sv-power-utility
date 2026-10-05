//! Temperature sensing — read-only sysfs, no privilege needed.
//!
//! Ported from the Python `read_temp_c`: the maximum of the `coretemp`
//! package temperature and the `TCPU` thermal zone, in whole °C. A missing
//! sensor yields `None`, never a guess (DESIGN.md §4.2).

use std::path::Path;

/// Read the hottest available package/TCPU temperature in whole °C.
#[must_use]
pub fn read_temp_c() -> Option<i32> {
    read_temp_c_in(Path::new("/sys"))
}

/// Root-injectable variant for tests.
#[must_use]
pub fn read_temp_c_in(sys: &Path) -> Option<i32> {
    let mut values: Vec<i32> = Vec::new();

    // coretemp: hwmon*/name == "coretemp", temp1_input in millidegrees.
    if let Ok(entries) = std::fs::read_dir(sys.join("class/hwmon")) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if file_trim(&dir.join("name")).as_deref() == Some("coretemp") {
                if let Some(milli) =
                    file_trim(&dir.join("temp1_input")).and_then(|s| s.parse::<i64>().ok())
                {
                    values.push((milli / 1000) as i32);
                }
            }
        }
    }

    // thermal_zone*: type == "TCPU", temp in millidegrees.
    if let Ok(entries) = std::fs::read_dir(sys.join("class/thermal")) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if file_trim(&dir.join("type")).as_deref() == Some("TCPU") {
                if let Some(milli) =
                    file_trim(&dir.join("temp")).and_then(|s| s.parse::<i64>().ok())
                {
                    values.push((milli / 1000) as i32);
                }
            }
        }
    }

    values.into_iter().max()
}

fn file_trim(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
}
