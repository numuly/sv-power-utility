//! The governor main loop (DESIGN.md §4.2).
//!
//! This is a 1:1 port of the deployed Python `main()` loop, with the same
//! decisions and the same audit strings, but typed and with an injectable
//! clock/temperature/client/journal so the loop itself can be integration
//! tested offline (DESIGN.md §6 Phase 1/2, §7).

use crate::client::{ApplyOutcome, HwClient};
use crate::clock::Clock;
use crate::config::{GovernorConfig, Mode};
use crate::journal::Journal;
use crate::sensors;
use std::time::Duration;
use sv_core::{
    battery_envelope, pl_step, plan_action, tier_floor, BootstrapDisposition, Curve, Governor,
    Observed, PlControl, PowerLimits, Spp, Transition, Verdict, WriteCause,
};
use sv_ipc::observe::{
    check_fan_profile_covers_profiles, check_protocol, parse_observed, status_fingerprint,
    StatusView,
};

/// Temperature source (read-only).
pub trait TempSource: Send + Sync {
    fn read(&self) -> Option<i32>;
}

/// Production temperature source: the sysfs sensors.
#[derive(Clone, Copy, Debug, Default)]
pub struct SysfsTemps;

impl TempSource for SysfsTemps {
    fn read(&self) -> Option<i32> {
        sensors::read_temp_c()
    }
}

/// Fatal governor errors (anything else keeps retrying, fail-safe).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DaemonError {
    /// The daemon's status protocol no longer matches what we depend on.
    #[error("protocol check failed: {0}")]
    Protocol(String),
}

/// The governor.
pub struct Daemon<C: Clock, T: TempSource, H: HwClient, J: Journal> {
    clock: C,
    temps: T,
    hw: H,
    journal: J,
    config: GovernorConfig,
    gov: Governor,
    last_tick: Option<sv_core::BootTime>,
    last_reassert: sv_core::BootTime,
    /// When custom PL was last **attempted** (Stage A4); `None` = not yet.
    last_pl_send: Option<sv_core::BootTime>,
    /// Closed-loop PL control, if configured (Stage B).
    pl_control: Option<PlControl>,
    /// The PL the governor currently wants; `None` = never touch `0xCA`/`0xCB`.
    pl_current: Option<PowerLimits>,
    /// The VR/die envelope loop's current cap in W (`pl_per_tier` mode); `None` = not yet.
    pl_env_w: Option<u8>,
    /// The continuous fan's current duty in percent (`fan_continuous` mode).
    fan_duty: u8,
    /// Whether the EC skin readings may be trusted this tick, and why they may not
    /// (SKIN-THERMAL §9.1): one-way voting with a recovery dwell.
    skin_trust: sv_core::SkinTrust,
    /// When the loop last evaluated; `None` = not yet.
    last_pl_step: Option<sv_core::BootTime>,
    pending_resume: bool,
    daemon_down: bool,
    sensor_down: bool,
    checked: bool,
    last_fp: Option<String>,
    /// The user's tier (policy preset), read from `config.intent_file` each tick (TASKS T3).
    intent: Spp,
    /// The raw text last read from the intent file, so an unchanged file is not re-decided.
    intent_raw: Option<String>,
    /// The control mode (TASKS A), read from `config.mode_file` each tick.
    mode: Mode,
    /// The raw text last read from the mode file, so an unchanged file is not re-read.
    mode_raw: Option<String>,
    /// True while `system` mode has released everything and is dormant (no writes).
    dormant: bool,
}

impl<C: Clock, T: TempSource, H: HwClient, J: Journal> std::fmt::Debug for Daemon<C, T, H, J> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("config", &self.config)
            .field("ledger", &self.gov.ledger)
            .field("pending_resume", &self.pending_resume)
            .finish_non_exhaustive()
    }
}

impl<C: Clock, T: TempSource, H: HwClient, J: Journal> Daemon<C, T, H, J> {
    /// Build a governor. Reads the initial status once to seed `desired`
    /// (exactly like the Python `main()`), then is purely reactive.
    pub fn new(clock: C, temps: T, hw: H, journal: J, config: GovernorConfig) -> Self {
        let value = hw.status();
        let desired = value
            .as_ref()
            .map(parse_observed)
            .and_then(Observed::curve)
            .unwrap_or(Curve::Cool);
        let start = clock.boot_time();
        let pl_control = config.pl_control;
        // A fixed cap wins if both are somehow set; `GovernorConfig::validate` rejects
        // that combination, and this keeps a test-only config from misbehaving.
        let pl_current = match (config.pl_watts, pl_control) {
            (Some(watts), _) => PowerLimits::new(watts, watts).ok(),
            (None, Some(control)) => Some(PowerLimits::clamped(control.baseline_w)),
            (None, None) => None,
        };
        Self {
            clock,
            temps,
            hw,
            journal,
            gov: Governor::new(start, desired, config.params.clone()),
            config,
            last_tick: None,
            last_reassert: start,
            last_pl_send: None,
            pl_control,
            pl_current,
            pl_env_w: None,
            fan_duty: 0,
            skin_trust: sv_core::SkinTrust::new(),
            last_pl_step: None,
            pending_resume: false,
            daemon_down: false,
            sensor_down: false,
            checked: false,
            last_fp: None,
            intent: Spp::Balanced,
            intent_raw: None,
            mode: Mode::default(),
            mode_raw: None,
            dormant: false,
        }
    }

    /// Run until the clock asks us to stop (never, in production).
    pub fn run(&mut self) -> Result<(), DaemonError> {
        self.journal.event(&format!(
            "start: desired={} HIGH={} LOW={} RESET_BAND={} QUIET_HOLD={}s interval={}s bootstrap={:?} pl={} pl_loop={}",
            self.gov.ledger.desired,
            self.gov.params.high,
            self.gov.params.low,
            self.gov.params.reset_band,
            self.gov.params.quiet_hold,
            self.gov.params.interval,
            self.gov.params.bootstrap_at,
            self.pl_limits().map_or("off".to_owned(), |l| l.to_string()),
            self.pl_control.map_or("off".to_owned(), |c| format!(
                "{}C/deadband{}C/step{}W/baseline{}W/interval{}s",
                c.target_c, c.deadband_c, c.max_step_w, c.baseline_w, self.gov.params.pl_step_interval
            )),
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

            // The user's tier is an INPUT to the single decision maker, not a second writer
            // (TASKS T3): read it here, and let `step_and_act` turn it into the governor's
            // own curve/limit choice.
            self.refresh_intent();
            self.refresh_mode();

            // Liveness beacon for the external sentinel (§11.3(a)): touch it
            // every tick so a stale file means this process is hung, not merely
            // quiet. Best-effort — never let it disturb the control loop.
            self.touch_heartbeat(now);

            match self.temps.read() {
                None => {
                    if !self.sensor_down {
                        self.journal.event("no temperature sensor; skip");
                        self.sensor_down = true;
                    }
                }
                Some(t) => {
                    if self.sensor_down {
                        self.journal.event("temperature sensor back");
                        self.sensor_down = false;
                    }
                    self.step_and_act(t, now)?;
                }
            }

            self.clock
                .sleep(Duration::from_secs(self.gov.params.interval));
            ticks += 1;
        }
        Ok(())
    }

    fn step_and_act(&mut self, t: i32, now: sv_core::BootTime) -> Result<(), DaemonError> {
        // Control mode (TASKS A): in `system` the governor is DORMANT -- it released the fan
        // and PL once on entry and now writes nothing, so the machine runs on the firmware /
        // PPD as if sv were not installed. EPP is likewise handed back by `sv-epp`.
        if self.mode == Mode::System {
            if !self.dormant {
                self.dormant = true;
                self.release_to_system();
            }
            return Ok(());
        }
        if self.dormant {
            self.dormant = false;
            // A resume is a re-entry to the loop: re-run the protocol self-check and rebind
            // the cold-boot schedule (the EC lifecycle may have moved while we were dormant).
            self.checked = false;
            self.gov.ledger.bootstrap.reset(now);
            self.journal.event("mode=sv: resuming the closed loop");
        }
        // The skin-trust vote runs ONCE per tick, before the actuators, so the curve, the PL
        // margin term and the fan all read the SAME verdict (SKIN-THERMAL §9.1/§11.3).
        let (skin1, skin2) = self.hw.skins_c();
        let power_w = self.hw.power_watts_c();
        let vr = self.vr_c();
        let skin_sample = sv_core::SkinSample {
            skin1,
            skin2,
            die_c: Some(t),
            vr_c: vr,
            power_w,
        };
        let was_trusted = self.skin_trust.trusted();
        let trusted = self.skin_trust.step(&skin_sample, now);
        if trusted != was_trusted {
            if trusted {
                self.journal
                    .event("skin trust restored: back on the measured skin path");
            } else {
                self.journal.event(&format!(
                    "skin trust lost ({}): driving the fan from the die envelope",
                    self.skin_trust.reason()
                ));
            }
        }
        let envelope = self.config.skin_trust && !trusted;
        // The skin the actuators may use: the measured max when trusted, else the conservative
        // die-based estimate (L1). §10②: the CURVE must read this VALIDATED value, never the raw
        // reading -- a stuck-low sensor must not be able to release the fan to the eco curve.
        let skin_control = if envelope {
            Some(sv_core::skin_hi_c(t, power_w))
        } else {
            skin_sample.skin_max()
        };

        let prev = self.gov.ledger.desired;
        if self.gov.params.skin_first {
            // Skin-first: ONE priority-ordered rule for the one 1-bit actuator (risks R1/R4/R9)
            // -- die reflex > window high (cool) > window low (quiet after the dwell) > hold.
            // The band comes from the fan's measured swing, so the loop does not limit-cycle;
            // a missing skin reading fails SAFE to cool, never to quiet.
            let hard = self
                .gov
                .params
                .skin_gate_c
                .unwrap_or(sv_core::SKIN_HARD_LINE_C);
            // The window extends DOWNWARD from the hard line only, so its width is always the
            // swing-derived band -- a 1-bit actuator cannot hold a tight per-tier band.
            let quiet_bias = sv_core::ambient_quiet_bias(
                self.ambient_c(),
                self.gov.params.ambient_ref_c,
                self.gov.params.ambient_gain_pct,
            );
            let window = sv_core::SkinWindow::fixed(self.gov.params.skin_band_c, hard, quiet_bias);
            // §10②: decide on the TRUST-VALIDATED skin, not the raw sensor reading.
            let skin = skin_control;
            let inputs = sv_core::SkinInputs {
                skin_c: skin,
                die_c: Some(t),
                prev,
                cold_since: self.gov.ledger.cold_since,
                now,
            };
            let (want_raw, cold) = sv_core::skin_desired(
                window,
                inputs,
                self.gov.params.quiet_hold,
                self.gov.params.die_reflex_c,
            );
            // While the skin is untrusted we cannot confirm the surface is cool, so the curve
            // fails SAFE to cool -- never release to the eco curve on a reading we rejected.
            let want = if envelope { Curve::Cool } else { want_raw };
            if want != prev {
                self.journal.event(&format!(
                    "skin-first: skin={skin:?}C die={t}C trusted={trusted} window={}-{}: \
                     {prev} -> {want}",
                    window.low, window.high
                ));
            }
            self.gov.ledger.desired = want;
            self.gov.ledger.cold_since = cold;
        } else {
            // v1 (the ported package hysteresis, byte for byte) as the fallback.
            for transition in sv_core::step(&mut self.gov.ledger, Some(t), now, &self.gov.params) {
                match transition {
                    Transition::ToCool => self.journal.event(&format!(
                        "temp={t}C >= {}: {prev} -> cool",
                        self.gov.params.high
                    )),
                    Transition::QuietStart => self.journal.event(&format!(
                        "temp={t}C <= {}: cooling, quiet in {}s if stays cold",
                        self.gov.params.low, self.gov.params.quiet_hold
                    )),
                    Transition::ToQuiet => self.journal.event(&format!(
                        "temp={t}C sustained <= {}: {prev} -> quiet",
                        self.gov.params.low
                    )),
                }
            }
        }

        let Some(value) = self.hw.status() else {
            if !self.daemon_down {
                self.journal.event("daemon unreachable; will keep retrying");
                self.daemon_down = true;
            }
            return Ok(());
        };

        if self.daemon_down {
            self.journal.event("daemon reachable again");
            self.daemon_down = false;
            self.checked = false; // re-run self-check after reconnect
                                  // Erratum B6: a reconnect means the executor (and thus the EC
                                  // lifecycle) restarted, so rebind the cold-boot schedule.
            self.gov.ledger.bootstrap.reset(now);
            // The trust vote runs every tick, so it also ran while the executor was down (every
            // sensor read failed). A reconnect is a fresh start, not a sensor fault: restart the
            // settle window so the outage is not judged as a broken skin (§9.1/§9.4).
            self.skin_trust.note_gap(now);
        }

        let fp = status_fingerprint(&value);
        if !self.checked || self.last_fp.as_deref() != Some(fp.as_str()) {
            self.preflight(&value)?;
            self.checked = true;
            self.last_fp = Some(fp);
        }

        let cur = parse_observed(&value);
        let boot = self.gov.due_bootstrap(now);
        let periodic =
            now.saturating_since(self.last_reassert) >= self.gov.reassert_period(Some(t));
        let external = self.pending_resume || periodic;
        // The skin path already produced the final desire (one rule); only the v1 fallback
        // still applies the user's tier as a curve floor.
        let desired = if self.gov.params.skin_first {
            self.gov.ledger.desired
        } else {
            tier_floor(self.gov.ledger.desired, self.intent)
        };
        let (verdict, disposition) = plan_action(cur, desired, boot, external);
        let applied = self.execute(cur, t, verdict, disposition);
        if applied {
            self.pending_resume = false;
            self.last_reassert = now;
        }

        // Closed loop (Stage B): derive the cap from the measured temperature. It runs
        // on its own slower interval because the plant's time constant is 2-8 s
        // (measured, ROADMAP §10) and the loop must not fight it.
        let mut pl_moved = false;
        if let Some(control) = self.pl_control {
            let step_due = self
                .last_pl_step
                .is_none_or(|last| now.saturating_since(last) >= self.gov.params.pl_step_interval);
            if step_due {
                let current = self
                    .pl_current
                    .unwrap_or_else(|| PowerLimits::clamped(control.baseline_w));
                let next = pl_step(current, t, &control);
                if next != current {
                    self.journal.event(&format!(
                        "temp={t}C pl loop: {current} -> {next} (target={}C baseline={}W)",
                        control.target_c, control.baseline_w
                    ));
                    pl_moved = true;
                }
                self.pl_current = Some(next);
                self.last_pl_step = Some(now);
            }
        }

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
                let after_vr = sv_core::pl_envelope_step(ceiling, current, vr, Some(t), 3);
                // §11.3: the skin gates how high PL may run INSIDE the tier envelope. A skin we
                // rejected contributes nothing -- never raise a cap on evidence we reject.
                let pl_skin = if envelope { None } else { skin_control };
                let skin_cfg = sv_core::PlSkinCfg {
                    target_c: sv_core::skin_target_c(self.intent),
                    deadband_c: sv_core::PL_SKIN_DEADBAND_C,
                    ceiling_w: ceiling,
                    floor_w: 3,
                };
                let next = sv_core::pl_skin_step(after_vr, pl_skin, vr, Some(t), &skin_cfg);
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
        if self.config.fan_continuous {
            let cfg = sv_core::FanDutyCfg {
                duty_min: self.config.fan_duty_min,
                duty_max: self.config.fan_duty_max,
                target_c: self.config.fan_target_c,
                deadband_c: self.config.fan_deadband_c,
                kp_pct_c: self.config.fan_kp_pct_c,
                rate_pct: self.config.fan_rate_pct,
                die_target_c: self.config.fan_die_target_c,
                die_scale: self.config.fan_die_scale,
            };
            let skin = skin_control;
            let mut duty = sv_core::fan_duty(skin, Some(t), self.fan_duty, &cfg);
            // One-way only BRIEFLY: while the skin is untrusted the fan is driven by the
            // die-based estimate, which is trustworthy evidence, so it must not be pinned at the
            // peak for the whole recovery window (2026-10-11: a false trip pinned 100% for five
            // minutes). Hold the peak for at most SKIN_LATCH_MAX_S.
            let latched = envelope
                && duty < self.fan_duty
                && self
                    .skin_trust
                    .untrusted_for(now)
                    .is_some_and(|s| s < sv_core::SKIN_LATCH_MAX_S);
            if latched {
                duty = self.fan_duty;
            }
            // Overriding (duty>0): re-assert after any curve write, which RELEASES `_FSL`
            // (platform.rs) and would otherwise cancel the fan silently.
            // Releasing (duty==0): write at most ONCE. A per-tick `set-fan-speed 0` would flip
            // the executor's claim to `override:0` (parsed as Unknown), and the governor would
            // then reconcile -- rewriting the curve -- every tick, i.e. permanent EC churn.
            let needs_write = if duty > 0 {
                duty != self.fan_duty || applied
            } else {
                self.fan_duty != 0
            };
            if needs_write {
                // Shadow mode must cover the fan too: an ungated write here would seize `_FSL`
                // in a run the operator asked to be non-mutating (the curve and PL are gated).
                if self.config.dry_run {
                    self.journal.event(&format!(
                        "[dry-run] would set fan duty: {}% -> {duty}% (skin={skin:?} die={t} trusted={trusted})",
                        self.fan_duty
                    ));
                } else {
                    let outcome = self.hw.set_fan_speed(duty);
                    for warning in &outcome.warnings {
                        self.journal.warn(warning);
                    }
                    self.journal.event(&format!(
                        "fan duty: {}% -> {duty}% (skin={skin:?} die={t} trusted={trusted})",
                        self.fan_duty
                    ));
                }
                self.fan_duty = duty;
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
            Verdict::Apply(desired) => match disposition {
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
            },
            Verdict::Reassert(desired) => {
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
    /// `pl_watts` it is that fixed cap; with `pl_target_c` it is the closed loop's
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
        sv_core::applied_pl_limits(w, self.on_battery())
    }

    /// The PL ceiling the loop may actually command this tick: the tier envelope, capped by the
    /// battery when on battery, so the loop's state never exceeds the applied PL (§10①).
    fn effective_pl_ceiling(&self) -> u8 {
        sv_core::pl_loop_ceiling(self.intent.pl_envelope_w(), self.on_battery())
    }

    /// The EC VR (`SEN4`) reading, if the executor can report it. `None` leaves the envelope
    /// loop holding (it never raises the cap on a missing reading).
    fn vr_c(&self) -> Option<i32> {
        self.hw.vr_c()
    }

    /// The ambient/chassis temperature, if configured (risk R6/R8). Best-effort: an unreadable
    /// or unparseable file leaves the target unbiased -- a missing input must not invent one.
    fn ambient_c(&self) -> Option<i32> {
        let path = self.config.ambient_sysfs.as_ref()?;
        let milli: f64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
        Some((milli / 1000.0).round() as i32)
    }

    /// Whether the machine is on battery (TASKS T8 / SKIN-THERMAL §12.1-7).
    ///
    /// Best-effort: unreadable sysfs is treated as AC so the cap is not applied on unknown
    /// state (the safe default is the firmware's own limit, which is what we started from).
    fn on_battery(&self) -> bool {
        let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else {
            return false;
        };
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with("AC") {
                continue;
            }
            if let Ok(value) = std::fs::read_to_string(entry.path().join("online")) {
                if value.trim() == "0" {
                    return true;
                }
            }
        }
        false
    }

    /// Send custom PL, honouring dry-run, and remember the attempt.
    ///
    /// The **attempt** is what is recorded, not the success: the heartbeat bounds
    /// the request rate, so a permanently-refusing executor (unpatched, or a
    /// config the operator got wrong) cannot become a 5 s retry storm. A refusal
    /// is journalled but never fatal — the worst case is the firmware's own
    /// limit, which is where we started from.
    fn reassert_pl(&mut self, limits: PowerLimits, now: sv_core::BootTime) -> bool {
        self.last_pl_send = Some(now);
        if self.config.dry_run {
            return true;
        }
        let outcome = self.hw.set_power_limits(limits);
        for warning in &outcome.warnings {
            self.journal.warn(warning);
        }
        outcome.ok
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
    fn touch_heartbeat(&self, now: sv_core::BootTime) {
        let Some(path) = &self.config.heartbeat else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, now.0.to_string());
    }

    /// Read the control mode from the mode file (TASKS A).
    ///
    /// Best-effort and idempotent like `refresh_intent`. A missing or empty file, or text that
    /// is not `system`/`sv`, means `sv` -- a fresh machine keeps the closed loop. The mode is
    /// only journalled when it CHANGES, so a steady file costs nothing.
    fn refresh_mode(&mut self) {
        let raw = std::fs::read_to_string(&self.config.mode_file)
            .map(|text| text.trim().to_owned())
            .unwrap_or_default();
        if self.mode_raw.as_deref() == Some(raw.as_str()) {
            return;
        }
        self.mode_raw = Some(raw.clone());
        let mode = Mode::parse(&raw).unwrap_or_default();
        if mode != self.mode {
            self.mode = mode;
            self.journal.event(&format!("mode: {}", mode.name()));
        }
    }

    /// Hand the fan and PL back to the firmware (TASKS A: entering `system` mode).
    ///
    /// ONCE, on the transition -- the neutral state must not churn (a per-tick release is
    /// exactly the defect the continuous-fan work fixed). The fan is released with a
    /// `set-fan-speed 0` (`_FSL` -> 0, back to the EC curve) and the custom PL is cleared with
    /// `clear-power-limits` (a SEPL re-derive restores the firmware table). `fan_duty` is reset
    /// so the closed loop re-asserts the fan on resume.
    fn release_to_system(&mut self) {
        let fan = self.hw.set_fan_speed(0);
        for warning in &fan.warnings {
            self.journal.warn(warning);
        }
        self.fan_duty = 0;
        let pl = self.hw.clear_power_limits();
        for warning in &pl.warnings {
            self.journal.warn(warning);
        }
        self.journal.event(&format!(
            "mode=system: released the fan (ok={}) and the PL (ok={}); EPP handed back to PPD",
            fan.ok, pl.ok
        ));
    }

    /// Read the user's tier from the intent file (TASKS T3).
    ///
    /// Best-effort and idempotent: a missing file leaves the tier unchanged (so the default
    /// `balanced` stands when nothing asked otherwise), an unchanged file is not re-decided,
    /// and an unparseable line is journalled once and ignored rather than changing behaviour
    /// on the strength of a string we did not recognise.
    fn refresh_intent(&mut self) {
        let Ok(text) = std::fs::read_to_string(&self.config.intent_file) else {
            return;
        };
        let raw = text.trim();
        if self.intent_raw.as_deref() == Some(raw) {
            return;
        }
        self.intent_raw = Some(raw.to_owned());
        match Spp::parse(raw) {
            Ok(tier) => {
                if tier != self.intent {
                    self.intent = tier;
                    self.journal.event(&format!("intent: {tier}"));
                }
            }
            // An empty file is "no intent", not a typo: keep the current tier silently.
            Err(_) if raw.is_empty() => {}
            Err(err) => self.journal.warn(&err),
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
                     profiles in /etc/panafanpwrd.conf to keep the baseline pinned.",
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
    config: GovernorConfig,
) -> Result<(), DaemonError> {
    Daemon::new(clock, temps, hw, journal, config).run()
}

/// One recorded sample in a shadow-soak stream (DESIGN.md §6 Phase 2).
///
/// Extra keys in the JSONL (e.g. `spp`) are ignored — the replay only needs the
/// clock, the temperature and the executor's claim.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Sample {
    pub now: u64,
    pub temp_milli: i64,
    /// The executor's `fan` claim as reported at sample time.
    pub fan: String,
}

/// One decision produced by replaying a [`Sample`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Decision {
    pub now: u64,
    pub temp: i32,
    pub observed: Observed,
    pub desired: Curve,
    pub external: bool,
    pub decision: ReplayDecision,
}

/// The replay verdict, mirroring the Python shadow script's strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum ReplayDecision {
    #[serde(rename = "skip-boot")]
    SkipBoot,
    #[serde(rename = "force-boot")]
    ForceBoot,
    #[serde(rename = "force-external")]
    ForceExternal,
    #[serde(rename = "reconcile")]
    Reconcile,
    #[serde(rename = "yield")]
    Yield,
    #[serde(rename = "noop")]
    Noop,
}

/// Replay a recorded sample stream through the pure state machine.
///
/// This mirrors the live loop's decision sequence: like the live loop, a
/// bootstrap point is **marked done** after the decision that would write it
/// (or consume it), so `due_bootstrap` advances to the next point and the
/// stream settles into `reconcile`/`noop`/`yield` instead of repeating
/// `force-boot` forever. The Python counterpart (`scripts/shadow_python.py`)
/// does the same, so both remain comparable (erratum B7).
#[must_use]
pub fn replay(samples: &[Sample], params: &sv_core::Params) -> Vec<Decision> {
    let mut out = Vec::with_capacity(samples.len());
    if samples.is_empty() {
        return out;
    }
    let start = sv_core::BootTime(samples[0].now);
    let mut gov = Governor::new(start, Curve::Cool, params.clone());
    let mut last_tick: Option<sv_core::BootTime> = None;
    let mut last_reassert = start;
    let mut pending_resume = false;

    for sample in samples {
        let now = sv_core::BootTime(sample.now);
        if let Some(last) = last_tick {
            if now.saturating_since(last) > params.gap_reset {
                gov.note_gap();
                pending_resume = true;
            }
        }
        last_tick = Some(now);

        let t = (sample.temp_milli / 1000) as i32;
        gov.step(Some(t), now);

        let observed = parse_observed(&StatusView::new(
            sample.fan.clone(),
            std::collections::BTreeMap::new(),
        ));
        let boot = gov.due_bootstrap(now);
        let periodic = now.saturating_since(last_reassert) >= gov.reassert_period(Some(t));
        let external = pending_resume || periodic;
        let (verdict, disposition) = plan_action(observed, gov.ledger.desired, boot, external);
        let decision = match (verdict, disposition) {
            (Verdict::Yield, BootstrapDisposition::Consumed(_)) => ReplayDecision::SkipBoot,
            (Verdict::Yield, _) => ReplayDecision::Yield,
            (Verdict::Apply(_), BootstrapDisposition::Attempt(_)) => ReplayDecision::ForceBoot,
            (Verdict::Apply(_), _) => ReplayDecision::Reconcile,
            (Verdict::Reassert(_), _) => ReplayDecision::ForceExternal,
            (Verdict::Noop, _) => ReplayDecision::Noop,
        };
        // Mirror the live loop: a bootstrap point is consumed once the round
        // that writes (or yields on) it is decided.
        match disposition {
            BootstrapDisposition::Attempt(at) | BootstrapDisposition::Consumed(at) => {
                gov.ledger.bootstrap.mark_done(at);
            }
            BootstrapDisposition::None => {}
        }
        let applied = matches!(
            decision,
            ReplayDecision::ForceBoot | ReplayDecision::ForceExternal | ReplayDecision::Reconcile
        );
        if applied {
            pending_resume = false;
            last_reassert = now;
        }
        out.push(Decision {
            now: sample.now,
            temp: t,
            observed,
            desired: gov.ledger.desired,
            external,
            decision,
        });
    }
    out
}
