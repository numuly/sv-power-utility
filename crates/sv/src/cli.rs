//! The command table behind `sv --help` and the CLI argument parser.
//!
//! One table drives **both** dispatch and help: a command cannot exist in the binary
//! without appearing in the help, and the help cannot advertise a command that the
//! dispatcher does not handle. The old help was a hand-written string next to a hand-written
//! `match`; it had already drifted (`ctl`, `reset` and `resume` were runnable but undocumented),
//! which is exactly what this module makes impossible.
//!
//! Exit codes are a contract for scripts and agents (`main` maps [`CliError`]):
//!
//! | code | meaning |
//! |------|---------|
//! | 0 | success |
//! | 1 | runtime failure (I/O, systemd, write refused by the OS) |
//! | 2 | usage: unknown command, bad argument, invalid value |
//! | 3 | the executor gave no usable answer (not running, wrong socket) |
//! | 4 | the executor refused the request on policy grounds |
//!
//! `Refused` is deliberately distinct from unreachable: one means "I understood you and
//! said no", the other means "nobody answered". A script that cannot tell them apart will
//! retry the wrong one.

use crate::config::{ControlMode, GovernorConfig};
pub use sv_client::policy::write_policy_file;
use sv_core::{
    ControlRead, Curve, FanGateRead, FanSourceRead, Intent, PolicySource, PowerLimits, TierRead,
    TurboGuard, classify_control, classify_tier,
};
use sv_ipc::EcState;
use sv_ipc::typed::{FanSpeed, Reply, Request};

/// Success.
pub const EXIT_OK: u8 = 0;
/// Runtime failure: I/O, systemd, or a file the CLI could not write.
pub const EXIT_ERROR: u8 = 1;
/// The invocation itself was wrong.
pub const EXIT_USAGE: u8 = 2;
/// No usable answer from the executor (not running, stale socket, undecodable reply).
pub const EXIT_UNREACHABLE: u8 = 3;
/// The executor understood the request and refused it.
pub const EXIT_REFUSED: u8 = 4;

/// A CLI failure that knows which exit code it deserves.
#[derive(Debug)]
pub struct CliError {
    code: u8,
    message: String,
    /// TASKS r141 S10: the command already wrote its own answer to stdout/stderr, so `main`
    /// must not add a second (JSON) envelope. `sensors` owns its degraded object now.
    reported: bool,
}

impl CliError {
    /// A usage error: the caller can fix it by typing something else.
    #[must_use]
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_USAGE,
            message: message.into(),
            reported: false,
        }
    }

    /// A runtime failure (I/O, systemd, a refused file write).
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_ERROR,
            message: message.into(),
            reported: false,
        }
    }

    /// The executor did not answer.
    ///
    /// TASKS r130 T225: when there is no acpi_call mailbox at all, the nine EC commands share
    /// this exit, so the hint is appended ONCE here instead of in every command. A mailbox
    /// that exists (the `Broken` case) keeps the old message: the executor should be there.
    #[must_use]
    pub fn unreachable(message: impl Into<String>) -> Self {
        let mut message = message.into();
        if !sv_client::acpi::writer_present() {
            message.push_str(&format!(
                " (acpi_call not found: {} is missing; fan and power are the firmware's — \
                 see sv doctor)",
                sv_client::acpi::call_path().display()
            ));
        }
        Self {
            code: EXIT_UNREACHABLE,
            message,
            reported: false,
        }
    }

    /// The executor answered `Refused`.
    #[must_use]
    pub fn refused(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_REFUSED,
            message: message.into(),
            reported: false,
        }
    }

    /// TASKS r141 S10: mark a failure whose output the command already printed. `main` still
    /// exits with `code()`, but adds no envelope of its own.
    #[must_use]
    pub fn reported(mut self) -> Self {
        self.reported = true;
        self
    }

    /// Whether the command already printed its failure answer.
    #[must_use]
    pub const fn is_reported(&self) -> bool {
        self.reported
    }

    /// The process exit code this failure maps to.
    #[must_use]
    pub const fn code(&self) -> u8 {
        self.code
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// Anything else that went wrong is a plain runtime failure (code 1), never a usage error:
/// a broken pipe must not look like a typo.
impl From<anyhow::Error> for CliError {
    fn from(err: anyhow::Error) -> Self {
        Self::error(format!("{err:#}"))
    }
}

impl From<std::io::Error> for CliError {
    fn from(err: std::io::Error) -> Self {
        Self::error(err.to_string())
    }
}

impl From<serde_json::Error> for CliError {
    fn from(err: serde_json::Error) -> Self {
        Self::error(err.to_string())
    }
}

/// The help sections. They mirror what an operator is trying to do, not the crate layout:
/// look at the machine, write one executor knob, run the governor, manage systemd.
///
/// `sv doctor` (the end-to-end self-check) lives in [`Group::Telemetry`], next to `status`
/// and `sensors`: it is the same question ("what is true right now?") with a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Telemetry,
    Control,
    Debug,
    Governor,
    Service,
    Meta,
}

impl Group {
    /// Every group, in display order. The help iterates this, so a command in a new group
    /// cannot be forgotten by the renderer.
    pub const ALL: &'static [Group] = &[
        Group::Telemetry,
        Group::Control,
        Group::Debug,
        Group::Governor,
        Group::Service,
        Group::Meta,
    ];

    fn title(self) -> &'static str {
        match self {
            Group::Telemetry => "TELEMETRY",
            Group::Control => "CONTROL",
            Group::Debug => "DEBUG",
            Group::Governor => "GOVERNOR",
            Group::Service => "SERVICE",
            Group::Meta => "META",
        }
    }
}

/// What the dispatcher does for a [`Command`].
///
/// The variants are exhaustive: `main` matches on them, so adding one here forces a handler.
#[derive(Debug)]
pub enum Action {
    /// Run the governor in the foreground.
    Daemon,
    /// Send one typed request to the executor.
    Request(fn(&[String]) -> Result<Request, CliError>),
    /// `overview`: the tray's one-line status plus the four detail rows, from one read.
    Overview,
    /// `status`: the executor's view, rendered for people (two round trips).
    Status,
    /// `pl`: no argument reads the limits in force; otherwise a request.
    Pl,
    /// `fan-profile`: no argument shows the executor's claim; `list` lists; otherwise set.
    FanProfile,
    /// Read-only EC telemetry, printed as the bare `EcState` (not a reply envelope).
    Sensors,
    /// The sentinel's minimal liveness probe: default one `status` (no EC read), no policy,
    /// no output; `--ec` keeps the lean snapshot for manual diagnosis.
    Probe,
    /// `sv doctor`: read-only consistency checks, one line each.
    Doctor,
    /// `sv policy`: the one read-only view of the policy files (TASKS C1).
    Policy,
    /// Read or write the user tier (policy intent, not a hardware write).
    Intent,
    /// Read or write the user tier -- the primary name (TASKS r44 T20).
    Tier,
    /// Read or write the "firmware controls it" switch -- the primary name (TASKS r44 T20).
    Firmware,
    /// Read or write the control mode (policy intent, not a hardware write).
    Mode,
    /// TASKS r98 T135: read or write the turbo override (`auto|on|off`).
    Turbo,
    /// Stop the governor and the executor for this boot.
    Stop,
    /// Start them again.
    Start,
    /// Enable, disable or report the boot-time autostart set.
    Autostart,
    /// `sv restore`: hand every knob back to the firmware (idempotent).
    Restore,
    /// `sv config [--json]`: the effective configuration, read-only (TASKS r89 T112).
    Config,
    /// `sv completions <bash|zsh|fish>`: a completion script on stdout (TASKS r89 T112).
    Completions,
    /// `sv preset quiet|cool|max`: one tier + one fan curve, in that order (TASKS r89 T113).
    Preset,
    /// `sv help [command]`.
    Help,
}

/// One row of the command table. `args` is appended to the name in help; keep it short.
#[derive(Debug)]
pub struct Command {
    pub name: &'static str,
    pub args: &'static str,
    pub summary: &'static str,
    /// Extra prose for `sv help <command>`; empty when the summary says it all.
    pub notes: &'static str,
    pub action: Action,
    pub group: Group,
    /// Aliases and internal verbs stay runnable but out of the main listing.
    pub hidden: bool,
}

/// The single source of truth for the CLI surface.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "overview",
        args: "[--follow [--interval N]]",
        summary: "one glance: the tray's status line and the readings",
        notes: "The SAME words and layout as the tray, from the same presenter: the status \
                sentence, then the four readings (power, CPU, body/skin temperature, fan). \
                This is the \
                non-interactive form; a bare \
                `sv` in a terminal prints this plus the menu. `--json` prints exactly \
                {\"line\":..., \"details\":[...]} -- the tier and control are not duplicated, \
                read them from `sv policy --json`. The executor view is \
                `sv status`. When the executor is unreachable the block still prints (the \
                main line says so) and the exit code is 3. The interactive page is line \
                input only: no TUI, no raw mode, arrow keys do not work. `--follow` \
                re-reads every N seconds (default 5, 1-3600): on a terminal it redraws in \
                place, in a pipe it appends whole blocks with no escape codes, and Ctrl-C \
                ends it. `--follow` cannot be combined with `--json`.",
        action: Action::Overview,
        group: Group::Telemetry,
        hidden: false,
    },
    Command {
        name: "status",
        args: "",
        summary: "show the executor's status (control, fan, limits, power, CPU)",
        notes: "This is the executor's view, rendered for people: control mode (`system|sv`, \
                the same axis as `sv firmware`), executor mode, the fan claim, PL, power, PPD, tier \
                and the skin/VR/memory/charger temperatures. `--json` prints the complete reply \
                envelope plus additive read-only fields: `control`, `control_source`, \
                `control_error`, `intent`, `intent_source`, `intent_error`, `fan_source`, \
                `fan_source_error` (wire protocol unchanged). A missing policy file is the \
                normal default (`control system` / `tier auto`; an unreadable intent file \
                falls back to `balanced`); an empty/unreadable/bad file is `unknown` \
                (`control`/`intent` are `null` in JSON, source `invalid`). \
                `tier` is the effective tier; `(user intent: <tier>)` is added only when the \
                policy file differs (on battery it folds to power-saver). The temperature line \
                needs the executor's `state` answer; when it does not come, that one line says \
                `unavailable` and the rest still prints. `cpu` is the CPU package temperature \
                (`coretemp` + `TCPU`, whole °C, local `(sysfs)` read; `cpu_c` in JSON, `null` \
                when unreadable). `sv sensors` is the raw EC telemetry \
                view, not this summary. `power unavailable` right after a governor restart is \
                normal: the RAPL rate needs two samples >= 0.5 s apart, and the \
                governor never repeats a stale value.",
        action: Action::Status,
        group: Group::Telemetry,
        hidden: false,
    },
    Command {
        name: "sensors",
        args: "",
        summary: "read-only EC telemetry (temperatures + AML state)",
        notes: "Reads EC50 temperature registers and the AML state variables through the \
                executor. `null` means the register reported invalid; it is never a guess. \
                The output is already JSON. When the executor cannot answer it prints a \
                degraded JSON object (local CPU temperature + the reason) and still exits 3.",
        action: Action::Sensors,
        group: Group::Telemetry,
        hidden: false,
    },
    Command {
        name: "doctor",
        args: "",
        summary: "check the stack end to end (read-only)",
        notes: "One line per check: executor, single EC writer, units, socket \
                permissions, heartbeat age, policy files, the OS lever, executor privileges, \
                the deployed hashes, version drift and configuration. By default only the \
                problems (warn/fail) are printed, plus the summary; `--all` lists every \
                check, and `--json` always carries all of them. Exit code 1 when any check \
                fails; warnings do not change it. The `deploy` check compares the installed \
                binaries with the manifest written by the installer. A development deploy \
                (`deploy.sh`) is judged against the checkout's target/release; a package \
                install is judged against its own packaged manifest, and the checkout is not \
                compared. Set SV_BUILD_DIR=<checkout> to point at a different build tree. It \
                sends no write request, starts or stops nothing, and needs no root.",
        action: Action::Doctor,
        group: Group::Telemetry,
        hidden: false,
    },
    Command {
        name: "policy",
        args: "[--json | --kv]",
        summary: "print the policy files as one snapshot (read-only)",
        notes: "THE single source for the mode, tier, manual marker, fan source and AC \
                state. Reads the files, needs no root, connects to nothing and writes no EC \
                register. `--json` prints the complete snapshot; `--kv` prints one \
                `key=value` per line for shell scripts (`while IFS='=' read -r k v`, no \
                `eval`). Exit code 0 even when a file is missing or invalid: that is data \
                (`*_source=missing|invalid`, `*_error`), not a command failure. The values \
                are the EFFECTIVE ones (invalid mode -> system, invalid tier -> balanced), \
                so no consumer decides a fallback of its own. `no_turbo`/`epp` are the OS \
                lever this snapshot implies; `heartbeat_stale`/`grace` are the sentinel's \
                windows.",
        action: Action::Policy,
        group: Group::Telemetry,
        hidden: false,
    },
    Command {
        name: "pl",
        args: "[<pl1> [pl2] | --reset | --clear]",
        summary: "read/set/re-apply/clear the power limits (write: root)",
        notes: "With no argument it prints the limits in force (read-only): `<pl1>/<pl2> W` \
                or `firmware default`. `<pl1>` alone sets both limits to that value; \
                `pl <pl1> <pl2>` sets them separately -- PL1 is the sustained limit (0xCA), \
                PL2 the short-term one (0xCB), both 3-20 W. On AC the governor applies \
                the tier's envelope, so what `sv status` reports can be set back by hand. `--reset` re-applies the system power profile, so the firmware \
                re-derives its own limits -- it does NOT drop a custom cap (a re-assert \
                follows the derive). `--clear` is the undo: it hands `0xCA/0xCB` back to \
                the firmware and leaves the loop running. BOTH hand-backs release the fan \
                (`_FSL=0`, the curve is re-asserted): a manual `fan-speed` marker is cleared \
                with them, and the continuous loop re-acquires the fan on its next tick. \
                With no argument it is read-only; every writing form (`<pl1>`, `--reset`, \
                `--clear`) needs root or the `sv` service account (the socket's write gate). \
                With `pl_per_tier` enabled (the production default) the governor re-asserts \
                its own envelope every step, so a manual cap is transient until the governor \
                stops. Inside the firmware's 0xFF policy the executor leaves 0xFF before it \
                writes the cap (a bare write is ignored there, so it used to look applied and \
                do nothing); after an executor restart that decision follows the EC's `EPLE`, \
                not the executor's memory. `--reset` follows the same truth: after a `sv-hw` \
                restart it re-applies the EC's profile (0xFF stays 0xFF) instead of the \
                executor's default `balanced`; when neither the EC nor the executor can say \
                which profile is in force it re-asserts the curve only, never a guess.",
        action: Action::Pl,
        group: Group::Control,
        hidden: false,
    },
    Command {
        name: "fan-profile",
        args: "[<quiet|cool> | list]",
        summary: "read the executor's fan claim, list the curves, or select one (selecting needs root)",
        notes: "With no argument it prints the executor's CLAIM: what the executor last \
                told the EC to do. EC 0x79 (the curve) is write-only, so this is NOT an EC \
                read-back and must never be presented as one. `list` prints the firmware \
                curves. `cool` is the fail-safe baseline; the governor re-asserts \
                its own curve every tick while it owns the fan. Selecting a curve is a WRITE: \
                it needs root or the `sv` service account (the no-argument read and `list` are \
                open to every connected client).",
        action: Action::FanProfile,
        group: Group::Control,
        hidden: false,
    },
    Command {
        name: "fan-speed",
        args: "<0-100>",
        summary: "override the fan speed; 0 releases (root)",
        notes: "A non-zero value makes the EC ignore the firmware curve until it is released. \
                This is a WRITE: it needs root or the `sv` service account.",
        action: Action::Request(fan_speed_request),
        group: Group::Control,
        hidden: false,
    },
    Command {
        name: "restore",
        args: "",
        summary: "hand every knob back to the firmware (fan, PL, curve, mode, tier, turbo)",
        notes: "A five-line dry-run plan (six actions: release the fan override, clear the \
                custom PL, select the cool curve, write mode=system, write tier=auto and write \
                turbo=auto; the fan and PL are one hand-back line). It \
                does NOT stop the services (use `sv off` for that) and does NOT change \
                autostart (use `sv autostart off`). To come back to the closed loop, run \
                `sv firmware off`. \
                Permissions differ: the EC half (fan/PL/curve) needs root or the `sv` service \
                account; the policy half (mode/tier/turbo) is a plain file write. A bare `auto` fan \
                claim or an unknown PL state is hand-backed anyway, not reported as \"already\".",
        action: Action::Restore,
        group: Group::Control,
        hidden: false,
    },
    Command {
        name: "tier",
        args: "[auto|power-saver|balanced|performance]",
        summary: "read or set the tier (the tray's radio)",
        notes: "The primary name for the user tier. With no argument it prints \
                what is recorded (a missing file is `auto`). `auto` lets the governor pick \
                between balanced and performance from the AC load. Writes the same intent \
                file (the old `sv intent`, same file); it never touches hardware. An empty/unreadable/bad \
                file prints `unknown` and exits 1; `--json` prints the value object, or \
                {\"ok\":false,\"error\":...} on a failure (the same shape every --json \
                failure uses).",
        action: Action::Tier,
        group: Group::Governor,
        hidden: false,
    },
    Command {
        name: "firmware",
        args: "[on|off|status]",
        summary: "hand the machine to the firmware (the tray's \"firmware control\" toggle)",
        notes: "`on` = the firmware controls it = `mode system` (the tray's 由固件管理); `off` = \
                the closed loop = `mode sv`; no argument or `status` reads it back as \
                `on`/`off`. The primary name for the mode file; \
                `sv mode system|sv` stays as a hidden alias. Writes only the policy file -- \
                it never sends the executor a command.",
        action: Action::Firmware,
        group: Group::Governor,
        hidden: false,
    },
    Command {
        name: "turbo",
        args: "[auto|on|off]",
        summary: "read or set turbo (on/off on tiers 2-4; auto only on the auto tier)",
        notes: "Writes the policy file /var/lib/sv/turbo; `sv-epp.path` applies it in about a \
                second, through the turbo guard (the timer backstop is 5 s). In mode=system \
                sv owns ONLY turbo: the firmware/PPD keep EPP/fan/PL, while `auto`/`on` allow \
                boost on AC and `off` pins no_turbo=1. In mode=sv the auto tier is managed by \
                sv (turbo=sv, the effective tier decides: off only for power-saver); tiers 2-4 \
                are a plain on/off choice -- `auto` is REFUSED there (exit 4) unless the turbo \
                file is invalid, in which case `auto` repairs it. Switching between the auto \
                tier and a manual tier writes the resulting on/off/auto once. On battery, \
                tiers 2-4 under sv may choose on/off (EPP stays power, the thermal guard still \
                applies); the auto tier and mode=system keep refusing. `on`/`off` are REFUSED \
                (exit 4) when the AC state is unknown, for an invalid/empty mode file and on \
                the sv auto tier. An invalid mode is \
                NOT firmware hand-back: turbo is FORCED OFF. The guard forces turbo off when \
                a hard line is crossed (skin 43 °C, VR 52 °C, die 85 °C), a sensor is \
                missing, the executor is unreachable, or the guard file is missing/stale/ \
                bad; it re-allows after 30 s below 40/48/78 °C. PPD/tuned writes of \
                no_turbo=0 are corrected within 5 s. A manual on/off is kept when you switch \
                to the sv auto tier, but ignored until 2-4. `--json` prints \
                {\"turbo\":\"auto|on|off\"}.",
        action: Action::Turbo,
        group: Group::Governor,
        hidden: false,
    },
    Command {
        name: "intent",
        args: "[auto|power-saver|balanced|performance]",
        summary: "old name for `tier` (still works)",
        notes: "Hidden compatibility alias of `sv tier`: same action layer, same \
                file, same exit codes. New scripts should use `sv tier`.",
        action: Action::Intent,
        group: Group::Governor,
        hidden: true,
    },
    Command {
        name: "mode",
        args: "[system|sv]",
        summary: "old name for `firmware` (still works)",
        notes: "Hidden compatibility alias of `sv firmware`: `system` = on, \
                `sv` = off; same action layer, same file, same exit codes. The tray calls this \
                switch \"由固件管理\".",
        action: Action::Mode,
        group: Group::Governor,
        hidden: true,
    },
    // The foreground daemon. `sv` with no command does the same; the explicit verb exists
    // because the unit file and the docs spell it out.
    Command {
        name: "daemon",
        args: "",
        summary: "run the governor in the foreground (systemd runs this)",
        notes: "",
        action: Action::Daemon,
        group: Group::Governor,
        hidden: true,
    },
    // TASKS r41 S6 / r42 S7: the sentinel's liveness probe. Hidden because it is an internal
    // verb, but runnable: default one `status` (no EC read, no policy read, no `busctl`, no
    // output); `--ec` = `SnapshotLean` (7 EC reads) for manual diagnosis.
    Command {
        name: "probe",
        args: "[--ec]",
        summary: "answer-only executor liveness probe (exit 0/3, no output)",
        notes: "Sends ONE `status` to the configured socket and exits 0 when the executor \
                answered with a status; exit 3 when it did not. It reads no policy file, \
                spawns no `busctl` and performs no EC read (the EC read path is \
                covered by the governor's telemetry every 5 s), so it is cheap enough for the \
                sentinel to run every 20 s under a 3 s timeout. `--ec` keeps the lean \
                snapshot (`SnapshotLean`, 7 EC reads) for manual end-to-end diagnosis. \
                Hidden: not a user verb.",
        action: Action::Probe,
        group: Group::Debug,
        hidden: true,
    },
    Command {
        name: "off",
        args: "",
        summary: "stop the governor and the executor for this boot (needs root)",
        notes: "Releases the fan and the custom PL, stops the sentinel first (it restarts a \
                dead executor), then the governor, the epp/soak timers AND their in-flight \
                oneshot services, then the executor. Autostart is NOT touched: the next boot \
                starts again unless `sv autostart off` was set. It does NOT change the \
                turbo policy (a pinned on/off survives `sv off`; use `sv restore` to hand \
                every knob, including turbo, back). `--json` prints \
                {\"ok\":true,\"steps\":[...]}.",
        action: Action::Stop,
        group: Group::Service,
        hidden: false,
    },
    Command {
        name: "on",
        args: "",
        summary: "start the governor and the executor again (needs root)",
        notes: "Resets a failed unit first (sv-hw limits its own restarts), then starts the \
                executor before the governor, then the timers. `--json` prints \
                {\"ok\":true,\"steps\":[...]}.",
        action: Action::Start,
        group: Group::Service,
        hidden: false,
    },
    Command {
        name: "autostart",
        args: "[on|off|status]",
        summary: "manage the boot-time autostart set",
        notes: "`status` (the default) prints enabled/disabled for every unit, plus the tray's \
                user unit (enabled / installed / not-installed / masked) and its legacy XDG \
                login entry (present / absent). `on`/`off` enable or disable only the system \
                units, and always together: half a set is worse than none. The tray unit is \
                separate (`sv-tray autostart`) and is never changed here. `--json` prints \
                {\"ok\":true,\"units\":{...},\"tray_login\":...,\"tray_unit\":...}.",
        action: Action::Autostart,
        group: Group::Service,
        hidden: false,
    },
    Command {
        name: "preset",
        args: "[quiet|cool|max]",
        summary: "one step to a known-good tier + curve pair",
        notes: "quiet = balanced + quiet curve, cool = balanced + cool, max = performance + \
                cool. The fan curve is written first (executor, needs root), then the tier \
                file; a refused curve leaves the tier untouched. It never changes `mode` or \
                `vendor_perf`, and it writes no custom PL. With no argument it lists the \
                three presets and what is in force now.",
        action: Action::Preset,
        group: Group::Control,
        hidden: false,
    },
    Command {
        name: "config",
        args: "[--json]",
        summary: "print the effective configuration (read-only)",
        notes: "Shows what the governor would use after `--config`: the socket, the policy \
                files, dry_run, the PL settings, the vendor 0xFF knobs and the fan targets, \
                plus the path of the file itself. `heartbeat` is the INI key; the output row \
                is `heartbeat_file` (path or `none`) plus `heartbeat_note`. The runtime \
                `--heartbeat` overrides it. `lever`/`lever_dirty` honour SV_LEVER_PATH/\
                SV_LEVER_DIRTY_PATH; `auto_tier_file`/`fan_source_file`/`fan_gate_file`/\
                `manual_fan_file` are fixed defaults with no INI key and no env override. \
                The live heartbeat age \
                is in `sv doctor`/`sv status`. Read-only: writes nothing.",
        action: Action::Config,
        group: Group::Telemetry,
        hidden: false,
    },
    Command {
        name: "completions",
        args: "<bash|zsh|fish>",
        summary: "print a shell completion script (does not install it)",
        notes: "Generated from this binary's own command table, so it cannot lag behind the \
                CLI. It goes to stdout: `sv completions bash > /etc/bash_completion.d/sv`. \
                zsh users get `_sv`; fish users get `complete -c sv` lines.",
        action: Action::Completions,
        group: Group::Meta,
        hidden: false,
    },
    Command {
        name: "help",
        args: "[command]",
        summary: "show this help, or the help for one command",
        notes: "",
        action: Action::Help,
        group: Group::Meta,
        hidden: false,
    },
];

/// The help for one command, or the listing when `name` is `None`.
///
/// `all` selects the long page (`sv help --all`): the short page plus options, examples, the
/// glossary, the JSON shapes and the per-code exit contract.
///
/// # Errors
/// Returns a usage error for an unknown command name.
pub fn help_for(name: Option<&str>, all: bool) -> Result<String, CliError> {
    help_for_with_style(name, all, sv_client::present::Style::plain())
}

/// Same page, with ANSI styling only when `style.color` is true. Pipes, `NO_COLOR` and the
/// JSON failure path keep calling [`help_for`] and stay byte-compatible plain text.
pub fn help_for_with_style(
    name: Option<&str>,
    all: bool,
    style: sv_client::present::Style,
) -> Result<String, CliError> {
    let plain = match name {
        None => {
            if all {
                align_json_examples(&full_help_all())
            } else {
                full_help()
            }
        }
        Some("sv-tray") => tray_help(),
        Some(name) => {
            let command = find(name).ok_or_else(|| unknown_command(name))?;
            command_help(command)
        }
    };
    Ok(colorize_help(&plain, style))
}

/// r193 S2: the JSON example table lines up its command column at the widest JSON fragment
/// plus two spaces. Applied to plain text too (still ANSI-free).
fn align_json_examples(block: &str) -> String {
    use sv_client::present::display_width;
    let examples: Vec<(&str, &str)> = block
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("      {")?;
            let cut = rest.find("  ")?;
            let (json, tail) = rest.split_at(cut);
            Some((json.trim_end(), tail.trim_start()))
        })
        .collect();
    let widest = examples
        .iter()
        .map(|(json, _)| display_width(json))
        .max()
        .unwrap_or(0);
    let mut out = Vec::new();
    for line in block.lines() {
        let rest = line.strip_prefix("      {");
        if let Some(rest) = rest {
            let cut = rest.find("  ");
            if let Some(cut) = cut {
                let (json, tail) = rest.split_at(cut);
                let json = json.trim_end();
                let pad = " ".repeat(widest.saturating_sub(display_width(json)) + 2);
                out.push(format!("      {{{json}{pad}{}", tail.trim_start()));
                continue;
            }
        }
        out.push(line.to_owned());
    }
    out.join("\n") + "\n"
}

/// r193 S1: restrained ANSI for interactive terminals only. The plain string is left alone
/// when `style.color` is false; no command semantics or exit codes are involved.
fn colorize_help(plain: &str, style: sv_client::present::Style) -> String {
    use sv_client::present::Ink;
    if !style.color {
        return plain.to_owned();
    }
    let section = |line: &str| {
        matches!(
            line,
            "USAGE"
                | "KEYS"
                | "NOTES"
                | "COMMON TASKS"
                | "OPTIONS"
                | "COMMANDS"
                | "EXAMPLES"
                | "GLOSSARY"
                | "JSON"
                | "EXIT CODES"
                | "TELEMETRY"
                | "CONTROL"
                | "GOVERNOR"
                | "SERVICE"
                | "META"
                | "THE FOUR \"OFF\" SWITCHES"
                | "TIER NAMES"
                | "MODE IS EXACT"
        )
    };
    let mut out = String::new();
    for line in plain.lines() {
        let colored = if line.starts_with("sv 2.") && line.contains(" — ") {
            // r196 S1: the banner is quiet (dim, never bold).
            Ink::Dim.paint(line)
        } else if section(line) {
            Ink::Bold.paint(line)
        } else {
            let mut painted = line.to_owned();
            let word = line.trim_start();
            let indent = line.len() - word.len();
            let first = word.split(' ').next().unwrap_or("");
            if (word.starts_with("sv ") || find(first).is_some())
                && let Some(at) = painted.find(first)
                && at >= indent
            {
                let prefix = painted[..at].to_owned();
                let rest = painted[at + first.len()..].to_owned();
                painted = format!("{}{}{}", prefix, Ink::Bold.paint(first), rest);
            }
            painted
        };
        out.push_str(&colored);
        out.push('\n');
    }
    out
}

/// TASKS r95 T126: `sv help sv-tray` must exit 0 even though the tray is a separate binary.
/// The binary owns its own usage; when it cannot be found, print the one-line pointer.
fn tray_help() -> String {
    let fallback = || {
        let text = sv_client::present::text();
        if text.zh {
            "sv-tray 是独立命令：sv-tray help（--status|--show|--hide|--quit|autostart）".to_owned()
        } else {
            "sv-tray is a separate command: sv-tray help \
             (--status|--show|--hide|--quit|autostart)"
                .to_owned()
        }
    };
    if cfg!(test) {
        return fallback();
    }
    let output = std::process::Command::new(crate::menu::tray_bin())
        .arg("help")
        .output();
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned(),
        _ => fallback(),
    }
}

/// Find a command by its exact name.
#[must_use]
pub fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.name == name)
}

/// The usage error for a name that is not in the table.
///
/// A near miss gets one suggestion (`gh stat` answers `Did you mean status?`); a wild guess
/// gets none, because a wrong suggestion is worse than silence. The exit code stays 2.
#[must_use]
pub fn unknown_command(name: &str) -> CliError {
    match closest_command(name) {
        Some(suggestion) => CliError::usage(format!(
            "unknown command {name:?}\nDid you mean `{suggestion}`?"
        )),
        None => CliError::usage(format!("unknown command {name:?}")),
    }
}

/// The runnable command closest to `name`, when it is close enough to be a typo.
fn closest_command(name: &str) -> Option<&'static str> {
    if name.len() < 3 {
        return None;
    }
    let first = name.chars().next();
    let mut best: Option<(&'static str, usize)> = None;
    for command in COMMANDS {
        let candidate = command.name;
        let distance = edit_distance(name, candidate);
        // "stat" -> "status" is a deliberate abbreviation; "statsu" is a fat finger. A shared
        // first letter keeps an unrelated word from being pulled in by distance alone.
        let close =
            candidate.starts_with(name) || (distance <= 2 && candidate.chars().next() == first);
        if !close {
            continue;
        }
        if best.is_none_or(|(_, best_distance)| distance < best_distance) {
            best = Some((candidate, distance));
        }
    }
    best.map(|(candidate, _)| candidate)
}

/// Levenshtein distance over chars, two rows. One small table is cheaper than a dependency.
fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (row, left_char) in left.iter().enumerate() {
        current[0] = row + 1;
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != right_char);
            let insertion = current[column] + 1;
            let deletion = previous[column + 1] + 1;
            current[column + 1] = substitution.min(insertion).min(deletion);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// The options section is independent of the command table: these are the daemon/global
/// flags, parsed anywhere on the line (`sv status --socket X` must keep working).
const OPTIONS: &str = "    -h, --help       this help; after a command, that command's help
    -V, --version    print the version
    --json           machine-readable output; the default is for people
    --config PATH    INI file to read (default /etc/sv.conf)
    --socket PATH    control socket (default: [governor] socket, else\n                     /run/sv/control.sock)
    --heartbeat PATH touch PATH every tick for the thermal sentinel
    --dry-run        print writes, never perform them (policy files too)
    --once           decide one tick and exit (IMPLIES --dry-run; nothing is written)
    --max-ticks N    stop after N ticks (decision-only: IMPLIES --dry-run)

    no COMMAND       in a terminal: overview + the [1-4]/t/r/f/d/q menu
                     (t = tray autostart: start the tray at login, the per-user
                     unit, not the machine's `sv autostart`; r = turbo). Line
                     input only; no TUI, no raw mode, arrows do not work. Piped,
                     redirected, or under systemd (stdin/stdout on /dev/null):
                     the governor.";

/// The glossary is part of the contract, not decoration: `fan-profile` shows a claim, and
/// the sentence saying so must survive every future edit (guarded by a test).
const GLOSSARY: &str =
    "    governor (sv)      the unprivileged control loop. Reads temperatures and
                       requests to the executor; it never touches the EC.
    executor (sv-hw)   the privileged process and the ONLY writer of the EC
                       registers.
    claim              what the executor last told the EC to do. EC 0x79 (the
                       fan curve) is write-only, so `fan-profile` shows the
                       executor's CLAIM, not an EC read-back.
    mode               system|sv: who owns the fan, PL and EPP.
    tier / intent      the user's policy preset: auto|power-saver|balanced|
                       performance.
    PL                 package power limit (0xCA/0xCB), in watts.
    power band         the range of power LIMITS that can be set for the tier
                       (power-saver/balanced/performance); 3 W is the lowest
                       settable cap, not the power draw -- an idle machine can
                       read 1.6 W. What is in force: `sv status` (`PL`).
    cpu / cpu_c        the CPU package temperature (`coretemp` + `TCPU`).
                       `sv status --json` carries it as `cpu_c`.
    EPP / PPD          the OS energy-performance lever and PPD.";

const EXAMPLES: &str = "    sv status                     what the executor reports
    sv sensors                    temperatures from the EC
    sv pl                         the limits in force (read-only)
    sv pl 10                      set PL1=PL2=10 W
    sv fan-profile                the executor's fan claim (not an EC read-back)
    sv --json tier                {\"intent\":\"balanced\"}
    sv restore                    hand every knob back to the firmware
    sudo sv off                   stop the stack for this boot";

const JSON_SHAPES: &str = "    Default output is for people; --json is for machines. Every command
    honours it: the switchable verbs print the executor's reply, the read-only
    forms print a flat object; `sensors` is always JSON, `status` follows
    `--json`.
      {\"reply\":\"ack\"}                       sv --json pl 12
      {\"reply\":\"table\",\"entries\":{…}}      sv --json fan-profile list
      {\"reply\":\"shadow\",\"planned\":[…]}     sv --json fan-speed 0 (shadow)
      {\"pl1\":10,\"pl2\":10}                   sv --json pl
      {\"pl1\":null,\"pl2\":null}               sv --json pl (null = no confirmed value)
      {\"fan\":\"auto:quiet\"}                  sv --json fan-profile
      {\"intent\":\"balanced\"}                 sv --json tier  (read form)
      {\"tier\":\"balanced\"}                   sv --json tier balanced (write)
      {\"firmware\":\"on\"}                     sv --json firmware
      {\"preset\":\"quiet\",\"tier\":…,\"curve\":…}  sv --json preset quiet
      {\"ok\":true,\"dry_run\":false,\"steps\":…}  off/on/restore
      {\"ok\":false,\"error\":\"…\"}            failures still exit non-zero
    The two `tier` shapes are deliberate: the READ form prints `intent` (the old
    file name) and the WRITE form answers `tier`. Both are kept for existing
    scripts; `--json firmware` prints `firmware`.";

/// Five things people actually type, shown on the long page (`--all`) under COMMON TASKS.
/// The short page does not repeat them: the command table's second column already carries
/// one real invocation per command, and two grids on one screen was the problem.
const QUICK_EXAMPLES: &str = "    sv status                what the executor reports right now
    sv pl 12                 cap both power limits at 12 W
    sv fan-profile quiet     pick the quiet fan curve
    sv tier balanced         set the power tier
    sudo sv off              stop the whole stack for this boot";

/// The one-line exit-code contract; `--all` spells out the same codes.
/// r196 S1: exit codes are a two-column table, not a `·`-separated run-on line.
const EXIT_SUMMARY: &str =
    "EXIT CODES\n  0  ok\n  1  error\n  2  usage\n  3  executor unreachable\n  4  refused";

/// The real invocation shown in the short help's second column. An empty string means the
/// name alone is already a complete invocation (`sv status`).
fn example_args(name: &str) -> &'static str {
    match name {
        "pl" => "12 20",
        "fan-profile" => "quiet",
        "fan-speed" => "40",
        "intent" => "balanced",
        "mode" => "sv",
        "tier" => "auto",
        "firmware" => "on",
        "turbo" => "on",
        "policy" => "[--kv|--json]",
        "overview" => "[--follow]",
        "autostart" => "on",
        "config" => "[--json]",
        "completions" => "bash",
        "preset" => "quiet",
        "help" => "pl",
        _ => "",
    }
}

/// The left column of one help row: `name`, plus either a real example (short help) or the
/// argument syntax (long help).
fn invocation(command: &Command, syntax: bool) -> String {
    let tail = if syntax {
        command.args
    } else {
        example_args(command.name)
    };
    if tail.is_empty() {
        command.name.to_owned()
    } else {
        format!("{} {}", command.name, tail)
    }
}

/// One-line summary for the short page. Most summaries already fit the 80-column budget; the
/// three long ones get a shorter wording here so the per-command help keeps its detail.
fn short_summary(command: &Command) -> &'static str {
    match command.name {
        "pl" => "read or set the power limits (watts)",
        "fan-profile" => "read the claim, or pick quiet/cool",
        "tier" => "read or set the tier (auto = let sv choose)",
        "firmware" => "let the firmware control it, or take it back",
        "overview" => "one glance: the tray's status line and the readings",
        "off" => "stop the governor and executor (root)",
        "on" => "start the governor and executor again (root)",
        "status" => "show the executor's status (fan, limits, power)",
        "restore" => "hand every knob back to the firmware",
        "turbo" => "read or set turbo (auto|on|off)",
        _ => command.summary,
    }
}

/// Every command row, grouped. The short page never wraps a row (one command, one line); the
/// long page may put a long syntax on its own line so the summary stays readable.
/// The summary column of the table: the widest visible invocation, capped, plus a gap.
fn table_width(syntax: bool) -> usize {
    COMMANDS
        .iter()
        .filter(|command| !command.hidden)
        .map(|command| invocation(command, syntax).len())
        .max()
        .unwrap_or(0)
        .min(28)
        + 2
}

fn command_rows(syntax: bool) -> String {
    let mut out = String::new();
    let width = table_width(syntax);
    // TASKS r89: ONE summary column for every row. A long invocation gets its own line and
    // its summary still starts in that column; a long summary wraps there too, so the page
    // never runs past 80 columns (the old code mixed 8-space and column indents).
    let column = 4 + width;
    let summary_width = 80usize.saturating_sub(column).max(24);
    for group in Group::ALL {
        let rows: Vec<&Command> = COMMANDS
            .iter()
            .filter(|command| !command.hidden && command.group == *group)
            .collect();
        if rows.is_empty() {
            continue;
        }
        out.push('\n');
        out.push_str(group.title());
        out.push('\n');
        for command in rows {
            let invocation = invocation(command, syntax);
            let summary = if syntax {
                command.summary
            } else {
                short_summary(command)
            };
            let wrapped = wrap(summary, summary_width);
            if invocation.len() + 2 > width {
                out.push_str(&format!("    {invocation}\n"));
                let indent = " ".repeat(column);
                for line in &wrapped {
                    out.push_str(&format!("{indent}{line}\n"));
                }
            } else {
                out.push_str(&format!("    {invocation:<width$}{}\n", wrapped[0]));
                let indent = " ".repeat(column);
                for line in wrapped.iter().skip(1) {
                    out.push_str(&format!("{indent}{line}\n"));
                }
            }
        }
    }
    // TASKS r44 T22: the tray is a SEPARATE binary, so it cannot be a `COMMANDS` row (the
    // table drives dispatch). META still names it: a reader looking for "tray" finds it.
    {
        let summary = "tray process: --status|--show|--hide|--quit|autostart";
        let wrapped = wrap(summary, summary_width);
        out.push_str(&format!(
            "    {:<width$}{}\n",
            "sv-tray",
            wrapped[0],
            width = width
        ));
        let indent = " ".repeat(column);
        for line in wrapped.iter().skip(1) {
            out.push_str(&format!("{indent}{line}\n"));
        }
    }
    out
}

/// The hidden verbs, listed only on `--all` (2026-11-07 B1): `sensors` and `daemon` stay
/// runnable, but the short page must not advertise them. `ctl` is a dispatcher alias, not a
/// `COMMANDS` row, so it is not listed here either.
fn hidden_rows() -> String {
    let rows: Vec<&Command> = COMMANDS.iter().filter(|command| command.hidden).collect();
    if rows.is_empty() {
        return String::new();
    }
    let width = rows
        .iter()
        .map(|command| invocation(command, true).len())
        .max()
        .unwrap_or(0)
        + 2;
    let column = 4 + width;
    let summary_width = 80usize.saturating_sub(column).max(24);
    let indent = " ".repeat(column);
    let mut out = String::from("\nHIDDEN (still runnable)\n");
    for command in rows {
        let invocation = invocation(command, true);
        if invocation.len() + 2 > width {
            out.push_str(&format!("    {invocation}\n"));
            for line in wrap(command.summary, summary_width) {
                out.push_str(&format!("{indent}{line}\n"));
            }
        } else {
            let wrapped = wrap(command.summary, summary_width);
            out.push_str(&format!("    {invocation:<width$}{}\n", wrapped[0]));
            for line in wrapped.iter().skip(1) {
                out.push_str(&format!("{indent}{line}\n"));
            }
        }
    }
    out
}

/// The short page: one screen, one table, one detail column.
fn full_help() -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "sv {} — temperature-driven fan quiet/cool governor (CF-SV1)\n",
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str("\nUSAGE\n");
    out.push_str("  sv: terminal overview + menu; otherwise the governor\n");
    out.push_str("  sv <command> [args]: talk to the executor / manage the service\n");
    out.push_str("  sv help <command>: detailed help for one command\n");
    out.push_str("  sv help --all: full manual\n");
    out.push_str("\nKEYS\n");
    out.push_str("  1-4  tier       f  firmware\n");
    out.push_str("  t    tray       d  details\n");
    out.push_str("  r    turbo      q  quit\n");
    out.push_str("\nNOTES\n");
    out.push_str("  tiers 2-4: turbo on/off; auto tier managed by sv\n");
    out.push_str("  AC edges reset tier/turbo defaults on a manual tier\n");
    out.push_str("  hot/stale guard forces turbo off (see sv policy)\n");
    out.push('\n');
    out.push_str(&command_rows(false));
    out.push_str("\n\n");
    out.push_str(EXIT_SUMMARY);
    out.push_str("\n\n    more: sv help <command>, sv help --all\n");
    out
}

/// The long page: everything the short page dropped, but no new promises.
fn full_help_all() -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "sv {} — temperature-driven fan quiet/cool governor (CF-SV1)\n",
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str("\nUSAGE\n");
    out.push_str("  sv: terminal overview + menu; otherwise the governor\n");
    out.push_str("  sv <COMMAND> [ARGS]: talk to the executor or manage the service\n");
    out.push_str("  sv help <command>: detailed help for one command\n");
    out.push_str("  sv help --all: full manual\n\n");
    out.push_str("COMMON TASKS\n");
    out.push_str(QUICK_EXAMPLES);
    out.push('\n');
    out.push_str("\nOPTIONS\n");
    out.push_str(OPTIONS);
    out.push('\n');
    out.push_str("\nCOMMANDS\n");
    out.push_str(&command_rows(true));
    out.push_str(&hidden_rows());
    out.push_str("\n\nEXAMPLES\n");
    out.push_str(EXAMPLES);
    out.push_str("\n\nGLOSSARY\n");
    out.push_str(GLOSSARY);
    out.push_str("\n\nJSON\n");
    out.push_str(JSON_SHAPES);
    out.push_str("\n\nEXIT CODES\n");
    out.push_str("  0  ok\n  1  error\n  2  usage\n  3  executor unreachable\n  4  refused\n");
    out.push_str("\n`sv ctl <command>` is a legacy alias of `sv <command>`.\n");
    out.push_str("`sv help <command>` explains one command.\n");
    out
}

/// Extra prose for the two commands where the vocabulary is the real confusion (2026-11-07
/// B3). Kept verbatim (not wrapped) so the small table stays aligned.
const EXTRA_SWITCHES: &str = "\nTHE FOUR \"OFF\" SWITCHES
    sv off              stop the governor + executor for this boot (processes)
    sv firmware on      governor stays up but hands fan/PL/EPP back (dormant)
    sv autostart off    do not start the system units at the next boot
    systemctl stop ...  low-level unit stop; same effect as sv off, one unit at a time

TIER NAMES
    tier / intent / 档位 are the same axis: the user's power preset
    (auto | power-saver | balanced | performance). `tier` is the name; `intent` is the
    old alias. Both write the same file, /var/lib/sv/tier.

MODE IS EXACT
    `sv firmware` accepts only `on|off|status` (`on` = firmware = `mode system`);
    the old `sv mode` takes only `system` or `sv`, and `sv mode sys` is a usage error on
    purpose (the exact spelling is a safety switch, not a convenience alias).
";

fn command_extra(name: &str) -> &'static str {
    match name {
        "off" | "mode" | "firmware" => EXTRA_SWITCHES,
        _ => "",
    }
}

fn command_help(command: &Command) -> String {
    let invocation = if command.args.is_empty() {
        command.name.to_owned()
    } else {
        format!("{} {}", command.name, command.args)
    };
    let mut out = format!("{invocation}\n\n    {}\n", command.summary);
    if !command.notes.is_empty() {
        out.push_str("\nNOTES\n");
        for line in wrap(command.notes, 76) {
            out.push_str("    ");
            out.push_str(&line);
            out.push('\n');
        }
    }
    out.push_str(command_extra(command.name));
    out.push_str("\n    sv help            list every command\n");
    out
}

/// What `sv pl` prints with no argument: the limits the executor reports in force.
///
/// TASKS r67 T89: this is the SAME grammar `sv status` uses (it calls this function), so the
/// two commands cannot disagree about one reply. `pl_mode` is the executor's regime
/// (`vendor`/`none`/`envelope`); `known` is its "have I confirmed a write since I started"
/// flag (TASKS S2). A clear writes `SEPL(1)`, so `none` is the eco table -- NOT "firmware
/// default" (0xFF), which was the old lie; an old executor without `pl_mode` still falls back
/// to that wording.
#[must_use]
pub fn format_pl(limits: Option<(u8, u8)>, pl_mode: Option<&str>, known: bool) -> String {
    match (limits, pl_mode, known) {
        (Some((pl1, pl2)), _, _) => format!("{pl1}/{pl2} W"),
        // TASKS r38 S1: the firmware's own 0xFF policy is a regime, not "no cap".
        (None, Some("vendor"), _) => "vendor (0xFF)".to_owned(),
        // r199 C7: `none` is the firmware ECO table (~10 W), NOT "no cap" / firmware default.
        (None, Some("none"), _) => "firmware eco table (~10 W, custom cap cleared)".to_owned(),
        // TASKS S2 (F3): unknown is NOT "no cap". The EC may still hold the previous cap.
        (None, _, false) => "unknown (not confirmed)".to_owned(),
        (None, _, true) => "firmware default".to_owned(),
    }
}

/// What `sv fan-profile` prints with no argument. The wording is deliberate: this is a claim,
/// not an EC read-back (EC 0x79 is write-only), and the help says so too.
#[must_use]
pub fn format_fan_claim(claim: &str) -> String {
    format!("{claim}  (executor claim; EC 0x79 is write-only, not a read-back)")
}

/// The human rendering of `sv status`: at most ten lines (the `control` and `fan src` lines
/// are present whenever the CLI/governor can supply them; `cpu` is always one), 80 columns at
/// most.
///
/// The status and the EC telemetry arrive in ONE LEAN snapshot (TASKS S4/F9: 7 EC reads), so
/// the temperatures and the power describe the same instant; `state: None` means that half did
/// not come, and only that line says so. Every value is the executor's own
/// claim -- `fan` in particular is not an EC read-back.
///
/// `intent` is the tier recorded in the policy file. The executor reports the *effective*
/// tier, which folds to `power-saver` on battery; when the two differ, the line says so
/// instead of letting `sv intent` and `sv status` look like they contradict each other.
#[must_use]
// The formatter takes one argument per rendered line's input (eight of them). A struct would
// only move the same list to the call site; keeping it flat makes the rendering readable.
#[allow(clippy::too_many_arguments)]
pub fn format_status(
    status: &Reply,
    state: Option<&EcState>,
    intent: &TierRead,
    fan_source: &FanSourceRead,
    control: &ControlRead,
    auto_load: Option<f64>,
    auto_reason: Option<&str>,
    ppd_local: &sv_client::ppd::PpdRead,
) -> Option<String> {
    format_status_with_cpu(
        status,
        state,
        intent,
        fan_source,
        control,
        auto_load,
        None,
        auto_reason,
        ppd_local,
        None,
    )
}

/// [`format_status`] with the local CPU temperature (TASKS r95 T126). Tests inject it; the
/// binary reads `coretemp`/`TCPU` once.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn format_status_with_cpu(
    status: &Reply,
    state: Option<&EcState>,
    intent: &TierRead,
    fan_source: &FanSourceRead,
    control: &ControlRead,
    auto_load: Option<f64>,
    auto_busy: Option<u8>,
    auto_reason: Option<&str>,
    ppd_local: &sv_client::ppd::PpdRead,
    cpu_c: Option<i32>,
) -> Option<String> {
    let Reply::Status {
        mode,
        authoritative,
        fan,
        limits,
        limits_known,
        pl_mode,
        power_watts,
        power_window_s,
        effective_tier,
        ..
    } = status
    else {
        return None;
    };
    // ONE label column, wide enough for the longest label (`executor`, 8) plus a space.
    // It used to be a fixed 8 with `executor ` spelled by hand, so its value sat one cell
    // right of every other row.
    const LABEL: usize = 9;
    let mut lines = Vec::new();
    if *authoritative {
        lines.push(format!("{:<LABEL$}{mode}", "executor"));
    } else {
        lines.push(format!(
            "{:<LABEL$}{mode} (authoritative=false; not the EC writer)",
            "executor"
        ));
    }
    // The OTHER mode axis (control mode, `/var/lib/sv/mode`), never the executor's
    // `live`/`shadow`: keeping them adjacent makes the two explicit (TASKS S2, round 16).
    // Missing is the normal default (`system`); invalid is `unknown`, never a silent default
    // (round 22).
    let control_text = match control.source {
        PolicySource::Invalid => "unknown (mode file invalid)".to_owned(),
        _ => control.name().unwrap_or("unknown").to_owned(),
    };
    lines.push(format!("{:<LABEL$}{control_text}", "control"));
    lines.push(format!(
        "{:<LABEL$}{fan}  (executor claim; 0x79 is write-only, not a read-back)",
        "fan"
    ));
    // `fan src` (7 chars) fits the label column; `fan source` (10) used to swallow the
    // separating space and print `fan sourcereleased` (2026-11-07 H1). Missing means "never
    // published", so the line is omitted; invalid is `unknown`, not a blank (round 22).
    match fan_source.source {
        PolicySource::Missing => {}
        PolicySource::Invalid => lines.push(format!("{:<LABEL$}unknown", "fan src")),
        PolicySource::File => lines.push(format!(
            "{:<LABEL$}{}",
            "fan src",
            fan_source.value.as_deref().unwrap_or("unknown")
        )),
    }
    // TASKS r67 T89: one grammar, shared with `sv pl` (see `format_pl`).
    lines.push(format!(
        "{:<LABEL$}{}",
        "PL",
        format_pl(
            limits.map(|limits| (limits.pl1, limits.pl2)),
            pl_mode.as_deref(),
            *limits_known
        )
    ));
    lines.push(match (power_watts, power_window_s) {
        // TASKS S4 (F7): the rate is an average since the previous sample, so say the window
        // when it is more than a governor tick's worth. `power 3.4 W (avg 240s)`.
        (Some(watts), Some(window)) if *window > 10.0 => {
            format!("{:<LABEL$}{watts:.1} W (avg {window:.0} s)", "power")
        }
        (Some(watts), _) => format!("{:<LABEL$}{watts:.1} W", "power"),
        (None, _) => format!("{:<LABEL$}unavailable", "power"),
    });
    // TASKS r95 T126: the CPU package temperature is a LOCAL sysfs read, so the line names
    // its source; a failed read says `unavailable`, never a stale number.
    lines.push(cpu_c.map_or_else(
        || format!("{:<LABEL$}unavailable", "cpu"),
        |celsius| format!("{:<LABEL$}{celsius} °C (sysfs)", "cpu"),
    ));
    // TASKS S6 (F2): PPD is read LOCALLY (the executor no longer observes it), so the line
    // names its source. A failed read is `unknown` with no profile -- never a cached value.
    // The executor's own `ppd`/`ppd_error` stay in the wire shape but are constant `null`;
    // the human line is the LOCAL read below (TASKS r114 T170 dropped the `let _` placeholder).
    lines.push(format!("{:<LABEL$}{} (busctl)", "ppd", ppd_local.display()));
    let effective = effective_tier.as_deref();
    let tier_text = match intent.source {
        // An invalid file is unknown, not the default: say so without inventing a tier.
        PolicySource::Invalid => {
            format!("{} (intent file invalid)", effective.unwrap_or("unknown"))
        }
        // Round 33 S3: `auto` shows the tier the governor picked from the load, with the
        // measured power/reason (`auto: performance (load 12.3W)`-style).
        _ if intent.name() == Some("auto") => {
            let load =
                auto_load.map_or_else(|| "load ?".to_owned(), |watts| format!("load {watts:.1} W"));
            let busy = auto_busy.map_or_else(|| "busy --".to_owned(), |pct| format!("busy {pct}%"));
            // TASKS r184 S2: the busy-core shape stays in JSON/`--kv` only.
            let why = auto_reason.unwrap_or("auto");
            match effective {
                Some(tier) => format!("auto: {tier} ({why}; {busy}; {load})"),
                None => format!("auto ({why}; {busy}; {load})"),
            }
        }
        // A missing file is classified as the normal default, so `effective` is `Some`;
        // only a real disagreement with the intent still gets the user-intent suffix. When
        // the effective tier itself is unknown the word is `unknown`, never a guess.
        _ => match (effective, intent.name()) {
            (Some(effective), Some(intent)) if effective != intent => {
                format!("{effective} (user intent: {intent})")
            }
            (Some(effective), _) => effective.to_owned(),
            (None, _) => "unknown".to_owned(),
        },
    };
    lines.push(format!("{:<LABEL$}{tier_text}", "tier"));
    lines.push(format!("{:<LABEL$}{}", "temps", temps_line(state)));
    Some(lines.join("\n"))
}

/// TASKS r129 T222: `sv status` for a machine with no EC writer at all (`Dark`).
///
/// Four lines, and none of them invents an executor reading: there is no fan/PL claim to
/// report, so the line says whose they are. The control mode is the mode FILE's intent (the
/// governor may still be running and publishing), the turbo line is the guard RECORD (or
/// `off` when there is none), and the CPU temperature is the local sysfs read.
#[must_use]
pub fn format_status_dark(
    control: &ControlRead,
    guard: &TurboGuard,
    guard_reason: &str,
    cpu_c: Option<i32>,
) -> String {
    let control_text = match control.source {
        PolicySource::Invalid => "unknown (mode file invalid, intent only)".to_owned(),
        _ => format!("{} (intent only)", control.name().unwrap_or("unknown")),
    };
    let turbo = match guard {
        TurboGuard::Allow | TurboGuard::Deny(_) => {
            format!("{}: {guard_reason}", guard.name())
        }
        TurboGuard::Stale(reason) => format!("off (stale: {reason})"),
        TurboGuard::Missing => "off (no record)".to_owned(),
    };
    let cpu = cpu_c.map_or_else(
        || "cpu unavailable".to_owned(),
        |celsius| format!("cpu {celsius} °C (sysfs)"),
    );
    [
        format!("control {control_text}"),
        "fan/power firmware (acpi_call not found)".to_owned(),
        format!("turbo {turbo}"),
        cpu,
    ]
    .join("\n")
}

/// TASKS r135 T233: `sv sensors` on a failure still answers with JSON instead of only an
/// error: the local CPU temperature and WHY the EC telemetry is missing. It deliberately
/// does not pretend to be an `EcState`: the shape says `degraded` and nothing else.
#[must_use]
pub fn degraded_sensors_json(
    no_ec_writer: bool,
    detail: Option<&str>,
    cpu_c: Option<i32>,
) -> serde_json::Value {
    let (degraded, reason) = if no_ec_writer {
        (
            "no-ec-writer",
            format!(
                "acpi_call not found: {} is missing",
                sv_client::acpi::call_path().display()
            ),
        )
    } else {
        (
            "executor-unreachable",
            detail.map_or_else(
                || "the executor did not answer state".to_owned(),
                str::to_owned,
            ),
        )
    };
    // TASKS r138 S1: this object IS the failure envelope. `ok:false` lets a script tell a
    // degraded answer from a healthy `EcState` without guessing from the missing keys; the
    // caller must not print a second envelope on top of it.
    serde_json::json!({
        "ok": false,
        "degraded": degraded,
        "reason": reason,
        "cpu_c": cpu_c,
    })
}

/// The `--json` shape for [`format_status_dark`] (TASKS r129 T222).
///
/// `degraded` is the discriminator: without it a script would read six null-looking fields
/// and guess. `fan_source` is the last PUBLISHED source (the honest record of what the
/// governor last did), never a fabricated fan/PL value; `turbo` carries the guard record.
#[must_use]
pub fn degraded_status_json(
    control: &ControlRead,
    intent: &TierRead,
    fan_source: &FanSourceRead,
    guard: &TurboGuard,
    guard_reason: &str,
    cpu_c: Option<i32>,
) -> serde_json::Value {
    serde_json::json!({
        "degraded": "no-ec-writer",
        "control": control.name(),
        "intent": intent.name(),
        "fan_source": fan_source.value,
        "fan_source_duty": fan_source.duty,
        "turbo": { "guard": guard.name(), "reason": guard_reason },
        "cpu_c": cpu_c,
    })
}

/// TASKS r147 S1: the `platform` object of `sv status --json` (additive; the wire protocol
/// is unchanged). `supported` is `null` when the model could not be read (fail-closed).
#[must_use]
pub fn platform_json(read: &sv_core::platform::PlatformRead) -> serde_json::Value {
    serde_json::json!({
        "id": read.id,
        "supported": read.supported,
        "forced": read.forced,
        "source": read.source.as_str(),
    })
}

/// TASKS r147 S1: does this command write the machine (hardware or the policy files it
/// claims to control)? Those commands exit 3 on an unsupported platform with the reason.
///
/// The read forms (`sv pl`, `sv fan-profile`, `sv tier`, `sv firmware status`, …) are NOT
/// gated: a user must still be able to see the reason.
#[must_use]
pub fn writes_machine(name: &str, args: &[String]) -> bool {
    let value = |arg: &String| !arg.starts_with('-');
    match name {
        "fan-speed" | "restore" | "preset" => true,
        "pl" | "tier" | "intent" | "turbo" => args.iter().any(value),
        "fan-profile" => args
            .iter()
            .filter(|arg| value(arg))
            .any(|arg| arg.as_str() != "list"),
        "firmware" | "mode" => args
            .iter()
            .filter(|arg| value(arg))
            .any(|arg| arg.as_str() != "status"),
        _ => false,
    }
}

/// TASKS r142 S3: the additive policy fields of `sv status --json`.
///
/// They are NOT on the wire (the protocol is unchanged); `main` layers them onto the
/// executor's reply. Kept here so a test can assert the shape without a socket, and so the
/// duty the governor published (`fan_source_duty`) is visible to scripts next to the source.
/// TASKS r164 S4: the idle/load gate decision next to the fan source in `sv status --json`.
/// All three values are nullable: a missing/stale/old record is `null`, never a guess.
pub fn add_fan_gate_fields(
    object: &mut serde_json::Map<String, serde_json::Value>,
    gate: &FanGateRead,
) {
    let text = |value: Option<&str>| {
        value.map_or(serde_json::Value::Null, |text| {
            serde_json::Value::String(text.to_owned())
        })
    };
    object.insert("fan_gate".to_owned(), text(gate.gate.as_deref()));
    object.insert(
        "fan_target_c".to_owned(),
        gate.target_c.map_or(serde_json::Value::Null, |target| {
            serde_json::Value::from(target)
        }),
    );
    object.insert(
        "fan_duty".to_owned(),
        gate.duty.map_or(serde_json::Value::Null, |duty| {
            serde_json::Value::from(duty)
        }),
    );
    object.insert(
        "fan_gate_source".to_owned(),
        serde_json::Value::String(gate.source.as_str().to_owned()),
    );
    object.insert("fan_gate_error".to_owned(), text(gate.error.as_deref()));
}

/// TASKS r237 S1: the die-vote coverage counters in `sv status --json` (additive). All
/// nullable: a missing/stale/old record is `null`, never a fabricated `0`.
pub fn add_die_vote_fields(
    object: &mut serde_json::Map<String, serde_json::Value>,
    vote: &sv_core::policy::DieVoteRead,
) {
    let number =
        |value: Option<u64>| value.map_or(serde_json::Value::Null, serde_json::Value::from);
    object.insert("die_vote_eligible".to_owned(), number(vote.eligible));
    object.insert("die_vote_skipped".to_owned(), number(vote.skipped));
    object.insert("die_vote_judged".to_owned(), number(vote.judged));
    object.insert(
        "die_vote_source".to_owned(),
        serde_json::Value::String(vote.source.as_str().to_owned()),
    );
    object.insert(
        "die_vote_error".to_owned(),
        vote.error.as_deref().map_or(serde_json::Value::Null, |e| {
            serde_json::Value::String(e.to_owned())
        }),
    );
}

pub fn add_status_policy_fields(
    value: &mut serde_json::Value,
    control: &ControlRead,
    intent: &TierRead,
    source: &FanSourceRead,
) {
    if let Some(object) = value.as_object_mut() {
        let text = |value: Option<&str>| {
            value.map_or(serde_json::Value::Null, |text| {
                serde_json::Value::String(text.to_owned())
            })
        };
        object.insert("control".to_owned(), text(control.name()));
        object.insert(
            "control_source".to_owned(),
            serde_json::Value::String(control.source.as_str().to_owned()),
        );
        object.insert("control_error".to_owned(), text(control.error.as_deref()));
        object.insert("intent".to_owned(), text(intent.name()));
        object.insert(
            "intent_source".to_owned(),
            serde_json::Value::String(intent.source.as_str().to_owned()),
        );
        object.insert("intent_error".to_owned(), text(intent.error.as_deref()));
        object.insert("fan_source".to_owned(), text(source.value.as_deref()));
        // TASKS r142 S3: the duty is additive and nullable (an old file / unknown has none).
        object.insert(
            "fan_source_duty".to_owned(),
            source.duty.map_or(serde_json::Value::Null, |duty| {
                serde_json::Value::from(duty)
            }),
        );
        object.insert("fan_source_error".to_owned(), text(source.error.as_deref()));
    }
}

/// The presented view for `sv overview` and the terminal menu (TASKS r44 T21): ONE lean
/// snapshot plus the policy snapshot, through the shared presenter. A failed read is the
/// unreachable view (the page still renders, and says why); it never aborts the menu.
#[must_use]
pub fn present_view(config: &GovernorConfig, socket: &std::path::Path) -> sv_client::present::View {
    present_view_with(config, socket, sv_client::acpi::writer_present())
}

/// [`present_view`] with the acpi_call probe supplied by the caller.
///
/// TASKS r132 T228: the probe is FILESYSTEM state, so the menu takes it as a parameter at the
/// I/O boundary. Otherwise a `cargo test` on a machine without acpi_call would silently flip
/// the firmware/turbo keys in tests that model a Live executor.
#[must_use]
pub fn present_view_with(
    config: &GovernorConfig,
    socket: &std::path::Path,
    acpi_present: bool,
) -> sv_client::present::View {
    present_view_deadline(
        config,
        socket,
        acpi_present,
        std::time::Duration::from_secs(5),
    )
}

/// How long an INTERACTIVE read may take (TASKS r138 S5). The tray's menu uses the same
/// order (140 ms); a wedged executor must not freeze a keypress for the CLI's 5 s + `busctl`.
pub const MENU_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// The menu's read: a SHORT socket deadline. The `busctl` PPD read stays -- the details page
/// shows that row, and dropping it would print "invalid" for a value that is simply unread
/// here (its own `--timeout=2` bounds that call; a healthy bus answers in milliseconds).
#[must_use]
pub fn present_view_quick(
    config: &GovernorConfig,
    socket: &std::path::Path,
    acpi_present: bool,
) -> sv_client::present::View {
    present_view_deadline(config, socket, acpi_present, MENU_READ_TIMEOUT)
}

fn present_view_deadline(
    config: &GovernorConfig,
    socket: &std::path::Path,
    acpi_present: bool,
    timeout: std::time::Duration,
) -> sv_client::present::View {
    let policy = sv_client::read_policy_snapshot(config);
    let mut view = match sv_client::snapshot::read_lean(socket, timeout) {
        Ok(snapshot) => {
            // PPD is read locally (busctl), exactly as `sv status` does; it is not an
            // executor request.
            let ppd = sv_client::read_active_profile();
            sv_client::present::view(&snapshot, &policy, ppd.profile)
        }
        Err(err) => sv_client::present::View {
            tier: policy.tier_read(),
            control: policy.control_read(),
            error: err,
            // TASKS r130 T225: same rule as the tray's reader (probe supplied by the caller).
            no_ec_writer: !acpi_present,
            // TASKS r132 T228: the dark view still needs the fields the actions read --
            // `on_ac` and `turbo` come from the policy files, not from the executor. Without
            // them `run_turbo`/the tray saw `on_ac=None` and refused a key that works.
            on_ac: policy.on_ac,
            turbo: policy.turbo,
            ..sv_client::present::View::default()
        },
    };
    // TASKS r95 T129: CPU is local sysfs (coretemp + TCPU), not a wire field.
    view.cpu_c = sv_client::cpu_temp_c();
    view
}

/// The five temperatures on one line: `--` where the EC reported the register invalid.
fn temps_line(state: Option<&EcState>) -> String {
    let Some(state) = state else {
        return "unavailable (executor did not answer state)".to_owned();
    };
    let mut parts = Vec::new();
    for (label, key) in [
        ("skin1", "skin1"),
        ("skin2", "skin2"),
        ("vr", "vr"),
        ("mem", "memory"),
        ("chg", "charger1"),
    ] {
        let value = state
            .temperatures_c
            .get(key)
            .copied()
            .flatten()
            .map_or_else(|| "--".to_owned(), |celsius| format!("{celsius:.1} °C"));
        parts.push(format!("{label} {value}"));
    }
    parts.join("  ")
}

/// The human rendering of an executor reply.
///
/// `None` means this reply has no human form *here*: `Status` needs the extra `state` round
/// trip and is rendered by [`format_status`], `State` is the raw telemetry view, and `Refused`
/// is reported on stderr by the caller (exit 4).
#[must_use]
pub fn format_reply(reply: &Reply) -> Option<String> {
    match reply {
        Reply::Ack => Some("ok".to_owned()),
        Reply::Table { entries } => Some(format_table(entries)),
        Reply::Shadow { planned } => {
            let mut out = String::from("shadow (not executed):");
            for payload in planned {
                out.push_str("\n  - ");
                out.push_str(payload);
            }
            Some(out)
        }
        Reply::Status { .. }
        | Reply::State { .. }
        | Reply::Snapshot { .. }
        | Reply::Refused { .. } => None,
    }
}

/// A name -> description table as two left-aligned columns. `BTreeMap` already sorts the
/// keys, so `eco` comes before `perf` without any help from here.
fn format_table(entries: &std::collections::BTreeMap<String, String>) -> String {
    if entries.is_empty() {
        return "(none)".to_owned();
    }
    let width = entries.keys().map(String::len).max().unwrap_or(0);
    entries
        .iter()
        .map(|(key, description)| format!("{key:<width$}  {description}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What `send_request` prints, and the one place the output dialect is decided.
///
/// `--json` always prints the complete reply envelope. Otherwise: a refusal prints nothing
/// here (the reason goes to stderr with exit 4), `sensors` keeps the JSON contract it always
/// had, and everything else gets the human form from [`format_reply`]. `sv status` does not
/// come through here: [`Action::Status`] renders it with [`format_status`] and a second
/// `state` round trip, so its temperatures are real rather than "unavailable".
///
/// # Errors
/// A serialisation failure of the reply envelope, or a `Status` reply (see below).
pub fn render_reply(reply: &Reply, json: bool) -> Result<Option<String>, CliError> {
    if json {
        return serde_json::to_string_pretty(reply)
            .map(Some)
            .map_err(Into::into);
    }
    match reply {
        Reply::Refused { .. } => Ok(None),
        Reply::State { .. } => serde_json::to_string_pretty(reply)
            .map(Some)
            .map_err(Into::into),
        // TASKS S14: a status reply has a human form only when it is rendered WITH the
        // policy files it was read next to. This used to invent `control=system` and
        // `tier=balanced`, which is a lie the moment the file says something else. No
        // command routes here today (`sv status` goes through `Action::Status`); the
        // error keeps a future one from printing the same lie.
        Reply::Status { .. } => Err(CliError::error(
            "a status reply needs the policy snapshot; use `sv status`",
        )),
        _ => Ok(format_reply(reply)),
    }
}

/// `sv policy` for people: one line per field, with the file's state in parentheses.
#[must_use]
pub fn format_policy(snapshot: &sv_core::PolicySnapshot) -> String {
    let (no_turbo, epp) = snapshot.lever();
    let mut lines = vec![
        format!(
            "control        {} ({})",
            snapshot.control.name(),
            snapshot.control_source.as_str()
        ),
        format!(
            "intent         {} ({})",
            snapshot.intent.name(),
            snapshot.intent_source.as_str()
        ),
        format!("effective tier {}", snapshot.effective_tier.name()),
        // Round 33 S3: with `auto`, say WHY the effective tier is what it is.
        format!(
            "auto           {}",
            if snapshot.intent.name() == "auto" {
                let load = snapshot
                    .auto_load
                    .map_or_else(|| "load ?".to_owned(), |watts| format!("load {watts:.1} W"));
                format!(
                    "{} ({load}; {})",
                    snapshot.effective_tier.name(),
                    snapshot.auto_reason.as_deref().unwrap_or("auto")
                )
            } else {
                "off (manual intent)".to_owned()
            }
        ),
        format!("manual fan     {}", snapshot.manual_fan.name()),
        format!(
            "fan source     {} ({})",
            snapshot
                .fan_source
                .map_or("unknown", sv_core::FanSource::as_str),
            snapshot.fan_source_source.as_str()
        ),
        format!(
            "power          {}",
            match snapshot.on_ac {
                Some(true) => "AC",
                Some(false) => "battery",
                // TASKS r118 T200: the control path does NOT treat unknown as AC -- it
                // fails SAFE as if on battery (10 W cap, no vendor 0xFF). The old text said
                // the opposite on the same screen as `effective tier power-saver`.
                None => "unknown (fail-safe: treated as battery)",
            }
        ),
        format!(
            "turbo          {}{}",
            snapshot.turbo.name(),
            if snapshot.control_source == sv_core::PolicySource::Invalid {
                " (mode invalid: forced off)"
            } else if snapshot.on_ac == Some(false) {
                if snapshot.control == sv_core::ControlMode::Sv
                    && matches!(snapshot.intent, sv_core::Intent::Manual(_))
                {
                    " (battery: manual choice)"
                } else {
                    " (battery)"
                }
            } else if snapshot.on_ac.is_none() {
                " (power unknown)"
            } else if snapshot.control == sv_core::ControlMode::System {
                " (system: sv turbo)"
            } else if snapshot.intent == sv_core::Intent::Auto {
                " (ignored: tier auto)"
            } else {
                ""
            }
        ),
        format!(
            "turbo guard    {} ({})",
            snapshot.turbo_guard.name(),
            snapshot.turbo_guard_reason
        ),
        format!("OS lever       no_turbo={no_turbo} epp={epp}"),
        format!(
            "OS applied     {}",
            match (
                snapshot.epp_applied,
                snapshot.epp_actual_no_turbo.as_deref(),
                snapshot.epp_actual_epp.as_deref(),
            ) {
                // Round 26 S7 / round 27 S2: desired vs the applier's read-back.
                // `delegated` is `system` mode (EPP handed back; PPD may change it).
                (Some(sv_core::policy::EppApplied::Ok), Some(t), Some(e)) => {
                    format!("ok (no_turbo={t} epp={e})")
                }
                (Some(sv_core::policy::EppApplied::Delegated), Some(t), Some(e)) => {
                    format!("delegated (no_turbo={t} epp={e})")
                }
                (Some(sv_core::policy::EppApplied::Ok), _, _) => "ok".to_owned(),
                (Some(sv_core::policy::EppApplied::Delegated), _, _) => "delegated".to_owned(),
                (Some(sv_core::policy::EppApplied::Error), Some(t), Some(e)) => {
                    format!("MISMATCH (no_turbo={t} epp={e})")
                }
                (Some(sv_core::policy::EppApplied::Error), _, _) => "MISMATCH".to_owned(),
                (None, _, _) => "missing (sv-epp has not recorded a run)".to_owned(),
            }
        ),
        format!("socket         {}", snapshot.socket.display()),
    ];
    // TASKS r138 S6: a policy FILE that cannot be used is a fact about the machine, not a
    // `--kv`-only detail. The turbo and auto-record errors used to be invisible here.
    for error in [
        &snapshot.control_error,
        &snapshot.intent_error,
        &snapshot.fan_source_error,
        &snapshot.turbo_error,
        &snapshot.auto_error,
    ]
    .into_iter()
    .flatten()
    {
        lines.push(format!("note           {error}"));
    }
    lines.join("\n")
}

/// Whether this request mutates the EC.
///
/// The match is exhaustive on purpose: a new [`Request`] variant will not compile until it
/// is classified here, so `--dry-run` cannot silently grow a write it does not cover.
#[must_use]
pub fn is_write(request: &Request) -> bool {
    match request {
        Request::Status
        | Request::State
        | Request::Snapshot
        | Request::StateTelemetry
        | Request::SnapshotLean
        | Request::PowerModes
        | Request::FanProfiles => false,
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

/// What `--dry-run` prints for a write command it did not send.
#[must_use]
pub fn format_dry_run(name: &str, args: &[String]) -> String {
    if args.is_empty() {
        format!("[dry-run] would send {name}")
    } else {
        format!("[dry-run] would send {name} {}", args.join(" "))
    }
}

/// The `--json` form of the same announcement.
#[must_use]
pub fn format_dry_run_json(name: &str, args: &[String]) -> String {
    serde_json::json!({
        "ok": true,
        "dry_run": true,
        "would_send": name,
        "args": args,
    })
    .to_string()
}

/// `sv --json pl`: a flat object, like `intent`/`mode`, not a reply envelope.
#[must_use]
pub fn format_pl_json(limits: Option<(u8, u8)>, pl_mode: Option<&str>, known: bool) -> String {
    // TASKS r67 T89: `mode` is ADDITIVE -- `pl1`/`pl2`/`known` keep their shapes, so an
    // existing consumer keeps working; `null` means "an executor that does not report it".
    let mode = pl_mode.map_or(serde_json::Value::Null, |mode| {
        serde_json::Value::String(mode.to_owned())
    });
    match limits {
        Some((pl1, pl2)) => {
            serde_json::json!({ "pl1": pl1, "pl2": pl2, "known": known, "mode": mode })
        }
        None => serde_json::json!({
            "pl1": serde_json::Value::Null,
            "pl2": serde_json::Value::Null,
            "known": known,
            "mode": mode
        }),
    }
    .to_string()
}

/// TASKS r89 T113: the three presets, in a fixed order. `(name, tier, curve)`.
pub const PRESETS: [(&str, &str, sv_core::Curve); 3] = [
    ("quiet", "balanced", sv_core::Curve::Quiet),
    ("cool", "balanced", sv_core::Curve::Cool),
    ("max", "performance", sv_core::Curve::Cool),
];

/// The `(tier, curve)` of one preset, or `None` for an unknown name.
#[must_use]
pub fn preset_spec(name: &str) -> Option<(&'static str, sv_core::Curve)> {
    PRESETS
        .iter()
        .find(|(candidate, _, _)| *candidate == name)
        .map(|(_, tier, curve)| (*tier, *curve))
}

/// The list printed by `sv preset` with no argument: the three presets and what is in force.
#[must_use]
pub fn preset_list(config: &GovernorConfig, socket: &std::path::Path, json: bool) -> String {
    let policy = sv_client::read_policy_snapshot(config);
    let claim = sv_client::snapshot::read_lean(socket, std::time::Duration::from_secs(2))
        .ok()
        .map(|snapshot| snapshot.claim().to_owned());
    let tier = policy.tier_read().name().unwrap_or("?");
    if json {
        let presets: Vec<serde_json::Value> = PRESETS
            .iter()
            .map(|(name, tier, curve)| {
                serde_json::json!({"preset": name, "tier": tier, "curve": curve.name()})
            })
            .collect();
        return serde_json::json!({
            "presets": presets,
            "current": {"tier": tier, "fan": claim},
        })
        .to_string();
    }
    let mut out = String::from("presets (tier + fan curve):\n");
    for (name, tier, curve) in PRESETS {
        out.push_str(&format!("    {name:<8}{tier:<14}{}\n", curve.name()));
    }
    out.push_str(&format!(
        "current: tier {tier}, fan {}\n",
        claim.as_deref().unwrap_or("unknown")
    ));
    out
}

/// TASKS r89 T113: apply one preset -- the fan curve FIRST (it is the executor write and the
/// step that can be refused), then the tier file. A refused curve leaves the tier untouched.
pub fn apply_preset(
    config: &GovernorConfig,
    socket: &std::path::Path,
    name: &str,
    tier: &str,
    curve: sv_core::Curve,
    json: bool,
    dry_run: bool,
) -> Result<String, CliError> {
    // Never write anything while the firmware owns the machine: the user would get a tier
    // that has no effect, and the curve write would be a surprise.
    let policy = sv_client::read_policy_snapshot(config);
    let control = policy.control.name();
    if control != "sv" {
        return Err(CliError::error(format!(
            "control is {control}; run: sudo sv firmware off first (nothing written)"
        )));
    }
    let steps = vec![
        format!("fan-profile {}", curve.name()),
        format!("tier {tier}"),
    ];
    if !dry_run {
        let outcome = sv_client::unix_client(socket).apply_profile(curve);
        if !outcome.ok {
            return Err(CliError::error(format!(
                "fan-profile {} was refused ({}); the tier was NOT written",
                curve.name(),
                outcome.warnings.join("; ")
            )));
        }
    }
    if !dry_run {
        set_tier(config, tier)?;
    }
    if json {
        return Ok(serde_json::json!({
            "preset": name,
            "tier": tier,
            "curve": curve.name(),
            "dry_run": dry_run,
            "steps": steps,
        })
        .to_string());
    }
    let mut out = String::new();
    for step in &steps {
        if dry_run {
            out.push_str(&format!("would run: {step}\n"));
        } else {
            out.push_str(&format!("{step} -> ok\n"));
        }
    }
    Ok(out.trim_end().to_owned())
}

/// TASKS r89 T112: the effective configuration, as `key value` lines (the shell form) or a
/// flat JSON object. Read-only: it never writes a file or touches the EC.
///
/// Key names match the INI where there is one (`vendor_perf`, `pl_per_tier`, …), so the output
/// can be compared with `grep` against `/etc/sv.conf`; `config` is the path that was read.
#[must_use]
pub fn format_config(config: &GovernorConfig, path: &std::path::Path, json: bool) -> String {
    let params = &config.params;
    let bootstrap: Vec<String> = params.bootstrap_at.iter().map(u64::to_string).collect();
    let mut entries: Vec<(&str, String)> = vec![
        ("config", path.display().to_string()),
        ("socket", config.socket.display().to_string()),
        ("intent_file", config.intent_file.display().to_string()),
        ("mode_file", config.mode_file.display().to_string()),
        ("turbo_file", config.turbo_file.display().to_string()),
        // TASKS r160 S1: the OTHER files the governor publishes/writes. Without these a
        // reader could not tell which heartbeat/publish paths the loaded config actually uses.
        // TASKS r163 S1: the path field stays a path (or "none"); the explanation lives in
        // its own key. The INI key is `heartbeat`, not `heartbeat_file`.
        (
            "heartbeat_file",
            config.heartbeat.as_deref().map_or_else(
                || "none".to_owned(),
                |path| path.display().to_string(),
            ),
        ),
        (
            "heartbeat_note",
            config.heartbeat.as_deref().map_or_else(
                || "not set in the loaded config; the running unit may pass --heartbeat (see sv doctor)".to_owned(),
                |path| format!("from the loaded config {}", path.display()),
            ),
        ),
        ("lever", crate::host::lever_path().display().to_string()),
        (
            "lever_dirty",
            crate::host::lever_dirty_path().display().to_string(),
        ),
        (
            "auto_tier_file",
            config.auto_tier_file.display().to_string(),
        ),
        (
            "fan_source_file",
            config.fan_source_file.display().to_string(),
        ),
        // TASKS r165 S3: the gate record is the sibling of fan-source; a reader must be able
        // to find it without guessing the fixed default path.
        (
            "fan_gate_file",
            config.fan_gate_file.display().to_string(),
        ),
        (
            "manual_fan_file",
            config.manual_fan_file.display().to_string(),
        ),
        ("dry_run", config.dry_run.to_string()),
        (
            "pl_watts",
            config
                .pl_watts
                .map_or_else(|| "none".to_owned(), |watts| watts.to_string()),
        ),
        ("pl_per_tier", config.pl_per_tier.to_string()),
        ("fan_continuous", config.fan_continuous.to_string()),
        ("vendor_perf", config.vendor_perf.to_string()),
        (
            "vendor_vr_fallback_c",
            config.vendor_vr_fallback_c.to_string(),
        ),
        (
            "vendor_min_busy_pct",
            config.vendor_min_busy_pct.to_string(),
        ),
        ("fan_target_c", config.fan_target_c.to_string()),
        (
            "fan_target_c_balanced",
            config.fan_target_c_balanced.to_string(),
        ),
        (
            "fan_target_c_performance",
            config.fan_target_c_performance.to_string(),
        ),
        ("fan_target_idle_c", config.fan_target_idle_c.to_string()),
        (
            "fan_idle_power_w",
            format!("{:.1}", config.fan_idle_power_w),
        ),
        (
            "fan_load_power_w",
            format!("{:.1}", config.fan_load_power_w),
        ),
        // TASKS r118 T195: the verdict needs the whole action line, not just the tier
        // targets, so a row is judged by the constants in force when it was sampled.
        ("fan_deadband_c", config.fan_deadband_c.to_string()),
        ("fan_die_target_c", config.fan_die_target_c.to_string()),
        ("fan_die_scale", config.fan_die_scale.to_string()),
        (
            "skin_gate_c",
            params
                .skin_gate_c
                .map_or_else(|| "none".to_owned(), |gate| gate.to_string()),
        ),
        ("skin_gate_hyst_c", params.skin_gate_hyst_c.to_string()),
        ("die_reflex_c", params.die_reflex_c.to_string()),
        ("gap_reset", params.gap_reset.to_string()),
        ("interval", params.interval.to_string()),
        ("bootstrap", bootstrap.join(",")),
    ];
    // TASKS r114 T177: `sv config` must show the parse warnings too (a non-default path
    // loses the sv-epp.path trigger). One `warnings` row keeps the `key value` contract.
    if !config.warnings.is_empty() {
        entries.push(("warnings", config.warnings.join(" | ")));
    }
    if json {
        let map: serde_json::Map<String, serde_json::Value> = entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), serde_json::Value::String(value)))
            .collect();
        return serde_json::Value::Object(map).to_string();
    }
    // TASKS r90 T116: pad every key to the LONGEST key plus one space. The old fixed 24 left
    // `fan_target_c_performance` (24 chars) glued to its value, so a `key value` parser read
    // the line as one field.
    let width = entries.iter().map(|(key, _)| key.len()).max().unwrap_or(0) + 1;
    entries
        .into_iter()
        .map(|(key, value)| format!("{key:<width$}{value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// TASKS r89 T112: a completion script generated from [`COMMANDS`], so it cannot lag behind
/// the CLI. Printed, never installed.
///
/// # Errors
/// The shell name is not bash/zsh/fish.
pub fn completions(shell: &str) -> Result<String, CliError> {
    use std::fmt::Write as _;
    let visible = || COMMANDS.iter().filter(|command| !command.hidden);
    let names = visible().map(|command| command.name).collect::<Vec<_>>();
    let list = names.join(" ");
    let mut out = String::new();
    match shell {
        "bash" => {
            out.push_str("# generated by `sv completions bash` -- do not edit\n_sv() {\n");
            out.push_str("    local cur=\"${COMP_WORDS[COMP_CWORD]}\"\n");
            out.push_str("    if [ \"$COMP_CWORD\" -eq 1 ]; then\n");
            let _ = writeln!(
                out,
                "        COMPREPLY=( $(compgen -W \"{list}\" -- \"$cur\") )"
            );
            out.push_str("        return 0\n    fi\n");
            out.push_str("    case \"${COMP_WORDS[1]}\" in\n");
            for command in visible() {
                let Some(choices) = subcommand_choices(command.name) else {
                    continue;
                };
                let _ = writeln!(out, "        {})", command.name);
                let _ = writeln!(
                    out,
                    "            COMPREPLY=( $(compgen -W \"{choices}\" -- \"$cur\") )"
                );
                out.push_str("            ;;\n");
            }
            out.push_str("        *) ;;\n    esac\n    return 0\n}\n");
            out.push_str("complete -F _sv sv\n");
        }
        "zsh" => {
            out.push_str("#compdef sv\n# generated by `sv completions zsh` -- do not edit\n");
            out.push_str("_sv() {\n    _arguments -C \\\n");
            for command in visible() {
                // A zsh `_arguments` description lives inside single quotes: an apostrophe
                // has to close the quote, escape itself and reopen (`'\''`). Deleting it
                // turned "the tray's status line" into "the trays status line".
                let summary = command.summary.replace('\'', "'\\''");
                let name = command.name;
                match subcommand_choices(name) {
                    Some(choices) => {
                        let _ = writeln!(out, "        '{name}:{summary}:({choices})' \\");
                    }
                    None => {
                        let _ = writeln!(out, "        '{name}:{summary}' \\");
                    }
                }
            }
            out.push_str("        '*::arg:->args'\n");
            let _ = writeln!(
                out,
                "    case $state in\n        args) _values 'arg' {list} ;;\n    esac"
            );
            out.push_str("}\n_sv \"$@\"\n");
        }
        "fish" => {
            out.push_str("# generated by `sv completions fish` -- do not edit\n");
            for command in visible() {
                let summary = command.summary.replace('"', "");
                let _ = writeln!(
                    out,
                    "complete -c sv -n __fish_use_subcommand -a {} -d \"{summary}\"",
                    command.name
                );
                if let Some(choices) = subcommand_choices(command.name) {
                    let _ = writeln!(
                        out,
                        "complete -c sv -n \"__fish_seen_subcommand_from {}\" -a \"{choices}\"",
                        command.name
                    );
                }
            }
        }
        other => {
            return Err(CliError::usage(format!(
                "completions takes bash|zsh|fish, not {other:?}"
            )));
        }
    }
    Ok(out)
}

/// The words a shell should offer after one command name (TASKS r89 T112).
fn subcommand_choices(name: &str) -> Option<&'static str> {
    match name {
        "tier" | "intent" => Some("auto power-saver balanced performance"),
        "firmware" | "mode" => Some("on off status"),
        "fan-profile" => Some("quiet cool list"),
        "autostart" => Some("on off status"),
        "preset" => Some("quiet cool max"),
        "completions" => Some("bash zsh fish"),
        _ => None,
    }
}

/// `sv --json fan-profile`: the claim in a flat object.
#[must_use]
pub fn format_fan_json(claim: &str) -> String {
    serde_json::json!({ "fan": claim }).to_string()
}

/// Wrap prose at `width` columns without splitting words.
pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if !current.is_empty() && current.len() + 1 + word.len() > width {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

// ---------------------------------------------------------------------------
// Request builders. Each one validates its own arguments; a bad invocation is a
// usage error and never reaches the executor.
// ---------------------------------------------------------------------------

pub fn pl_request(args: &[String]) -> Result<Request, CliError> {
    match args {
        [flag] if flag == "--reset" => Ok(Request::Reset),
        [flag] if flag == "--clear" => Ok(Request::ClearPowerLimits { curve: None }),
        [pl1] if !pl1.starts_with('-') => pl_limits(pl1, pl1),
        [pl1, pl2] if !pl1.starts_with('-') && !pl2.starts_with('-') => pl_limits(pl1, pl2),
        _ => Err(CliError::usage(
            "pl needs one or two wattages (3-20), --reset or --clear",
        )),
    }
}

/// Build a limit pair from two decimal strings, naming the offending value.
///
/// `PowerLimits::new` enforces the 3-20 W envelope and says which field broke it; the parse
/// errors below say which argument was not a number at all.
fn pl_limits(pl1: &str, pl2: &str) -> Result<Request, CliError> {
    let pl1: u8 = pl1
        .parse()
        .map_err(|_| CliError::usage(format!("PL1 must be an integer, got {pl1:?}")))?;
    let pl2: u8 = pl2
        .parse()
        .map_err(|_| CliError::usage(format!("PL2 must be an integer, got {pl2:?}")))?;
    let limits = PowerLimits::new(pl1, pl2).map_err(|err| CliError::usage(err.to_string()))?;
    Ok(Request::SetPowerLimits {
        pl1: limits.pl1(),
        pl2: limits.pl2(),
    })
}

pub fn fan_profile_request(args: &[String]) -> Result<Request, CliError> {
    let [value] = args else {
        return Err(CliError::usage("fan-profile needs quiet|cool"));
    };
    let name = match value.as_str() {
        "quiet" => Curve::Quiet,
        "cool" => Curve::Cool,
        other => {
            return Err(CliError::usage(format!(
                "unknown fan profile {other:?} (expected quiet|cool)"
            )));
        }
    };
    Ok(Request::SetFanProfile { name })
}

fn fan_speed_request(args: &[String]) -> Result<Request, CliError> {
    let [raw] = args else {
        return Err(CliError::usage("fan-speed needs 0-100"));
    };
    let value: u8 = raw
        .parse()
        .map_err(|_| CliError::usage(format!("fan-speed must be 0-100, got {raw:?}")))?;
    // `FanSpeed` is the contract's own validated type: an out-of-range value cannot be
    // represented, so the bound is structural rather than a check here.
    let value = FanSpeed::try_from(value).map_err(|err| CliError::usage(err.to_string()))?;
    Ok(Request::SetFanSpeed { value })
}

// ---------------------------------------------------------------------------
// Local commands: they read or write one policy file, never hardware.
// ---------------------------------------------------------------------------

/// Read or set the control mode (TASKS A).
///
/// # Errors
/// Usage error for a bad value; I/O error when the mode file cannot be written.
pub fn mode(config: &GovernorConfig, args: &[String], json: bool) -> Result<String, CliError> {
    let mode = match args {
        [] => {
            let read = classify_control(sv_client::paths::read_policy_state(&config.mode_file));
            match read.source {
                PolicySource::Missing => ControlMode::System,
                PolicySource::File => read.effective(),
                PolicySource::Invalid => {
                    return Err(CliError::error(
                        read.error.unwrap_or_else(|| "mode file invalid".to_owned()),
                    ));
                }
            }
        }
        [name] => {
            let mode = ControlMode::parse(name)
                .ok_or_else(|| CliError::usage(format!("mode must be system|sv, got {name:?}")))?;
            let mode = set_firmware(config, mode == ControlMode::System)?;
            if config.dry_run {
                return Ok(format_policy_dry_run(&config.mode_file, mode.name(), json));
            }
            mode
        }
        _ => return Err(CliError::usage("mode takes at most one value: system|sv")),
    };
    if json {
        Ok(serde_json::json!({ "mode": mode.name() }).to_string())
    } else {
        Ok(mode.name().to_owned())
    }
}

/// The ONE tier write (TASKS r44 T20): `sv tier`, the hidden `sv intent` and the interactive
/// menu all call this. A dry run writes nothing (the caller prints the would-be content).
///
/// # Errors
/// Usage error for a bad tier; I/O error when the intent file cannot be written.
pub fn set_tier(config: &GovernorConfig, name: &str) -> Result<Intent, CliError> {
    let parsed = Intent::parse(name).map_err(CliError::usage)?;
    if !config.dry_run {
        // r184 S1: a tier BOUNDARY crossing pins the turbo the old tier was effectively
        // applying. Read once, write once per click -- never on a governor tick.
        let snapshot = sv_client::read_policy_snapshot(config);
        let turbo_write =
            sv_core::policy::turbo_for_tier_change(snapshot.intent, parsed, &snapshot);
        write_policy_file(&config.intent_file, parsed.name()).map_err(|err| {
            CliError::error(format!(
                "writing the intent file {}: {err}",
                config.intent_file.display()
            ))
        })?;
        if let Some(turbo) = turbo_write {
            write_policy_file(&config.turbo_file, turbo.name()).map_err(|err| {
                CliError::error(format!(
                    "tier changed, but writing the turbo file {}: {err}",
                    config.turbo_file.display()
                ))
            })?;
        }
    }
    Ok(parsed)
}

/// The ONE "firmware controls it" switch (TASKS r44 T20): `on` = `mode system`, `off` =
/// `mode sv`. `sv firmware`, the hidden `sv mode` and the menu all call this.
///
/// # Errors
/// I/O error when the mode file cannot be written.
pub fn set_firmware(config: &GovernorConfig, on: bool) -> Result<ControlMode, CliError> {
    let mode = if on {
        ControlMode::System
    } else {
        ControlMode::Sv
    };
    if !config.dry_run {
        write_policy_file(&config.mode_file, mode.name()).map_err(|err| {
            CliError::error(format!(
                "writing the mode file {}: {err}",
                config.mode_file.display()
            ))
        })?;
    }
    Ok(mode)
}

/// `sv turbo [auto|on|off]` -- the user's turbo override (TASKS r98 T135).
///
/// With no argument it prints the EFFECTIVE policy: a missing file reads as `auto`, an
/// unreadable/unparsable one as `off (file invalid: ...)` (TASKS r114 T169). Setting
/// On a manual tier `on`/`off` works on battery (guarded by temperature) and a real AC edge
/// rewrites the tier/turbo defaults once (r187); an `auto` intent and an invalid file still
/// refuse. `mode=system` on
/// AC still allows `on`/`off` (sv keeps the turbo bit; TASKS r110 T156). `auto` is always
/// writable and is also how an invalid file is repaired.
///
/// # Errors
/// Usage for a bad value; `Refused` (exit 4) for a state that does not allow the change.
pub fn turbo(config: &GovernorConfig, args: &[String], json: bool) -> Result<String, CliError> {
    let snapshot = sv_client::read_policy_snapshot(config);
    let current = snapshot.turbo;
    let want = match args {
        [] => None,
        [one] => Some(
            sv_core::Turbo::parse(one).ok_or_else(|| CliError::usage("turbo takes auto|on|off"))?,
        ),
        _ => {
            return Err(CliError::usage(
                "turbo takes at most one value: auto|on|off",
            ));
        }
    };
    // r184 S1: `auto` is an internal auto-tier state, not a normal manual-tier option.
    // The one exception is repairing an invalid turbo file.
    if want == Some(sv_core::Turbo::Auto)
        && snapshot.turbo_source != sv_core::PolicySource::Invalid
        && matches!(snapshot.intent, sv_core::Intent::Manual(_))
    {
        return Err(CliError::refused(
            "tier auto is managed by sv; tiers 2-4 offer only on/off",
        ));
    }
    let Some(want) = want else {
        return Ok(if json {
            turbo_json(&snapshot)
        } else if snapshot.turbo_source == sv_core::PolicySource::Invalid {
            // `turbo_error` already reads `turbo file invalid: "of"`; prefixing it again
            // made the line stutter (TASKS r115 T184).
            let reason = snapshot
                .turbo_error
                .as_deref()
                .unwrap_or("turbo file invalid");
            format!("{} ({reason})", current.name())
        } else {
            let why = if snapshot.control_source == sv_core::PolicySource::Invalid {
                " (mode invalid: forced off)"
            } else if snapshot.on_ac == Some(false) {
                if snapshot.control == sv_core::ControlMode::Sv
                    && matches!(snapshot.intent, sv_core::Intent::Manual(_))
                {
                    " (battery: manual choice)"
                } else {
                    " (battery: forced off)"
                }
            } else if snapshot.on_ac.is_none() {
                " (power unknown)"
            } else if snapshot.control == sv_core::ControlMode::System {
                " (system: sv turbo)"
            } else if snapshot.intent == sv_core::Intent::Auto {
                " (sv manages: tier auto)"
            } else {
                ""
            };
            let guard = if snapshot.turbo_guard.is_allow() {
                String::new()
            } else {
                format!("; guard {}", snapshot.turbo_guard.name())
            };
            format!("{}{why}{guard}", current.name())
        });
    };
    if want != sv_core::Turbo::Auto {
        if snapshot.turbo_source == sv_core::PolicySource::Invalid {
            return Err(CliError::refused(
                "turbo file invalid: the turbo policy is forced off; write `auto` to repair it",
            ));
        }
        if snapshot.control_source == sv_core::PolicySource::Invalid {
            return Err(CliError::refused(
                "mode file invalid: turbo is forced off; set the mode again",
            ));
        }
        // TASKS r105 T145: on the auto tier sv manages turbo; manual pins only apply to
        // tiers 2-4. Check this BEFORE the battery branch so the reason names the tier.
        if snapshot.control == sv_core::ControlMode::Sv && snapshot.intent == sv_core::Intent::Auto
        {
            return Err(CliError::refused(
                "tier auto: sv manages turbo; pick tiers 2-4 to pin it",
            ));
        }
        match snapshot.on_ac {
            Some(true) => {}
            Some(false) => {
                // r186 S1: a manual tier under sv keeps the user's on/off choice on battery;
                // the in-memory turbo guard still decides whether `on` is actually applied.
                // mode=system keeps the old refusal.
                if !(snapshot.control == sv_core::ControlMode::Sv
                    && matches!(snapshot.intent, sv_core::Intent::Manual(_)))
                {
                    return Err(CliError::refused(
                        "battery: the lever is forced off; plug in first",
                    ));
                }
            }
            None => {
                return Err(CliError::refused(
                    "power state unknown: cannot change turbo safely",
                ));
            }
        }
    }
    if config.dry_run {
        return Ok(if json {
            let mut after = snapshot;
            after.turbo = want;
            after.turbo_source = sv_core::PolicySource::File;
            after.turbo_error = None;
            turbo_json(&after)
        } else {
            format_policy_dry_run(&config.turbo_file, want.name(), false)
        });
    }
    sv_client::policy::write_policy_file(&config.turbo_file, want.name()).map_err(|err| {
        CliError::error(format!(
            "writing the turbo file {}: {err}",
            config.turbo_file.display()
        ))
    })?;
    Ok(if json {
        // Report what is in force AFTER the write, not just the word we stored: with the
        // auto tier the stored request can be inert (TASKS r114 T169).
        turbo_json(&sv_client::read_policy_snapshot(config))
    } else {
        want.name().to_owned()
    })
}

/// The additive JSON shape for `sv turbo` (the old `turbo` key stays for compatibility).
fn turbo_json(snapshot: &sv_core::PolicySnapshot) -> String {
    serde_json::json!({
        "turbo": snapshot.turbo.name(),
        "effective": snapshot.effective_turbo().name(),
        "source": snapshot.turbo_source.as_str(),
        "error": snapshot.turbo_error,
        "no_turbo_guarded": snapshot.no_turbo_guarded(),
    })
    .to_string()
}

/// `sv tier [auto|power-saver|balanced|performance]` -- the primary name (TASKS r44 T20).
///
/// # Errors
/// Usage error for a bad value; I/O error when the intent file cannot be written.
pub fn tier(config: &GovernorConfig, args: &[String], json: bool) -> Result<String, CliError> {
    match args {
        [] => intent(config, &[], json),
        [name] => {
            let parsed = set_tier(config, name)?;
            if config.dry_run {
                return Ok(format_policy_dry_run(
                    &config.intent_file,
                    parsed.name(),
                    json,
                ));
            }
            if json {
                Ok(serde_json::json!({ "tier": parsed.name() }).to_string())
            } else {
                Ok(parsed.name().to_owned())
            }
        }
        _ => Err(CliError::usage(
            "tier takes at most one value: auto|power-saver|balanced|performance",
        )),
    }
}

/// `sv firmware [on|off|status]` -- the primary name for the mode file (TASKS r44 T20).
///
/// `on` = the firmware controls it (`mode system`), `off` = the closed loop (`mode sv`).
/// With no argument (or `status`) it prints `on`/`off`.
///
/// # Errors
/// Usage error for a bad value; I/O error when the mode file cannot be written/read.
pub fn firmware(config: &GovernorConfig, args: &[String], json: bool) -> Result<String, CliError> {
    let want = match args {
        [] => None,
        [one] if one == "status" => None,
        [one] if one == "on" => Some(true),
        [one] if one == "off" => Some(false),
        _ => return Err(CliError::usage("firmware takes on|off|status")),
    };
    let mode = match want {
        Some(on) => {
            let mode = set_firmware(config, on)?;
            if config.dry_run {
                return Ok(format_policy_dry_run(&config.mode_file, mode.name(), json));
            }
            mode
        }
        None => {
            let read = classify_control(sv_client::paths::read_policy_state(&config.mode_file));
            match read.source {
                PolicySource::Missing => ControlMode::System,
                PolicySource::File => read.effective(),
                PolicySource::Invalid => {
                    return Err(CliError::error(
                        read.error.unwrap_or_else(|| "mode file invalid".to_owned()),
                    ));
                }
            }
        }
    };
    let on = mode == ControlMode::System;
    if json {
        Ok(serde_json::json!({ "firmware": if on { "on" } else { "off" } }).to_string())
    } else {
        Ok(if on { "on" } else { "off" }.to_owned())
    }
}

/// Read or set the user's tier (TASKS T3; the hidden alias of `sv tier` since r44).
///
/// # Errors
/// Usage error for a bad tier; I/O error when the intent file cannot be written.
pub fn intent(config: &GovernorConfig, args: &[String], json: bool) -> Result<String, CliError> {
    let tier = match args {
        [] => {
            let read = classify_tier(sv_client::paths::read_policy_state(&config.intent_file));
            match read.source {
                PolicySource::Missing => Intent::Auto,
                PolicySource::File => read.effective(),
                PolicySource::Invalid => {
                    return Err(CliError::error(
                        read.error
                            .unwrap_or_else(|| "intent file invalid".to_owned()),
                    ));
                }
            }
        }
        [tier] => {
            let parsed = set_tier(config, tier)?;
            if config.dry_run {
                return Ok(format_policy_dry_run(
                    &config.intent_file,
                    parsed.name(),
                    json,
                ));
            }
            parsed
        }
        _ => {
            return Err(CliError::usage(
                "intent takes at most one value: auto|power-saver|balanced|performance",
            ));
        }
    };
    if json {
        // A flat object, deliberately: an agent asked for a value, not a reply envelope.
        Ok(serde_json::json!({ "intent": tier.name() }).to_string())
    } else {
        // The short wire name, the same one `--json`, the status field and PPD use. The
        // official display names stay ACCEPTED on input (`Spp::parse`), just not printed.
        Ok(tier.name().to_owned())
    }
}

/// What `--dry-run` prints for a policy file it did not write.
#[must_use]
pub fn format_policy_dry_run(path: &std::path::Path, value: &str, json: bool) -> String {
    if json {
        serde_json::json!({
            "ok": true,
            "dry_run": true,
            "path": path.display().to_string(),
            "value": value,
        })
        .to_string()
    } else {
        format!("[dry-run] would write {} = {value}", path.display())
    }
}

/// `CLOCK_BOOTTIME` in whole seconds (one reader, `sv-client`; TASKS C5).
use sv_client::state::uptime_seconds as read_uptime_seconds;

/// The kernel's random boot id (one reader, `sv-client`; TASKS C5).
use sv_client::state::boot_id as read_boot_id;

/// `sv fan-speed N` records a manual override here (2026-11-07 H3).
///
/// The content is for people and for the stale check: `boot_id` rejects a marker left over
/// from an earlier boot (BOOTTIME alone cannot: it restarts at zero but can overtake an old
/// stamp), and `boottime`/`unix` say when it was written. `0644` + no symlink follow is
/// [`write_policy_file`]'s hardening, which is why the marker reuses it.
///
/// # Errors
/// I/O error when the marker cannot be written; the caller warns but does not undo the fan
/// write that already landed.
pub fn write_manual_fan(path: &std::path::Path, speed: u8) -> std::io::Result<()> {
    // TASKS S13: never write a half-marker. Without either stamp the marker cannot be proven
    // to belong to this boot, and the classifier would (rightly) reject it anyway -- better to
    // fail here, where the human gets an error, than to leave a file that silently means
    // "not manual".
    let boottime = read_uptime_seconds().ok_or_else(|| {
        std::io::Error::other("cannot read /proc/uptime for the marker's boot time")
    })?;
    let boot_id = read_boot_id()
        .ok_or_else(|| std::io::Error::other("cannot read the kernel boot id for the marker"))?;
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let text = format!(
        "source=fan-speed\nspeed={speed}\nboottime={boottime}\nboot_id={boot_id}\nunix={unix}"
    );
    write_policy_file(path, &text)
}

/// Remove the manual marker, returning whether one was there. A missing file is success: the
/// intent is "no manual override".
///
/// # Errors
/// I/O error other than not-found (the caller warns; the fan state is unchanged).
pub fn clear_manual_fan(path: &std::path::Path) -> std::io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Classify the manual marker (round 22 S4): only a valid marker from the current boot counts.
///
/// Missing is not manual. An empty/malformed/unreadable marker is **not** manual either (the
/// governor keeps owning the fan; heat-safe), and the engine warns once. A marker from another
/// boot, or one with a future BOOTTIME, is simply stale — also not manual, no warning.
#[must_use]
pub fn manual_fan_active(path: &std::path::Path, now: u64) -> sv_core::ManualFan {
    sv_client::state::manual_fan(path, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use sv_client::policy::unique_suffix;
    use sv_core::Spp;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn tier(name: &str) -> TierRead {
        classify_tier(sv_core::PolicyRead::Value(name.to_owned()))
    }

    fn control(name: &str) -> ControlRead {
        classify_control(sv_core::PolicyRead::Value(name.to_owned()))
    }

    fn fan_source(value: Option<&str>) -> FanSourceRead {
        FanSourceRead {
            value: value.map(str::to_owned),
            duty: None,
            source: if value.is_some() {
                PolicySource::File
            } else {
                PolicySource::Missing
            },
            error: None,
        }
    }

    #[test]
    fn every_command_name_is_unique() {
        let mut seen = HashSet::new();
        for command in COMMANDS {
            assert!(seen.insert(command.name), "duplicate {}", command.name);
        }
    }

    /// The table is the only source of help, so a command that is runnable is documented.
    #[test]
    fn the_help_lists_every_visible_command() {
        let help = full_help();
        let lines: Vec<&str> = help.lines().map(str::trim_start).collect();
        for command in COMMANDS.iter().filter(|command| !command.hidden) {
            // Match a whole command row: the name followed by a space (its example) or the
            // end of the line. "on" must not be satisfied by "control".
            assert!(
                lines.iter().any(|line| {
                    *line == command.name
                        || line
                            .strip_prefix(command.name)
                            .is_some_and(|rest| rest.starts_with(' '))
                }),
                "{} is missing from the help",
                command.name
            );
        }
        assert!(help.contains("3  executor unreachable"));
        assert!(help.contains("4  refused"));
    }

    /// One command, one line: a wrapped row (the old `pl`) would silently lose its summary.
    #[test]
    fn every_command_row_is_one_line_with_its_summary() {
        let help = full_help();
        for command in COMMANDS.iter().filter(|command| !command.hidden) {
            let row = help
                .lines()
                .find(|line| {
                    line.trim_start().starts_with(&format!("{} ", command.name))
                        || line.trim_start() == command.name
                })
                .unwrap_or_else(|| panic!("{} has no row", command.name));
            assert!(
                row.contains(short_summary(command)),
                "{} is split across lines",
                command.name
            );
        }
    }

    /// TASKS S4 (F7): `power` is a RAPL rate averaged over the gap since the previous sample.
    /// A short gap is "now"; a long one (after a suspend, or nobody polling) must say so.
    #[test]
    fn the_power_line_says_how_long_it_averaged() {
        let render = |window: Option<f64>| {
            let raw = serde_json::json!({
                "reply": "status",
                "mode": "live",
                "authoritative": true,
                "ppd": null,
                "ppd_error": null,
                "fan": "auto:quiet",
                "profile_config": {},
                "limits": null,
                "limits_known": true,
                "power_mode": null,
                "power_watts": 3.4,
                "power_window_s": window,
                "effective_tier": "balanced",
            })
            .to_string();
            let status: Reply = serde_json::from_str(&raw).expect("a status reply");
            let text = format_status(
                &status,
                None,
                &TierRead::default(),
                &FanSourceRead::default(),
                &control("sv"),
                None,
                None,
                &sv_client::ppd::PpdRead::default(),
            )
            .expect("status renders");
            text.lines()
                .find(|line| line.starts_with("power"))
                .unwrap_or_default()
                .to_owned()
        };
        assert_eq!(render(Some(5.0)), "power    3.4 W");
        assert_eq!(render(None), "power    3.4 W");
        // Eight minutes is an average, not an instant.
        assert_eq!(render(Some(480.0)), "power    3.4 W (avg 480 s)");
        for window in [Some(5.0), Some(480.0)] {
            assert!(render(window).len() <= 80, "{}", render(window));
        }
    }

    /// TASKS r95 T126: a `cpu` line, and no digit glued to a unit (`1.4W`, `29.1C`, `480s`).
    #[test]
    fn the_status_has_a_cpu_line_and_no_glued_units() {
        let render = |cpu| {
            format_status_with_cpu(
                &status_reply(),
                None,
                &TierRead::default(),
                &FanSourceRead::default(),
                &control("sv"),
                Some(1.4),
                Some(25),
                Some("idle"),
                &sv_client::ppd::PpdRead::default(),
                cpu,
            )
            .expect("status renders")
        };
        assert!(
            render(Some(33)).contains("cpu      33 °C (sysfs)"),
            "{}",
            render(Some(33))
        );
        assert!(
            render(None).contains("cpu      unavailable"),
            "{}",
            render(None)
        );
        for line in render(Some(33)).lines() {
            let bytes = line.as_bytes();
            for i in 0..bytes.len().saturating_sub(1) {
                let glued = bytes[i].is_ascii_digit()
                    && matches!(bytes[i + 1], b'W' | b'C' | b's')
                    && (i + 2 == bytes.len() || bytes[i + 2] == b' ');
                assert!(!glued, "unit glued to a number: {line:?}");
            }
        }
    }

    /// TASKS r95 T126: `sv help sv-tray` is a real page, not an unknown-command error.
    #[test]
    fn the_tray_has_a_help_entry() {
        let help = help_for(Some("sv-tray"), false).expect("tray help");
        assert!(help.contains("autostart"), "{help}");
    }

    /// The status help must name the REAL default intent (`auto` since round 33 S3), not the
    /// old `balanced` (TASKS S3/F5).
    #[test]
    fn the_status_help_names_the_real_default_intent() {
        let help = help_for(Some("status"), false).expect("status help");
        assert!(help.contains("tier auto"), "{help}");
        assert!(!help.contains("tier balanced"), "{help}");
    }

    /// r199 C9: the r196 top layout is ~58 lines, so the bound is 60 (not "one 80x40 screen").
    #[test]
    fn the_short_help_stays_bounded() {
        let help = full_help();
        assert!(help.lines().count() <= 60, "{} lines", help.lines().count());
        let widest = help
            .lines()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        assert!(widest <= 80, "widest line is {widest} columns");
    }

    /// TASKS r102 T136: the short page lists the menu keys, inside 80 columns.
    #[test]
    fn the_short_help_lists_the_menu_keys() {
        let help = full_help();
        for needle in [
            "1-4  tier",
            "t    tray",
            "r    turbo",
            "f  firmware",
            "d  details",
            "q  quit",
        ] {
            assert!(help.contains(needle), "missing {needle:?} in\n{help}");
        }
        assert!(
            help.lines().all(|line| line.chars().count() <= 80),
            "a short-help line is wider than 80"
        );
    }

    /// The short page is one table with one detail column: the old grid + example block was
    /// two alignments on one screen and repeated the same five invocations.
    #[test]
    fn the_short_help_is_one_table_with_one_detail_column() {
        let help = full_help();
        assert!(help.lines().count() <= 60, "{} lines", help.lines().count());
        assert!(
            !help
                .lines()
                .any(|line| line.starts_with("    sv ") || line.starts_with("    sudo sv")),
            "an example block is still on the short page"
        );
        for command in COMMANDS.iter().filter(|command| !command.hidden) {
            let row = help
                .lines()
                .find(|line| {
                    line.trim_start().starts_with(&format!("{} ", command.name))
                        || line.trim_start() == command.name
                })
                .unwrap_or_else(|| panic!("{} has no row", command.name));
            assert_eq!(
                row.find(short_summary(command)),
                Some(4 + table_width(false)),
                "{}: {row:?}",
                command.name
            );
        }
    }

    /// Group titles are plain upper-case words: no parenthesised explanations.
    #[test]
    fn group_titles_are_short_and_plain() {
        let help = full_help();
        for group in Group::ALL {
            let title = group.title();
            assert!(
                !title.contains('(') && !title.contains(')'),
                "group title {title:?} carries an explanation"
            );
            let has_rows = COMMANDS
                .iter()
                .any(|command| !command.hidden && command.group == *group);
            if has_rows {
                assert!(help.contains(title), "missing group {title:?}");
            }
        }
    }

    /// `--all` is a superset: every section the short page dropped is still reachable.
    #[test]
    fn the_all_page_keeps_the_long_sections() {
        let short = full_help();
        let long = full_help_all();
        for needle in [
            "sv pl 10",
            "EPP / PPD",
            r#"{"firmware":"on"}"#,
            "3  executor unreachable",
            "not an EC read-back",
        ] {
            assert!(long.contains(needle), "--all lost {needle:?}");
        }
        assert!(
            long.len() >= 4364,
            "--all is only {} bytes, shorter than the old page",
            long.len()
        );
        assert!(long.len() > short.len());
    }

    /// The short page may not advertise a command the dispatcher does not handle. Every name
    /// it prints is either a table row or one of the fixed tail/example lines.
    #[test]
    fn the_help_lists_nothing_that_is_not_a_command() {
        let help = full_help();
        let allowed: HashSet<&str> = COMMANDS
            .iter()
            .map(|command| command.name)
            .chain(["sv", "sv-tray", "sudo", "Usage", "exit", "more:"])
            .collect();
        for line in help.lines() {
            if !line.starts_with("    ") {
                continue;
            }
            let token = line.split_whitespace().next().unwrap_or("");
            assert!(
                allowed.contains(token),
                "the help lists {token:?}, which is not a command"
            );
        }
    }

    /// TASKS r65 T68: the help is for users, so no internal task number may leak into it.
    #[test]
    fn the_help_carries_no_internal_task_numbers() {
        for page in [full_help(), full_help_all()] {
            assert!(
                !page.contains("TASKS "),
                "an internal task id leaked: {page}"
            );
        }
        for command in COMMANDS {
            let help = command_help(command);
            assert!(
                !help.contains("TASKS "),
                "{} carries an internal task id",
                command.name
            );
        }
    }

    /// `sv doctor` is implemented now, so the help must list it (inverted from the round
    /// where it was still a plan: a help that hid a real command would be the same lie).
    /// TASKS r44 T22: the three new visible names, `sensors` back in TELEMETRY, the tray
    /// hint in META, and `intent`/`mode` only in the HIDDEN block.
    #[test]
    fn the_r44_help_lists_the_new_names() {
        let short = full_help();
        for needle in ["overview", "tier auto", "firmware on", "sensors", "sv-tray"] {
            assert!(short.contains(needle), "short help lost {needle:?}");
        }
        let long = full_help_all();
        for needle in [
            "overview",
            "tier [auto",
            "firmware [on",
            "--status|--show|--hide|--quit|autostart",
        ] {
            assert!(long.contains(needle), "--all lost {needle:?}");
        }
        assert!(matches!(
            find("overview").expect("overview row").action,
            Action::Overview
        ));
        assert!(
            help_for(Some("overview"), false)
                .expect("overview help")
                .contains("arrow keys do not work")
        );
        assert!(
            help_for(Some("firmware"), false)
                .expect("firmware help")
                .contains("由固件管理")
        );
        for alias in ["intent", "mode"] {
            assert!(
                !short
                    .lines()
                    .any(|line| line.trim_start().starts_with(alias)),
                "{alias} is a hidden alias"
            );
            assert!(
                help_for(Some(alias), false).is_ok(),
                "{alias} must still run"
            );
        }
    }

    #[test]
    fn the_help_lists_doctor() {
        let help = full_help();
        assert!(
            help.contains("doctor"),
            "the short help must list `sv doctor`"
        );
        assert_eq!(
            help.lines()
                .filter(|line| line.trim_start().starts_with("doctor "))
                .count(),
            1
        );
        assert!(
            help_for(Some("doctor"), false)
                .expect("doctor help")
                .contains("check the stack end to end")
        );
        assert_eq!(find("doctor").expect("doctor row").group, Group::Telemetry);
    }

    /// Every `Command` with arguments must show a real example in the short help.
    #[test]
    fn every_command_with_arguments_has_a_real_example() {
        for command in COMMANDS.iter().filter(|command| !command.hidden) {
            if command.args.is_empty() {
                assert_eq!(example_args(command.name), "", "{}", command.name);
            } else {
                assert!(
                    !example_args(command.name).is_empty(),
                    "{} needs an example",
                    command.name
                );
            }
        }
    }

    /// Every `Action` variant has at least one row. If a variant is added without a row this
    /// fails to compile or fails here, instead of producing a command nobody can reach.
    #[test]
    fn every_action_has_a_row() {
        fn has(action: fn(&Action) -> bool) -> bool {
            COMMANDS.iter().any(|command| action(&command.action))
        }
        assert!(has(|action| matches!(action, Action::Daemon)));
        assert!(has(|action| matches!(action, Action::Request(_))));
        assert!(has(|action| matches!(action, Action::Overview)));
        assert!(has(|action| matches!(action, Action::Status)));
        assert!(has(|action| matches!(action, Action::Pl)));
        assert!(has(|action| matches!(action, Action::FanProfile)));
        assert!(has(|action| matches!(action, Action::Sensors)));
        assert!(has(|action| matches!(action, Action::Doctor)));
        assert!(has(|action| matches!(action, Action::Intent)));
        assert!(has(|action| matches!(action, Action::Mode)));
        assert!(has(|action| matches!(action, Action::Stop)));
        assert!(has(|action| matches!(action, Action::Start)));
        assert!(has(|action| matches!(action, Action::Autostart)));
        assert!(has(|action| matches!(action, Action::Restore)));
        assert!(has(|action| matches!(action, Action::Help)));
    }

    #[test]
    fn the_help_is_grouped_and_keeps_the_claim_caveat() {
        let help = full_help();
        for group in Group::ALL {
            let has_rows = COMMANDS
                .iter()
                .any(|command| !command.hidden && command.group == *group);
            if has_rows {
                assert!(
                    help.contains(group.title()),
                    "missing group header {:?}",
                    group.title()
                );
            }
        }
        // This sentence is part of the contract: fan-profile is a claim, never an EC fact.
        // The short page compresses it, the long page and `sv help fan-profile` keep it whole.
        for page in [full_help(), full_help_all()] {
            let flat = page.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                flat.contains("the executor's CLAIM, not an EC read-back")
                    || flat.contains("read the claim, or pick quiet/cool"),
                "the claim caveat vanished"
            );
        }
        let flat = full_help_all()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(flat.contains("the executor's CLAIM, not an EC read-back"));
    }

    /// The 2026-11-07 subtraction, the r41 probe and r44: `intent`/`mode` are now hidden
    /// aliases (the tray's words are the primary names), `sensors` is documented again, and
    /// the deleted aliases are really gone.
    #[test]
    fn only_sensors_daemon_and_probe_are_hidden_and_the_old_aliases_are_gone() {
        let hidden: Vec<&str> = COMMANDS
            .iter()
            .filter(|command| command.hidden)
            .map(|command| command.name)
            .collect();
        assert_eq!(hidden, ["intent", "mode", "daemon", "probe"]);
        assert_eq!(
            COMMANDS.iter().filter(|command| !command.hidden).count(),
            19,
            "the short help has 19 visible commands (r98 added turbo)"
        );
        let all = full_help_all();
        assert!(all.contains("HIDDEN (still runnable)"), "{all}");
        for name in ["intent", "mode", "daemon", "probe"] {
            assert!(all.contains(name), "sv help --all must list {name}");
        }
        assert!(!full_help().contains("intent"), "intent is a hidden alias");
        assert!(!full_help().contains("mode"), "mode is a hidden alias");
        for name in [
            "defaults",
            "power-modes",
            "fan-profiles",
            "fan-curves",
            "resume",
            "reset",
            "version",
            "run",
        ] {
            assert!(find(name).is_none(), "{name} must be gone");
        }
        assert!(find("fan-profile").is_some());
    }

    /// B3: the two commands where the vocabulary is confusing carry the same three notes.
    #[test]
    fn off_and_mode_help_explain_the_switches_and_the_exact_spelling() {
        for name in ["off", "mode"] {
            let help = help_for(Some(name), false).expect("command help");
            for needle in ["THE FOUR \"OFF\" SWITCHES", "TIER NAMES", "MODE IS EXACT"] {
                assert!(
                    help.contains(needle),
                    "{name} help lost {needle:?}:\n{help}"
                );
            }
            assert!(
                help.contains("sv mode sys"),
                "{name} help lost the exact-mode note"
            );
        }
    }

    #[test]
    fn the_read_only_forms_say_what_they_read() {
        assert_eq!(format_pl(Some((10, 10)), Some("envelope"), true), "10/10 W");
        // TASKS r67 T89: the regime is part of the fact.
        assert_eq!(format_pl(None, Some("vendor"), true), "vendor (0xFF)");
        assert_eq!(
            format_pl(None, Some("none"), true),
            "firmware eco table (~10 W, custom cap cleared)"
        );
        // An old executor (no `pl_mode`) keeps the old wording.
        assert_eq!(format_pl(None, None, true), "firmware default");
        assert_eq!(format_pl(None, None, false), "unknown (not confirmed)");
    }

    fn table(pairs: &[(&str, &str)]) -> Reply {
        Reply::Table {
            entries: pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn status_reply() -> Reply {
        serde_json::from_str(
            r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,
                "ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,
                "power_mode":null,"power_watts":null,"effective_tier":null}"#,
        )
        .expect("a status reply")
    }

    /// The two-column table is the human face of `fan-profile list`.
    #[test]
    fn a_table_renders_as_two_aligned_columns() {
        let rendered = format_reply(&table(&[
            ("perf", "power limits unlocked, DPTF disabled"),
            ("eco", "DPTF power limits active"),
        ]))
        .expect("a table is human readable");
        assert_eq!(
            rendered,
            "eco   DPTF power limits active\nperf  power limits unlocked, DPTF disabled"
        );
        // The transport tag never leaks into the human rendering.
        assert!(!rendered.contains("reply"));
        assert!(!rendered.contains('{'));

        // The key column follows the longest key, not a fixed width.
        let wide = format_reply(&table(&[("a", "one"), ("longer", "two")])).expect("a table");
        assert_eq!(wide, "a       one\nlonger  two");
    }

    #[test]
    fn an_empty_table_says_none() {
        assert_eq!(format_reply(&table(&[])).as_deref(), Some("(none)"));
    }

    #[test]
    fn an_ack_is_one_line_ok() {
        let rendered = format_reply(&Reply::Ack).expect("an ack");
        // `println!` adds the newline; the rendered text itself carries no trailing space.
        assert_eq!(format!("{rendered}\n"), "ok\n");
    }

    #[test]
    fn a_shadow_plan_lists_what_it_would_have_written() {
        let rendered = format_reply(&Reply::Shadow {
            planned: vec!["a".to_owned(), "b".to_owned()],
        })
        .expect("a shadow plan");
        assert_eq!(rendered.lines().count(), 3);
        assert!(rendered.starts_with("shadow (not executed):"));
        assert!(rendered.contains("\n  - a\n  - b"));
    }

    /// These replies have no human form: `sensors` is the JSON telemetry contract, refusals go
    /// to stderr with exit 4. `status` is rendered by [`format_status`] instead (it needs the
    /// extra `state` round trip).
    #[test]
    fn replies_without_a_human_form_stay_json() {
        for reply in [
            Reply::State {
                state: sv_ipc::EcState::default(),
            },
            Reply::Refused {
                note: "no".to_owned(),
            },
        ] {
            assert!(format_reply(&reply).is_none());
        }
        assert!(format_reply(&status_reply()).is_none());
        assert!(
            format_status(
                &status_reply(),
                None,
                &TierRead::default(),
                &FanSourceRead::default(),
                &ControlRead::default(),
                None,
                None,
                &sv_client::ppd::PpdRead::default(),
            )
            .is_some()
        );
    }

    #[test]
    fn the_read_only_json_forms_are_flat_objects() {
        // TASKS r67 T89: `mode` is additive; the three old keys keep their exact shapes.
        assert_eq!(
            format_pl_json(Some((10, 10)), Some("envelope"), true),
            r#"{"known":true,"mode":"envelope","pl1":10,"pl2":10}"#
        );
        assert_eq!(
            format_pl_json(None, Some("none"), true),
            r#"{"known":true,"mode":"none","pl1":null,"pl2":null}"#
        );
        assert_eq!(
            format_pl_json(None, Some("vendor"), true),
            r#"{"known":true,"mode":"vendor","pl1":null,"pl2":null}"#
        );
        // An old executor: the key is present and null (never absent, never guessed).
        assert_eq!(
            format_pl_json(None, None, false),
            r#"{"known":false,"mode":null,"pl1":null,"pl2":null}"#
        );
        assert_eq!(format_fan_json("auto:quiet"), r#"{"fan":"auto:quiet"}"#);
    }

    /// A status reply with the PL half spelled out, for the grammar cross-check.
    fn status_with_pl(limits: Option<(u8, u8)>, pl_mode: Option<&str>, known: bool) -> Reply {
        let limits = limits.map_or(
            serde_json::Value::Null,
            |(pl1, pl2)| serde_json::json!({ "pl1": pl1, "pl2": pl2 }),
        );
        let pl_mode = pl_mode.map_or(serde_json::Value::Null, |mode| {
            serde_json::Value::String(mode.to_owned())
        });
        serde_json::from_str(
            &serde_json::json!({
                "reply": "status", "mode": "live", "authoritative": true,
                "ppd": null, "ppd_error": null, "fan": "auto:quiet", "profile_config": {},
                "limits": limits, "limits_known": known, "pl_mode": pl_mode,
                "power_mode": null, "power_watts": null, "effective_tier": null
            })
            .to_string(),
        )
        .expect("a status reply")
    }

    /// TASKS r67 T89: `sv pl` and `sv status` must print the SAME PL wording for the same
    /// reply -- the matrix is the whole truth table, including the old-executor fallback.
    #[test]
    fn sv_pl_and_sv_status_share_one_pl_grammar() {
        for (limits, mode, known) in [
            (Some((10, 10)), Some("envelope"), true),
            (None, Some("vendor"), true),
            (None, Some("none"), true),
            (None, None, false),
            (None, None, true),
        ] {
            let expected = format_pl(limits, mode, known);
            let text = format_status(
                &status_with_pl(limits, mode, known),
                None,
                &TierRead::default(),
                &FanSourceRead::default(),
                &ControlRead::default(),
                None,
                None,
                &sv_client::ppd::PpdRead::default(),
            )
            .expect("a status reply renders");
            let line = text
                .lines()
                .find(|line| line.starts_with("PL"))
                .unwrap_or_else(|| panic!("no PL line in {text:?}"));
            assert_eq!(
                line.trim_start_matches("PL").trim(),
                expected,
                "sv pl and sv status disagree for ({limits:?}, {mode:?}, {known})"
            );
        }
    }

    /// TASKS r89 T112: `sv config` prints what the loaded file says, including its path.
    #[test]
    fn config_prints_the_effective_values_and_the_path() {
        let dir =
            std::env::temp_dir().join(format!("sv-config-{}", sv_client::policy::unique_suffix()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("sv.conf");
        std::fs::write(
            &path,
            "[governor]\npl_per_tier = true\nvendor_perf = true\nvendor_min_busy_pct = 70\n\
             interval = 7\n",
        )
        .expect("config");
        let config = crate::config::load(&path);
        let text = format_config(&config, &path, false);
        let value = |key: &str| {
            text.lines()
                .find(|line| line.starts_with(key) && line[key.len()..].starts_with(' '))
                .map(|line| line[key.len()..].trim().to_owned())
        };
        assert_eq!(
            value("config").as_deref(),
            Some(path.display().to_string().as_str())
        );
        assert_eq!(value("heartbeat_file").as_deref(), Some("none"));
        assert!(
            value("heartbeat_note")
                .unwrap_or_default()
                .contains("not set"),
            "{text}"
        );
        assert!(!text.contains("running unit passes"), "{text}");
        assert_eq!(value("pl_per_tier").as_deref(), Some("true"));
        assert_eq!(value("vendor_perf").as_deref(), Some("true"));
        assert_eq!(value("vendor_min_busy_pct").as_deref(), Some("70"));
        assert_eq!(value("interval").as_deref(), Some("7"));
        assert!(value("socket").is_some(), "{text}");
        for key in [
            "heartbeat_file",
            "heartbeat_note",
            "lever",
            "lever_dirty",
            "auto_tier_file",
            "fan_source_file",
            "fan_gate_file",
            "manual_fan_file",
        ] {
            assert!(value(key).is_some(), "missing {key} in {text}");
        }
        assert_eq!(
            value("fan_gate_file").as_deref(),
            Some(config.fan_gate_file.display().to_string().as_str())
        );

        // TASKS r90 T116: EVERY line is `key` + at least one space + value. The longest key
        // (`fan_target_c_performance`) used to swallow its separator.
        for line in text.lines() {
            let key_len = line
                .find(' ')
                .unwrap_or_else(|| panic!("no separator in {line:?}"));
            assert!(key_len > 0, "empty key in {line:?}");
            assert!(
                line.chars().nth(key_len) == Some(' '),
                "the character after the key must be a space: {line:?}"
            );
        }
        let fan_line = text
            .lines()
            .find(|line| line.starts_with("fan_target_c_performance"))
            .expect("the longest key is present");
        assert!(
            fan_line.starts_with("fan_target_c_performance "),
            "{fan_line:?}"
        );

        let json = format_config(&config, &path, true);
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(parsed["vendor_min_busy_pct"], "70");
        assert_eq!(parsed["heartbeat_file"], "none");
        assert_eq!(
            parsed["fan_gate_file"],
            config.fan_gate_file.display().to_string()
        );
        assert!(
            parsed["heartbeat_note"]
                .as_str()
                .unwrap_or("")
                .contains("not set")
        );
        assert_eq!(parsed["config"], path.display().to_string());
        // TASKS r163 S1: the INI key is `heartbeat`, not the output row name.
        std::fs::write(&path, "[governor]\nheartbeat = /tmp/x\n").expect("config");
        let loaded = crate::config::load(&path);
        let text = format_config(&loaded, &path, false);
        assert_eq!(value_of(&text, "heartbeat_file").as_deref(), Some("/tmp/x"));
        assert!(
            value_of(&text, "heartbeat_note")
                .unwrap_or_default()
                .contains("from the loaded config /tmp/x"),
            "{text}"
        );
        std::fs::write(&path, "[governor]\nheartbeat_file = /tmp/x\n").expect("config");
        let wrong = crate::config::load(&path);
        assert!(
            wrong
                .warnings
                .iter()
                .any(|warning| warning.contains("heartbeat_file")),
            "{:?}",
            wrong.warnings
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same `key value` lookup as the test above, free-standing for the heartbeat case.
    fn value_of(text: &str, key: &str) -> Option<String> {
        text.lines()
            .find(|line| line.starts_with(key) && line[key.len()..].starts_with(' '))
            .map(|line| line[key.len()..].trim().to_owned())
    }

    /// TASKS r89 T112: the completion script lists every visible command and is valid bash.
    #[test]
    fn completions_cover_every_command() {
        let bash = completions("bash").expect("bash");
        for command in COMMANDS.iter().filter(|command| !command.hidden) {
            assert!(bash.contains(command.name), "{} missing", command.name);
        }
        let dir = std::env::temp_dir().join(format!(
            "sv-completions-{}",
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("sv.bash");
        std::fs::write(&path, &bash).expect("write");
        let status = std::process::Command::new("bash")
            .arg("-n")
            .arg(&path)
            .status()
            .expect("bash -n");
        assert!(status.success(), "bash -n rejected the script:\n{bash}");
        let _ = std::fs::remove_dir_all(&dir);

        let zsh = completions("zsh").expect("zsh");
        assert!(zsh.contains("#compdef sv"));
        assert!(
            zsh.contains("the tray'\\''s status line"),
            "the apostrophe must be escaped, not deleted:\n{zsh}"
        );
        assert!(
            !zsh.contains("the trays"),
            "apostrophes are not deleted:\n{zsh}"
        );
        assert!(
            completions("fish")
                .expect("fish")
                .contains("complete -c sv")
        );
        assert!(completions("csh").is_err());
    }

    /// TASKS r89 T113: the three presets are fixed.
    #[test]
    fn preset_maps_the_three_names() {
        assert_eq!(
            preset_spec("quiet"),
            Some(("balanced", sv_core::Curve::Quiet))
        );
        assert_eq!(
            preset_spec("cool"),
            Some(("balanced", sv_core::Curve::Cool))
        );
        assert_eq!(
            preset_spec("max"),
            Some(("performance", sv_core::Curve::Cool))
        );
        assert_eq!(preset_spec("turbo"), None);
    }

    /// A fake executor for the preset tests: records requests, answers `Status` and (unless
    /// refused) `Ack`. `probe` runs on every SetFanProfile, before answering -- that is how
    /// the test proves the fan write comes FIRST.
    fn serve_preset(
        socket: &std::path::Path,
        refuse_fan: bool,
        probe: impl Fn() + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::os::unix::net::UnixListener::bind(socket).expect("bind");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let Ok(reader) = stream.try_clone() else {
                    continue;
                };
                let mut line = String::new();
                let _ = BufReader::new(reader).read_line(&mut line);
                if line.contains("set-fan-profile") {
                    probe();
                }
                let reply = if line.contains("set-fan-profile") && refuse_fan {
                    r#"{"reply":"refused","note":"test refusal"}"#
                } else if line.contains(r#""command":"status""#) {
                    r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,"ppd_error":null,"fan":"auto:cool","profile_config":{},"limits":null,"limits_known":true,"pl_mode":"none","power_mode":null,"power_watts":null,"power_window_s":null,"effective_tier":"balanced"}"#
                } else {
                    r#"{"reply":"ack"}"#
                };
                let _ = writeln!(stream, "{reply}");
            }
        })
    }

    fn preset_config(dir: &std::path::Path) -> sv_core::GovernorConfig {
        sv_core::GovernorConfig {
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            socket: dir.join("control.sock"),
            fan_source_file: dir.join("fan-source"),
            fan_gate_file: dir.join("fan-gate"),
            auto_tier_file: dir.join("auto-tier"),
            manual_fan_file: dir.join("manual-fan"),
            heartbeat: None,
            ..sv_core::GovernorConfig::default()
        }
    }

    /// TASKS r89 T113: the curve is written first, then the tier file; `system` refuses.
    #[test]
    fn preset_writes_the_curve_before_the_tier_and_refuses_under_firmware() {
        let dir =
            std::env::temp_dir().join(format!("sv-preset-{}", sv_client::policy::unique_suffix()));
        std::fs::create_dir_all(&dir).expect("dir");
        let config = preset_config(&dir);
        std::fs::write(&config.mode_file, "sv\n").expect("mode");
        std::fs::write(&config.intent_file, "auto\n").expect("tier");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let probe_path = config.intent_file.clone();
        let log = std::sync::Arc::clone(&seen);
        let server = serve_preset(&config.socket, false, move || {
            // What the tier file said WHEN the fan request arrived.
            log.lock()
                .expect("lock")
                .push(std::fs::read_to_string(&probe_path).unwrap_or_default());
        });
        apply_preset(
            &config,
            &config.socket,
            "quiet",
            "balanced",
            sv_core::Curve::Quiet,
            false,
            false,
        )
        .expect("preset applies");
        drop(server);
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).expect("tier"),
            "balanced\n"
        );
        assert_eq!(
            seen.lock().expect("lock").as_slice(),
            ["auto\n".to_owned()],
            "the fan write must happen BEFORE the tier file is touched"
        );

        // `system` refuses and writes nothing.
        std::fs::write(&config.mode_file, "system\n").expect("mode");
        std::fs::write(&config.intent_file, "auto\n").expect("tier");
        let err = apply_preset(
            &config,
            &config.socket,
            "max",
            "performance",
            sv_core::Curve::Cool,
            false,
            false,
        )
        .expect_err("firmware owns the machine");
        assert!(err.to_string().contains("sudo sv firmware off"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).expect("tier"),
            "auto\n"
        );

        // A refused curve leaves the tier alone. (A NEW socket path: the first fake server is
        // still accepting on the old one, and two listeners cannot share a path.)
        std::fs::write(&config.mode_file, "sv\n").expect("mode");
        let refused_socket = dir.join("control2.sock");
        let server = serve_preset(&refused_socket, true, || {});
        let err = apply_preset(
            &config,
            &refused_socket,
            "max",
            "performance",
            sv_core::Curve::Cool,
            false,
            false,
        )
        .expect_err("the fan write is refused");
        drop(server);
        assert!(err.to_string().contains("was refused"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).expect("tier"),
            "auto\n",
            "a refused curve must not write the tier"
        );

        // Dry run: no write at all.
        let json = apply_preset(
            &config,
            &config.socket,
            "cool",
            "balanced",
            sv_core::Curve::Cool,
            true,
            true,
        )
        .expect("dry run");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(parsed["preset"], "cool");
        assert_eq!(parsed["tier"], "balanced");
        assert_eq!(parsed["curve"], "cool");
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).expect("tier"),
            "auto\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--dry-run` gates on this: every request variant is classified, reads first.
    #[test]
    fn reads_are_not_writes_and_every_variant_is_classified() {
        for request in [
            Request::Status,
            Request::State,
            Request::PowerModes,
            Request::FanProfiles,
        ] {
            assert!(!is_write(&request), "{request:?} must be read-only");
        }
        let writes = [
            Request::SetFanProfile { name: Curve::Cool },
            Request::ReleaseFanSpeed,
            Request::SetFanSpeed {
                value: FanSpeed::try_from(40).expect("40 is a valid duty"),
            },
            Request::ApplySystemPowerProfile { spp: Spp::Balanced },
            Request::Reset,
            Request::Resume,
            Request::SetPowerLimits { pl1: 10, pl2: 10 },
            Request::ClearPowerLimits { curve: None },
            Request::PinDurableCurve,
        ];
        assert_eq!(writes.len(), 9, "Request has 4 reads + 9 writes");
        for request in writes {
            assert!(is_write(&request), "{request:?} must be a write");
        }
    }

    #[test]
    fn dry_run_announces_the_request_instead_of_sending_it() {
        let args = vec!["12".to_owned()];
        assert_eq!(format_dry_run("pl", &args), "[dry-run] would send pl 12");
        assert_eq!(format_dry_run("reset", &[]), "[dry-run] would send reset");

        let value: serde_json::Value =
            serde_json::from_str(&format_dry_run_json("pl", &args)).expect("valid json");
        assert_eq!(value["ok"], serde_json::json!(true));
        assert_eq!(value["dry_run"], serde_json::json!(true));
        assert_eq!(value["would_send"], serde_json::json!("pl"));
        assert_eq!(value["args"], serde_json::json!(["12"]));
    }

    /// The output matrix, in one place: default is human, `--json` is the envelope, and the
    /// raw telemetry view plus a refusal are the exceptions.
    #[test]
    fn render_reply_follows_the_output_matrix() {
        // sensors keeps its JSON in both modes.
        let state = Reply::State {
            state: sv_ipc::EcState::default(),
        };
        let default = render_reply(&state, false)
            .expect("state renders")
            .expect("output");
        assert!(default.starts_with('{'), "sensors default must stay JSON");
        assert_eq!(
            render_reply(&state, true).expect("json").as_deref(),
            Some(default.as_str())
        );

        // TASKS S14: a status reply is NOT rendered here -- it needs the policy snapshot
        // (`sv status`), and inventing one would print a control/tier that may be false.
        let status = status_reply();
        assert!(
            render_reply(&status, false).is_err(),
            "status must not be rendered without its policy snapshot"
        );
        let json = render_reply(&status, true)
            .expect("json")
            .expect("envelope");
        assert!(json.contains("\"reply\": \"status\"")); // --json still carries the envelope

        // A refusal is stderr + exit 4 by default; --json still shows the envelope.
        let refused = Reply::Refused {
            note: "no".to_owned(),
        };
        assert!(render_reply(&refused, false).expect("refusal").is_none());
        assert!(
            render_reply(&refused, true)
                .expect("json refusal")
                .expect("envelope")
                .contains("\"reply\": \"refused\"")
        );

        // Everything else is human by default.
        assert_eq!(
            render_reply(&Reply::Ack, false).expect("ack").as_deref(),
            Some("ok")
        );
        assert!(
            render_reply(&Reply::Ack, true)
                .expect("json ack")
                .expect("envelope")
                .contains("\"reply\": \"ack\"")
        );
    }

    /// TASKS r138 S6: a policy FILE that cannot be used is named in the human `sv policy`
    /// output too -- `turbo_error` and `auto_error` used to be `--kv`-only.
    #[test]
    fn a_bad_policy_file_is_named_in_the_human_policy_output() {
        let dir = std::env::temp_dir().join(format!(
            "sv-cli-policy-files-{}",
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = temp_config(&dir);
        // r200 S1: the poison must stay in the test dir, never in the live /run record.
        assert!(config.auto_tier_file.starts_with(&dir), "{config:?}");
        assert_ne!(
            config.auto_tier_file,
            std::path::PathBuf::from(sv_core::policy::AUTO_TIER_FILE)
        );
        std::fs::write(&config.turbo_file, "of\n").unwrap();
        std::fs::write(&config.auto_tier_file, "not a record\n").unwrap();
        let text = format_policy(&sv_client::read_policy_snapshot(&config));
        assert!(text.contains("turbo file invalid"), "{text}");
        assert!(text.contains("auto-tier file invalid"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_config(dir: &std::path::Path) -> GovernorConfig {
        // r200 S1: EVERY policy path must be under the test dir. A missing override here
        // used to let a root-run gate write the live /run/sv-sentinel/auto-tier record.
        GovernorConfig {
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            fan_source_file: dir.join("fan-source"),
            fan_gate_file: dir.join("fan-gate"),
            auto_tier_file: dir.join("auto-tier"),
            manual_fan_file: dir.join("manual-fan"),
            heartbeat: None,
            ..GovernorConfig::default()
        }
    }

    /// r184 S1: the CLI tier path pins the effective turbo on an auto<->manual boundary and
    /// writes nothing on a manual->manual move or under --dry-run.
    #[test]
    fn setting_a_tier_pins_turbo_only_on_the_boundary() {
        let _guard = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!(
            "sv-cli-tier-turbo-{}",
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = temp_config(&dir);
        std::fs::write(&config.mode_file, "sv\n").unwrap();
        std::fs::write(&config.intent_file, "auto\n").unwrap();
        std::fs::write(&config.turbo_file, "off\n").unwrap();
        let ac = dir.join("power");
        std::fs::create_dir_all(ac.join("AC")).unwrap();
        std::fs::write(ac.join("AC/type"), "Mains\n").unwrap();
        std::fs::write(ac.join("AC/online"), "1\n").unwrap();
        let old_ac = std::env::var_os("SV_POWER_SUPPLY_DIR");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_POWER_SUPPLY_DIR", &ac) };

        set_tier(&config, "balanced").unwrap();
        assert_eq!(
            std::fs::read_to_string(&config.intent_file).unwrap(),
            "balanced\n"
        );
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).unwrap(),
            "on\n",
            "AC balanced auto had turbo open; pin it on"
        );

        set_tier(&config, "performance").unwrap();
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).unwrap(),
            "on\n",
            "manual -> manual writes nothing"
        );

        set_tier(&config, "auto").unwrap();
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).unwrap(),
            "auto\n"
        );

        let mut dry = config.clone();
        dry.dry_run = true;
        std::fs::write(&dry.intent_file, "auto\n").unwrap();
        set_tier(&dry, "balanced").unwrap();
        assert_eq!(std::fs::read_to_string(&dry.intent_file).unwrap(), "auto\n");
        assert_eq!(std::fs::read_to_string(&dry.turbo_file).unwrap(), "auto\n");
        // SAFETY: same lock and mitigation as above.
        unsafe {
            match old_ac {
                Some(value) => std::env::set_var("SV_POWER_SUPPLY_DIR", value),
                None => std::env::remove_var("SV_POWER_SUPPLY_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r98 T135: read/write the turbo file, and refuse on/off under firmware and on
    /// battery while `auto` stays allowed. `SV_POWER_SUPPLY_DIR` is process-global.
    #[test]
    fn turbo_reads_writes_and_refuses_the_two_unsafe_states() {
        let _guard = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!(
            "sv-cli-turbo-{}",
            sv_client::policy::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = temp_config(&dir);
        std::fs::write(&config.mode_file, "sv\n").unwrap();
        std::fs::write(&config.intent_file, "balanced\n").unwrap();

        // TASKS r137 T235: the test already pinned the AC node; `no_turbo_guarded` also reads
        // the governor's REAL guard record, so pin that too. On battery the real record says
        // `allow=0 reason=battery` and this test used to fail depending on the host's power.
        let guard_path = dir.join("turbo-guard");
        let write_guard = |allow: bool, reason: &str| {
            let now = sv_client::state::uptime_seconds().expect("uptime");
            let boot = sv_client::state::boot_id().expect("boot id");
            std::fs::write(
                &guard_path,
                format!(
                    "allow={}\nreason={reason}\nboottime={now}\nboot_id={boot}\n",
                    u8::from(allow)
                ),
            )
            .unwrap();
        };
        write_guard(true, "ok");
        let old_guard = std::env::var_os("SV_TURBO_GUARD");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_TURBO_GUARD", &guard_path) };

        // AC + sv: reads auto, writes all three, json is flat.
        let ac = dir.join("power");
        std::fs::create_dir_all(ac.join("AC")).unwrap();
        std::fs::write(ac.join("AC/type"), "Mains\n").unwrap();
        std::fs::write(ac.join("AC/online"), "1\n").unwrap();
        let old = std::env::var_os("SV_POWER_SUPPLY_DIR");
        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_POWER_SUPPLY_DIR", &ac) };
        assert!(turbo(&config, &[], false).unwrap().starts_with("auto"));
        let json: serde_json::Value =
            serde_json::from_str(&turbo(&config, &args(&["on"]), true).unwrap()).unwrap();
        assert_eq!(json["turbo"], "on");
        assert_eq!(json["effective"], "on");
        assert_eq!(json["source"], "file");
        assert!(json["error"].is_null());
        assert_eq!(json["no_turbo_guarded"], 0);
        // TASKS r137 T235: the field follows the GUARD RECORD, not AC -- a deny record turns
        // the same AC state into 1; restoring the allow record brings it back to 0.
        write_guard(false, "battery");
        let denied: serde_json::Value =
            serde_json::from_str(&turbo(&config, &[], true).unwrap()).unwrap();
        assert_eq!(denied["no_turbo_guarded"], 1);
        write_guard(true, "ok");
        let allowed: serde_json::Value =
            serde_json::from_str(&turbo(&config, &[], true).unwrap()).unwrap();
        assert_eq!(allowed["no_turbo_guarded"], 0);
        assert_eq!(std::fs::read_to_string(&config.turbo_file).unwrap(), "on\n");
        assert!(
            turbo(&config, &args(&["off"]), false)
                .unwrap()
                .starts_with("off")
        );
        // r184 S1: on a manual tier `auto` is not a normal option any more.
        let err = turbo(&config, &args(&["auto"]), false).unwrap_err();
        assert_eq!(err.code(), EXIT_REFUSED);
        assert!(err.to_string().contains("tier auto"), "{err}");

        // TASKS r110 T156: system + AC allows on/off; sv still owns the turbo bit.
        std::fs::write(&config.mode_file, "system\n").unwrap();
        assert_eq!(turbo(&config, &args(&["on"]), false).unwrap(), "on");
        assert_eq!(std::fs::read_to_string(&config.turbo_file).unwrap(), "on\n");
        assert!(
            turbo(&config, &[], false)
                .unwrap()
                .starts_with("on (system: sv turbo)")
        );
        assert_eq!(turbo(&config, &args(&["off"]), false).unwrap(), "off");
        // r184 S1: a manual tier refuses `auto` even in mode=system; the auto tier allows it.
        let err = turbo(&config, &args(&["auto"]), false).unwrap_err();
        assert_eq!(err.code(), EXIT_REFUSED);
        std::fs::write(&config.intent_file, "auto\n").unwrap();
        assert_eq!(turbo(&config, &args(&["auto"]), false).unwrap(), "auto");
        // System + tier auto still allows a manual pin (TASKS r110 T156).
        assert_eq!(turbo(&config, &args(&["off"]), false).unwrap(), "off");
        assert!(
            turbo(&config, &[], false)
                .unwrap()
                .starts_with("off (system: sv turbo)")
        );
        std::fs::write(&config.intent_file, "balanced\n").unwrap();

        // Tier auto refuses on/off only in sv mode.
        std::fs::write(&config.mode_file, "sv\n").unwrap();
        std::fs::write(&config.intent_file, "auto\n").unwrap();
        let err = turbo(&config, &args(&["on"]), false).unwrap_err();
        assert_eq!(err.code(), EXIT_REFUSED);
        assert!(err.to_string().contains("tier auto"), "{err}");
        assert!(
            turbo(&config, &args(&["auto"]), false)
                .unwrap()
                .starts_with("auto")
        );

        // r186 S1: battery + sv manual tier allows on/off (the in-memory guard still decides).
        std::fs::write(&config.intent_file, "balanced\n").unwrap();
        std::fs::write(ac.join("AC/online"), "0\n").unwrap();
        assert_eq!(turbo(&config, &args(&["on"]), false).unwrap(), "on");
        // The auto tier still refuses a manual `on` on battery.
        std::fs::write(&config.intent_file, "auto\n").unwrap();
        let err = turbo(&config, &args(&["on"]), false).unwrap_err();
        assert_eq!(err.code(), EXIT_REFUSED);
        assert!(err.to_string().contains("tier auto"), "{err}");
        // r184 S1: `auto` is only offered to the auto tier (or as an invalid-file repair).
        assert!(
            turbo(&config, &args(&["auto"]), false)
                .unwrap()
                .starts_with("auto")
        );

        // Unknown AC state is refused too (never guess) -- use a manual tier so the
        // auto-tier check does not name a different reason.
        std::fs::write(&config.intent_file, "balanced\n").unwrap();
        std::fs::remove_file(ac.join("AC/online")).unwrap();
        std::fs::write(&config.turbo_file, "auto\n").unwrap();
        std::fs::write(ac.join("AC/online"), "garbage\n").unwrap();
        let err = turbo(&config, &args(&["on"]), false).unwrap_err();
        assert_eq!(err.code(), EXIT_REFUSED);
        assert!(err.to_string().contains("power state unknown"), "{err}");

        // TASKS r112 T159: battery / power-unknown text matches the menu, for both modes.
        for mode in ["system", "sv"] {
            std::fs::write(&config.mode_file, format!("{mode}\n")).unwrap();
            std::fs::write(ac.join("AC/online"), "0\n").unwrap();
            assert!(
                turbo(&config, &[], false).unwrap().contains("battery"),
                "mode={mode} battery"
            );
            let policy = format_policy(&sv_client::read_policy_snapshot(&config));
            assert!(policy.contains("turbo          "), "{policy}");
            assert!(
                policy.lines().any(|line| {
                    line.starts_with("turbo          ")
                        && line.contains("battery")
                        && (line.ends_with("(battery)")
                            || line.ends_with("(battery: manual choice)"))
                }),
                "mode={mode}: {policy}"
            );
            std::fs::remove_file(ac.join("AC/online")).unwrap();
            assert!(
                turbo(&config, &[], false)
                    .unwrap()
                    .contains("(power unknown)"),
                "mode={mode} unknown"
            );
            let policy = format_policy(&sv_client::read_policy_snapshot(&config));
            assert!(
                policy
                    .lines()
                    .any(|line| line.starts_with("turbo          ")
                        && line.ends_with("(power unknown)")),
                "mode={mode}: {policy}"
            );
            std::fs::write(ac.join("AC/online"), "1\n").unwrap();
        }
        std::fs::write(&config.mode_file, "system\n").unwrap();

        // TASKS r114 T169: an invalid turbo file is `off` (never a silent `auto`), the
        // JSON says where it came from, and on/off are refused until `auto` repairs it.
        std::fs::write(&config.mode_file, "system\n").unwrap();
        std::fs::write(&config.turbo_file, "of\n").unwrap();
        let read = turbo(&config, &[], false).unwrap();
        assert_eq!(read, "off (turbo file invalid: \"of\")");
        let json: serde_json::Value =
            serde_json::from_str(&turbo(&config, &[], true).unwrap()).unwrap();
        assert_eq!(json["turbo"], "off");
        assert_eq!(json["effective"], "off");
        assert_eq!(json["source"], "invalid");
        assert!(
            json["error"]
                .as_str()
                .unwrap()
                .contains("turbo file invalid")
        );
        assert_eq!(json["no_turbo_guarded"], 1);
        let err = turbo(&config, &args(&["on"]), false).unwrap_err();
        assert_eq!(err.code(), EXIT_REFUSED);
        assert!(err.to_string().contains("turbo file invalid"), "{err}");
        assert_eq!(turbo(&config, &args(&["auto"]), false).unwrap(), "auto");
        assert_eq!(
            std::fs::read_to_string(&config.turbo_file).unwrap(),
            "auto\n"
        );

        // invalid mode: forced off, not "firmware".
        std::fs::write(&config.mode_file, "s v\n").unwrap();
        let read = turbo(&config, &[], false).unwrap();
        assert!(
            read.starts_with("auto (mode invalid: forced off)"),
            "{read}"
        );
        let err = turbo(&config, &args(&["on"]), false).unwrap_err();
        assert_eq!(err.code(), EXIT_REFUSED);
        assert!(err.to_string().contains("mode file invalid"), "{err}");
        std::fs::write(&config.turbo_file, "on\n").unwrap();
        let policy = sv_client::read_policy_snapshot(&config);
        let text = format_policy(&policy);
        assert!(
            text.contains("turbo          on (mode invalid: forced off)"),
            "{text}"
        );
        assert!(
            text.contains("no_turbo_guarded") || policy.no_turbo_guarded() == 1,
            "invalid mode forces the guarded lever off"
        );

        match old {
            // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            Some(value) => unsafe { std::env::set_var("SV_POWER_SUPPLY_DIR", value) },
            // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            None => unsafe { std::env::remove_var("SV_POWER_SUPPLY_DIR") },
        }
        match old_guard {
            // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            Some(value) => unsafe { std::env::set_var("SV_TURBO_GUARD", value) },
            // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
            None => unsafe { std::env::remove_var("SV_TURBO_GUARD") },
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn intent_and_mode_json_are_flat_objects() {
        let dir = std::env::temp_dir().join(format!("sv-cli-json-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = temp_config(&dir);

        assert_eq!(intent(&config, &[], true).unwrap(), r#"{"intent":"auto"}"#);
        assert_eq!(
            intent(&config, &args(&["performance"]), true).unwrap(),
            r#"{"intent":"performance"}"#
        );
        assert_eq!(
            std::fs::read_to_string(config.intent_file.as_path()).unwrap(),
            "performance\n"
        );

        assert_eq!(mode(&config, &[], true).unwrap(), r#"{"mode":"system"}"#);
        assert_eq!(
            mode(&config, &args(&["sv"]), true).unwrap(),
            r#"{"mode":"sv"}"#
        );
        assert_eq!(
            std::fs::read_to_string(config.mode_file.as_path()).unwrap(),
            "sv\n"
        );

        // The human forms keep the short wire tier name and the bare mode token.
        assert_eq!(intent(&config, &[], false).unwrap(), "performance");
        assert_eq!(mode(&config, &[], false).unwrap(), "sv");
        assert_eq!(
            intent(&config, &args(&["nope"]), false).unwrap_err().code(),
            EXIT_USAGE
        );

        // The official display name is still accepted as input (same value, same write).
        assert_eq!(
            intent(&config, &args(&["Best power efficiency"]), false).unwrap(),
            "power-saver"
        );
        assert_eq!(
            std::fs::read_to_string(config.intent_file.as_path()).unwrap(),
            "power-saver\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn help_for_an_unknown_command_is_a_usage_error() {
        let err = help_for(Some("nope"), false).unwrap_err();
        assert_eq!(err.code(), EXIT_USAGE);
        assert!(err.to_string().contains("unknown command"));
    }

    /// r199 C1/C3/C7: the two help pages agree about bare `sv`, `overview` says body/skin
    /// (not "hottest EC part"), and null PL values are no longer taught as "no cap".
    #[test]
    fn help_pages_agree_about_the_bare_command_and_terms() {
        let short = help_for(None, false).expect("short help");
        let long = help_for(None, true).expect("full help");
        let bare = "sv: terminal overview + menu; otherwise the governor";
        assert!(short.contains(bare), "{short}");
        assert!(long.contains(bare), "the full manual must not lie: {long}");
        let overview = help_for(Some("overview"), false).expect("overview help");
        assert!(overview.contains("body/skin temperature"), "{overview}");
        assert!(!overview.contains("hottest EC part"), "{overview}");
        assert!(!long.contains("(no cap)"), "{long}");
    }

    /// r196 S1: plain help is ANSI-free with no decorative `·`; the banner is dim (not bold)
    /// in colour mode, sections and command names are bold, and JSON examples stay aligned.
    #[test]
    fn help_styles_only_the_interactive_page() {
        use sv_client::present::Style;
        let plain = help_for(None, false).expect("short help");
        assert!(!plain.contains('\x1b'));
        assert!(
            !plain.contains('·'),
            "no decorative separator in plain help"
        );
        assert!(plain.contains("USAGE\n  sv:"));
        assert!(plain.contains("KEYS\n  1-4  tier"));
        assert!(plain.contains("NOTES\n  tiers 2-4"));
        for line in plain.lines().filter(|line| line.starts_with("  sv")) {
            assert!(
                !line.contains("   "),
                "USAGE lines have no alignment padding: {line:?}"
            );
        }
        let full = help_for(None, true).expect("full help");
        let columns: Vec<usize> = full
            .lines()
            .filter(|line| line.starts_with("      {") && line.contains("  "))
            .map(|line| line.find("  ").expect("gap"))
            .collect();
        assert!(!columns.is_empty());
        assert!(
            columns.iter().all(|at| *at == columns[0]),
            "JSON examples share one column: {columns:?}"
        );
        let turbo = help_for(Some("turbo"), false).expect("turbo help");
        assert!(!turbo.contains('睿'));
        assert!(turbo.contains("turbo=sv"));

        let color = help_for_with_style(None, false, Style::color()).expect("coloured help");
        assert!(color.contains('\x1b'), "the TTY page is styled: {color:?}");
        let banner = color.lines().next().expect("banner");
        assert!(banner.starts_with("\x1b[2m"), "banner is dim: {banner:?}");
        assert!(!banner.contains("\x1b[1m"), "banner is not bold");
        assert!(color.contains("\x1b[1m"), "sections/commands are bold");
        assert!(
            !color.contains('·'),
            "no decorative separator in colour help"
        );
        assert!(!color.contains("96;1"), "no bright cyan");
        assert!(!color.contains("91;1"), "no bright red");
        assert_eq!(
            help_for_with_style(None, false, Style::plain()).expect("plain"),
            plain,
            "plain is byte-identical to the legacy API"
        );
    }

    /// A typo close to a real verb gets one suggestion, like `gh stat`.
    #[test]
    fn a_near_miss_command_suggests_the_close_name() {
        let err = unknown_command("stat");
        assert_eq!(err.code(), EXIT_USAGE);
        assert!(err.to_string().contains("Did you mean `status`?"), "{err}");
        assert!(unknown_command("statsu").to_string().contains("`status`"));
        assert!(unknown_command("inten").to_string().contains("`intent`"));
    }

    /// A different word gets no guess: a wrong suggestion is worse than silence.
    #[test]
    fn an_unrelated_command_gets_no_suggestion() {
        for name in ["xyzzy", "nope", "qqq"] {
            let err = unknown_command(name);
            assert_eq!(err.code(), EXIT_USAGE);
            assert!(
                !err.to_string().contains("Did you mean"),
                "{name} got a suggestion: {err}"
            );
        }
    }

    #[test]
    fn pl_accepts_a_wattage_and_both_undo_forms() {
        assert_eq!(
            pl_request(&args(&["10"])).unwrap(),
            Request::SetPowerLimits { pl1: 10, pl2: 10 }
        );
        assert_eq!(pl_request(&args(&["--reset"])).unwrap(), Request::Reset);
        assert_eq!(
            pl_request(&args(&["--clear"])).unwrap(),
            Request::ClearPowerLimits { curve: None }
        );
    }

    #[test]
    fn pl_rejects_out_of_range_and_ambiguous_input() {
        for bad in ["2", "21", "-5", "abc"] {
            let err = pl_request(&args(&[bad])).unwrap_err();
            assert_eq!(err.code(), EXIT_USAGE, "{bad} must be a usage error");
        }
        assert_eq!(pl_request(&[]).unwrap_err().code(), EXIT_USAGE);
        assert_eq!(
            pl_request(&args(&["--wat"])).unwrap_err().code(),
            EXIT_USAGE
        );
    }

    /// The governor's AC performance envelope depends on the tier; the CLI must be able to
    /// set it back, and a single value must stay the symmetric shorthand.
    #[test]
    fn pl_accepts_an_asymmetric_pair_and_names_the_bad_value() {
        assert_eq!(
            pl_request(&args(&["15", "20"])).unwrap(),
            Request::SetPowerLimits { pl1: 15, pl2: 20 }
        );
        assert_eq!(
            pl_request(&args(&["15"])).unwrap(),
            Request::SetPowerLimits { pl1: 15, pl2: 15 }
        );

        let high = pl_request(&args(&["15", "21"])).unwrap_err();
        assert_eq!(high.code(), EXIT_USAGE);
        assert!(high.to_string().contains("pl2=21"), "{high}");
        let low = pl_request(&args(&["2", "20"])).unwrap_err();
        assert_eq!(low.code(), EXIT_USAGE);
        assert!(low.to_string().contains("pl1=2"), "{low}");
        let not_a_number = pl_request(&args(&["x", "20"])).unwrap_err();
        assert_eq!(not_a_number.code(), EXIT_USAGE);
        assert!(not_a_number.to_string().contains("PL1"), "{not_a_number}");
        let surplus = pl_request(&args(&["15", "20", "9"])).unwrap_err();
        assert_eq!(surplus.code(), EXIT_USAGE);
    }

    #[test]
    fn pl_help_explains_the_two_limits_and_the_governor_envelope() {
        let help = command_help(find("pl").expect("pl row"));
        for needle in ["PL1", "PL2", "--clear", "envelope", "sv status"] {
            assert!(help.contains(needle), "pl help lost {needle:?}");
        }
    }

    /// `--dry-run` must not touch a policy file: it announces the write and exits 0, and the
    /// read form is unaffected (it still reads the file that is really there).
    #[test]
    fn dry_run_policy_writes_announce_instead_of_writing() {
        let dir = std::env::temp_dir().join(format!("sv-cli-dry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            intent_file: dir.join("tier"),
            mode_file: dir.join("mode"),
            turbo_file: dir.join("turbo"),
            fan_source_file: dir.join("fan-source"),
            fan_gate_file: dir.join("fan-gate"),
            auto_tier_file: dir.join("auto-tier"),
            manual_fan_file: dir.join("manual-fan"),
            heartbeat: None,
            dry_run: true,
            ..GovernorConfig::default()
        };

        let out = mode(&config, &args(&["system"]), false).unwrap();
        assert_eq!(
            out,
            format!(
                "[dry-run] would write {} = system",
                config.mode_file.display()
            )
        );
        assert!(!config.mode_file.exists(), "dry-run wrote the mode file");

        let out = intent(&config, &args(&["performance"]), false).unwrap();
        assert_eq!(
            out,
            format!(
                "[dry-run] would write {} = performance",
                config.intent_file.display()
            )
        );
        assert!(
            !config.intent_file.exists(),
            "dry-run wrote the intent file"
        );

        let value: serde_json::Value =
            serde_json::from_str(&mode(&config, &args(&["sv"]), true).unwrap()).unwrap();
        assert_eq!(value["ok"], serde_json::json!(true));
        assert_eq!(value["dry_run"], serde_json::json!(true));
        assert_eq!(
            value["path"],
            serde_json::json!(config.mode_file.display().to_string())
        );
        assert_eq!(value["value"], serde_json::json!("sv"));
        assert!(!config.mode_file.exists());

        // Reads are not gated by --dry-run: an absent file is still the default.
        assert_eq!(mode(&config, &[], false).unwrap(), "system");

        // Without --dry-run the same call writes atomically (temp + rename).
        let config = GovernorConfig {
            dry_run: false,
            ..config
        };
        assert_eq!(mode(&config, &args(&["sv"]), false).unwrap(), "sv");
        assert_eq!(
            std::fs::read_to_string(config.mode_file.as_path()).unwrap(),
            "sv\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r132 T228: the unreachable view must still carry the POLICY fields the turbo
    /// key acts on (`on_ac`, `turbo`). It used to default them (`None`/`Auto`), so a dark
    /// machine refused a cycle its own status said was available.
    #[test]
    fn the_unreachable_view_carries_the_policy_fields_the_actions_need() {
        let dir =
            std::env::temp_dir().join(format!("sv-view-{}", sv_client::policy::unique_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = GovernorConfig {
            socket: dir.join("control.sock"),
            mode_file: dir.join("mode"),
            intent_file: dir.join("tier"),
            turbo_file: dir.join("turbo"),
            fan_source_file: dir.join("fan-source"),
            fan_gate_file: dir.join("fan-gate"),
            auto_tier_file: dir.join("auto-tier"),
            manual_fan_file: dir.join("manual-fan"),
            heartbeat: None,
            ..GovernorConfig::default()
        };
        std::fs::write(&config.mode_file, "sv\n").unwrap();
        std::fs::write(&config.intent_file, "performance\n").unwrap();
        std::fs::write(&config.turbo_file, "on\n").unwrap();

        let view = present_view(&config, &config.socket);
        let policy = sv_client::read_policy_snapshot(&config);
        assert!(!view.reachable);
        assert_eq!(view.turbo, sv_core::Turbo::On);
        assert_eq!(view.turbo, policy.turbo);
        // Equality with a SECOND policy read would race with the `SV_POWER_SUPPLY_DIR` test;
        // the bug was the field being dropped to `None`, which is all this needs to catch.
        assert!(
            view.on_ac.is_some(),
            "the dark view must carry the AC state (the turbo key reads it)"
        );
        assert_eq!(view.tier.name(), Some("performance"));
        assert_eq!(view.control.name(), Some("sv"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS r135 T233: `sv sensors` failure output is JSON with the local CPU and the
    /// reason; it is not an `EcState` with null keys.
    #[test]
    fn the_sensors_degraded_json_says_what_is_still_readable() {
        let dark = degraded_sensors_json(true, None, Some(34));
        assert_eq!(dark["ok"], false);
        assert_eq!(dark["degraded"], "no-ec-writer");
        assert_eq!(
            dark["reason"],
            format!(
                "acpi_call not found: {} is missing",
                sv_client::acpi::call_path().display()
            )
        );
        assert_eq!(dark["cpu_c"], 34);
        assert!(
            dark.get("temperatures_c").is_none(),
            "a degraded answer must not fake the EC structure: {dark}"
        );

        let broken = degraded_sensors_json(false, Some("did not answer on /x"), Some(40));
        assert_eq!(broken["degraded"], "executor-unreachable");
        assert_eq!(broken["reason"], "did not answer on /x");
        assert_eq!(broken["cpu_c"], 40);
        assert_eq!(
            degraded_sensors_json(false, None, Some(40))["reason"],
            "the executor did not answer state"
        );

        assert!(degraded_sensors_json(true, None, None)["cpu_c"].is_null());
    }

    /// TASKS r130 T225: the nine EC commands share `CliError::unreachable`, so the hint is
    /// appended there once -- and only when the mailbox is really missing (`Broken` keeps
    /// the old message).
    /// TASKS r141 S10: a command that printed its own failure answer marks the error, so
    /// `main` only exits with the code; every other failure keeps the single envelope.
    /// TASKS r142 S3: `sv status --json` exposes the same `fan_source_duty` as `sv policy`
    /// (null for an old file / unknown), without changing the wire reply.
    #[test]
    fn the_status_json_carries_the_fan_source_duty() {
        let mut value = serde_json::json!({"reply": "status"});
        let with = FanSourceRead {
            value: Some("continuous".to_owned()),
            duty: Some(18),
            source: PolicySource::File,
            error: None,
        };
        add_status_policy_fields(
            &mut value,
            &control("sv"),
            &classify_tier(sv_core::PolicyRead::Value("auto".to_owned())),
            &with,
        );
        assert_eq!(value["fan_source"], "continuous");
        assert_eq!(value["fan_source_duty"], 18);

        let mut old = serde_json::json!({"reply": "status"});
        let old_file = FanSourceRead {
            value: Some("released".to_owned()),
            duty: None,
            source: PolicySource::File,
            error: None,
        };
        add_status_policy_fields(
            &mut old,
            &control("sv"),
            &classify_tier(sv_core::PolicyRead::Value("auto".to_owned())),
            &old_file,
        );
        assert!(old["fan_source_duty"].is_null(), "{old}");
    }

    /// TASKS r164 S4: the status JSON carries the gate and the target under the same key
    /// names as the journal; a stale/old record is `null`, never a guess.
    #[test]
    fn the_fan_gate_fields_are_additive_and_nullable() {
        let gate = FanGateRead {
            gate: Some("idle".to_owned()),
            target_c: Some(34),
            duty: Some(0),
            source: PolicySource::File,
            error: None,
        };
        let mut value = serde_json::json!({"reply": "status"});
        let object = value.as_object_mut().expect("object");
        add_fan_gate_fields(object, &gate);
        assert_eq!(value["fan_gate"], "idle");
        assert_eq!(value["fan_target_c"], 34);
        assert_eq!(value["fan_duty"], 0);

        let mut missing = serde_json::json!({"reply": "status"});
        add_fan_gate_fields(
            missing.as_object_mut().expect("object"),
            &FanGateRead::default(),
        );
        assert!(missing["fan_gate"].is_null(), "{missing}");
        assert!(missing["fan_target_c"].is_null());
        assert!(missing["fan_duty"].is_null());
    }

    #[test]
    fn a_reported_error_owns_its_stdout() {
        let plain = CliError::unreachable("no answer");
        assert!(!plain.is_reported());
        assert_eq!(plain.code(), EXIT_UNREACHABLE);
        let reported = CliError::unreachable("no answer").reported();
        assert!(reported.is_reported());
        assert_eq!(reported.code(), EXIT_UNREACHABLE);
        // The other constructors never start reported.
        assert!(!CliError::usage("x").is_reported());
        assert!(!CliError::error("x").is_reported());
        assert!(!CliError::refused("x").is_reported());
    }

    #[test]
    fn the_unreachable_hint_names_acpi_call_only_when_it_is_missing() {
        let _env = crate::test_env::lock();
        let dir = std::env::temp_dir().join(format!("sv-cli-hint-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch");
        let absent = dir.join("absent");
        let mailbox = dir.join("call");
        std::fs::write(&mailbox, "").expect("mailbox");

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_ACPI_CALL", &absent) };
        let err = CliError::unreachable("no usable answer");
        assert!(err.to_string().contains("acpi_call not found"), "{err}");
        assert!(err.to_string().contains("see sv doctor"), "{err}");

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::set_var("SV_ACPI_CALL", &mailbox) };
        let err = CliError::unreachable("no usable answer");
        assert_eq!(err.to_string(), "no usable answer");

        // SAFETY: serialized by crate::test_env::lock(), and by --test-threads=1 (tests do not race the same env). This does NOT claim libtest's management threads or external C libraries never touch the environment; Linux/glibc tested clean, residual risk recorded in ec/evidence/r169-unsafe-audit-20261121.md.
        unsafe { std::env::remove_var("SV_ACPI_CALL") };
        std::fs::remove_dir_all(&dir).ok();
    }

    /// TASKS r129 T222: with no EC writer the status is four honest lines -- no fan rpm, no
    /// PL watts, no "executor" row -- and the control mode is marked as intent only.
    #[test]
    fn a_dark_status_names_the_firmware_and_never_invents_a_reading() {
        let text = format_status_dark(
            &control("sv"),
            &TurboGuard::Allow,
            "ok (acpi_call not found: CPU temperature 52C)",
            Some(48),
        );
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            [
                "control sv (intent only)",
                "fan/power firmware (acpi_call not found)",
                "turbo allow: ok (acpi_call not found: CPU temperature 52C)",
                "cpu 48 °C (sysfs)",
            ]
        );

        // The JSON keeps the same facts behind a discriminator, and nothing fan/PL-shaped.
        let value = degraded_status_json(
            &control("sv"),
            &TierRead::default(),
            &FanSourceRead::default(),
            &TurboGuard::Deny("battery".to_owned()),
            "battery",
            Some(47),
        );
        assert_eq!(value["degraded"], "no-ec-writer");
        assert_eq!(value["control"], "sv");
        assert_eq!(value["intent"], "auto");
        assert!(value["fan_source"].is_null());
        assert_eq!(value["turbo"]["guard"], "deny");
        assert_eq!(value["turbo"]["reason"], "battery");
        assert_eq!(value["cpu_c"], 47);
        assert!(value.get("fan").is_none(), "{value}");
        assert!(value.get("limits").is_none(), "{value}");

        // A missing guard record is `off`, and an unavailable CPU read says so.
        let value = degraded_status_json(
            &control("system"),
            &TierRead::default(),
            &FanSourceRead::default(),
            &TurboGuard::Missing,
            "missing",
            None,
        );
        assert_eq!(value["turbo"]["guard"], "missing");
        assert!(value["cpu_c"].is_null());
        let text = format_status_dark(&control("system"), &TurboGuard::Missing, "missing", None);
        assert!(text.contains("turbo off (no record)"), "{text}");
        assert!(text.contains("cpu unavailable"), "{text}");
    }

    /// `sv status` for people: at most ten lines of 80 columns, the control mode is named,
    /// and the fan line never pretends to be an EC read-back.
    #[test]
    fn status_renders_for_people_and_says_the_fan_is_a_claim() {
        let status: Reply = serde_json::from_str(
            r#"{"reply":"status","mode":"shadow","authoritative":false,"ppd":null,
                "ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,
                "limits_known":true,"power_mode":null,"power_watts":4.26,
                "effective_tier":"power-saver"}"#,
        )
        .expect("a status reply");
        let mut state = sv_ipc::EcState::default();
        state.temperatures_c.insert("skin1".to_owned(), Some(32.95));
        state.temperatures_c.insert("skin2".to_owned(), Some(31.04));
        state.temperatures_c.insert("vr".to_owned(), Some(40.0));
        state
            .temperatures_c
            .insert("memory".to_owned(), Some(36.25));
        state.temperatures_c.insert("charger1".to_owned(), None);

        let text = format_status(
            &status,
            Some(&state),
            &TierRead::default(),
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status renders");
        let lines: Vec<&str> = text.lines().collect();
        // `cpu` (r95) and an optional `fan src` make 10 the real maximum (TASKS r114 T170).
        assert!(
            (5..=10).contains(&lines.len()),
            "status has {} lines",
            lines.len()
        );
        let widest = lines.iter().map(|line| line.len()).max().unwrap_or(0);
        assert!(widest <= 80, "widest status line is {widest} columns");
        for needle in [
            "control  sv",
            "fan",
            "claim",
            "not a read-back",
            "authoritative=false",
            "firmware default",
            "power-saver",
            "4.3 W",
            "skin1 33.0 °C",
            "chg --",
            // TASKS S6: PPD is a LOCAL read now, and the line names its source.
            "ppd      unknown (busctl)",
        ] {
            assert!(text.contains(needle), "status lost {needle:?}:\n{text}");
        }
        // A successful local read shows the real profile, still marked as a local read.
        let ppd = sv_client::ppd::PpdRead {
            profile: Some("performance".to_owned()),
            error: None,
        };
        let text = format_status(
            &status,
            Some(&state),
            &TierRead::default(),
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &ppd,
        )
        .expect("status renders");
        assert!(text.contains("ppd      performance (busctl)"), "{text}");

        // An executor that does not answer `state` costs exactly one line, not the command.
        let text = format_status(
            &status,
            None,
            &TierRead::default(),
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status renders without state");
        assert!(text.contains("temps    unavailable (executor did not answer state)"));
        // This fixture has `limits_known: true` and no `pl_mode` (an older executor), so the
        // line still says `firmware default`; a `pl_mode: none` reply says `eco 10 W`.
        assert!(text.contains("firmware default"));

        // TASKS S2 (F3): a restarted executor has not confirmed a cap. The EC may still hold
        // the previous one, so the line must not claim the firmware default governs.
        let unknown: Reply = serde_json::from_str(
            r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,
                "ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,
                "limits_known":false,"power_mode":null,"power_watts":null,
                "effective_tier":"balanced"}"#,
        )
        .expect("a status reply");
        let text = format_status(
            &unknown,
            None,
            &TierRead::default(),
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status renders");
        assert!(
            text.contains("PL       unknown (not confirmed)"),
            "an unconfirmed cap must not read as `firmware default`:\n{text}"
        );
        // TASKS r38 S1: the vendor 0xFF regime is named, not "firmware default".
        let vendor: Reply = serde_json::from_str(
            r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,
                "ppd_error":null,"fan":"override:80","profile_config":{},"limits":null,
                "pl_mode":"vendor","limits_known":true,"power_mode":null,"power_watts":null,
                "effective_tier":"performance"}"#,
        )
        .expect("a status reply");
        let text = format_status(
            &vendor,
            None,
            &TierRead::default(),
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status renders");
        assert!(text.contains("PL       vendor (0xFF)"), "{text}");
        assert!(!text.contains("firmware default"), "{text}");
        assert!(!text.contains("firmware default"));
    }

    /// On battery the executor folds the tier to `power-saver`; the status line names the
    /// user's file value only when it differs, so `sv intent` and `sv status` stop looking
    /// like they contradict each other.
    #[test]
    fn status_names_the_user_intent_only_when_it_differs() {
        let status: Reply = serde_json::from_str(
            r#"{"reply":"status","mode":"live","authoritative":true,"ppd":null,
                "ppd_error":null,"fan":"auto:quiet","profile_config":{},"limits":null,
                "power_mode":null,"power_watts":4.26,"effective_tier":"power-saver"}"#,
        )
        .expect("a status reply");

        let differs = format_status(
            &status,
            None,
            &tier("performance"),
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status");
        assert!(
            differs.contains("tier     power-saver (user intent: performance)"),
            "{differs}"
        );
        let widest = differs.lines().map(str::len).max().unwrap_or(0);
        assert!(widest <= 80, "widest status line is {widest} columns");

        let same = format_status(
            &status,
            None,
            &tier("power-saver"),
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status");
        assert!(!same.contains("user intent"), "{same}");

        // Missing is the new `auto` default; a power-saver effective tier is the load policy.
        let missing = format_status(
            &status,
            None,
            &TierRead::default(),
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status");
        assert!(missing.contains("tier     auto: power-saver"), "{missing}");
        // Invalid is unknown, never the default.
        let invalid = format_status(
            &status,
            None,
            &TierRead {
                value: None,
                source: PolicySource::Invalid,
                error: Some("intent file invalid: empty".to_owned()),
            },
            &FanSourceRead::default(),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status");
        assert!(
            invalid.contains("tier     power-saver (intent file invalid)"),
            "{invalid}"
        );
    }

    #[test]
    fn fan_commands_validate_their_arguments() {
        assert_eq!(
            fan_profile_request(&args(&["quiet"])).unwrap(),
            Request::SetFanProfile { name: Curve::Quiet }
        );
        assert_eq!(
            fan_profile_request(&args(&["cool"])).unwrap(),
            Request::SetFanProfile { name: Curve::Cool }
        );
        assert_eq!(
            fan_profile_request(&args(&["loud"])).unwrap_err().code(),
            EXIT_USAGE
        );

        let speed = fan_speed_request(&args(&["0"])).unwrap();
        assert_eq!(
            speed,
            Request::SetFanSpeed {
                value: FanSpeed::try_from(0).unwrap()
            }
        );
        assert_eq!(
            fan_speed_request(&args(&["101"])).unwrap_err().code(),
            EXIT_USAGE
        );
        assert_eq!(fan_speed_request(&[]).unwrap_err().code(), EXIT_USAGE);
    }

    #[test]
    fn wrapping_never_splits_a_word() {
        let lines = wrap("alpha beta gamma delta", 11);
        assert_eq!(lines, vec!["alpha beta", "gamma delta"]);
        assert!(lines.iter().all(|line| line.len() <= 11));
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sv-policy-{tag}-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    /// 2026-11-07 R2: the governor's fan source is additive and read-only.
    /// TASKS r114 T170: with `cpu`, PPD and the five EC temperatures this is the FULL
    /// ten-line shape the real machine prints. The old test passed no state, so the tenth
    /// line was never exercised.
    #[test]
    fn the_status_shows_the_governor_fan_source_when_present() {
        let mut state = sv_ipc::EcState::default();
        for (key, value) in [
            ("skin1", Some(40.0)),
            ("skin2", Some(39.0)),
            ("vr", Some(41.0)),
            ("memory", Some(38.0)),
            ("charger1", Some(35.0)),
        ] {
            state.temperatures_c.insert(key.to_owned(), value);
        }
        let text = format_status_with_cpu(
            &status_reply(),
            Some(&state),
            &TierRead::default(),
            &fan_source(Some("continuous")),
            &control("sv"),
            None,
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
            Some(40),
        )
        .expect("status renders");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 10, "{text}");
        assert!(lines.iter().all(|line| line.len() <= 80), "{text}");
        for label in [
            "executor", "control", "fan", "fan src", "PL", "power", "cpu", "ppd", "tier", "temps",
        ] {
            assert!(
                lines
                    .iter()
                    .any(|line| line.starts_with(&format!("{label:<9}", label = label))),
                "missing {label} in {text}"
            );
        }
        assert!(text.contains("fan src  continuous"), "{text}");
    }

    /// H1: `fan source` was 10 characters in a fixed 8-column field, so the value came out glued to
    /// the label (`fan sourcereleased`). Every label must end before the value starts.
    #[test]
    fn every_status_label_is_separated_from_its_value() {
        let text = format_status(
            &status_reply(),
            None,
            &TierRead::default(),
            &fan_source(Some("released")),
            &control("sv"),
            None,
            None,
            &sv_client::ppd::PpdRead::default(),
        )
        .expect("status renders");
        assert!(
            text.starts_with("executor live"),
            "the first line names the executor: {text}"
        );
        assert!(text.contains("fan src  released"), "{text}");
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("executor ") {
                assert!(
                    !rest.trim().is_empty(),
                    "executor value is empty on {line:?}"
                );
            } else {
                assert_eq!(
                    line.as_bytes().get(8),
                    Some(&b' '),
                    "label and value are glued on {line:?}"
                );
                assert!(
                    !line.get(9..).unwrap_or("").trim().is_empty(),
                    "value is empty on {line:?}"
                );
            }
            // r94: ONE value column for every row, not just "some space after the label".
            let label = [
                "executor", "control", "fan src", "fan", "PL", "power", "cpu", "ppd", "tier",
                "temps",
            ]
            .into_iter()
            .find(|label| line.starts_with(label))
            .unwrap_or_else(|| panic!("unknown status label: {line:?}"));
            let rest = &line[label.len()..];
            let pad = rest.len() - rest.trim_start().len();
            assert_eq!(
                label.len() + pad,
                9,
                "the value column is {line:?} (expected column 9)"
            );
            assert!(
                line.len() <= 80,
                "widest status line is {} columns",
                line.len()
            );
        }
    }

    /// H3: the marker records its origin and a boot identity, and a marker from an earlier
    /// boot (or a fake future stamp) does not count.
    #[test]
    fn the_manual_fan_marker_is_written_and_expires_with_the_boot() {
        use sv_core::ManualFan;
        let dir = scratch_dir("manual-fan");
        let path = dir.join("manual-fan");

        assert_eq!(
            manual_fan_active(&path, 100),
            ManualFan::Inactive,
            "missing"
        );

        std::fs::write(&path, "").unwrap();
        assert!(
            matches!(manual_fan_active(&path, 100), ManualFan::Invalid(_)),
            "empty"
        );

        std::fs::write(&path, "source=fan-speed\nspeed=50\n").unwrap();
        assert!(
            matches!(manual_fan_active(&path, 100), ManualFan::Invalid(_)),
            "no boottime is a bad value now (round 22)"
        );

        write_manual_fan(&path, 50).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for needle in ["source=fan-speed", "speed=50", "boottime=", "boot_id="] {
            assert!(text.contains(needle), "marker lost {needle:?}: {text}");
        }
        assert_eq!(manual_fan_active(&path, u64::MAX), ManualFan::Active(50));

        std::fs::write(
            &path,
            "source=fan-speed\nboottime=50\nboot_id=not-this-boot\n",
        )
        .unwrap();
        assert_eq!(
            manual_fan_active(&path, u64::MAX),
            ManualFan::Inactive,
            "another boot's marker"
        );

        std::fs::write(&path, "source=fan-speed\nboottime=999999999999\n").unwrap();
        assert_eq!(
            manual_fan_active(&path, 100),
            ManualFan::Inactive,
            "a future stamp is stale"
        );

        // TASKS S13: a stamp with no boot id cannot be proven to belong to this boot, so it
        // is NOT a manual fan (the governor keeps the fan; heat-safe).
        std::fs::write(&path, "source=fan-speed\nboottime=50\n").unwrap();
        assert_eq!(
            manual_fan_active(&path, 100),
            ManualFan::Invalid("no boot_id".to_owned())
        );
        let boot = read_boot_id().expect("the kernel boot id");
        std::fs::write(
            &path,
            format!("source=fan-speed\nspeed=45\nboottime=50\nboot_id={boot}\n"),
        )
        .unwrap();
        assert_eq!(manual_fan_active(&path, 100), ManualFan::Active(45));

        assert!(clear_manual_fan(&path).unwrap());
        assert!(!clear_manual_fan(&path).unwrap());
        assert_eq!(manual_fan_active(&path, 100), ManualFan::Inactive);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
