//! The socket server: one JSON request per line in, one JSON reply per line out.
//!
//! Framing is deliberately identical to the deployed legacy socket, so the CLI and
//! the migration bridge stay trivial: a request object per line, a reply per line.
//!
//! In shadow mode the server **cannot** write, because the only write path is
//! [`crate::executor::run`] and the mode is consulted there.

use crate::acpi::{Acpi, AcpiAction};
use crate::executor::{Execution, RunMode, run, state_from_readings};
use crate::planner::{Context, Plan, ReadKind, ReplyPlan, plan};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use sv_ipc::{Reply, Request};

/// Longest request line accepted. Beyond it the framing is unrecoverable, so the
/// server refuses and closes that connection rather than guessing.
pub const MAX_LINE: usize = 64 * 1024;

/// TASKS S9 (round 26) / TASKS r66 T72: the single-ACCESSOR lock.
///
/// `/proc/acpi/call` is one global write-then-read mailbox: a writer and a reader that
/// interleave can pick up each other's answers (a shadow read can come back as the live
/// write's reply, and vice versa). So the invariant is "one process at a time", not "one
/// WRITER at a time": every mode takes this lock, live or shadow, on any socket path.
pub const ACCESSOR_LOCK: &str = "/run/sv/executor.lock";

/// Take the exclusive accessor lock, or say who holds it. The returned handle must live as
/// long as the process: dropping it releases the lock.
///
/// # Errors
/// The file cannot be opened, or another process (live OR shadow) holds the lock.
pub fn acquire_accessor_lock(
    path: &std::path::Path,
) -> Result<nix::fcntl::Flock<std::fs::File>, String> {
    use nix::fcntl::{Flock, FlockArg};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|err| {
            format!(
                "accessor conflict: cannot open the single-accessor lock {}: {err}",
                path.display()
            )
        })?;
    Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, err)| {
        format!(
            "accessor conflict: another sv-hw (live or shadow) holds {}: {err}",
            path.display()
        )
    })
}

/// TASKS S9: at most this many simultaneous client connections; beyond it the executor
/// refuses promptly so the governor's request still gets its turn.
pub const MAX_CONNECTIONS: usize = 32;

/// Admit one connection, or `false` when the cap is already reached (the counter is left
/// unchanged on refusal). Split out so the bound is testable without sockets.
fn try_admit(live: &std::sync::atomic::AtomicUsize) -> bool {
    use std::sync::atomic::Ordering;
    if live.fetch_add(1, Ordering::SeqCst) < MAX_CONNECTIONS {
        true
    } else {
        live.fetch_sub(1, Ordering::SeqCst);
        false
    }
}

/// The governor's service user (`sv.service` `User=sv`): its connections keep a reserved
/// slot even when ordinary clients fill the cap (round 27 S6).
const GOVERNOR_USER: &str = "sv";

/// Round 28 S7: the governor's reserved slots are bounded too. The governor sends one request
/// at a time, so one slot covers it; the second leaves room for a manual `sv status` run as
/// the same user. Without the bound, a process running as `sv` could open connections forever.
pub const MAX_GOVERNOR_CONNECTIONS: usize = 2;

/// The uid of the governor's user, looked up once per serve().
fn governor_uid() -> Option<u32> {
    nix::unistd::User::from_name(GOVERNOR_USER)
        .ok()
        .flatten()
        .map(|user| user.uid.as_raw())
}

/// Round 31 S8: the EC-writing requests. Everything else in the protocol is read-only.
///
/// The socket is `0660 root:sv-ctl`, so every member of `sv-ctl` can connect; only root and the
/// governor's service account may actually write. This is a request gate, not a second writer:
/// the EC sequence, the planner and the single-writer lock are untouched.
///
/// **Exhaustive on purpose (round 31.1).** There is no `_` arm: adding a `Request` variant in
/// `sv-ipc` makes this crate fail to compile until the new request is explicitly classified as
/// read or write. A default ("anything not listed is a read") is fail-OPEN and would let a new
/// write slip through the gate.
fn requires_admin(req: &Request) -> bool {
    match req {
        // Reads: open to every connected client.
        Request::Status
        | Request::PowerModes
        | Request::FanProfiles
        | Request::State
        | Request::Snapshot
        | Request::StateTelemetry
        | Request::SnapshotLean => false,
        // Writes: root or the governor's service account only.
        Request::SetFanProfile { .. }
        | Request::ReleaseFanSpeed
        | Request::SetFanSpeed { .. }
        | Request::ApplySystemPowerProfile { .. }
        | Request::Reset
        | Request::Resume
        | Request::SetPowerLimits { .. }
        | Request::ClearPowerLimits { .. }
        | Request::PinDurableCurve => true,
    }
}

/// The peer's uid, via `SO_PEERCRED` (the kernel's word, not the client's).
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .ok()
        .map(|cred| cred.uid())
}

/// Whether `peer_uid` may issue an EC write: root, or the governor's service account.
///
/// An unknown peer uid (credentials unavailable) is refused for writes and allowed to read;
/// when the `sv` user does not exist, only root may write.
fn may_write(peer_uid: Option<u32>, governor_uid: Option<u32>) -> bool {
    match peer_uid {
        Some(0) => true,
        // `(970, None)` is denied: without a resolved service account only root may write.
        Some(uid) => governor_uid == Some(uid),
        None => false,
    }
}

/// Admit with priority: the governor is never refused while it has a reserved slot, so a flood
/// cannot starve its `status`/`snapshot` (the ordinary cap still bounds everything else).
/// Round 28 S7: its own slots are bounded by [`MAX_GOVERNOR_CONNECTIONS`].
fn try_admit_priority(
    live: &std::sync::atomic::AtomicUsize,
    governor_live: &std::sync::atomic::AtomicUsize,
    governor: bool,
) -> bool {
    use std::sync::atomic::Ordering;
    if !governor {
        return try_admit(live);
    }
    if governor_live.fetch_add(1, Ordering::SeqCst) < MAX_GOVERNOR_CONNECTIONS {
        live.fetch_add(1, Ordering::SeqCst);
        true
    } else {
        governor_live.fetch_sub(1, Ordering::SeqCst);
        false
    }
}

/// Decrements the live-connection counter(s) when a worker exits (including a panicking one).
struct ConnGuard {
    live: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// `Some` for a governor connection, so its reserved slot is released too.
    governor_live: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}

impl ConnGuard {
    fn ordinary(live: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self {
            live,
            governor_live: None,
        }
    }

    fn governor(
        live: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        governor_live: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self {
            live,
            governor_live: Some(governor_live),
        }
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(governor_live) = &self.governor_live {
            governor_live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// How long the accept loop sleeps between non-blocking polls when no client is waiting
/// (§7.1 #23②). Bounds how quickly `stop` is honoured.
/// How long `poll(2)` waits for a connection before re-checking `stop`. A pending connection
/// wakes it immediately (so a client sees no added latency); the timeout only bounds shutdown.
const ACCEPT_TIMEOUT_MS: u16 = 200;
/// Per-connection read timeout: one stalled client cannot wedge the executor forever (§7.1 #23②).
const CONN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Where the user's tier intent lives (TASKS T3), by default -- one constant with the
/// governor (TASKS C5).
pub const DEFAULT_TIER_FILE: &str = sv_core::config::DEFAULT_INTENT_FILE;
/// The power-supply class dir, by default.
pub const DEFAULT_POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";

/// The two reads behind the DISPLAY-only `effective_tier` status field (SV-TASKS §7.2). Kept as
/// injected paths so a test points them at a temp dir (hermetic) and the real binary points them
/// at the machine; `Server::new` leaves it unset, and the field then reports `null`
/// (truth-or-unknown, never a guess).
#[derive(Clone, Debug)]
pub struct PowerState {
    /// The user's tier file (e.g. `/var/lib/sv/tier`).
    pub tier_file: std::path::PathBuf,
    /// The control-mode file (e.g. `/var/lib/sv/mode`); the DISPLAY's effective tier depends
    /// on it too (round 26 S6: `mode=system` hands EPP back to PPD).
    pub mode_file: std::path::PathBuf,
    /// The power-supply class dir (e.g. `/sys/class/power_supply`).
    pub power_supply_dir: std::path::PathBuf,
    /// The governor's published auto tier (round 33 S3); `None` in tests (→ balanced).
    pub auto_tier_file: Option<std::path::PathBuf>,
}

/// Whether the machine is on battery, read from the power-supply nodes in `dir` (TASKS S8).
///
/// Round 30 S8: this copy is deliberate -- `sv-hw` must not depend on `sv-client` (the
/// privileged executor stays a leaf). The classifier itself is still the one
/// `sv_core::on_battery_from` (keyed on `type=Mains`), so it cannot disagree with the CLI.
/// `None` (unknown) is folded like every other control path (TASKS r66 T73:
/// [`sv_core::battery_failsafe`], i.e. battery). This field is a DISPLAY value, but it must
/// not be the one surface that claims AC on a failed read.
fn on_battery(dir: &Path) -> Option<bool> {
    let entries = std::fs::read_dir(dir).ok()?;
    let supplies = entries.flatten().map(|entry| {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = std::fs::read_to_string(path.join("type")).unwrap_or_default();
        let online = std::fs::read_to_string(path.join("online")).ok();
        (name, kind, online)
    });
    sv_core::on_battery_from(supplies)
}

/// Where the server records what it decided (and, in shadow, what it skipped).
///
/// This is the shadow phase's audit trail: without it there is nothing to compare
/// against the live executor's behaviour (DESIGN §13.5 step 1).
pub trait Journal: Send {
    fn event(&self, msg: &str);

    /// Something surprising but survivable: a refused EC write, a partial write, a transport
    /// error (TASKS r41 S1). Defaults to [`Journal::event`], so a test fake that only models
    /// one sink keeps its single line stream.
    fn warn(&self, msg: &str) {
        self.event(msg);
    }
}

/// The syslog priority prefix for a journald stream (TASKS r41 S1).
///
/// journald parses a leading `<N>` on a stream it owns into `PRIORITY=`; without it a
/// `warn` lands at 6 (info) and no evidence filter can see it. A plain file/journald-absent
/// sink gets no marker: `<4>` in a text log is noise, not information.
fn warn_prefix(journal_stream: bool) -> &'static str {
    if journal_stream { "<4>" } else { "" }
}

/// A journal writing timestamped lines to a file, or to stderr when no path is set.
#[derive(Debug)]
pub struct FileJournal {
    sink: Option<std::fs::File>,
    /// The stderr sink is systemd's journal stream (`JOURNAL_STREAM` set), so `warn` must
    /// carry the priority prefix. A `--log` file never does.
    journal_stream: bool,
}

impl FileJournal {
    /// # Errors
    /// Fails when the path cannot be opened for appending.
    pub fn to_file(path: &Path) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            sink: Some(file),
            journal_stream: false,
        })
    }

    /// The stderr sink. `JOURNAL_STREAM` (set by systemd for the unit's stderr) is read here,
    /// once, so every later line agrees on whether it is talking to the journal.
    #[must_use]
    pub fn to_stderr() -> Self {
        Self {
            sink: None,
            journal_stream: std::env::var_os("JOURNAL_STREAM").is_some(),
        }
    }

    /// Write one already-formatted message to the configured sink.
    fn write_line(&self, msg: &str) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let line = format!("[t={secs}] {msg}\n");
        match &self.sink {
            // `&File` implements `Write`, so a shared borrow is enough here.
            Some(file) => {
                let mut sink = file;
                // A swallowed journal write defeats the audit trail (§7.1 #23③): name the
                // failure on stderr rather than dropping it silently.
                if let Err(err) = sink.write_all(line.as_bytes()) {
                    eprintln!("sv-hw: journal write failed: {err}");
                }
            }
            None => {
                eprint!("{line}");
            }
        }
    }
}

impl Journal for FileJournal {
    fn event(&self, msg: &str) {
        self.write_line(msg);
    }

    fn warn(&self, msg: &str) {
        // Only the stderr sink can be the journal's; `--log` files stay pure text.
        let prefix = if self.sink.is_none() {
            warn_prefix(self.journal_stream)
        } else {
            ""
        };
        self.write_line(&format!("{prefix}{msg}"));
    }
}

/// A journal that keeps everything in memory (tests, and a future `--dry-run`).
#[derive(Debug, Default)]
pub struct VecJournal(std::sync::Mutex<Vec<String>>);

impl VecJournal {
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        self.0.lock().map(|v| v.clone()).unwrap_or_default()
    }
}

impl Journal for VecJournal {
    fn event(&self, msg: &str) {
        if let Ok(mut v) = self.0.lock() {
            v.push(msg.to_owned());
        }
    }
}

/// The server: ACPI transport + context + mode + journal.
#[derive(Debug)]
pub struct Server<A: Acpi, J: Journal> {
    acpi: A,
    ctx: Context,
    mode: RunMode,
    journal: J,
    /// The executor's claim about the EC fan state, in the governor's vocabulary
    /// (`auto:<curve>` / `override:<n>` / bare `auto`). Starts at bare `auto`: before
    /// anything is written this process does not know what the EC holds, and `Unknown` is
    /// the honest answer that makes the governor reconcile.
    claim: String,
    /// The custom power limits this executor last applied, or `None` when the firmware's
    /// table governs. Kept because the context alone is not enough: `Reset` must forget
    /// them (it hands PL back to the firmware) while `ApplySystemPowerProfile`/`Resume`
    /// must keep re-asserting them (a mode change and a wake both re-derive 0xCA/0xCB).
    applied_limits: Option<sv_core::PowerLimits>,
    /// The power-limit regime (TASKS r38 S1): `envelope` after a `SetPowerLimits`, `vendor`
    /// after an `ApplySystemPowerProfile{Performance}` with no custom limits (the firmware's
    /// own 0xFF), `none` after a `ClearPowerLimits`. `None` = nothing decided since start.
    pl_mode: Option<&'static str>,
    /// Whether `applied_limits` is a CONFIRMED answer rather than "not written yet"
    /// (TASKS S2, F3). `false` at start and after a partial write, so a client can say
    /// `unknown (not confirmed)` instead of claiming the firmware default governs.
    limits_known: bool,
    /// The power mode this executor last applied. Distinct from what PPD reports: a client
    /// can apply a mode directly, and then the two disagree.
    applied_mode: Option<sv_core::Spp>,
    /// Previous RAPL sample `(energy_uj, CLOCK_BOOTTIME seconds)`, so the status can report a
    /// power RATE across suspend as well as across ticks (TASKS S15). This is the DISPLAY
    /// baseline (`sv status`, tray, soak).
    rapl: Option<(u64, f64)>,
    /// Round 29 E1: the governor's own RAPL baseline, kept apart from the display one. A
    /// user `sv status` between two governor ticks used to rebase the shared window, which
    /// made the governor's `power_w` `None` (a missing skin-trust/PL input) instead of a
    /// full-tick rate.
    rapl_telemetry: Option<(u64, f64)>,
    /// TASKS r43.3 T10: the last power the DISPLAY path actually computed `(watts, window_s)`.
    /// Two display reads closer than `RAPL_MIN_INTERVAL_S` used to blank the number (`status`,
    /// `snapshot`, `snapshot-lean` and the tray's 5 s refresh + menu-open all share the display
    /// baseline); the display now repeats this value instead. Never used by the telemetry path.
    rapl_last: Option<(f64, f64)>,
    /// The rolling 1 s RAPL peak shared with the background sampler thread (r233 S1).
    ///
    /// `None` unless the real binary attaches it (`with_peak_sampler`): tests and the
    /// shadow/dry-run paths do not spawn a thread, and the field then reports `null`.
    peak: Option<std::sync::Arc<std::sync::Mutex<PeakState>>>,
    /// Whether the "sampler attached but no valid 1 s sample this interval" warning has been
    /// logged since the last successful interval (TASKS r235 review: invalid != 0 W, and the
    /// degradation must be visible rather than silent).
    peak_empty_warned: bool,
    /// The RAPL counter, opened while still privileged and held open.
    ///
    /// `energy_uj` is `0400 root:root`, and the executor drops privileges on purpose, so it
    /// cannot open it later -- the same reason the EC mailbox is opened first and kept as an
    /// fd. Permissions are checked at open, which is what makes holding it work.
    rapl_file: Option<std::fs::File>,
    /// Every configured profile and the fan profile it pins -- carried because it is a
    /// safety precondition (a profile with no `fan_profile` lets firmware REFM overwrite
    /// `0x79` on a switch), not merely a fingerprint.
    profile_config: std::collections::BTreeMap<String, sv_ipc::typed::ProfileFanConfig>,
    /// The injected reads for the DISPLAY-only `effective_tier` field (SV-TASKS §7.2). `None`
    /// (the default) makes the field `null`; the real binary attaches the machine's paths.
    power_state: Option<PowerState>,
    /// TASKS S12: log the EC's raw reply to every successful write (off by default; a
    /// diagnostic for establishing what "success" looks like on this BIOS).
    log_raw_writes: bool,
    /// TASKS r130 T226: log the per-request `live: sent N action(s)` trail. Off by default:
    /// it is ~1-2 lines a minute of noise in the journal; `--trace-ec`/`SV_HW_TRACE_EC=1`
    /// turns it back on for diagnosis. Warnings and the start banner are never gated.
    trace_ec: bool,
}

impl<A: Acpi, J: Journal> Server<A, J> {
    /// Attach the configured profile -> fan-profile map reported in `status`.
    #[must_use]
    pub fn with_profile_config(
        mut self,
        map: std::collections::BTreeMap<String, sv_ipc::typed::ProfileFanConfig>,
    ) -> Self {
        self.profile_config = map;
        self
    }

    /// Attach the paths behind the DISPLAY-only `effective_tier` field (SV-TASKS §7.2).
    #[must_use]
    pub fn with_power_state(mut self, state: PowerState) -> Self {
        self.power_state = Some(state);
        self
    }

    /// Log the raw reply of every successful write (TASKS S12). Diagnostic only.
    #[must_use]
    pub fn with_raw_write_log(mut self, on: bool) -> Self {
        self.log_raw_writes = on;
        self
    }

    /// TASKS r130 T226: log the per-request `live: sent N action(s)` trail (diagnosis only).
    #[must_use]
    pub fn with_trace_ec(mut self, on: bool) -> Self {
        self.trace_ec = on;
        self
    }
}

impl<A: Acpi, J: Journal> Server<A, J> {
    #[must_use]
    pub fn new(acpi: A, ctx: Context, mode: RunMode, journal: J) -> Self {
        Self {
            acpi,
            ctx,
            mode,
            journal,
            claim: "auto".to_owned(),
            applied_limits: None,
            pl_mode: None,
            limits_known: false,
            applied_mode: None,
            rapl: None,
            rapl_telemetry: None,
            rapl_last: None,
            peak: None,
            peak_empty_warned: false,
            rapl_file: None,
            profile_config: std::collections::BTreeMap::new(),
            power_state: None,
            log_raw_writes: false,
            trace_ec: false,
        }
    }

    /// TASKS r125 T217: seed the reported PL regime from the EC at startup.
    ///
    /// The executor's `pl_mode` is memory and a restart is exactly when memory is empty, while
    /// the EC may still be inside the firmware's 0xFF policy. One `EPLE` read makes the FIRST
    /// `status` truthful (`pl_mode: "vendor"` instead of `null`) and lets the governor's
    /// reconnect see the same truth it would otherwise have to re-derive. The cap itself stays
    /// UNKNOWN (`limits_known: false`): it is not readable.
    ///
    /// Live only: shadow must not touch the transport.
    pub fn prime_from_ec(&mut self) {
        if self.mode != RunMode::Live {
            return;
        }
        if let Some(0) = self.read_eple() {
            self.pl_mode = Some("vendor");
            self.journal.event(
                "startup: the EC is still in the firmware 0xFF policy (EPLE=0x0); \
                 reporting it as the PL regime",
            );
        }
    }

    /// Handle one request line and return the reply line (without the newline).
    ///
    /// Never panics and never disconnects on bad input: a malformed request is a
    /// refusal, which is a reply like any other.
    #[cfg(test)]
    pub fn handle_line(&mut self, line: &str) -> String {
        // TEST ONLY: a root caller. Production has no root-default entry -- it always goes
        // through the peer gate (`serve -> handle_connection -> handle_line_with_close_peer`).
        self.handle_line_with_peer(line, Some(0), None)
    }

    /// TEST ONLY: handle one request line from a peer with `peer_uid`/`governor_uid`
    /// (round 31 S8; the entry is `#[cfg(test)]` since 31.1).
    ///
    /// Reads are allowed for every connected client; writes only for root and the governor's
    /// service account. A refusal happens before `plan()`/`run()`, so it cannot touch the EC,
    /// the claim or the applied limits.
    #[cfg(test)]
    pub fn handle_line_with_peer(
        &mut self,
        line: &str,
        peer_uid: Option<u32>,
        governor_uid: Option<u32>,
    ) -> String {
        self.handle_line_with_close_peer(line, peer_uid, governor_uid)
            .0
    }

    /// Handle one request line, returning `(reply, close)`.
    ///
    /// `close` means this connection's framing is unrecoverable (an oversized line), so the
    /// caller must stop reading from it. It is **per-connection** state, not server state:
    /// with one thread per connection a shared flag would let two clients close each other's
    /// sockets (TASKS S8).
    #[cfg(test)]
    pub fn handle_line_with_close(&mut self, line: &str) -> (String, bool) {
        self.handle_line_with_close_peer(line, Some(0), None)
    }

    fn handle_line_with_close_peer(
        &mut self,
        line: &str,
        peer_uid: Option<u32>,
        governor_uid: Option<u32>,
    ) -> (String, bool) {
        if line.len() > MAX_LINE {
            let note = format!("request line too long ({} > {MAX_LINE} bytes)", line.len());
            self.journal.event(&note);
            // Framing is unrecoverable: the rest of the oversized line is still unread, so the
            // caller must close rather than sniff the reply for "too long" (§7.1 #23①).
            return (encode(&Reply::Refused { note }), true);
        }
        let request: Request = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(err) => {
                let note = format!("malformed request: {err}");
                self.journal.event(&note);
                return (encode(&Reply::Refused { note }), false);
            }
        };
        // Round 31 S8: the gate is BEFORE the plan/run, so a refused write produces no ACPI
        // action and changes no state. `event` (not `warn`): a user's permission refusal is
        // not a governor fault and must not inflate the soak's `journal_errors`.
        if requires_admin(&request) && !may_write(peer_uid, governor_uid) {
            let note = format!(
                "write request refused: requires root or the sv service account (peer uid {peer_uid:?})"
            );
            self.journal.event(&note);
            return (encode(&Reply::Refused { note }), false);
        }
        // TASKS r121 T210 / r122 T211: a cap write under `SEPL(0)` is a silent no-op, so the
        // planner must know whether the EC is inside 0xFF. `pl_mode` is MEMORY: after a bare
        // `systemctl restart sv-hw` it is empty while the EC may still be at 0xFF (measured:
        // `pl 15` then held 15 W with EPLE=0 and never "snapped back" to 17/20). Read the EC's
        // `EPLE` and let the SHARED truth decide (TASKS r122 T212); `pl_mode` is only the
        // fallback, and an unknown answer prefers the leave sequence (an extra SEFM/SEPL is
        // the safe direction) instead of guessing "already in the envelope".
        // TASKS r124 T215: `Reset`/`Resume` re-apply the executor's MEMORY (`ctx.spp`,
        // `desired_limits`), which is `Balanced`/`None` after a bare `sv-hw` restart -- so
        // `sv pl --reset` used to drop a working 0xFF to 17/20. Ask the EC instead. The read
        // is live-only (shadow sends nothing) and one-shot.
        self.ctx.curve_only = false;
        if matches!(request, Request::Reset | Request::Resume) {
            let eple = if self.mode == RunMode::Live {
                self.read_eple()
            } else {
                None
            };
            let truth = sv_core::VendorTruth::from_ec(
                eple,
                sv_core::PlClaim {
                    mode: self.pl_mode,
                    known: self.pl_mode.is_some(),
                },
            );
            match sv_core::reset_profile(truth, self.applied_mode) {
                sv_core::ResetProfile::Apply(spp) => {
                    if spp != self.ctx.spp {
                        self.journal.event(&format!(
                            "reset: re-applying the {spp} system profile from the EC's truth, \
                             not the executor default"
                        ));
                    }
                    self.ctx.spp = spp;
                    if spp == sv_core::Spp::Performance {
                        // 0xFF IS the cap: a remembered custom pair does not belong to it.
                        self.ctx.desired_limits = None;
                    }
                }
                sv_core::ResetProfile::CurveOnly => {
                    self.ctx.curve_only = true;
                    self.journal.event(
                        "reset: the EC cannot say whether it is in 0xFF and no profile is \
                         remembered; re-asserting only the curve (never guessing balanced)",
                    );
                }
            }
        }
        if let Request::SetPowerLimits { pl1, pl2 } = request {
            // A request that will be REFUSED must not touch the EC at all (the refusal gate is
            // before plan/run, and a telemetry read here would break that promise).
            if sv_core::PowerLimits::new(pl1, pl2).is_ok() {
                // Shadow reads would be harmless, but "shadow sends nothing" is the stronger
                // promise: there, the mode falls back to `pl_mode` (and unknown -> leave).
                let eple = if self.mode == RunMode::Live {
                    self.read_eple()
                } else {
                    None
                };
                let truth = sv_core::VendorTruth::from_ec(
                    eple,
                    sv_core::PlClaim {
                        mode: self.pl_mode,
                        known: self.pl_mode.is_some(),
                    },
                );
                self.ctx.cap_must_leave_vendor = truth.must_leave();
            }
        }
        let planned = plan(&request, &self.ctx);
        let execution = run(&mut self.acpi, &planned, self.mode);
        if self.log_raw_writes && self.mode == RunMode::Live {
            for (expr, reply) in &execution.write_replies {
                // The shape is the point: `(empty)`, `(0x0)` and `Error: ...` must be
                // distinguishable in the journal, not trimmed into each other.
                let shown = if reply.is_empty() {
                    "(empty)".to_owned()
                } else {
                    format!("{reply:?}")
                };
                self.journal.event(&format!("raw write {expr} -> {shown}"));
            }
        }
        // The claim follows what was ACTUALLY written: shadow never reaches the EC, and a
        // failed write did not happen either -- adopting a claim for it would report
        // telemetry for something that never occurred.
        if self.mode == RunMode::Live && execution.failed.is_empty() {
            if let Some(claim) = crate::planner::claim_for(&request, &self.ctx) {
                // TASKS S10 (round 26): `PinDurableCurve` writes `SEFM(0)` only and does NOT
                // release `_FSL`. While we hold a positive override the fan is still ours, so
                // claiming `auto:cool` here would be telemetry that lies.
                let holds_override =
                    self.claim.starts_with("override:") && self.claim != "override:0";
                if !(request == Request::PinDurableCurve && holds_override) {
                    self.claim = claim;
                }
            }
            if let Request::SetPowerLimits { pl1, pl2 } = request {
                // Only adopt a VALID pair: a refused (out-of-envelope) request must not clear
                // the applied cap, or the status reports `limits:null` while the EC still holds
                // the previous one (claim != truth; HISTORY §31).
                if let Ok(limits) = sv_core::PowerLimits::new(pl1, pl2) {
                    self.applied_limits = Some(limits);
                    self.limits_known = true;
                    self.pl_mode = Some("envelope");
                }
            }
            // The curve the executor keeps pinned must follow the one it last wrote. A
            // later mode change / reset / resume re-asserts `ctx.desired_curve`, so if this
            // is not updated here the executor silently puts the construction default
            // (`cool`) back and overwrites the governor's `quiet` -- the root of the curve
            // flapping in HISTORY §31.1. The claim above already moved; the context must too.
            if let Request::SetFanProfile { name } = request {
                self.ctx.desired_curve = name;
            }
            // Pinning writes `SEFM(0)`; REFM then derives `0x79 = 0x00` (cool), so the curve
            // the executor would re-assert must be cool too -- otherwise a later reset/resume
            // restores the stale `quiet` while the claim says cool (TASKS S3).
            if request == Request::PinDurableCurve {
                self.ctx.desired_curve = sv_core::Curve::Cool;
            }
            // Handing the registers back to the firmware is the inverse `set-power-limits`
            // never had (see the contract's ClearPowerLimits).
            if let Request::ClearPowerLimits { curve } = request {
                self.applied_limits = None;
                // A successful clear is a CONFIRMED answer too: the firmware's own table
                // governs 0xCA/0xCB (TASKS S2).
                self.limits_known = true;
                self.pl_mode = Some("none");
                // TASKS r141 S1: after a clear the EC is on a MIX (SEFM=0 + SEPL=1): the
                // fields do not describe any Spp, so `status.power_mode` must say unknown
                // instead of reporting the profile "last applied" (performance) forever.
                self.applied_mode = None;
                // TASKS S1: the curve this sequence re-asserted LAST is the one a later
                // mode change / resume must keep re-asserting. Leaving `ctx.desired_curve`
                // alone here would put the idle `quiet` back on the next mode change.
                if let Some(curve) = curve {
                    self.ctx.desired_curve = curve;
                }
            }
            // TASKS r38 S1: applying the SYSTEM performance profile with no custom limits is
            // exactly the firmware's own 0xFF policy (SEPL(0)); it is what the vendor perf
            // path leaves in force. With limits present the planner appends them first, so the
            // regime is `envelope`, not `vendor`.
            //
            // TASKS r124 T215: `Reset`/`Resume` re-apply the same profile sequence (now chosen
            // from the EC's truth), so they must update the reported regime too -- otherwise a
            // reset that restored 0xFF still reported `pl_mode: null` ("unknown") on the
            // machine. `curve_only` wrote no profile, so it leaves the regime alone.
            if !self.ctx.curve_only
                && matches!(
                    request,
                    Request::ApplySystemPowerProfile { .. } | Request::Reset | Request::Resume
                )
            {
                // The request's own profile wins: `ctx.spp` is updated LATER in this handler,
                // so reading it here would report the previous profile.
                let spp = match request {
                    Request::ApplySystemPowerProfile { spp } => spp,
                    _ => self.ctx.spp,
                };
                self.pl_mode = if self.applied_limits.is_some() {
                    Some("envelope")
                } else if spp == sv_core::Spp::Performance {
                    Some("vendor")
                } else {
                    // SEPL(1): the firmware's bounded eco table governs, no custom cap.
                    Some("none")
                };
            }
            // Remember the mode so a resume re-applies what the operator chose, not the
            // construction default.
            match request {
                Request::ApplySystemPowerProfile { spp } => self.applied_mode = Some(spp),
                Request::Reset => self.applied_mode = Some(self.ctx.spp),
                _ => {}
            }
            if let Some(mode) = self.applied_mode {
                self.ctx.spp = mode;
            }
            // Note: `reset` does NOT clear these. It re-applies the current profile, and the
            // planner deliberately re-asserts the cap with it (a SEPL re-derive must be
            // followed by a rewrite), so the cap really is still in force afterwards -- which
            // the contract test `reset_and_resume_reapply_the_current_profile` pins. Clearing
            // it here would make the status lie. ROADMAP records the consequence: the CLI
            // documents `pl --reset` as the undo, and under these semantics it is not one.
            // The planner reads the context, so it must carry the truth before the next
            // request is planned -- otherwise a mode change would re-assert stale limits.
            self.ctx.desired_limits = self.applied_limits;
        } else if self.mode == RunMode::Live && !execution.failed.is_empty() {
            // TASKS S10 (round 26): a partial write leaves the EC in a state we cannot name.
            // TASKS r41 S1: this is a real (survivable) fault, so it is a `warn` -- the soak's
            // `journal_errors` must see it now that warn carries a priority.
            // Keeping the old claim/limits would report the pre-write truth as if it still
            // held. Bare `auto` is the in-vocabulary "unknown" (`Observed::Unknown`), so the
            // governor reconciles instead of trusting a lie.
            // Only a request that WRITES the fan/curve can invalidate the fan claim. A
            // partial `set-power-limits` (or a pin, which only writes SEFM) leaves `_FSL`
            // alone, so claiming `auto` there would be a new lie (round 27 S8).
            let touches_fan = matches!(
                request,
                Request::SetFanProfile { .. }
                    | Request::SetFanSpeed { .. }
                    | Request::ClearPowerLimits { .. }
                    | Request::ApplySystemPowerProfile { .. }
                    | Request::Reset
                    | Request::Resume
            );
            if touches_fan {
                self.claim = "auto".to_owned();
            }
            if matches!(
                request,
                Request::SetPowerLimits { .. } | Request::ClearPowerLimits { .. }
            ) {
                self.applied_limits = None;
                self.pl_mode = None;
                // The EC is in a state we cannot name: do not report "firmware default".
                self.limits_known = false;
            }
            self.journal.warn(&format!(
                "partial write: {} action(s) not applied; claim={}{}",
                execution.failed.len(),
                self.claim,
                if touches_fan {
                    " (fan unknown, will reconcile)"
                } else {
                    ""
                }
            ));
        }
        let reply = self.reply_for(&planned.reply, &execution);
        (encode(&reply), false)
    }

    /// TASKS r122 T211: the EC's `EPLE` for the vendor decision, or `None` when it cannot be
    /// read (a missing/failed AML register is UNKNOWN, never "still in 0xFF").
    ///
    /// One read per `set-power-limits` (writes are rare: a re-assert every 60 s at most), and
    /// it goes through the same serialized `run` path as every other EC access.
    fn read_eple(&mut self) -> Option<u64> {
        let plan = Plan {
            actions: vec![AcpiAction::EcRead("EPLE")],
            reply: ReplyPlan::Fixed(Box::new(Reply::Ack)),
        };
        let execution = run(&mut self.acpi, &plan, self.mode);
        let (_, value) = execution.readings.first()?;
        sv_core::parse_aml_hex(value.as_ref().ok()?)
    }

    /// Attach the RAPL counter, opened while the process was still privileged.
    #[must_use]
    pub fn with_rapl(mut self, file: std::fs::File) -> Self {
        self.rapl_file = Some(file);
        self
    }

    /// Attach a SECOND RAPL handle and start the 1 s peak sampler (TASKS r233 S1).
    ///
    /// The governor ticks every 5 s, so its `power_watts` is a 5 s MEAN: a 1-2 s vendor
    /// excursion to 22-28 W averages down to ~18 W and the skin-trust domain guard never sees
    /// it (r232 field data). `energy_uj` is `0400 root:root`, so only the executor can sample
    /// it; the thread reads its own held handle once a second and keeps the interval maximum.
    /// Only the real binary calls this -- tests keep `peak: None` and no thread.
    #[must_use]
    pub fn with_peak_sampler(mut self, file: std::fs::File) -> Self {
        let state = std::sync::Arc::new(std::sync::Mutex::new(PeakState::default()));
        let shared = std::sync::Arc::clone(&state);
        let spawned = std::thread::Builder::new()
            .name("rapl-peak".to_owned())
            .spawn(move || peak_loop(file, shared));
        if let Err(err) = spawned {
            // No sampler is a degraded (average-only) guard, never a reason to refuse to run.
            eprintln!("sv-hw: 1 s power-peak sampler did not start: {err}");
            self.peak = None;
        } else {
            self.peak = Some(state);
        }
        self
    }

    /// The interval's peak watts, resetting the interval (TASKS r233 S1). `None` when no
    /// sampler is attached or no 1 s sample landed in the interval.
    /// Attach a prepared peak state (test-only): drives `take_peak_interval` without spawning
    /// the 1 s thread, so "no data" can be asserted as `(None, 0)` and never as `Some(0.0)`.
    #[cfg(test)]
    #[must_use]
    pub fn with_peak_state(mut self, state: std::sync::Arc<std::sync::Mutex<PeakState>>) -> Self {
        self.peak = Some(state);
        self
    }

    /// The interval peak AND how many valid 1 s samples backed it (TASKS r235 review).
    ///
    /// `(None, 0)` means "no data" -- the sampler is not attached, or its thread produced no
    /// valid rate in this interval. It is never turned into `Some(0.0)`.
    fn take_peak_interval(&self) -> (Option<f64>, u32, f64) {
        let Some(state) = self.peak.as_ref() else {
            return (None, 0, 0.0);
        };
        let Ok(mut guard) = state.lock() else {
            return (None, 0, 0.0);
        };
        let now = boottime_seconds().unwrap_or(f64::INFINITY);
        let elapsed = (now - guard.reset_at).max(0.0);
        let peak = guard.max_w.take();
        let samples = std::mem::take(&mut guard.samples);
        guard.reset_at = now;
        (peak, samples, elapsed)
    }

    /// Package power from RAPL, as a rate between status reads.
    ///
    /// Sampled here rather than in the client: `energy_uj` is `0400 root:root`, so an
    /// unprivileged UI cannot read it, and a rate needs two samples plus a time delta -- which
    /// a long-lived process has and a one-shot client does not.
    ///
    /// Round 29 E1: `telemetry` selects the governor's baseline. Display queries (`status`,
    /// `snapshot`) share one window and stay allowed to say `None`; the governor's lean read
    /// keeps its own, so a user `sv status` cannot shorten the tick it measures.
    fn sample_watts(&mut self, telemetry: bool) -> Option<(f64, f64)> {
        let now = boottime_seconds()?;
        self.sample_watts_at(telemetry, now)
    }

    /// [`Self::sample_watts`] with an explicit clock, so the two baselines are testable.
    ///
    /// Returns `(watts, window_s)`: the window is what makes the number honest (TASKS S4/F7).
    fn sample_watts_at(&mut self, telemetry: bool, now: f64) -> Option<(f64, f64)> {
        use std::io::{Read, Seek, SeekFrom};
        let file = self.rapl_file.as_mut()?;
        // One read into a fixed buffer, not read_to_string: sysfs reports a 4096-byte size,
        // and read_to_string pre-allocates and keeps reading from that hint, which is a known
        // way to get EINVAL or an empty result on these attributes.
        let mut buf = [0u8; 32];
        file.seek(SeekFrom::Start(0)).ok()?;
        let n = file.read(&mut buf).ok()?;
        let energy: u64 = std::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()?;
        let previous = if telemetry {
            self.rapl_telemetry
        } else {
            self.rapl
        };
        let Some((previous, then)) = previous else {
            if telemetry {
                self.rapl_telemetry = Some((energy, now));
            } else {
                self.rapl = Some((energy, now));
            }
            return None;
        };
        let seconds = now - then;
        let watts = rapl_rate(previous, then, energy, now);
        // TASKS r43.3 T10: the DISPLAY path remembers its last computed value and repeats it
        // when two reads are closer than the minimum window. The counter is a two-point
        // difference, so any second display read inside 0.5 s used to say `null` -- the tray's
        // header then lost `3.8 W` for a tick, and `sv status` right after a menu-open lost it
        // too. A backwards counter or an hours-long gap CLEARS the cache: repeating a value
        // from before a suspend/wrap would be a lie.
        if !telemetry {
            if let Some(value) = watts {
                self.rapl_last = Some(value);
            } else if energy < previous || seconds > RAPL_MAX_INTERVAL_S {
                self.rapl_last = None;
            }
        }
        // Rebase only when the sample is usable; a too-short interval keeps the older
        // baseline so the next call measures over a longer, meaningful window. A too-LONG one
        // (a suspend, or nobody polling) is rebased too: the next call must measure from now,
        // not keep averaging since the last poll (TASKS S4/F7).
        if seconds >= RAPL_MIN_INTERVAL_S {
            if telemetry {
                self.rapl_telemetry = Some((energy, now));
            } else {
                self.rapl = Some((energy, now));
            }
        }
        if watts.is_some() {
            return watts;
        }
        // The display path may repeat its last computed value; the telemetry path NEVER does
        // (a stale sample must not drive an auto upgrade/downgrade).
        if !telemetry && seconds < RAPL_MIN_INTERVAL_S && energy >= previous {
            return self.rapl_last;
        }
        None
    }

    /// The tier whose OS lever is actually in force, for DISPLAY only (SV-TASKS §7.2): the
    /// user's intent file on AC, but the power-saver personality on battery (where the OS lever
    /// is forced to `no_turbo=1` + `epp=power`). The intent FILE is never rewritten here.
    /// `None` when the paths are not attached, or the intent is missing/unparseable --
    /// truth-or-unknown, not a guess.
    fn effective_tier(&self) -> Option<String> {
        let paths = self.power_state.as_ref()?;
        // TASKS C2: the same three-state classifier as every other consumer, so a corrupt
        // tier file is `null` here exactly as it is in `sv status` (it used to be a
        // `Spp::parse` that silently dropped the whole field).
        let read = sv_core::classify_tier(sv_core::PolicyRead::from_io(std::fs::read_to_string(
            &paths.tier_file,
        )));
        if read.source == sv_core::PolicySource::Invalid {
            return None;
        }
        // Round 33 S3: with `intent=auto` the governor publishes the chosen tier; read it
        // (current boot, fresh) and fall back to the safe fixed `balanced` when absent.
        let tier = match read.effective() {
            sv_core::Intent::Manual(tier) => tier,
            sv_core::Intent::Auto => paths
                .auto_tier_file
                .as_ref()
                .and_then(|path| {
                    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok();
                    let now = boottime_seconds().map(|seconds| seconds as u64);
                    sv_core::classify_auto_tier(
                        sv_core::PolicyRead::from_io(std::fs::read_to_string(path)),
                        boot.as_deref().map(str::trim),
                        now,
                        Some(sv_core::policy::AUTO_TIER_MAX_AGE_S),
                    )
                    .tier
                })
                .unwrap_or(sv_core::Spp::Balanced),
        };
        // Round 26 S6: the control mode is part of the effective lever. `mode=system` hands
        // EPP back to PPD (`balance_performance`), so claiming the user's performance tier
        // there was a lie. An invalid/missing mode classifies as `system` (the safe default).
        let control = sv_core::classify_control(sv_core::PolicyRead::from_io(
            std::fs::read_to_string(&paths.mode_file),
        ));
        Some(
            sv_core::effective_tier(
                tier,
                // TASKS r66 T73: unknown is not AC (no performance claim, no 20 W story).
                sv_core::battery_failsafe(on_battery(&paths.power_supply_dir)),
                control.effective(),
            )
            .name()
            .to_owned(),
        )
    }

    /// The executor's status reply, shared by `Status` and the `Snapshot` half.
    ///
    /// Round 29 E2: `telemetry` is the governor's lean read. It skips the DISPLAY-only fields
    /// (`limits`, `power_mode`, `effective_tier`) -- the engine uses only `fan`,
    /// `profile_config` and `power_watts` -- so a governor tick no longer reads
    /// `/var/lib/sv/mode` or `/sys/class/power_supply` (the governor reads AC itself once).
    fn status_reply(&mut self, telemetry: bool) -> Reply {
        // Sample once, so the watts and the window they were averaged over cannot disagree.
        let (power_watts, power_window_s) = match self.sample_watts(telemetry) {
            Some((watts, window)) => (Some(watts), Some(window)),
            None => (None, None),
        };
        // TASKS r233 S1: only the governor's lean read carries the interval peak; the display
        // path keeps `power 3.4 W (avg 20s)` semantics and does not reset the interval.
        let power_peak_w = if telemetry {
            let (peak, samples, elapsed) = self.take_peak_interval();
            // Only a REAL interval can be missing its samples: two telemetry reads closer than
            // one 1 s sample split an interval by construction and must not warn.
            if samples == 0 && elapsed >= 2.0 && self.peak.is_some() && !self.peak_empty_warned {
                // Not a zero-peak: the interval simply has no valid 1 s sample (thread
                // stalled, RAPL unreadable). Say it once so the guard's degradation is visible.
                self.peak_empty_warned = true;
                self.journal.warn(
                    "1 s power peak: no valid sample in this interval (peak unavailable, NOT 0 W)",
                );
            } else if samples > 0 || elapsed < 2.0 {
                self.peak_empty_warned = false;
            }
            peak
        } else {
            None
        };
        Reply::Status {
            mode: match self.mode {
                RunMode::Shadow => "shadow".to_owned(),
                RunMode::Live => "live".to_owned(),
            },
            authoritative: self.mode == RunMode::Live,
            // TASKS S6 (F2): the executor does NOT observe power-profiles-daemon any more.
            // The wire shape is unchanged on purpose (an old client still parses it); the
            // values are constant `null` and the sentence is "not observed here". The
            // unprivileged display path reads PPD itself (`sv_client::ppd`).
            ppd: None,
            ppd_error: None,
            fan: self.claim.clone(),
            profile_config: self.profile_config.clone(),
            // Reported from the executor's own context: it is the only place that knows
            // what was actually written to 0xCA/0xCB (both registers are write-only).
            limits: if telemetry {
                None
            } else {
                self.applied_limits
                    .map(|limits| sv_ipc::typed::LimitsInForce {
                        pl1: limits.pl1(),
                        pl2: limits.pl2(),
                    })
            },
            // TASKS S2 (F3): `limits: None` means two different things. This flag says
            // whether THIS process ever confirmed a write, so a client can tell
            // "the firmware's table governs" from "I was just restarted and do not know".
            limits_known: self.limits_known,
            // TASKS r38 S1: the regime, so a client can say `PL vendor (0xFF)` instead of
            // mistaking "no custom cap" for "firmware default".
            pl_mode: self.pl_mode.map(str::to_owned),
            // What the executor last APPLIED, in the client's own vocabulary. `ppd` is
            // what the daemon reports and may disagree once a client applies a mode
            // directly, so a UI needs this one to say what is in force.
            power_mode: if telemetry {
                None
            } else {
                self.applied_mode.map(|spp| spp.name().to_owned())
            },
            power_watts,
            power_peak_w,
            // TASKS S4 (F7): the window the number was averaged over. The governor's lean
            // read skips it (it reads `power_watts` only); the display says `avg Ns`.
            power_window_s,
            effective_tier: if telemetry {
                None
            } else {
                self.effective_tier()
            },
        }
    }

    fn reply_for(&mut self, planned: &ReplyPlan, execution: &Execution) -> Reply {
        match planned {
            ReplyPlan::Fixed(reply) if matches!(**reply, Reply::Ack) => {
                // A write that failed must never come back as an ack: this answer is what
                // the governor acts on (DESIGN §4.3/B1).
                if let Some((expr, err)) = execution.failed.first() {
                    let note = format!("EC write failed: {expr}: {err}");
                    // TASKS r41 S1: a failed EC write is exactly what the audit trail exists
                    // for; `warn` carries the journal priority so it cannot hide at 6.
                    self.journal.warn(&note);
                    return Reply::Refused { note };
                }
                match self.mode {
                    RunMode::Shadow => {
                        // The audit trail the shadow phase exists for: exactly what it
                        // would have written, in order.
                        self.journal.event(&format!(
                            "shadow: planned {} write(s), none sent: {}",
                            execution.skipped.len(),
                            execution.skipped.join(" | ")
                        ));
                        Reply::Shadow {
                            planned: execution.skipped.clone(),
                        }
                    }
                    RunMode::Live => {
                        // TASKS r130 T226: the per-write trail is a diagnostic, not routine
                        // output. `--trace-ec`/`SV_HW_TRACE_EC=1` restores it exactly.
                        if self.trace_ec {
                            self.journal.event(&format!(
                                "live: sent {} action(s): {}",
                                execution.executed.len(),
                                execution.executed.join(" | ")
                            ));
                        }
                        Reply::Ack
                    }
                }
            }
            ReplyPlan::Fixed(other) => {
                self.journal.event(&format!("reply: {other:?}"));
                (**other).clone()
            }
            ReplyPlan::Read(ReadKind::Status) => self.status_reply(false),
            ReplyPlan::Read(kind @ (ReadKind::Telemetry | ReadKind::Snapshot)) => {
                if let Some((expr, err)) = execution.failed.first() {
                    self.journal.event(&format!(
                        "state read: a register failed ({expr}: {err}); reporting it as a per-sensor unknown"
                    ));
                }
                Reply::Snapshot {
                    status: Box::new(self.status_reply(*kind == ReadKind::Telemetry)),
                    state: state_from_readings(&execution.readings),
                }
            }
            ReplyPlan::Read(ReadKind::State) => {
                if let Some((expr, err)) = execution.failed.first() {
                    self.journal.event(&format!(
                        "state read: a register failed ({expr}: {err}); reporting it as a per-sensor unknown"
                    ));
                }
                Reply::State {
                    state: state_from_readings(&execution.readings),
                }
            }
        }
    }

    /// Serve until `stop` is set. Returns Ok once stopped.
    ///
    /// **One thread per connection** (TASKS S8). Before this, the accept loop handled one
    /// connection to completion, so any local process in `sv-ctl` could hold the only EC
    /// writer forever with a keep-alive and block the sentinel's emergency `cool` write.
    /// The EC is still serialized: every `handle_line` runs under the server mutex, so two
    /// connections interleave whole requests, never ACPI calls.
    ///
    /// # Errors
    /// Propagates only listener-level failures; a bad connection is journalled and
    /// its thread exits, because one malformed client must not take the executor
    /// down.
    pub fn serve(self, listener: &UnixListener, stop: &Arc<AtomicBool>) -> std::io::Result<()>
    where
        Self: Send + 'static,
    {
        // round 26 S13: block in `poll(2)`, not in a sleep loop. A pending connection wakes
        // it at once (the old 1 s sleep added up to a second to every `sv status`), and the
        // timeout lets `stop` be honoured without a wake-up connection (§7.1 #23②).
        listener.set_nonblocking(true)?;
        let server = Arc::new(Mutex::new(self));
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let governor_live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let governor = governor_uid();
        while !stop.load(Ordering::SeqCst) {
            use std::os::fd::AsFd;
            let mut fds = [nix::poll::PollFd::new(
                listener.as_fd(),
                nix::poll::PollFlags::POLLIN,
            )];
            match nix::poll::poll(&mut fds, ACCEPT_TIMEOUT_MS) {
                Ok(0) => continue,
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(err) => {
                    log_warn(&server, format!("poll error: {err}"));
                    continue;
                }
            }
            // TASKS r168 S1 SIGN-OFF (Rust 2024 temporary drop order): the `accept()` result
            // temporary now drops at the end of this match instead of the enclosing block.
            // It holds only an unused `TcpStream`/`SocketAddr` (Drop closes an fd; no lock,
            // no message). The accepted `stream` is moved into the spawned thread in the Ok
            // arm, so connection handling and the admission guard are unaffected.
            match listener.accept() {
                Ok((stream, _)) => {
                    // Round 31 S8: capture the peer uid ONCE, for the priority slot and for
                    // the write gate.
                    let peer = peer_uid(&stream);
                    let priority = governor.is_some_and(|uid| peer == Some(uid));
                    if !try_admit_priority(&live, &governor_live, priority) {
                        // TASKS S9: refuse promptly instead of spawning an unbounded thread.
                        // No "error" word: a flood is a client problem, not a daemon fault.
                        let _ = stream.set_nonblocking(true);
                        log_event(
                            &server,
                            if priority {
                                format!(
                                    "connection refused: {MAX_GOVERNOR_CONNECTIONS} governor slots in use"
                                )
                            } else {
                                format!("connection refused: {MAX_CONNECTIONS} already open")
                            },
                        );
                        continue;
                    }
                    stream.set_nonblocking(false)?;
                    let _ = stream.set_read_timeout(Some(CONN_TIMEOUT));
                    let server = Arc::clone(&server);
                    let stop = Arc::clone(stop);
                    let guard = if priority {
                        ConnGuard::governor(Arc::clone(&live), Arc::clone(&governor_live))
                    } else {
                        ConnGuard::ordinary(Arc::clone(&live))
                    };
                    // Detached on purpose: an idle client may hold its socket until
                    // CONN_TIMEOUT, and shutdown must not wait for it. The worker checks
                    // `stop` between reads and exits on its own.
                    std::thread::spawn(move || {
                        let _guard = guard;
                        handle_connection(server, stream, &stop, peer, governor);
                    });
                }
                // A spurious wake (the flag was for a connection another path consumed):
                // just poll again, no sleep.
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => log_warn(&server, format!("accept error: {err}")),
            }
        }
        Ok(())
    }
}

/// Lock the shared server, recovering from a panicked worker instead of poisoning the only
/// EC writer for the rest of the boot.
fn lock_server<'a, A: Acpi, J: Journal>(
    server: &'a Arc<Mutex<Server<A, J>>>,
) -> std::sync::MutexGuard<'a, Server<A, J>> {
    server
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn log_event<A: Acpi, J: Journal>(server: &Arc<Mutex<Server<A, J>>>, message: String) {
    lock_server(server).journal.event(&message);
}

/// [`log_event`] for a survivable fault (TASKS r41 S1: transport errors are `warn`).
fn log_warn<A: Acpi, J: Journal>(server: &Arc<Mutex<Server<A, J>>>, message: String) {
    lock_server(server).journal.warn(&message);
}

/// A client that closes before the reply is a normal connection lifecycle event, not a daemon
/// error (2026-11-07 T1): the tray's short menu deadline, a one-shot CLI killed by `timeout`,
/// and a pipe closed by the caller all look like this. Only these two kinds are benign.
fn client_went_away(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
    )
}

/// The diagnostic for a benign disconnect. It must NOT contain `error`/`panic`/`failed`: the
/// soak sampler counts those words as journal errors, and a benign disconnect must not turn a
/// future verdict into FAIL.
fn client_went_away_text(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::ConnectionReset => {
            "client went away before the reply (connection reset); not a fault"
        }
        _ => "client went away before the reply (broken pipe); not a fault",
    }
}

fn log_connection_error<A: Acpi, J: Journal>(
    server: &Arc<Mutex<Server<A, J>>>,
    err: &std::io::Error,
) {
    if client_went_away(err.kind()) {
        log_event(server, client_went_away_text(err.kind()).to_owned());
    } else {
        log_warn(server, format!("connection error: {err}"));
    }
}

/// One connection's read loop. Reads outside the lock; the whole request (plan + ACPI
/// sequence + claim update) runs inside it, so the EC stays single-accessor (TASKS S8).
fn handle_connection<A: Acpi, J: Journal>(
    server: Arc<Mutex<Server<A, J>>>,
    mut stream: UnixStream,
    stop: &AtomicBool,
    peer_uid: Option<u32>,
    governor_uid: Option<u32>,
) {
    let mut reader = match stream.try_clone() {
        Ok(clone) => BufReader::new(clone),
        Err(err) => {
            log_warn(&server, format!("connection error: {err}"));
            return;
        }
    };
    let mut line = String::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        line.clear();
        // Cap the READ, not just the line: read_line() allocates whatever the peer sends
        // before handle_line() can reject it, so a client that never sends '\n' could grow
        // this String without bound and OOM the only EC writer (an abort leaves `_FSL`
        // held). MAX_LINE+1 is enough to detect and refuse an oversized line.
        let read = match read_capped_line(&mut reader, &mut line) {
            Ok(read) => read,
            Err(err) => {
                log_connection_error(&server, &err);
                return;
            }
        };
        if read == 0 {
            return; // client closed
        }
        if line.trim().is_empty() {
            continue;
        }
        let (reply, close) = lock_server(&server).handle_line_with_close_peer(
            line.trim_end(),
            peer_uid,
            governor_uid,
        );
        let written = stream
            .write_all(reply.as_bytes())
            .and_then(|()| stream.write_all(b"\n"))
            .and_then(|()| stream.flush());
        if let Err(err) = written {
            log_connection_error(&server, &err);
            return;
        }
        if close {
            // Framing is unrecoverable on this connection: the rest of the oversized
            // line is still unread.
            return;
        }
    }
}

/// Read one request line, but never more than `MAX_LINE + 1` bytes.
///
/// `read_line` allocates everything the peer sends before `handle_line` can reject it, so a
/// client that never writes `'\n'` could grow the line without bound and OOM the only EC
/// writer. The cap is the fix; keeping it in one function lets the regression test drive a
/// reader that would otherwise never end.
fn read_capped_line<R: BufRead>(reader: &mut R, line: &mut String) -> std::io::Result<usize> {
    Read::take(reader, MAX_LINE as u64 + 1).read_line(line)
}

/// Refuse to write while another EC writer is reachable.
///
/// The invariant is "exactly one serialized accessor" (`DESIGN §1.2-7`). Until live mode
/// existed it was guaranteed by *architecture* (one process, one writer). Live mode admits
/// a second writer, so the guarantee has to become **enforced**: if anything answers on the
/// other executor's socket, that process is a writer, and two writers on a write-then-read
/// mailbox read each other's results. Refuse, and name the socket so the operator knows
/// exactly what to stop.
///
/// A socket path that exists but does not answer is a leftover inode, not a writer.
///
/// # Errors
/// Returns the reason when another writer is reachable.
pub fn ensure_single_writer(other_socket: &std::path::Path) -> Result<(), String> {
    if !other_socket.exists() {
        return Ok(());
    }
    match UnixStream::connect(other_socket) {
        Ok(_) => Err(format!(
            "accessor conflict: {} answers, so another EC writer is live. Two accessors on \
             the write-then-read /proc/acpi/call mailbox read each other's results \
             (DESIGN §1.2-7), so this process refuses to start in live mode. Stop that \
             executor first.",
            other_socket.display()
        )),
        Err(_) => Ok(()),
    }
}

/// Publish the control socket with the ownership a non-root client needs.
///
/// r199 A5: the old text described the RETIRED Python executor (`panafanpwr` group).
/// Today the governor runs as `User=sv` in group `sv-ctl`; the unit's `Group=sv-ctl` makes
/// the socket born in that group. A `0600 root:root` socket would be unreachable and look
/// like "daemon unreachable" rather than a permission problem.
///
/// # Errors
/// Returns a message when the group is unknown or the change fails.
pub fn publish_socket(path: &std::path::Path, group: &str) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let gid =
        resolve_gid(group).ok_or_else(|| format!("socket group {group:?} is not in /etc/group"))?;
    let meta = std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.gid() != gid {
        // Only touch the owner when it is actually wrong. `chown` needs CAP_CHOWN, and this
        // unit's CapabilityBoundingSet is CAP_SETUID/CAP_SETGID only (no CAP_CHOWN) — so with
        // `Group=sv-ctl` in the unit the socket is BORN in the right group and this branch
        // never runs. It is kept for a manual run, where the correct group is `sv-ctl`.
        std::os::unix::fs::chown(path, None, Some(gid))
            .map_err(|e| format!("chown {} to :{group}: {e}", path.display()))?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .map_err(|e| format!("chmod 0660 {}: {e}", path.display()))?;
    Ok(())
}

/// Resolve a group name to its gid by reading `/etc/group`.
///
/// Hand-rolled on purpose: one lookup does not justify a libc dependency, and the file
/// format is simple enough to parse defensively (a malformed line is skipped, never
/// guessed at).
#[must_use]
pub fn resolve_gid(group: &str) -> Option<u32> {
    parse_gid(&std::fs::read_to_string("/etc/group").ok()?, group)
}

/// The pure part, so the parsing is testable without the machine's group file.
#[must_use]
pub fn parse_gid(etc_group: &str, group: &str) -> Option<u32> {
    etc_group.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        let gid = fields.next()?;
        if name == group {
            gid.trim().parse().ok()
        } else {
            None
        }
    })
}

/// The rolling state of the 1 s RAPL peak sampler (TASKS r233 S1).
///
/// `reset_at` is the instant the last telemetry read took its value; the sampler only raises
/// `max_w` for samples after it, so each governor tick gets exactly its own interval's peak.
#[derive(Clone, Debug, Default)]
pub struct PeakState {
    reset_at: f64,
    max_w: Option<f64>,
    /// Valid 1 s rates counted in this interval. Zero is the "no data" case and is
    /// deliberately distinguishable from a real 0 W peak (TASKS r235 review): the field is
    /// `Option<f64>`, so a missing/failed sampler never becomes a fabricated zero.
    samples: u32,
}

/// Read the RAPL counter from an already-open handle (shared by the sampler and the status).
fn read_energy(file: &mut std::fs::File) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = [0u8; 32];
    file.seek(SeekFrom::Start(0)).ok()?;
    let n = file.read(&mut buf).ok()?;
    std::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

/// The 1 s sampler: a rate per second, keeping the interval maximum (TASKS r233 S1).
///
/// Runs for the life of the executor; a failed read or clock just skips that second. This
/// only ever READS the RAPL counter -- it never touches the EC, so the single-writer rule is
/// unaffected.
fn peak_loop(mut file: std::fs::File, state: std::sync::Arc<std::sync::Mutex<PeakState>>) {
    let mut previous: Option<(u64, f64)> = None;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let Some(now) = boottime_seconds() else {
            continue;
        };
        let Some(energy) = read_energy(&mut file) else {
            continue;
        };
        if let Some((prev_uj, prev_at)) = previous
            && let Some((watts, _)) = rapl_rate(prev_uj, prev_at, energy, now)
            && let Ok(mut guard) = state.lock()
            && now > guard.reset_at
        {
            guard.max_w = Some(guard.max_w.map_or(watts, |max| max.max(watts)));
            guard.samples = guard.samples.saturating_add(1);
        }
        previous = Some((energy, now));
    }
}

/// The shortest interval a RAPL rate is computed over, in seconds (TASKS S15).
const RAPL_MIN_INTERVAL_S: f64 = 0.5;

/// The longest interval a RAPL rate is still called "current power", in seconds (TASKS S4/F7).
///
/// `energy_uj` is a counter, so the rate is the average over the whole gap since the last
/// sample. After a suspend (or with nobody polling) that gap is minutes to hours, and a
/// multi-hour average is not the machine's power NOW -- neither for a human reading `sv status`
/// nor for the auto-tier decision. Beyond this the sample is refused (and rebased).
const RAPL_MAX_INTERVAL_S: f64 = 300.0;

/// `CLOCK_BOOTTIME` with sub-second resolution (`/proc/uptime`), so the rate survives a
/// suspend that `Instant` (CLOCK_MONOTONIC) would silently skip.
fn boottime_seconds() -> Option<f64> {
    std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Package power for one RAPL sample pair, with the window it was averaged over.
///
/// `None` for an interval shorter than [`RAPL_MIN_INTERVAL_S`] (the quantisation dominates),
/// longer than [`RAPL_MAX_INTERVAL_S`] (an hours-long average is not "current power"), and for
/// a counter that went BACKWARDS. The old code treated that as "the delta is the whole
/// counter", which reported a huge spike on every suspend/resume.
///
/// The window is returned so the caller can SAY it (`power 3.4 W (avg 240s)`) instead of
/// presenting an average as an instant (TASKS S4/F7).
#[must_use]
pub fn rapl_rate(
    previous_uj: u64,
    previous_at_s: f64,
    energy_uj: u64,
    now_s: f64,
) -> Option<(f64, f64)> {
    let seconds = now_s - previous_at_s;
    if !(RAPL_MIN_INTERVAL_S..=RAPL_MAX_INTERVAL_S).contains(&seconds) || energy_uj < previous_uj {
        return None;
    }
    Some(((energy_uj - previous_uj) as f64 / 1e6 / seconds, seconds))
}

#[must_use]
pub fn encode(reply: &Reply) -> String {
    serde_json::to_string(reply).unwrap_or_else(|err| {
        // Serialising our own type cannot fail; if it somehow does, say so rather
        // than emitting an empty line the client would read as a hang.
        format!(r#"{{"reply":"refused","note":"reply encoding failed: {err}"}}"#)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acpi::MockAcpi;

    fn server(mode: RunMode, responses: &[&str]) -> Server<MockAcpi, VecJournal> {
        Server::new(
            MockAcpi::with_responses(responses),
            Context::default(),
            mode,
            VecJournal::default(),
        )
    }

    /// TASKS r41 S1: `warn` is a real journal priority only on the journal's own stream. A
    /// `--log` file must stay pure text (`<4>` there is noise nobody parses).
    #[test]
    fn only_the_stderr_journal_stream_gets_the_warn_prefix() {
        let path = std::env::temp_dir().join(format!(
            "sv-journal-warn-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        {
            let journal = FileJournal::to_file(&path).expect("temp journal");
            journal.warn("partial write: 1 action(s) not applied");
            journal.event("live: sent 1 action(s)");
        }
        let text = std::fs::read_to_string(&path).expect("journal text");
        assert!(text.contains("partial write"), "{text}");
        assert!(
            !text.contains("<4>"),
            "a log file must not carry the syslog prefix: {text}"
        );
        assert!(!text.contains("warn: "), "{text}");
        let _ = std::fs::remove_file(&path);

        // The stderr sink on a journal stream DOES prefix; the choice is made at open time
        // (`to_stderr` reads JOURNAL_STREAM), which is the part a unit test can pin without
        // capturing the process's stderr.
        assert_eq!(warn_prefix(true), "<4>");
        assert_eq!(warn_prefix(false), "");
    }

    /// TASKS r130 T226: the per-write EC trail is diagnostic noise by default. `--trace-ec`
    /// (or `SV_HW_TRACE_EC=1` in `main`) restores it exactly; warnings and the shadow plan
    /// are never gated.
    #[test]
    fn the_live_ec_trail_is_off_by_default_and_back_with_trace_ec() {
        let mut quiet = server(RunMode::Live, &[]);
        quiet.handle_line(r#"{"command":"pin-durable-curve"}"#);
        assert!(
            quiet
                .journal
                .lines()
                .iter()
                .all(|line| !line.contains("live: sent")),
            "a successful write must be silent by default: {:?}",
            quiet.journal.lines()
        );

        let mut traced = server(RunMode::Live, &[]).with_trace_ec(true);
        traced.handle_line(r#"{"command":"pin-durable-curve"}"#);
        assert!(
            traced
                .journal
                .lines()
                .iter()
                .any(|line| line.contains("live: sent 1 action(s)")),
            "trace-ec must print the old line: {:?}",
            traced.journal.lines()
        );

        // A partial write is a WARN in both modes: the gate covers the routine trail only.
        for trace in [false, true] {
            let mut s = server(RunMode::Live, &[]).with_trace_ec(trace);
            s.acpi.fail_at = Some(0);
            let reply = s.handle_line(r#"{"command":"pin-durable-curve"}"#);
            assert!(reply.contains("\"reply\":\"refused\""), "{reply}");
            assert!(
                s.journal
                    .lines()
                    .iter()
                    .any(|line| line.contains("partial write")),
                "trace={trace}: {:?}",
                s.journal.lines()
            );
        }

        // Shadow keeps its own planned line (not part of this gate).
        let mut shadow = server(RunMode::Shadow, &[]);
        shadow.handle_line(r#"{"command":"pin-durable-curve"}"#);
        assert!(
            shadow
                .journal
                .lines()
                .iter()
                .any(|line| line.contains("shadow: planned"))
        );
    }

    /// A fake that only models `event` must keep working: `warn` defaults to it rather than
    /// making every test double implement a second sink.
    #[test]
    fn warn_defaults_to_event_for_a_single_sink_journal() {
        struct OnlyEvent(std::sync::Mutex<Vec<String>>);
        impl Journal for OnlyEvent {
            fn event(&self, msg: &str) {
                self.0.lock().unwrap().push(msg.to_owned());
            }
        }
        let fake = OnlyEvent(std::sync::Mutex::new(Vec::new()));
        fake.warn("a failed write");
        assert_eq!(fake.0.lock().unwrap().as_slice(), ["a failed write"]);
    }

    #[test]
    fn the_rapl_rate_is_unknown_on_a_wrap_or_an_implausible_window() {
        // 12 W over 2 s: 24 J. The window is returned with the rate (TASKS S4/F7).
        let (watts, window) =
            rapl_rate(1_000_000, 100.0, 25_000_000, 102.0).expect("a usable pair");
        assert!((watts - 12.0).abs() < 1e-9, "{watts}");
        assert!((window - 2.0).abs() < 1e-9, "{window}");
        // Counter went backwards (wrap, or a suspend that reset the read): unknown, never a
        // spike made of the whole counter.
        assert_eq!(rapl_rate(50_000_000, 100.0, 1_000, 102.0), None);
        // Sub-half-second windows are dominated by the counter's quantisation.
        assert_eq!(rapl_rate(1_000_000, 100.0, 1_100_000, 100.1), None);
        // A window longer than the 300 s cap is an average, not "current power".
        assert_eq!(rapl_rate(1_000_000, 100.0, 2_000_000, 100.0 + 301.0), None);
        assert!(rapl_rate(1_000_000, 100.0, 2_000_000, 100.0 + 300.0).is_some());
    }

    /// Round 29 E1: a display query must not rebase the governor's RAPL window. Under the old
    /// single baseline, the `status` at 104.9 would move the shared sample, and the governor's
    /// read at 105.0 would see a 0.1 s window -> `None` (a missing skin-trust/PL input).
    #[test]
    fn a_display_query_cannot_shorten_the_governors_power_window() {
        let path = std::env::temp_dir().join(format!(
            "sv-rapl-split-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "1000000\n").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mut s = server(RunMode::Live, &[]).with_rapl(file);

        // The governor's first tick only establishes its baseline.
        assert!(s.sample_watts_at(true, 100.0).is_none());
        // A user `sv status` 4.9 s later only touches the display baseline.
        assert!(s.sample_watts_at(false, 104.9).is_none());
        // The governor's next tick (5 s after its own sample) still gets a full-tick rate:
        // 5 000 000 uJ over 5 s = 1 W.
        std::fs::write(&path, "6000000\n").unwrap();
        let (watts, window) = s
            .sample_watts_at(true, 105.0)
            .expect("the display query must not make the governor's power None");
        assert!((watts - 1.0).abs() < 0.01, "{watts}");
        assert!((window - 5.0).abs() < 0.01, "{window}");
        // And the display path still works on its own window.
        std::fs::write(&path, "7000000\n").unwrap();
        let (display, _window) = s
            .sample_watts_at(false, 105.9)
            .expect("the display window keeps its own baseline");
        // 6 000 000 uJ over 1.0 s = 6 W.
        assert!((display - 6.0).abs() < 0.01, "{display}");
        std::fs::remove_file(&path).ok();
    }

    /// TASKS r43.3 T10: a display read inside `RAPL_MIN_INTERVAL_S` used to blank the power.
    /// The display path now repeats its last computed value (with the window that produced it);
    /// the telemetry path stays strict, and a backwards counter clears the repeat.
    #[test]
    fn a_display_read_inside_the_window_repeats_the_last_power() {
        let path = std::env::temp_dir().join(format!(
            "sv-rapl-carry-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "1000000\n").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mut s = server(RunMode::Live, &[]).with_rapl(file);

        // A fresh display baseline has nothing to repeat.
        assert!(s.sample_watts_at(false, 100.0).is_none());
        assert!(
            s.sample_watts_at(false, 100.1).is_none(),
            "no computed value yet -> unknown, never 0"
        );

        // A real 1 s window: 10 J / 1 s = 10 W.
        std::fs::write(&path, "11000000\n").unwrap();
        let (watts, window) = s.sample_watts_at(false, 101.0).unwrap();
        assert!((watts - 10.0).abs() < 0.01, "{watts}");
        assert!((window - 1.0).abs() < 0.01, "{window}");

        // 0.2 s later: too short to mean anything, but the DISPLAY repeats the value.
        std::fs::write(&path, "13000000\n").unwrap();
        let (again, again_window) = s
            .sample_watts_at(false, 101.2)
            .expect("the display repeats its last computed power");
        assert!((again - 10.0).abs() < 0.01, "{again}");
        assert!((again_window - window).abs() < 1e-9, "{again_window}");
        assert!(
            (again_window - window).abs() < 1e-9,
            "the repeated value keeps ITS window, not the short one"
        );

        // The telemetry path at the same cadence is still strict (no stale auto decisions).
        assert!(s.sample_watts_at(true, 102.0).is_none());
        std::fs::write(&path, "14000000\n").unwrap();
        assert!(
            s.sample_watts_at(true, 102.2).is_none(),
            "telemetry must never use a repeated value"
        );

        // A counter that went backwards clears the repeat instead of lying.
        std::fs::write(&path, "5000000\n").unwrap();
        assert!(
            s.sample_watts_at(false, 200.0).is_none(),
            "a backwards counter is unknown"
        );
        std::fs::write(&path, "5000001\n").unwrap();
        assert!(
            s.sample_watts_at(false, 200.1).is_none(),
            "the pre-wrap value is not repeated"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn resolves_a_gid_from_the_group_file_format() {
        let etc = "root:x:0:\ndaemon:x:1:\nsv-ctl:x:986:\nsv:x:987:\n";
        assert_eq!(parse_gid(etc, "sv-ctl"), Some(986));
        assert_eq!(parse_gid(etc, "sv"), Some(987));
        assert_eq!(parse_gid(etc, "absent"), None);
        // Defensive: a malformed or truncated line is skipped, never guessed at.
        assert_eq!(parse_gid("broken-line\nx:x:\ny:y:notanumber:\n", "x"), None);
        assert_eq!(parse_gid("", "root"), None);
    }

    #[test]
    fn live_mode_refuses_while_another_writer_answers() {
        use std::path::PathBuf;

        /// Removes the temp dir on drop, so a failing assertion cannot leave it behind.
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!("sv-hw-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _cleanup = Cleanup(dir.clone());
        let path = dir.join("other.sock");
        let _ = std::fs::remove_file(&path);

        // Nothing there at all: allowed.
        assert!(
            ensure_single_writer(&path).is_ok(),
            "an absent path is not a writer"
        );

        // A live listener IS a writer: refused, and the message names it.
        let listener = UnixListener::bind(&path).expect("bind");
        let err = ensure_single_writer(&path).expect_err("a live writer must be refused");
        assert!(
            err.contains("other.sock"),
            "the message must name the socket: {err}"
        );
        assert!(err.contains("another EC writer"), "{err}");
        drop(listener);

        // A leftover inode with nothing listening is NOT a writer: allowed.
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"").unwrap();
        assert!(
            ensure_single_writer(&path).is_ok(),
            "a stale inode is not a writer"
        );
    }

    #[test]
    fn shadow_write_reply_carries_the_exact_payloads_and_sends_nothing() {
        let mut s = server(RunMode::Shadow, &[]);
        let reply = s.handle_line(r#"{"command":"set-power-limits","pl1":6,"pl2":6}"#);
        // TASKS r122 T211: shadow cannot read the EC, and an UNKNOWN regime prefers the safe
        // leave sequence (an extra SEFM/SEPL does not change the direction), so the plan is
        // the five-action one rather than a bare pair.
        assert_eq!(
            reply,
            r#"{"reply":"shadow","planned":["\\_SB.PC00.LPCB.EC0.SEFM 0x00","\\_SB.PC00.LPCB.EC0.SEPL 0x01","\\_SB.PC00.LPCB.EC0.EC88 0xB5 0x79 0x00 0x00","\\_SB.PC00.LPCB.EC0.EC88 0xB5 0xCA 0x06 0x0A","\\_SB.PC00.LPCB.EC0.EC88 0xB5 0xCB 0x06 0x00"]}"#
        );
        assert!(
            s.acpi.calls.is_empty(),
            "shadow must not touch the transport for writes"
        );
        assert!(s.journal.lines()[0].contains("shadow: planned 5 write(s), none sent"));
    }

    /// TASKS r235 review: an interval with no valid 1 s sample is `(None, 0)` -- "peak
    /// unavailable" -- and must never be fabricated into `Some(0.0)` (which would make the
    /// skin-trust domain test silently fall back to the mean).
    #[test]
    fn an_empty_peak_interval_is_unavailable_not_zero_watts() {
        let state = std::sync::Arc::new(std::sync::Mutex::new(PeakState::default()));
        let s = server(RunMode::Live, &[]).with_peak_state(std::sync::Arc::clone(&state));
        let (peak, samples, _elapsed) = s.take_peak_interval();
        assert_eq!(
            (peak, samples),
            (None, 0),
            "no sample must be None/0, never Some(0.0)"
        );
        // A real interval with three valid samples reports the maximum and the count, then
        // resets for the next window.
        {
            let mut guard = state.lock().expect("peak lock");
            guard.max_w = Some(28.0);
            guard.samples = 3;
        }
        let (peak, samples, _) = s.take_peak_interval();
        assert_eq!((peak, samples), (Some(28.0), 3));
        let (peak, samples, _) = s.take_peak_interval();
        assert_eq!((peak, samples), (None, 0), "the interval resets");
        // A genuinely sampled zero-watt interval is still distinguishable from "no data".
        {
            let mut guard = state.lock().expect("peak lock");
            guard.max_w = Some(0.0);
            guard.samples = 1;
        }
        let (peak, samples, _) = s.take_peak_interval();
        assert_eq!((peak, samples), (Some(0.0), 1));
    }

    #[test]
    fn status_never_claims_ownership_in_shadow() {
        let mut s = server(RunMode::Shadow, &[]);
        assert_eq!(
            s.handle_line(r#"{"command":"status"}"#),
            r#"{"reply":"status","mode":"shadow","authoritative":false,"ppd":null,"ppd_error":null,"fan":"auto","profile_config":{},"limits":null,"power_mode":null,"power_watts":null,"power_peak_w":null,"power_window_s":null,"effective_tier":null,"pl_mode":null,"limits_known":false}"#
        );
        let mut live = server(RunMode::Live, &[]);
        assert!(
            live.handle_line(r#"{"command":"status"}"#)
                .contains(r#""authoritative":true"#)
        );
    }

    /// SV-TASKS §7.2: the status shows the tier the OS lever is effectively following -- the
    /// user's intent on AC, but power-saver on battery (where EPP is forced to `power`), so a UI
    /// never displays `performance` while the machine is capped. Hermetic: both reads are
    /// injected from a temp dir, so the host's real power state cannot affect the assertion.
    #[test]
    fn pinning_the_durable_curve_claims_cool_and_reset_writes_cool() {
        // TASKS S3: pin writes SEFM(0), so the EC curve is cool. A leftover `auto:quiet`
        // claim made the governor see claim==desired and never reconcile.
        let mut s = server(RunMode::Live, &[]);
        s.claim = "auto:quiet".to_owned();
        s.ctx.desired_curve = sv_core::Curve::Quiet;

        let reply = s.handle_line(r#"{"command":"pin-durable-curve"}"#);
        assert_eq!(reply, r#"{"reply":"ack"}"#);
        let status = s.handle_line(r#"{"command":"status"}"#);
        assert!(status.contains(r#""fan":"auto:cool""#), "{status}");

        // A later reset re-asserts the curve the executor believes is pinned: after the pin
        // that is cool, so the 0x79 write must be 0x00.
        s.acpi.calls.clear();
        s.handle_line(r#"{"command":"reset"}"#);
        assert!(
            s.acpi
                .calls
                .iter()
                .any(|call| call.contains("EC88 0xB5 0x79 0x00 0x00")),
            "{:?}",
            s.acpi.calls
        );
    }

    /// Round 29 E2: the governor's lean telemetry does not compute the DISPLAY-only fields.
    /// With a valid power state attached, `status` reports the tier while `state-telemetry`
    /// reports null -- proof that the lean path skipped those file reads.
    #[test]
    fn state_telemetry_skips_the_display_only_status_fields() {
        let dir = std::env::temp_dir().join(format!(
            "sv-telemetry-lean-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let power_supply = dir.join("power_supply");
        std::fs::create_dir_all(power_supply.join("AC")).unwrap();
        std::fs::write(dir.join("tier"), "performance\n").unwrap();
        std::fs::write(dir.join("mode"), "sv\n").unwrap();
        std::fs::write(power_supply.join("AC").join("online"), "1\n").unwrap();
        let paths = PowerState {
            tier_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            power_supply_dir: power_supply,
            auto_tier_file: None,
        };
        let mut s = server(RunMode::Live, &[]).with_power_state(paths);

        let full: serde_json::Value =
            serde_json::from_str(&s.handle_line(r#"{"command":"status"}"#)).unwrap();
        assert_eq!(full["effective_tier"], serde_json::json!("performance"));

        let lean: serde_json::Value =
            serde_json::from_str(&s.handle_line(r#"{"command":"state-telemetry"}"#)).unwrap();
        assert!(lean["status"]["effective_tier"].is_null(), "{lean}");
        assert!(lean["status"]["ppd"].is_null(), "{lean}");
        assert!(lean["status"]["limits"].is_null(), "{lean}");
        assert!(lean["status"]["power_mode"].is_null(), "{lean}");
        // The fields the governor actually uses are still there.
        assert!(lean["status"]["fan"].is_string(), "{lean}");
        assert!(lean["status"]["profile_config"].is_object(), "{lean}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn status_reports_the_effective_tier_from_the_power_state() {
        let dir = std::env::temp_dir().join(format!(
            "sv-effective-tier-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let power_supply = dir.join("power_supply");
        std::fs::create_dir_all(power_supply.join("AC")).unwrap();
        std::fs::write(dir.join("tier"), "performance\n").unwrap();
        let paths = PowerState {
            tier_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            power_supply_dir: power_supply.clone(),
            auto_tier_file: None,
        };
        let tier_of = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["effective_tier"].clone()
        };

        // Round 26 S6: four quadrants. `sv` on AC shows the user's tier, `sv` on battery the
        // forced power-saver personality, and `system` folds to balanced in both states
        // (`epp_for(System)` is `balance_performance`).
        std::fs::write(dir.join("mode"), "sv\n").unwrap();
        std::fs::write(power_supply.join("AC").join("online"), "1\n").unwrap();
        let mut on_ac = server(RunMode::Live, &[]).with_power_state(paths.clone());
        assert_eq!(tier_of(&mut on_ac), serde_json::json!("performance"));

        std::fs::write(power_supply.join("AC").join("online"), "0\n").unwrap();
        let mut on_battery = server(RunMode::Live, &[]).with_power_state(paths.clone());
        assert_eq!(tier_of(&mut on_battery), serde_json::json!("power-saver"));

        std::fs::write(dir.join("mode"), "system\n").unwrap();
        std::fs::write(power_supply.join("AC").join("online"), "1\n").unwrap();
        let mut system_ac = server(RunMode::Live, &[]).with_power_state(paths.clone());
        assert_eq!(tier_of(&mut system_ac), serde_json::json!("balanced"));

        std::fs::write(power_supply.join("AC").join("online"), "0\n").unwrap();
        let mut system_battery = server(RunMode::Live, &[]).with_power_state(paths);
        assert_eq!(tier_of(&mut system_battery), serde_json::json!("balanced"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A client can apply a mode directly, and then PPD's own value no longer describes what
    /// is in force -- so the status has to report what the EXECUTOR applied.
    #[test]
    fn status_reports_the_mode_the_executor_applied() {
        let mut s = server(RunMode::Live, &[]);
        let mode_of = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["power_mode"].clone()
        };

        assert!(mode_of(&mut s).is_null(), "nothing applied yet");
        s.handle_line(r#"{"command":"apply-system-power-profile","spp":"performance"}"#);
        assert_eq!(mode_of(&mut s), "performance");
        s.handle_line(r#"{"command":"apply-system-power-profile","spp":"power-saver"}"#);
        assert_eq!(mode_of(&mut s), "power-saver");

        // TASKS r141 S1: a clear leaves SEFM=0 + SEPL=1 -- no Spp names that mix, so the
        // reported mode must be unknown (a script must not read `performance` there).
        s.handle_line(r#"{"command":"clear-power-limits"}"#);
        assert!(
            mode_of(&mut s).is_null(),
            "a cleared power mode is not the last applied profile"
        );
    }

    /// The inverse `set-power-limits` never had: handing the registers back to the firmware.
    #[test]
    fn clear_power_limits_drops_the_cap_reset_would_re_assert() {
        let mut s = server(RunMode::Live, &[]);
        let limits_of = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["limits"].clone()
        };

        s.handle_line(r#"{"command":"set-power-limits","pl1":6,"pl2":6}"#);
        assert_eq!(limits_of(&mut s)["pl1"], 6);

        // `reset` re-asserts it (faithful to the deployed Python, and pinned by the contract
        // test) -- which is exactly why an explicit clear had to be added.
        s.handle_line(r#"{"command":"reset"}"#);
        assert_eq!(limits_of(&mut s)["pl1"], 6, "reset keeps the cap");

        s.handle_line(r#"{"command":"clear-power-limits"}"#);
        assert!(limits_of(&mut s).is_null(), "clear drops it");
    }

    /// TASKS S1: a clear that names a curve must ADOPT it, or the next mode change/resume
    /// re-asserts the stale idle curve (the "hand-back leaves quiet" defect, from the other
    /// side of the ledger).
    #[test]
    fn a_named_clear_curve_is_what_the_next_mode_change_re_asserts() {
        let mut s = server(RunMode::Live, &[]);
        s.handle_line(r#"{"command":"set-fan-profile","name":"quiet"}"#);
        assert_eq!(s.ctx.desired_curve, sv_core::Curve::Quiet);

        s.handle_line(r#"{"command":"clear-power-limits","curve":"cool"}"#);
        assert_eq!(
            s.ctx.desired_curve,
            sv_core::Curve::Cool,
            "the executor must adopt the curve it wrote last"
        );

        s.acpi.calls.clear();
        s.handle_line(r#"{"command":"apply-system-power-profile","spp":"balanced"}"#);
        assert!(
            s.acpi
                .calls
                .iter()
                .any(|call| call.contains("EC88 0xB5 0x79 0x00 0x00")),
            "a later mode change kept the stale curve: {:?}",
            s.acpi.calls
        );
        assert!(!s.acpi.calls.iter().any(|call| call.contains("0x79 0x05")));
    }

    /// The status must report the limits ACTUALLY in force -- a client that cannot tell will
    /// set them again from memory.
    #[test]
    fn status_reports_the_limits_in_force() {
        let mut s = server(RunMode::Live, &[]);
        let limits_of = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["limits"].clone()
        };

        assert!(limits_of(&mut s).is_null(), "nothing written yet");

        s.handle_line(r#"{"command":"set-power-limits","pl1":6,"pl2":8}"#);
        let after = limits_of(&mut s);
        assert_eq!(after["pl1"], 6, "{after}");
        assert_eq!(after["pl2"], 8, "{after}");

        // A reset re-applies the profile AND re-asserts the cap, so it stays in force: the
        // status must keep saying so. (This is faithful to the deployed Python, and to the
        // contract test that pins the re-application constraint.)
        s.handle_line(r#"{"command":"reset"}"#);
        assert_eq!(limits_of(&mut s)["pl1"], 6, "reset re-asserts the cap");

        // A refused write must not be remembered as if it had happened.
        let mut fresh = server(RunMode::Live, &[]);
        fresh.handle_line(r#"{"command":"set-power-limits","pl1":99,"pl2":99}"#);
        assert!(limits_of(&mut fresh).is_null(), "a refusal is not a limit");
    }

    /// SV-TASKS §7.3 audit: a REFUSED `set-power-limits` must not clear a previously applied cap.
    /// The refusal leaves `execution.failed` empty, so the pre-fix bookkeeping ran
    /// `PowerLimits::new(99,99).ok() == None` and reported `limits:null` while the EC still held
    /// the old cap (claim != truth). The test above used a FRESH server, which hid this.
    #[test]
    fn a_refused_power_limit_does_not_clear_the_previous_cap() {
        let mut s = server(RunMode::Live, &[]);
        let limits_of = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["limits"].clone()
        };
        s.handle_line(r#"{"command":"set-power-limits","pl1":6,"pl2":6}"#);
        assert_eq!(limits_of(&mut s)["pl1"], 6);
        s.handle_line(r#"{"command":"set-power-limits","pl1":99,"pl2":99}"#);
        assert_eq!(
            limits_of(&mut s)["pl1"],
            6,
            "a refusal must not clear the applied cap"
        );
    }

    /// In shadow nothing reaches the EC, so nothing may be reported as in force.
    #[test]
    fn shadow_never_reports_limits_it_did_not_write() {
        let mut s = server(RunMode::Shadow, &[]);
        s.handle_line(r#"{"command":"set-power-limits","pl1":6,"pl2":6}"#);
        let reply = s.handle_line(r#"{"command":"status"}"#);
        assert!(reply.contains(r#""limits":null"#), "{reply}");
    }

    /// The claim must follow what was ACTUALLY written, in the governor's vocabulary.
    #[test]
    fn the_fan_claim_follows_each_write_in_live_mode() {
        let mut s = server(RunMode::Live, &[]);
        let claim = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["fan"].as_str().unwrap().to_owned()
        };

        // Nothing written yet: bare `auto` = Unknown, the honest answer.
        assert_eq!(claim(&mut s), "auto");

        s.handle_line(r#"{"command":"set-fan-profile","name":"quiet"}"#);
        assert_eq!(claim(&mut s), "auto:quiet");
        s.handle_line(r#"{"command":"set-fan-profile","name":"cool"}"#);
        assert_eq!(claim(&mut s), "auto:cool");

        // A manual speed is an override, and the governor parses it as Manual(n).
        s.handle_line(r#"{"command":"set-fan-speed","value":60}"#);
        assert_eq!(claim(&mut s), "override:60");

        // Released to the firmware: back to Unknown, NOT a leftover curve we no longer hold.
        s.handle_line(r#"{"command":"release-fan-speed"}"#);
        assert_eq!(claim(&mut s), "auto");

        // A mode change re-asserts the desired curve, so the claim follows that curve.
        s.handle_line(r#"{"command":"apply-system-power-profile","spp":"balanced"}"#);
        assert_eq!(claim(&mut s), "auto:cool");

        // Reads and refusals change nothing.
        let before = claim(&mut s);
        s.handle_line(r#"{"command":"power-modes"}"#);
        s.handle_line(r#"{"command":"set-power-limits","pl1":99,"pl2":99}"#);
        assert_eq!(claim(&mut s), before);
    }

    /// T1 / HISTORY §31.1: the executor must keep the curve the governor last pinned, so a
    /// later mode change (or reset/resume) re-asserts THAT curve, not the construction
    /// default. Before the fix `SetFanProfile` moved the claim but never the context, so the
    /// next `SEFM`/`SEPL` re-derive silently wrote `cool` back over the governor's `quiet`.
    #[test]
    fn set_fan_profile_updates_the_context_so_a_mode_change_re_asserts_it() {
        let mut s = server(RunMode::Live, &[]);
        // The last EC 0x79 write the transport saw: the curve that is actually in force.
        let last_curve_write = |s: &Server<MockAcpi, VecJournal>| {
            s.acpi
                .calls
                .iter()
                .rev()
                .find(|c| c.contains("EC88 0xB5 0x79"))
                .cloned()
        };

        s.handle_line(r#"{"command":"set-fan-profile","name":"quiet"}"#);
        assert!(
            last_curve_write(&s)
                .as_deref()
                .is_some_and(|c| c.ends_with("0x05 0x00")),
            "the quiet byte (0x05) must be written: {:?}",
            s.acpi.calls
        );

        // A mode change re-derives 0x79; it must re-assert quiet, not fall back to cool.
        s.handle_line(r#"{"command":"apply-system-power-profile","spp":"balanced"}"#);
        let after = last_curve_write(&s).expect("a curve write ran");
        assert!(
            after.ends_with("0x05 0x00"),
            "mode change must re-assert the pinned quiet curve, got {after}"
        );

        // And the claim the governor reads agrees with the curve actually written.
        let reply = s.handle_line(r#"{"command":"status"}"#);
        assert!(reply.contains(r#""fan":"auto:quiet""#), "{reply}");
    }

    /// In shadow nothing reached the EC, so adopting a claim would report telemetry for a
    /// write that never happened -- and the governor drives the fan on that telemetry.
    #[test]
    fn shadow_writes_never_move_the_fan_claim() {
        let mut s = server(RunMode::Shadow, &[]);
        for request in [
            r#"{"command":"set-fan-profile","name":"quiet"}"#,
            r#"{"command":"set-fan-speed","value":60}"#,
            r#"{"command":"apply-system-power-profile","spp":"performance"}"#,
        ] {
            s.handle_line(request);
        }
        let reply = s.handle_line(r#"{"command":"status"}"#);
        assert!(
            reply.contains(r#""fan":"auto""#),
            "a shadow run must not claim a curve it never wrote: {reply}"
        );
    }

    #[test]
    fn status_reports_the_configured_profile_map() {
        use sv_ipc::typed::ProfileFanConfig;
        let map = [
            (
                "performance",
                ProfileFanConfig {
                    fan_profile: Some("cool".into()),
                },
            ),
            // The dangerous case the governor warns about, reported as-is rather than hidden.
            ("power-saver", ProfileFanConfig { fan_profile: None }),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();

        let mut s = server(RunMode::Shadow, &[]).with_profile_config(map);
        let reply = s.handle_line(r#"{"command":"status"}"#);
        assert!(
            reply.contains(r#""performance":{"fan_profile":"cool"}"#),
            "{reply}"
        );
        assert!(
            reply.contains(r#""power-saver":{"fan_profile":null}"#),
            "{reply}"
        );
    }

    /// TASKS r38 S1: the power-limit regime follows the requests -- `vendor` only when the
    /// system PERFORMANCE profile is applied with NO custom limits (the planner appends
    /// `desired_limits` when the context has them, which would make it `envelope`).
    #[test]
    fn the_pl_mode_reports_vendor_envelope_and_none() {
        let mode = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["pl_mode"].as_str().map(str::to_owned)
        };
        let mut s = server(RunMode::Live, &[]);
        assert_eq!(mode(&mut s), None, "nothing decided yet");

        // Clear first (what the governor does), then apply the system performance profile.
        assert!(
            s.handle_line(r#"{"command":"clear-power-limits"}"#)
                .contains("ack")
        );
        assert_eq!(mode(&mut s).as_deref(), Some("none"));
        assert!(
            s.handle_line(r#"{"command":"apply-system-power-profile","spp":"performance"}"#)
                .contains("ack")
        );
        assert_eq!(mode(&mut s).as_deref(), Some("vendor"));
        assert!(
            s.handle_line(r#"{"command":"status"}"#)
                .contains(r#""limits":null"#)
        );

        // A cap in force is the envelope regime again.
        assert!(
            s.handle_line(r#"{"command":"set-power-limits","pl1":17,"pl2":17}"#)
                .contains("ack")
        );
        assert_eq!(mode(&mut s).as_deref(), Some("envelope"));
        // And a clear returns to `none`.
        assert!(
            s.handle_line(r#"{"command":"clear-power-limits"}"#)
                .contains("ack")
        );
        assert_eq!(mode(&mut s).as_deref(), Some("none"));
    }

    /// TASKS S6 (F2): the executor no longer observes PPD, so the field is a constant
    /// `null` in BOTH the full and the lean status. The shape is kept for old clients.
    #[test]
    fn the_executor_reports_no_ppd_at_all() {
        let mut s = server(RunMode::Live, &[]);
        let full = s.handle_line(r#"{"command":"status"}"#);
        assert!(full.contains(r#""ppd":null"#), "{full}");
        assert!(full.contains(r#""ppd_error":null"#), "{full}");
        let lean = s.handle_line(r#"{"command":"state-telemetry"}"#);
        assert!(lean.contains(r#""ppd":null"#), "{lean}");
    }

    #[test]
    fn malformed_and_unknown_requests_are_refused_not_fatal() {
        let mut s = server(RunMode::Shadow, &[]);
        for bad in [
            "not json at all",
            r#"{"command":"nope"}"#,
            r#"{"command":"set-fan-profile","name":"bogus"}"#,
            r#"{"command":"set-power-limits","pl1":"x","pl2":6}"#,
            r#"{"command":"set-power-limits","pl1":6}"#,
            r#"{"command":"status","extra":1}"#,
        ] {
            let reply = s.handle_line(bad);
            assert!(reply.contains(r#""reply":"refused""#), "{bad} -> {reply}");
        }
        assert!(
            s.acpi.calls.is_empty(),
            "a malformed request must not reach the EC"
        );
        // ... and the server is still usable.
        let mut s2 = server(RunMode::Shadow, &["0x1"]);
        assert!(s2.handle_line("bad").contains("refused"));
        assert!(s2.handle_line(r#"{"command":"status"}"#).contains("shadow"));
    }

    #[test]
    fn an_oversized_line_is_refused_and_reported() {
        let mut s = server(RunMode::Shadow, &[]);
        let huge = "x".repeat(MAX_LINE + 1);
        let (reply, close) = s.handle_line_with_close(&huge);
        assert!(reply.contains("too long"), "{reply}");
        assert!(
            close,
            "an oversized line must mark the connection for close (§7.1 #23①)"
        );
        assert!(s.acpi.calls.is_empty());
    }

    /// 2026-11-05: the READ is capped, not just `handle_line`. Without the cap, `read_line`
    /// keeps consuming (and allocating) a client that never sends `'\n'`, so the only EC
    /// writer can be OOM-aborted. The source supplies 4*MAX_LINE bytes and then EOF: the
    /// pre-fix code would return all 4*MAX_LINE bytes, so the equality below fails loudly.
    #[test]
    fn the_request_read_is_capped_without_a_newline() {
        let mut reader = std::io::BufReader::new(std::io::repeat(b'x').take((MAX_LINE * 4) as u64));
        let mut line = String::new();
        let read = read_capped_line(&mut reader, &mut line).expect("the cap must stop the read");
        assert_eq!(read, MAX_LINE + 1, "the cap is MAX_LINE+1 bytes");
        assert_eq!(line.len(), MAX_LINE + 1);
    }

    #[test]
    fn a_normal_line_does_not_close_the_connection() {
        let mut s = server(RunMode::Shadow, &[]);
        let (_, close) = s.handle_line_with_close(r#"{"command":"status"}"#);
        assert!(!close);
    }

    #[test]
    fn only_broken_pipe_and_reset_are_client_disconnects() {
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::ConnectionReset,
        ] {
            assert!(client_went_away(kind), "{kind:?} is a client disconnect");
        }
        for kind in [
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::Other,
        ] {
            assert!(!client_went_away(kind), "{kind:?} is a real error");
        }
        // The benign text must never match the soak sampler's `error|panic|failed` grep.
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::ConnectionReset,
        ] {
            let text = client_went_away_text(kind);
            assert!(
                !text.contains("error") && !text.contains("panic") && !text.contains("failed"),
                "{text}"
            );
        }
    }

    /// T1: a client that sends a request and closes before reading the reply must produce a
    /// benign event, not `connection error`.
    #[test]
    fn a_client_that_closes_before_the_reply_is_not_an_error() {
        let (server_stream, mut client) = UnixStream::pair().expect("socket pair");
        client
            .write_all(b"{\"command\":\"status\"}\n")
            .expect("write the request");
        client
            .shutdown(std::net::Shutdown::Write)
            .expect("half-close");
        drop(client);

        let s = server(RunMode::Shadow, &[]);
        let server = Arc::new(Mutex::new(s));
        let stop = AtomicBool::new(false);
        handle_connection(Arc::clone(&server), server_stream, &stop, Some(0), None);

        let lines = lock_server(&server).journal.lines();
        assert!(
            lines.iter().any(|line| line.contains("client went away")),
            "the benign event is missing: {lines:?}"
        );
        for line in &lines {
            assert!(
                !line.contains("error") && !line.contains("panic") && !line.contains("failed"),
                "a benign disconnect must not look like a daemon error: {line}"
            );
        }
    }

    #[test]
    fn serve_returns_promptly_when_stop_is_already_set() {
        // §7.1 #23②: the accept loop must honour `stop` without waiting for a connection
        // (the old `listener.incoming()` blocked forever).
        let dir = std::env::temp_dir().join(format!("sv-hw-serve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmpdir");
        let path = dir.join("s.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind");
        let s = server(RunMode::Shadow, &[]);
        let stop = Arc::new(AtomicBool::new(true));
        s.serve(&listener, &stop).expect("serve should stop");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snapshot_returns_the_status_and_the_state_from_one_read() {
        let mut s = server(
            RunMode::Shadow,
            &[
                "0xc16", "0xbf5", "0xFFFF", "0x0aab", "0x1088", "0x1", "0x1", "0xa", "0x0", "0x1",
                "0x0",
            ],
        );
        let reply = s.handle_line(r#"{"command":"snapshot"}"#);
        let value: serde_json::Value = serde_json::from_str(&reply).expect("valid json");
        assert_eq!(value["reply"], "snapshot");
        assert_eq!(value["status"]["reply"], "status");
        assert_eq!(value["status"]["mode"], "shadow");
        assert_eq!(value["state"]["temperatures_c"]["memory"], 36.25);
        assert_eq!(value["state"]["aml"]["PEN1"], "0xa");
        assert_eq!(s.acpi.calls.len(), 11, "one state read, no second request");
    }

    #[test]
    fn state_over_the_wire_is_the_typed_telemetry() {
        let mut s = server(
            RunMode::Shadow,
            &[
                "0xc16", "0xbf5", "0xFFFF", "0x0aab", "0x1088", "0x1", "0x1", "0xa", "0x0", "0x1",
                "0x0",
            ],
        );
        let reply = s.handle_line(r#"{"command":"state"}"#);
        let value: serde_json::Value = serde_json::from_str(&reply).expect("valid json");
        assert_eq!(value["reply"], "state");
        assert_eq!(value["state"]["temperatures_c"]["memory"], 36.25);
        assert_eq!(
            value["state"]["temperatures_c"]["skin2"],
            serde_json::Value::Null
        );
        assert_eq!(value["state"]["aml"]["PEN1"], "0xa");
        assert_eq!(value["state"]["platform"]["PWRS"], "0x1");
        assert_eq!(s.acpi.calls.len(), 11, "reads really ran");
    }

    #[test]
    fn an_out_of_range_limit_is_refused_with_the_deployed_wording() {
        let mut s = server(RunMode::Shadow, &[]);
        let reply = s.handle_line(r#"{"command":"set-power-limits","pl1":2,"pl2":2}"#);
        let value: serde_json::Value = serde_json::from_str(&reply).expect("valid json");
        assert_eq!(value["reply"], "refused");
        assert_eq!(
            value["note"],
            "pl1=2 W is outside the safe envelope [3, 20] W; refused"
        );
        assert!(s.acpi.calls.is_empty());
        assert!(
            !s.journal.lines().iter().any(|l| l.contains("planned")),
            "a refusal has no actions to plan: {:?}",
            s.journal.lines()
        );
    }

    /// TASKS S10 (round 26): `PinDurableCurve` writes `SEFM(0)` only and does not release
    /// `_FSL`. With an override held, claiming `auto:cool` was telemetry that lies.
    #[test]
    fn pinning_keeps_an_override_claim() {
        let fan_of = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["fan"].as_str().unwrap_or_default().to_owned()
        };
        let mut s = server(RunMode::Live, &[]);
        s.handle_line(r#"{"command":"set-fan-speed","value":50}"#);
        assert_eq!(fan_of(&mut s), "override:50");
        s.handle_line(r#"{"command":"pin-durable-curve"}"#);
        assert_eq!(
            fan_of(&mut s),
            "override:50",
            "the fan is still ours; the pin only wrote SEFM"
        );

        // Without an override the pin still claims cool (REFRM derives 0x79=0x00).
        let mut t = server(RunMode::Live, &[]);
        t.handle_line(r#"{"command":"pin-durable-curve"}"#);
        assert_eq!(fan_of(&mut t), "auto:cool");
    }

    /// TASKS S2 (F3): `limits: null` used to mean both "no custom cap" and "I was restarted
    /// and have not written one yet". `limits_known` separates them; only a CONFIRMED write
    /// (or clear) may say `true`, and a partial write must go back to "unknown".
    #[test]
    fn limits_known_tracks_confirmed_writes_not_absence_of_a_cap() {
        let known = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            (
                v["limits"].is_null(),
                v["limits_known"].as_bool().unwrap_or(false),
            )
        };
        // A fresh process knows nothing, even though the EC may still hold a cap.
        let mut s = server(RunMode::Live, &[]);
        assert_eq!(known(&mut s), (true, false));
        // A successful write is a confirmed answer.
        let reply = s.handle_line(r#"{"command":"set-power-limits","pl1":10,"pl2":10}"#);
        assert!(reply.contains("\"reply\":\"ack\""), "{reply}");
        assert_eq!(known(&mut s), (false, true));
        // A successful clear is a confirmed answer too: the firmware's table governs.
        let reply = s.handle_line(r#"{"command":"clear-power-limits"}"#);
        assert!(reply.contains("\"reply\":\"ack\""), "{reply}");
        assert_eq!(known(&mut s), (true, true));
        // Partial: the EC is in a state we cannot name, so `None` must not read as "no cap".
        // TASKS r122 T211: a `set-power-limits` now READS `EPLE` before planning, so fail the
        // first WRITE (the call after that read), not the read itself.
        s.acpi.fail_at = Some(s.acpi.calls.len() + 1);
        let reply = s.handle_line(r#"{"command":"set-power-limits","pl1":12,"pl2":12}"#);
        assert!(reply.contains("\"reply\":\"refused\""), "{reply}");
        assert_eq!(known(&mut s), (true, false));
        // Shadow never wrote, so it never knows.
        let mut t = server(RunMode::Shadow, &[]);
        t.acpi.fail_at = None;
        assert_eq!(known(&mut t), (true, false));
        // A restarted process starts over: unknown, not "firmware default".
        let mut u = server(RunMode::Live, &[]);
        assert_eq!(known(&mut u), (true, false));
    }

    /// TASKS S10 (round 26) + S8 (round 27): a partial PL write must not report the old cap,
    /// but it does NOT write the fan, so the override claim must survive.
    #[test]
    fn a_partial_pl_write_keeps_the_fan_claim_and_drops_the_old_cap() {
        let mut s = server(RunMode::Live, &[]);
        s.handle_line(r#"{"command":"set-fan-speed","value":60}"#);
        s.acpi.fail_at = Some(2); // the first fan write is call 0; PL writes are calls 1,2
        let reply = s.handle_line(r#"{"command":"set-power-limits","pl1":10,"pl2":10}"#);
        assert!(reply.contains("\"reply\":\"refused\""), "{reply}");
        let status = s.handle_line(r#"{"command":"status"}"#);
        assert!(
            status.contains(r#""fan":"override:60""#),
            "a PL-only partial write must not invalidate the fan claim: {status}"
        );
        assert!(
            status.contains(r#""limits":null"#),
            "the old cap must not be reported after a partial write: {status}"
        );
    }

    /// TASKS S8 (round 27): a partial pin (SEFM failed) leaves `_FSL` exactly as it was, so
    /// the override claim must stay; only a fan/curve write may turn it into `auto`.
    #[test]
    fn a_partial_pin_keeps_the_override_claim() {
        let mut s = server(RunMode::Live, &[]);
        s.handle_line(r#"{"command":"set-fan-speed","value":60}"#);
        s.acpi.fail_at = Some(1); // the pin's SEFM write
        let reply = s.handle_line(r#"{"command":"pin-durable-curve"}"#);
        assert!(reply.contains("\"reply\":\"refused\""), "{reply}");
        let status = s.handle_line(r#"{"command":"status"}"#);
        assert!(
            status.contains(r#""fan":"override:60""#),
            "the fan is still ours after a failed SEFM write: {status}"
        );
    }

    /// TASKS S9 (round 26) / TASKS r66 T72: the single-ACCESSOR lock is exclusive across
    /// modes -- a shadow `sv-hw` hits the same lock a live one holds (any socket path) -- and
    /// dropping the first releases it, so a restart (or a shadow after the live one stops)
    /// can take it again.
    #[test]
    fn a_second_accessor_live_or_shadow_is_refused_until_the_first_exits() {
        let dir = std::env::temp_dir().join(format!("sv-accessor-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmpdir");
        let path = dir.join("executor.lock");
        let first = acquire_accessor_lock(&path).expect("the first executor takes it");
        let err = acquire_accessor_lock(&path).expect_err("a second accessor must be refused");
        assert!(err.contains("accessor conflict"), "{err}");
        drop(first);
        assert!(
            acquire_accessor_lock(&path).is_ok(),
            "dropping the lock must release it (a stale lock does not block)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round 31 S8: the EC-write gate. Reads are open to every connected client; writes only
    /// to root and the governor's service account, and a refusal happens before the plan/run
    /// (zero ACPI actions, claim/limits untouched).
    #[test]
    fn only_root_and_the_governor_may_write() {
        // Round 31.1: inject a fixed governor uid so the test does not need an `sv` user.
        let governor = Some(970);
        let writes = [
            r#"{"command":"set-fan-profile","name":"cool"}"#,
            r#"{"command":"release-fan-speed"}"#,
            r#"{"command":"set-fan-speed","value":40}"#,
            r#"{"command":"apply-system-power-profile","spp":"balanced"}"#,
            r#"{"command":"reset"}"#,
            r#"{"command":"resume"}"#,
            r#"{"command":"set-power-limits","pl1":6,"pl2":6}"#,
            r#"{"command":"clear-power-limits","curve":"cool"}"#,
            r#"{"command":"pin-durable-curve"}"#,
        ];
        let reads = [
            r#"{"command":"status"}"#,
            r#"{"command":"power-modes"}"#,
            r#"{"command":"fan-profiles"}"#,
            r#"{"command":"state"}"#,
            r#"{"command":"snapshot"}"#,
            r#"{"command":"state-telemetry"}"#,
            r#"{"command":"snapshot-lean"}"#,
        ];
        for uid in [Some(0), Some(970), Some(1000), None] {
            let allowed = uid == Some(0) || uid == Some(970);
            for line in writes {
                let mut s = server(RunMode::Live, &[]);
                let reply = s.handle_line_with_peer(line, uid, governor);
                if allowed {
                    assert!(
                        !reply.contains("requires root or the sv service account"),
                        "{line} uid {uid:?} must be allowed: {reply}"
                    );
                } else {
                    assert!(
                        reply.contains("requires root or the sv service account"),
                        "{line} uid {uid:?} must be refused: {reply}"
                    );
                    assert_eq!(
                        s.acpi.calls.len(),
                        0,
                        "a refused write must not touch the EC ({line}, uid {uid:?})"
                    );
                    let status = s.handle_line_with_peer(r#"{"command":"status"}"#, uid, governor);
                    let value: serde_json::Value = serde_json::from_str(&status).unwrap();
                    assert_eq!(value["fan"], "auto", "claim untouched: {line}");
                    assert!(value["limits"].is_null(), "limits untouched: {line}");
                }
            }
        }
        // `(970, None)` is denied: no resolved service account means root only.
        let mut no_user = server(RunMode::Live, &[]);
        let reply = no_user.handle_line_with_peer(
            r#"{"command":"set-fan-profile","name":"cool"}"#,
            Some(970),
            None,
        );
        assert!(
            reply.contains("requires root or the sv service account"),
            "an unresolved governor uid must fail closed: {reply}"
        );
        assert_eq!(no_user.acpi.calls.len(), 0);
        // The five documented combinations, directly.
        assert!(may_write(Some(0), None));
        assert!(may_write(Some(970), Some(970)));
        assert!(!may_write(Some(1000), Some(970)));
        assert!(!may_write(None, Some(970)));
        assert!(!may_write(Some(970), None));

        for uid in [Some(1000), None] {
            for line in reads {
                let mut s = server(RunMode::Live, &[]);
                let reply = s.handle_line_with_peer(line, uid, governor);
                assert!(
                    !reply.contains("requires root or the sv service account"),
                    "{line} must be readable by uid {uid:?}: {reply}"
                );
            }
        }
    }

    /// TASKS S9: the connection cap admits exactly MAX_CONNECTIONS, refuses the next one, and
    /// frees a slot when a worker exits.
    #[test]
    fn the_connection_cap_admits_frees_and_refuses() {
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut guards = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            assert!(try_admit(&live));
            guards.push(ConnGuard::ordinary(Arc::clone(&live)));
        }
        assert!(!try_admit(&live), "one past the cap must be refused");
        assert_eq!(
            live.load(std::sync::atomic::Ordering::SeqCst),
            MAX_CONNECTIONS,
            "a refusal must not leak a slot"
        );
        guards.pop();
        assert!(try_admit(&live), "an exited worker frees its slot");
    }

    /// TASKS S6 (round 27): the governor is admitted even with every ordinary slot taken,
    /// so a connection flood cannot starve its `snapshot`.
    #[test]
    fn the_governor_keeps_a_reserved_slot() {
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let governor_live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut guards = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            assert!(try_admit(&live));
            guards.push(ConnGuard::ordinary(Arc::clone(&live)));
        }
        assert!(!try_admit(&live), "ordinary clients are at the cap");
        assert!(
            try_admit_priority(&live, &governor_live, true),
            "the governor must still be admitted"
        );
        guards.clear();
    }

    /// TASKS S7 (round 28): the governor's reserved slots are bounded too. Past the cap the
    /// priority path is refused like any other client, and a refusal leaks no slot.
    #[test]
    fn the_governor_slots_are_bounded() {
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let governor_live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut guards = Vec::new();
        for _ in 0..MAX_GOVERNOR_CONNECTIONS {
            assert!(try_admit_priority(&live, &governor_live, true));
            guards.push(ConnGuard::governor(
                Arc::clone(&live),
                Arc::clone(&governor_live),
            ));
        }
        assert!(
            !try_admit_priority(&live, &governor_live, true),
            "one past the governor cap must be refused"
        );
        assert_eq!(
            governor_live.load(std::sync::atomic::Ordering::SeqCst),
            MAX_GOVERNOR_CONNECTIONS,
            "a refusal must not leak a governor slot"
        );
        // The ordinary cap still admits clients alongside the governor's reserved slots.
        assert!(try_admit(&live), "ordinary clients keep their own cap");
        guards.pop();
        assert!(
            try_admit_priority(&live, &governor_live, true),
            "an exited governor worker frees its slot"
        );
        guards.push(ConnGuard::governor(
            Arc::clone(&live),
            Arc::clone(&governor_live),
        ));
        guards.clear();
        assert_eq!(
            governor_live.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "dropping the guards releases every governor slot"
        );
    }

    /// TASKS S12 (round 26) + E3 (round 29): the governor's lean read and the tray/soak lean
    /// snapshot both perform 7 ACPI actions; the full `snapshot` stays at 11.
    #[test]
    fn state_telemetry_reads_seven_registers() {
        let mut s = server(RunMode::Live, &[]);
        s.handle_line(r#"{"command":"state-telemetry"}"#);
        assert_eq!(
            s.acpi.calls.len(),
            7,
            "lean read must be 7 actions: {:?}",
            s.acpi.calls
        );
        let mut lean = server(RunMode::Live, &[]);
        lean.handle_line(r#"{"command":"snapshot-lean"}"#);
        assert_eq!(
            lean.acpi.calls.len(),
            7,
            "the tray/soak lean snapshot must be 7 actions: {:?}",
            lean.acpi.calls
        );
        let mut full = server(RunMode::Live, &[]);
        full.handle_line(r#"{"command":"state"}"#);
        assert_eq!(full.acpi.calls.len(), 11, "the full read stays 11");
        let mut snap = server(RunMode::Live, &[]);
        snap.handle_line(r#"{"command":"snapshot"}"#);
        assert_eq!(snap.acpi.calls.len(), 11, "the full snapshot stays 11");
    }

    /// TASKS r125 T217: the FIRST status after a restart must reflect the EC, not "nothing
    /// decided". `EPLE=0` is the 0xFF policy; `EPLE=1` says the EC is out (the cap is still
    /// unknown), and shadow must not read at all.
    #[test]
    fn startup_primes_the_pl_regime_from_the_ec() {
        let mode = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            (
                v["pl_mode"].as_str().map(str::to_owned),
                v["limits_known"].as_bool().unwrap_or(true),
            )
        };

        let mut s = server(RunMode::Live, &["0x0"]);
        s.prime_from_ec();
        assert_eq!(mode(&mut s), (Some("vendor".to_owned()), false));
        assert!(
            s.acpi.calls.iter().any(|call| call.contains(".EPLE")),
            "the prime reads the EC: {:?}",
            s.acpi.calls
        );

        let mut s = server(RunMode::Live, &["0x1"]);
        s.prime_from_ec();
        assert_eq!(
            mode(&mut s),
            (None, false),
            "out of 0xFF says nothing about which cap holds"
        );

        let mut s = server(RunMode::Shadow, &[]);
        s.prime_from_ec();
        assert!(
            s.acpi.calls.is_empty(),
            "shadow must not touch the transport"
        );
        assert_eq!(mode(&mut s), (None, false));
    }

    /// TASKS r124 T215: `pl --reset` after a bare `sv-hw` restart used the executor's DEFAULT
    /// profile (`Balanced`), silently dropping a working 0xFF to 17/20. The EC decides now.
    #[test]
    fn a_reset_after_a_restart_follows_the_ec_profile() {
        // (1) EPLE=0x0: the EC is in 0xFF -> re-apply Performance (SEPL 0x00), no cap writes.
        let mut s = server(RunMode::Live, &["0x0"]);
        assert_eq!(s.pl_mode, None, "a real restart starts with no regime");
        assert_eq!(
            s.handle_line(r#"{"command":"reset"}"#),
            r#"{"reply":"ack"}"#
        );
        assert!(
            s.acpi.calls.iter().any(|call| call.contains(".EPLE")),
            "the reset must read the EC: {:?}",
            s.acpi.calls
        );
        assert!(
            s.acpi.calls.iter().any(|call| call.contains("SEPL 0x00")),
            "0xFF is the performance policy: {:?}",
            s.acpi.calls
        );
        assert!(
            !s.acpi.calls.iter().any(|call| call.contains("SEPL 0x01")),
            "the executor default (Balanced/eco) must not be applied: {:?}",
            s.acpi.calls
        );
        assert!(
            !s.acpi
                .calls
                .iter()
                .any(|call| call.contains("EC88 0xB5 0xCA")),
            "0xFF takes no custom cap: {:?}",
            s.acpi.calls
        );
        let mode = |s: &mut Server<MockAcpi, VecJournal>| {
            let reply = s.handle_line(r#"{"command":"status"}"#);
            let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
            v["pl_mode"].as_str().map(str::to_owned)
        };
        assert_eq!(
            mode(&mut s).as_deref(),
            Some("vendor"),
            "the reset restored the 0xFF policy and must SAY so"
        );

        // (2) EPLE=0x1: already out of 0xFF -> the eco profile (no 0xFF jump).
        let mut s = server(RunMode::Live, &["0x1"]);
        s.handle_line(r#"{"command":"reset"}"#);
        assert!(
            s.acpi.calls.iter().any(|call| call.contains("SEPL 0x01")),
            "{:?}",
            s.acpi.calls
        );
        assert!(
            !s.acpi.calls.iter().any(|call| call.contains("SEPL 0x00")),
            "{:?}",
            s.acpi.calls
        );
        assert_eq!(
            mode(&mut s).as_deref(),
            Some("none"),
            "the eco profile governs"
        );

        // (3) The EPLE read FAILS and nothing is remembered: only the curve (a guessed
        //     profile is what could drop a working 0xFF).
        let mut s = server(RunMode::Live, &[]);
        s.acpi.fail_at = Some(0);
        s.handle_line(r#"{"command":"reset"}"#);
        assert!(
            s.acpi
                .calls
                .iter()
                .any(|call| call.contains("EC88 0xB5 0x79")),
            "the curve is still re-asserted: {:?}",
            s.acpi.calls
        );
        assert!(
            !s.acpi.calls.iter().any(|call| call.contains("SEFM")),
            "no guessed profile: {:?}",
            s.acpi.calls
        );
        assert!(
            !s.acpi.calls.iter().any(|call| call.contains("SEPL")),
            "no guessed profile: {:?}",
            s.acpi.calls
        );

        // (4) `Resume` shares the same arm.
        let mut s = server(RunMode::Live, &["0x0"]);
        s.handle_line(r#"{"command":"resume"}"#);
        assert!(
            s.acpi.calls.iter().any(|call| call.contains("SEPL 0x00")),
            "{:?}",
            s.acpi.calls
        );
    }

    /// TASKS r122 T211: after a bare `systemctl restart sv-hw` the executor's `pl_mode` is
    /// EMPTY while the EC may still be at `SEPL(0)`. The cap sequence must follow the EC's
    /// `EPLE`, not the executor's memory: otherwise the cap lands in 0xFF, the EC ignores the
    /// envelope semantics and the user's cap stays forever (measured 15 W with EPLE=0).
    #[test]
    fn a_cap_after_a_restart_follows_eple_not_the_empty_pl_mode() {
        // EPLE reads 0x0: still inside the firmware 0xFF policy.
        let mut s = server(RunMode::Live, &["0x0"]);
        assert_eq!(s.pl_mode, None, "a real restart starts with no regime");
        let reply = s.handle_line(r#"{"command":"set-power-limits","pl1":15,"pl2":15}"#);
        assert_eq!(reply, r#"{"reply":"ack"}"#);
        assert!(
            s.acpi.calls.iter().any(|call| call.contains(".EPLE")),
            "the decision must read the EC's EPLE: {:?}",
            s.acpi.calls
        );
        assert!(
            s.acpi.calls.iter().any(|call| call.contains("SEFM 0x00")),
            "a cap from 0xFF must leave it first: {:?}",
            s.acpi.calls
        );
        assert!(
            s.acpi.calls.iter().any(|call| call.contains("SEPL 0x01")),
            "{:?}",
            s.acpi.calls
        );
        assert!(
            !s.acpi.calls.iter().any(|call| call.contains("_FSL")),
            "a `pl` write must not release a manual fan: {:?}",
            s.acpi.calls
        );
        assert_eq!(s.pl_mode, Some("envelope"), "the EC is out of 0xFF now");

        // EPLE reads 0x1: already in the envelope, only the two PL registers are written.
        let mut s = server(RunMode::Live, &["0x1"]);
        s.handle_line(r#"{"command":"set-power-limits","pl1":15,"pl2":15}"#);
        assert!(
            !s.acpi.calls.iter().any(|call| call.contains("SEFM")),
            "{:?}",
            s.acpi.calls
        );
        assert!(
            !s.acpi.calls.iter().any(|call| call.contains("SEPL")),
            "{:?}",
            s.acpi.calls
        );
        assert_eq!(
            s.acpi
                .calls
                .iter()
                .filter(|call| call.contains("EC88 0xB5 0xCA"))
                .count(),
            1,
            "{:?}",
            s.acpi.calls
        );
    }
}
