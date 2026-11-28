#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! The one atomic writer for the small policy files (`/var/lib/sv/{tier,mode}`).
//!
//! Both the CLI (`sv mode`, `sv intent`) and the tray (its tier/mode menu) write these files.
//! They used to carry two near-identical implementations; the hardening (symlink refusal,
//! `create_new`, explicit `0644`, temp cleanup) only had to drift once to become a bug, so it
//! now lives here (round 18 S2).
//!
//! This module is deliberately **not** `sv-core`: `sv-core` is the pure, I/O-free domain
//! model. Policy-file I/O lives in `sv-client` (round-20 P6 merged the old `sv-policy` crate
//! in), and only here.
//!
//! Why write-through-rename: the target may be owned by root (the soak driver maintains it),
//! so writing it in place needs permission the desktop user does not have -- the trap that
//! made the tray buttons dead. The DIRECTORY is group-writable (`sv-ctl`), so creating our own
//! temp file there and renaming over the target needs only directory write, and the rename is
//! atomic for the governor reading it.
//!
//! Hardening rules:
//! - the temp file is opened `create_new` with an unpredictable name, so a planted symlink at
//!   the temp path makes the open fail instead of following it; and
//! - a symlink already sitting at `path` is refused outright. Renaming over it would replace
//!   the link (never follow it), but a swapped policy path is an anomaly the caller must see,
//!   not something to silently "fix".
//!
//! The mode is explicit (`0644`) because the governor and tray may run as different users;
//! relying on the caller's umask made an intent file unreadable and silently dead (TASKS S7).
#![forbid(unsafe_code)]

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

/// Write `value` (plus a trailing newline) to `path`, atomically.
///
/// The write lands on a fresh temp file in the same directory and only becomes visible via
/// `rename`. Any failure removes the temp file, so a refused symlink or a failed rename
/// cannot leave `.sv-policy.*.tmp` litter next to the real policy files.
///
/// # Errors
/// - `InvalidInput` when `path` itself is a symlink (the caller must see a swapped path).
/// - Any other I/O error from creating/writing the temp file or the final rename.
pub fn write_policy_file(path: &Path, value: &str) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to replace symlink {}", path.display()),
        ));
    }

    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".sv-policy.{}.{}.tmp",
        std::process::id(),
        unique_suffix()
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)?;
        file.write_all(format!("{value}\n").as_bytes())?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Write a **user-owned** XDG file atomically, creating its parent directories.
///
/// This is a deliberate sibling of [`write_policy_file`], not a duplicate: policy files are
/// system state (root/`sv-ctl`-owned, `0644`, never a symlink swap), while these are the
/// user's desktop entries (the parent directory may not exist yet, and the content is not a
/// policy value). It keeps the same rename discipline so a reader never sees a half-written
/// file, and it refuses a symlink at the target for the same reason.
///
/// # Errors
/// - `InvalidInput` when `path` itself is a symlink.
/// - Any I/O error creating the parent, the temp file, writing or renaming.
pub fn write_user_file(path: &Path, contents: &str) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to replace symlink {}", path.display()),
        ));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".sv-user.{}.{}.tmp",
        std::process::id(),
        unique_suffix()
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)?;
        file.write_all(contents.as_bytes())?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// A per-process unique suffix for temp file names.
///
/// Predictability is fine: `create_new` is what makes a planted path fail. This only avoids
/// colliding with our own earlier temp file (and names the test scratch directories).
#[must_use]
pub fn unique_suffix() -> u128 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    nanos ^ u128::from(COUNTER.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sv-policy-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    /// TASKS S2: a group member can replace the policy path with a symlink. The writer must
    /// fail loudly instead of landing root's write on whatever the link points at, and it must
    /// leave both the target and the link itself alone.
    #[test]
    fn policy_writes_refuse_a_symlink_and_leave_its_target_alone() {
        use std::os::unix::fs::symlink;

        let dir = scratch_dir("symlink");
        let outside = dir.join("outside");
        std::fs::write(&outside, "keep me\n").unwrap();
        let link = dir.join("tier");
        symlink(&outside, &link).unwrap();

        let err = write_policy_file(&link, "power-saver").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep me\n");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS S7: the governor runs as another user; a 0600 temp file made the intent dead.
    /// The shared writer keeps the explicit group-readable mode and the trailing newline.
    #[test]
    fn policy_writes_are_group_readable_regardless_of_umask() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = scratch_dir("mode");
        let path = dir.join("tier");
        write_policy_file(&path, "balanced").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_ne!(
            mode & 0o040,
            0,
            "group must be able to read the policy file"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "balanced\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed rename must not leave the temp file behind: callers retry, and litter in
    /// `/var/lib/sv` would accumulate across every refusal.
    #[test]
    fn a_failed_rename_removes_the_temporary_file() {
        let dir = scratch_dir("cleanup");
        let target = dir.join("target");
        std::fs::create_dir(&target).unwrap();

        let err = write_policy_file(&target, "x").unwrap_err();
        assert!(!err.to_string().is_empty());

        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".sv-policy.") && name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        assert!(target.is_dir(), "the failed target is untouched");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn suffixes_do_not_repeat() {
        assert_ne!(unique_suffix(), unique_suffix());
    }

    #[test]
    fn a_user_file_creates_its_parent_and_replaces_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "sv-client-user-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let path = dir.join("nested/entry.desktop");
        write_user_file(&path, "[Desktop Entry]\nName=x\n").expect("write");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "[Desktop Entry]\nName=x\n"
        );
        write_user_file(&path, "replaced\n").expect("replace");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "replaced\n");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().expect("dir"))
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_user_file_refuses_a_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "sv-client-user-link-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let target = dir.join("target");
        std::fs::write(&target, "keep").expect("target");
        let link = dir.join("entry");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(write_user_file(&link, "nope").is_err());
        assert_eq!(std::fs::read_to_string(&target).expect("target"), "keep");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
