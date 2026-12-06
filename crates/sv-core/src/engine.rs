//! The governor main loop (DESIGN.md §4.2).
//!
//! This is a 1:1 port of the deployed Python `main()` loop, with the same
//! decisions and the same audit strings, but typed and with injectable
//! clock/temperature/client/journal/host ports so the loop itself can be
//! integration tested offline (DESIGN.md §6 Phase 1/2, §7).
//!
//! Round-20 P2: the loop is I/O-free. Time, temperature, the executor, the
//! journal and every file it used to touch arrive through [`crate::port`];
//! `sv` wires the production adapters and `sv-sim` wires scripted fakes.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::Telemetry;
use crate::config::{ControlMode, GovernorConfig};
use crate::observe::parse_observed;
use crate::port::{Clock, Host, HwClient, Journal, TempSource};
use crate::{Curve, Governor, Observed, PowerLimits, WriteCause};

// Round 31 S5: both moved to the crate root so the controllers do not depend on `engine`.
// The re-exports keep the public paths (`sv_core::engine::DaemonError`, `…::RETRY_BACKOFF_S`).
pub use crate::RETRY_BACKOFF_S;
pub use crate::error::DaemonError;

/// TASKS r142 S1: the number of ordered steps one tick runs. It is a CONSTANT because the
/// docs (`AGENTS.md`, `docs/README.md`, `curve.rs`) and `scripts/check-doc-truth.sh` quote it;
/// a new step must update one number, not four prose lines.
pub const STEPS: usize = 16;

/// How many seconds of BOOTTIME advance may outrun MONOTONIC before it counts as a suspend.
///
/// Both readings are whole seconds with independent truncation, so a normal 5 s tick can
/// differ by 1 s. Three leaves margin and hides at most a sleep shorter than one tick, while
/// still catching the 22 s s2idle cycle that motivated this (r209 S1: it is below
/// `gap_reset = 30`).
const RESUME_MONOTONIC_BIAS_S: u64 = 3;

/// Why a tick gap must be treated as a resume.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ResumeGap {
    /// The BOOTTIME gap alone crossed `gap_reset` (or no monotonic clock is available).
    Long,
    /// BOOTTIME advanced while MONOTONIC did not: a suspend SHORTER than `gap_reset`.
    Suspended { boot: u64, mono: u64 },
}

/// Decide whether this tick follows a suspend.
///
/// `gap` is the BOOTTIME delta (includes suspend), `mono_gap` the MONOTONIC delta (`None`
/// when the host cannot provide one) and `gap_reset` the operator fallback threshold.
///
/// A long gap is always a resume (historical behaviour, and the only signal on hosts or
/// tests without a monotonic clock). A shorter gap is a resume only when the two clocks
/// disagree by more than [`RESUME_MONOTONIC_BIAS_S`]; a slow tick advances both equally.
fn resume_trigger(gap: u64, mono_gap: Option<u64>, gap_reset: u64) -> Option<ResumeGap> {
    if gap > gap_reset {
        return Some(ResumeGap::Long);
    }
    match mono_gap {
        Some(mono) if gap > mono.saturating_add(RESUME_MONOTONIC_BIAS_S) => {
            Some(ResumeGap::Suspended { boot: gap, mono })
        }
        _ => None,
    }
}

/// Everything one tick's later steps need, filled in step by step (round 30 S7).
///
/// It carries the aligned telemetry and the derived skin values, so the curve, PL and fan
/// steps do not re-read or re-derive them (the order stays visible in `step_and_act`).
struct TickContext {
    t: i32,
    now: crate::BootTime,
    telemetry: Telemetry,
    trusted: bool,
    envelope: bool,
    /// The trust-validated skin for the curve (`None` = no reading).
    skin_control: Option<i32>,
    /// The raw skin for the continuous fan.
    skin_for_fan: Option<f32>,
    firmware_drift: bool,
    own_duty: bool,
    applied: bool,
    pl_moved: bool,
    /// The tier ceiling changed this tick (manual or auto), so the PL must be re-asserted.
    tier_changed: bool,
}

/// The governor.
pub struct Daemon<C: Clock, T: TempSource, H: HwClient, J: Journal, Hs: Host> {
    clock: C,
    temps: T,
    hw: H,
    journal: J,
    host: Hs,
    config: GovernorConfig,
    /// The custom power-limit state (round 30 S3): current cap, envelope value, send/step times.
    pl: crate::pl::PlController,
    /// The continuous fan's ownership state (round 30 S2): confirmed duty, PI integral,
    /// pending release, refusal backoff and the fallback window in one place.
    fan: crate::fan::FanController,
    /// Plain loop bookkeeping (round 30 S6): last tick, executor reachability, AC state and
    /// the pending-resume flag.
    loop_state: crate::sensor_runtime::LoopState,
    /// The skin-trust vote and the sensor-loss fail-safe state.
    sensor: crate::sensor_runtime::SensorRuntime,
    /// The policy-file state (round 30 S4): intent, mode, manual marker and their dedup
    /// signatures. The loop reads `policy.intent`/`policy.mode`/`policy.manual_active`.
    policy: crate::policy_state::PolicyState,
    /// The desired-curve ledger, reconcile/bootstrap bookkeeping and the durable-curve pin
    /// state (round 30 S5).
    curve: crate::curve::CurveController,
    /// The `mode=system` hand-back state (round 30 S6).
    handback: crate::sensor_runtime::HandbackState,
    /// The outward-facing state (round 30 S4): published fan source + heartbeat error dedup.
    publish: crate::publish_state::PublishState,
    /// TASKS r109 T151: the turbo guard's hysteresis state.
    guard: crate::TurboGuardState,
    /// TASKS r150 S1: the LAST guard outcome's allow bit. `TurboGuardState::is_allow()` only
    /// says "no hard line has ever blocked us"; it stays true when the guard denied because
    /// the executor/sensor was missing. Before this field, that defect was masked because a
    /// balanced tier requested 1 anyway.
    guard_allow: bool,
    /// TASKS r141 S3: the executor's fan claim as observed THIS tick (before our writes).
    /// The source record is published after the fan step, where it needs this value.
    observed_claim: String,
    /// TASKS r164 S4: the fan gate and target in force THIS tick (`None` until the first
    /// fan step). Published next to the fan source so `sv status --json` can show both.
    fan_gate: Option<crate::fan::Gate>,
    fan_target_c: Option<i32>,
    /// TASKS r143 S1: the last `(control, no_turbo, epp)` published to `lever`.
    last_lever: Option<(crate::ControlMode, u8, &'static str)>,
    /// When `lever-dirty` was last written (the 60 s retry bound while a mismatch holds).
    last_dirty_attempt: Option<crate::BootTime>,
    /// When `lever` was last attempted after a FAILED write (same bound).
    last_lever_attempt: Option<crate::BootTime>,
    /// Whether the current mismatch was already journalled (once per episode).
    dirty_logged: bool,
    /// TASKS r147 S1: the unsupported-platform line was journalled once.
    platform_logged: bool,
}

impl<C: Clock, T: TempSource, H: HwClient, J: Journal, Hs: Host> std::fmt::Debug
    for Daemon<C, T, H, J, Hs>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("config", &self.config)
            .field("ledger", &self.curve.gov.ledger)
            .field("pending_resume", &self.loop_state.pending_resume)
            .finish_non_exhaustive()
    }
}

impl<C: Clock, T: TempSource, H: HwClient, J: Journal, Hs: Host> Daemon<C, T, H, J, Hs> {
    /// Build a governor. Reads the initial status once to seed `desired`
    /// (exactly like the Python `main()`), then is purely reactive.
    pub fn new(clock: C, temps: T, hw: H, journal: J, host: Hs, config: GovernorConfig) -> Self {
        let value = hw.status();
        let desired = value
            .as_ref()
            .map(parse_observed)
            .and_then(Observed::curve)
            .unwrap_or(Curve::Cool);
        let start = clock.boot_time();
        let pl_current = config
            .pl_watts
            .and_then(|watts| PowerLimits::new(watts, watts).ok());
        // TASKS r67 T84: the WRITER outlives the decider. Rebuild the PL regime from the
        // executor's own status instead of assuming `TierEnvelope`:
        //   * `vendor` -> we restarted inside a 0xFF episode: start there, and let `want`
        //                 decide whether to stay (write nothing) or leave (a real hand-back);
        //                 a silent envelope assert under SEPL(0) may not even take effect.
        //   * unknown  -> the EC may still hold 0xFF (a refused/partial exit before the
        //                 restart), so owe ONE hand-back before the envelope writes.
        // `None` (old reply, or a test double that does not model PL) stays INERT: the
        // default must never turn every test into an EC writer.
        let mut pl = crate::pl::PlController::new(pl_current);
        // TASKS r127 T219: starting INSIDE 0xFF with a cold fan is the other half of the
        // reconnect path -- the first telemetry tick gates it through staging.
        let mut vendor_gate_due = false;
        if let Some(state) = value.as_ref().and_then(|view| view.pl.as_ref()) {
            if state.mode.as_deref() == Some("vendor") {
                pl.set_mode(crate::pl::PlMode::VendorPerf);
                vendor_gate_due = true;
                journal.event("pl: rebuilt from executor status (vendor)");
            } else if !state.known {
                // TASKS r71 T97: only a governor that MANAGES PL may owe a hand-back. A
                // config with no `pl_per_tier` and no `pl_watts` means "never touch
                // 0xCA/0xCB" -- and it cannot have left 0xFF behind either: the only way into
                // vendor is `vendor_perf`, which `validate()` refuses without `pl_per_tier`.
                // Clearing here would write SEPL(1) once and nothing would ever lift the
                // machine off the eco table again.
                if pl_authority(&config) {
                    pl.owe_exit();
                    journal.event("pl: state unknown; owing one hand-back");
                } else {
                    journal.event(
                        "pl: state unknown; not touching it (this config does not manage PL)",
                    );
                }
            } else {
                // Envelope/none: nothing to rebuild, but say so -- an operator restarting the
                // governor wants to see that the executor's state was READ, not assumed.
                let label = state.mode.as_deref().unwrap_or("unknown");
                journal.event(&format!("pl: rebuilt from executor status ({label})"));
            }
        }
        Self {
            clock,
            temps,
            hw,
            journal,
            host,
            curve: crate::curve::CurveController::new(
                Governor::new(start, desired, config.params.clone()),
                start,
            ),
            config,
            loop_state: crate::sensor_runtime::LoopState {
                vendor_gate_due,
                ..crate::sensor_runtime::LoopState::default()
            },
            sensor: crate::sensor_runtime::SensorRuntime::default(),
            pl,
            fan: crate::fan::FanController::default(),
            policy: crate::policy_state::PolicyState::default(),
            handback: crate::sensor_runtime::HandbackState::default(),
            publish: crate::publish_state::PublishState::default(),
            guard: crate::TurboGuardState::default(),
            guard_allow: false,
            observed_claim: String::new(),
            fan_gate: None,
            fan_target_c: None,
            last_lever: None,
            last_dirty_attempt: None,
            last_lever_attempt: None,
            dirty_logged: false,
            platform_logged: false,
        }
    }

    /// Run until the clock asks us to stop (never, in production).
    pub fn run(&mut self) -> Result<(), DaemonError> {
        let retired = retired_suffix(&self.config.warnings);
        // TASKS r118 T204: the banner used to call `on_battery()` before the first AC read, so
        // `battery_now` was still `None`, the fail-safe said "battery", and it printed
        // `pl=10/10W` while the very same tick sent `17/17W` (measured 2026-11-17 18:11:58).
        // Say it is pending instead of guessing the wrong side of the fail-safe.
        let pl_text = if self.loop_state.battery_now.is_none() {
            "? (AC read pending)".to_owned()
        } else {
            self.pl_limits()
                .map_or_else(|| "off".to_owned(), |limits| limits.to_string())
        };
        self.journal.event(&format!(
            "start: desired={} low={} gate={} hyst={}C interval={}s bootstrap={:?} pl={pl_text}{retired}",
            self.curve.desired(),
            self.curve.params().low,
            self.curve
                .params()
                .skin_gate_c
                .map_or("off".to_owned(), |g| format!("{g}C")),
            self.curve.params().skin_gate_hyst_c,
            self.curve.params().interval,
            self.curve.params().bootstrap_at,
        ));
        let mut ticks: u64 = 0;
        loop {
            if self.clock.should_stop() {
                break;
            }
            if let Some(max) = self.config.max_ticks
                && ticks >= max
            {
                break;
            }

            let now = self.clock.boot_time();
            let mono = self.clock.monotonic_time();
            if let Some(last) = self.loop_state.last_tick {
                let gap = now.saturating_since(last);
                let mono_gap = self
                    .loop_state
                    .last_monotonic
                    .zip(mono)
                    .map(|(prev, cur)| cur.saturating_sub(prev));
                if let Some(trigger) = resume_trigger(gap, mono_gap, self.curve.params().gap_reset)
                {
                    match trigger {
                        ResumeGap::Long => self.journal.event(&format!(
                            "gap {gap}s > {}s (suspend/resume?), resetting the skin settle window",
                            self.curve.params().gap_reset
                        )),
                        // r209 S1: a 22 s s2idle cycle is below `gap_reset = 30`, so the old
                        // BOOTTIME-only check stayed silent and quiet was only re-applied on the
                        // next `reassert_quiet` heartbeat (measured 12 m 35 s). BOOTTIME moved,
                        // MONOTONIC did not: that is proof of a suspend, not of a slow tick.
                        ResumeGap::Suspended { boot, mono } => self.journal.event(&format!(
                            "resume: BOOTTIME +{boot}s, MONOTONIC +{mono}s \
                             (suspend shorter than gap_reset={}s), forcing a re-assert",
                            self.curve.params().gap_reset
                        )),
                    }
                    // A resume moves every sensor at once: restart the skin settle window so the
                    // transient is not judged as a sensor fault (SKIN-THERMAL §9.4-3).
                    self.sensor.note_gap(now);
                    // WAK->REFM may have overwritten 0x79 while we slept.
                    self.loop_state.pending_resume = true;
                    // A write that landed before the sleep must not swallow this event: it is
                    // a resume, not a retry (measured 2026-12-05: a bootstrap write 32 s
                    // before the 22 s sleep delayed the re-assert by a full backoff).
                    self.curve.note_resume();
                }
            }
            self.loop_state.last_tick = Some(now);
            self.loop_state.last_monotonic = mono;
            // Round 26 S13: one AC read per tick, shared by the battery cap, the PL envelope
            // and the effective-tier journal (it used to be re-read 2-3 times).
            self.loop_state.battery_now = self.host.on_battery();
            // TASKS r127 T219: one sample per tick, so the 0xFF rebuild gate sees the load of
            // the LAST TICK (not an average across the executor's downtime).
            self.loop_state.busy_pct = self.host.cpu_busy_pct();
            // TASKS r154: `cpu_busy_pct` parsed /proc/stat once and cached this tick's
            // per-core count; this call is a read of that cache, not a new file read.
            if let Some((busy, ncpu)) = self.host.cpu_busy_cores() {
                self.loop_state.busy_cores = Some(busy);
                self.loop_state.ncpu = Some(ncpu);
            } else {
                self.loop_state.busy_cores = None;
                self.loop_state.ncpu = None;
            }

            // The user's tier is an INPUT to the single decision maker, not a second writer
            // (TASKS T3): read it here, and let `step_and_act` turn it into the governor's
            // own curve/limit choice.
            // Liveness beacon for the external sentinel (§11.3(a)): touch it
            // every tick so a stale file means this process is hung, not merely
            // quiet. Best-effort — never let it disturb the control loop. It runs BEFORE
            // the platform gate: a dormant-serving governor is alive, just not driving.
            self.touch_heartbeat(now);

            // TASKS r147 S1: the platform decision gates EVERY writer. Unsupported (or
            // unknown) without `--force-platform` -> dormant-serving: no EC request, no
            // lever/dirty, no policy write; the heartbeat above keeps the sentinel calm.
            let platform = self.host.platform();
            if !platform.may_drive() {
                if !self.platform_logged {
                    let reason = match platform.supported {
                        Some(false) => format!("platform {} is not supported", platform.id_text()),
                        _ => "the platform could not be determined".to_owned(),
                    };
                    self.journal.event(&format!(
                        "{reason} (this build drives the {} EC contract); serving without \
                         driving: no EC request, no lever, no policy write",
                        crate::platform::SUPPORTED_PREFIX
                    ));
                    self.platform_logged = true;
                }
                ticks += 1;
                if self.config.once {
                    break;
                }
                self.clock
                    .sleep(Duration::from_secs(self.curve.params().interval));
                continue;
            }
            self.platform_logged = false;

            self.refresh_intent();
            self.refresh_mode();
            self.refresh_manual(now.0);
            self.ac_edge_step(now);
            self.note_effective_tier();

            match self.temps.read() {
                None => {
                    let first = self.sensor.on_loss_edge();
                    if first {
                        self.journal
                            .event("no temperature sensor; fail-safe cool + release");
                    }
                    // TASKS r109 T151: a missing temp source is a non-thermal deny.
                    self.guard_step(None, now, None);
                    // TASKS S4: skipping the whole decision used to freeze the machine in
                    // whatever state it was in -- including quiet + 0 % duty, which is not a
                    // fail-safe. The loss itself is the emergency; act on it.
                    self.handle_sensor_loss(now, first);
                    // TASKS r145 S1: the guard just denied (no die reading), and the root
                    // applier now trusts the LEVER -- publish it here too, or the file keeps
                    // the pre-loss `no_turbo=0` while `sv policy` says 1.
                    self.lever_step(now);
                }
                Some(t) => {
                    if self.sensor.is_down() {
                        self.journal.event("temperature sensor back");
                        // A resume is the same shape: the world moved while we could not see
                        // it, so re-run the self-check and force one release/reconcile.
                        self.sensor.on_recovered();
                        self.curve.require_self_check();
                        self.loop_state.pending_resume = true;
                        self.fan.on_resume();
                    }
                    if let Err(err) = self.step_and_act(t, now) {
                        self.journal.fatal(&format!(
                            "{err} -- a FATAL error: the loop stops here (systemd restarts the \
                             unit); the EC keeps its last state until then"
                        ));
                        return Err(err);
                    }
                }
            }

            ticks += 1;
            // TASKS r114 T171: `--once` has done its one tick; sleeping five more seconds
            // before exiting is pure latency (measured 5.07 s). `--max-ticks` keeps the old
            // sleep so the `sv-sim` traces stay byte-identical.
            if self.config.once {
                break;
            }
            self.clock
                .sleep(Duration::from_secs(self.curve.params().interval));
        }
        Ok(())
    }

    /// One decision tick: a thin orchestrator over [`STEPS`] ordered steps (round 30 S7). Each
    /// step lives in its controller; the order below is load-bearing (task book "顺序约束").
    fn step_and_act(&mut self, t: i32, now: crate::BootTime) -> Result<(), DaemonError> {
        // TASKS r109 T151: the guard runs in EVERY mode, before the early return of system
        // mode. In sv mode it reuses the telemetry read below; in system mode it takes one
        // extra read-only telemetry sample (no EC writes, no hand-back).
        let system = self.policy.mode == ControlMode::System;
        if system {
            let telemetry = self.hw.telemetry();
            self.guard_step(Some(t), now, telemetry.as_ref());
            // TASKS r143 S1: system mode still owns `no_turbo`; EPP belongs to PPD.
            self.lever_step(now);
        }
        if self.system_step(now) {
            return Ok(());
        }
        // Steps 3-4: one aligned telemetry snapshot, and the reconnect re-arm.
        let Some(telemetry) = self.telemetry_step(now) else {
            if !system {
                self.guard_step(Some(t), now, None);
            }
            // TASKS r145 S1: an unreachable executor is a guard-deny path too; the lever must
            // carry that verdict (the applier no longer re-derives it from `sv policy`).
            self.lever_step(now);
            return Ok(());
        };
        if !system {
            self.guard_step(Some(t), now, Some(&telemetry));
        }
        // Round 33 S3: choose the tier from the AC load BEFORE the PL/curve steps, publish it
        // for `sv-epp`/the CLI, and react to a tier-ceiling change.
        let auto = self.policy.step_auto(
            now,
            self.loop_state.busy_pct,
            self.loop_state.busy_cores,
            self.loop_state.ncpu,
            telemetry.power_watts,
            self.loop_state.battery_now,
            self.sensor.is_down(),
            &mut self.journal,
        );
        if self.policy.intent == crate::Intent::Auto {
            self.publish.publish_auto(
                &auto,
                now,
                &self.host,
                &mut self.journal,
                self.config.dry_run,
            );
        }
        let ceiling =
            crate::pl_loop_ceiling(self.policy.ac_tier().pl_envelope_w(), self.on_battery());
        let tier_changed = self.pl.apply_tier(ceiling, now);
        // Step 5: firmware drift + the durable-curve pin.
        let firmware_drift = self.firmware_step(&telemetry, now);
        // Steps 6-8: claim reconciliation, classification + publish, skin-trust vote.
        let mut ctx = self.observe_step(t, now, telemetry);
        ctx.firmware_drift = firmware_drift;
        ctx.tier_changed = tier_changed;
        // Steps 9-11: curve want, preflight, N1 deferral, bootstrap/periodic/external, apply.
        self.curve_step(&mut ctx)?;
        // Step 12: the VR/die PL envelope.
        self.pl_step(&mut ctx);
        // Step 13: the continuous fan (PI/latch/acquire-release/backoff/fallback).
        self.fan_step(&mut ctx);
        // Step 14: PL re-assert.
        self.reassert_step(&ctx);
        // Step 15: publish the fan source with what the controllers hold NOW (TASKS r141 S3).
        // It has to be last: the pre-write claim cannot describe a duty this tick turned on.
        self.publish_step(&ctx);
        // Step 16: publish the OS lever and ask the root applier only when the machine
        // disagrees (TASKS r143 S1). Last, so the auto tier chosen this tick is reflected.
        self.lever_step(now);
        Ok(())
    }

    /// TASKS r109 T151: evaluate the turbo guard and publish it. `telemetry` is `None` when the
    /// executor did not answer; `die` is `None` when the temperature source failed.
    fn guard_step(
        &mut self,
        die: Option<i32>,
        now: crate::BootTime,
        telemetry: Option<&Telemetry>,
    ) {
        let input = crate::TurboGuardInput {
            now: now.0,
            on_battery: self.loop_state.battery_now,
            sv_manual_tier: self.policy.mode == ControlMode::Sv
                && !matches!(self.policy.intent, crate::Intent::Auto),
            mode_source: self.policy.mode_source,
            skin1: telemetry.and_then(|t| t.skin1),
            skin2: telemetry.and_then(|t| t.skin2),
            vr: telemetry.and_then(|t| t.vr_c),
            die,
            executor_ok: telemetry.is_some(),
            // TASKS r129 T223: short-circuits, so the probe only runs on a tick the executor
            // did not answer -- a mailbox that exists means an executor SHOULD be there
            // (`Broken`, keep denying); a missing one means the firmware owns fan/PL (`Dark`).
            no_ec_writer: telemetry.is_none() && !self.hw.ec_writer_present(),
        };
        let outcome = self.guard.step(input);
        self.guard_allow = outcome.allow;
        self.publish.publish_guard(
            &outcome,
            now,
            &self.host,
            &mut self.journal,
            self.config.dry_run,
        );
    }

    /// Steps 1-2. Returns true when the tick is fully handled by `system` mode.
    fn system_step(&mut self, now: crate::BootTime) -> bool {
        if self.policy.mode == ControlMode::System {
            if !self.handback.dormant {
                self.handback.enter(now);
                // The manual marker is the CLI's claim, not the EC's: entering `system` means the
                // governor stops driving, so leaving it behind would make `fan src manual` look
                // alive after the return to `sv` even though the fan was released (TASKS S1).
                self.clear_manual_marker();
                self.release_to_system(now, true, true, false);
            } else if self.handback.pending() {
                // A refused release is retried on the cool heartbeat, NEVER per tick: `0x77` is
                // an EC write and a refusing executor must not see a 5 s storm (TASKS S1).
                let reassert_cool = self.curve.params().reassert_cool;
                if self.handback.retry_due(now, reassert_cool) {
                    self.journal
                        .event("mode=system: retrying the hand-back (fan/PL not confirmed)");
                    // TASKS S1b: a human who sets a speed while our release is still pending OWNS
                    // the fan; the hand-back helper defers both halves and says so.
                    let manual = self.policy.manual_active;
                    let (fan, pl) = self.handback.retry_halves(manual, &mut self.journal);
                    self.release_to_system(now, fan, pl, manual);
                }
            }
            return true;
        }
        if self.handback.dormant {
            self.handback.resume();
            // A resume is a re-entry to the loop: re-run the protocol self-check and rebind the
            // cold-boot schedule (the EC lifecycle may have moved while we were dormant).
            // `_FSL` is likewise unknowable after the release/absence window, so force one.
            self.fan.on_resume();
            self.curve.require_self_check();
            self.curve.reset_bootstrap(now);
            // The skin/die moved while dormant; judging the first tick against the old
            // last_skin/last_die could fake a freeze (2026-11-07 R3).
            self.sensor.note_gap(now);
            self.journal.event("mode=sv: resuming the closed loop");
        }
        false
    }

    /// Steps 3-4: one aligned snapshot per tick; a missing executor is not an error.
    fn telemetry_step(&mut self, now: crate::BootTime) -> Option<Telemetry> {
        let Some(telemetry) = self.hw.telemetry() else {
            if !self.loop_state.daemon_down {
                self.journal.event("daemon unreachable; will keep retrying");
                self.loop_state.daemon_down = true;
            }
            return None;
        };
        if self.loop_state.daemon_down {
            self.journal.event("daemon reachable again");
            self.loop_state.daemon_down = false;
            // The executor restarted: its claim is back to bare `auto`, but the EC registers
            // (including `_FSL`) survived. Our recorded duty is no longer evidence of anything,
            // so force one release on the next duty-0 tick.
            self.fan.on_reconnect();
            // TASKS S2 (F3): the restarted executor does not know what cap the EC still
            // holds, so re-send ours on this very tick rather than at the next heartbeat.
            self.pl.on_reconnect();
            // TASKS r67 T84 / r125 T217: the same rebuild as at startup, but the EC's `EPLE`
            // is the TRUTH and the executor's `pl_mode`/`known` is memory. After a bare
            // `sv-hw` restart that memory is empty while the EC may still be at 0xFF; the old
            // order looked at `known` first, owed a hand-back, and dropped the 0xFF at the
            // next tick -- before the operator's own `pl --reset` could run (measured 07:55).
            match Self::vendor_truth_of(&telemetry) {
                crate::VendorTruth::Inside => {
                    // `EPLE=0x0` (or, with AML unreadable, a `vendor` claim): stay inside.
                    // TASKS r127 T219: but do not inherit 0xFF with a cold fan -- a busy
                    // machine goes through staging first (caps, then the fan, then 0xFF).
                    match self.busy_now() {
                        Some(busy) => {
                            self.rebuild_vendor(&telemetry, now, "after reconnect", busy);
                        }
                        None => {
                            // No CPU delta yet (a reconnect right after startup): decide on
                            // the next tick instead of guessing "idle".
                            self.loop_state.vendor_gate_due = true;
                        }
                    }
                }
                crate::VendorTruth::Left(source) => {
                    // TASKS r125 T217 / r126 T218: the EC has CONFIRMED it left 0xFF, so end
                    // ANY episode -- `VendorPerf` (a vendor loop would write nothing) AND
                    // `Staging` (a surviving staging episode would stage again and pull 0xFF
                    // back, undoing the external exit) -- and VOID any owed hand-back (an owed
                    // exit would clear an EC that already left). No EC write here:
                    // `pl.on_reconnect()` already cleared `last_send`, so this tick's
                    // re-assert writes the tier cap.
                    if self.pl.mode() == crate::pl::PlMode::TierEnvelope {
                        // `set_mode` would be a no-op, so the owed exit needs its own line.
                        self.pl.clear_exit_pending();
                    } else {
                        self.pl.set_mode(crate::pl::PlMode::TierEnvelope);
                    }
                    self.journal.event(&format!(
                        "pl: the EC is out of 0xFF after reconnect ({source}); the tier \
                         envelope governs"
                    ));
                }
                crate::VendorTruth::Unknown => {
                    // No AML answer: fall back to the executor's memory, exactly as before.
                    // An unknown state after a restart is the one case where owing a hand-back
                    // is the safe direction (the EC may still hold `SEPL(0)`).
                    if let Some(state) = telemetry.status.pl.as_ref() {
                        if state.mode.as_deref() == Some("vendor") {
                            self.pl.clear_exit_pending();
                            self.pl.set_mode(crate::pl::PlMode::VendorPerf);
                            self.journal
                                .event("pl: rebuilt from executor status after reconnect (vendor)");
                        } else if !state.known {
                            // TASKS r71 T97: same authority gate as at startup (a PL-less
                            // config cannot have left 0xFF, and a clear would be the only PL
                            // write it ever makes).
                            if pl_authority(&self.config) {
                                self.pl.owe_exit();
                                self.journal.event(
                                    "pl: state unknown after reconnect; owing one hand-back",
                                );
                            } else {
                                self.journal.event(
                                    "pl: state unknown after reconnect; not touching it \
                                     (this config does not manage PL)",
                                );
                            }
                        } else {
                            let label = state.mode.as_deref().unwrap_or("unknown");
                            self.journal.event(&format!(
                                "pl: rebuilt from executor status after reconnect ({label})"
                            ));
                        }
                    }
                }
            }
            self.curve.require_self_check(); // re-run self-check after reconnect
            // Erratum B6: a reconnect means the executor (and thus the EC
            // lifecycle) restarted, so rebind the cold-boot schedule.
            self.curve.reset_bootstrap(now);
            // The vote reads a single snapshot; a reconnect is a fresh start, not a sensor
            // fault, so restart the settle window (§9.1/§9.4).
            self.sensor.note_gap(now);
        }
        // TASKS r127 T219: the startup rebuild (executor status said `vendor`) gets the same
        // gate on the first snapshot that can answer. The first tick after a restart has no
        // CPU delta yet, so it waits one tick instead of guessing "idle".
        if self.loop_state.vendor_gate_due
            && let Some(busy) = self.busy_now()
        {
            self.loop_state.vendor_gate_due = false;
            self.rebuild_vendor(&telemetry, now, "at startup", busy);
        }
        Some(telemetry)
    }

    /// TASKS r127 T219: rebuild a CONFIRMED 0xFF regime without a cold-fan power spike.
    ///
    /// The EC says it is inside the firmware 0xFF policy (`EPLE=0x0`). Entering that policy
    /// normally waits for the fan to be in position; a reconnect/startup used to inherit it
    /// with a 0 % fan, so full power hit a stopped fan (measured 36-39 W, die 87-90 C, until
    /// the turbo guard cut boost). When the machine is BUSY and the fan is NOT in position we
    /// reuse staging instead: the caps go to eco -> 17/20 (power first) and the fan is driven
    /// to 100 %, then the existing gate (duty >= 90 % x5, VR <= 48) decides when 0xFF may come
    /// back. Idle keeps 0xFF silently (no noise), and a fan already in position keeps it too.
    ///
    /// The busy test uses the same `vendor_min_busy_pct` threshold. The normal entry's
    /// two-tick counter exists to avoid paying eco + 100 % for a one-tick blip; on a 0xFF
    /// rebuild, waiting with a stopped fan IS the spike we remove. When the CPU sample is not
    /// available yet (the first tick after a restart), the caller waits one tick instead of
    /// treating it as idle.
    ///
    /// A surviving `override:>=90 %` claim means the EC is ALREADY leaning on the fan (our own
    /// vendor lean outlived the restart): it is adopted so the first fan step does not release
    /// `_FSL` to 0 -- that release is the first half of the spike.
    fn rebuild_vendor(
        &mut self,
        telemetry: &Telemetry,
        now: crate::BootTime,
        when: &str,
        busy: bool,
    ) {
        // TASKS r128 T220: "in position" is the EXECUTOR'S CLAIM (`override:>=90 %`) plus
        // VR <= 48 -- never `self.fan.duty()`, which is the governor's memory of the previous
        // episode. After a `sv-hw` restart the claim is back to `auto` while the old duty still
        // reads 90 %, and the first fan step then releases `_FSL`: trusting the old duty was
        // r127's 38 W spike (measured 11:06).
        let claim_duty = telemetry
            .status
            .fan
            .strip_prefix("override:")
            .and_then(|duty| duty.parse::<u8>().ok())
            .filter(|duty| *duty >= crate::pl::STAGING_READY_DUTY_PCT);
        if let Some(duty) = claim_duty
            && self.fan.duty() != duty
        {
            self.fan.note_manual_retake(duty);
        }
        let vr_ok = telemetry
            .vr_c
            .is_some_and(|vr| vr <= crate::VENDOR_VR_SOFT_C);
        if claim_duty.is_some() && vr_ok {
            self.pl.clear_exit_pending();
            self.pl.set_mode(crate::pl::PlMode::VendorPerf);
            self.journal.event(&format!(
                "pl: rebuilt from the EC {when} (EPLE=0x0: still in the firmware 0xFF policy; \
                 fan in position: claim {})",
                telemetry.status.fan
            ));
            return;
        }
        if !busy {
            self.pl.clear_exit_pending();
            self.pl.set_mode(crate::pl::PlMode::VendorPerf);
            self.journal.event(&format!(
                "pl: rebuilt from the EC {when} (EPLE=0x0: still in the firmware 0xFF policy; \
                 idle: no fan needed)"
            ));
            return;
        }
        if self.pl.staging_blocked(now) {
            // TASKS r128 T221: a recent staging timeout means the fan could not be put in
            // position; opening 0xFF now would be the same cold-fan spike. Keep the tier
            // envelope until the block expires (or the next staging succeeds).
            self.pl.set_mode(crate::pl::PlMode::TierEnvelope);
            self.journal.event(&format!(
                "pl: the EC is in 0xFF {when} with a cold fan, but staging is blocked by a \
                 recent timeout; keeping the tier envelope (no 0xFF until the gate can run)"
            ));
            return;
        }
        self.begin_staging(now);
        self.journal.event(&format!(
            "pl: the EC is in 0xFF {when} but the fan is not in position (claim {}, VR {:?}C); \
             staging first (eco -> 17/20, fan to 100 %)",
            telemetry.status.fan, telemetry.vr_c
        ));
    }

    /// Step 5: observe `CEFM`/`EPLE`; pin on the first known tick, a drift, or a retry.
    fn firmware_step(&mut self, telemetry: &Telemetry, now: crate::BootTime) -> bool {
        // OWNERSHIP.md §2.4: the firmware re-derives CEFM/EPLE on every WAK/SEFM/SEPL, so a
        // change from the last tick means an external writer or a wake moved the policy layer.
        // A failed `state` read leaves the AML map unknown (§7.1 #1): treat it as UNKNOWN,
        // never as "moved". TASKS S4: the same holds for a single failed register, which is
        // why BOTH keys must be present.
        let reassert_cool = self.curve.params().reassert_cool;
        let firmware = self.curve.firmware.observe(
            telemetry.aml.as_ref(),
            now,
            reassert_cool,
            &mut self.journal,
        );
        if firmware.pin_now {
            let pinned = self.curve.firmware.pin_if_needed(
                now,
                &mut self.hw,
                &mut self.journal,
                self.config.dry_run,
                reassert_cool,
            );
            // TASKS r86 T110: pinning writes SEFM, i.e. the executor's claim becomes
            // `auto:<curve>`. Mark it as OUR change so the next fan step re-writes the duty.
            if pinned {
                self.fan.note_claim_change();
            }
        }
        firmware.drift
    }

    /// Steps 6-8: claim reconciliation (before the classifier), publication (before the fan
    /// write), then the skin-trust vote and the two derived skin values.
    fn observe_step(&mut self, t: i32, now: crate::BootTime, telemetry: Telemetry) -> TickContext {
        // The source is an OBSERVATION, not a control input (2026-11-07 R2).
        let claim = telemetry.status.fan.clone();
        // TASKS S4 (round 26): an external writer releases `_FSL` without telling us; the claim
        // moves to `auto:*` while our recorded duty still says we own the fan. Treat the claim
        // as fact, drop the stale duty and let this tick re-acquire. Key on the CLAIM, not
        // `fan_source` (the classifier also requires `!release_pending`).
        if self.fan.reconcile_claim(
            self.config.fan_continuous,
            &claim,
            self.policy.manual_active,
        ) {
            self.journal.event(&format!(
                "claim no longer matches our duty ({claim}); re-acquiring the fan"
            ));
        }
        let fan_source = self.fan.source(
            self.config.fan_continuous,
            &claim,
            self.policy.manual_active,
        );
        // TASKS r141 S3: the source file is published AFTER the fan step (see
        // `publish_step`): at a load edge the pre-write claim is `auto:<curve>`, the fan step
        // turns the duty on, and only then can the record say `continuous duty=<n>`.
        // r199 A6: the old `let _ = fan_source;` was a no-op; `fan_source` is used below.
        self.observed_claim = claim;
        let skin_sample = crate::SkinSample {
            skin1: telemetry.skin1,
            skin2: telemetry.skin2,
            die_c: Some(t),
            vr_c: telemetry.vr_c,
            power_w: telemetry.power_watts,
            // TASKS r41 S3: ALWAYS pass the duty while the continuous fan is configured.
            // Gating it on `fan_source == Continuous` made the "fan re-acquired" edge
            // unreachable in production: at idle the duty is 0 and the source is `Released`
            // (or `Ec` right after a hand-back), so the first loaded tick arrived as
            // `None -> Some(n)` and the settle window never restarted -- the exact sample
            // r40 S1 needed. `fan_source` still drives the freeze vote's history reset.
            fan_duty_pct: fan_duty_for_vote(self.config.fan_continuous, self.fan.duty()),
            fan_source: Some(fan_source),
            // TASKS r36 S1: the die-envelope vote does not apply while the fan is released at
            // idle (the relation it encodes assumes the fan is in the loop).
            idle_released: self.config.fan_continuous
                && self.fan.duty() == 0
                && telemetry
                    .power_watts
                    .is_some_and(|power| power < self.config.fan_idle_power_w),
        };
        let outcome = self.sensor.observe(&skin_sample, now);
        if outcome.load_edge {
            self.journal.event(&format!(
                "load edge: trust settle restarted (power step / fan re-acquired; skin={:?} die={}C)",
                telemetry.skin1, t
            ));
        }
        let trusted = outcome.trusted;
        if outcome.changed {
            if trusted {
                self.journal
                    .event("skin trust restored: back on the measured skin path");
            } else {
                // The die-envelope fallback only exists when `skin_trust` is enabled; saying
                // "driving the fan from the die envelope" with the vote off was a lie
                // (2026-11-07 R5).
                let reason = &outcome.reason;
                if self.config.skin_trust {
                    self.journal.event(&format!(
                        "skin trust lost ({reason}): driving the fan from the die envelope"
                    ));
                } else {
                    self.journal.event(&format!(
                        "skin trust lost ({reason}); skin_trust is off, keeping the measured path"
                    ));
                }
            }
        }
        let envelope = self.config.skin_trust && !trusted;
        // When the skin is untrusted, the curve AND the fan both fall back to the SAME
        // conservative die-based estimate (L1) -- computed once so the two never drift apart.
        let envelope_skin = envelope.then(|| crate::skin_hi_c(t, telemetry.power_watts));
        // §10②: the CURVE must read this VALIDATED value, never the raw reading.
        let skin_control = envelope_skin.or_else(|| skin_sample.skin_max());
        // v2.0.6: the continuous FAN takes the RAW skin (sub-degree resolution).
        let skin_for_fan = match envelope_skin {
            Some(hi) => Some(hi as f32),
            None => telemetry.skin_raw_c,
        };
        TickContext {
            t,
            now,
            telemetry,
            trusted,
            envelope,
            skin_control,
            skin_for_fan,
            firmware_drift: false,
            own_duty: false,
            applied: false,
            pl_moved: false,
            tier_changed: false,
        }
    }

    /// Steps 9-11: the skin-first curve decision, preflight and the reconcile/apply.
    fn curve_step(&mut self, ctx: &mut TickContext) -> Result<(), DaemonError> {
        let prev = self.curve.desired();
        // Skin-first: safety branches pin Cool; otherwise the red line + hysteresis decide, and
        // a released curve is Quiet. §10②: decide on the TRUST-VALIDATED skin.
        let inputs = crate::SkinInputs {
            skin_c: ctx.skin_control,
            die_c: Some(ctx.t),
        };
        let params = self.curve.params();
        let want_raw = crate::skin_desired(
            inputs,
            params.die_reflex_c,
            params.skin_gate_c,
            params.skin_gate_hyst_c,
            prev,
        );
        // While the skin is untrusted we cannot confirm the surface is cool, so the curve
        // fails SAFE to cool -- never release to the eco curve on a reading we rejected.
        let want = if ctx.envelope { Curve::Cool } else { want_raw };
        if want != prev {
            self.journal.event(&format!(
                "skin-first: skin={:?}C die={}C trusted={}: {prev} -> {want}",
                ctx.skin_control, ctx.t, ctx.trusted
            ));
        }
        self.curve.set_desired(want);
        // TASKS S3 (N1): a positive `override:<n>` can be OUR OWN continuous duty; the curve
        // controller uses this to defer a bootstrap point instead of treating it as manual.
        ctx.own_duty = self.fan.own_duty(
            self.config.fan_continuous,
            &ctx.telemetry.status.fan,
            self.policy.manual_active,
        );
        let desired = self.curve.desired();
        // TASKS r164 S1/S2, r165 S1: this is the LOOSER of the two boot predicates -- it decides
        // the bootstrap RELEASE, not the initial gate. `first_gate` needs power<7 and skin<=33;
        // here the machine is only "load-shaped" at power>=10 or skin>36 or die>=85. So in the
        // 7-10 W / 33-36 C band the first tick is Load but a due bootstrap still releases the
        // governor's own duty to Idle. Do not replace this with the gate's Idle condition.
        let boot_cool = !crate::fan::boot_load_shaped(
            ctx.telemetry.power_watts,
            ctx.skin_for_fan.map(|skin| skin.round() as i32),
            ctx.t,
            self.config.fan_target_idle_c,
            self.config.fan_load_power_w,
        );
        let outcome = self.curve.plan_and_apply(
            crate::curve::CurveInput {
                t: ctx.t,
                value: &ctx.telemetry.status,
                desired,
                own_duty: ctx.own_duty,
                fan_duty: self.fan.duty(),
                boot_cool,
                resume: self.loop_state.pending_resume,
                external: ctx.firmware_drift,
                now: ctx.now,
                dry_run: self.config.dry_run,
            },
            &mut self.hw,
            &mut self.journal,
        )?;
        ctx.applied = outcome.applied;
        // TASKS r164 S2: the bootstrap released our own duty on a cool machine. The fan
        // controller must follow in the SAME tick: left in Load, the fan step below would aim
        // at the 28 C load target and re-acquire `_FSL`, undoing the release.
        // TASKS r165 S2: a DRY RUN writes neither `_FSL` nor the fan state, so it must not claim
        // the release happened (and must not move our in-memory gate either). `curve.rs` already
        // says `[dry-run] would release the continuous fan`; keep that wording and make this
        // edge conditional too.
        if let Some(at) = outcome.bootstrap_released {
            if self.config.dry_run {
                self.journal.event(&format!(
                    "[dry-run] fan gate would go idle (bootstrap@{at}s would release the \
                     continuous fan; {}C)",
                    ctx.t
                ));
            } else {
                self.fan.force_idle();
                self.journal.event(&format!(
                    "fan gate: -> idle (bootstrap@{at}s released the continuous fan; {}C)",
                    ctx.t
                ));
            }
        }
        if outcome.applied {
            self.loop_state.pending_resume = false;
        }
        Ok(())
    }

    /// TASKS r38 S1: enter/leave the firmware's 0xFF policy for the performance tier.
    ///
    /// Entry is `ClearPowerLimits(None)` then `ApplySystemPowerProfile{Performance}`: the clear
    /// is not decoration -- the apply sequence appends `ctx.desired_limits` when it is set, so
    /// without it the 0xFF is immediately overwritten by 17/20 (measured in r37).
    fn vendor_step(&mut self, ctx: &mut TickContext) {
        // TASKS r39.1: the confirmation and the trip run FIRST, so a trip this tick cannot be
        // skipped by any branch below.
        let tripped = self.pl.vendor_step(
            crate::pl::VendorSample {
                vr: ctx.telemetry.vr_c,
                die: ctx.t,
                // The MEASURED skin, not `skin_control`: when the trust vote rejects the
                // reading, `skin_control` is the die-derived ESTIMATE (~49 C at die 74), and
                // tripping the eco fallback on that estimate is a false trip (v5 measured
                // exactly that).
                skin: crate::skin_trust::hottest(ctx.telemetry.skin1, ctx.telemetry.skin2),
                power_w: ctx.telemetry.power_watts,
                vr_fallback_c: self.config.vendor_vr_fallback_c,
                now: ctx.now,
            },
            &mut self.hw,
            &mut self.journal,
            self.config.dry_run,
        );
        if tripped {
            // TASKS r118 T193: the trip's `clear_power_limits(Some(Cool))` starts with
            // `Fsl(0)`, i.e. it released the fan by itself. The CLI's marker no longer
            // describes the hardware, so drop it here instead of claiming `manual` forever.
            self.note_governor_released_manual("vendor perf trip: eco 10 W + fan release");
            // TASKS r138 S3: that clear is OUR write; the next `(CEFM, EPLE)` read is not a
            // third-party drift. (The PL controller writes through `hw` directly, so the
            // engine has to record the expectation here.)
            if !self.config.dry_run {
                self.curve.firmware.note_own_pair(Some("0x0"), Some("0x1"));
            }
        }
        // TASKS r40 S2: the EFFECTIVE tier, not the raw intent -- `auto` upgrades to
        // performance when every core is busy for 10 s (r154) and must get the same 0xFF
        // path; `system` folds to balanced and never does.
        let want = crate::wants_vendor_perf(
            self.config.vendor_perf,
            self.policy.effective_tier(self.loop_state.battery_now),
            self.on_battery(),
        );
        let manual = if self.policy.manual_active {
            self.policy.manual_speed()
        } else {
            None
        };
        let mode = self.pl.mode();
        let truth = self.vendor_truth(ctx);
        // The staging gate has SIDE EFFECTS (it advances the two-tick busy counter and
        // journals the deferred line once), so it is only consulted when it can decide
        // something: wanted, no manual fan, and the envelope is the current mode.
        let staging_allowed = want
            && manual.is_none()
            && mode == crate::pl::PlMode::TierEnvelope
            && self.staging_entry_allowed(ctx.now);
        // ONE pure decision (TASKS r122 T212): the order lives in `sv_core::vendor`, not in
        // this 100-line branch nest. Three rounds of bugs (r118/r120/r121) were order bugs.
        let decision = crate::decide_vendor(&crate::VendorInput {
            want,
            manual,
            mode,
            exit_pending: self.pl.exit_pending(),
            truth,
            staging_allowed,
        });
        match decision {
            crate::VendorDecision::Keep => self.note_claim_mismatch(ctx, mode, truth),
            crate::VendorDecision::RetryExit | crate::VendorDecision::Leave => {
                self.leave_vendor_step(ctx.now);
            }
            crate::VendorDecision::LeaveManual(speed) => {
                self.leave_vendor_keep_manual(ctx.now, speed);
            }
            crate::VendorDecision::ManualBlock => {
                if mode == crate::pl::PlMode::Staging {
                    // No EC write: staging only wrote PL caps so far, and the tier envelope
                    // re-asserts its own cap on the next interval.
                    self.pl.set_mode(crate::pl::PlMode::TierEnvelope);
                }
                // TASKS r119 T208: ONCE per marker episode, including the steady
                // `TierEnvelope` case -- silence read as "0xFF should be on but is not".
                if self.pl.note_manual_block() {
                    self.journal.event(
                        "vendor perf: a manual fan marker is set; not staging and not entering \
                         0xFF (the tier envelope keeps the PL cap, the fan stays the user's)",
                    );
                }
            }
            crate::VendorDecision::ReconcileLeft(source) => {
                // TASKS r121 T210: an external `sv pl`/mode round trip took the EC out of 0xFF.
                // Only the internal loop state is stale; no EC write is owed.
                self.pl.set_mode(crate::pl::PlMode::TierEnvelope);
                self.journal.event(&format!(
                    "vendor perf: the EC left 0xFF ({source}); re-asserting the tier envelope"
                ));
                // r121 continued into the staging block in the same tick; keep that.
                if self.staging_entry_allowed(ctx.now) {
                    self.begin_staging(ctx.now);
                    self.staging_step(ctx);
                }
            }
            crate::VendorDecision::BeginStaging => {
                self.begin_staging(ctx.now);
                self.staging_step(ctx);
            }
            crate::VendorDecision::Stage => self.staging_step(ctx),
        }
    }

    /// Start a staging episode (TASKS r39 S1/r84 T107): the mode, the episode clock, and the
    /// one-line reason. The caller advances it with [`Self::staging_step`] in the same tick.
    fn begin_staging(&mut self, now: crate::BootTime) {
        self.pl.set_mode(crate::pl::PlMode::Staging);
        self.pl.begin_staging(now);
        self.journal.event(
            "vendor perf: staging (eco -> 17/20 until the fan is in position: duty >= 90 % x5 and VR <= 48)",
        );
    }

    /// The staging ENTRY gate, with its side effects (TASKS r84 T107).
    ///
    /// A timeout blocks it; `vendor_min_busy_pct = 0` is the old unconditional behaviour;
    /// otherwise the two-tick busy count decides. The "deferred" line is journalled once per
    /// below-gate episode -- and only when the CPU really IS below the gate (a satisfied gate
    /// that has not counted two ticks yet would make that line a lie).
    fn staging_entry_allowed(&mut self, now: crate::BootTime) -> bool {
        let min_busy = self.config.vendor_min_busy_pct;
        // TASKS r160 S2 / r162 S2: the gate uses THIS tick's sample. A second
        // `cpu_busy_pct()` here was a millisecond-window read that also advanced the two
        // baselines; the next tick's window is then ~67 ms shorter and the gate itself used a
        // different sample. It did not corrupt the counters, but it did break the
        // "one sample per tick" rule.
        let busy = self.loop_state.busy_pct;
        let gate_ok = busy.is_some_and(|busy| busy >= min_busy);
        if self.pl.staging_blocked(now) {
            return false;
        }
        if min_busy == 0 || self.pl.note_gate(gate_ok) {
            return true;
        }
        if !gate_ok && self.pl.staging_deferred_due() {
            let cpu = busy.map_or_else(|| "?".to_owned(), |busy| busy.to_string());
            self.journal.event(&format!(
                "vendor perf: staging deferred (cpu {cpu}% < {min_busy}%)"
            ));
        }
        false
    }

    /// TASKS r138 S3: OUR OWN `clear-power-limits` re-derives `SEFM`/`SEPL`, so the next
    /// `(CEFM, EPLE)` observation is `(0x0, 0x1)` because of this call -- not a third party.
    /// Recording the expected pair here covers every caller (staging, vendor exit, mode
    /// hand-back, sensor loss) instead of trusting each one to remember.
    fn clear_power_limits(&mut self, curve: Option<Curve>) -> crate::ApplyOutcome {
        let outcome = self.hw.clear_power_limits(curve);
        if outcome.ok {
            self.curve.firmware.note_own_pair(Some("0x0"), Some("0x1"));
        }
        outcome
    }

    /// TASKS r138 S3: entering the firmware 0xFF policy is `SEFM(0)` + `SEPL(0)`, i.e. the
    /// expected pair `(0x0, 0x0)`.
    fn enter_vendor_perf(&mut self) -> crate::ApplyOutcome {
        let outcome = self.hw.enter_vendor_perf();
        if outcome.ok {
            self.curve.firmware.note_own_pair(Some("0x0"), Some("0x0"));
        }
        outcome
    }

    /// `set-power-limits` writes `SEFM(0)`/`SEPL(1)` ONLY when the executor has to leave the
    /// firmware 0xFF policy; in the envelope it writes just `0xCA/0xCB`. TASKS r139 S1 made
    /// every successful set record `(0x0, 0x1)` -- a blanket that swallowed a real external
    /// `(0x0, 0x1)` after a plain envelope heartbeat. The caller now says whether the write
    /// is expected to leave 0xFF (`leaves_vendor`), and only then are the derived effects
    /// recorded (pair + the executor's `auto:<curve>` claim).
    fn set_power_limits(
        &mut self,
        limits: crate::PowerLimits,
        leaves_vendor: bool,
    ) -> crate::ApplyOutcome {
        let outcome = self.hw.set_power_limits(limits);
        if outcome.ok && leaves_vendor {
            self.curve.firmware.note_own_pair(Some("0x0"), Some("0x1"));
            self.fan.note_claim_change();
        }
        outcome
    }

    /// Advance a staging episode (TASKS r84 T107 / r39.1): timeout, the caps, the fan-in-
    /// position gate, then the 0xFF entry. The decision layer guarantees `mode == Staging`.
    fn staging_step(&mut self, ctx: &mut TickContext) {
        // TASKS r84 T107: a staging episode that cannot get the fan in position must not
        // hang in `Staging` forever. Give up after 90 s, return to the tier envelope, and
        // stay off staging for 5 minutes. NEVER force 0xFF: r38/r39 showed VR going
        // 48 -> 57-58 when 0xFF was entered before the fan was in position.
        if self.pl.staging_expired(ctx.now) {
            let duty = self.fan.duty();
            let vr = ctx
                .telemetry
                .vr_c
                .map_or_else(|| "?".to_owned(), |vr| format!("{vr}C"));
            self.pl.note_staging_timeout(ctx.now);
            self.pl.set_mode(crate::pl::PlMode::TierEnvelope);
            self.journal.event(&format!(
                "vendor perf: staging timed out (duty {duty}%, VR {vr}); staying at the tier \
                 envelope"
            ));
            return;
        }
        // TASKS r39.1 S1: eco first (the PL cut is effective there), then the tier cap --
        // but only AFTER an eco trip's power confirmation, or the re-arm would mask the
        // cut the confirmation is measuring. TASKS r41 S2: both writes must LAND before
        // the episode counts as staged, and a refusal is retried on the 60 s bound.
        if !self.stage_caps_step(ctx.now) {
            return;
        }
        if !self.pl.note_staging(self.fan.duty(), ctx.telemetry.vr_c) {
            return;
        }
        // TASKS r138 S2: a REFUSED entry used to re-run `clear + enter` on every tick -- a
        // write storm that also released (and then lost) the fan we had just brought into
        // position. The first attempt is immediate; a refusal waits `RETRY_BACKOFF_S`.
        if !self.pl.staging_write_due(ctx.now) {
            return;
        }
        self.pl.note_staging_write_attempt(ctx.now);
        let cleared = if self.config.dry_run {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        } else {
            self.clear_power_limits(None)
        };
        for warning in &cleared.warnings {
            self.journal.warn(warning);
        }
        if !cleared.ok {
            self.journal.warn(&format!(
                "vendor perf: clearing the custom limits failed; staying staged (retrying in \
                 {} s)",
                crate::RETRY_BACKOFF_S
            ));
            return;
        }
        // TASKS r138 S2: the successful clear re-derived the curve, so the executor's claim is
        // `auto:<curve>` -- exactly the shape an external release produces. WITHOUT this the
        // very next `reconcile_claim` dropped the duty we had just established.
        if !self.config.dry_run {
            self.fan.note_claim_change();
        }
        let outcome = if self.config.dry_run {
            self.journal
                .event("[dry-run] would enter the vendor 0xFF performance policy");
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        } else {
            self.enter_vendor_perf()
        };
        for warning in &outcome.warnings {
            self.journal.warn(warning);
        }
        if outcome.ok {
            self.pl.set_mode(crate::pl::PlMode::VendorPerf);
            // TASKS r86 T110: `enter_vendor_perf()` sends
            // `ApplySystemPowerProfile{Performance}`, and the executor answers by
            // re-deriving the curve -- its claim becomes `auto:<curve>`, which is the SAME
            // shape an external writer produces. Mark it as OUR change; the fan controller
            // re-writes the duty once, so the claim names us again. (T109 did this inline
            // here; the flag covers every call site instead.)
            self.fan.note_claim_change();
            self.journal.event(&format!(
                "vendor perf: fan in position (duty {}%), entered the firmware 0xFF policy",
                self.fan.duty()
            ));
        } else {
            // Once per ATTEMPT (the backoff above spaces them): staying in `Staging` keeps the
            // tier cap and the fan leaned, which is the fail-safe direction.
            self.journal.warn(&format!(
                "vendor perf: entering the 0xFF policy was refused; staying staged (retrying \
                 in {} s)",
                crate::RETRY_BACKOFF_S
            ));
        }
    }

    /// TASKS r121 T210: journal (ONCE per episode) that the EC says 0xFF but the claim does
    /// not -- an executor restart or a stale claim. The EC is the truth, so the mode stays.
    fn note_claim_mismatch(
        &mut self,
        ctx: &TickContext,
        mode: crate::pl::PlMode,
        truth: crate::VendorTruth,
    ) {
        if mode != crate::pl::PlMode::VendorPerf || truth != crate::VendorTruth::Inside {
            return;
        }
        let claim = ctx
            .telemetry
            .status
            .pl
            .as_ref()
            .and_then(|pl| pl.mode.as_deref());
        if matches!(claim, Some("vendor") | None) || !self.pl.note_claim_mismatch() {
            return;
        }
        self.journal.event(
            "vendor perf: the executor claim says the PL is not in 0xFF but \
             EPLE=0x0; the EC is the truth, staying",
        );
    }

    /// TASKS r66 T70: hand the PL back to the firmware after a `Staging`/`VendorPerf` episode.
    ///
    /// The clear IS the fail-safe (SEPL(1) eco ~10 W + a `_FSL`-free curve), so it must not be
    /// assumed: a refused write used to be followed by `set_mode(TierEnvelope)` and a
    /// `released to firmware eco` event, which claimed a state the EC never acknowledged. A
    /// refusal now records `exit pending`, keeps the mode (so the PL loop keeps its hands off
    /// and the fan stays leaned) and retries on [`crate::RETRY_BACKOFF_S`]. Only an `ok`
    /// outcome ends the episode.
    ///
    /// TASKS r41 S8: the event names what actually happens. The clear leaves ECO in place for
    /// the moment and the next re-assert puts the tier cap back; "exited -> eco 10 W" read as
    /// if eco were the final state.
    ///
    /// Returns whether the hand-back landed (tests only; the caller ignores it).
    fn leave_vendor_step(&mut self, now: crate::BootTime) -> bool {
        if !self.clear_vendor_to_envelope(now) {
            return false;
        }
        // TASKS r118 T193: the hand-back's first action is `Fsl(0)`, so a manual marker no
        // longer describes the fan.
        self.note_governor_released_manual("vendor perf exit");
        // TASKS r86 T110: the clear re-derives `0x79`, so the executor's claim is now
        // `auto:<curve>` -- our own doing. Mark it; the fan step re-writes the duty once.
        self.fan.note_claim_change();
        self.journal
            .event("vendor perf: released to firmware eco; re-asserting the tier cap");
        true
    }

    /// Clear the custom limits and return to the tier envelope; `true` when it landed.
    ///
    /// Shared by the normal hand-back and the manual-fan one (TASKS r120 T209): they differ
    /// only in what happens to the fan AFTER the clear, which is the part that must not be
    /// duplicated. A refused clear keeps `exit_pending` and the `RETRY_BACKOFF_S` retry.
    fn clear_vendor_to_envelope(&mut self, now: crate::BootTime) -> bool {
        if !self.pl.exit_due(now) {
            return false;
        }
        self.pl.note_exit_pending(now);
        let outcome = if self.config.dry_run {
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        } else {
            self.clear_power_limits(Some(Curve::Cool))
        };
        for warning in &outcome.warnings {
            self.journal.warn(warning);
        }
        if !outcome.ok {
            self.journal.warn(&format!(
                "vendor perf: exit pending; the hand-back to firmware eco was refused (retrying in {} s)",
                crate::RETRY_BACKOFF_S
            ));
            return false;
        }
        self.pl.clear_exit_pending();
        self.pl.set_mode(crate::pl::PlMode::TierEnvelope);
        true
    }

    /// TASKS r127 T219: ONE CPU-busy sample against `vendor_min_busy_pct`, or `None` when the
    /// host cannot answer yet (the first tick after a restart has no delta).
    fn busy_now(&self) -> Option<bool> {
        // The tick loop caches one sample; tests (and a first tick with no delta) fall back to
        // the host, which then answers `None` until it has two samples.
        self.loop_state
            .busy_pct
            .or_else(|| self.host.cpu_busy_pct())
            .map(|busy| busy >= self.config.vendor_min_busy_pct)
    }

    /// What the EC/executor says about the firmware 0xFF policy (TASKS r121/r122/r125).
    ///
    /// The EC's `EPLE` is the truth; the executor's claim is the fallback when AML could not
    /// be read. The precedence itself lives in [`crate::VendorTruth::from_ec`], shared with
    /// `sv-hw` -- two implementations of this is exactly what T212 removed.
    fn vendor_truth(&self, ctx: &TickContext) -> crate::VendorTruth {
        Self::vendor_truth_of(&ctx.telemetry)
    }

    /// [`Self::vendor_truth`] for a bare telemetry snapshot (the reconnect path has no
    /// `TickContext` yet).
    fn vendor_truth_of(telemetry: &Telemetry) -> crate::VendorTruth {
        let eple = telemetry
            .aml
            .as_ref()
            .and_then(|aml| aml.get("EPLE"))
            .and_then(|raw| crate::parse_aml_hex(raw));
        let claim = telemetry.status.pl.as_ref();
        crate::VendorTruth::from_ec(
            eple,
            crate::PlClaim {
                mode: claim.and_then(|pl| pl.mode.as_deref()),
                known: claim.is_some_and(|pl| pl.known),
            },
        )
    }

    /// TASKS r121 T210: leave the firmware 0xFF while KEEPING the human's fan.
    ///
    /// The exit sequence starts with `Fsl(0)` (`release_to_firmware_actions`), so the manual
    /// override is gone the moment the cap comes back. Immediately re-take it with the duty
    /// from the marker: the marker stays, `sv status` keeps saying `manual`, and the tier
    /// envelope (17/20 on performance) is re-asserted by `reassert_step` in the same tick.
    ///
    /// A refused clear keeps `exit_pending` (retried, never reported as done). A clear that
    /// landed but a re-take that was REFUSED drops the marker the same way any other governor
    /// release does: the fan is no longer the human's, and the display says "unconfirmed".
    fn leave_vendor_keep_manual(&mut self, now: crate::BootTime, speed: u8) -> bool {
        if !self.clear_vendor_to_envelope(now) {
            return false;
        }
        let retake = if self.config.dry_run {
            self.journal.event(&format!(
                "[dry-run] would leave 0xFF and re-take the manual fan at {speed}%"
            ));
            crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        } else {
            self.hw.set_fan_speed(speed)
        };
        for warning in &retake.warnings {
            self.journal.warn(warning);
        }
        if !retake.ok {
            self.journal.warn(&format!(
                "vendor perf: the 0xFF exit landed but re-taking the manual fan at {speed}% was \
                 REFUSED; the fan is no longer claimed as manual"
            ));
            self.note_governor_released_manual("vendor perf exit: the manual re-take was refused");
            return false;
        }
        self.fan.note_manual_retake(speed);
        self.journal.event(&format!(
            "vendor perf: manual fan -> left the firmware 0xFF to keep the tier cap (fan stays \
             at {speed}%)"
        ));
        true
    }

    /// TASKS r118 T193: record that the GOVERNOR released the fan (`_FSL` -> 0).
    ///
    /// Every release sequence the governor issues (`power_mode_actions`,
    /// `release_to_firmware_actions`) starts with `Fsl(0)`, so after one lands the CLI's
    /// manual marker is stale: the governor's `fan_step` would keep yielding and `sv status`
    /// would keep saying `manual` about a fan nobody holds. Clear the marker once and say why.
    /// A failed removal is a warning, never a silent claim: the display falls back to
    /// "override unconfirmed" (see `present::View::state`) instead of inventing a duty.
    fn note_governor_released_manual(&mut self, why: &str) {
        if !self.policy.manual_active {
            return;
        }
        match self.host.clear_manual_fan() {
            Ok(_) => self
                .journal
                .event(&format!("manual fan released by the governor: {why}")),
            Err(err) => self.journal.warn(&format!(
                "manual fan released by the governor: {why}, but the marker could not be \
                 removed ({err}); the override is unconfirmed"
            )),
        }
        self.policy.manual_active = false;
        self.fan.on_manual_cleared();
        self.pl.clear_manual_block();
    }

    /// Write the staging caps once and report whether the episode may advance (TASKS r41 S2).
    ///
    /// `clear` (eco, which is the reliable cut under SEPL(0)) then `set 17/20` (the tier cap the
    /// envelope loop starts from). Both must be acknowledged before the controller records
    /// them: the old code marked success unconditionally, so a refusing executor left the loop
    /// believing 17/20 was in force while the EC still had whatever it had. A failure stays in
    /// `Staging` (never 0xFF) and is retried after [`crate::RETRY_BACKOFF_S`].
    fn stage_caps_step(&mut self, now: crate::BootTime) -> bool {
        if self.pl.staging_caps_written() {
            return true;
        }
        // An eco trip's cut is still being confirmed by measurement: re-arming now would mask
        // the power change the confirmation is reading.
        if self.pl.eco_confirm_pending() {
            return false;
        }
        if !self.pl.staging_caps_due(now) {
            return false;
        }
        if !self.config.dry_run {
            self.pl.note_staging_caps_attempt(now);
            let cleared = self.clear_power_limits(Some(Curve::Cool));
            for warning in &cleared.warnings {
                self.journal.warn(warning);
            }
            let perf = crate::applied_pl_limits(crate::Spp::Performance.pl_envelope_w(), false);
            // The staging caps are written in the ENVELOPE (the clear above already left
            // 0xFF), so this set changes no pair.
            let applied = self.set_power_limits(perf, false);
            for warning in &applied.warnings {
                self.journal.warn(warning);
            }
            if !(cleared.ok && applied.ok) {
                self.journal.warn(&format!(
                    "vendor perf: staging caps (eco -> {perf}) were not applied; staying staged \
                     (retrying in {} s)",
                    crate::RETRY_BACKOFF_S
                ));
                return false;
            }
            // TASKS r86 T110: the eco clear re-derives `0x79`, so the claim is `auto:<curve>`.
            self.fan.note_claim_change();
        }
        self.pl.mark_staging_caps();
        true
    }

    /// Step 12: the VR/die envelope loop (it shares `pl_step_interval`).
    fn pl_step(&mut self, ctx: &mut TickContext) {
        self.vendor_step(ctx);
        if !self.config.pl_per_tier {
            return;
        }
        // §10①: the ceiling is what we may ACTUALLY command, so the loop's state and its
        // journal equal the applied PL on battery (never a 20 W claim over 10 W).
        let step = self.pl.step(
            crate::pl::PlInput {
                t: ctx.t,
                vr: ctx.telemetry.vr_c,
                skin: ctx.skin_control,
                // TASKS r35 S1: the up step waits while the continuous fan is still ramping.
                duty: self.config.fan_continuous.then(|| self.fan.duty()),
                envelope: ctx.envelope,
                intent: self.policy.ac_tier(),
                battery: self.on_battery(),
                step_interval: self.curve.params().pl_step_interval,
                now: ctx.now,
            },
            &mut self.journal,
        );
        ctx.pl_moved = step.moved;
    }

    /// Step 13: the continuous fan. A refused write that trips the fallback comes back as
    /// `FallbackCool`; the daemon applies the safe curve and reports the outcome.
    fn fan_step(&mut self, ctx: &mut TickContext) {
        // Round 33 S2 / 33.1 S2: the fan target follows the EFFECTIVE tier -- performance and
        // AC balanced use 32 °C (measured: cooler VR, no trust false trips); battery folds to
        // power-saver, which keeps the global target so idle/battery noise is unchanged.
        let tier = self.policy.effective_tier(self.loop_state.battery_now);
        let mut load_target_c = self.config.fan_target_for(tier);
        // TASKS r39 S1: with the vendor path active the fan is VR's only actuator, so lean on
        // the skin target as VR rises (only in staging/vendor; balanced/eco are untouched).
        let vendor_path = matches!(
            self.pl.mode(),
            crate::pl::PlMode::Staging | crate::pl::PlMode::VendorPerf
        );
        if vendor_path {
            load_target_c = crate::vendor_vr_target(load_target_c, ctx.telemetry.vr_c);
        }
        // TASKS r36 S1: the idle/load gate picks the target. Idle uses a target at/above the
        // idle skin so the cold-side bleed can hand the fan back; Load uses the tier's value.
        // TASKS r164 S3: inside the EC-lifecycle boot grace both dwells are 5 s, so a cool
        // boot can reach Idle (and release the fan) without waiting the steady 30 s.
        let boot_grace = self.curve.lifecycle_elapsed(ctx.now) < crate::fan::BOOT_GRACE_S;
        let gate = self.fan.gate_step(
            ctx.telemetry.power_watts,
            ctx.skin_for_fan.map(|skin| skin.round() as i32),
            ctx.t,
            ctx.now,
            &crate::fan::IdleGateCfg {
                idle_target_c: self.config.fan_target_idle_c,
                load_target_c,
                idle_power_w: self.config.fan_idle_power_w,
                load_power_w: self.config.fan_load_power_w,
                idle_dwell_s: self.config.fan_idle_dwell_s,
                load_dwell_s: self.config.fan_load_dwell_s,
                // TASKS r39 S1: on the vendor path the load edge kicks straight to 100 % --
                // a 28 W start needs the fan there NOW, not a ramp (r38: VR 58 C).
                kick_pct: if vendor_path {
                    100
                } else {
                    self.config.fan_load_kick_pct
                },
                deadband_c: self.config.fan_deadband_c,
                boot_grace,
            },
        );
        // TASKS r164 S4: the boot decision and every edge, with the readings that caused it.
        // Edge-triggered: a steady gate prints nothing.
        let reason = format!(
            "power={} skin={} die={}C",
            ctx.telemetry
                .power_watts
                .map_or_else(|| "n/a".to_owned(), |watts| format!("{watts:.1}W")),
            ctx.skin_for_fan
                .map_or_else(|| "n/a".to_owned(), |skin| format!("{skin:.1}C")),
            ctx.t
        );
        if gate.initialized {
            self.journal.event(&format!(
                "fan gate: initial {} on the first valid tick ({reason}{})",
                gate.gate.as_str(),
                if boot_grace { "; boot grace" } else { "" }
            ));
        } else if let Some(previous) = gate.previous {
            self.journal.event(&format!(
                "fan gate: {} -> {} ({reason})",
                previous.as_str(),
                gate.gate.as_str()
            ));
        }
        self.fan_gate = Some(gate.gate);
        self.fan_target_c = Some(gate.target_c);
        let target_c = gate.target_c;
        let cfg = crate::FanDutyCfg {
            duty_min: self.config.fan_duty_min,
            duty_max: self.config.fan_duty_max,
            target_c,
            deadband_c: self.config.fan_deadband_c,
            kp_pct_c: self.config.fan_kp_pct_c,
            rate_pct: self.config.fan_rate_pct,
            die_target_c: self.config.fan_die_target_c,
            die_scale: self.config.fan_die_scale,
            ki_centi_pct_c: self.config.fan_ki_centi_pct_c,
            release_bleed_centi_pct: self.config.fan_release_bleed_centi_pct,
            die_hard_wind_integral: vendor_path,
        };
        let input = crate::fan::FanInput {
            fan_continuous: self.config.fan_continuous,
            skin: ctx.skin_for_fan,
            die: ctx.t,
            envelope: ctx.envelope,
            trusted: ctx.trusted,
            applied: ctx.applied,
            manual: self.policy.manual_active,
            now: ctx.now,
            untrusted_for: self.sensor.untrusted_for(ctx.now),
            reassert_cool: self.curve.params().reassert_cool,
            dry_run: self.config.dry_run,
            kick: gate.kick,
            // TASKS r39.1: the stage pre-spins the fan to 100 % so the 0xFF switch cannot
            // spike VR (at 17 W the skin target alone only asks for ~45 %). Only under LOAD:
            // at idle the stage must not scream (it simply never becomes ready there).
            duty_floor: (self.pl.mode() == crate::pl::PlMode::Staging
                && ctx
                    .telemetry
                    .power_watts
                    .is_some_and(|watts| watts >= self.config.fan_load_power_w))
            .then_some(100),
            cfg: &cfg,
        };
        if self.fan.step(input, &mut self.hw, &mut self.journal)
            == crate::fan::FanStep::FallbackCool
        {
            let ok = crate::curve::CurveController::apply(
                Curve::Cool,
                WriteCause::Reconcile,
                &mut self.hw,
                &mut self.journal,
                self.config.dry_run,
            )
            .ok;
            self.fan.note_fallback(ok, &mut self.journal);
        }
    }

    /// Step 14: custom PL rides the curve write events and keeps its own heartbeat.
    fn reassert_step(&mut self, ctx: &TickContext) {
        if let Some(limits) = self.pl_limits() {
            // TASKS S1 (F1): a firmware drift is a PL clobber we can SEE, so it must not
            // wait for the 60 s heartbeat. While the continuous fan holds the claim
            // (`override:<n>`) the curve write yields, so `applied` stays false and the
            // heartbeat was the only trigger left (measured: up to 60 s of the OLD cap).
            let due = ctx.applied
                || ctx.pl_moved
                || ctx.tier_changed
                || ctx.firmware_drift
                || self.pl.last_send().is_none_or(|last| {
                    ctx.now.saturating_since(last) >= self.curve.params().pl_reassert
                });
            if due {
                // Journal the decision (with its cause) before performing it: for a
                // write-only register, "why we wrote" is the only audit trail there is.
                // The order is the most specific cause first (TASKS S1).
                let why = if ctx.applied {
                    "with curve write"
                } else if ctx.pl_moved {
                    "power limit moved"
                } else if ctx.tier_changed {
                    "tier changed"
                } else if ctx.firmware_drift {
                    "firmware drift"
                } else {
                    "heartbeat"
                };
                let dry = if self.config.dry_run {
                    " [dry-run]"
                } else {
                    ""
                };
                self.journal
                    .event(&format!("temp={}C pl={limits} ({why}){dry}", ctx.t));
                // TASKS r141 S1: would this write leave the firmware 0xFF policy? The
                // executor decides from the EC truth, so use its reported regime and the
                // `EPLE` observation as the two signals we have.
                let leaves_vendor = ctx
                    .telemetry
                    .status
                    .pl
                    .as_ref()
                    .is_some_and(|pl| pl.mode.as_deref() == Some("vendor"))
                    // r199 A2: the same AML parser as `vendor_truth_of`, not a raw string
                    // compare that would split on `0X0`/`0` and lie about ownership.
                    || eple_is_zero(&ctx.telemetry.aml);
                self.reassert_pl(limits, ctx.now, leaves_vendor);
            }
        }
    }

    /// Step 15: publish `fan-source` (TASKS r141 S3).
    ///
    /// The record carries the DUTY the fan controller holds after this tick's write. A landed
    /// write is proof of ownership even though `status` still reports the pre-write claim, so
    /// that case publishes `continuous` directly; otherwise the observed claim classifies it.
    ///
    /// TASKS r158 S1: a landed write at duty **0** is the release itself, and it must publish
    /// `released` -- not fall through to the claim classifier. The claim observed at the START
    /// of the tick is still `override:5`, while `release_pending` has already been cleared by
    /// the successful write, so the classifier read that mix as an external manual takeover
    /// (measured 18:23:59 and 18:55:08, `manual` for one tick after our own `_FSL released`).
    /// The write that landed IS the answer; only a tick with no write of ours may ask the
    /// (pre-write) claim.
    fn publish_step(&mut self, ctx: &TickContext) {
        let source = match self.fan.last_write() {
            Some((at, duty)) if at == ctx.now => {
                if duty > 0 {
                    crate::FanSource::Continuous
                } else {
                    crate::FanSource::Released
                }
            }
            _ => self.fan.source(
                self.config.fan_continuous,
                &self.observed_claim,
                self.policy.manual_active,
            ),
        };
        self.publish_fan_source(source, ctx.now, self.fan.duty());
        // TASKS r164 S4: the gate decision next to the source, so a reader sees WHICH target
        // the duty is following (and whether the boot decision was idle or load).
        if let (Some(gate), Some(target_c)) = (self.fan_gate, self.fan_target_c) {
            self.publish.publish_gate(
                gate.as_str(),
                target_c,
                self.fan.duty(),
                ctx.now,
                &self.host,
                &mut self.journal,
                self.config.dry_run,
            );
        }
    }

    /// Step 16 (TASKS r143 S1): check the OS lever the governor wants against the machine.
    ///
    /// The governor already wakes every 5 s, so this REPLACES the 5 s root `sv-epp` poll: a
    /// consistent lever writes nothing, a mismatch (or an unreadable node) writes
    /// `lever-dirty` for `sv-epp.path` to act on, bounded to one attempt per
    /// [`crate::RETRY_BACKOFF_S`] and journalled once per episode. `mode=system` compares
    /// `no_turbo` only -- EPP is PPD's there.
    fn lever_step(&mut self, now: crate::BootTime) {
        if self.config.dry_run {
            return;
        }
        let control = self.policy.mode;
        let actual_no_turbo = self.host.read_no_turbo();
        let actual_epp = self.host.read_epp();
        // A Host that models no lever at all (every test/sim mock, by the trait defaults)
        // must stay inert: "the mock cannot tell" is not "the machine disagrees".
        if actual_no_turbo.is_none() && actual_epp.is_none() {
            return;
        }
        // TASKS r144 S1: the SAME algorithm `sv policy` uses (invalid mode, auto-tier turbo,
        // battery fail-safe for an unknown AC state).
        let on_ac = !crate::battery_failsafe(self.loop_state.battery_now);
        let tier = self.policy.effective_tier(self.loop_state.battery_now);
        let turbo = crate::policy::classify_turbo(self.host.read_turbo());
        let (mut no_turbo, epp) = crate::policy::desired_lever(
            control,
            self.policy.mode_source,
            self.policy.intent,
            tier,
            on_ac,
            turbo.value,
            turbo.source,
        );
        if no_turbo == 0 && !self.guard_allow {
            no_turbo = 1;
        }
        let check = crate::policy::lever_check(
            control,
            (no_turbo, epp),
            actual_no_turbo,
            actual_epp.as_deref(),
        );
        let key = (control, check.desired_no_turbo, check.desired_epp);
        if self.last_lever != Some(key) {
            // TASKS r144 S1: a failed `lever` write retries on the same 60 s bound as the
            // dirty marker, and warns once per attempt instead of every tick.
            let due = self
                .last_lever_attempt
                .is_none_or(|last| now.saturating_since(last) >= crate::RETRY_BACKOFF_S);
            if due {
                self.last_lever_attempt = Some(now);
                match self.host.write_lever(
                    control.name(),
                    check.desired_no_turbo,
                    check.desired_epp,
                    now.0,
                ) {
                    Ok(()) => {
                        self.last_lever = Some(key);
                        self.last_lever_attempt = None;
                    }
                    Err(err) => self
                        .journal
                        .warn(&format!("cannot publish the OS lever: {err}")),
                }
            }
        }
        match check.dirty {
            Some(reason) => {
                let due = self
                    .last_dirty_attempt
                    .is_none_or(|last| now.saturating_since(last) >= crate::RETRY_BACKOFF_S);
                if due {
                    self.last_dirty_attempt = Some(now);
                    if let Err(err) = self.host.write_lever_dirty(now.0, reason) {
                        self.journal
                            .warn(&format!("cannot write lever-dirty: {err}"));
                    }
                    if !self.dirty_logged {
                        self.journal.event(&format!(
                            "os lever: {reason} differs from the desired lever                              (no_turbo={} epp={}); asking sv-epp to apply it",
                            check.desired_no_turbo, check.desired_epp
                        ));
                        self.dirty_logged = true;
                    }
                }
            }
            None => {
                self.last_dirty_attempt = None;
                self.dirty_logged = false;
            }
        }
    }

    /// The PL the governor currently wants, if PL control is enabled at all.
    ///
    /// `None` (the default) means the governor never touches `0xCA`/`0xCB`. With
    /// `pl_watts` it is that fixed cap; with `pl_per_tier` it is the envelope loop's
    /// running value, which `step_and_act` moves.
    fn pl_limits(&self) -> Option<PowerLimits> {
        // Per-tier envelope mode (opt-in, off by default): the cap IS the tier's envelope, so
        // the tiers differ in watts and the VR/die constraint gets an actuator (the fan barely
        // moves VR). Otherwise the configured cap / closed loop stands.
        self.pl.limits(
            self.config.pl_per_tier,
            self.policy.ac_tier(),
            self.on_battery(),
        )
    }

    /// Whether the machine is on battery (TASKS T8 / SKIN-THERMAL §12.1-7).
    ///
    /// TASKS r66 T73: the old "unreadable sysfs is treated as AC" was the unsafe default (it
    /// allowed the 0xFF performance path and skipped the 10 W battery cap). Unknown now goes
    /// through [`crate::battery_failsafe`], i.e. towards cooler.
    fn on_battery(&self) -> bool {
        // Every control path (vendor gate, battery cap, envelope) reads this ONE answer, so
        // it must be the fail-safe one.
        crate::battery_failsafe(self.loop_state.battery_now)
    }

    /// Publish the fan source for `sv status` / the soak sampler (2026-11-07 R2).
    ///
    /// Best-effort observation: a failed write is journalled but never stops the loop. The
    /// file lives under `/run` (already writable by `sv.service`; no sandbox change), is
    /// written atomically with the policy-file helper (no symlink follow, 0644), and carries
    /// the boot time so a reader can reject a file from an earlier boot.
    fn publish_fan_source(&mut self, source: crate::FanSource, now: crate::BootTime, duty: u8) {
        self.publish.publish(
            source,
            duty,
            now,
            &self.host,
            &mut self.journal,
            self.config.dry_run,
        );
    }

    /// Send custom PL, honouring dry-run, and remember the attempt.
    ///
    /// The **attempt** is what is recorded, not the success: the heartbeat bounds
    /// the request rate, so a permanently-refusing executor (unpatched, or a
    /// config the operator got wrong) cannot become a 5 s retry storm. A refusal
    /// is journalled but never fatal — the worst case is the firmware's own
    /// limit, which is where we started from.
    fn reassert_pl(&mut self, limits: PowerLimits, now: crate::BootTime, leaves_vendor: bool) {
        let ok = self.pl.reassert(
            limits,
            now,
            &mut self.hw,
            &mut self.journal,
            self.config.dry_run,
        );
        if ok {
            // TASKS r214 S3: a landed re-assert is recorded in a low-frequency file; the
            // journal filter drops the routine `pl=... (heartbeat)` line; this file lets a
            // human/script prove the heartbeat is alive (soak/doctor do not consume it yet).
            // Best-effort.
            if let Err(err) = self.host.write_pl_heartbeat(now.0) {
                self.journal
                    .warn(&format!("pl-heartbeat record not written: {err}"));
            }
        }
        if ok && leaves_vendor {
            // TASKS r138 S3: leaving 0xFF writes `SEFM(0)` + `SEPL(1)` -> pair `(0x0, 0x1)`.
            self.curve.firmware.note_own_pair(Some("0x0"), Some("0x1"));
            // TASKS r141 S1: the executor's planner re-derives the curve on the way out, so
            // its claim becomes `auto:<curve>` -- the same shape an external release has.
            // Without this the next `reconcile_claim` dropped the fan we are holding.
            self.fan.note_claim_change();
            self.journal
                .event("pl: the limit write had to leave 0xFF; the executor re-derived the curve");
        }
    }

    /// Touch the heartbeat file, if configured. Best-effort: an unwritable path
    /// must not stop the control loop (the sentinel's unit-state check remains
    /// the authoritative liveness signal).
    ///
    /// The content is the current `CLOCK_BOOTTIME` (seconds), i.e. the same
    /// source as `/proc/uptime`. The sentinel reads this rather than the file
    /// mtime so the check is immune to wall-clock (NTP) steps. Note that
    /// BOOTTIME itself *includes* suspend time, so the sentinel must ALSO grant
    /// a grace window after a resume — see `sentinel/sv-sentinel.sh`.
    fn touch_heartbeat(&mut self, now: crate::BootTime) {
        self.publish
            .heartbeat(now, &self.host, &mut self.journal, self.config.dry_run);
    }

    /// Refresh the manual-marker truth table once per tick (round 22 S4).
    ///
    /// Only a marker from the current boot counts. An empty/malformed/unreadable marker is
    /// **not** manual: the governor keeps owning the fan (heat-safe) and says so once. Doing
    /// this every tick (not only where the fan is written) also covers `system` mode, where the
    /// invalid marker would otherwise never be noticed.
    fn refresh_manual(&mut self, now: u64) {
        if self
            .policy
            .refresh_manual(&self.host, now, &mut self.journal)
            == crate::policy_state::ManualEdge::Cleared
        {
            self.fan.on_manual_cleared();
            self.pl.clear_manual_block();
        }
    }

    /// Read the control mode from the mode file (TASKS A), three-state (round 22).
    ///
    /// Missing means the normal default (`system`); invalid means `system` **and one warning**
    /// (the safe direction, without pretending the bad file said something). A valid file
    /// takes effect as before. The classification is deduplicated, so a steady or persistently
    /// broken file costs nothing after its first tick.
    fn refresh_mode(&mut self) {
        self.policy.refresh_mode(&self.host, &mut self.journal);
    }

    /// Hand the fan and PL back to the firmware (TASKS A: entering `system` mode).
    ///
    /// Round 31 S6: `handback.fan_released`/`pl_released` are the confirmation of THIS sequence
    /// (what bounds the retry), while `fan.duty`/`fan.release_pending` and the PL controller's
    /// cap are the loop's own beliefs. They are not the same fact; a manual marker, a refused
    /// half and a dry run each separate them, so they are not merged.
    ///
    /// ONCE, on the transition -- the neutral state must not churn (a per-tick release is
    /// exactly the defect the continuous-fan work fixed). The fan is released with a
    /// `set-fan-speed 0` (`_FSL` -> 0, back to the EC curve) and the custom PL is cleared with
    /// `clear-power-limits` (a SEPL re-derive restores the firmware table). `fan_duty` is reset
    /// so the closed loop re-asserts the fan on resume.
    ///
    /// TASKS S1: a refusal is recorded per half and retried by the caller on the cool
    /// heartbeat. The published source reflects only a CONFIRMED fan release (`ec`), never a
    /// request; a failed PL clear leaves the executor's applied limits in place, which is
    /// exactly what `sv status` reports (we do not pretend the firmware table came back).
    ///
    /// `release_fan`/`release_pl` let a retry touch only the half that did not land: re-releasing
    /// an already free fan would overwrite a manual speed set while the governor was dormant.
    /// `manual_fan` says the CLI's live marker owns the fan, so no release is sent and the
    /// published source must say `manual`, never `ec`/`released` (TASKS S1b).
    fn release_to_system(
        &mut self,
        now: crate::BootTime,
        release_fan: bool,
        release_pl: bool,
        manual_fan: bool,
    ) {
        self.handback.note_attempt(now);
        if self.config.dry_run {
            // Nothing is written, so no EC state can be confirmed and no source may be
            // published (TASKS S5: a shadow run must not rewrite the soak evidence).
            self.handback.on_fan(true);
            self.handback.on_pl(true);
            self.journal.event(
                "[dry-run] would release the fan and the PL; EPP handback requested (sv-epp applies)",
            );
            return;
        }
        // Round 31 S4: ONE release sequence when both halves are owed. `clear_power_limits`
        // already starts with `Fsl(0)`, re-derives `SEFM`/`SEPL` and re-asserts the cool curve,
        // so a successful call covers the fan too; `set_fan_speed(0)` is only the fan-half
        // fallback when it fails. (The old code always sent both, a double fan release.)
        if release_fan && release_pl {
            let pl = self.clear_power_limits(Some(Curve::Cool));
            for warning in &pl.warnings {
                self.journal.warn(warning);
            }
            if pl.ok {
                self.handback.on_pl(true);
                self.handback.on_fan(true);
                self.fan.on_system_release(true);
            } else {
                self.handback.on_pl(false);
                let fan = self.hw.set_fan_speed(0);
                for warning in &fan.warnings {
                    self.journal.warn(warning);
                }
                self.handback.on_fan(fan.ok);
                self.fan.on_system_release(fan.ok);
                if !fan.ok {
                    self.journal.warn(
                        "fan release was REFUSED; the EC may still hold _FSL -- will retry on the cool heartbeat",
                    );
                }
            }
        } else if release_fan {
            let fan = self.hw.set_fan_speed(0);
            for warning in &fan.warnings {
                self.journal.warn(warning);
            }
            if fan.ok {
                self.fan.on_system_release(true);
                self.handback.on_fan(true);
            } else {
                // The release did NOT land: keep what we believe the EC holds (so re-entering
                // `sv` mode releases it) instead of recording a free fan that is still
                // overridden.
                self.journal.warn(
                    "fan release was REFUSED; the EC may still hold _FSL -- will retry on the cool heartbeat",
                );
                self.fan.on_system_release(false);
                self.handback.on_fan(false);
            }
        } else if release_pl {
            // TASKS S1: hand the registers back with the durable curve, never the idle
            // `quiet` the governor happened to be pinning -- a crash/hand-back must not
            // leave the machine hotter than the fail-safe baseline.
            let pl = self.clear_power_limits(Some(Curve::Cool));
            for warning in &pl.warnings {
                self.journal.warn(warning);
            }
            self.handback.on_pl(pl.ok);
        }
        let fan_note = if manual_fan {
            "manual (left alone)"
        } else if self.handback.fan_released {
            "released"
        } else {
            "pending"
        };
        let pl_note = if manual_fan && !release_pl {
            "deferred (manual fan owns the fan)"
        } else if self.handback.pl_released {
            "ok"
        } else {
            "pending"
        };
        self.journal.event(&format!(
            "mode=system: fan {fan_note}, PL {pl_note}; EPP handback requested (sv-epp applies)"
        ));
        // Only a confirmed release is evidence that the EC curve owns the fan again. Otherwise
        // the claim may still be a positive override, so `released` is the truthful (pending)
        // source; the verdict treats `released` + positive override as unknown. A live manual
        // marker outranks both: the human owns the fan, and saying `ec`/`released` would be the
        // `manual` + `_FSL=0` lie (TASKS S1b).
        let source = self.handback.source(manual_fan);
        self.publish_fan_source(source, now, self.fan.duty());
    }

    /// Act on a temperature sensor that has stopped answering (TASKS S4).
    ///
    /// The old behaviour skipped the whole tick: in `system` mode that meant the hand-back
    /// never happened, and in `sv` mode the fan stayed wherever it was (idle: quiet curve,
    /// 0 % duty) while the machine heated up. Both are the opposite of fail-safe.
    ///
    /// * `system`: hand back exactly as the normal path would (with S1's cool curve), so the
    ///   firmware owns a cool fan even though we cannot see the sensors.
    /// * `sv`: one fail-safe action per loss (cool curve + PL release), retried on the cool
    ///   heartbeat if the executor refuses it -- never per tick.
    ///
    /// `first` is the loss edge: the heartbeat retry is the only other time we write.
    fn handle_sensor_loss(&mut self, now: crate::BootTime, first: bool) {
        if self.policy.mode == ControlMode::System {
            if !self.handback.dormant {
                self.handback.enter(now);
                self.clear_manual_marker();
                self.release_to_system(now, true, true, false);
            } else if self.handback.pending() {
                let reassert_cool = self.curve.params().reassert_cool;
                if self.handback.retry_due(now, reassert_cool) {
                    let manual = self.policy.manual_active;
                    let (fan, pl) = self.handback.retry_halves(manual, &mut self.journal);
                    self.release_to_system(now, fan, pl, manual);
                }
            }
            return;
        }
        let reassert_cool = self.curve.params().reassert_cool;
        if !self.sensor.loss_due(first, now, reassert_cool) {
            return;
        }
        self.sensor.note_loss_attempt(now);
        if self.config.dry_run {
            self.journal
                .event("[dry-run] sensor lost: fail-safe cool + release (nothing written)");
            return;
        }
        // Round 30 S8: `clear_power_limits(Some(Cool))` already starts with `Fsl(0)`,
        // re-derives `SEFM`/`SEPL` and re-asserts the cool curve -- one sequence, not two.
        // Only a failed hand-back needs the curve write as the fan-half fallback.
        let pl = self.clear_power_limits(Some(Curve::Cool));
        for warning in &pl.warnings {
            self.journal.warn(warning);
        }
        if !pl.ok {
            let curve = self.hw.apply_profile(Curve::Cool);
            for warning in &curve.warnings {
                self.journal.warn(warning);
            }
        }
        if pl.ok {
            self.fan.on_released();
            self.sensor.on_loss_ok();
            // TASKS r118 T193: the fail-safe release is `Fsl(0)` + cool curve, so the CLI's
            // manual marker no longer describes the fan.
            self.note_governor_released_manual("sensor lost: fail-safe cool + release");
            self.journal.event("sensor lost: fail-safe cool + release");
            self.publish_fan_source(crate::FanSource::Ec, now, self.fan.duty());
        } else {
            // Truthful pending state: the release may not have landed, so the fan source
            // cannot claim the EC owns it. Retried on the cool heartbeat.
            self.fan.mark_release_pending();
            self.sensor.on_loss_failed();
            self.journal.warn(
                "sensor lost: fail-safe cool + release was REFUSED; retrying on the cool heartbeat",
            );
            self.publish_fan_source(crate::FanSource::Released, now, self.fan.duty());
        }
    }

    /// Drop the CLI's manual-fan marker on entering `system` (TASKS S1).
    ///
    /// Best-effort: a failure is a warning, never a reason to leave the dormant state. Both
    /// the CLI and the tray only write the mode file, so doing this here covers both paths.
    /// A dry run touches no state at all, not even this local marker (TASKS S1b).
    fn clear_manual_marker(&mut self) {
        self.policy
            .clear_manual_marker(&self.host, &mut self.journal, self.config.dry_run);
    }

    /// Read the user's tier from the intent file (TASKS T3), three-state (round 22).
    ///
    /// Missing now means `auto` (round 33 S3), journalled once as `intent: auto (default)`;
    /// it used to mean "go back to `balanced`", and before round 22 it kept the previous tier.
    /// Invalid falls back to `balanced` and warns once. A valid file keeps the old
    /// transition-only logging.
    fn refresh_intent(&mut self) {
        self.policy.refresh_intent(&self.host, &mut self.journal);
    }

    /// Journal the effective tier (SV-TASKS §7.2): the tier whose OS lever (EPP/turbo) is
    /// actually in force. On AC it is the user's tier; on battery the OS lever is forced to
    /// `no_turbo=1` + `epp=power`, so the effective tier is power-saver. Journalled on
    /// transitions only, so the log tells the truth on a plug/unplug without repeating every
    /// tick. Display/journal only -- the policy itself still reads `self.policy.intent`.
    fn note_effective_tier(&mut self) {
        self.policy
            .note_effective_tier(self.loop_state.battery_now, &mut self.journal);
    }

    /// r187 S1: an AC plug/unplug edge in `sv` + a manual tier writes the tier/turbo defaults
    /// once. First read, `None`, a reboot's first frame and repeated same-state ticks never
    /// write. `auto` and `mode=system` are untouched; the thermal guard still decides whether
    /// a written `turbo=on` actually opens the lever.
    fn ac_edge_step(&mut self, now: crate::BootTime) {
        let now_battery = self.loop_state.battery_now;
        let previous = self.loop_state.battery_prev;
        self.loop_state.battery_prev = now_battery;
        // Edge detection is independent of the pending retry: a true edge in sv + a manual
        // tier sets (or overwrites) the pending defaults; first reads/unknown never do.
        if let (Some(battery), Some(was_battery)) = (now_battery, previous)
            && battery != was_battery
            && self.policy.mode == ControlMode::Sv
            && matches!(self.policy.intent, crate::Intent::Manual(_))
        {
            let (tier, turbo) = if battery {
                ("power-saver", "off")
            } else {
                ("balanced", "on")
            };
            self.loop_state.ac_edge_pending = Some((
                self.policy.intent.name().to_owned(),
                tier.to_owned(),
                turbo.to_owned(),
            ));
            // r190 S3: a NEW edge gets its own first-failure warning, even if the previous
            // edge failed less than 60 s ago.
            self.loop_state.ac_edge_warn_at = None;
        }
        let Some((pending_intent, tier, turbo)) = self.loop_state.ac_edge_pending.clone() else {
            return;
        };
        // The pending defaults belong to the tier the user had AT THE EDGE. If the user left
        // manual mode OR picked a different manual tier while the write was failing, drop the
        // stale defaults instead of overriding the new choice (r199 A1).
        if self.policy.mode != ControlMode::Sv
            || !matches!(self.policy.intent, crate::Intent::Manual(_))
            || self.policy.intent.name() != pending_intent
        {
            self.loop_state.ac_edge_pending = None;
            self.loop_state.ac_edge_warn_at = None;
            return;
        }
        match self.host.write_ac_defaults(&tier, &turbo) {
            Ok(()) => {
                self.loop_state.ac_edge_pending = None;
                self.loop_state.ac_edge_warn_at = None;
                let edge = if turbo == "off" {
                    "AC unplugged"
                } else {
                    "AC plugged back in"
                };
                self.journal.event(&format!(
                    "{edge}: manual tier -> {tier}, turbo -> {turbo} (one write per edge)"
                ));
                // Keep this tick's policy view in step with what we just wrote.
                self.refresh_intent();
            }
            Err(err) => {
                // r188 S2: a failure is a WARNING (soak/journal_errors sees it) and the
                // edge is NOT consumed -- retry next tick. Rate-limit repeated warnings.
                let due = self
                    .loop_state
                    .ac_edge_warn_at
                    .is_none_or(|at| now.0.saturating_sub(at) >= 60);
                if due {
                    self.journal
                        .warn(&format!("AC edge defaults not written (retrying): {err}"));
                    self.loop_state.ac_edge_warn_at = Some(now.0);
                }
            }
        }
    }
}

/// r199 A2: the EC's `EPLE` register means "still in the firmware 0xFF policy" for every
/// spelling the executor's AML parser accepts. `vendor_truth_of` and the curve-decision path
/// MUST use this same helper instead of a raw `== "0x0"` compare.
fn eple_is_zero(aml: &Option<BTreeMap<String, String>>) -> bool {
    aml.as_ref()
        .and_then(|map| map.get("EPLE"))
        .and_then(|raw| crate::parse_aml_hex(raw))
        == Some(0)
}

/// Assemble and run a production governor.
pub fn run(
    clock: impl Clock,
    temps: impl TempSource,
    hw: impl HwClient,
    journal: impl Journal,
    host: impl Host,
    config: GovernorConfig,
) -> Result<(), DaemonError> {
    Daemon::new(clock, temps, hw, journal, host, config).run()
}

/// Whether the config gives the governor any PL authority (TASKS r71 T97).
fn pl_authority(config: &GovernorConfig) -> bool {
    config.pl_per_tier || config.pl_watts.is_some()
}

/// The continuous fan's duty as the trust vote sees it (TASKS r41 S3).
///
/// `None` means "the continuous fan is off, so the freeze vote falls back to the old
/// skin-vs-die test". It is keyed on the CONFIG, not on this tick's `fan_source`: a released
/// fan at idle reports duty 0 and source `Released`, and a source-keyed `None` hid the
/// 0 -> positive re-acquire edge (the one shape the settle restart exists for).
fn fan_duty_for_vote(fan_continuous: bool, duty: u8) -> Option<f64> {
    fan_continuous.then(|| f64::from(duty))
}

/// The banner suffix for retired config keys that are *actually present* in this file.
///
/// `GovernorConfig::warnings` carries one line per retired key (`[governor] high is retired
/// and has no effect …`). A hardcoded list used to be printed even after the keys were
/// removed, which made the banner lie about the file it had just read.
fn retired_suffix(warnings: &[String]) -> String {
    let keys: Vec<&str> = warnings
        .iter()
        .filter_map(|warning| warning.strip_prefix("[governor] "))
        .filter_map(|warning| warning.split_once(" is retired").map(|(key, _)| key))
        .collect();
    if keys.is_empty() {
        String::new()
    } else {
        format!(" ({}) retired", keys.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::port::{ApplyOutcome, Clock, Host, HwClient, Journal, TempSource};
    use crate::{ManualFan, PolicyRead};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    struct TestClock;
    impl Clock for TestClock {
        fn boot_time(&self) -> crate::BootTime {
            crate::BootTime(100)
        }
        fn sleep(&self, _d: Duration) {}
    }

    /// TASKS r145 S1: a temperature source that is gone (the degraded loop path).
    struct NoTemps;
    impl TempSource for NoTemps {
        fn read(&self) -> Option<i32> {
            None
        }
    }

    struct TestTemps;
    impl TempSource for TestTemps {
        fn read(&self) -> Option<i32> {
            Some(30)
        }
    }

    #[derive(Default)]
    struct TestJournal;
    impl Journal for TestJournal {
        fn event(&self, _msg: &str) {}
        fn warn(&self, _msg: &str) {}
        fn fatal(&self, _msg: &str) {}
    }

    /// TASKS r66 T70: the journal side matters -- a refusal must not print the `released`
    /// event, and the `exit pending` line must say what is owed.
    #[derive(Clone, Default)]
    struct RecordingJournal(Arc<std::sync::Mutex<Vec<String>>>);

    impl RecordingJournal {
        fn has(&self, needle: &str) -> bool {
            let lines = self.0.lock().expect("journal lock");
            lines.iter().any(|line| line.contains(needle))
        }

        fn count(&self, needle: &str) -> usize {
            let lines = self.0.lock().expect("journal lock");
            lines.iter().filter(|line| line.contains(needle)).count()
        }
    }

    impl Journal for RecordingJournal {
        fn event(&self, msg: &str) {
            self.0.lock().expect("journal lock").push(msg.to_owned());
        }
        fn warn(&self, msg: &str) {
            self.0.lock().expect("journal lock").push(msg.to_owned());
        }
        fn fatal(&self, msg: &str) {
            self.0.lock().expect("journal lock").push(msg.to_owned());
        }
    }

    struct TestHost;
    impl Host for TestHost {
        fn read_mode(&self) -> PolicyRead {
            PolicyRead::Value("system".to_owned())
        }
        fn read_intent(&self) -> PolicyRead {
            PolicyRead::Value("balanced".to_owned())
        }
        fn manual_fan(&self, _now: u64) -> ManualFan {
            ManualFan::Inactive
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            Ok(false)
        }
        fn write_fan_source(
            &self,
            _source: &str,
            _duty: u8,
            _boot_time: u64,
        ) -> Result<(), String> {
            Ok(())
        }
        fn write_auto_tier(
            &self,
            _tier: &str,
            _busy: Option<u8>,
            _busy_cores: Option<u8>,
            _ncpu: Option<u8>,
            _load: Option<f64>,
            _reason: &str,
            _boot_time: u64,
            _since: Option<u64>,
            _entry_since: Option<u64>,
            _exit_since: Option<u64>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn heartbeat(&self, _boot_time: u64) -> Result<(), String> {
            Ok(())
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        /// TASKS r84 T107: the staging gate reads this; say "busy" EXPLICITLY so an existing
        /// vendor test cannot pass just because the default is `None` (that would be the
        /// silent old behaviour the task book warns about).
        fn cpu_busy_pct(&self) -> Option<u8> {
            Some(100)
        }
    }

    /// r215 S2: records `Host::write_pl_heartbeat` calls so the engine's "only a landed,
    /// non-dry-run PL re-assert records one" rule is pinned by a test.
    #[derive(Clone, Default)]
    struct PlHeartbeatHost {
        calls: Arc<AtomicUsize>,
        last_boot: Arc<std::sync::Mutex<Option<u64>>>,
    }

    impl Host for PlHeartbeatHost {
        fn read_mode(&self) -> PolicyRead {
            TestHost.read_mode()
        }
        fn read_intent(&self) -> PolicyRead {
            TestHost.read_intent()
        }
        fn manual_fan(&self, now: u64) -> ManualFan {
            TestHost.manual_fan(now)
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            TestHost.clear_manual_fan()
        }
        fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
            TestHost.write_fan_source(source, duty, boot_time)
        }
        #[allow(clippy::too_many_arguments)]
        fn write_auto_tier(
            &self,
            tier: &str,
            busy: Option<u8>,
            busy_cores: Option<u8>,
            ncpu: Option<u8>,
            load: Option<f64>,
            reason: &str,
            boot_time: u64,
            since: Option<u64>,
            entry_since: Option<u64>,
            exit_since: Option<u64>,
        ) -> Result<(), String> {
            TestHost.write_auto_tier(
                tier,
                busy,
                busy_cores,
                ncpu,
                load,
                reason,
                boot_time,
                since,
                entry_since,
                exit_since,
            )
        }
        fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
            TestHost.heartbeat(boot_time)
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        fn write_pl_heartbeat(&self, boot_time: u64) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_boot.lock().expect("pl heartbeat lock") = Some(boot_time);
            Ok(())
        }
    }

    /// r187 S1: a host that replays an AC sequence and records the policy writes the
    /// governor asks for on true edges.
    #[derive(Clone, Default)]
    struct EdgeHost {
        battery: std::sync::Arc<std::sync::Mutex<Vec<Option<bool>>>>,
        mode: std::sync::Arc<std::sync::Mutex<String>>,
        intent: std::sync::Arc<std::sync::Mutex<String>>,
        writes: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
        fail_next: std::sync::Arc<std::sync::Mutex<usize>>,
    }

    impl EdgeHost {
        fn new(mode: &str, intent: &str, battery: Vec<Option<bool>>) -> Self {
            Self {
                battery: std::sync::Arc::new(std::sync::Mutex::new(battery)),
                mode: std::sync::Arc::new(std::sync::Mutex::new(mode.to_owned())),
                intent: std::sync::Arc::new(std::sync::Mutex::new(intent.to_owned())),
                writes: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                fail_next: std::sync::Arc::new(std::sync::Mutex::new(0)),
            }
        }

        fn writes(&self) -> Vec<(String, String)> {
            self.writes.lock().expect("writes lock").clone()
        }

        fn fail_next(&self, count: usize) {
            *self.fail_next.lock().expect("fail lock") = count;
        }
    }

    impl Host for EdgeHost {
        fn read_mode(&self) -> PolicyRead {
            PolicyRead::Value(self.mode.lock().expect("mode lock").clone())
        }
        fn read_intent(&self) -> PolicyRead {
            PolicyRead::Value(self.intent.lock().expect("intent lock").clone())
        }
        fn write_ac_defaults(&self, tier: &str, turbo: &str) -> Result<(), String> {
            let mut fails = self.fail_next.lock().expect("fail lock");
            if *fails > 0 {
                *fails -= 1;
                return Err("forced sandbox EROFS".to_owned());
            }
            drop(fails);
            self.writes
                .lock()
                .expect("writes lock")
                .push((tier.to_owned(), turbo.to_owned()));
            Ok(())
        }
        fn on_battery(&self) -> Option<bool> {
            let mut queue = self.battery.lock().expect("battery lock");
            if queue.len() > 1 {
                queue.remove(0)
            } else {
                queue.first().copied().flatten()
            }
        }
        fn manual_fan(&self, now: u64) -> ManualFan {
            TestHost.manual_fan(now)
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            TestHost.clear_manual_fan()
        }
        fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
            TestHost.write_fan_source(source, duty, boot_time)
        }
        #[allow(clippy::too_many_arguments)]
        fn write_auto_tier(
            &self,
            tier: &str,
            busy: Option<u8>,
            busy_cores: Option<u8>,
            ncpu: Option<u8>,
            load: Option<f64>,
            reason: &str,
            boot_time: u64,
            since: Option<u64>,
            entry_since: Option<u64>,
            exit_since: Option<u64>,
        ) -> Result<(), String> {
            TestHost.write_auto_tier(
                tier,
                busy,
                busy_cores,
                ncpu,
                load,
                reason,
                boot_time,
                since,
                entry_since,
                exit_since,
            )
        }
        fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
            TestHost.heartbeat(boot_time)
        }
        fn cpu_busy_pct(&self) -> Option<u8> {
            Some(0)
        }
    }

    /// A host whose CPU is exactly as busy as the test says (TASKS r84 T107).
    struct BusyHost(Option<u8>);

    impl Host for BusyHost {
        fn read_mode(&self) -> PolicyRead {
            TestHost.read_mode()
        }
        fn read_intent(&self) -> PolicyRead {
            TestHost.read_intent()
        }
        fn manual_fan(&self, now: u64) -> ManualFan {
            TestHost.manual_fan(now)
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            TestHost.clear_manual_fan()
        }
        fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
            TestHost.write_fan_source(source, duty, boot_time)
        }
        #[allow(clippy::too_many_arguments)]
        fn write_auto_tier(
            &self,
            tier: &str,
            busy: Option<u8>,
            busy_cores: Option<u8>,
            ncpu: Option<u8>,
            load: Option<f64>,
            reason: &str,
            boot_time: u64,
            since: Option<u64>,
            entry_since: Option<u64>,
            exit_since: Option<u64>,
        ) -> Result<(), String> {
            TestHost.write_auto_tier(
                tier,
                busy,
                busy_cores,
                ncpu,
                load,
                reason,
                boot_time,
                since,
                entry_since,
                exit_since,
            )
        }
        fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
            TestHost.heartbeat(boot_time)
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        fn cpu_busy_pct(&self) -> Option<u8> {
            self.0
        }
    }

    /// TASKS r143 S1: a host with a scripted OS lever and recorded writes.
    #[derive(Clone)]
    struct LeverHost {
        platform: crate::platform::PlatformRead,
        turbo: crate::PolicyRead,
        mode: crate::PolicyRead,
        intent: crate::PolicyRead,
        no_turbo: Option<u8>,
        epp: Option<String>,
        levers: Arc<std::sync::Mutex<Vec<(String, u8, String)>>>,
        dirty: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Default for LeverHost {
        fn default() -> Self {
            Self {
                platform: crate::platform::PlatformRead::assumed(),
                turbo: crate::PolicyRead::Missing,
                mode: crate::PolicyRead::Missing,
                intent: crate::PolicyRead::Missing,
                no_turbo: Some(1),
                epp: Some("balance_performance".to_owned()),
                levers: Arc::default(),
                dirty: Arc::default(),
            }
        }
    }

    impl Host for LeverHost {
        fn platform(&self) -> crate::platform::PlatformRead {
            self.platform.clone()
        }
        fn read_mode(&self) -> PolicyRead {
            self.mode.clone()
        }
        fn read_intent(&self) -> PolicyRead {
            self.intent.clone()
        }
        fn read_turbo(&self) -> crate::PolicyRead {
            self.turbo.clone()
        }
        fn read_no_turbo(&self) -> Option<u8> {
            self.no_turbo
        }
        fn read_epp(&self) -> Option<String> {
            self.epp.clone()
        }
        fn write_lever(
            &self,
            control: &str,
            no_turbo: u8,
            epp: &str,
            _boot_time: u64,
        ) -> Result<(), String> {
            self.levers.lock().expect("lever lock").push((
                control.to_owned(),
                no_turbo,
                epp.to_owned(),
            ));
            Ok(())
        }
        fn write_lever_dirty(&self, _boot_time: u64, reason: &str) -> Result<(), String> {
            self.dirty
                .lock()
                .expect("dirty lock")
                .push(reason.to_owned());
            Ok(())
        }
        fn manual_fan(&self, now: u64) -> ManualFan {
            TestHost.manual_fan(now)
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            TestHost.clear_manual_fan()
        }
        fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
            TestHost.write_fan_source(source, duty, boot_time)
        }
        #[allow(clippy::too_many_arguments)]
        fn write_auto_tier(
            &self,
            tier: &str,
            busy: Option<u8>,
            busy_cores: Option<u8>,
            ncpu: Option<u8>,
            load: Option<f64>,
            reason: &str,
            boot_time: u64,
            since: Option<u64>,
            entry_since: Option<u64>,
            exit_since: Option<u64>,
        ) -> Result<(), String> {
            TestHost.write_auto_tier(
                tier,
                busy,
                busy_cores,
                ncpu,
                load,
                reason,
                boot_time,
                since,
                entry_since,
                exit_since,
            )
        }
        fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
            TestHost.heartbeat(boot_time)
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        fn cpu_busy_pct(&self) -> Option<u8> {
            Some(100)
        }
    }

    /// TASKS r141 S3: a host that records the published `(source, duty)` pairs.
    #[derive(Clone, Default)]
    struct SourceHost(Arc<std::sync::Mutex<Vec<(String, u8)>>>);

    impl Host for SourceHost {
        fn read_mode(&self) -> PolicyRead {
            TestHost.read_mode()
        }
        fn read_intent(&self) -> PolicyRead {
            TestHost.read_intent()
        }
        fn manual_fan(&self, now: u64) -> ManualFan {
            TestHost.manual_fan(now)
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            TestHost.clear_manual_fan()
        }
        fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
            self.0
                .lock()
                .expect("source lock")
                .push((source.to_owned(), duty));
            TestHost.write_fan_source(source, duty, boot_time)
        }
        #[allow(clippy::too_many_arguments)]
        fn write_auto_tier(
            &self,
            tier: &str,
            busy: Option<u8>,
            busy_cores: Option<u8>,
            ncpu: Option<u8>,
            load: Option<f64>,
            reason: &str,
            boot_time: u64,
            since: Option<u64>,
            entry_since: Option<u64>,
            exit_since: Option<u64>,
        ) -> Result<(), String> {
            TestHost.write_auto_tier(
                tier,
                busy,
                busy_cores,
                ncpu,
                load,
                reason,
                boot_time,
                since,
                entry_since,
                exit_since,
            )
        }
        fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
            TestHost.heartbeat(boot_time)
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        fn cpu_busy_pct(&self) -> Option<u8> {
            Some(100)
        }
    }

    /// Counts the two release writes and lets a test choose which one lands.
    #[derive(Clone, Default)]
    struct TestHw {
        inner: Arc<TestHwInner>,
    }

    #[derive(Default)]
    struct TestHwInner {
        fan_calls: AtomicUsize,
        clear_calls: AtomicUsize,
        pl_calls: AtomicUsize,
        vendor_calls: AtomicUsize,
        fan_ok: AtomicBool,
        clear_ok: AtomicBool,
        pl_ok: AtomicBool,
        vendor_ok: AtomicBool,
        /// TASKS r66 T70: make the FIRST `clear_power_limits` refuse, then accept -- the
        /// executor that hiccups once and then answers.
        clear_fail_first: AtomicBool,
        /// TASKS r85 T109: the executor's fan claim (what `status` reports). `None` keeps the
        /// historical `override:60` so existing tests are unchanged.
        claim: std::sync::Mutex<Option<String>>,
        /// TASKS r85 T109: make `enter_vendor_perf` re-derive the curve, i.e. flip the claim
        /// to `auto:cool` -- exactly what `ApplySystemPowerProfile{Performance}` does on the
        /// machine.
        vendor_drops_claim: AtomicBool,
        /// TASKS r86 T110: a successful `clear-power-limits` also re-derives the curve.
        clear_drops_claim: AtomicBool,
        /// TASKS r86 T110: and so does a durable-curve pin (`SEFM`).
        pin_drops_claim: AtomicBool,
        /// TASKS r141 S1: a `set-power-limits` that has to leave 0xFF writes `SEFM`/`SEPL`
        /// and the executor re-derives the curve -- claim + pair both move.
        set_leaves_vendor: AtomicBool,
        set_drops_claim: AtomicBool,
        /// Whether `apply_profile` (the curve write) succeeds. Default false keeps every
        /// existing test's behaviour; a test that needs the bootstrap to be marked done sets it.
        apply_ok: AtomicBool,
        /// r209 S1: how many curve writes were attempted, so a resume re-assert is asserted
        /// as a write and not just as a journal line.
        apply_calls: AtomicUsize,
        /// r211 B: make a successful `apply_profile` move the reported claim to
        /// `auto:<curve>`, like the executor does. Default false keeps every existing test's
        /// static claim; a multi-tick boot/backoff test needs it or it would reconcile every
        /// tick against a claim that never follows the write.
        apply_updates_claim: AtomicBool,
        /// Whether `pin_durable_curve` succeeds.
        pin_ok: AtomicBool,
        /// TASKS r138 S3: how many pins were attempted (first known tick, drift, retry).
        pin_calls: AtomicUsize,
        /// TASKS r67 T84: the PL regime this executor reports (a real executor always does).
        status_pl: std::sync::Mutex<Option<crate::PlStateView>>,
        /// TASKS r67 T84: the per-tick snapshot, for reconnect tests. `None` = the mock does
        /// not model telemetry (the default, which keeps the loop inert).
        telemetry: std::sync::Mutex<Option<crate::Telemetry>>,
        /// Force `telemetry()` to answer `None` (an unreachable executor).
        telemetry_down: AtomicBool,
        /// TASKS r129 T223: pretend `/proc/acpi/call` is absent (`Dark`), not merely silent.
        ec_missing: AtomicBool,
        /// TASKS r118 T205: the ORDER of the EC writes, so a vendor episode can be asserted as
        /// a sequence and not just as a total.
        order: std::sync::Mutex<Vec<&'static str>>,
        /// TASKS r120 T209: the duty of the last `set-fan-speed`, so "the manual fan was
        /// re-taken" is asserted as a value, not just as a call count.
        fan_pct: std::sync::Mutex<Option<u8>>,
        /// TASKS r138 S3: the EC's `(CEFM, EPLE)` pair this executor would report. Every
        /// successful profile write updates it the way the firmware does, so the governor's
        /// own writes and a third party's can be told apart.
        aml: std::sync::Mutex<(String, String)>,
    }

    impl HwClient for TestHw {
        fn status(&self) -> Option<crate::StatusView> {
            let claim = self
                .inner
                .claim
                .lock()
                .expect("claim lock")
                .clone()
                .unwrap_or_else(|| "override:60".to_owned());
            let view = crate::StatusView::new(claim, BTreeMap::new());
            match self.inner.status_pl.lock().expect("status lock").clone() {
                Some(pl) => Some(crate::StatusView {
                    pl: Some(pl),
                    ..view
                }),
                None => Some(view),
            }
        }
        fn telemetry(&self) -> Option<crate::Telemetry> {
            if self.inner.telemetry_down.load(Ordering::SeqCst) {
                return None;
            }
            self.inner.telemetry.lock().expect("telemetry lock").clone()
        }
        fn ec_writer_present(&self) -> bool {
            !self.inner.ec_missing.load(Ordering::SeqCst)
        }
        fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
            self.inner.apply_calls.fetch_add(1, Ordering::SeqCst);
            let ok = self.inner.apply_ok.load(Ordering::SeqCst);
            if ok && self.inner.apply_updates_claim.load(Ordering::SeqCst) {
                let claim = format!("auto:{}", curve.name());
                *self.inner.claim.lock().expect("claim lock") = Some(claim.clone());
                // The next tick must see the claim the write left behind, or a multi-tick
                // test would reconcile against a stale snapshot every tick.
                if let Some(telemetry) = self
                    .inner
                    .telemetry
                    .lock()
                    .expect("telemetry lock")
                    .as_mut()
                {
                    telemetry.status.fan = claim;
                }
            }
            ApplyOutcome {
                ok,
                warnings: Vec::new(),
            }
        }
        fn set_power_limits(&self, _limits: PowerLimits) -> ApplyOutcome {
            self.inner.pl_calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .order
                .lock()
                .expect("order lock")
                .push("set_power_limits");
            let ok = self.inner.pl_ok.load(Ordering::SeqCst);
            if ok && self.inner.set_leaves_vendor.load(Ordering::SeqCst) {
                // `leave_vendor_with_limits_actions`: SEFM(0) + SEPL(1) + the curve.
                *self.inner.aml.lock().expect("aml lock") = ("0x0".to_owned(), "0x1".to_owned());
            }
            if ok && self.inner.set_drops_claim.load(Ordering::SeqCst) {
                *self.inner.claim.lock().expect("claim lock") = Some("auto:cool".to_owned());
            }
            ApplyOutcome {
                ok,
                warnings: Vec::new(),
            }
        }
        fn set_fan_speed(&self, pct: u8) -> ApplyOutcome {
            self.inner.fan_calls.fetch_add(1, Ordering::SeqCst);
            *self.inner.fan_pct.lock().expect("fan pct lock") = Some(pct);
            let ok = self.inner.fan_ok.load(Ordering::SeqCst);
            if ok {
                // A real `set-fan-speed` leaves the claim as `override:<pct>`.
                *self.inner.claim.lock().expect("claim lock") = Some(format!("override:{pct}"));
            }
            ApplyOutcome {
                ok,
                warnings: Vec::new(),
            }
        }
        fn clear_power_limits(&self, _curve: Option<Curve>) -> ApplyOutcome {
            self.inner.clear_calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .order
                .lock()
                .expect("order lock")
                .push("clear_power_limits");
            let refused_once = self.inner.clear_fail_first.swap(false, Ordering::SeqCst);
            let ok = !refused_once && self.inner.clear_ok.load(Ordering::SeqCst);
            if ok {
                // `SEFM(0)` + `SEPL(1)`: the firmware's own re-derivation after a release.
                *self.inner.aml.lock().expect("aml lock") = ("0x0".to_owned(), "0x1".to_owned());
            }
            if ok && self.inner.clear_drops_claim.load(Ordering::SeqCst) {
                *self.inner.claim.lock().expect("claim lock") = Some("auto:cool".to_owned());
            }
            ApplyOutcome {
                ok,
                warnings: Vec::new(),
            }
        }
        fn pin_durable_curve(&self) -> ApplyOutcome {
            self.inner.pin_calls.fetch_add(1, Ordering::SeqCst);
            let ok = self.inner.pin_ok.load(Ordering::SeqCst);
            if ok {
                // `SEFM(0)` only: `CEFM=0`, `EPLE` is left exactly as it was.
                self.inner.aml.lock().expect("aml lock").0 = "0x0".to_owned();
            }
            if ok && self.inner.pin_drops_claim.load(Ordering::SeqCst) {
                *self.inner.claim.lock().expect("claim lock") = Some("auto:cool".to_owned());
            }
            ApplyOutcome {
                ok,
                warnings: Vec::new(),
            }
        }
        fn enter_vendor_perf(&self) -> ApplyOutcome {
            self.inner.vendor_calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .order
                .lock()
                .expect("order lock")
                .push("enter_vendor_perf");
            let ok = self.inner.vendor_ok.load(Ordering::SeqCst);
            if ok {
                // `SEFM(0)` + `SEPL(0)`: the firmware 0xFF policy.
                *self.inner.aml.lock().expect("aml lock") = ("0x0".to_owned(), "0x0".to_owned());
            }
            if ok && self.inner.vendor_drops_claim.load(Ordering::SeqCst) {
                // TASKS r85 T109: the system profile re-derives 0x79, so the claim becomes
                // `auto:<curve>` and no longer names our duty.
                *self.inner.claim.lock().expect("claim lock") = Some("auto:cool".to_owned());
            }
            ApplyOutcome {
                ok,
                warnings: Vec::new(),
            }
        }
    }

    /// TASKS r138 S3: the AML map this executor would report right now.
    fn aml_of(hw: &TestHw) -> BTreeMap<String, String> {
        let (cefm, eple) = hw.inner.aml.lock().expect("aml lock").clone();
        let mut aml = BTreeMap::new();
        aml.insert("CEFM".to_owned(), cefm);
        aml.insert("EPLE".to_owned(), eple);
        aml
    }

    fn hand_back(
        release_fan: bool,
        release_pl: bool,
        fan_ok: bool,
        clear_ok: bool,
    ) -> (usize, usize) {
        let hw = TestHw::default();
        hw.inner.fan_ok.store(fan_ok, Ordering::SeqCst);
        hw.inner.clear_ok.store(clear_ok, Ordering::SeqCst);
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            GovernorConfig::default(),
        );
        daemon.release_to_system(crate::BootTime(100), release_fan, release_pl, false);
        (
            hw.inner.fan_calls.load(Ordering::SeqCst),
            hw.inner.clear_calls.load(Ordering::SeqCst),
        )
    }

    /// r187 S1: only a real AC edge in sv + a manual tier writes defaults, exactly once per
    /// edge. Same-state ticks, first reads, auto and mode=system write nothing.
    #[test]
    fn an_ac_edge_writes_manual_defaults_only_once() {
        let run = |mode: &str, intent: &str, battery: Vec<Option<bool>>| {
            let ticks = battery.len() as u64;
            let host = EdgeHost::new(mode, intent, battery);
            let seen = host.clone();
            let config = GovernorConfig {
                max_ticks: Some(ticks),
                ..GovernorConfig::default()
            };
            let mut daemon = Daemon::new(
                TestClock,
                TestTemps,
                TestHw::default(),
                TestJournal,
                host,
                config,
            );
            daemon.run().expect("AC sequence runs");
            seen.writes()
        };

        assert_eq!(
            run(
                "sv",
                "performance",
                vec![
                    Some(false),
                    Some(true),
                    Some(true),
                    Some(false),
                    Some(false),
                ],
            ),
            vec![
                ("power-saver".to_owned(), "off".to_owned()),
                ("balanced".to_owned(), "on".to_owned()),
            ]
        );
        // The first known reading and an unknown->known transition are not edges.
        assert!(run("sv", "performance", vec![None, Some(true), Some(true)]).is_empty());
        assert!(run("sv", "performance", vec![Some(false), None, Some(false)]).is_empty());
        // auto and mode=system are not taken over by this rule.
        assert!(run("sv", "auto", vec![Some(false), Some(true)]).is_empty());
        assert!(run("system", "performance", vec![Some(false), Some(true)]).is_empty());
    }

    /// r188 S2: a failed AC-edge write warns (notice is not enough) and is retried on the
    /// next tick; a steady failure warns only once.
    #[test]
    fn a_failed_ac_edge_is_warned_and_retried() {
        let host = EdgeHost::new(
            "sv",
            "performance",
            vec![Some(false), Some(true), Some(true), Some(true)],
        );
        host.fail_next(1);
        let seen = host.clone();
        let journal = RecordingJournal::default();
        let seen_journal = journal.clone();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            journal,
            host,
            GovernorConfig {
                max_ticks: Some(4),
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("AC retry sequence runs");
        assert_eq!(
            seen.writes(),
            vec![("power-saver".to_owned(), "off".to_owned())],
            "the first write failed; the retry landed exactly once"
        );
        assert_eq!(seen_journal.count("AC edge defaults not written"), 1);
        assert_eq!(seen_journal.count("AC unplugged"), 1);

        // Permanent failure: warning is rate-limited and the pending edge stays visible.
        let host = EdgeHost::new(
            "sv",
            "performance",
            vec![Some(false), Some(true), Some(true), Some(true)],
        );
        host.fail_next(99);
        let journal = RecordingJournal::default();
        let seen_journal = journal.clone();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            journal,
            host,
            GovernorConfig {
                max_ticks: Some(4),
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("AC failure sequence runs");
        assert_eq!(seen_journal.count("AC edge defaults not written"), 1);
        assert_eq!(seen_journal.count("AC unplugged"), 0);
    }

    /// r190 S3: each new edge gets its own first-failure warning even when the previous
    /// edge failed less than 60 s earlier; a steady failing edge stays rate-limited.
    #[test]
    fn each_failing_ac_edge_warns_once() {
        let host = EdgeHost::new("sv", "performance", vec![]);
        host.fail_next(99);
        let journal = RecordingJournal::default();
        let seen_journal = journal.clone();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            journal,
            host,
            GovernorConfig::default(),
        );
        daemon.policy.mode = ControlMode::Sv;
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);

        // Edge 1: AC -> battery at t=100, write fails -> one warning.
        daemon.loop_state.battery_prev = Some(false);
        daemon.loop_state.battery_now = Some(true);
        daemon.ac_edge_step(crate::BootTime(100));
        // Edge 2 only 5 s later: still its OWN first-failure warning.
        daemon.loop_state.battery_prev = Some(true);
        daemon.loop_state.battery_now = Some(false);
        daemon.ac_edge_step(crate::BootTime(105));
        assert_eq!(
            seen_journal.count("AC edge defaults not written"),
            2,
            "each new edge warns on its first failure"
        );
        // Same edge, repeated failures inside 60 s: rate-limited, no extra warning.
        for at in [110, 115, 120] {
            daemon.loop_state.battery_prev = Some(false);
            daemon.loop_state.battery_now = Some(false);
            daemon.ac_edge_step(crate::BootTime(at));
        }
        assert_eq!(
            seen_journal.count("AC edge defaults not written"),
            2,
            "steady retries of the same edge stay rate-limited inside 60 s"
        );
    }

    /// Round 31 S4: the `mode=system` hand-back is ONE `clear-power-limits` sequence when both
    /// halves are owed; `set_fan_speed(0)` is only the fan-half fallback. The direct branches
    /// (only fan / only PL) are kept for partial retries and covered here.
    /// r199 A1: a pending AC-edge default belongs to the tier chosen AT THE EDGE. If the
    /// user picks a different manual tier while the write is failing, the stale retry must be
    /// dropped instead of overwriting the new choice.
    #[test]
    fn a_new_manual_tier_during_a_failed_ac_edge_is_not_clobbered() {
        let host = EdgeHost::new("sv", "performance", vec![]);
        host.fail_next(1);
        let seen = host.clone();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            TestJournal,
            host,
            GovernorConfig::default(),
        );
        daemon.policy.mode = ControlMode::Sv;
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);

        // AC -> battery edge; the first write fails and the pending defaults stay queued.
        daemon.loop_state.battery_prev = Some(false);
        daemon.loop_state.battery_now = Some(true);
        daemon.ac_edge_step(crate::BootTime(100));
        assert!(daemon.loop_state.ac_edge_pending.is_some());

        // User picks a different manual tier before the retry. The stale defaults must go,
        // with no write at all -- the new tier and its turbo survive.
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        daemon.loop_state.battery_prev = Some(true);
        daemon.loop_state.battery_now = Some(true);
        daemon.ac_edge_step(crate::BootTime(105));
        assert!(daemon.loop_state.ac_edge_pending.is_none());
        assert!(
            seen.writes().is_empty(),
            "the new manual choice was not clobbered"
        );
        assert_eq!(daemon.policy.intent.name(), "balanced");
    }

    /// r199 A2: every spelling the AML parser accepts means "still in 0xFF".
    #[test]
    fn eple_spellings_agree_with_vendor_truth() {
        for raw in ["0x0", "0X0", "0", "0x00"] {
            let aml = Some(BTreeMap::from([("EPLE".to_owned(), raw.to_owned())]));
            assert!(eple_is_zero(&aml), "{raw} must mean firmware 0xFF");
        }
        let aml = Some(BTreeMap::from([("EPLE".to_owned(), "0x1".to_owned())]));
        assert!(!eple_is_zero(&aml));
        assert!(!eple_is_zero(&None));
    }

    #[test]
    fn the_hand_back_sends_one_sequence() {
        // Both owed, clear lands: one clear, no separate fan release.
        assert_eq!(hand_back(true, true, true, true), (0, 1));
        // Both owed, clear fails: the fan half is the fallback.
        assert_eq!(hand_back(true, true, true, false), (1, 1));
        // Only the fan is owed.
        assert_eq!(hand_back(true, false, true, true), (1, 0));
        // Only the PL is owed.
        assert_eq!(hand_back(false, true, true, true), (0, 1));
        // Nothing owed (manual / already released).
        assert_eq!(hand_back(false, false, true, true), (0, 0));
    }

    /// TASKS r41 S2: the staging caps (eco clear -> 17/20) are recorded as `ok` ONLY when BOTH
    /// writes land. A refusal stays in Staging (no 0xFF), and the retry is bounded by 60 s --
    /// the old code marked success unconditionally and re-sent every tick.
    #[test]
    fn the_staging_caps_are_marked_only_when_both_writes_land() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        // The 17/20 write is refused: `pl_ok` keeps its false default.
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            GovernorConfig::default(),
        );
        daemon.pl.set_mode(crate::pl::PlMode::Staging);

        assert!(!daemon.stage_caps_step(crate::BootTime(100)));
        assert!(
            !daemon.pl.staging_caps_written(),
            "a refusal is not in force"
        );
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 1);

        // Inside the 60 s bound nothing is re-sent (the tick is 5 s, so this is 11 ticks).
        for at in [105, 115, 155] {
            assert!(!daemon.stage_caps_step(crate::BootTime(at)));
        }
        assert_eq!(
            hw.inner.clear_calls.load(Ordering::SeqCst),
            1,
            "the refused write must not be retried every tick"
        );

        // The retry lands, so the episode may advance; afterwards nothing is written.
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        assert!(daemon.stage_caps_step(crate::BootTime(160)));
        assert!(daemon.pl.staging_caps_written());
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 2);
        assert!(daemon.stage_caps_step(crate::BootTime(400)));
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 2);
    }

    /// TASKS r41 S2: vendor entry is gated on the staging caps. With a refusing executor the
    /// engine must not reach `enter_vendor_perf` (0xFF) at all -- it stays staged, where the
    /// tier envelope and the VR net still protect.
    #[test]
    fn a_staging_caps_failure_never_enters_vendor_perf() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(false, Ordering::SeqCst);
        hw.inner.pl_ok.store(false, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let config = GovernorConfig {
            vendor_perf: true,
            fan_continuous: true,
            ..GovernorConfig::default()
        };
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            config,
        );
        // Make the effective tier `performance` on AC without running the policy files.
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.pl.set_mode(crate::pl::PlMode::Staging);

        let mut ctx = TickContext {
            t: 60,
            now: crate::BootTime(100),
            telemetry: crate::Telemetry {
                status: crate::StatusView::new("auto:cool", BTreeMap::new()),
                power_watts: Some(25.0),
                skin1: Some(30),
                skin2: Some(30),
                skin_raw_c: Some(30.0),
                vr_c: Some(44),
                aml: None,
            },
            trusted: true,
            envelope: false,
            skin_control: Some(30),
            skin_for_fan: Some(30.0),
            firmware_drift: false,
            own_duty: false,
            applied: false,
            pl_moved: false,
            tier_changed: false,
        };
        // Even with five ready ticks the fan gate must not be reached while the caps failed.
        for _ in 0..6 {
            daemon.vendor_step(&mut ctx);
            daemon.pl.note_staging(95, Some(44));
        }
        assert!(!daemon.pl.staging_caps_written());
        assert_eq!(
            hw.inner.vendor_calls.load(Ordering::SeqCst),
            0,
            "0xFF must never be entered on unconfirmed staging caps"
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);
    }

    /// TASKS r164 S2: a due bootstrap no longer waits for the governor's own continuous duty
    /// to bleed out. On a cool machine it releases `_FSL`, applies the desired curve and
    /// marks the point done IN THE SAME TICK; a hot machine keeps the old deferral, and a
    /// human marker keeps its consume-without-write semantics.
    #[test]
    fn a_due_bootstrap_releases_the_governors_own_cool_duty() {
        let hw = TestHw::default();
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig {
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.manual_active = false;
        daemon.fan.set_duty_for_test(10);
        // TestClock says `start = 100`; the 45 s point is due at 145.
        let ctx = |now: u64, power: Option<f64>| TickContext {
            t: 34,
            now: crate::BootTime(now),
            telemetry: crate::Telemetry {
                status: crate::StatusView::new("override:10", BTreeMap::new()),
                power_watts: power,
                skin1: Some(29),
                skin2: Some(29),
                skin_raw_c: Some(29.65),
                vr_c: Some(40),
                aml: None,
            },
            trusted: true,
            envelope: false,
            skin_control: Some(29),
            skin_for_fan: Some(29.65),
            firmware_drift: false,
            own_duty: false,
            applied: false,
            pl_moved: false,
            tier_changed: false,
        };

        // Cool + own duty: release once, apply, mark done.
        let mut cool = ctx(145, Some(3.0));
        daemon.curve_step(&mut cool).expect("curve step");
        assert_eq!(
            *hw.inner.fan_pct.lock().expect("fan pct lock"),
            Some(0),
            "the bootstrap must release the governor's own duty"
        );
        assert!(
            journal.has("bootstrap@45s: released the continuous fan"),
            "the release must be journalled"
        );
        assert!(
            journal.has("bootstrap@45s: forcing desired=quiet"),
            "the point must still apply its curve"
        );
        assert!(
            !journal.has("deferred"),
            "it must not defer on a cool machine"
        );
        assert_eq!(
            daemon.fan.duty(),
            0,
            "the fan controller follows the release"
        );
        // The point is done: a later tick does not release again.
        let calls = hw.inner.fan_calls.load(Ordering::SeqCst);
        let mut later = ctx(150, Some(3.0));
        daemon.curve_step(&mut later).expect("curve step");
        assert_eq!(
            hw.inner.fan_calls.load(Ordering::SeqCst),
            calls,
            "a completed point must not write every tick"
        );

        // Hot/load-shaped + own duty: the old deferral stays.
        let hw_hot = TestHw::default();
        hw_hot.inner.fan_ok.store(true, Ordering::SeqCst);
        hw_hot.inner.apply_ok.store(true, Ordering::SeqCst);
        let hot_journal = RecordingJournal::default();
        let mut hot = Daemon::new(
            TestClock,
            TestTemps,
            hw_hot.clone(),
            hot_journal.clone(),
            TestHost,
            GovernorConfig {
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        hot.policy.manual_active = false;
        hot.fan.set_duty_for_test(10);
        let mut hot_ctx = ctx(145, Some(15.0));
        hot_ctx.telemetry.power_watts = Some(15.0);
        hot.curve_step(&mut hot_ctx).expect("curve step");
        assert!(
            hot_journal.has("deferred: the continuous fan owns the fan"),
            "a hot machine must not have its fan released"
        );
        assert_eq!(
            hw_hot.inner.fan_calls.load(Ordering::SeqCst),
            0,
            "no release on a load-shaped tick"
        );

        // A human marker: the point is consumed without a write (existing A6 rule).
        let hw_manual = TestHw::default();
        hw_manual.inner.fan_ok.store(true, Ordering::SeqCst);
        hw_manual.inner.apply_ok.store(true, Ordering::SeqCst);
        let manual_journal = RecordingJournal::default();
        let mut manual = Daemon::new(
            TestClock,
            TestTemps,
            hw_manual.clone(),
            manual_journal.clone(),
            TestHost,
            GovernorConfig {
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        manual.policy.manual_active = true;
        manual.fan.set_duty_for_test(10);
        let mut manual_ctx = ctx(145, Some(3.0));
        // A human marker shows up as a positive `override:<n>` claim, which is what
        // `parse_observed` calls Manual -- exactly the path the old code yields on.
        manual_ctx.telemetry.status = crate::StatusView::new("override:10", BTreeMap::new());
        manual.curve_step(&mut manual_ctx).expect("curve step");
        assert!(
            manual_journal.has("manual override active, skipping"),
            "a human marker must keep its semantics"
        );
        assert_eq!(
            hw_manual.inner.fan_calls.load(Ordering::SeqCst),
            0,
            "never write the fan over a human marker"
        );
    }

    /// TASKS r165 S1: the 7-10 W / 33-36 C mid band. The first gate is Load there, but a due
    /// bootstrap still releases our own duty to Idle because the bootstrap uses the LOOSER
    /// `boot_load_shaped` predicate. Power 10 W or skin 37 C is load-shaped for both: defer.
    #[test]
    fn the_mid_band_starts_load_but_a_due_bootstrap_still_releases() {
        let make = |skin: f32, power: Option<f64>| {
            let hw = TestHw::default();
            hw.inner.fan_ok.store(true, Ordering::SeqCst);
            hw.inner.apply_ok.store(true, Ordering::SeqCst);
            let journal = RecordingJournal::default();
            let mut daemon = Daemon::new(
                TestClock,
                TestTemps,
                hw.clone(),
                journal.clone(),
                TestHost,
                GovernorConfig {
                    fan_continuous: true,
                    // The shipped values: the 34 C idle target makes the mid band 33-36 C.
                    fan_target_idle_c: 34,
                    fan_load_power_w: 10.0,
                    ..GovernorConfig::default()
                },
            );
            daemon.policy.manual_active = false;
            daemon.fan.set_duty_for_test(10);
            let ctx = TickContext {
                t: 42,
                now: crate::BootTime(145), // the 45 s point is due
                telemetry: crate::Telemetry {
                    status: crate::StatusView::new("override:10", BTreeMap::new()),
                    power_watts: power,
                    skin1: Some(skin.round() as i32),
                    skin2: Some(skin.round() as i32),
                    skin_raw_c: Some(skin),
                    vr_c: Some(40),
                    aml: None,
                },
                trusted: true,
                envelope: false,
                skin_control: Some(skin.round() as i32),
                skin_for_fan: Some(skin),
                firmware_drift: false,
                own_duty: false,
                applied: false,
                pl_moved: false,
                tier_changed: false,
            };
            (daemon, hw, journal, ctx)
        };

        // Mid band: first gate Load (34 > 33), but the bootstrap releases.
        let (mut mid, mid_hw, mid_journal, mut mid_ctx) = make(34.0, Some(8.0));
        assert_eq!(
            crate::fan::first_gate(Some(8.0), Some(34), 42, 34, 1, 7.0),
            crate::fan::Gate::Load
        );
        assert!(!crate::fan::boot_load_shaped(
            Some(8.0),
            Some(34),
            42,
            34,
            10.0
        ));
        mid.curve_step(&mut mid_ctx).expect("curve step");
        assert_eq!(mid_hw.inner.fan_pct.lock().expect("pct").clone(), Some(0));
        assert!(mid_journal.has("bootstrap@45s: released the continuous fan"));
        assert!(mid_journal.has("bootstrap@45s: forcing desired=quiet"));
        assert!(
            !mid_journal.has("deferred"),
            "the mid band is not load-shaped"
        );
        assert_eq!(mid.fan.duty(), 0, "the fan controller followed the release");

        // Control: power exactly 10 W is load-shaped -- still deferred, no release.
        let (mut p10, p10_hw, p10_journal, mut p10_ctx) = make(34.0, Some(10.0));
        assert!(crate::fan::boot_load_shaped(
            Some(10.0),
            Some(34),
            42,
            34,
            10.0
        ));
        p10.curve_step(&mut p10_ctx).expect("curve step");
        assert!(p10_journal.has("deferred: the continuous fan owns the fan"));
        assert_eq!(p10_hw.inner.fan_calls.load(Ordering::SeqCst), 0);

        // Control: skin 37 C is load-shaped -- still deferred, no release.
        let (mut hot, hot_hw, hot_journal, mut hot_ctx) = make(37.0, Some(8.0));
        assert!(crate::fan::boot_load_shaped(
            Some(8.0),
            Some(37),
            42,
            34,
            10.0
        ));
        hot.curve_step(&mut hot_ctx).expect("curve step");
        assert!(hot_journal.has("deferred: the continuous fan owns the fan"));
        assert_eq!(hot_hw.inner.fan_calls.load(Ordering::SeqCst), 0);
    }

    /// TASKS r165 S2: a dry run must not claim it released the fan. The curve controller's own
    /// `[dry-run] would release` line stays; the engine's gate edge must say "would go idle"
    /// and must not move the in-memory gate (nothing was written).
    #[test]
    fn a_dry_run_bootstrap_never_claims_the_release_happened() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig {
                fan_continuous: true,
                dry_run: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.manual_active = false;
        daemon.fan.set_duty_for_test(10);
        let mut ctx = TickContext {
            t: 34,
            now: crate::BootTime(145),
            telemetry: crate::Telemetry {
                status: crate::StatusView::new("override:10", BTreeMap::new()),
                power_watts: Some(3.0),
                skin1: Some(29),
                skin2: Some(29),
                skin_raw_c: Some(29.65),
                vr_c: Some(40),
                aml: None,
            },
            trusted: true,
            envelope: false,
            skin_control: Some(29),
            skin_for_fan: Some(29.65),
            firmware_drift: false,
            own_duty: false,
            applied: false,
            pl_moved: false,
            tier_changed: false,
        };
        daemon.curve_step(&mut ctx).expect("curve step");
        let lines = journal.0.lock().expect("journal lock").clone();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("[dry-run] fan gate would go idle")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("[dry-run] would release the continuous fan")),
            "the curve controller's own hypothetical stays: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("released the continuous fan")),
            "no dry-run line may claim a landed release: {lines:?}"
        );
        assert_eq!(hw.inner.fan_calls.load(Ordering::SeqCst), 0, "no EC write");
        assert_eq!(
            daemon.fan.duty(),
            10,
            "the in-memory gate did not move either"
        );
    }

    /// TASKS r164 S3: the fan step reads the boot grace off the EC-lifecycle clock (the same
    /// origin the bootstrap uses), so the 5 s idle dwell applies at 5 s and the shipped 30 s
    /// returns after 60 s.
    #[test]
    fn the_fan_step_uses_the_short_dwell_inside_the_boot_grace_only() {
        let hw = TestHw::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw,
            TestJournal,
            TestHost,
            GovernorConfig {
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        let ctx = |now: u64, power: f64| TickContext {
            t: 60,
            now: crate::BootTime(now),
            telemetry: crate::Telemetry {
                status: crate::StatusView::new("auto:quiet", BTreeMap::new()),
                power_watts: Some(power),
                skin1: Some(30),
                skin2: Some(30),
                skin_raw_c: Some(30.0),
                vr_c: Some(40),
                aml: None,
            },
            trusted: true,
            envelope: false,
            skin_control: Some(30),
            skin_for_fan: Some(30.0),
            firmware_drift: false,
            own_duty: false,
            applied: false,
            pl_moved: false,
            tier_changed: false,
        };
        // Prime Load with a busy first tick (origin is 100).
        daemon.fan_step(&mut ctx(100, 15.0));
        assert_eq!(daemon.fan.gate(), crate::fan::Gate::Load);
        // 5 s of low power inside the grace: Idle.
        daemon.fan_step(&mut ctx(105, 3.0));
        daemon.fan_step(&mut ctx(110, 3.0));
        assert_eq!(
            daemon.fan.gate(),
            crate::fan::Gate::Idle,
            "t=110 is 10 s after start: 5 s of grace dwell is enough"
        );

        // A fresh daemon, same prime, but the low-power run starts after the grace: 30 s.
        let mut steady = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            TestJournal,
            TestHost,
            GovernorConfig {
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        steady.fan_step(&mut ctx(100, 15.0));
        steady.fan_step(&mut ctx(200, 3.0));
        steady.fan_step(&mut ctx(225, 3.0));
        assert_eq!(
            steady.fan.gate(),
            crate::fan::Gate::Load,
            "25 s < the shipped 30 s dwell (grace expired at 160)"
        );
        steady.fan_step(&mut ctx(230, 3.0));
        assert_eq!(
            steady.fan.gate(),
            crate::fan::Gate::Idle,
            "30 s of steady dwell reaches Idle"
        );
    }

    /// The telemetry a vendor-mode test needs: on AC, cool fan, no trip lines crossed.
    fn vendor_ctx(now: u64) -> TickContext {
        TickContext {
            t: 60,
            now: crate::BootTime(now),
            telemetry: crate::Telemetry {
                status: crate::StatusView::new("auto:cool", BTreeMap::new()),
                power_watts: Some(25.0),
                skin1: Some(30),
                skin2: Some(30),
                skin_raw_c: Some(30.0),
                vr_c: Some(40),
                aml: None,
            },
            trusted: true,
            envelope: false,
            skin_control: Some(30),
            skin_for_fan: Some(30.0),
            firmware_drift: false,
            own_duty: false,
            applied: false,
            pl_moved: false,
            tier_changed: false,
        }
    }

    /// TASKS r66 T70: a REFUSED hand-back is not an exit. The EC may still be at `SEPL(0)`
    /// (0xFF), so the mode stays `VendorPerf` (no PL writes, fan still leaned), no `released`
    /// event is printed, and the retry is bounded by `RETRY_BACKOFF_S` instead of every tick.
    #[test]
    fn a_refused_vendor_exit_stays_pending_until_the_retry_lands() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.clear_fail_first.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig {
                vendor_perf: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);

        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::VendorPerf,
            "a refused hand-back must not be recorded as an exit"
        );
        assert!(daemon.pl.exit_pending(), "the exit is still owed");
        assert!(
            !journal.has("released to firmware eco"),
            "the EC never acknowledged the hand-back, so it cannot be reported as released"
        );
        assert!(journal.has("exit pending"));
        assert_eq!(
            daemon.pl.limits(true, crate::Spp::Performance, false),
            None,
            "while 0xFF is unconfirmed the PL loop must not write a cap of its own"
        );

        // Inside the bound nothing is re-sent (5 s ticks, 60 s bound).
        for at in [105, 115, 155] {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(
            hw.inner.clear_calls.load(Ordering::SeqCst),
            1,
            "a refused exit must not be retried every tick"
        );
        assert!(daemon.pl.exit_pending());

        // The retry lands: only now does the episode end.
        ctx.now = crate::BootTime(161);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 2);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(!daemon.pl.exit_pending());
        assert!(journal.has("released to firmware eco"));
    }

    /// TASKS r66 T70: a new `performance` request must not overwrite an owed hand-back. The
    /// old exit completes first; only then may the engine stage again.
    #[test]
    fn a_new_performance_request_does_not_drop_the_pending_vendor_exit() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.clear_fail_first.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig {
                vendor_perf: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        daemon.policy.mode = crate::ControlMode::Sv;
        // On AC: the vendor gate reads the shared per-tick reading (TASKS r66 T73).
        daemon.loop_state.battery_now = Some(false);
        daemon.loop_state.busy_pct = Some(100);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);

        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert!(daemon.pl.exit_pending());

        // The user asks for performance again while the hand-back is still owed.
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        ctx.now = crate::BootTime(105);
        daemon.vendor_step(&mut ctx);
        assert_eq!(
            hw.inner.vendor_calls.load(Ordering::SeqCst),
            0,
            "0xFF must not be re-entered on top of an unconfirmed hand-back"
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(daemon.pl.exit_pending(), "the new request must not drop it");
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);

        // The retry lands (mode returns to the tier envelope)...
        ctx.now = crate::BootTime(170);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(!daemon.pl.exit_pending());

        // ...and the request is still there: the busy gate (r84 T107) wants two ticks, then
        // staging resumes -- nothing was lost.
        ctx.now = crate::BootTime(175);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        ctx.now = crate::BootTime(180);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);
    }

    /// A vendor-ready daemon whose CPU reports `busy` and whose fan sits at `duty`.
    fn busy_daemon(
        busy: Option<u8>,
        duty: u8,
        min_busy: u8,
    ) -> (
        Daemon<TestClock, TestTemps, TestHw, RecordingJournal, BusyHost>,
        TestHw,
        RecordingJournal,
    ) {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            BusyHost(busy),
            GovernorConfig {
                vendor_perf: true,
                pl_per_tier: true,
                vendor_min_busy_pct: min_busy,
                // Production runs the continuous fan; the claim re-assert (T109) only applies
                // when the governor owns the fan at all.
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.loop_state.battery_now = Some(false);
        // TASKS r160 S2: the staging gate reads the tick's sample, not a fresh one.
        daemon.loop_state.busy_pct = busy;
        daemon.fan.set_duty_for_test(duty);
        (daemon, hw, journal)
    }

    /// TASKS r160 S2: a Host that counts `cpu_busy_pct` calls and delegates everything else
    /// to `TestHost`.
    struct CountingBusyHost(Option<u8>, std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl Host for CountingBusyHost {
        fn read_mode(&self) -> PolicyRead {
            TestHost.read_mode()
        }
        fn read_intent(&self) -> PolicyRead {
            TestHost.read_intent()
        }
        fn manual_fan(&self, now: u64) -> ManualFan {
            TestHost.manual_fan(now)
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            TestHost.clear_manual_fan()
        }
        fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
            TestHost.write_fan_source(source, duty, boot_time)
        }
        #[allow(clippy::too_many_arguments)]
        fn write_auto_tier(
            &self,
            tier: &str,
            busy: Option<u8>,
            busy_cores: Option<u8>,
            ncpu: Option<u8>,
            load: Option<f64>,
            reason: &str,
            boot_time: u64,
            since: Option<u64>,
            entry_since: Option<u64>,
            exit_since: Option<u64>,
        ) -> Result<(), String> {
            TestHost.write_auto_tier(
                tier,
                busy,
                busy_cores,
                ncpu,
                load,
                reason,
                boot_time,
                since,
                entry_since,
                exit_since,
            )
        }
        fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
            TestHost.heartbeat(boot_time)
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        fn cpu_busy_pct(&self) -> Option<u8> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0
        }
    }

    /// TASKS r160 S2: `staging_entry_allowed` must consume the tick's sample; a second
    /// `/proc/stat` read would be a millisecond window and would advance the baselines.
    #[test]
    fn the_staging_gate_does_not_read_cpu_busy_again() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw,
            journal,
            CountingBusyHost(Some(100), std::sync::Arc::clone(&calls)),
            GovernorConfig {
                vendor_perf: true,
                vendor_min_busy_pct: 50,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.loop_state.battery_now = Some(false);
        daemon.loop_state.busy_pct = Some(100);
        assert!(
            !daemon.staging_entry_allowed(crate::BootTime(100)),
            "first tick arms"
        );
        assert!(
            daemon.staging_entry_allowed(crate::BootTime(105)),
            "second tick opens"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the gate must not call cpu_busy_pct itself"
        );
        // The tick sample is what decides: unknown holds.
        daemon.loop_state.busy_pct = None;
        assert!(!daemon.staging_entry_allowed(crate::BootTime(110)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// TASKS r84 T107: two busy cores (25 %) must never start staging -- the fan never
    /// sustains 90 % at that load, so staging would kick it for nothing.
    #[test]
    fn staging_busy_gate_light_load_never_stages() {
        let (mut daemon, hw, journal) = busy_daemon(Some(25), 30, 50);
        let mut ctx = vendor_ctx(100);
        for step in 0..10 {
            ctx.now = crate::BootTime(100 + step * 5);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
        assert!(journal.has("staging deferred (cpu 25% < 50%)"));
        assert_eq!(journal.count("staging deferred"), 1, "edge-triggered only");
    }

    /// A busy CPU with a fan that never reaches 90 %: stage, then give up at 90 s, stay off
    /// for 300 s, retry once after it. Never force 0xFF.
    #[test]
    fn staging_busy_gate_times_out_and_blocks_for_five_minutes() {
        let (mut daemon, hw, journal) = busy_daemon(Some(100), 30, 50);
        let mut ctx = vendor_ctx(100);
        for at in [100, 105] {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);

        ctx.now = crate::BootTime(195);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(
            hw.inner.vendor_calls.load(Ordering::SeqCst),
            0,
            "a timeout must NEVER force 0xFF"
        );
        assert!(journal.has("staging timed out (duty 30%, VR 40C); staying at the tier envelope"));

        for at in (200..=490).step_by(10) {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        for at in [500, 505] {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);
        assert_eq!(journal.count("vendor perf: staging (eco"), 2);
    }

    /// Busy CPU + fan in position still reaches the firmware 0xFF (regression).
    #[test]
    fn staging_busy_gate_heavy_load_still_enters_vendor_perf() {
        let (mut daemon, hw, _journal) = busy_daemon(Some(100), 95, 50);
        let mut ctx = vendor_ctx(100);
        for at in [100, 105, 110, 115, 120, 125, 130, 135] {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 1);
    }

    /// No CPU reading (first tick, or a platform without one) is NOT "busy enough".
    #[test]
    fn staging_busy_gate_none_never_stages() {
        let (mut daemon, hw, _journal) = busy_daemon(None, 95, 50);
        let mut ctx = vendor_ctx(100);
        for at in [100, 105, 110, 115, 120, 125] {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
    }

    /// `vendor_min_busy_pct = 0` restores the old behaviour: stage on the first tick.
    #[test]
    fn staging_busy_gate_zero_threshold_is_the_old_behaviour() {
        let (mut daemon, hw, _journal) = busy_daemon(Some(25), 30, 0);
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
    }

    /// TASKS r138 S2: a REFUSED 0xFF entry is bounded and must not throw away the fan the
    /// staging gate just brought into position. The old code re-ran `clear + enter` every tick
    /// (a write storm), and the clear's `auto:<curve>` claim made `reconcile_claim` drop the
    /// duty on the next tick.
    #[test]
    fn a_refused_vendor_entry_is_bounded_and_keeps_the_fan() {
        let (mut daemon, hw, journal) = busy_daemon(Some(100), 95, 50);
        hw.inner.vendor_ok.store(false, Ordering::SeqCst);
        // The clear LANDS and re-derives the curve: the executor's claim becomes `auto:*`.
        hw.inner.clear_drops_claim.store(true, Ordering::SeqCst);
        let mut ctx = vendor_ctx(100);
        for at in 100..=110 {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);
        let clears = hw.inner.clear_calls.load(Ordering::SeqCst);
        let vendors = hw.inner.vendor_calls.load(Ordering::SeqCst);
        assert!(vendors >= 1, "the entry was attempted");
        assert_eq!(
            journal.count("staying staged"),
            1,
            "one line per ATTEMPT, not per tick"
        );

        // Our own clear changed the claim; observing it must not be read as an external
        // release (the duty is the fan that was put in position for 0xFF).
        let telemetry = crate::Telemetry {
            status: daemon.hw.status().expect("status"),
            ..vendor_ctx(112).telemetry
        };
        daemon.observe_step(ctx.t, crate::BootTime(112), telemetry);
        assert!(
            daemon.fan.duty() > 0,
            "the staged fan was dropped by our own claim change"
        );

        // Inside the backoff bound: no new clear/enter per tick.
        for at in [115, 120, 125] {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert!(
            hw.inner.clear_calls.load(Ordering::SeqCst) <= clears + 1,
            "the refused entry must not re-clear every tick"
        );
        assert!(
            hw.inner.vendor_calls.load(Ordering::SeqCst) <= vendors + 1,
            "the refused entry must not re-enter every tick"
        );
        assert_eq!(journal.count("staying staged"), 1);
    }

    /// TASKS r86 T110: drive one fan step that CANNOT write on its own -- the PI's target duty
    /// equals the duty we hold (hot skin, already at max) -- so any `set_fan_speed` seen comes
    /// from the claim-refresh flag alone.
    fn hot_ctx(now: u64) -> TickContext {
        let mut ctx = vendor_ctx(now);
        ctx.skin_for_fan = Some(45.0);
        ctx.telemetry.skin1 = Some(45);
        ctx.telemetry.skin2 = Some(45);
        ctx.t = 95;
        ctx.trusted = true;
        ctx
    }

    fn claim(hw: &TestHw) -> Option<String> {
        hw.inner.claim.lock().expect("claim lock").clone()
    }

    /// The counter-proof test for T110: an own-request that changes the claim (here the vendor
    /// EXIT's clear) must be followed by exactly one duty write. On `d41af01` (T109 only, which
    /// patched the entry inline) this test fails: the clear leaves `auto:cool` and nothing
    /// writes, because the PI's duty does not change.
    #[test]
    fn claim_change_counter_proof_after_the_vendor_exit() {
        let (mut daemon, hw, _journal) = busy_daemon(Some(100), 100, 50);
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        hw.inner.clear_drops_claim.store(true, Ordering::SeqCst);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);
        // Leave vendor: `want` is false (balanced intent).
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(
            claim(&hw).as_deref(),
            Some("auto:cool"),
            "the clear re-derived the curve"
        );

        let before = hw.inner.fan_calls.load(Ordering::SeqCst);
        let mut hot = hot_ctx(105);
        daemon.fan_step(&mut hot);
        assert_eq!(
            hw.inner.fan_calls.load(Ordering::SeqCst) - before,
            1,
            "exactly one refresh write, and the PI itself had no reason to write"
        );
        assert_eq!(claim(&hw).as_deref(), Some("override:100"));
        assert!(!daemon.fan.reconcile_claim(true, "override:100", false));
    }

    /// The entry is the same mechanism now (T109's inline write is gone).
    #[test]
    fn claim_change_after_the_vendor_entry_refreshes_the_claim() {
        let (mut daemon, hw, _journal) = busy_daemon(Some(100), 100, 50);
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_drops_claim.store(true, Ordering::SeqCst);
        let mut ctx = vendor_ctx(100);
        for at in [100, 105, 110, 115, 120, 125, 130, 135] {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert_eq!(claim(&hw).as_deref(), Some("auto:cool"));

        let before = hw.inner.fan_calls.load(Ordering::SeqCst);
        let mut hot = hot_ctx(140);
        daemon.fan_step(&mut hot);
        assert_eq!(hw.inner.fan_calls.load(Ordering::SeqCst) - before, 1);
        assert_eq!(claim(&hw).as_deref(), Some("override:100"));
        assert!(!daemon.fan.reconcile_claim(true, "override:100", false));
    }

    /// The staging caps' eco clear is the third call site.
    #[test]
    fn claim_change_after_the_staging_caps_refreshes_the_claim() {
        let (mut daemon, hw, _journal) = busy_daemon(Some(100), 100, 50);
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        hw.inner.clear_drops_claim.store(true, Ordering::SeqCst);
        daemon.pl.set_mode(crate::pl::PlMode::Staging);
        assert!(daemon.stage_caps_step(crate::BootTime(100)));
        assert_eq!(claim(&hw).as_deref(), Some("auto:cool"));

        let before = hw.inner.fan_calls.load(Ordering::SeqCst);
        let mut hot = hot_ctx(105);
        daemon.fan_step(&mut hot);
        assert_eq!(hw.inner.fan_calls.load(Ordering::SeqCst) - before, 1);
        assert_eq!(claim(&hw).as_deref(), Some("override:100"));
    }

    /// The durable-curve pin (`SEFM`) is the fourth.
    #[test]
    fn claim_change_after_the_durable_pin_refreshes_the_claim() {
        let (mut daemon, hw, _journal) = busy_daemon(Some(100), 100, 50);
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        hw.inner.pin_ok.store(true, Ordering::SeqCst);
        hw.inner.pin_drops_claim.store(true, Ordering::SeqCst);
        let mut aml = BTreeMap::new();
        aml.insert("CEFM".to_owned(), "0x0".to_owned());
        aml.insert("EPLE".to_owned(), "0x0".to_owned());
        let telemetry = crate::Telemetry {
            status: crate::StatusView::new("auto:cool", BTreeMap::new()),
            power_watts: Some(25.0),
            skin1: Some(30),
            skin2: Some(30),
            skin_raw_c: Some(30.0),
            vr_c: Some(40),
            aml: Some(aml),
        };
        daemon.firmware_step(&telemetry, crate::BootTime(100));
        assert_eq!(
            claim(&hw).as_deref(),
            Some("auto:cool"),
            "the pin wrote SEFM"
        );

        let before = hw.inner.fan_calls.load(Ordering::SeqCst);
        let mut hot = hot_ctx(105);
        daemon.fan_step(&mut hot);
        assert_eq!(hw.inner.fan_calls.load(Ordering::SeqCst) - before, 1);
        assert_eq!(claim(&hw).as_deref(), Some("override:100"));
    }

    /// No churn: once the refresh has landed, a stable duty writes nothing for five ticks.
    #[test]
    fn claim_change_does_not_churn_after_the_refresh() {
        let (mut daemon, hw, _journal) = busy_daemon(Some(100), 100, 50);
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        hw.inner.clear_drops_claim.store(true, Ordering::SeqCst);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx); // exit -> flag

        let mut hot = hot_ctx(105);
        daemon.fan_step(&mut hot);
        let after_refresh = hw.inner.fan_calls.load(Ordering::SeqCst);
        for tick in 1..=5 {
            let mut hot = hot_ctx(105 + tick * 5);
            daemon.fan_step(&mut hot);
        }
        assert_eq!(
            hw.inner.fan_calls.load(Ordering::SeqCst),
            after_refresh,
            "a consumed refresh must not become a per-tick writer"
        );
    }

    /// A refused refresh is not silent: the warn is journalled, the flag is KEPT (nothing was
    /// proven) and `reconcile_claim` does not release while a write is being refused.
    #[test]
    fn claim_change_refresh_refused_is_warned_and_retried() {
        let (mut daemon, hw, journal) = busy_daemon(Some(100), 100, 50);
        hw.inner.fan_ok.store(false, Ordering::SeqCst);
        hw.inner.clear_drops_claim.store(true, Ordering::SeqCst);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);

        let mut hot = hot_ctx(105);
        daemon.fan_step(&mut hot);
        assert!(
            journal.has("was REFUSED"),
            "a refused fan write must be visible"
        );
        assert!(
            daemon.fan.claim_refresh_pending(),
            "nothing was proven, so the refresh stays owed"
        );
        assert!(
            !daemon.fan.reconcile_claim(true, "auto:cool", false),
            "while our own write is refused, the claim is OUR doing, not an external release"
        );
    }

    /// An external `auto:cool` (no request from us) must still be reconciled -- the flag must
    /// not weaken the ownership check.
    #[test]
    fn claim_change_external_claim_still_reconciles() {
        let (mut daemon, _hw, _journal) = busy_daemon(Some(100), 95, 50);
        assert!(daemon.fan.reconcile_claim(true, "auto:cool", false));
        assert_eq!(daemon.fan.duty(), 0);
    }

    /// TASKS r66 T73: an UNREADABLE AC state is not "on AC". With `intent=performance` and
    /// `vendor_perf=true` the old `unwrap_or(false)` could take the 0xFF path and skip the
    /// 10 W battery cap on nothing more than a failed sysfs read. Unknown must fail cool.
    #[test]
    fn battery_unknown_never_enters_vendor_perf_and_keeps_the_battery_cap() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            GovernorConfig {
                vendor_perf: true,
                pl_per_tier: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        // The sysfs read failed: three-state unknown.
        daemon.loop_state.battery_now = None;

        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert!(
            daemon.on_battery(),
            "unknown must read as battery on the control path"
        );
        assert_eq!(
            hw.inner.vendor_calls.load(Ordering::SeqCst),
            0,
            "0xFF must never be entered on an unknown power source"
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(
            daemon.policy.effective_tier(None),
            crate::Spp::PowerSaver,
            "no performance claim without a reading"
        );
        let limits = daemon.pl_limits().expect("pl_per_tier yields a cap");
        assert!(
            limits.pl1() <= crate::BATTERY_PL_CAP_W,
            "the 10 W battery cap still applies: {limits:?}"
        );

        // The same inputs on a READABLE AC state keep the old behaviour: the gate opens.
        daemon.loop_state.battery_now = Some(false);
        assert!(!daemon.on_battery());
        assert_eq!(
            daemon.policy.effective_tier(Some(false)),
            crate::Spp::Performance
        );
        assert!(crate::wants_vendor_perf(
            true,
            crate::Spp::Performance,
            daemon.on_battery()
        ));
    }

    /// Round 31 S5: the public paths moved to the crate root but stay reachable through
    /// `engine` (external callers and the controllers' old imports keep compiling).
    #[test]
    fn the_engine_still_exports_the_fatal_error_and_the_backoff() {
        let err: crate::engine::DaemonError =
            crate::engine::DaemonError::Protocol("shape".to_owned());
        assert_eq!(err.to_string(), "protocol check failed: shape");
        assert_eq!(crate::engine::RETRY_BACKOFF_S, 60);
    }

    /// TASKS r41 S3: the vote's duty follows the CONFIG, so a released/EC-owned fan at idle
    /// still reports `Some(0)` and the next positive duty is a visible re-acquire; with the
    /// continuous fan off the vote keeps the old skin-vs-die path (`None`).
    #[test]
    fn the_vote_sees_the_duty_whenever_the_continuous_fan_is_configured() {
        assert_eq!(fan_duty_for_vote(true, 0), Some(0.0));
        assert_eq!(fan_duty_for_vote(true, 50), Some(50.0));
        assert_eq!(fan_duty_for_vote(false, 0), None);
        assert_eq!(fan_duty_for_vote(false, 50), None);
    }

    /// TASKS r67 T84: the executor's reported PL regime seeds the controller.
    fn t84_daemon(
        pl: crate::PlStateView,
        clear_ok: bool,
    ) -> (
        Daemon<TestClock, TestTemps, TestHw, TestJournal, TestHost>,
        TestHw,
    ) {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(clear_ok, Ordering::SeqCst);
        *hw.inner.status_pl.lock().expect("status lock") = Some(pl);
        let daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            GovernorConfig {
                // TASKS r71 T97: owing a hand-back needs PL authority (the default config
                // has none). Production /etc/sv.conf is `pl_per_tier = true`.
                pl_per_tier: true,
                ..GovernorConfig::default()
            },
        );
        (daemon, hw)
    }

    /// Unknown PL at startup -> one hand-back owed, taken on the FIRST tick (not after a
    /// 60 s backoff), and a successful clear ends the episode.
    #[test]
    fn vendor_exit_pending_restart_unknown_owes_one_hand_back() {
        let (mut daemon, hw) = t84_daemon(
            crate::PlStateView {
                mode: None,
                known: false,
            },
            true,
        );
        assert!(
            daemon.pl.exit_pending(),
            "an executor that cannot name the EC state means the hand-back is owed"
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert!(!daemon.pl.exit_pending());
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
    }

    /// The same, with the first clear refused: still owed, not retried inside the bound,
    /// retried after it.
    #[test]
    fn vendor_exit_pending_restart_refused_is_retried_on_the_bound() {
        let (mut daemon, hw) = t84_daemon(
            crate::PlStateView {
                mode: None,
                known: false,
            },
            false,
        );
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert!(daemon.pl.exit_pending());
        // Inside the 60 s bound nothing is re-sent (5 s ticks).
        for at in [105, 115, 155] {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        // The retry lands once the bound has passed.
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        ctx.now = crate::BootTime(160);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 2);
        assert!(!daemon.pl.exit_pending());
    }

    /// A restart INSIDE a healthy vendor episode starts in `VendorPerf`: with the wants
    /// withdrawn it leaves by a real hand-back (one clear, no envelope write); with the want
    /// still there it writes NOTHING (a silent envelope assert would be a lie under SEPL(0)).
    #[test]
    fn vendor_exit_pending_restart_vendor_is_rebuilt_from_the_status() {
        let (mut daemon, hw) = t84_daemon(
            crate::PlStateView {
                mode: Some("vendor".to_owned()),
                known: true,
            },
            true,
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(!daemon.pl.exit_pending());
        // The governor is in control (`mode=sv`), intent is balanced and `vendor_perf` is
        // false: `want` is false -> leave.
        daemon.policy.mode = crate::ControlMode::Sv;
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            hw.inner.pl_calls.load(Ordering::SeqCst),
            0,
            "leaving vendor must not assert the envelope in the same tick"
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);

        // The same rebuild with the want still present: nothing is written at all.
        let (mut daemon, hw) = t84_daemon(
            crate::PlStateView {
                mode: Some("vendor".to_owned()),
                known: true,
            },
            true,
        );
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.loop_state.battery_now = Some(false);
        daemon.config.vendor_perf = true;
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
    }

    /// A known envelope at startup is the normal restart: no debt, no write.
    #[test]
    fn vendor_exit_pending_restart_known_envelope_stays_inert() {
        let (mut daemon, hw) = t84_daemon(
            crate::PlStateView {
                mode: Some("envelope".to_owned()),
                known: true,
            },
            true,
        );
        assert!(!daemon.pl.exit_pending());
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 0);
    }

    /// TASKS r71 T97: a config with NO PL authority must not clear on startup. It cannot have
    /// left 0xFF behind, and the clear would be the only PL write it ever makes -- pinning the
    /// machine to the eco table with nothing to lift it back.
    #[test]
    fn pl_less_config_unknown_on_start_is_left_alone() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        *hw.inner.status_pl.lock().expect("status lock") = Some(crate::PlStateView {
            mode: None,
            known: false,
        });
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            GovernorConfig {
                pl_per_tier: false,
                pl_watts: None,
                ..GovernorConfig::default()
            },
        );
        assert!(
            !daemon.pl.exit_pending(),
            "no PL authority -> no hand-back owed"
        );
        assert_eq!(daemon.pl_limits(), None);
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(
            hw.inner.clear_calls.load(Ordering::SeqCst),
            0,
            "a PL-less governor must not write 0xCA/0xCB at all"
        );
        assert_eq!(daemon.pl_limits(), None);
    }

    /// The same gate on the reconnect path.
    #[test]
    fn pl_less_config_unknown_on_reconnect_is_left_alone() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.telemetry_down.store(true, Ordering::SeqCst);
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            GovernorConfig {
                pl_per_tier: false,
                pl_watts: None,
                ..GovernorConfig::default()
            },
        );
        assert!(daemon.telemetry_step(crate::BootTime(100)).is_none());
        hw.inner.telemetry_down.store(false, Ordering::SeqCst);
        *hw.inner.telemetry.lock().expect("telemetry lock") = Some(crate::Telemetry {
            status: crate::StatusView::new("auto:cool", BTreeMap::new()).with_pl(None, false),
            power_watts: None,
            skin1: None,
            skin2: None,
            skin_raw_c: None,
            vr_c: None,
            aml: None,
        });
        assert!(daemon.telemetry_step(crate::BootTime(105)).is_some());
        assert!(!daemon.pl.exit_pending());
        let mut ctx = vendor_ctx(110);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
    }

    /// A FIXED `pl_watts` is PL authority: the hand-back is owed, and the clear is harmless
    /// because the fixed cap is re-asserted right after it.
    #[test]
    fn pl_less_config_fixed_watts_still_owes() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        *hw.inner.status_pl.lock().expect("status lock") = Some(crate::PlStateView {
            mode: None,
            known: false,
        });
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            GovernorConfig {
                pl_per_tier: false,
                pl_watts: Some(6),
                ..GovernorConfig::default()
            },
        );
        assert!(daemon.pl.exit_pending(), "a fixed cap is PL authority");
        assert_eq!(
            daemon.pl_limits(),
            Some(crate::PowerLimits::new(6, 6).expect("valid"))
        );
        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert!(!daemon.pl.exit_pending());
    }

    /// The reconnect half: after `daemon unreachable`, a status that cannot name the PL state
    /// owes one hand-back -- the executor may have just restarted with the EC still at 0xFF.
    #[test]
    fn vendor_exit_pending_restart_on_reconnect_owes_one_hand_back() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.telemetry_down.store(true, Ordering::SeqCst);
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            TestHost,
            GovernorConfig {
                // TASKS r71 T97: a hand-back needs PL authority (production: pl_per_tier).
                pl_per_tier: true,
                ..GovernorConfig::default()
            },
        );
        // Startup saw a status with no PL model: inert.
        assert!(!daemon.pl.exit_pending());
        assert!(daemon.telemetry_step(crate::BootTime(100)).is_none());
        assert!(!daemon.pl.exit_pending(), "unreachable owes nothing yet");

        // The executor answers again, but cannot name what the EC holds.
        hw.inner.telemetry_down.store(false, Ordering::SeqCst);
        *hw.inner.telemetry.lock().expect("telemetry lock") = Some(crate::Telemetry {
            status: crate::StatusView::new("auto:cool", BTreeMap::new()).with_pl(None, false),
            power_watts: None,
            skin1: None,
            skin2: None,
            skin_raw_c: None,
            vr_c: None,
            aml: None,
        });
        assert!(daemon.telemetry_step(crate::BootTime(105)).is_some());
        assert!(
            daemon.pl.exit_pending(),
            "a reconnect with an unknown PL state owes a hand-back"
        );
        let mut ctx = vendor_ctx(110);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert!(!daemon.pl.exit_pending());
    }

    /// A telemetry snapshot for the reconnect tests: fan claim, PL claim, EPLE (or no AML).
    fn reconnect_telemetry(
        pl: Option<(Option<&str>, bool)>,
        eple: Option<&str>,
        vr: Option<i32>,
    ) -> crate::Telemetry {
        reconnect_telemetry_claim("auto:cool", pl, eple, vr)
    }

    /// As [`reconnect_telemetry`], with an explicit FAN claim (`auto:cool`, `override:95`, …).
    fn reconnect_telemetry_claim(
        claim: &str,
        pl: Option<(Option<&str>, bool)>,
        eple: Option<&str>,
        vr: Option<i32>,
    ) -> crate::Telemetry {
        let mut telemetry = reconnect_telemetry_body(pl, eple, vr);
        telemetry.status.fan = claim.to_owned();
        telemetry
    }

    fn reconnect_telemetry_body(
        pl: Option<(Option<&str>, bool)>,
        eple: Option<&str>,
        vr: Option<i32>,
    ) -> crate::Telemetry {
        let mut status = crate::StatusView::new("auto:cool", BTreeMap::new());
        if let Some((mode, known)) = pl {
            status = status.with_pl(mode.map(str::to_owned), known);
        }
        let aml = eple.map(|value| {
            let mut aml = BTreeMap::new();
            aml.insert("EPLE".to_owned(), value.to_owned());
            aml
        });
        crate::Telemetry {
            status,
            power_watts: None,
            skin1: None,
            skin2: None,
            skin_raw_c: None,
            vr_c: vr,
            aml,
        }
    }

    /// Bring a daemon through one unreachable tick and one fresh one with `snapshot`.
    fn reconnect_with<Hs: Host>(
        daemon: &mut Daemon<TestClock, TestTemps, TestHw, RecordingJournal, Hs>,
        hw: &TestHw,
        snapshot: crate::Telemetry,
        at: u64,
    ) {
        hw.inner.telemetry_down.store(true, Ordering::SeqCst);
        assert!(
            daemon
                .telemetry_step(crate::BootTime(at.saturating_sub(1)))
                .is_none()
        );
        hw.inner.telemetry_down.store(false, Ordering::SeqCst);
        *hw.inner.telemetry.lock().expect("telemetry lock") = Some(snapshot);
        assert!(daemon.telemetry_step(crate::BootTime(at)).is_some());
    }

    /// TASKS r125 T217: `sv-hw` restarted (its `pl_mode` is gone) while the EC is still at
    /// `EPLE=0x0`. The reconnect must KEEP the vendor mode -- the old order looked at
    /// `known` first, owed a hand-back and dropped the 0xFF before `pl --reset` could run.
    #[test]
    fn a_reconnect_keeps_0xff_when_the_ec_says_eple_is_zero() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        // TASKS r128 T220: a TRUE warm fan is the executor's CLAIM, not our old duty.
        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry_claim("override:95", Some((None, false)), Some("0x0"), Some(40)),
            105,
        );

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(
            !daemon.pl.exit_pending(),
            "the EC never left; nothing is owed"
        );
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert!(journal.has("rebuilt from the EC after reconnect"));

        // The next decision tick keeps it (the EC still says 0x0).
        let mut ctx = ec_ctx(110, Some("0x0"), Some((None, false)));
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
    }

    /// The EC's truth beats a stale claim in both directions.
    #[test]
    fn a_reconnect_trusts_the_ec_over_the_executor_claim() {
        // `EPLE=0x0` + claim `none`: the EC wins -> vendor.
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry_claim(
                "override:95",
                Some((Some("none"), true)),
                Some("0x0"),
                Some(40),
            ),
            105,
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(!daemon.pl.exit_pending());

        // `EPLE=0x1` + claim `vendor`: the EC wins -> back to the envelope, no vendor loop.
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((Some("vendor"), true)), Some("0x1"), None),
            105,
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(journal.has("the EC is out of 0xFF after reconnect"));
    }

    /// `EPLE=0x1` (with an unhelpful claim): the EC has ALREADY left 0xFF, so no hand-back is
    /// owed -- the tier envelope simply governs again. A clear here would be an unnecessary EC
    /// write; the safe "owe an exit" case is the one where AML is unreadable (the existing
    /// `vendor_exit_pending_restart_on_reconnect_owes_one_hand_back`, `aml=None`).
    #[test]
    fn a_reconnect_with_eple_one_returns_to_the_envelope_without_a_clear() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x1"), None),
            105,
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(
            !daemon.pl.exit_pending(),
            "the EC is already out: nothing is owed"
        );
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            daemon.pl_limits(),
            crate::PowerLimits::new(17, 20).ok(),
            "the tier envelope is what governs now"
        );
        assert!(journal.has("the EC is out of 0xFF after reconnect"));
    }

    /// TASKS r126 T218: `Left` must end a STAGING episode too -- leaving it running would
    /// stage into 0xFF again and undo the external exit.
    #[test]
    fn a_left_reconnect_ends_staging_and_does_not_enter_0xff() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.pl.set_mode(crate::pl::PlMode::Staging);

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x1"), None),
            105,
        );

        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::TierEnvelope,
            "a staging episode must not survive a confirmed exit"
        );
        assert!(!daemon.pl.exit_pending());
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(daemon.pl_limits(), crate::PowerLimits::new(17, 20).ok());

        // The old staging episode does not advance into 0xFF on the next decision tick.
        let mut ctx = ec_ctx(110, Some("0x1"), Some((None, false)));
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert!(journal.has("the EC is out of 0xFF after reconnect"));
    }

    /// TASKS r126 T218: an owed hand-back is VOID when the EC has already left -- even in the
    /// envelope, where `set_mode` would be a no-op.
    #[test]
    fn a_left_reconnect_voids_an_owed_exit_in_the_envelope() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);
        daemon.pl.owe_exit();
        assert!(daemon.pl.exit_pending());

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x1"), None),
            105,
        );

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(!daemon.pl.exit_pending(), "the EC left; nothing is owed");
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(daemon.pl_limits(), crate::PowerLimits::new(17, 20).ok());
    }

    /// The same owed exit must be voided in `Staging` as well (the mode change clears it).
    #[test]
    fn a_left_reconnect_voids_an_owed_exit_in_staging() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.pl.set_mode(crate::pl::PlMode::Staging);
        daemon.pl.owe_exit();

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x1"), None),
            105,
        );

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(!daemon.pl.exit_pending());
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(daemon.pl_limits(), crate::PowerLimits::new(17, 20).ok());
    }

    /// TASKS r127 T219: a BUSY machine that comes back with the EC in 0xFF and a COLD fan
    /// must stage first (caps to 17/20, fan to 100) instead of inheriting 0xFF's full power
    /// on a stopped fan (measured 36-39 W, die 87-90 before the turbo guard).
    #[test]
    fn a_busy_reconnect_with_a_cold_fan_stages_before_0xff() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.fan.set_duty_for_test(0);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x0"), Some(40)),
            105,
        );

        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::Staging,
            "a cold fan under load must not get 0xFF directly"
        );
        assert_eq!(daemon.pl_limits(), crate::PowerLimits::new(17, 20).ok());
        assert!(journal.has("the fan is not in position"));

        // The power is capped by the first staging tick (eco then 17/20).
        let mut ctx = ec_ctx(110, Some("0x0"), Some((None, false)));
        ctx.telemetry.vr_c = Some(44);
        daemon.fan.set_duty_for_test(95);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1, "eco first");
        assert_eq!(
            hw.inner.pl_calls.load(Ordering::SeqCst),
            1,
            "then the tier cap"
        );

        // Five ticks with the fan in position and VR <= 48 -> the 0xFF policy is entered.
        for at in 111..116 {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 1);
    }

    /// Idle keeps 0xFF: no staging, no fan noise.
    #[test]
    fn an_idle_reconnect_keeps_0xff_without_spinning_the_fan() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            BusyHost(Some(10)),
            GovernorConfig {
                vendor_perf: true,
                pl_per_tier: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        daemon.fan.set_duty_for_test(0);

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x0"), Some(40)),
            105,
        );

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(!journal.has("staging first"), "idle must not stage");
        assert!(journal.has("idle: no fan needed"));
        assert_eq!(hw.inner.fan_calls.load(Ordering::SeqCst), 0);
    }

    /// A fan already in position keeps 0xFF immediately (no repeated staging).
    #[test]
    fn a_reconnect_with_the_fan_in_position_keeps_0xff() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.fan.set_duty_for_test(95);

        // TASKS r128 T220: the warm fan must come from the CLAIM; a stale duty is not enough.
        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry_claim("override:95", Some((None, false)), Some("0x0"), Some(45)),
            105,
        );

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(journal.has("fan in position"));
        assert!(!journal.has("staging first"));
    }

    /// TASKS r128 T220: the governor's OLD duty (90 %) with a lost claim (`auto`) must NOT
    /// count as a warm fan -- that was the 38 W spike: the claim dropped to `auto`, the first
    /// fan step released `_FSL`, and 0xFF ran on a stopped fan.
    #[test]
    fn an_old_duty_does_not_count_as_a_warm_fan() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.fan.set_duty_for_test(95);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x0"), Some(40)),
            105,
        );

        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::Staging,
            "an `auto` claim is not a warm fan, whatever our old duty says"
        );
        let mut ctx = ec_ctx(110, Some("0x0"), Some((None, false)));
        ctx.telemetry.vr_c = Some(44);
        daemon.vendor_step(&mut ctx);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            hw.inner.vendor_calls.load(Ordering::SeqCst),
            0,
            "0xFF is not re-entered on the first staging tick"
        );
    }

    /// Hot VR (55) with a saturated fan cannot satisfy the staging gate: the episode times
    /// out at 90 s, blocks staging for 5 minutes and NEVER enters 0xFF (r38/r39's VR <= 48
    /// line is not relaxed for speed).
    #[test]
    fn a_hot_reconnect_stages_then_times_out_without_entering_0xff() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.fan.set_duty_for_test(100);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x0"), Some(55)),
            105,
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);

        // VR stays at 55: `note_staging` never counts.
        let mut ctx = ec_ctx(196, Some("0x0"), Some((None, false)));
        ctx.telemetry.vr_c = Some(55);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(daemon.pl.staging_blocked(crate::BootTime(197)));
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
        assert_eq!(daemon.pl_limits(), crate::PowerLimits::new(17, 20).ok());
        assert!(journal.has("staging timed out"));
    }

    /// No CPU delta yet (the first tick after a restart): do NOT guess "idle" -- wait one
    /// tick. The mode is left as it was and the gate stays pending.
    #[test]
    fn a_reconnect_without_a_cpu_sample_waits_one_tick() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            BusyHost(None),
            GovernorConfig {
                vendor_perf: true,
                pl_per_tier: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x0"), Some(40)),
            105,
        );

        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::TierEnvelope,
            "an unknown CPU sample must not be treated as idle"
        );
        assert!(
            !journal.has("owing one hand-back"),
            "an Inside EC owes nothing"
        );
        assert!(
            daemon.loop_state.vendor_gate_due,
            "the gate retries on the next tick"
        );
    }

    /// A surviving `override:100` claim means the fan is already leaning: adopt it instead of
    /// releasing `_FSL` on the first tick (that release starts the cold-fan spike).
    #[test]
    fn a_reconnect_adopts_a_warm_fan_claim_instead_of_releasing_it() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.fan.set_duty_for_test(0);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);

        let mut snapshot = reconnect_telemetry(Some((Some("vendor"), true)), Some("0x0"), Some(44));
        snapshot.status.fan = "override:100".to_owned();
        reconnect_with(&mut daemon, &hw, snapshot, 105);

        assert_eq!(daemon.fan.duty(), 100, "the claim is adopted");
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(!journal.has("staging first"));
        assert!(journal.has("fan in position"));
    }

    /// TASKS r128 T221: a busy reconnect with a COLD fan inside a staging block keeps the
    /// tier envelope -- opening 0xFF would be the same cold-fan spike the block exists to avoid.
    #[test]
    fn a_cold_busy_reconnect_during_the_staging_block_keeps_the_envelope() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);
        // A recent staging timeout: blocked until 100 + 300 s.
        daemon.pl.note_staging_timeout(crate::BootTime(100));
        assert!(daemon.pl.staging_blocked(crate::BootTime(200)));

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x0"), Some(40)),
            200,
        );

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(daemon.pl_limits(), crate::PowerLimits::new(17, 20).ok());
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
        assert!(journal.has("keeping the tier envelope"));
    }

    /// A warm claim during the block still keeps 0xFF (the fan is already in position).
    #[test]
    fn a_warm_claim_during_the_staging_block_keeps_0xff() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.pl.note_staging_timeout(crate::BootTime(100));

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry_claim("override:95", Some((None, false)), Some("0x0"), Some(40)),
            200,
        );

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(journal.has("fan in position"));
    }

    /// Idle during the block also keeps 0xFF (no fan noise either way).
    #[test]
    fn an_idle_reconnect_during_the_staging_block_keeps_0xff() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            BusyHost(Some(10)),
            GovernorConfig {
                vendor_perf: true,
                pl_per_tier: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);
        daemon.pl.note_staging_timeout(crate::BootTime(100));

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x0"), Some(40)),
            200,
        );

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(journal.has("idle: no fan needed"));
    }

    /// A warm claim with a HOT VR still stages (VR <= 48 is not relaxed) and times out at 90 s.
    #[test]
    fn a_warm_claim_with_hot_vr_still_stages_then_times_out() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry_claim("override:95", Some((None, false)), Some("0x0"), Some(55)),
            105,
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);

        let mut ctx = ec_ctx(196, Some("0x0"), Some((None, false)));
        ctx.telemetry.vr_c = Some(55);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(daemon.pl.staging_blocked(crate::BootTime(197)));
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
        assert_eq!(daemon.pl_limits(), crate::PowerLimits::new(17, 20).ok());
    }

    /// A one-tick busy blip starts staging, but staging is not wedged: with the fan never in
    /// position it still times out on its own gate (90 s) instead of sitting there forever.
    #[test]
    fn a_busy_blip_does_not_wedge_staging() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.pl.set_mode(crate::pl::PlMode::TierEnvelope);
        daemon.fan.set_duty_for_test(0);

        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry(Some((None, false)), Some("0x0"), Some(40)),
            105,
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);

        // The load is gone and the fan never gets there (VR stays hot).
        let mut ctx = ec_ctx(196, Some("0x0"), Some((None, false)));
        ctx.telemetry.vr_c = Some(55);
        daemon.fan.set_duty_for_test(20);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(daemon.pl.staging_blocked(crate::BootTime(197)));
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
    }

    /// The STARTUP rebuild (executor status said `vendor`) gets the same gate.
    #[test]
    fn a_busy_startup_inside_0xff_stages_on_the_first_snapshot() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner
            .status_pl
            .lock()
            .expect("pl lock")
            .replace(crate::PlStateView {
                mode: Some("vendor".to_owned()),
                known: true,
            });
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig {
                vendor_perf: true,
                pl_per_tier: true,
                ..GovernorConfig::default()
            },
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);

        // First snapshot: busy host, cold fan -> staging (power capped, fan 100).
        *hw.inner.telemetry.lock().expect("telemetry lock") = Some(reconnect_telemetry(
            Some((Some("vendor"), true)),
            Some("0x0"),
            Some(40),
        ));
        assert!(daemon.telemetry_step(crate::BootTime(105)).is_some());
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);
        assert!(journal.has("at startup"));
    }

    /// Without PL authority the governor must still not pretend the EC left 0xFF.
    #[test]
    fn a_reconnect_keeps_0xff_even_without_pl_authority() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            // This config manages no PL at all (no pl_per_tier, no pl_watts).
            GovernorConfig {
                vendor_perf: true,
                ..GovernorConfig::default()
            },
        );
        reconnect_with(
            &mut daemon,
            &hw,
            reconnect_telemetry_claim("override:95", Some((None, false)), Some("0x0"), Some(40)),
            105,
        );
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(!daemon.pl.exit_pending());
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_banner_only_names_retired_keys_that_were_read() {
        assert_eq!(retired_suffix(&[]), "");
        assert!(
            !retired_suffix(&["[governor] interval must be > 0".to_owned()]).contains("retired")
        );

        let warnings = vec![
            "[governor] high is retired and has no effect (…)".to_owned(),
            "[governor] reset_band is retired and has no effect (…)".to_owned(),
        ];
        let suffix = retired_suffix(&warnings);
        assert!(suffix.contains("high"));
        assert!(suffix.contains("reset_band"));
        assert!(suffix.ends_with(") retired"));
    }

    /// TASKS r114 T171: `--once` must not pay the interval sleep after its single tick.
    /// `--max-ticks` keeps the old shape, because the `sv-sim` traces depend on that final
    /// sleep (the sample it produces).
    #[test]
    fn once_exits_without_the_last_sleep_but_max_ticks_keeps_it() {
        #[derive(Clone, Default)]
        struct CountingClock(Arc<AtomicUsize>);
        impl Clock for CountingClock {
            fn boot_time(&self) -> crate::BootTime {
                crate::BootTime(100)
            }
            fn sleep(&self, _d: Duration) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let once = CountingClock::default();
        let config = GovernorConfig {
            once: true,
            dry_run: true,
            ..GovernorConfig::default()
        };
        Daemon::new(
            once.clone(),
            TestTemps,
            TestHw::default(),
            TestJournal,
            TestHost,
            config,
        )
        .run()
        .expect("one tick");
        assert_eq!(
            once.0.load(Ordering::SeqCst),
            0,
            "--once slept after its only tick"
        );

        let capped = CountingClock::default();
        let config = GovernorConfig {
            max_ticks: Some(1),
            dry_run: true,
            ..GovernorConfig::default()
        };
        Daemon::new(
            capped.clone(),
            TestTemps,
            TestHw::default(),
            TestJournal,
            TestHost,
            config,
        )
        .run()
        .expect("one tick");
        assert_eq!(
            capped.0.load(Ordering::SeqCst),
            1,
            "--max-ticks must keep its final sleep (sv-sim traces)"
        );
    }

    /// TASKS r118 T204: the start banner must not print the battery fail-safe as if AC had
    /// been read. Before the first tick the AC state is `None`, so the line says "pending";
    /// once a tick has read AC, it prints the real envelope.
    #[test]
    fn the_start_banner_does_not_invent_a_battery_cap() {
        let journal = RecordingJournal::default();
        let config = GovernorConfig {
            pl_per_tier: true,
            max_ticks: Some(1),
            ..GovernorConfig::default()
        };
        Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            journal.clone(),
            TestHost,
            config,
        )
        .run()
        .expect("one tick");
        let lines = journal.0.lock().expect("journal lock");
        let banner = lines
            .iter()
            .find(|line| line.starts_with("start:"))
            .expect("a start banner");
        assert!(
            banner.contains("pl=? (AC read pending)"),
            "the banner must not claim a cap before AC is read: {banner}"
        );
    }

    /// A vendor-mode daemon on AC with the performance tier (TASKS r121 T210).
    fn vendor_perf_daemon(
        hw: &TestHw,
        journal: &RecordingJournal,
    ) -> Daemon<TestClock, TestTemps, TestHw, RecordingJournal, TestHost> {
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig {
                vendor_perf: true,
                fan_continuous: true,
                // Production runs the per-tier envelope; without it the PL cap is `None` and
                // the re-assert assertion would test nothing.
                pl_per_tier: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);
        daemon
    }

    /// A vendor tick context with the EC's `EPLE` and/or the executor's PL claim.
    fn ec_ctx(now: u64, eple: Option<&str>, claim: Option<(Option<&str>, bool)>) -> TickContext {
        let mut ctx = vendor_ctx(now);
        if let Some(value) = eple {
            let mut aml = BTreeMap::new();
            aml.insert("EPLE".to_owned(), value.to_owned());
            ctx.telemetry.aml = Some(aml);
        }
        if let Some((mode, known)) = claim {
            ctx.telemetry.status = ctx
                .telemetry
                .status
                .clone()
                .with_pl(mode.map(str::to_owned), known);
        }
        ctx
    }

    /// TASKS r121 T210: an EXTERNAL PL change took the EC out of 0xFF (`EPLE=0x1`) while the
    /// governor still believed `VendorPerf`. It must leave vendor WITHOUT any EC write, and the
    /// tier envelope must be re-asserted (performance 17/20) in the same tick.
    #[test]
    fn an_external_pl_change_leaves_vendor_without_an_ec_write() {
        let hw = TestHw::default();
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        let mut ctx = ec_ctx(100, Some("0x1"), Some((Some("vendor"), true)));

        daemon.vendor_step(&mut ctx);

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(
            hw.inner.clear_calls.load(Ordering::SeqCst),
            0,
            "the check must only change the internal mode, never clear the EC"
        );
        assert!(journal.has("the EC left 0xFF (EPLE); re-asserting the tier envelope"));

        // Step 14 of the same tick re-asserts the tier cap: performance is 17/20.
        daemon.reassert_step(&ctx);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            daemon.pl_limits(),
            crate::PowerLimits::new(17, 20).ok(),
            "the performance envelope must come back"
        );
        assert!(journal.has("pl=17/20W"));
    }

    /// `EPLE=0x0` is the EC saying "still in 0xFF": stay, and never write a PL cap.
    #[test]
    fn an_ec_inside_0xff_keeps_the_vendor_mode() {
        let hw = TestHw::default();
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        let mut ctx = ec_ctx(100, Some("0x0"), Some((Some("vendor"), true)));

        daemon.vendor_step(&mut ctx);
        daemon.reassert_step(&ctx);

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            hw.inner.pl_calls.load(Ordering::SeqCst),
            0,
            "0xFF means no cap to write"
        );
        assert_eq!(daemon.pl_limits(), None);
    }

    /// Without `EPLE` the executor's claim decides; an UNKNOWN claim (no PL view, or
    /// `known=false`, or no mode) must leave the mode alone.
    #[test]
    fn a_missing_eple_falls_back_to_the_executor_claim_and_unknown_does_nothing() {
        // claim vendor/known -> stay
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.vendor_step(&mut ec_ctx(100, None, Some((Some("vendor"), true))));
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);

        // claim none/known -> leave
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.vendor_step(&mut ec_ctx(100, None, Some((Some("none"), true))));
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert!(journal.has("the EC left 0xFF (claim)"));

        // no PL view -> stay
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.vendor_step(&mut ec_ctx(100, None, None));
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);

        // known=false -> stay
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        daemon.vendor_step(&mut ec_ctx(100, None, Some((Some("none"), false))));
        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::VendorPerf,
            "an unconfirmed claim must never fake an exit"
        );
    }

    /// `EPLE=0x0` but the claim says `none` (executor restart / stale claim): the EC wins, the
    /// mode stays, and the mismatch is journalled ONCE.
    #[test]
    fn the_ec_beats_a_stale_claim_and_says_so_once() {
        let hw = TestHw::default();
        let journal = RecordingJournal::default();
        let mut daemon = vendor_perf_daemon(&hw, &journal);
        for at in 100..105 {
            daemon.vendor_step(&mut ec_ctx(at, Some("0x0"), Some((Some("none"), true))));
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert_eq!(
            journal.count("the executor claim says the PL is not in 0xFF but"),
            1,
            "the mismatch is an edge, not a per-tick line"
        );
    }

    /// `want == false` (battery/system) still takes the normal exit, marker and all -- the new
    /// check must not short-circuit the fan/PL release.
    #[test]
    fn a_manual_fan_with_want_false_still_takes_the_normal_exit() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        let host = ManualHost::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host.clone(),
            GovernorConfig {
                vendor_perf: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(true); // battery: want == false
        daemon.refresh_manual(100);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);

        daemon.vendor_step(&mut ec_ctx(100, Some("0x1"), Some((Some("vendor"), true))));

        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(
            host.0.load(Ordering::SeqCst),
            1,
            "the normal exit clears it"
        );
    }

    /// TASKS r120 T209: a manual fan set AFTER the machine entered 0xFF must leave 0xFF (or
    /// the package stays uncapped at 27-33 W) and must keep the human's duty.
    #[test]
    fn a_manual_fan_leaves_vendor_perf_and_keeps_its_duty() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        let host = ManualHost::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host.clone(),
            GovernorConfig {
                vendor_perf: true,
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        // The marker (speed=60) is what the exit re-takes.
        daemon.refresh_manual(100);
        assert!(daemon.policy.manual_active);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);

        // The EC is in 0xFF (EPLE=0x0) and the human set 60 %: the r120 path must own this.
        let mut ctx = ec_ctx(100, Some("0x0"), Some((Some("vendor"), true)));
        daemon.vendor_step(&mut ctx);

        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::TierEnvelope,
            "the tier envelope must be back in charge of the PL cap"
        );
        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *hw.inner.fan_pct.lock().expect("fan pct lock"),
            Some(60),
            "the manual duty must be re-taken after the exit"
        );
        assert_eq!(
            host.0.load(Ordering::SeqCst),
            0,
            "a kept manual fan must not lose its marker"
        );
        assert!(daemon.policy.manual_active);
        assert!(journal.has("left the firmware 0xFF to keep the tier cap"));
        assert!(
            !journal.has("manual fan released by the governor"),
            "the fan was kept, so nothing was released"
        );
    }

    /// TASKS r120 T209: a REFUSED exit must not claim to have left 0xFF, must not re-take the
    /// fan (that would fake ownership) and must keep the marker for the retry.
    #[test]
    fn a_refused_manual_vendor_exit_stays_in_0xff_and_keeps_the_marker() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(false, Ordering::SeqCst);
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        let host = ManualHost::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host.clone(),
            GovernorConfig {
                vendor_perf: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        daemon.refresh_manual(100);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);

        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        assert!(daemon.pl.exit_pending(), "the exit is still owed");
        assert_eq!(*hw.inner.fan_pct.lock().expect("fan pct lock"), None);
        assert_eq!(host.0.load(Ordering::SeqCst), 0);
        assert!(journal.has("exit pending"));
    }

    /// TASKS r120 T209: if the exit lands but the re-take is refused, the fan is NOT the
    /// human's any more -- drop the marker and say so (the display has "unconfirmed").
    #[test]
    fn a_refused_manual_retake_drops_the_marker() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.fan_ok.store(false, Ordering::SeqCst);
        let host = ManualHost::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host.clone(),
            GovernorConfig {
                vendor_perf: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        daemon.refresh_manual(100);
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);

        let mut ctx = vendor_ctx(100);
        daemon.vendor_step(&mut ctx);

        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::TierEnvelope);
        assert_eq!(host.0.load(Ordering::SeqCst), 1, "the marker must go");
        assert!(!daemon.policy.manual_active);
        assert!(journal.has(
            "manual fan released by the governor: vendor perf exit: the manual re-take was refused"
        ));
    }

    /// TASKS r118 T205: the whole vendor 0xFF episode as a SEQUENCE: stage caps (eco clear,
    /// tier cap), the clear that lets 0xFF land, the entry itself, then the trip's eco clear.
    /// `sv-sim` does not model vendor 0xFF, so this unit test and the machine's journal are
    /// its only coverage.
    #[test]
    fn the_vendor_episode_writes_in_the_documented_order() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            RecordingJournal::default(),
            TestHost,
            GovernorConfig {
                vendor_perf: true,
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        daemon.loop_state.busy_pct = Some(100);

        let mut ctx = vendor_ctx(100);
        ctx.telemetry.power_watts = Some(20.0);
        daemon.fan.set_duty_for_test(95);
        for at in 100..108 {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);

        // TASKS r121 T210: the tick AFTER a normal entry must not be kicked out. The EC says
        // `EPLE=0x0` and the executor says `vendor`, which is exactly what the real entry
        // produces; a false exit here would drop a working 0xFF.
        let mut steady = ec_ctx(110, Some("0x0"), Some((Some("vendor"), true)));
        daemon.vendor_step(&mut steady);
        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::VendorPerf,
            "a healthy 0xFF must survive the reconciliation"
        );

        // The VR hard line trips the episode: one eco clear + release.
        ctx.now = crate::BootTime(200);
        ctx.telemetry.vr_c = Some(60);
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);

        let order = hw.inner.order.lock().expect("order lock").clone();
        assert_eq!(
            order,
            vec![
                "clear_power_limits", // staging: eco first (the reliable cut under 0xFF)
                "set_power_limits",   // staging: the tier cap the envelope starts from
                "clear_power_limits", // the clear that lets 0xFF take effect
                "enter_vendor_perf",  // SEFM/SEPL + curve
                "clear_power_limits", // the trip: SEPL(1) eco + `_FSL` release
            ],
            "vendor entry/trip order changed"
        );
    }

    /// The AML map a fake executor reports right now (both keys, so the observation is
    /// complete -- a partial pair is "unknown", never a drift).
    fn aml_telemetry(hw: &TestHw, now: u64) -> crate::Telemetry {
        let mut telemetry = vendor_ctx(now).telemetry;
        telemetry.aml = Some(aml_of(hw));
        telemetry.power_watts = Some(20.0);
        telemetry
    }

    /// TASKS r138 S3: a full 0xFF entry + exit is OUR OWN writing. The firmware re-derives
    /// `(CEFM, EPLE)` on every `SEFM`/`SEPL`, so the next read differs every time -- it must
    /// not be journalled as "an external writer moved the policy" and must not re-pin.
    #[test]
    fn our_own_vendor_episode_is_not_reported_as_firmware_drift() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        hw.inner.pin_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig {
                vendor_perf: true,
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.loop_state.battery_now = Some(false);
        daemon.loop_state.busy_pct = Some(100);

        // First known pair: the pin, not a drift.
        let mut telemetry = aml_telemetry(&hw, 100);
        daemon.firmware_step(&telemetry, crate::BootTime(100));
        assert_eq!(hw.inner.pin_calls.load(Ordering::SeqCst), 1);

        // Stage and enter 0xFF: clear -> (0x0, 0x1), enter -> (0x0, 0x0).
        let mut ctx = vendor_ctx(100);
        ctx.telemetry.power_watts = Some(20.0);
        daemon.fan.set_duty_for_test(95);
        for at in 100..108 {
            ctx.now = crate::BootTime(at);
            ctx.telemetry.aml = Some(aml_of(&hw));
            daemon.vendor_step(&mut ctx);
        }
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::VendorPerf);
        telemetry.aml = Some(aml_of(&hw));
        daemon.firmware_step(&telemetry, crate::BootTime(110));

        // The VR hard line trips it: clear -> (0x0, 0x1) again.
        ctx.now = crate::BootTime(200);
        ctx.telemetry.vr_c = Some(60);
        ctx.telemetry.aml = Some(aml_of(&hw));
        daemon.vendor_step(&mut ctx);
        assert_eq!(daemon.pl.mode(), crate::pl::PlMode::Staging);
        telemetry.aml = Some(aml_of(&hw));
        daemon.firmware_step(&telemetry, crate::BootTime(205));

        assert_eq!(
            journal.count("firmware policy moved"),
            0,
            "our own SEFM/SEPL writes are not a third-party drift"
        );
        assert_eq!(
            hw.inner.pin_calls.load(Ordering::SeqCst),
            1,
            "only the first known tick pins; our own writes must not"
        );
    }

    /// TASKS r141 S1: when the EC is in 0xFF but the governor is in the tier envelope, the
    /// PL heartbeat's `set-power-limits` makes the executor leave 0xFF (SEFM/SEPL + curve
    /// re-derive). That changes the claim to `auto:<curve>`; without telling the fan
    /// controller, the next `reconcile_claim` drops the duty we are holding.
    #[test]
    fn a_reassert_that_leaves_zero_ff_keeps_the_fan() {
        let (mut daemon, hw, journal) = busy_daemon(Some(100), 50, 50);
        hw.inner.set_leaves_vendor.store(true, Ordering::SeqCst);
        hw.inner.set_drops_claim.store(true, Ordering::SeqCst);
        let mut ctx = vendor_ctx(100);
        ctx.telemetry.aml = Some(BTreeMap::from([
            ("CEFM".to_owned(), "0x0".to_owned()),
            ("EPLE".to_owned(), "0x0".to_owned()),
        ]));
        ctx.telemetry.status = ctx
            .telemetry
            .status
            .clone()
            .with_pl(Some("vendor".to_owned()), true);

        daemon.reassert_step(&ctx);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 1);
        assert!(
            journal.has("had to leave 0xFF"),
            "the leave must be journalled: {:?}",
            journal.0
        );

        // The executor's claim is now `auto:<curve>`; observing it must not drop our duty.
        let telemetry = crate::Telemetry {
            status: daemon.hw.status().expect("status"),
            ..ctx.telemetry
        };
        daemon.observe_step(60, crate::BootTime(101), telemetry);
        assert!(
            daemon.fan.duty() > 0,
            "the fan was dropped by the executor's own curve re-derive"
        );
    }

    /// TASKS r141 S3: at a load edge the fan step turns the duty on, and the source record is
    /// published AFTER it with that duty. Publishing before the write (the old order) recorded
    /// `released` while the claim already said `override:<n>` -- the UI then called our own
    /// acquisition "manual".
    #[test]
    fn the_source_is_published_after_the_fan_write_with_the_new_duty() {
        let hw = TestHw::default();
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        let host = SourceHost::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            RecordingJournal::default(),
            host.clone(),
            GovernorConfig {
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        daemon.fan.set_duty_for_test(0);
        let mut ctx = vendor_ctx(100);
        ctx.skin_for_fan = Some(46.0);
        ctx.skin_control = Some(46);
        ctx.trusted = true;

        daemon.fan_step(&mut ctx);
        let duty = daemon.fan.duty();
        assert!(duty > 0, "the hot skin must ask for a duty");
        daemon.publish_step(&ctx);

        let writes = host.0.lock().expect("source lock").clone();
        assert_eq!(
            writes.last(),
            Some(&("continuous".to_owned(), duty)),
            "the record must name the duty the fan step just landed: {writes:?}"
        );
    }

    /// TASKS r158 S1: the RELEASE tick is the mirror image of the acquisition above. The PI
    /// walks the duty to 0, the write lands, and the claim observed at the tick start still
    /// says `override:5`. The record must say `released` (our own `_FSL` release), never
    /// `manual` -- which is what the "no write this tick" fallback produced because it mixed a
    /// pre-write claim with a post-write `release_pending=false`.
    ///
    /// Counter-test: restore the `duty > 0` guard in `publish_step` and this fails with
    /// `manual`, the shape measured on the machine at 18:23:59 and 18:55:08.
    #[test]
    fn the_release_tick_publishes_released_not_manual() {
        let hw = TestHw::default();
        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        let host = SourceHost::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            RecordingJournal::default(),
            host.clone(),
            GovernorConfig {
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        // The state we enter the tick with: 5 % held, no manual marker, executor says
        // `override:5` (the pre-write observation the old fallback classified).
        daemon.fan.set_duty_for_test(5);
        daemon.observed_claim = "override:5".to_owned();
        let mut ctx = vendor_ctx(100);
        // A cold, idle machine: the PI wants 0 and the pending release is written.
        ctx.skin_for_fan = Some(20.0);
        ctx.telemetry.power_watts = Some(3.0);

        daemon.fan_step(&mut ctx);
        assert_eq!(daemon.fan.duty(), 0, "the release must land this tick");
        daemon.publish_step(&ctx);

        let writes = host.0.lock().expect("source lock").clone();
        assert_eq!(
            writes.last(),
            Some(&("released".to_owned(), 0)),
            "our own _FSL release is not a manual takeover: {writes:?}"
        );
    }

    /// TASKS r143 S1: the lever check asks the root applier only on a mismatch, once per
    /// episode, and re-asks on the 60 s bound while the mismatch holds -- never per tick.
    #[test]
    fn the_lever_check_asks_epp_once_per_mismatch() {
        let host = LeverHost {
            no_turbo: Some(1),
            epp: Some("balance_performance".to_owned()),
            ..LeverHost::default()
        };
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            journal.clone(),
            host.clone(),
            GovernorConfig::default(),
        );
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        daemon.loop_state.battery_now = Some(false);
        daemon.guard_allow = true;

        daemon.lever_step(crate::BootTime(100));
        assert_eq!(host.dirty.lock().expect("dirty").len(), 1);
        assert_eq!(journal.count("differs from the desired lever"), 1);
        assert_eq!(host.levers.lock().expect("levers").len(), 1);

        daemon.lever_step(crate::BootTime(105));
        assert_eq!(
            host.dirty.lock().expect("dirty").len(),
            1,
            "no per-tick storm"
        );
        assert_eq!(journal.count("differs from the desired lever"), 1);

        daemon.lever_step(crate::BootTime(160));
        assert_eq!(host.dirty.lock().expect("dirty").len(), 2, "60 s retry");
    }

    /// TASKS r144 S1 / r150 S1: the auto tier IGNORES the manual turbo file. The old test
    /// used `turbo=on`, which now gives 0 anyway; a manual `off` is the discriminating input
    /// (raw `off` would be 1, the Auto policy on balanced/AC is 0). It would catch a
    /// `lever_step` that bypasses the effective tier and reads the raw file.
    #[test]
    fn the_auto_tier_ignores_a_manual_turbo_off_on_balanced() {
        let host = LeverHost {
            turbo: crate::PolicyRead::Value("off".to_owned()),
            no_turbo: Some(1),
            epp: Some("balance_performance".to_owned()),
            ..LeverHost::default()
        };
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            journal.clone(),
            host.clone(),
            GovernorConfig::default(),
        );
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.policy.intent = crate::Intent::Auto;
        daemon.loop_state.battery_now = Some(false);
        daemon.guard_allow = true;

        daemon.lever_step(crate::BootTime(100));
        assert_eq!(
            host.levers.lock().expect("levers").clone(),
            vec![("sv".to_owned(), 0, "balance_performance".to_owned())],
            "an auto-tier balanced machine on AC opens turbo, ignoring the manual `off`"
        );
        assert_eq!(host.dirty.lock().expect("dirty").len(), 1);
    }

    /// TASKS r146 S3.2: the WIRING test -- the matrix drives `lever_step` itself (a real
    /// Daemon + LeverHost) and compares the bytes it WROTE with the policy the snapshot
    /// computes. The old matrix compared `lever()` with the pure function it calls, which
    /// could not catch a swapped `intent`/`mode_source` in `lever_step`.
    #[test]
    fn the_lever_step_writes_the_policy_matrix_values() {
        use crate::ControlMode;
        use crate::{Intent, PolicySource, Spp};
        // (control, mode_source, intent, battery, turbo file, guard_deny)
        let cases = [
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Auto,
                Some(false),
                "on",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Auto,
                Some(false),
                "off",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Auto,
                Some(true),
                "auto",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Manual(Spp::PowerSaver),
                Some(false),
                "auto",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                Some(false),
                "on",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                Some(false),
                "auto",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                Some(true),
                "auto",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Manual(Spp::Performance),
                None,
                "auto",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Auto,
                Some(false),
                "auto",
                true,
            ),
            (
                ControlMode::Sv,
                PolicySource::Invalid,
                Intent::Auto,
                Some(false),
                "on",
                false,
            ),
            (
                ControlMode::Sv,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                Some(false),
                "of",
                false,
            ),
            (
                ControlMode::System,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                Some(false),
                "auto",
                false,
            ),
            (
                ControlMode::System,
                PolicySource::File,
                Intent::Manual(Spp::Balanced),
                Some(true),
                "auto",
                false,
            ),
        ];
        for (mode, mode_source, intent, battery, turbo, guard_deny) in cases {
            let host = LeverHost {
                turbo: crate::PolicyRead::Value(turbo.to_owned()),
                no_turbo: Some(0),
                epp: Some("power".to_owned()),
                ..LeverHost::default()
            };
            let mut daemon = Daemon::new(
                TestClock,
                TestTemps,
                TestHw::default(),
                RecordingJournal::default(),
                host.clone(),
                GovernorConfig::default(),
            );
            daemon.policy.mode = mode;
            daemon.policy.mode_source = mode_source;
            daemon.policy.intent = intent;
            daemon.loop_state.battery_now = battery;
            if guard_deny {
                // A hot skin makes the real guard state machine deny (never a test-only setter).
                let outcome = daemon.guard.step(crate::TurboGuardInput {
                    now: 0,
                    on_battery: battery,
                    sv_manual_tier: false,
                    mode_source,
                    skin1: Some(50),
                    skin2: Some(50),
                    vr: Some(50),
                    die: Some(70),
                    executor_ok: true,
                    no_ec_writer: false,
                });
                assert!(!outcome.allow, "the hot input must deny");
            }

            // What the step SHOULD write, from the same inputs the step sees.
            let on_ac = battery != Some(true);
            let tier = daemon.policy.effective_tier(battery);
            let read = crate::classify_turbo(crate::PolicyRead::Value(turbo.to_owned()));
            let (mut expected_no_turbo, expected_epp) = crate::policy::desired_lever(
                mode,
                mode_source,
                intent,
                tier,
                on_ac,
                read.value,
                read.source,
            );
            if expected_no_turbo == 0 && guard_deny {
                expected_no_turbo = 1;
            }

            // The real loop sets this from the guard outcome immediately before the lever
            // step; the matrix drives the step directly, so mirror that wiring.
            daemon.guard_allow = !guard_deny;
            daemon.lever_step(crate::BootTime(100));
            let wrote = host.levers.lock().expect("levers").clone();
            assert_eq!(
                wrote.last(),
                Some(&(
                    mode.name().to_owned(),
                    expected_no_turbo,
                    expected_epp.to_owned()
                )),
                "{mode:?} {intent:?} battery={battery:?} turbo={turbo} guard_deny={guard_deny}"
            );
        }
    }

    /// TASKS r143 S1: a consistent machine writes no dirty file, and the lever file is
    /// republished only when the desired triple changes.
    #[test]
    fn a_consistent_lever_writes_no_dirty_request() {
        let host = LeverHost {
            no_turbo: Some(0),
            epp: Some("balance_performance".to_owned()),
            ..LeverHost::default()
        };
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            RecordingJournal::default(),
            host.clone(),
            GovernorConfig::default(),
        );
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        daemon.loop_state.battery_now = Some(false);
        // The ticket is "a consistent machine writes nothing"; the machine here is 0 and the
        // guard allows, so desired == actual.
        daemon.guard_allow = true;

        daemon.lever_step(crate::BootTime(100));
        daemon.lever_step(crate::BootTime(105));
        assert!(host.dirty.lock().expect("dirty").is_empty());
        assert_eq!(
            host.levers.lock().expect("levers").clone(),
            vec![("sv".to_owned(), 0, "balance_performance".to_owned())]
        );
    }

    /// TASKS r143 S1: `mode=system` hands EPP to PPD, so a different personality is NOT a
    /// mismatch; `no_turbo` still is.
    #[test]
    fn system_mode_checks_only_no_turbo() {
        let host = LeverHost {
            no_turbo: Some(0),
            epp: Some("power".to_owned()),
            ..LeverHost::default()
        };
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            RecordingJournal::default(),
            host.clone(),
            GovernorConfig::default(),
        );
        daemon.policy.mode = crate::ControlMode::System;
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Balanced);
        daemon.loop_state.battery_now = Some(false);
        daemon.guard_allow = true;

        daemon.lever_step(crate::BootTime(100));
        assert!(
            host.dirty.lock().expect("dirty").is_empty(),
            "system: EPP is PPD's"
        );
        assert_eq!(host.levers.lock().expect("levers")[0].0, "system");
    }

    /// TASKS r147 S1: an unsupported platform (no `--force-platform`) puts the loop in
    /// dormant-serving: the heartbeat is written, but no EC request, no lever, no policy
    /// write, and the reason is journalled ONCE.
    #[test]
    fn an_unsupported_platform_serves_but_does_not_drive() {
        let hw = TestHw::default();
        let host = LeverHost {
            platform: crate::platform::PlatformRead::new(
                "XPS-13",
                false,
                crate::platform::PlatformSource::Dmi,
            ),
            mode: crate::PolicyRead::Value("sv".to_owned()),
            intent: crate::PolicyRead::Value("balanced".to_owned()),
            ..LeverHost::default()
        };
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host.clone(),
            GovernorConfig {
                once: true,
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("one dormant tick");

        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.vendor_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.inner.fan_calls.load(Ordering::SeqCst), 0);
        assert!(host.levers.lock().expect("levers").is_empty());
        assert!(host.dirty.lock().expect("dirty").is_empty());
        assert_eq!(journal.count("is not supported"), 1);
        assert_eq!(journal.count("serving without driving"), 1);
    }

    /// TASKS r147 S1: `--force-platform` proceeds (the record says forced), so the normal
    /// tick runs -- the operator asked for a drill and the UI will mark it.
    #[test]
    fn a_forced_platform_still_drives() {
        let host = LeverHost {
            platform: crate::platform::PlatformRead::new(
                "XPS-13",
                true,
                crate::platform::PlatformSource::Record,
            ),
            mode: crate::PolicyRead::Value("sv".to_owned()),
            intent: crate::PolicyRead::Value("balanced".to_owned()),
            ..LeverHost::default()
        };
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            TestHw::default(),
            journal.clone(),
            host.clone(),
            GovernorConfig {
                once: true,
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("one forced tick");
        assert_eq!(journal.count("is not supported"), 0);
        assert!(
            !host.levers.lock().expect("levers").is_empty(),
            "forced drives"
        );
    }

    /// TASKS r145 S1: the temperature-source-lost branch returns early -- it must still
    /// publish the GUARDED lever (the guard denies with no die reading), or `sv-epp` keeps
    /// applying the pre-loss `no_turbo=0`.
    #[test]
    fn a_missing_temperature_source_publishes_the_guarded_lever() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        let host = LeverHost {
            mode: crate::PolicyRead::Value("sv".to_owned()),
            intent: crate::PolicyRead::Value("balanced".to_owned()),
            no_turbo: Some(0),
            epp: Some("balance_performance".to_owned()),
            ..LeverHost::default()
        };
        let mut daemon = Daemon::new(
            TestClock,
            NoTemps,
            hw,
            RecordingJournal::default(),
            host.clone(),
            GovernorConfig {
                once: true,
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("one degraded tick");

        assert_eq!(
            host.levers.lock().expect("levers").last(),
            Some(&("sv".to_owned(), 1, "balance_performance".to_owned()))
        );
        assert_eq!(host.dirty.lock().expect("dirty").len(), 1);
        // The 60 s bound still holds on this path.
        daemon.lever_step(crate::BootTime(100_000));
        assert_eq!(host.dirty.lock().expect("dirty").len(), 2);
        daemon.lever_step(crate::BootTime(100_005));
        assert_eq!(host.dirty.lock().expect("dirty").len(), 2);
    }

    /// TASKS r145 S1: the executor-unreachable branch is the other early return; the guard
    /// denies there too, so the lever must say 1 and the dirty marker must be written.
    #[test]
    fn an_unreachable_executor_publishes_the_guarded_lever() {
        let hw = TestHw::default();
        hw.inner.telemetry_down.store(true, Ordering::SeqCst);
        let host = LeverHost {
            mode: crate::PolicyRead::Value("sv".to_owned()),
            intent: crate::PolicyRead::Value("balanced".to_owned()),
            no_turbo: Some(0),
            epp: Some("balance_performance".to_owned()),
            ..LeverHost::default()
        };
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw,
            RecordingJournal::default(),
            host.clone(),
            GovernorConfig {
                once: true,
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("one unreachable tick");

        assert_eq!(
            host.levers.lock().expect("levers").last(),
            Some(&("sv".to_owned(), 1, "balance_performance".to_owned()))
        );
        assert_eq!(host.dirty.lock().expect("dirty").len(), 1);
    }

    /// TASKS r141 S1: a `set-power-limits` that stays in the envelope writes only 0xCA/0xCB,
    /// so it must not record a pair nobody wrote. The old blanket `(0x0,0x1)` swallowed a
    /// real external `(0,1)` right after such a write.
    #[test]
    fn a_set_that_stays_in_the_envelope_does_not_swallow_a_later_external_change() {
        let hw = TestHw::default();
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        // The pin is refused, so the observed pair stays `(0x1, 0x1)`.
        hw.inner.pin_ok.store(false, Ordering::SeqCst);
        *hw.inner.aml.lock().expect("aml lock") = ("0x1".to_owned(), "0x1".to_owned());
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig::default(),
        );
        let mut telemetry = aml_telemetry(&hw, 100);
        daemon.firmware_step(&telemetry, crate::BootTime(100));

        // An ordinary envelope heartbeat: no SEFM/SEPL, the pair does not move.
        daemon.set_power_limits(crate::PowerLimits::new(17, 17).expect("limits"), false);
        assert_eq!(hw.inner.pl_calls.load(Ordering::SeqCst), 1);

        // A third party moves the pair exactly to the old blanket's value.
        *hw.inner.aml.lock().expect("aml lock") = ("0x0".to_owned(), "0x1".to_owned());
        telemetry.aml = Some(aml_of(&hw));
        daemon.firmware_step(&telemetry, crate::BootTime(105));

        assert_eq!(
            journal.count("firmware policy moved"),
            1,
            "an envelope set wrote no pair; this change is external"
        );
    }

    /// TASKS r139 S1: the pin writes `SEFM(0)` only, so `EPLE` is untouched and KNOWN from
    /// the observed pair. Recording it exactly matters: a wildcard `EPLE` swallowed a third
    /// party entering the 0xFF policy (`(0,1) -> (0,0)`) on the tick right after a pin --
    /// the most dangerous switch -- with no moved line, no pin and no reconcile.
    #[test]
    fn a_third_party_eple_change_after_the_pin_is_still_a_drift() {
        let hw = TestHw::default();
        hw.inner.pin_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig::default(),
        );

        // First known pair `(0,1)`: the pin writes CEFM=0 (already 0) and leaves EPLE.
        let mut telemetry = aml_telemetry(&hw, 100);
        daemon.firmware_step(&telemetry, crate::BootTime(100));
        assert_eq!(hw.inner.pin_calls.load(Ordering::SeqCst), 1);

        // On the VERY NEXT observation a third party enters the firmware 0xFF policy:
        // EPLE `0x1 -> 0x0`, CEFM unchanged. The pin cannot have done this.
        *hw.inner.aml.lock().expect("aml lock") = ("0x0".to_owned(), "0x0".to_owned());
        telemetry.aml = Some(aml_of(&hw));
        daemon.firmware_step(&telemetry, crate::BootTime(105));

        assert_eq!(
            journal.count("firmware policy moved"),
            1,
            "the pin cannot have set EPLE; this change is NOT ours"
        );
        assert_eq!(
            hw.inner.pin_calls.load(Ordering::SeqCst),
            2,
            "a drift pins again"
        );
    }

    /// TASKS r139 S1: the pin itself changes no pair (`SEFM(0)` + unchanged `EPLE`), so the
    /// observation right after it is not a drift either.
    #[test]
    fn the_pin_itself_changes_no_pair() {
        let hw = TestHw::default();
        hw.inner.pin_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig::default(),
        );
        let mut telemetry = aml_telemetry(&hw, 100);
        daemon.firmware_step(&telemetry, crate::BootTime(100));
        assert_eq!(hw.inner.pin_calls.load(Ordering::SeqCst), 1);

        telemetry.aml = Some(aml_of(&hw));
        daemon.firmware_step(&telemetry, crate::BootTime(105));
        assert_eq!(journal.count("firmware policy moved"), 0);
        assert_eq!(hw.inner.pin_calls.load(Ordering::SeqCst), 1);
    }

    /// TASKS r138 S3 (the other half): a pair changed by someone else is still a drift -- one
    /// line and one pin, not silence.
    #[test]
    fn a_third_party_pair_change_is_still_a_drift() {
        let hw = TestHw::default();
        hw.inner.pin_ok.store(true, Ordering::SeqCst);
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            TestHost,
            GovernorConfig::default(),
        );

        let mut telemetry = aml_telemetry(&hw, 100);
        daemon.firmware_step(&telemetry, crate::BootTime(100));
        assert_eq!(hw.inner.pin_calls.load(Ordering::SeqCst), 1);

        // A hand-back from an external writer: `CEFM=1`, `EPLE=0`.
        *hw.inner.aml.lock().expect("aml lock") = ("0x1".to_owned(), "0x0".to_owned());
        telemetry.aml = Some(aml_of(&hw));
        daemon.firmware_step(&telemetry, crate::BootTime(105));

        assert_eq!(journal.count("firmware policy moved"), 1);
        assert_eq!(hw.inner.pin_calls.load(Ordering::SeqCst), 2);
    }

    /// TASKS r118 T193: a host whose manual marker is ACTIVE and which counts the governor's
    /// own marker removals (`clear_manual_fan`).
    #[derive(Clone, Default)]
    struct ManualHost(Arc<AtomicUsize>);

    impl Host for ManualHost {
        fn read_mode(&self) -> PolicyRead {
            PolicyRead::Value("sv".to_owned())
        }
        fn read_intent(&self) -> PolicyRead {
            PolicyRead::Value("performance".to_owned())
        }
        fn manual_fan(&self, _now: u64) -> ManualFan {
            ManualFan::Active(60)
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        fn write_fan_source(
            &self,
            _source: &str,
            _duty: u8,
            _boot_time: u64,
        ) -> Result<(), String> {
            Ok(())
        }
        fn write_auto_tier(
            &self,
            _tier: &str,
            _busy: Option<u8>,
            _busy_cores: Option<u8>,
            _ncpu: Option<u8>,
            _load: Option<f64>,
            _reason: &str,
            _boot_time: u64,
            _since: Option<u64>,
            _entry_since: Option<u64>,
            _exit_since: Option<u64>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn heartbeat(&self, _boot_time: u64) -> Result<(), String> {
            Ok(())
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        fn cpu_busy_pct(&self) -> Option<u8> {
            Some(100)
        }
    }

    /// TASKS r118 T193: with a manual fan, a performance tier on AC under load must NOT
    /// stage: every staging hand-back starts with `Fsl(0)`, which would take the fan back
    /// while `sv status` still says `manual`.
    #[test]
    fn a_manual_fan_never_stages_or_enters_vendor_perf() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        hw.inner.vendor_ok.store(true, Ordering::SeqCst);
        let host = ManualHost::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host.clone(),
            GovernorConfig {
                vendor_perf: true,
                fan_continuous: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        // TASKS r122 T212: the decision reads the marker's DUTY, not just a bool -- set it
        // through the real reader (ManualHost answers `Active(60)`), as the loop does.
        daemon.refresh_manual(100);
        assert!(daemon.policy.manual_active);
        daemon.loop_state.battery_now = Some(false);

        // Ten ticks with 100 % CPU (TestHost/ManualHost report busy) and a hot-enough
        // telemetry: without the manual guard this stages on the first tick *2.
        let mut ctx = vendor_ctx(100);
        ctx.telemetry.power_watts = Some(25.0);
        for at in 100..110 {
            ctx.now = crate::BootTime(at);
            daemon.vendor_step(&mut ctx);
            daemon.pl.note_staging(95, Some(44));
        }
        assert_eq!(
            hw.inner.clear_calls.load(Ordering::SeqCst),
            0,
            "a manual fan must not be released by `clear_power_limits`"
        );
        assert_eq!(
            hw.inner.vendor_calls.load(Ordering::SeqCst),
            0,
            "0xFF must not be entered while the fan belongs to the user"
        );
        assert_eq!(
            daemon.pl.mode(),
            crate::pl::PlMode::TierEnvelope,
            "the tier envelope stays in charge of the PL cap"
        );
        assert_eq!(
            host.0.load(Ordering::SeqCst),
            0,
            "nothing was released, so the marker must stay"
        );
        // TASKS r119 T208: the reason is journalled ONCE, not every tick (nor never).
        assert_eq!(
            journal.count("manual fan marker is set"),
            1,
            "the manual-block line must appear exactly once per episode"
        );
    }

    /// TASKS r118 T193: the sensor-loss fail-safe releases `_FSL` (`Fsl(0)`), so the marker
    /// is dropped and the journal says who did it.
    #[test]
    fn a_sensor_loss_release_drops_the_manual_marker() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        let host = ManualHost::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host.clone(),
            GovernorConfig::default(),
        );
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.policy.manual_active = true;

        daemon.handle_sensor_loss(crate::BootTime(100), true);

        assert_eq!(hw.inner.clear_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            host.0.load(Ordering::SeqCst),
            1,
            "the governor released the fan, so it must drop the stale marker"
        );
        assert!(!daemon.policy.manual_active);
        assert!(journal.has("manual fan released by the governor: sensor lost"));
    }

    /// TASKS r118 T193: the vendor trip's clear is a release too, and so is the exit.
    #[test]
    fn a_vendor_trip_and_exit_drop_the_manual_marker() {
        let hw = TestHw::default();
        hw.inner.clear_ok.store(true, Ordering::SeqCst);
        let host = ManualHost::default();
        let journal = RecordingJournal::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host.clone(),
            GovernorConfig {
                vendor_perf: true,
                ..GovernorConfig::default()
            },
        );
        daemon.policy.intent = crate::Intent::Manual(crate::Spp::Performance);
        daemon.policy.mode = crate::ControlMode::Sv;
        daemon.policy.manual_active = true;
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);

        // The trip line: VR >= the fallback (55 by default).
        let mut ctx = vendor_ctx(100);
        ctx.telemetry.vr_c = Some(60);
        daemon.vendor_step(&mut ctx);
        assert_eq!(
            host.0.load(Ordering::SeqCst),
            1,
            "the trip's `Fsl(0)` released the fan"
        );
        assert!(!daemon.policy.manual_active);
        assert!(journal.has("manual fan released by the governor: vendor perf trip"));

        // The exit path: no manual marker now, so nothing more is cleared ...
        daemon.policy.manual_active = true;
        daemon.pl.set_mode(crate::pl::PlMode::VendorPerf);
        assert!(daemon.leave_vendor_step(crate::BootTime(400)));
        assert_eq!(
            host.0.load(Ordering::SeqCst),
            2,
            "the exit's `Fsl(0)` released the fan too"
        );
        assert!(journal.has("manual fan released by the governor: vendor perf exit"));
    }

    /// TASKS r129 T223: a Host that records the published turbo guard, so `guard_step`'s two
    /// inputs (the executor missed this tick / the EC mailbox exists) are asserted on OUTPUT.
    #[derive(Clone, Default)]
    struct GuardHost {
        writes: Arc<std::sync::Mutex<Vec<(bool, String)>>>,
    }

    impl GuardHost {
        fn last(&self) -> Option<(bool, String)> {
            self.writes.lock().expect("guard lock").last().cloned()
        }
    }

    impl Host for GuardHost {
        fn read_mode(&self) -> PolicyRead {
            TestHost.read_mode()
        }
        fn read_intent(&self) -> PolicyRead {
            TestHost.read_intent()
        }
        fn manual_fan(&self, now: u64) -> ManualFan {
            TestHost.manual_fan(now)
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            TestHost.clear_manual_fan()
        }
        fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
            TestHost.write_fan_source(source, duty, boot_time)
        }
        #[allow(clippy::too_many_arguments)]
        fn write_auto_tier(
            &self,
            tier: &str,
            busy: Option<u8>,
            busy_cores: Option<u8>,
            ncpu: Option<u8>,
            load: Option<f64>,
            reason: &str,
            boot_time: u64,
            since: Option<u64>,
            entry_since: Option<u64>,
            exit_since: Option<u64>,
        ) -> Result<(), String> {
            TestHost.write_auto_tier(
                tier,
                busy,
                busy_cores,
                ncpu,
                load,
                reason,
                boot_time,
                since,
                entry_since,
                exit_since,
            )
        }
        fn heartbeat(&self, boot_time: u64) -> Result<(), String> {
            TestHost.heartbeat(boot_time)
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        #[allow(clippy::too_many_arguments)]
        fn write_turbo_guard(
            &self,
            allow: bool,
            reason: &str,
            _skin: Option<i32>,
            _vr: Option<i32>,
            _die: Option<i32>,
            _boot_time: u64,
            _flip: bool,
        ) -> Result<(), String> {
            self.writes
                .lock()
                .expect("guard lock")
                .push((allow, reason.to_owned()));
            Ok(())
        }
    }

    /// TASKS r129 T223: `guard_step` alone knows the two facts the state machine cannot read:
    /// the executor missed this tick, and whether an EC mailbox exists at all. A missing
    /// mailbox publishes the die-only allow; a mailbox that merely went silent keeps the old
    /// `executor unreachable` deny.
    #[test]
    fn a_dark_machine_publishes_a_die_only_turbo_line() {
        let host = GuardHost::default();
        let hw = TestHw::default();
        hw.inner.telemetry_down.store(true, Ordering::SeqCst);
        hw.inner.ec_missing.store(true, Ordering::SeqCst);
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw.clone(),
            TestJournal,
            host.clone(),
            GovernorConfig::default(),
        );
        daemon.loop_state.battery_now = Some(false);

        daemon.guard_step(Some(60), crate::BootTime(100), None);
        let (allow, reason) = host.last().expect("the guard was published");
        assert!(allow, "{reason}");
        assert!(reason.contains("acpi_call not found"), "{reason}");

        // Same silence, but the mailbox is there: the executor SHOULD be there, keep denying.
        hw.inner.ec_missing.store(false, Ordering::SeqCst);
        daemon.guard_step(Some(60), crate::BootTime(105), None);
        let (allow, reason) = host.last().expect("the guard was published");
        assert!(!allow, "{reason}");
        assert_eq!(reason, "executor unreachable");
    }

    /// r209 S1: a clock scripted with independent BOOTTIME/MONOTONIC values.
    ///
    /// The engine reads BOOTTIME once per tick and MONOTONIC once per tick; the values after
    /// the script are exhausted repeat the last one.
    struct ScriptedClock {
        boot: Vec<u64>,
        mono: Vec<u64>,
        boot_i: AtomicUsize,
        mono_i: AtomicUsize,
    }

    impl ScriptedClock {
        fn new(boot: &[u64], mono: &[u64]) -> Self {
            Self {
                boot: boot.to_vec(),
                mono: mono.to_vec(),
                boot_i: AtomicUsize::new(0),
                mono_i: AtomicUsize::new(0),
            }
        }

        fn next(values: &[u64], index: &AtomicUsize) -> u64 {
            let i = index.fetch_add(1, Ordering::SeqCst);
            values
                .get(i)
                .copied()
                .unwrap_or_else(|| *values.last().expect("script must not be empty"))
        }
    }

    impl Clock for ScriptedClock {
        fn boot_time(&self) -> crate::BootTime {
            crate::BootTime(Self::next(&self.boot, &self.boot_i))
        }
        fn monotonic_time(&self) -> Option<u64> {
            Some(Self::next(&self.mono, &self.mono_i))
        }
        fn sleep(&self, _d: Duration) {}
    }

    /// Telemetry that makes the curve step see a healthy, quiet machine (skin 30 / die 30),
    /// so a test can assert on the RESUME write and not on an unrelated reconcile.
    fn quiet_telemetry() -> crate::Telemetry {
        let mut telemetry = reconnect_telemetry_claim("auto:quiet", None, Some("0x0"), Some(40));
        telemetry.skin1 = Some(30);
        telemetry.skin2 = Some(30);
        telemetry.skin_raw_c = Some(30.0);
        telemetry
    }

    /// r209 S1: the detector itself. A long gap stays a resume; a short one is one only when
    /// BOOTTIME outran MONOTONIC by more than the truncation margin; a slow tick is not.
    #[test]
    fn resume_trigger_tells_a_suspend_from_a_slow_tick() {
        // 5 s tick, `gap_reset = 30`: nothing.
        assert_eq!(resume_trigger(5, Some(5), 30), None);
        // 1 s of independent truncation jitter is not a suspend.
        assert_eq!(resume_trigger(6, Some(4), 30), None);
        // 22 s s2idle with BOOTTIME +22 and MONOTONIC frozen: the r209 case.
        assert_eq!(
            resume_trigger(22, Some(0), 30),
            Some(ResumeGap::Suspended { boot: 22, mono: 0 })
        );
        // A 2 s disagreement is below the bias.
        assert_eq!(resume_trigger(22, Some(19), 30), None);
        // No monotonic clock: only the historical long-gap rule, never a guess.
        assert_eq!(resume_trigger(31, None, 30), Some(ResumeGap::Long));
        assert_eq!(resume_trigger(22, None, 30), None);
        // A long gap is a resume even when both clocks advanced together (a stalled loop).
        assert_eq!(resume_trigger(31, Some(31), 30), Some(ResumeGap::Long));
    }

    /// r209 S1: a 22 s s2idle cycle is SHORTER than `gap_reset = 30`, so the old
    /// BOOTTIME-only detector stayed silent and quiet was not re-applied until the
    /// `reassert_quiet` heartbeat (measured 12 m 35 s on 2026-12-04). BOOTTIME moved while
    /// MONOTONIC did not: the tick must set `pending_resume` and land one curve write.
    ///
    /// Tick 1 is deliberately a real reconcile (claim cool -> desired quiet), so the resume
    /// happens right after a LANDED write. Since r211 B a successful write no longer arms the
    /// retry backoff, so this test now pins the stronger property: a resume right after a
    /// success still re-asserts on the first post-wake tick.
    #[test]
    fn a_short_suspend_reasserts_below_gap_reset() {
        // new() reads boot 100; tick 1 at 100/10 s; tick 2 at 122 s BOOTTIME but still 10 s
        // MONOTONIC (the machine slept 22 s).
        let clock = ScriptedClock::new(&[100, 100, 122], &[10, 10]);
        let hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        *hw.inner.claim.lock().expect("claim lock") = Some("auto:cool".to_owned());
        let mut telemetry = quiet_telemetry();
        telemetry.status.fan = "auto:cool".to_owned();
        *hw.inner.telemetry.lock().expect("telemetry lock") = Some(telemetry);
        let journal = RecordingJournal::default();
        let host = EdgeHost::new("sv", "balanced", vec![Some(false)]);
        let mut daemon = Daemon::new(
            clock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host,
            GovernorConfig {
                max_ticks: Some(2),
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("the two-tick suspend script runs");

        assert!(
            journal
                .has("resume: BOOTTIME +22s, MONOTONIC +0s (suspend shorter than gap_reset=30s)"),
            "the wake must be named in the journal: {:?}",
            journal.0.lock().expect("journal lock")
        );
        assert!(
            journal.has("resume: forcing desired=quiet"),
            "the resume must re-assert the desired curve on the first post-wake tick"
        );
        assert_eq!(
            hw.inner.apply_calls.load(Ordering::SeqCst),
            2,
            "tick 1 reconciled (1 write); the resume must add exactly one more, not wait out \
             the 60 s retry backoff"
        );
        assert!(
            !daemon.loop_state.pending_resume,
            "a landed write clears the flag"
        );
    }

    /// r209 S1 acceptance 3: normal ticks advance BOOTTIME and MONOTONIC together, so they
    /// must not look like a resume and must not add curve writes.
    #[test]
    fn normal_ticks_do_not_trigger_a_resume() {
        let clock = ScriptedClock::new(
            &[100, 100, 105, 110, 115, 120, 125],
            &[7, 12, 17, 22, 27, 32],
        );
        let hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        *hw.inner.claim.lock().expect("claim lock") = Some("auto:quiet".to_owned());
        *hw.inner.telemetry.lock().expect("telemetry lock") = Some(quiet_telemetry());
        let journal = RecordingJournal::default();
        let host = EdgeHost::new("sv", "balanced", vec![Some(false)]);
        let mut daemon = Daemon::new(
            clock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host,
            GovernorConfig {
                max_ticks: Some(6),
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("the six-tick steady script runs");

        assert!(
            !journal.has("resume:"),
            "steady ticks must not journal a resume: {:?}",
            journal.0.lock().expect("journal lock")
        );
        assert_eq!(
            hw.inner.apply_calls.load(Ordering::SeqCst),
            0,
            "no resume, so no extra curve write (the claim already equals the desire)"
        );
    }

    /// r211 B: BOOTTIME/MONOTONIC scripts for `ticks` ticks starting at `start` (5 s apart).
    /// The first boot value belongs to `Daemon::new`; MONOTONIC is only read per tick.
    fn steady_script(start: u64, ticks: usize) -> (Vec<u64>, Vec<u64>) {
        let mut boot = vec![start];
        let mut mono = Vec::with_capacity(ticks);
        for i in 0..ticks as u64 {
            boot.push(start + 5 * i);
            mono.push(5 * i);
        }
        (boot, mono)
    }

    /// A healthy 30 C body whose FAN CLAIM is `claim`.
    fn telemetry_with_claim(claim: &str) -> crate::Telemetry {
        let mut telemetry = quiet_telemetry();
        telemetry.status.fan = claim.to_owned();
        telemetry
    }

    /// One daemon starting at BOOTTIME 3 (a real boot: `sv` comes up at ~3 s), with a claim
    /// that follows each successful write the way the executor's does.
    fn boot_run(ticks: usize) -> (usize, RecordingJournal) {
        let (boot, mono) = steady_script(3, ticks);
        let hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        hw.inner.apply_updates_claim.store(true, Ordering::SeqCst);
        *hw.inner.claim.lock().expect("claim lock") = Some("auto:cool".to_owned());
        *hw.inner.telemetry.lock().expect("telemetry lock") =
            Some(telemetry_with_claim("auto:cool"));
        let journal = RecordingJournal::default();
        let host = EdgeHost::new("sv", "balanced", vec![Some(false)]);
        let mut daemon = Daemon::new(
            ScriptedClock::new(&boot, &mono),
            TestTemps,
            hw.clone(),
            journal.clone(),
            host,
            GovernorConfig {
                max_ticks: Some(ticks as u64),
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("boot script runs");
        (hw.inner.apply_calls.load(Ordering::SeqCst), journal)
    }

    /// r211 B: `CurveController::new` used `start - 60`, which saturates to 0 when the
    /// governor starts within 60 s of boot; the first Apply was then blocked (`3 < 60`) and
    /// the machine stayed cool for ~60 s. The backoff must start at `None`.
    #[test]
    fn the_first_boot_tick_writes_even_at_uptime_three() {
        let (calls, journal) = boot_run(1);
        assert_eq!(
            calls, 1,
            "the first tick must write, not wait for a 60 s window"
        );
        assert!(
            journal.has("temp=30C reconcile: cur=cool -> desired=quiet"),
            "the first tick must reconcile cool -> quiet: {:?}",
            journal.0.lock().expect("journal lock")
        );
    }

    /// r211 B: with the first tick no longer arming a backoff, `bootstrap@45s` (origin = the
    /// governor start, 3 s) must land on the tick at BOOTTIME 48, not be pushed to ~61 s.
    /// Two runs pin the boundary: 9 ticks end at 43 (not due), the 10th at 48 is due.
    #[test]
    fn the_bootstrap_after_a_successful_first_tick_fires_at_45s() {
        let (calls_before, journal_before) = boot_run(9); // ticks at 3..=43
        assert_eq!(calls_before, 1, "only the first reconcile before 45 s");
        assert!(
            !journal_before.has("bootstrap@45s"),
            "45 s is not due at BOOTTIME 43: {:?}",
            journal_before.0.lock().expect("journal lock")
        );

        let (calls_due, journal_due) = boot_run(10); // tick 10 is BOOTTIME 48 (elapsed 45)
        assert_eq!(
            calls_due, 2,
            "first reconcile + the 45 s bootstrap, no 60 s backoff"
        );
        assert!(
            journal_due.has("bootstrap@45s: forcing desired=quiet"),
            "bootstrap@45s must land at BOOTTIME 48: {:?}",
            journal_due.0.lock().expect("journal lock")
        );
    }

    fn controller_input<'a>(
        value: &'a crate::StatusView,
        desired: Curve,
        now: u64,
    ) -> crate::curve::CurveInput<'a> {
        crate::curve::CurveInput {
            t: 30,
            value,
            desired,
            own_duty: false,
            fan_duty: 0,
            boot_cool: true,
            resume: false,
            external: false,
            now: crate::BootTime(now),
            dry_run: false,
        }
    }

    /// r211 B: a SUCCESSFUL write must not arm the retry backoff. The desired changes again
    /// 10 s later; the write must land now, not after 60 s.
    #[test]
    fn a_successful_write_does_not_arm_the_retry_backoff() {
        let mut hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        let mut journal = RecordingJournal::default();
        let mut curve = crate::curve::CurveController::new(
            crate::Governor::new(crate::BootTime(100), Curve::Quiet, crate::Params::default()),
            crate::BootTime(100),
        );
        let cool = crate::StatusView::new("auto:cool".to_owned(), BTreeMap::new());
        let quiet = crate::StatusView::new("auto:quiet".to_owned(), BTreeMap::new());
        // t=100: cool vs desired quiet -> one successful write.
        assert!(
            curve
                .plan_and_apply(
                    controller_input(&cool, Curve::Quiet, 100),
                    &mut hw,
                    &mut journal
                )
                .expect("first tick")
                .applied
        );
        // t=110: the desired changed back to cool; 10 s < RETRY_BACKOFF_S.
        assert!(
            curve
                .plan_and_apply(
                    controller_input(&quiet, Curve::Cool, 110),
                    &mut hw,
                    &mut journal
                )
                .expect("second tick")
                .applied,
            "a successful write must not rate-limit the next one"
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 2);
    }

    /// r211 B: a FAILED write still arms the backoff (no write storm). 5 s later is
    /// suppressed; the retry lands at >= RETRY_BACKOFF_S (60 s).
    #[test]
    fn a_failed_write_still_arms_the_retry_backoff() {
        let mut hw = TestHw::default(); // apply_ok defaults to false: every attempt fails
        let mut journal = RecordingJournal::default();
        let mut curve = crate::curve::CurveController::new(
            crate::Governor::new(crate::BootTime(100), Curve::Quiet, crate::Params::default()),
            crate::BootTime(100),
        );
        let cool = crate::StatusView::new("auto:cool".to_owned(), BTreeMap::new());
        let input = |now: u64| controller_input(&cool, Curve::Quiet, now);

        assert!(
            !curve
                .plan_and_apply(input(100), &mut hw, &mut journal)
                .expect("failed attempt")
                .applied
        );
        assert!(
            !curve
                .plan_and_apply(input(105), &mut hw, &mut journal)
                .expect("suppressed retry")
                .applied
        );
        assert_eq!(
            hw.inner.apply_calls.load(Ordering::SeqCst),
            1,
            "5 s after a failure must not retry"
        );
        assert!(
            !curve
                .plan_and_apply(input(160), &mut hw, &mut journal)
                .expect("60 s retry")
                .applied
        );
        assert_eq!(
            hw.inner.apply_calls.load(Ordering::SeqCst),
            2,
            "the retry must land once the 60 s backoff expires"
        );
        assert!(journal.has("apply_profile failed"));
    }

    /// r211 B: the old `note_resume` used `now - 60`, which saturates when the governor
    /// started within 60 s of boot. A 22 s s2idle at uptime 3..28 must still be re-asserted
    /// on the wake tick.
    #[test]
    fn a_short_suspend_in_the_first_minute_reasserts() {
        let clock = ScriptedClock::new(&[3, 3, 28], &[0, 0]);
        let hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        *hw.inner.claim.lock().expect("claim lock") = Some("auto:quiet".to_owned());
        *hw.inner.telemetry.lock().expect("telemetry lock") = Some(quiet_telemetry());
        let journal = RecordingJournal::default();
        let host = EdgeHost::new("sv", "balanced", vec![Some(false)]);
        let mut daemon = Daemon::new(
            clock,
            TestTemps,
            hw.clone(),
            journal.clone(),
            host,
            GovernorConfig {
                max_ticks: Some(2),
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("the early-boot suspend script runs");

        assert!(
            journal.has("resume: forcing desired=quiet"),
            "the resume at uptime 28 must re-assert: {:?}",
            journal.0.lock().expect("journal lock")
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 1);
    }

    /// r213 A-lite: a fresh `CurveController` with the bootstrap origin at `start`.
    fn bootstrap_controller(start: u64) -> crate::curve::CurveController {
        crate::curve::CurveController::new(
            crate::Governor::new(
                crate::BootTime(start),
                Curve::Quiet,
                crate::Params::default(),
            ),
            crate::BootTime(start),
        )
    }

    /// r213 A-lite: `controller_input` with the two fan-ownership flags overridden.
    fn owned_input<'a>(
        value: &'a crate::StatusView,
        desired: Curve,
        now: u64,
    ) -> crate::curve::CurveInput<'a> {
        let mut input = controller_input(value, desired, now);
        input.own_duty = true;
        input.boot_cool = true;
        input
    }

    /// r213 A-lite: normal boot (start=3, claim cool) lands the first tick and the 45 s
    /// bootstrap, and must NOT write again at 180 s. Old baseline: 3 writes, 180 present.
    #[test]
    fn a_lite_normal_boot_writes_twice_and_never_180() {
        let (calls, journal) = boot_run(60); // ticks at 3..=298
        assert_eq!(
            calls, 2,
            "first tick + bootstrap@45s only; 180 must be superseded"
        );
        assert!(
            journal.has("bootstrap@45s: forcing desired=quiet"),
            "45 s is kept"
        );
        assert!(
            !journal.has("bootstrap@180s"),
            "180 s must not fire after a landed 45 s: {:?}",
            journal.0.lock().expect("journal lock")
        );
    }

    /// r213 A-lite: the skip is not tied to the 5 s cadence. A coarse grid (25 s; 35 s would
    /// look like a resume against `gap_reset=30`) still lands 45 and never 180.
    #[test]
    fn a_lite_skips_180_on_a_coarse_tick_grid() {
        let boot: Vec<u64> = std::iter::once(3)
            .chain((0..12).map(|i| 3 + 25 * i))
            .collect();
        let mono: Vec<u64> = (0..12).map(|i| 25 * i).collect();
        let hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        hw.inner.apply_updates_claim.store(true, Ordering::SeqCst);
        *hw.inner.claim.lock().expect("claim lock") = Some("auto:cool".to_owned());
        *hw.inner.telemetry.lock().expect("telemetry lock") =
            Some(telemetry_with_claim("auto:cool"));
        let journal = RecordingJournal::default();
        let host = EdgeHost::new("sv", "balanced", vec![Some(false)]);
        let mut daemon = Daemon::new(
            ScriptedClock::new(&boot, &mono),
            TestTemps,
            hw.clone(),
            journal.clone(),
            host,
            GovernorConfig {
                max_ticks: Some(12),
                ..GovernorConfig::default()
            },
        );
        daemon.run().expect("the coarse grid runs");
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 2);
        assert!(journal.has("bootstrap@45s"));
        assert!(
            !journal.has("bootstrap@180s"),
            "180 must stay skipped on a 25 s grid"
        );
    }

    /// r213 A-lite: a FAILED 45 does not supersede 180. The 45 point is what the retry
    /// backoff re-targets; once it lands (here at +60 s) it supersedes 180.
    #[test]
    fn a_lite_failed_45_keeps_180_until_the_retry_lands() {
        let mut hw = TestHw::default(); // apply_ok=false: the 45 write fails
        let mut journal = RecordingJournal::default();
        let mut curve = bootstrap_controller(100);
        let cool = crate::StatusView::new("auto:cool".to_owned(), BTreeMap::new());
        let quiet = crate::StatusView::new("auto:quiet".to_owned(), BTreeMap::new());

        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&cool, Curve::Quiet, 145),
                    &mut hw,
                    &mut journal
                )
                .expect("failed 45")
                .applied
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 1);
        // 5 s later is inside the r211 B failure backoff: no new attempt.
        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&cool, Curve::Quiet, 150),
                    &mut hw,
                    &mut journal
                )
                .expect("backoff")
                .applied
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 1);

        // 60 s after the failure the retry lands; only THEN is 180 superseded.
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        assert!(
            curve
                .plan_and_apply(
                    controller_input(&cool, Curve::Quiet, 205),
                    &mut hw,
                    &mut journal
                )
                .expect("retry lands")
                .applied
        );
        assert!(journal.has("bootstrap@45s: forcing desired=quiet"));

        // 180 s after the origin, the claim equals the desire: Noop only if 180 was marked.
        let before = hw.inner.apply_calls.load(Ordering::SeqCst);
        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&quiet, Curve::Quiet, 280),
                    &mut hw,
                    &mut journal
                )
                .expect("180 after a landed 45")
                .applied
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), before);
        assert!(!journal.has("bootstrap@180s"));
    }

    /// r213 A-lite: if the first tick writes nothing (claim already equals desired), 45 must
    /// still run; only the 180 after a landed 45 is skipped.
    #[test]
    fn a_lite_keeps_45_when_the_first_tick_writes_nothing() {
        let mut hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        let mut journal = RecordingJournal::default();
        let mut curve = bootstrap_controller(100);
        let quiet = crate::StatusView::new("auto:quiet".to_owned(), BTreeMap::new());

        // t=100: claim == desired, no event -> Noop, 45 is still pending.
        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&quiet, Curve::Quiet, 100),
                    &mut hw,
                    &mut journal
                )
                .expect("first tick")
                .applied
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 0);
        // t=145: 45 is due and writes although the claim already matches.
        assert!(
            curve
                .plan_and_apply(
                    controller_input(&quiet, Curve::Quiet, 145),
                    &mut hw,
                    &mut journal
                )
                .expect("45 lands")
                .applied
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 1);
        // t=280: 180 was superseded by the landed 45.
        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&quiet, Curve::Quiet, 280),
                    &mut hw,
                    &mut journal
                )
                .expect("180 skipped")
                .applied
        );
        assert!(!journal.has("bootstrap@180s"));
    }

    /// r213 A-lite: the own-duty release + apply path also supersedes 180 on success, and
    /// keeps it when the release is refused.
    #[test]
    fn a_lite_own_duty_release_supersedes_180_only_on_success() {
        let cool = crate::StatusView::new("auto:cool".to_owned(), BTreeMap::new());
        let quiet = crate::StatusView::new("auto:quiet".to_owned(), BTreeMap::new());

        // Refused release at 45: 180 is NOT superseded; the retry at +60 lands and does.
        let mut hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        let mut journal = RecordingJournal::default();
        let mut curve = bootstrap_controller(100);
        let outcome = curve
            .plan_and_apply(owned_input(&cool, Curve::Quiet, 145), &mut hw, &mut journal)
            .expect("refused release");
        assert!(!outcome.applied);
        assert!(journal.has("releasing the continuous fan failed"));

        hw.inner.fan_ok.store(true, Ordering::SeqCst);
        let outcome = curve
            .plan_and_apply(owned_input(&cool, Curve::Quiet, 205), &mut hw, &mut journal)
            .expect("release lands");
        assert!(outcome.applied);
        assert_eq!(outcome.bootstrap_released, Some(45));
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 1);

        let before = hw.inner.apply_calls.load(Ordering::SeqCst);
        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&quiet, Curve::Quiet, 280),
                    &mut hw,
                    &mut journal
                )
                .expect("180 after release")
                .applied
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), before);
        assert!(!journal.has("bootstrap@180s"));
    }

    /// r213 A-lite: a manual override consumes 45 without writing, so 180 must stay pending
    /// and be offered (and skipped by the manual override) at 180.
    #[test]
    fn a_lite_manual_consumes_45_but_keeps_180() {
        let mut hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        let mut journal = RecordingJournal::default();
        let mut curve = bootstrap_controller(100);
        let manual = crate::StatusView::new("override:50".to_owned(), BTreeMap::new());

        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&manual, Curve::Quiet, 145),
                    &mut hw,
                    &mut journal
                )
                .expect("manual 45")
                .applied
        );
        assert!(journal.has("bootstrap@45s: manual override active, skipping"));
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 0);

        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&manual, Curve::Quiet, 280),
                    &mut hw,
                    &mut journal
                )
                .expect("manual 180")
                .applied
        );
        assert!(
            journal.has("bootstrap@180s: manual override active, skipping"),
            "180 must still be pending after a manual 45"
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 0);
    }

    /// r213 A-lite: a reconnect (`reset_bootstrap`) restores 45/180, and the next landed 45
    /// supersedes 180 again.
    #[test]
    fn a_lite_reconnect_restores_and_re_supersedes() {
        let mut hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        let mut journal = RecordingJournal::default();
        let mut curve = bootstrap_controller(100);
        let cool = crate::StatusView::new("auto:cool".to_owned(), BTreeMap::new());
        let quiet = crate::StatusView::new("auto:quiet".to_owned(), BTreeMap::new());

        assert!(
            curve
                .plan_and_apply(
                    controller_input(&cool, Curve::Quiet, 145),
                    &mut hw,
                    &mut journal
                )
                .expect("first 45")
                .applied
        );
        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&quiet, Curve::Quiet, 280),
                    &mut hw,
                    &mut journal
                )
                .expect("first 180")
                .applied
        );

        // The executor restarts: the EC lifecycle origin moves, and the points come back.
        curve.reset_bootstrap(crate::BootTime(300));
        assert!(
            curve
                .plan_and_apply(
                    controller_input(&cool, Curve::Quiet, 345),
                    &mut hw,
                    &mut journal
                )
                .expect("45 after reconnect")
                .applied
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 2);
        assert!(
            !curve
                .plan_and_apply(
                    controller_input(&quiet, Curve::Quiet, 480),
                    &mut hw,
                    &mut journal
                )
                .expect("180 after reconnect")
                .applied
        );
        assert_eq!(hw.inner.apply_calls.load(Ordering::SeqCst), 2);
        assert!(!journal.has("bootstrap@180s"));
    }

    /// r213 A-lite: a dry-run 45 must NOT supersede 180, or the shadow trace would hide the
    /// remaining fallback point.
    #[test]
    fn a_lite_dry_run_does_not_supersede_180() {
        let mut hw = TestHw::default();
        hw.inner.apply_ok.store(true, Ordering::SeqCst);
        let mut journal = RecordingJournal::default();
        let mut curve = bootstrap_controller(100);
        let cool = crate::StatusView::new("auto:cool".to_owned(), BTreeMap::new());
        let quiet = crate::StatusView::new("auto:quiet".to_owned(), BTreeMap::new());

        let mut dry = controller_input(&cool, Curve::Quiet, 145);
        dry.dry_run = true;
        assert!(
            curve
                .plan_and_apply(dry, &mut hw, &mut journal)
                .expect("dry 45")
                .applied
        );
        let mut dry180 = controller_input(&quiet, Curve::Quiet, 280);
        dry180.dry_run = true;
        assert!(
            curve
                .plan_and_apply(dry180, &mut hw, &mut journal)
                .expect("dry 180")
                .applied,
            "180 must still be due after a dry-run 45"
        );
        assert!(journal.has("bootstrap@180s"));
    }

    /// r215 S2: a landed PL re-assert records exactly one heartbeat, stamped with this tick's
    /// BOOTTIME. Deleting the engine's `write_pl_heartbeat` call must fail this test.
    #[test]
    fn a_landed_pl_reassert_records_one_heartbeat() {
        let hw = TestHw::default();
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        let host = PlHeartbeatHost::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw,
            TestJournal,
            host.clone(),
            GovernorConfig::default(),
        );
        let limits = PowerLimits::new(10, 10).expect("valid limits");
        daemon.reassert_pl(limits, crate::BootTime(1234), false);
        assert_eq!(host.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *host.last_boot.lock().expect("pl heartbeat lock"),
            Some(1234)
        );
    }

    /// r215 S2: a REFUSED PL write must not record a heartbeat (it would claim a re-assert
    /// that never happened).
    #[test]
    fn a_refused_pl_reassert_records_no_heartbeat() {
        let hw = TestHw::default(); // pl_ok defaults to false: the executor refuses
        let host = PlHeartbeatHost::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw,
            TestJournal,
            host.clone(),
            GovernorConfig::default(),
        );
        let limits = PowerLimits::new(10, 10).expect("valid limits");
        daemon.reassert_pl(limits, crate::BootTime(1234), false);
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    }

    /// r215 S2: a dry-run re-assert writes nothing, so it must not record a heartbeat either.
    #[test]
    fn a_dry_run_pl_reassert_records_no_heartbeat() {
        let hw = TestHw::default();
        hw.inner.pl_ok.store(true, Ordering::SeqCst);
        let host = PlHeartbeatHost::default();
        let mut daemon = Daemon::new(
            TestClock,
            TestTemps,
            hw,
            TestJournal,
            host.clone(),
            GovernorConfig {
                dry_run: true,
                ..GovernorConfig::default()
            },
        );
        let limits = PowerLimits::new(10, 10).expect("valid limits");
        daemon.reassert_pl(limits, crate::BootTime(1234), false);
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    }
}
