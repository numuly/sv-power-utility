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

use std::time::Duration;

use crate::config::{ControlMode, GovernorConfig};
use crate::observe::{
    check_fan_profile_covers_profiles, check_protocol, parse_observed, status_fingerprint,
    StatusView,
};
use crate::port::{ApplyOutcome, Clock, Host, HwClient, Journal, TempSource};
use crate::{
    battery_envelope, plan_action, BootstrapDisposition, Curve, Governor, Observed, PowerLimits,
    Spp, Verdict, WriteCause,
};

/// The retry bound for a `Verdict::Apply` that failed (TASKS S3), in seconds.
///
/// A permanently failing action used to be retried every tick (the 5 s loop), because the
/// heartbeat was only advanced on success; that is a real EC write each time. One minute is
/// short enough not to mask a recovery, long enough to keep a broken BIOS from churning.
pub const RETRY_BACKOFF_S: u64 = 60;

/// A FATAL governor error: `run()` returns it and the loop STOPS (systemd restarts the unit;
/// see `sv.service`'s restart policy). Only a protocol mismatch is fatal by design -- if the
/// executor's status no longer has the shape the governor depends on, it must STOP driving the
/// fan rather than act on a guess. Every other failure keeps retrying in-loop, fail-safe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonError {
    /// The daemon's status protocol no longer matches what we depend on.
    Protocol(String),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(why) => write!(f, "protocol check failed: {why}"),
        }
    }
}

impl std::error::Error for DaemonError {}

/// The governor.
pub struct Daemon<C: Clock, T: TempSource, H: HwClient, J: Journal, Hs: Host> {
    clock: C,
    temps: T,
    hw: H,
    journal: J,
    host: Hs,
    config: GovernorConfig,
    gov: Governor,
    last_tick: Option<crate::BootTime>,
    last_reassert: crate::BootTime,
    /// When custom PL was last **attempted** (Stage A4); `None` = not yet.
    last_pl_send: Option<crate::BootTime>,
    /// The PL the governor currently wants; `None` = never touch `0xCA`/`0xCB`.
    pl_current: Option<PowerLimits>,
    /// The VR/die envelope loop's current cap in W (`pl_per_tier` mode); `None` = not yet.
    pl_env_w: Option<u8>,
    /// The continuous fan's current duty in percent (`fan_continuous` mode).
    fan_duty: u8,
    /// The continuous fan PI controller's integral term, in hundredths of a duty-percent. Owned
    /// here so `fan_duty` stays a pure function; reset with `fan_duty` on release.
    fan_integral: i32,
    /// True when the fan's `_FSL` ownership is UNKNOWN: at process start, after an executor
    /// reconnect, and on re-entering `sv` mode. The EC keeps `_FSL` across an executor restart
    /// while the executor's claim resets to `auto` (server.rs), so "fan_duty == 0" does NOT
    /// mean "released" -- a duty-0 tick must then send one explicit release.
    /// Measured consequence without this: `systemctl restart sv-hw` left the fan spinning at
    /// the old duty forever, because the fresh governor believed it had already released.
    fan_release_pending: bool,
    /// Whether the EC skin readings may be trusted this tick, and why they may not
    /// (SKIN-THERMAL §9.1): one-way voting with a recovery dwell.
    skin_trust: crate::SkinTrust,
    /// When the loop last evaluated; `None` = not yet.
    last_pl_step: Option<crate::BootTime>,
    pending_resume: bool,
    daemon_down: bool,
    sensor_down: bool,
    checked: bool,
    last_fp: Option<String>,
    /// The user's tier (policy preset), read from `config.intent_file` each tick (TASKS T3).
    intent: Spp,
    /// The last classified tier read, so a steady file is not re-decided and an invalid one
    /// warns once (round 22).
    last_tier: Option<(crate::PolicySource, Option<Spp>, Option<String>)>,
    /// The effective tier last journalled (SV-TASKS §7.2): `intent` on AC, but power-saver on
    /// battery, where the OS lever is forced to `power`. Only for the journal -- the policy
    /// itself reads `intent`.
    last_effective: Option<Spp>,
    /// The control mode (TASKS A), read from `config.mode_file` each tick.
    mode: ControlMode,
    /// The last classified control read, so a steady file is not re-decided and an invalid one
    /// warns once (round 22).
    last_control: Option<(crate::PolicySource, Option<ControlMode>, Option<String>)>,
    /// The last manual-marker classification, so an invalid marker warns once.
    last_manual: Option<crate::ManualFan>,
    /// Whether a valid current-boot marker owns the fan this tick.
    manual_active: bool,
    /// Round 26 S13: the AC state read ONCE per tick, shared by the PL envelope, the battery
    /// cap and the effective-tier journal (it used to be re-read 2-3 times per tick).
    battery_now: Option<bool>,
    /// Round 27 S7: consecutive refused fan writes, and when the last attempt was made, so a
    /// permanently refusing executor cannot become a 5 s EC write + WARN storm.
    fan_refused: u8,
    last_fan_attempt: Option<crate::BootTime>,
    /// After 3 refusals the loop leaves the fan to the EC curve until this BOOTTIME, then
    /// tries again (bounded fallback, not a permanent give-up).
    fan_fallback_until: Option<crate::BootTime>,
    /// TASKS S3 (N1): the bootstrap point whose deferral (the continuous fan owns the fan) has
    /// already been journalled, so a point pending for minutes is reported once, not every 5 s.
    last_deferred_boot: Option<u64>,
    /// True while `system` mode has released everything and is dormant (no writes).
    dormant: bool,
    /// The last COMPLETE `(CEFM, EPLE)` pair read from the EC, for the external-writer drift
    /// check (OWNERSHIP.md §2.4). `None` = nothing complete read yet; a partial read leaves the
    /// previous pair in place (TASKS S4).
    last_firmware: Option<(String, String)>,
    /// The fan source last published, so the state file is rewritten only when it changes
    /// (2026-11-07 R2).
    last_fan_source: Option<crate::FanSource>,
    /// When it was last published: the file also carries a freshness stamp (TASKS S9), so it
    /// is refreshed on a slow heartbeat even when the value does not change.
    last_fan_source_at: Option<crate::BootTime>,
    /// `mode=system` hand-back: whether the fan release / PL clear actually landed, so a
    /// refusal is retried on the cool heartbeat until both succeed (TASKS S1).
    system_fan_released: bool,
    system_pl_released: bool,
    /// When the hand-back was last attempted; this is what bounds the retry rate so a
    /// permanently refusing executor cannot become a per-tick write storm (TASKS S1).
    last_system_release: Option<crate::BootTime>,
    /// TASKS S4: whether the sensor-loss fail-safe (cool curve + PL release) landed, and when
    /// it was last attempted, so a refusal is retried on the cool heartbeat rather than per
    /// tick.
    sensor_cool_ok: bool,
    last_sensor_cool: Option<crate::BootTime>,
    /// Whether the last durable-curve pin failed; a failure is retried on the cool heartbeat
    /// rather than skipped until the firmware drifts (TASKS S2).
    pin_failed: bool,
    /// When the durable curve was last pinned or attempted, for the same retry bound.
    last_pin_attempt: Option<crate::BootTime>,
    /// When a FAILED reconcile was last attempted (TASKS S3). A permanently refusing action
    /// (e.g. a BIOS where `SEPL` answers `AE_NOT_FOUND`) must not become a per-tick EC write
    /// storm: the retry is bounded by `RETRY_BACKOFF_S`, independent of the heartbeat.
    last_reconcile_attempt: crate::BootTime,
    /// The last heartbeat write error, so a broken beacon is named once instead of being
    /// swallowed (TASKS S6). `None` = the last write worked (or there is no beacon).
    last_heartbeat_error: Option<String>,
    /// Whether the unreadable power-supply state has been reported (TASKS S8: `None` is
    /// treated as AC, never as a cap on battery, but the operator hears about it once).
    battery_unknown: bool,
}

impl<C: Clock, T: TempSource, H: HwClient, J: Journal, Hs: Host> std::fmt::Debug
    for Daemon<C, T, H, J, Hs>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("config", &self.config)
            .field("ledger", &self.gov.ledger)
            .field("pending_resume", &self.pending_resume)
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
        Self {
            clock,
            temps,
            hw,
            journal,
            host,
            gov: Governor::new(start, desired, config.params.clone()),
            config,
            last_tick: None,
            last_reassert: start,
            last_pl_send: None,
            pl_current,
            pl_env_w: None,
            fan_duty: 0,
            fan_integral: 0,
            // A fresh process cannot know whether the EC still holds `_FSL` from a previous
            // executor's lifetime; start by assuming it does and release on the first duty-0 tick.
            fan_release_pending: true,
            skin_trust: crate::SkinTrust::new(),
            last_pl_step: None,
            pending_resume: false,
            daemon_down: false,
            sensor_down: false,
            checked: false,
            last_fp: None,
            intent: Spp::Balanced,
            last_tier: None,
            last_effective: None,
            mode: ControlMode::default(),
            last_control: None,
            last_manual: None,
            manual_active: false,
            battery_now: None,
            fan_refused: 0,
            last_fan_attempt: None,
            fan_fallback_until: None,
            last_deferred_boot: None,
            dormant: false,
            last_firmware: None,
            last_fan_source: None,
            last_fan_source_at: None,
            system_fan_released: false,
            system_pl_released: false,
            last_system_release: None,
            sensor_cool_ok: false,
            last_sensor_cool: None,
            pin_failed: false,
            last_pin_attempt: None,
            // Start one backoff in the past, so the first Apply is attempted immediately.
            last_reconcile_attempt: crate::BootTime(start.0.saturating_sub(RETRY_BACKOFF_S)),
            last_heartbeat_error: None,
            battery_unknown: false,
        }
    }

    /// Run until the clock asks us to stop (never, in production).
    pub fn run(&mut self) -> Result<(), DaemonError> {
        let retired = retired_suffix(&self.config.warnings);
        self.journal.event(&format!(
            "start: desired={} low={} gate={} hyst={}C interval={}s bootstrap={:?} pl={}{retired}",
            self.gov.ledger.desired,
            self.gov.params.low,
            self.gov
                .params
                .skin_gate_c
                .map_or("off".to_owned(), |g| format!("{g}C")),
            self.gov.params.skin_gate_hyst_c,
            self.gov.params.interval,
            self.gov.params.bootstrap_at,
            self.pl_limits().map_or("off".to_owned(), |l| l.to_string()),
        ));
        let mut ticks: u64 = 0;
        loop {
            if self.clock.should_stop() {
                break;
            }
            if let Some(max) = self.config.max_ticks {
                if ticks >= max {
                    break;
                }
            }

            let now = self.clock.boot_time();
            if let Some(last) = self.last_tick {
                let gap = now.saturating_since(last);
                if gap > self.gov.params.gap_reset {
                    self.journal.event(&format!(
                        "gap {gap}s > {}s (suspend/resume?), resetting cold timer",
                        self.gov.params.gap_reset
                    ));
                    self.gov.note_gap();
                    // A resume moves every sensor at once: restart the skin settle window so the
                    // transient is not judged as a sensor fault (SKIN-THERMAL §9.4-3).
                    self.skin_trust.note_gap(now);
                    // WAK->REFM may have overwritten 0x79 while we slept.
                    self.pending_resume = true;
                }
            }
            self.last_tick = Some(now);
            // Round 26 S13: one AC read per tick, shared by the battery cap, the PL envelope
            // and the effective-tier journal (it used to be re-read 2-3 times).
            self.battery_now = self.host.on_battery();

            // The user's tier is an INPUT to the single decision maker, not a second writer
            // (TASKS T3): read it here, and let `step_and_act` turn it into the governor's
            // own curve/limit choice.
            self.refresh_intent();
            self.refresh_mode();
            self.refresh_manual(now.0);
            self.note_effective_tier();

            // Liveness beacon for the external sentinel (§11.3(a)): touch it
            // every tick so a stale file means this process is hung, not merely
            // quiet. Best-effort — never let it disturb the control loop.
            self.touch_heartbeat(now);

            match self.temps.read() {
                None => {
                    let first = !self.sensor_down;
                    if first {
                        self.journal
                            .event("no temperature sensor; fail-safe cool + release");
                        self.sensor_down = true;
                    }
                    // TASKS S4: skipping the whole decision used to freeze the machine in
                    // whatever state it was in -- including quiet + 0 % duty, which is not a
                    // fail-safe. The loss itself is the emergency; act on it.
                    self.handle_sensor_loss(now, first);
                }
                Some(t) => {
                    if self.sensor_down {
                        self.journal.event("temperature sensor back");
                        self.sensor_down = false;
                        // A resume is the same shape: the world moved while we could not see
                        // it, so re-run the self-check and force one release/reconcile.
                        self.checked = false;
                        self.pending_resume = true;
                        self.fan_release_pending = true;
                        self.sensor_cool_ok = false;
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

            self.clock
                .sleep(Duration::from_secs(self.gov.params.interval));
            ticks += 1;
        }
        Ok(())
    }

    fn step_and_act(&mut self, t: i32, now: crate::BootTime) -> Result<(), DaemonError> {
        // Control mode (TASKS A): in `system` the governor is DORMANT -- it released the fan
        // and PL once on entry and now writes nothing, so the machine runs on the firmware /
        // PPD as if sv were not installed. EPP is likewise handed back by `sv-epp`.
        if self.mode == ControlMode::System {
            if !self.dormant {
                self.dormant = true;
                // The manual marker is the CLI's claim, not the EC's: entering `system` means the
                // governor stops driving, so leaving it behind would make `fan src manual` look
                // alive after the return to `sv` even though the fan was released (TASKS S1).
                self.clear_manual_marker();
                self.release_to_system(now, true, true, false);
            } else if self.system_release_pending() {
                // A refused release is retried on the cool heartbeat, NEVER per tick: `0x77` is
                // an EC write and a refusing executor must not see a 5 s storm (TASKS S1).
                let due = self
                    .last_system_release
                    .is_none_or(|last| now.saturating_since(last) >= self.gov.params.reassert_cool);
                if due {
                    self.journal
                        .event("mode=system: retrying the hand-back (fan/PL not confirmed)");
                    // TASKS S1b: a human who sets a speed while our release is still pending OWNS
                    // the fan. Releasing it here would silently override them AND leave the marker
                    // claiming a manual fan that no longer exists (`manual` + `_FSL=0` is a lie),
                    // so leave their half alone and keep retrying only the PL. The marker stays;
                    // switching back to `sv` finds `manual` and `_FSL` in agreement.
                    let manual = self.manual_active;
                    let fan = !self.system_fan_released && !manual;
                    // TASKS S1 (round 26): the hand-back's PL half starts with `Fsl(0)`
                    // (`platform::release_to_firmware_actions`), so retrying it while a human
                    // owns the fan would release their `_FSL` and leave the marker claiming a
                    // fan that no longer exists. Defer the PL half instead, and say so.
                    let pl = !self.system_pl_released && !manual;
                    if manual && !self.system_pl_released {
                        self.journal.event(
                            "mode=system: PL retry deferred while the manual fan owns the fan",
                        );
                    }
                    self.release_to_system(now, fan, pl, manual);
                }
            }
            return Ok(());
        }
        if self.dormant {
            self.dormant = false;
            // A resume is a re-entry to the loop: re-run the protocol self-check and rebind
            // the cold-boot schedule (the EC lifecycle may have moved while we were dormant).
            // `_FSL` is likewise unknowable after the release/absence window, so force one.
            self.fan_release_pending = true;
            self.checked = false;
            self.gov.ledger.bootstrap.reset(now);
            // The skin/die moved while dormant; judging the first tick against the old
            // last_skin/last_die could fake a freeze (2026-11-07 R3).
            self.skin_trust.note_gap(now);
            self.journal.event("mode=sv: resuming the closed loop");
        }
        // §10③: ONE aligned snapshot per tick (a status + a state), so the trust vote, the
        // curve decision, the reconcile and the PL/fan loops all read the same instant.
        let Some(telemetry) = self.hw.telemetry() else {
            if !self.daemon_down {
                self.journal.event("daemon unreachable; will keep retrying");
                self.daemon_down = true;
            }
            return Ok(());
        };
        if self.daemon_down {
            self.journal.event("daemon reachable again");
            self.daemon_down = false;
            // The executor restarted: its claim is back to bare `auto`, but the EC registers
            // (including `_FSL`) survived. Our recorded duty is no longer evidence of anything,
            // so force one release on the next duty-0 tick.
            self.fan_release_pending = true;
            self.fan_refused = 0;
            self.fan_fallback_until = None;
            self.checked = false; // re-run self-check after reconnect
                                  // Erratum B6: a reconnect means the executor (and thus the EC
                                  // lifecycle) restarted, so rebind the cold-boot schedule.
            self.gov.ledger.bootstrap.reset(now);
            // The vote reads a single snapshot; a reconnect is a fresh start, not a sensor
            // fault, so restart the settle window (§9.1/§9.4).
            self.skin_trust.note_gap(now);
        }
        let (skin1, skin2) = (telemetry.skin1, telemetry.skin2);
        let power_w = telemetry.power_watts;
        let vr = telemetry.vr_c;
        // OWNERSHIP.md §2.4: the firmware re-derives CEFM/EPLE on every WAK/SEFM/SEPL, so a
        // change from the last tick means an external writer (platform_profile/PPD) or a wake
        // moved the policy layer. Pin CEFM=0 and force a reconcile the SAME tick, bounding that
        // writer's masking window to <= 1 interval (not <= pl_reassert's 60 s).
        // A failed `state` read leaves the AML map unknown (§7.1 #1): treat it as UNKNOWN,
        // never as "moved", so a transient read error cannot force a spurious re-pin.
        //
        // TASKS S4: the same holds for a SINGLE failed register. `state_from_readings` omits
        // only the key that failed, so requiring BOTH CEFM and EPLE here is what keeps a
        // one-register hiccup from looking like an external writer moved the policy.
        let firmware = telemetry.aml.as_ref().and_then(|aml| {
            let cefm = aml.get("CEFM").cloned();
            let eple = aml.get("EPLE").cloned();
            match (cefm, eple) {
                (Some(cefm), Some(eple)) => Some((cefm, eple)),
                _ => None,
            }
        });
        let mut pin_now = false;
        let mut firmware_drift = false;
        if let Some(cur) = firmware {
            firmware_drift = self.last_firmware.as_ref().is_some_and(|prev| *prev != cur);
            if firmware_drift {
                self.journal.event(&format!(
                    "firmware policy moved (CEFM={:?} EPLE={:?}); re-pinning and reconciling",
                    cur.0, cur.1
                ));
            }
            // Pin on the first KNOWN tick and on any drift. Only a DRIFT forces the reconcile:
            // at startup the cold-boot bootstrap already re-applies the curve, and a forced
            // re-assert there would double the write in a steady state.
            pin_now = self.last_firmware.is_none() || firmware_drift;
            self.last_firmware = Some(cur);
        }
        // A pin that was REFUSED is retried on the cool heartbeat (TASKS S2). Advancing
        // `last_firmware` above must not turn one refusal into "never pinned": the retry is
        // throttled by the attempt time, so it is neither per-tick nor silent.
        if self.pin_failed
            && !pin_now
            && self
                .last_pin_attempt
                .is_none_or(|last| now.saturating_since(last) >= self.gov.params.reassert_cool)
        {
            pin_now = true;
        }
        if pin_now {
            self.pin_durable_curve(now);
        }
        // The source is an OBSERVATION, not a control input (2026-11-07 R2): the executor's
        // claim cannot tell a continuous-fan duty from a manual `set-fan-speed`, so the
        // governor publishes what it knows for `sv status` and the soak evidence.
        let claim = telemetry.status.fan.as_str();
        // H3: a manual `fan-speed` with the same number as our continuous duty is
        // indistinguishable from our own claim, so the CLI leaves a marker. The governor only
        // reads it (the file lives on `/`, which `ProtectSystem=strict` keeps read-only here).
        let manual = self.manual_active;
        // TASKS S4 (round 26): an external writer (`sv fan-profile`, `sv pl --clear/--reset`,
        // a raw client) releases `_FSL` without telling us; the claim moves to `auto:*` while
        // our recorded duty still says we own the fan. Treat the claim as fact, drop the stale
        // duty and let this tick re-acquire -- otherwise the continuous loop idles until the
        // duty happens to change. Key on the CLAIM, not `fan_source`: the classifier also
        // requires `!release_pending`, which a refused release leaves false.
        if self.config.fan_continuous && !self.manual_active && self.fan_duty > 0 {
            let own_claim = claim
                .strip_prefix("override:")
                .and_then(|raw| raw.parse::<u8>().ok())
                == Some(self.fan_duty);
            // Round 27 S7: while our own write is being refused, the claim returning to
            // `auto` is OUR doing, not an external release -- keep the audit honest.
            if !own_claim && self.fan_refused == 0 {
                self.journal.event(&format!(
                    "claim no longer matches our duty ({claim}); re-acquiring the fan"
                ));
                self.fan_release_pending = true;
                self.fan_duty = 0;
                self.fan_integral = 0;
            }
        }
        let fan_source = crate::classify_fan_source(
            self.config.fan_continuous,
            self.fan_release_pending,
            self.fan_duty,
            claim,
            manual,
        );
        self.publish_fan_source(fan_source, now);
        let skin_sample = crate::SkinSample {
            skin1,
            skin2,
            die_c: Some(t),
            vr_c: vr,
            power_w,
            fan_duty_pct: (fan_source == crate::FanSource::Continuous)
                .then_some(f64::from(self.fan_duty)),
            fan_source: Some(fan_source),
        };
        let was_trusted = self.skin_trust.trusted();
        let trusted = self.skin_trust.step(&skin_sample, now);
        if trusted != was_trusted {
            if trusted {
                self.journal
                    .event("skin trust restored: back on the measured skin path");
            } else {
                // The die-envelope fallback only exists when `skin_trust` is enabled; saying
                // "driving the fan from the die envelope" with the vote off was a lie
                // (2026-11-07 R5).
                let reason = self.skin_trust.reason();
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
        // conservative die-based estimate (L1) -- computed once so the two can never drift apart.
        let envelope_skin = envelope.then(|| crate::skin_hi_c(t, power_w));
        // §10②: the CURVE must read this VALIDATED value, never the raw reading -- a stuck-low
        // sensor must not be able to release the fan to the eco curve.
        let skin_control = envelope_skin.or_else(|| skin_sample.skin_max());
        // v2.0.6: the continuous FAN takes the RAW skin (sub-degree resolution); the curve above
        // still reads the validated value. The rounded integer put the fan's release edge at
        // `target - 1.5` and self-locked the loop -- see `fan_duty` / `fan_release_bleed_centi_pct`.
        let skin_for_fan = match envelope_skin {
            Some(hi) => Some(hi as f32),
            None => telemetry.skin_raw_c,
        };

        let prev = self.gov.ledger.desired;
        // Skin-first: safety branches pin Cool; otherwise the red line + hysteresis decide, and
        // a released curve is Quiet. §10②: decide on the TRUST-VALIDATED skin, not the raw
        // sensor reading.
        let skin = skin_control;
        let inputs = crate::SkinInputs {
            skin_c: skin,
            die_c: Some(t),
        };
        let want_raw = crate::skin_desired(
            inputs,
            self.gov.params.die_reflex_c,
            self.gov.params.skin_gate_c,
            self.gov.params.skin_gate_hyst_c,
            prev,
        );
        // While the skin is untrusted we cannot confirm the surface is cool, so the curve
        // fails SAFE to cool -- never release to the eco curve on a reading we rejected.
        let want = if envelope { Curve::Cool } else { want_raw };
        if want != prev {
            self.journal.event(&format!(
                "skin-first: skin={skin:?}C die={t}C trusted={trusted}: {prev} -> {want}"
            ));
        }
        self.gov.ledger.desired = want;
        let value = telemetry.status;

        let fp = status_fingerprint(&value);
        if !self.checked || self.last_fp.as_deref() != Some(fp.as_str()) {
            self.preflight(&value)?;
            self.checked = true;
            self.last_fp = Some(fp);
        }

        let cur = parse_observed(&value);
        // TASKS S3 (N1): a positive `override:<n>` can be OUR OWN continuous duty. It is not a
        // human takeover, so it must not consume a bootstrap point (and must not be journalled
        // as "manual override"). Key on the CLAIM and our recorded duty -- NOT on
        // `FanSource::Continuous`, which also requires `!release_pending` and would miss a
        // refused release. The point stays pending; once the fan is released the claim becomes
        // `auto`/`override:0` and the catch-up write happens then.
        let own_duty = self.config.fan_continuous
            && !self.manual_active
            && self.fan_duty > 0
            && value.fan == format!("override:{}", self.fan_duty);
        let boot = match self.gov.due_bootstrap(now) {
            Some(at) if own_duty => {
                if self.last_deferred_boot != Some(at) {
                    self.journal.event(&format!(
                        "temp={t}C bootstrap@{at}s deferred: the continuous fan owns the fan \
                         (duty {}%)",
                        self.fan_duty
                    ));
                    self.last_deferred_boot = Some(at);
                }
                None
            }
            other => {
                self.last_deferred_boot = None;
                other
            }
        };
        let periodic =
            now.saturating_since(self.last_reassert) >= self.gov.reassert_period(Some(t));
        let external = self.pending_resume || periodic || firmware_drift;
        let desired = self.gov.ledger.desired;
        let (verdict, disposition) = plan_action(cur, desired, boot, external);
        let applied = self.execute(cur, t, verdict, disposition, now);
        if applied {
            self.pending_resume = false;
            self.last_reassert = now;
        }

        let mut pl_moved = false;

        // VR/die envelope loop (SKIN-THERMAL §12.1-4): the tier's envelope is the CEILING and
        // VR/die pull it down. The fan cannot move VR, so PL is its only actuator (§10.5). It
        // shares `pl_step_interval` -- VR follows power fast, unlike the skin's ~137 s mass.
        if self.config.pl_per_tier {
            let step_due = self
                .last_pl_step
                .is_none_or(|last| now.saturating_since(last) >= self.gov.params.pl_step_interval);
            if step_due {
                // §10①: the ceiling is what we may ACTUALLY command, so the loop's state and
                // its journal equal the applied PL on battery (never a 20 W claim over 10 W).
                let ceiling = self.effective_pl_ceiling();
                let current = self.pl_env_w.unwrap_or(ceiling);
                // 3 W is the executor's safe envelope floor.
                let after_vr = crate::pl_envelope_step(ceiling, current, vr, Some(t), 3);
                // §12.1-4: the fan is the skin's actuator, so PL's skin role is a single hard
                // backstop at the line, not a controller. A rejected (untrusted) skin passes
                // through -- the VR/die envelope is the fail-safe there.
                let pl_skin = if envelope { None } else { skin_control };
                let next = crate::pl_skin_backstop(after_vr, pl_skin, 3);
                if next != current {
                    // §10④: report the APPLIED limits, not the internal envelope value.
                    let applied = self.applied_limits(next);
                    self.journal.event(&format!(
                        "temp={t}C vr={vr:?}C skin={pl_skin:?} pl env: {current}W -> {next}W \
                         (applied {applied})"
                    ));
                    pl_moved = true;
                }
                self.pl_env_w = Some(next);
                self.last_pl_step = Some(now);
            }
        }

        // Stage 2: the continuous fan (`0x77`). It takes the fan from the EC's curve, which is
        // why it is opt-in and why the sentinel must release it (measured: the EC HOLDS `_FSL`
        // if the writer dies). While `_FSL!=0` the curve writes are ignored, so the curve is the
        // release-state fallback -- and `duty=0` IS a release, which is exactly the idle state.
        if self.config.fan_continuous && !self.manual_active && !self.fan_fallback_active(now) {
            let cfg = crate::FanDutyCfg {
                duty_min: self.config.fan_duty_min,
                duty_max: self.config.fan_duty_max,
                target_c: self.config.fan_target_c,
                deadband_c: self.config.fan_deadband_c,
                kp_pct_c: self.config.fan_kp_pct_c,
                rate_pct: self.config.fan_rate_pct,
                die_target_c: self.config.fan_die_target_c,
                die_scale: self.config.fan_die_scale,
                ki_centi_pct_c: self.config.fan_ki_centi_pct_c,
                release_bleed_centi_pct: self.config.fan_release_bleed_centi_pct,
            };
            let skin = skin_for_fan;
            // Keep the previous integral so a write the EC REJECTS does not advance the loop's
            // state as if it had landed (see the outcome check below).
            let prev_integral = self.fan_integral;
            let out = crate::fan_duty(skin, Some(t), self.fan_duty, self.fan_integral, &cfg);
            self.fan_integral = out.integral_centi;
            let mut duty = out.duty;
            // One-way only BRIEFLY: while the skin is untrusted the fan is driven by the
            // die-based estimate, which is trustworthy evidence, so it must not be pinned at the
            // peak for the whole recovery window (2026-10-11: a false trip pinned 100% for five
            // minutes). Hold the peak for at most SKIN_LATCH_MAX_S.
            let latched = envelope
                && duty < self.fan_duty
                && self
                    .skin_trust
                    .untrusted_for(now)
                    .is_some_and(|s| s < crate::SKIN_LATCH_MAX_S);
            if latched {
                duty = self.fan_duty;
            }
            // OWNERSHIP.md §2.1: `_FSL` is the ownership token -- journal each acquire/release
            // so "who owns the fan, from when" is auditable rather than implicit state.
            if self.fan_duty == 0 && duty > 0 {
                self.journal.event(&format!(
                    "_FSL acquired: sv now owns the fan (duty 0% -> {duty}%)"
                ));
            } else if self.fan_duty > 0 && duty == 0 {
                self.journal
                    .event("_FSL released: the EC curve owns the fan again (duty -> 0%)");
            }
            // Overriding (duty>0): re-assert after any curve write, which RELEASES `_FSL`
            // (platform.rs) and would otherwise cancel the fan silently.
            // Releasing (duty==0): write at most ONCE. A per-tick `set-fan-speed 0` would flip
            // the executor's claim to `override:0` (parsed as Unknown), and the governor would
            // then reconcile -- rewriting the curve -- every tick, i.e. permanent EC churn.
            let force_release = duty == 0 && self.fan_release_pending;
            let needs_write = if duty > 0 {
                duty != self.fan_duty || applied
            } else {
                self.fan_duty != 0 || force_release
            };
            // Round 27 S7: a bounded retry. After a refusal, wait RETRY_BACKOFF_S before
            // trying again instead of writing every 5 s (a permanently refusing executor must
            // not become a WARN/write storm).
            let backing_off = self.fan_refused > 0
                && self
                    .last_fan_attempt
                    .is_some_and(|last| now.saturating_since(last) < RETRY_BACKOFF_S);
            if needs_write && !backing_off {
                // Shadow mode must cover the fan too: an ungated write here would seize `_FSL`
                // in a run the operator asked to be non-mutating (the curve and PL are gated).
                if self.config.dry_run {
                    self.journal.event(&format!(
                        "[dry-run] would set fan duty: {}% -> {duty}% (skin={skin:?} die={t} trusted={trusted})",
                        self.fan_duty
                    ));
                    self.fan_duty = duty;
                    self.fan_release_pending = false;
                } else {
                    let outcome = self.hw.set_fan_speed(duty);
                    for warning in &outcome.warnings {
                        self.journal.warn(warning);
                    }
                    if outcome.ok {
                        self.journal.event(&format!(
                            "fan duty: {}% -> {duty}% (skin={skin:?} die={t} trusted={trusted})",
                            self.fan_duty
                        ));
                        self.fan_duty = duty;
                        self.fan_release_pending = false;
                        self.fan_refused = 0;
                        self.fan_fallback_until = None;
                    } else {
                        // A refused write must NOT be recorded as applied: keep the last
                        // CONFIRMED duty and roll the integral back so the bounded retry
                        // recomputes instead of pretending it landed.
                        let first = self.fan_refused == 0;
                        self.fan_refused = self.fan_refused.saturating_add(1);
                        self.last_fan_attempt = Some(now);
                        self.fan_integral = prev_integral;
                        if first {
                            self.journal.warn(&format!(
                                "fan duty write {}% -> {duty}% was REFUSED; keeping {}% (bounded retry)",
                                self.fan_duty, self.fan_duty
                            ));
                        }
                        if self.fan_refused >= 3 {
                            // Fallback in the SAFE direction: hand the fan back to the EC
                            // curve (pinned cool), stop fighting the executor, and try again
                            // after one cool heartbeat.
                            self.journal.warn(
                                "fan writes refused 3 times; falling back to the EC curve (cool)",
                            );
                            // Round 28 S4: only a CONFIRMED curve write may clear the pending
                            // release. The fallback curve starts with `Fsl(0)`, so a success
                            // means the EC released `_FSL`; a failure leaves the old duty
                            // seized. Recording it as released anyway would make the next tick
                            // read our own stale `override:<old>` + duty 0 as `manual`.
                            self.fan_integral = 0;
                            self.fan_refused = 0;
                            self.fan_fallback_until = Some(crate::BootTime(
                                now.0.saturating_add(self.gov.params.reassert_cool),
                            ));
                            if self.apply(Curve::Cool, WriteCause::Reconcile).ok {
                                self.fan_duty = 0;
                                self.fan_release_pending = false;
                            } else {
                                self.fan_duty = 0;
                                self.fan_release_pending = true;
                                self.journal.warn(
                                    "fallback curve write failed; _FSL may still be held (the release stays pending)",
                                );
                            }
                        }
                    }
                }
            }
        }

        // Custom PL rides the curve's write events (they share their clobber
        // sources) *and* keeps a heartbeat of its own, because some clobbers are
        // invisible to the curve logic: `panafanpwrd-resume.service` re-applies
        // the profile on every wake regardless of how short the sleep was, and a
        // short s2idle cycle trips neither the resume-gap detector nor a claim
        // comparison. See `Params::pl_reassert`.
        if let Some(limits) = self.pl_limits() {
            let due = applied
                || pl_moved
                || self
                    .last_pl_send
                    .is_none_or(|last| now.saturating_since(last) >= self.gov.params.pl_reassert);
            if due {
                // Journal the decision (with its cause) before performing it: for a
                // write-only register, "why we wrote" is the only audit trail there is.
                let why = if applied {
                    "with curve write"
                } else {
                    "heartbeat"
                };
                let dry = if self.config.dry_run {
                    " [dry-run]"
                } else {
                    ""
                };
                self.journal
                    .event(&format!("temp={t}C pl={limits} ({why}){dry}"));
                self.reassert_pl(limits, now);
            }
        }
        Ok(())
    }

    fn execute(
        &mut self,
        cur: Observed,
        t: i32,
        verdict: Verdict,
        disposition: BootstrapDisposition,
        now: crate::BootTime,
    ) -> bool {
        match verdict {
            Verdict::Yield => {
                // A manual override consumes a pending bootstrap point without
                // re-issuing it later (A6); otherwise clearing the override
                // would trigger a surprise write at an arbitrary time.
                if let BootstrapDisposition::Consumed(at) = disposition {
                    self.journal.event(&format!(
                        "temp={t}C bootstrap@{at}s: manual override active, skipping"
                    ));
                    self.gov.ledger.bootstrap.mark_done(at);
                }
                false
            }
            Verdict::Noop => false,
            Verdict::Apply(desired) => {
                // TASKS S3: a failed reconcile is retried on a BACKOFF, not on the loop. The
                // heartbeat only advances on success, so without this gate one permanently
                // failing action (e.g. a BIOS where `SEPL` answers `AE_NOT_FOUND`) rewrites
                // `0x79` every 5 s forever. The attempt time is recorded whether it succeeds
                // or not, so a refusal cannot bypass the bound.
                if now.saturating_since(self.last_reconcile_attempt) < RETRY_BACKOFF_S {
                    return false;
                }
                self.last_reconcile_attempt = now;
                match disposition {
                    BootstrapDisposition::Attempt(at) => {
                        self.journal.event(&format!(
                            "temp={t}C bootstrap@{at}s: forcing desired={desired}"
                        ));
                        let outcome = self.apply(desired, WriteCause::Bootstrap);
                        if outcome.ok {
                            self.gov.ledger.bootstrap.mark_done(at);
                            true
                        } else {
                            self.journal.event(&format!(
                                "bootstrap@{at}s apply failed; will retry next loop"
                            ));
                            false
                        }
                    }
                    _ => {
                        self.journal.event(&format!(
                            "temp={t}C reconcile: cur={cur} -> desired={desired}"
                        ));
                        let outcome = self.apply(desired, WriteCause::Reconcile);
                        if !outcome.ok {
                            self.journal
                                .event("apply_profile failed (daemon not ready?)");
                        }
                        outcome.ok
                    }
                }
            }
            Verdict::Reassert(desired) => {
                // TASKS S3: the same bound as an apply. `last_reassert` only advances on
                // success, so a re-assert that keeps failing would otherwise be re-scheduled
                // by the very heartbeat it failed to satisfy -- the same per-tick storm.
                if now.saturating_since(self.last_reconcile_attempt) < RETRY_BACKOFF_S {
                    return false;
                }
                self.last_reconcile_attempt = now;
                let resume = self.pending_resume;
                let why = if resume {
                    "resume"
                } else {
                    "periodic re-assert"
                };
                let cause = if resume {
                    WriteCause::Resume
                } else {
                    WriteCause::Reassert
                };
                self.journal
                    .event(&format!("temp={t}C {why}: forcing desired={desired}"));
                let outcome = self.apply(desired, cause);
                if !outcome.ok {
                    self.journal
                        .event(&format!("{why}: apply failed; will retry next loop"));
                }
                outcome.ok
            }
        }
    }

    fn apply(&self, curve: Curve, cause: WriteCause) -> ApplyOutcome {
        if self.config.dry_run {
            self.journal
                .event(&format!("would apply {curve} (cause={cause})"));
            return ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            };
        }
        let outcome = self.hw.apply_profile(curve);
        for warning in &outcome.warnings {
            self.journal.warn(warning);
        }
        outcome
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
        if self.config.pl_per_tier {
            let w = self.pl_env_w.unwrap_or_else(|| self.intent.pl_envelope_w());
            Some(self.applied_limits(w))
        } else {
            self.pl_current
                .map(|l| battery_envelope(l, self.on_battery()))
        }
    }

    /// The `PowerLimits` the executor will ACTUALLY receive for an envelope value `w`
    /// (SKIN-THERMAL §9.3 + §12.1-7), so the loop's journal can report the applied value
    /// rather than the internal one (§10①/④).
    fn applied_limits(&self, w: u8) -> PowerLimits {
        crate::applied_pl_limits(w, self.on_battery())
    }

    /// The PL ceiling the loop may actually command this tick: the tier envelope, capped by the
    /// battery when on battery, so the loop's state never exceeds the applied PL (§10①).
    fn effective_pl_ceiling(&self) -> u8 {
        crate::pl_loop_ceiling(self.intent.pl_envelope_w(), self.on_battery())
    }

    /// Whether the machine is on battery (TASKS T8 / SKIN-THERMAL §12.1-7).
    ///
    /// Best-effort: unreadable sysfs is treated as AC so the cap is not applied on unknown
    /// state (the safe default is the firmware's own limit, which is what we started from).
    fn on_battery(&self) -> bool {
        self.battery_now.unwrap_or(false)
    }

    /// Whether the loop is in the post-refusal fallback window (round 27 S7).
    fn fan_fallback_active(&self, now: crate::BootTime) -> bool {
        self.fan_fallback_until.is_some_and(|until| now < until)
    }

    /// Publish the fan source for `sv status` / the soak sampler (2026-11-07 R2).
    ///
    /// Best-effort observation: a failed write is journalled but never stops the loop. The
    /// file lives under `/run` (already writable by `sv.service`; no sandbox change), is
    /// written atomically with the policy-file helper (no symlink follow, 0644), and carries
    /// the boot time so a reader can reject a file from an earlier boot.
    fn publish_fan_source(&mut self, source: crate::FanSource, now: crate::BootTime) {
        // TASKS S5: a dry run must not touch this file. It is the soak sampler's evidence, so
        // a shadow run writing `released` would be indistinguishable from a live hand-back.
        if self.config.dry_run {
            return;
        }
        // TASKS S9: a reader treats a source older than FAN_SOURCE_MAX_AGE_S as `unknown`, so
        // an unchanged value still needs its stamp refreshed -- otherwise a healthy idle
        // governor would look dead after three minutes.
        let changed = self.last_fan_source != Some(source);
        let due = self
            .last_fan_source_at
            .is_none_or(|at| now.saturating_since(at) >= crate::FAN_SOURCE_REFRESH_S);
        if !changed && !due {
            return;
        }
        self.last_fan_source = Some(source);
        self.last_fan_source_at = Some(now);
        if let Err(err) = self.host.write_fan_source(source.as_str(), now.0) {
            self.journal
                .warn(&format!("cannot publish fan source: {err}"));
        }
    }

    /// Pin the durable fan policy to `CEFM=0` (OWNERSHIP.md §2.3), so the firmware re-derives
    /// `0x79` to the safe `cool` curve on any `WAK`/`SEFM`. Best-effort: a refusal is journalled,
    /// not fatal -- the closed loop still runs on its own curve writes -- but it is remembered
    /// (`pin_failed`) so the caller retries on the cool heartbeat (TASKS S2).
    fn pin_durable_curve(&mut self, now: crate::BootTime) {
        self.last_pin_attempt = Some(now);
        if self.config.dry_run {
            self.journal
                .event("[dry-run] would pin CEFM=0 (durable cool)");
            return;
        }
        let outcome = self.hw.pin_durable_curve();
        for warning in &outcome.warnings {
            self.journal.warn(warning);
        }
        if outcome.ok {
            self.pin_failed = false;
            self.journal.event("durable curve pinned: CEFM=0 (ok=true)");
        } else {
            self.pin_failed = true;
            self.journal.event(&format!(
                "pin_failed: CEFM=0 was refused (ok=false); retrying in {}s",
                self.gov.params.reassert_cool
            ));
        }
    }

    /// Send custom PL, honouring dry-run, and remember the attempt.
    ///
    /// The **attempt** is what is recorded, not the success: the heartbeat bounds
    /// the request rate, so a permanently-refusing executor (unpatched, or a
    /// config the operator got wrong) cannot become a 5 s retry storm. A refusal
    /// is journalled but never fatal — the worst case is the firmware's own
    /// limit, which is where we started from.
    fn reassert_pl(&mut self, limits: PowerLimits, now: crate::BootTime) {
        self.last_pl_send = Some(now);
        if self.config.dry_run {
            return;
        }
        let outcome = self.hw.set_power_limits(limits);
        for warning in &outcome.warnings {
            self.journal.warn(warning);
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
        // TASKS S5: a dry run must not forge liveness. A shadow process that writes the beacon
        // makes the sentinel believe a real governor is alive.
        if self.config.dry_run {
            return;
        }
        // TASKS S6: a beacon that cannot be written used to fail silently, and the only
        // symptom was the sentinel restarting a healthy governor 150 s later with no journal
        // entry. Name the FIRST failure of a run; a persisting broken path stays quiet so the
        // log does not fill, and a recovery clears the record for the next one.
        match self.host.heartbeat(now.0) {
            Ok(()) => self.last_heartbeat_error = None,
            Err(err) => {
                if self.last_heartbeat_error.as_deref() != Some(err.as_str()) {
                    self.journal.warn(&format!("heartbeat write failed: {err}"));
                    self.last_heartbeat_error = Some(err);
                }
            }
        }
    }

    /// Refresh the manual-marker truth table once per tick (round 22 S4).
    ///
    /// Only a marker from the current boot counts. An empty/malformed/unreadable marker is
    /// **not** manual: the governor keeps owning the fan (heat-safe) and says so once. Doing
    /// this every tick (not only where the fan is written) also covers `system` mode, where the
    /// invalid marker would otherwise never be noticed.
    fn refresh_manual(&mut self, now: u64) {
        let read = self.host.manual_fan(now);
        if self.last_manual.as_ref() != Some(&read) {
            if let crate::ManualFan::Invalid(reason) = &read {
                self.journal.warn(&format!(
                    "manual-fan marker invalid ({reason}); the governor keeps the fan"
                ));
            }
            self.last_manual = Some(read.clone());
        }
        let active = read.is_active();
        // TASKS S2: the human released the fan (`fan-speed 0`, `fan-profile`, `restore`, or a
        // marker that stopped being valid). While the marker owned the fan the loop wrote
        // nothing, so our duty and integral are stale -- discard them and force one explicit
        // `_FSL` re-acquire instead of trusting "duty == 0 means released".
        if self.manual_active && !active {
            self.fan_release_pending = true;
            self.fan_duty = 0;
            self.fan_integral = 0;
            self.fan_refused = 0;
            self.fan_fallback_until = None;
        }
        self.manual_active = active;
    }

    /// Read the control mode from the mode file (TASKS A), three-state (round 22).
    ///
    /// Missing means the normal default (`system`); invalid means `system` **and one warning**
    /// (the safe direction, without pretending the bad file said something). A valid file
    /// takes effect as before. The classification is deduplicated, so a steady or persistently
    /// broken file costs nothing after its first tick.
    fn refresh_mode(&mut self) {
        let read = crate::classify_control(self.host.read_mode());
        let signature = (read.source, read.value, read.error.clone());
        if self.last_control.as_ref() == Some(&signature) {
            return;
        }
        self.last_control = Some(signature);
        let previous = self.mode;
        match read.source {
            crate::PolicySource::Invalid => {
                self.mode = ControlMode::System;
                if previous != ControlMode::System {
                    self.journal.event("mode: system");
                }
                if let Some(error) = &read.error {
                    self.journal
                        .warn(&format!("{error}; driving system mode (fail-safe)"));
                }
            }
            crate::PolicySource::Missing => {
                self.mode = ControlMode::System;
                if previous != ControlMode::System {
                    self.journal.event("mode: system (default; no mode file)");
                }
            }
            crate::PolicySource::File => {
                self.mode = read.effective();
                if self.mode != previous {
                    self.journal.event(&format!("mode: {}", self.mode.name()));
                }
            }
        }
    }

    /// Hand the fan and PL back to the firmware (TASKS A: entering `system` mode).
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
        self.last_system_release = Some(now);
        if self.config.dry_run {
            // Nothing is written, so no EC state can be confirmed and no source may be
            // published (TASKS S5: a shadow run must not rewrite the soak evidence).
            self.system_fan_released = true;
            self.system_pl_released = true;
            self.journal.event(
                "[dry-run] would release the fan and the PL; EPP handback requested (sv-epp applies)",
            );
            return;
        }
        if release_fan {
            let fan = self.hw.set_fan_speed(0);
            for warning in &fan.warnings {
                self.journal.warn(warning);
            }
            if fan.ok {
                self.fan_duty = 0;
                self.fan_integral = 0;
                self.fan_release_pending = false;
                self.system_fan_released = true;
            } else {
                // The release did NOT land: keep what we believe the EC holds (so re-entering
                // `sv` mode releases it) instead of recording a free fan that is still
                // overridden.
                self.journal.warn(
                    "fan release was REFUSED; the EC may still hold _FSL -- will retry on the cool heartbeat",
                );
                self.fan_release_pending = true;
                self.system_fan_released = false;
            }
        }
        if release_pl {
            // TASKS S1: hand the registers back with the durable curve, never the idle
            // `quiet` the governor happened to be pinning -- a crash/hand-back must not
            // leave the machine hotter than the fail-safe baseline.
            let pl = self.hw.clear_power_limits(Some(Curve::Cool));
            for warning in &pl.warnings {
                self.journal.warn(warning);
            }
            self.system_pl_released = pl.ok;
        }
        let fan_note = if manual_fan {
            "manual (left alone)"
        } else if self.system_fan_released {
            "released"
        } else {
            "pending"
        };
        let pl_note = if manual_fan && !release_pl {
            "deferred (manual fan owns the fan)"
        } else if self.system_pl_released {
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
        let source = if manual_fan {
            crate::FanSource::Manual
        } else if self.system_fan_released {
            crate::FanSource::Ec
        } else {
            crate::FanSource::Released
        };
        self.publish_fan_source(source, now);
    }

    /// Whether the `system` hand-back still has an unconfirmed half (TASKS S1).
    fn system_release_pending(&self) -> bool {
        !self.system_fan_released || !self.system_pl_released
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
        if self.mode == ControlMode::System {
            if !self.dormant {
                self.dormant = true;
                self.clear_manual_marker();
                self.release_to_system(now, true, true, false);
            } else if self.system_release_pending() {
                let due = self
                    .last_system_release
                    .is_none_or(|last| now.saturating_since(last) >= self.gov.params.reassert_cool);
                if due {
                    let manual = self.manual_active;
                    let fan = !self.system_fan_released && !manual;
                    // TASKS S1 (round 26): the hand-back's PL half starts with `Fsl(0)`
                    // (`platform::release_to_firmware_actions`), so retrying it while a human
                    // owns the fan would release their `_FSL` and leave the marker claiming a
                    // fan that no longer exists. Defer the PL half instead, and say so.
                    let pl = !self.system_pl_released && !manual;
                    if manual && !self.system_pl_released {
                        self.journal.event(
                            "mode=system: PL retry deferred while the manual fan owns the fan",
                        );
                    }
                    self.release_to_system(now, fan, pl, manual);
                }
            }
            return;
        }
        if self.sensor_cool_ok {
            return;
        }
        let due = first
            || self
                .last_sensor_cool
                .is_none_or(|last| now.saturating_since(last) >= self.gov.params.reassert_cool);
        if !due {
            return;
        }
        self.last_sensor_cool = Some(now);
        if self.config.dry_run {
            self.journal
                .event("[dry-run] sensor lost: fail-safe cool + release (nothing written)");
            return;
        }
        let curve = self.hw.apply_profile(Curve::Cool);
        for warning in &curve.warnings {
            self.journal.warn(warning);
        }
        let pl = self.hw.clear_power_limits(Some(Curve::Cool));
        for warning in &pl.warnings {
            self.journal.warn(warning);
        }
        if curve.ok && pl.ok {
            self.fan_duty = 0;
            self.fan_integral = 0;
            self.fan_release_pending = false;
            self.sensor_cool_ok = true;
            self.journal.event("sensor lost: fail-safe cool + release");
            self.publish_fan_source(crate::FanSource::Ec, now);
        } else {
            // Truthful pending state: the release may not have landed, so the fan source
            // cannot claim the EC owns it. Retried on the cool heartbeat.
            self.fan_release_pending = true;
            self.journal.warn(
                "sensor lost: fail-safe cool + release was REFUSED; retrying on the cool heartbeat",
            );
            self.publish_fan_source(crate::FanSource::Released, now);
        }
    }

    /// Drop the CLI's manual-fan marker on entering `system` (TASKS S1).
    ///
    /// Best-effort: a failure is a warning, never a reason to leave the dormant state. Both
    /// the CLI and the tray only write the mode file, so doing this here covers both paths.
    /// A dry run touches no state at all, not even this local marker (TASKS S1b).
    fn clear_manual_marker(&self) {
        if self.config.dry_run {
            return;
        }
        if let Err(err) = self.host.clear_manual_fan() {
            self.journal
                .warn(&format!("cannot clear the manual-fan marker: {err}"));
        }
    }

    /// Read the user's tier from the intent file (TASKS T3), three-state (round 22).
    ///
    /// Missing now means "go back to the default `balanced`" (it used to keep the previous
    /// tier), journalled once as `intent: balanced (default)`. Invalid does the same and warns
    /// once. A valid file keeps the old transition-only logging.
    fn refresh_intent(&mut self) {
        let read = crate::classify_tier(self.host.read_intent());
        let signature = (read.source, read.value, read.error.clone());
        if self.last_tier.as_ref() == Some(&signature) {
            return;
        }
        self.last_tier = Some(signature);
        match read.source {
            crate::PolicySource::Missing => {
                self.intent = Spp::Balanced;
                self.journal.event("intent: balanced (default)");
            }
            crate::PolicySource::Invalid => {
                self.intent = Spp::Balanced;
                if let Some(error) = &read.error {
                    self.journal
                        .warn(&format!("{error}; using balanced (default)"));
                }
            }
            crate::PolicySource::File => {
                let tier = read.effective();
                if tier != self.intent {
                    self.intent = tier;
                    self.journal.event(&format!("intent: {tier}"));
                }
            }
        }
    }

    /// Journal the effective tier (SV-TASKS §7.2): the tier whose OS lever (EPP/turbo) is
    /// actually in force. On AC it is the user's tier; on battery the OS lever is forced to
    /// `no_turbo=1` + `epp=power`, so the effective tier is power-saver. Journalled on
    /// transitions only, so the log tells the truth on a plug/unplug without repeating every
    /// tick. Display/journal only -- the policy itself still reads `self.intent`.
    fn note_effective_tier(&mut self) {
        let battery = self.battery_now;
        if battery.is_none() && !self.battery_unknown {
            self.battery_unknown = true;
            self.journal.warn(
                "power-supply state unreadable; assuming AC (the battery cap is NOT applied)",
            );
        }
        let effective = crate::effective_tier(self.intent, battery.unwrap_or(false), self.mode);
        if self.last_effective == Some(effective) {
            return;
        }
        self.last_effective = Some(effective);
        if effective != self.intent {
            let why = if self.mode == crate::ControlMode::System {
                "mode=system: EPP is handed back to PPD (balance_performance)"
            } else {
                "on battery; the OS lever is forced to the power-saver personality"
            };
            self.journal.event(&format!(
                "effective tier: {effective} (user {} -- {why})",
                self.intent
            ));
        } else {
            self.journal.event(&format!("effective tier: {effective}"));
        }
    }

    fn preflight(&self, value: &StatusView) -> Result<(), DaemonError> {
        if let Err(why) = check_protocol(value) {
            self.journal.fatal(&format!(
                "protocol check failed: {why} — refusing to drive the fan"
            ));
            return Err(DaemonError::Protocol(why));
        }
        let (covered, missing) = check_fan_profile_covers_profiles(value);
        if !covered {
            if missing.is_empty() {
                self.journal.warn(
                    "daemon exposes no profile_config; cannot confirm every profile sets \
                     fan_profile (0x79 is write-only, REFM can overwrite)",
                );
            } else {
                self.journal.warn(&format!(
                    "these power profiles have no fan_profile: {} — on a switch REFM overwrites \
                     EC 0x79 with the firmware default. The governor still re-asserts on the next \
                     profile change (state goes back to 'auto'), but set fan_profile on ALL \
                     profiles in /etc/sv-profiles.conf to keep the baseline pinned.",
                    missing.join(", ")
                ));
            }
        }
        Ok(())
    }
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
}
