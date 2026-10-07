//! ACPI access — the only module that talks to `/proc/acpi/call`.
//!
//! Split into a structured [`AcpiAction`] (what to do) and an [`Acpi`] transport
//! (how to do it), so the decisions are testable without a machine and the ordered
//! sequences can be asserted directly rather than inferred from logs.

use std::path::PathBuf;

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
}

/// The transport. A trait so the whole decision layer is testable against a mock.
pub trait Acpi: Send {
    fn call(&mut self, expr: &str) -> Result<String, AcpiError>;
}

/// Production transport: write the expression, then read the result back.
///
/// Synchronous on purpose. The EC must have exactly **one** serialized accessor
/// (DESIGN.md §1.2-7), and a multi-call sequence (`_FSL 0` then the curve write)
/// must run without anything interleaving between the calls — a two-step
/// write-then-read on a shared file is exactly what a second process would race.
#[derive(Clone, Debug)]
pub struct ProcAcpi {
    path: PathBuf,
}

impl ProcAcpi {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl Default for ProcAcpi {
    fn default() -> Self {
        Self::new("/proc/acpi/call")
    }
}

impl Acpi for ProcAcpi {
    fn call(&mut self, expr: &str) -> Result<String, AcpiError> {
        let io = |detail: std::io::Error| AcpiError::Io {
            expr: expr.to_owned(),
            detail: detail.to_string(),
        };
        // Two opens, mirroring the deployed Python (`write_text` then `read_text`):
        // the proc file is a mailbox, not a seekable buffer.
        std::fs::write(&self.path, expr).map_err(io)?;
        let raw = std::fs::read_to_string(&self.path).map_err(io)?;
        let out = raw.trim_end_matches('\0').trim().to_owned();
        if out.starts_with("Error:") {
            return Err(AcpiError::Refused {
                expr: expr.to_owned(),
                response: out,
            });
        }
        Ok(out)
    }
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
}

impl MockAcpi {
    #[must_use]
    pub fn new() -> Self {
        Self {
            calls: Vec::new(),
            responses: std::collections::VecDeque::new(),
            default_response: "0x0".to_owned(),
            fail: false,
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
        self.calls.push(expr.to_owned());
        if self.fail {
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
