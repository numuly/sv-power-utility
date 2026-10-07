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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A fake sysfs tree that removes itself on drop.
    ///
    /// This helper used to return a bare `PathBuf` and never clean up, so every test
    /// run left three directories behind in `/tmp` (about sixty had accumulated by
    /// 2026-10-06). A guard is the smallest fix that cannot be forgotten at a call site.
    struct TempTree(std::path::PathBuf);

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl std::ops::Deref for TempTree {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    /// Build a fake `<root>/class/{hwmon,thermal}` tree. `None` writes a
    /// non-matching sensor so it is ignored.
    fn fake_sys(coretemp_milli: Option<i64>, tcpu_milli: Option<i64>) -> TempTree {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("nagi-sys-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let hw = root.join("class/hwmon/hwmon0");
        std::fs::create_dir_all(&hw).unwrap();
        match coretemp_milli {
            Some(m) => {
                std::fs::write(hw.join("name"), "coretemp").unwrap();
                std::fs::write(hw.join("temp1_input"), m.to_string()).unwrap();
            }
            None => std::fs::write(hw.join("name"), "acpitz").unwrap(),
        }

        let tz = root.join("class/thermal/thermal_zone0");
        std::fs::create_dir_all(&tz).unwrap();
        match tcpu_milli {
            Some(m) => {
                std::fs::write(tz.join("type"), "TCPU").unwrap();
                std::fs::write(tz.join("temp"), m.to_string()).unwrap();
            }
            None => std::fs::write(tz.join("type"), "acpitz").unwrap(),
        }
        TempTree(root)
    }

    #[test]
    fn takes_the_max_of_coretemp_and_tcpu() {
        let root = fake_sys(Some(45_000), Some(50_000));
        assert_eq!(read_temp_c_in(&root), Some(50));
        let root = fake_sys(Some(52_000), Some(48_000));
        assert_eq!(read_temp_c_in(&root), Some(52));
    }

    #[test]
    fn ignores_non_matching_sensors_and_returns_none() {
        // Only acpitz/non-TCPU present -> no usable temperature.
        let root = fake_sys(None, None);
        assert_eq!(read_temp_c_in(&root), None);
    }
}
