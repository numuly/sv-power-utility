//! ACPI access — the only module that talks to `/proc/acpi/call`.
//!
//! Split into a structured [`AcpiAction`] (what to do) and an [`Acpi`] transport
//! (how to do it), so the decisions are testable without a machine and the ordered
//! sequences can be asserted directly rather than inferred from logs.

use std::path::Path;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The fd protocol: seek, write, seek, read -- against a regular file, which exercises
    /// the mechanics (the mailbox's semantics need a proc file and are tested via
    /// `interpret`).
    #[test]
    fn the_held_fd_round_trips_through_one_descriptor() {
        let path = std::env::temp_dir().join(format!("sv-acpi-fd-{}", std::process::id()));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        std::fs::write(&path, b"0x3c").unwrap();
        let _cleanup = Cleanup(path.clone());

        let mut acpi = ProcAcpi::open(&path).expect("open");
        // Two calls in a row prove the offset is reset between them, not carried over.
        assert_eq!(acpi.call("\\_SB.EC50 0x66").unwrap(), "\\_SB.EC50 0x66");
        assert_eq!(acpi.call("\\_SB.EC50 0x67").unwrap(), "\\_SB.EC50 0x67");
        // A missing mailbox fails at OPEN -- which is the whole point of holding the fd.
        assert!(ProcAcpi::open(Path::new("/nonexistent/acpi/call")).is_err());
    }

    #[test]
    fn an_aml_error_is_a_refusal_and_a_null_padded_answer_is_trimmed() {
        match interpret("Error: AE_NOT_FOUND\n", "\\_SB.Nope") {
            Err(AcpiError::Refused { response, .. }) => {
                assert!(response.contains("AE_NOT_FOUND"), "{response}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(
            interpret("0xc04\0\0\n", "\\_SB.EC50 0x66").unwrap(),
            "0xc04"
        );
        assert_eq!(interpret("  0x0  \n", "x").unwrap(), "0x0");
        // The measured success shapes of every write kind on this machine (TASKS S12): a write
        // ANSWERS something, so an empty answer is not a success.
        assert_eq!(interpret("0x0\n", "_FSL").unwrap(), "0x0");
        assert_eq!(interpret("0xffff0000\n", "EC88").unwrap(), "0xffff0000");
        assert!(matches!(interpret("", "x"), Err(AcpiError::Empty { .. })));
        assert!(matches!(
            interpret("\0\0\n ", "x"),
            Err(AcpiError::Empty { .. })
        ));
    }

    /// TASKS S11 (round 27): uid 0 is refused even though the name is not the literal "root"
    /// check the config already performs (the name lookup is the injectable seam).
    #[test]
    fn drop_privileges_refuses_uid_zero() {
        let err = super::drop_privileges("root").expect_err("uid 0 must be refused");
        assert!(err.contains("uid 0"), "{err}");
    }
}

/// One AML invocation, kept structured rather than pre-rendered so the call sites,
/// the argument encoding **and** their order are all assertable in tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpiAction {
    /// `EC88(cmd, reg, lo, hi)` — the EC mailbox transaction.
    Ec88 { cmd: u8, reg: u8, lo: u8, hi: u8 },
    /// `SEFM(mode)` — firmware fan mode; its `REFM` pass re-derives `0x79`.
    Sefm(u8),
    /// `SEPL(mode)` — firmware power limits; its `REPL` pass re-derives `0xCA/0xCB`.
    Sepl(u8),
    /// `TFN1._FSL(step)` — fan-speed override; `0` releases the curve.
    Fsl(u8),
    /// `EC50(reg)` — read one temperature (deci-Kelvin).
    Ec50(u8),
    /// Read an EC0-scope object (`CEFM`, `EPLE`, `PEN1`, `PEN2`).
    EcRead(&'static str),
    /// Read a root-scope object (`\PWRS`, `\S0IX`), which takes no EC prefix.
    RootRead(&'static str),
}

impl AcpiAction {
    /// Reads have no side effect on the EC; everything else writes.
    ///
    /// This is the single classification the executor trusts when deciding whether
    /// an action may run in shadow mode, so it lives next to the action variants
    /// rather than in a `match` at some call site.
    #[must_use]
    pub const fn is_read(&self) -> bool {
        matches!(self, Self::Ec50(_) | Self::EcRead(_) | Self::RootRead(_))
    }
}

/// Why an ACPI call failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AcpiError {
    /// The AML itself reported an error (`Error: AE_...`). Not an OS failure.
    #[error("{expr}: {response}")]
    Refused { expr: String, response: String },
    /// The transport could not complete (missing `/proc/acpi/call`, IO error).
    ///
    /// The field is named `detail`, not `source`: `thiserror` treats a field called
    /// `source` as the error source and requires it to implement `Error`, while this
    /// is just the OS message as text.
    #[error("{expr}: {detail}")]
    Io { expr: String, detail: String },
    /// The mailbox answered with nothing at all.
    ///
    /// Measured on this machine (2026-11-08, `sv-hw --log-raw-writes`): a successful write
    /// answers `0x0` (`_FSL`) or `0xffff0000` (`EC88`), and a read answers a value. An empty
    /// answer therefore is **not** the success shape -- it means the AML did not run.
    #[error("{expr}: empty reply from the mailbox (nothing executed)")]
    Empty { expr: String },
}

/// The transport. A trait so the whole decision layer is testable against a mock.
pub trait Acpi: Send {
    fn call(&mut self, expr: &str) -> Result<String, AcpiError>;
}

/// Production transport: **one held file descriptor**, opened once, then privileges dropped.
///
/// Not the obvious open-per-call, for two reasons that both matter here:
///
/// * the EC must have exactly **one** serialized accessor (DESIGN.md §1.2-7), and a
///   multi-call sequence must run without anything interleaving -- a two-step
///   write-then-read on a shared file is what a second process would race;
/// * `/proc/acpi/call` is procfs, recreated `0660 root:root` by the module, so its
///   permissions cannot be loosened persistently. Permissions are checked at **open**,
///   which is why holding the fd is the only way an unprivileged process can keep using
///   it -- and that is what lets this executor run without root (ROADMAP §13.4).
#[derive(Debug)]
pub struct ProcAcpi {
    file: std::fs::File,
}

impl ProcAcpi {
    /// Open the mailbox. **Does not drop privileges** -- see [`drop_privileges`], and the
    /// ordering note there: the socket has to be published while still privileged too.
    ///
    /// # Errors
    /// Fails when the mailbox cannot be opened.
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        Ok(Self { file })
    }
}

/// Drop to `name`'s gid and uid, **gid first**: after `setuid` the process may no longer be
/// allowed to `setgid`, so the reverse order would silently leave the old group in place.
///
/// Call this only after everything that needs privilege is done -- opening the EC mailbox
/// **and publishing the control socket** (bind + chmod inside the runtime directory). It is
/// an explicit step rather than part of the open so that ordering is visible at the call
/// site: the privileged window is those few operations, and nothing else.
///
/// Uses `nix`'s safe wrappers, so the crate's `#![forbid(unsafe_code)]` stands.
///
/// # Errors
/// Fails when the user is unknown or the kernel refuses the change.
pub fn drop_privileges(name: &str) -> Result<(), String> {
    use nix::unistd::{setgid, setgroups, setuid, Gid, Uid, User};

    let user = User::from_name(name)
        .map_err(|e| format!("cannot look up user {name:?}: {e}"))?
        .ok_or_else(|| format!("user {name:?} does not exist"))?;
    // TASKS S11 (round 27): reject by UID, not by the name. A aliased uid-0 account would
    // otherwise keep Uid 0 / CapEff and the "drop" would be a no-op.
    if user.uid.is_root() {
        return Err(format!(
            "run_as {name:?} resolves to uid 0: refusing (the privilege drop would keep root;              CapEff must be 0)"
        ));
    }
    // Drop the caller's SUPPLEMENTARY groups first: setgid/setuid alone leave root's groups in
    // place, an incomplete de-privilege (SV-TASKS §7.3 audit).
    setgroups(&[user.gid]).map_err(|e| format!("setgroups: {e}"))?;
    setgid(Gid::from_raw(user.gid.as_raw())).map_err(|e| format!("setgid: {e}"))?;
    setuid(Uid::from_raw(user.uid.as_raw())).map_err(|e| format!("setuid: {e}"))?;
    Ok(())
}

impl Acpi for ProcAcpi {
    fn call(&mut self, expr: &str) -> Result<String, AcpiError> {
        use std::io::{Read, Seek, SeekFrom, Write};

        let io = |detail: std::io::Error| AcpiError::Io {
            expr: expr.to_owned(),
            detail: detail.to_string(),
        };
        // Both directions start at offset 0: the write lands at the offset and the read
        // consumes from it, so a stale offset would return the previous answer (or nothing).
        self.file.seek(SeekFrom::Start(0)).map_err(io)?;
        self.file.write_all(expr.as_bytes()).map_err(io)?;
        self.file.seek(SeekFrom::Start(0)).map_err(io)?;
        let mut raw = String::new();
        self.file.read_to_string(&mut raw).map_err(io)?;
        interpret(&raw, expr)
    }
}

/// Interpret a raw mailbox answer.
///
/// Pure, and split out on purpose: a regular file cannot stand in for the mailbox in a
/// test (writing to the file REPLACES the answer, while the mailbox executes the write and
/// stores a result), so the refusal and trimming rules are tested here and the fd
/// mechanics are tested separately.
///
/// # Errors
/// [`AcpiError::Refused`] when the AML itself reported an error, and [`AcpiError::Empty`] when
/// the mailbox said nothing at all.
///
/// Empty used to be `Ok("")`: a write that never executed came back as an ack, which made a
/// refused `0x79`/`_FSL` write look applied. TASKS S12 established the real success shapes on
/// the machine (`0x0`, `0xffff0000`) instead of assuming.
pub fn interpret(raw: &str, expr: &str) -> Result<String, AcpiError> {
    // Trim whitespace, then NUL padding, then whitespace again: the mailbox can answer with
    // either order (`0xc04` + padding, or padding + a newline), and the first version only
    // handled the first -- a trailing newline after the padding defeated it.
    let out = raw.trim().trim_end_matches('\0').trim().to_owned();
    if out.is_empty() {
        return Err(AcpiError::Empty {
            expr: expr.to_owned(),
        });
    }
    if out.starts_with("Error:") {
        return Err(AcpiError::Refused {
            expr: expr.to_owned(),
            response: out,
        });
    }
    Ok(out)
}

/// A recording transport for tests (and for a future `--dry-run` mode).
#[derive(Clone, Debug)]
pub struct MockAcpi {
    /// Every expression passed to [`Acpi::call`], in order.
    pub calls: Vec<String>,
    /// Canned responses, consumed in order; exhausted responses fall back to
    /// `default_response`.
    pub responses: std::collections::VecDeque<String>,
    /// What to answer once `responses` runs out.
    pub default_response: String,
    /// When set, every call fails with [`AcpiError::Refused`].
    pub fail: bool,
    /// When set, only the call at this 0-based index fails (a PARTIAL write, TASKS S10).
    pub fail_at: Option<usize>,
}

impl MockAcpi {
    #[must_use]
    pub fn new() -> Self {
        Self {
            calls: Vec::new(),
            responses: std::collections::VecDeque::new(),
            default_response: "0x0".to_owned(),
            fail: false,
            fail_at: None,
        }
    }

    /// A mock that answers the given responses in order.
    #[must_use]
    pub fn with_responses(responses: &[&str]) -> Self {
        let mut m = Self::new();
        m.responses = responses.iter().map(|s| (*s).to_owned()).collect();
        m
    }
}

impl Default for MockAcpi {
    fn default() -> Self {
        Self::new()
    }
}

impl Acpi for MockAcpi {
    fn call(&mut self, expr: &str) -> Result<String, AcpiError> {
        let index = self.calls.len();
        self.calls.push(expr.to_owned());
        if self.fail || self.fail_at == Some(index) {
            return Err(AcpiError::Refused {
                expr: expr.to_owned(),
                response: "Error: AE_NOT_FOUND".to_owned(),
            });
        }
        Ok(self
            .responses
            .pop_front()
            .unwrap_or_else(|| self.default_response.clone()))
    }
}
