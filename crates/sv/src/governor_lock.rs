//! The single-GOVERNOR lock (TASKS r67 T88).
//!
//! `sv-hw` enforces "one EC accessor at a time" (`server::acquire_accessor_lock`), but the
//! GOVERNOR had no equivalent: two `sv` daemons (a leftover `./target/debug/sv` from a
//! terminal, plus the deployed unit) both re-assert power limits and the fan curve on their
//! own schedules, and the EC writer happily obeys both. They are not EC writers, so no lock
//! caught them -- but "who is in control" becomes a race (found for real in r66: two stale
//! debug governors had been running for 18-21 h).
//!
//! Where the lock lives matters and is not free:
//!   * `/run/sv` is `sv-hw`'s `RuntimeDirectory=sv` (`0750 root:sv-ctl`) -- `sv` cannot write
//!     there;
//!   * `/tmp` is useless because `sv.service` sets `PrivateTmp=yes` (two processes in
//!     different namespaces);
//!   * `/run/sv-sentinel` is `0775 sv:sv-ctl` (the heartbeat already lives there).
//!
//! The mechanism is `std::fs::File::try_lock` (non-blocking; `WouldBlock` = held), so this
//! needs no `libc` and no new crate. The holder's `pid`/`exe`/`config` are written into the
//! file so a refused start can name WHO holds it instead of failing silently.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The default lock path (`sv` can write it; see the module docs).
pub const DEFAULT_GOVERNOR_LOCK: &str = "/run/sv-sentinel/governor.lock";

/// The override, for drills and tests. Production never sets it.
pub const LOCK_ENV: &str = "SV_GOVERNOR_LOCK";

/// The lock path this process should use.
#[must_use]
pub fn lock_path() -> PathBuf {
    std::env::var_os(LOCK_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_GOVERNOR_LOCK))
}

/// Take the governor lock, recording who holds it.
///
/// `File::try_lock` is stable since Rust 1.89 while this workspace still DECLARES MSRV 1.85
/// (`Cargo.toml`). Raising the MSRV is a project decision, not this task's; every machine
/// that builds this crate runs rustc 1.93+/1.99 (see `rust-toolchain.toml` and AGENTS.md), so
/// the allow is scoped to this call instead of a silent bump. `libc` and new crates are
/// ruled out by the task book.
///
/// # Errors
/// `ErrorKind::WouldBlock` when another governor holds it (the caller must NOT overwrite it,
/// and must NOT `pkill` it: it may be the deployed unit); any other I/O error when the file
/// cannot be opened or written.
pub fn acquire_governor_lock(path: &Path, config: &Path) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    #[allow(clippy::incompatible_msrv)] // see the doc comment above
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another governor holds the lock",
            ))
        }
        Err(TryLockError::Error(err)) => return Err(err),
    }
    // Only the holder writes here, and only after it owns the lock, so the record can never
    // describe a process that does not hold it.
    let exe = std::env::current_exe()
        .map(|exe| exe.display().to_string())
        .unwrap_or_else(|_| "unknown".to_owned());
    let text = format!(
        "pid={}\nexe={exe}\nconfig={}\n",
        std::process::id(),
        config.display()
    );
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    Ok(file)
}

/// The holder record, flattened onto one line for a journal message.
#[must_use]
pub fn describe_holder(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        _ => "no holder record (a governor that died before writing one?)".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "sv-governor-lock-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("tmpdir");
        (dir.clone(), dir.join("governor.lock"), dir.join("sv.conf"))
    }

    /// The lock is exclusive across opens, names the holder, and is released on drop.
    #[test]
    fn governor_lock_is_exclusive_and_names_its_holder() {
        let (dir, lock, config) = scratch("exclusive");
        let first = acquire_governor_lock(&lock, &config).expect("the first governor takes it");
        let held = std::fs::read_to_string(&lock).expect("holder record");
        assert!(
            held.contains(&format!("pid={}", std::process::id())),
            "{held}"
        );
        assert!(held.contains("config="), "{held}");

        let err = acquire_governor_lock(&lock, &config)
            .expect_err("a second governor must be refused, not block");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert!(describe_holder(&lock).contains(&format!("pid={}", std::process::id())));

        drop(first);
        assert!(
            acquire_governor_lock(&lock, &config).is_ok(),
            "dropping the lock must release it (a crashed governor leaves no stale lock)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The path follows `SV_GOVERNOR_LOCK` when set, and the documented default otherwise.
    #[test]
    fn governor_lock_path_honours_the_override() {
        let default = lock_path();
        std::env::set_var(LOCK_ENV, "/tmp/opencode/r67-explicit.lock");
        assert_eq!(
            lock_path(),
            PathBuf::from("/tmp/opencode/r67-explicit.lock")
        );
        std::env::remove_var(LOCK_ENV);
        assert_eq!(lock_path(), default);
        assert_eq!(default, PathBuf::from(DEFAULT_GOVERNOR_LOCK));
    }

    /// A lock file with no record (a dead governor) still names something useful.
    #[test]
    fn governor_lock_describes_an_empty_record() {
        let (dir, lock, _config) = scratch("empty");
        std::fs::write(&lock, "").expect("empty lock file");
        assert!(describe_holder(&lock).contains("no holder record"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
