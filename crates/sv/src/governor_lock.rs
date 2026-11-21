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
//!   * `/run/sv-sentinel` is `0755 sv:sv-ctl` (`governor.lock` 0644; the heartbeat already
//!     lives there). Since r114 T168 the group can read but not write, so only `sv` (the
//!     owner) or root (CAP_DAC_OVERRIDE) creates/replaces files.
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
/// `File::try_lock` is stable since Rust 1.89, which is why `[workspace.package]
/// rust-version` is 1.89 (TASKS r68 T91): the workspace must not declare an MSRV it cannot
/// compile. `libc` and new crates are ruled out by the task book.
///
/// # Errors
/// `ErrorKind::WouldBlock` when another governor holds it (the caller must NOT overwrite it,
/// and must NOT `pkill` it: it may be the deployed unit); any other I/O error when no usable
/// lock file can be opened at all (a missing runtime directory, an unreadable file). A
/// read-only file is NOT such an error: `flock` needs no write permission (see
/// [`open_for_lock`]).
pub fn acquire_governor_lock(path: &Path, config: &Path) -> io::Result<File> {
    let (file, writable) = open_for_lock(path)?;
    lock_file(file, writable, path, config)
}

/// Open the lock file, preferring read+write so the holder record can be written.
///
/// TASKS r68 T88: when only a permission / read-only-filesystem error stops the read+write
/// open, fall back to a READ-ONLY handle and lock that. `flock` is independent of the open
/// mode, so exclusivity still works -- only the holder record is skipped. Without this, a lock
/// file created once by a root-run debug governor (`0644 root:root`) became permanently
/// unopenable for the deployed `user=sv` governor, which then ran with a one-line warning and
/// NO protection: exactly the hole this lock exists to close.
fn open_for_lock(path: &Path) -> io::Result<(File, bool)> {
    match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => Ok((file, true)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            let file = OpenOptions::new().read(true).open(path)?;
            Ok((file, false))
        }
        Err(err) => Err(err),
    }
}

/// Lock an open file and (when possible) write the holder record.
fn lock_file(mut file: File, writable: bool, path: &Path, config: &Path) -> io::Result<File> {
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another governor holds the lock",
            ));
        }
        Err(TryLockError::Error(err)) => return Err(err),
    }
    if !writable {
        tracing::info!(
            target: "sv",
            "governor lock held (read-only; no holder record): {}",
            path.display()
        );
        return Ok(file);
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
    tracing::info!(target: "sv", "governor lock held: {}", path.display());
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
        // Held but silent: an older governor, or a read-only lock file (T88: the fallback
        // skips the record), or a hand-run `flock`.
        Ok(_) => "no holder record (another process holds the lock)".to_owned(),
        // The lock is held AND we cannot even read who holds it.
        Err(err) => format!("holder record unreadable ({err})"),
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
        let _env = crate::test_env::lock();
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
        // TASKS r141 S2: the close happens on `drop`; retry ONLY on `WouldBlock` (a real
        // transient), never on another error -- and name the kind + path when it persists.
        let mut last = None;
        // TASKS r168 S1 SIGN-OFF (Rust 2024 temporary drop order): the failed-attempt
        // `File` temporary now drops at the end of the match, before `last`. `File::drop`
        // only closes its fd (releasing the advisory flock); the loop keeps the SUCCESSFUL
        // holder in `last`, so there is never a second live holder. No lock/message side
        // effect depends on the old order.
        for _ in 0..100 {
            match acquire_governor_lock(&lock, &config) {
                Ok(file) => {
                    last = Some(Ok(file));
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    last = Some(Err(err));
                    std::thread::yield_now();
                }
                Err(err) => {
                    last = Some(Err(err));
                    break;
                }
            }
        }
        let again = last.expect("at least one attempt");
        assert!(
            again.is_ok(),
            "dropping the lock must release it ({}): {:?}",
            lock.display(),
            again.err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The path follows `SV_GOVERNOR_LOCK` when set, and the documented default otherwise.
    #[test]
    fn governor_lock_path_honours_the_override() {
        let _env = crate::test_env::lock();
        let default = lock_path();
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var(LOCK_ENV, "/tmp/opencode/r67-explicit.lock") };
        assert_eq!(
            lock_path(),
            PathBuf::from("/tmp/opencode/r67-explicit.lock")
        );
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var(LOCK_ENV) };
        assert_eq!(lock_path(), default);
        assert_eq!(default, PathBuf::from(DEFAULT_GOVERNOR_LOCK));
    }

    /// TASKS r68 T88: a lock HELD on a `0444` file is still refused -- a read-only lock file
    /// must never become "no protection". (The flock is taken on a separate read-only fd.)
    #[test]
    fn governor_lock_a_held_read_only_lock_is_still_refused() {
        let (dir, lock, config) = scratch("readonly-held");
        std::fs::write(&lock, "pid=1\n").expect("lock file");
        std::fs::set_permissions(&lock, std::os::unix::fs::PermissionsExt::from_mode(0o444))
            .expect("chmod");
        let held = File::open(&lock).expect("a read-only open works");
        held.try_lock().expect("the first accessor takes it");

        let err = acquire_governor_lock(&lock, &config)
            .expect_err("a held lock is refused even when the file is read-only");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r68 T88: a read-only, FREE file is lockable without a holder record (`flock`
    /// needs no write permission), and the normal path takes over after it is dropped.
    #[test]
    fn governor_lock_a_read_only_file_is_lockable_without_a_record() {
        let (dir, lock, config) = scratch("readonly-free");
        std::fs::write(&lock, "stale=1\n").expect("lock file");
        let file = File::open(&lock).expect("a read-only open works");
        let locked =
            lock_file(file, false, &lock, &config).expect("flock does not need write permission");
        // The record is stale, but it is NOT ours and we must not pretend otherwise.
        assert_eq!(
            std::fs::read_to_string(&lock).expect("readable"),
            "stale=1\n"
        );
        drop(locked);

        let _writer = acquire_governor_lock(&lock, &config).expect("free after the drop");
        assert!(
            std::fs::read_to_string(&lock)
                .expect("readable")
                .contains(&format!("pid={}", std::process::id()))
        );
        let _ = std::fs::remove_dir_all(&dir);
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
