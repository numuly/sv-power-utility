#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! Integration port of `test_loop_integration.py` (S1–S5): drives the real
//! `run()` loop against a fake clock, fake temperature source, fake executor
//! and capturing journal. This is the load-bearing behavioral port for
//! DESIGN.md §6 Phase 1.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use sv_core::observe::{ProfileFanConfig, StatusView};
use sv_core::{
    ApplyOutcome, BootTime, Clock, Curve, GovernorConfig, Host, HwClient, Journal, ManualFan,
    Params, PolicyRead, PowerLimits, Telemetry, TempSource, classify_manual_fan, run,
};

// ---------------------------------------------------------------------------
// Capturing journal
// ---------------------------------------------------------------------------

#[derive(Clone, Default, Debug)]
struct VecJournal(Arc<Mutex<Vec<String>>>);

impl VecJournal {
    fn joined(&self) -> String {
        self.0.lock().unwrap().join("\n")
    }
}

impl Journal for VecJournal {
    fn event(&self, msg: &str) {
        self.0.lock().unwrap().push(msg.to_owned());
    }
    fn warn(&self, msg: &str) {
        self.0.lock().unwrap().push(format!("warn: {msg}"));
    }
    fn fatal(&self, msg: &str) {
        self.0.lock().unwrap().push(format!("FATAL: {msg}"));
    }
}

// ---------------------------------------------------------------------------
// Fake world
// ---------------------------------------------------------------------------

/// The fake boot id the harness writes into every manual marker (TASKS S13 requires one).
const MANUAL_BOOT: &str = "test-boot";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventKind {
    ProfileChange,
    Manual,
    ManualClear,
    Resume,
    EcoFailure,
    SensorOff,
    SensorOn,
    FirmwareMove,
    /// TASKS S4: only CEFM fails to read this tick (EPLE stays valid).
    AmlDropCefm,
    /// TASKS S4: the register reads again.
    AmlRestore,
    /// TASKS R3: switch the control mode file to `system` / back to `sv`.
    ModeSystem,
    ModeSv,
    /// TASKS S1: the executor starts accepting the hand-back writes again.
    FanOk,
    /// TASKS S3 boundary: the executor starts REFUSING fan writes (a refused release).
    FanRefuse,
    ClearOk,
    /// TASKS S2: the executor starts accepting the durable-curve pin.
    PinOk,
    /// TASKS S1b: a human runs `sv fan-speed 50` while `system` is dormant.
    ManualMarker,
    /// TASKS S3: the skin drops, so the continuous loop releases the fan (allows a deferred
    /// bootstrap point to fire).
    SkinCold,
    /// Round 33.1 S1: the user switches the intent file to `balanced` mid-run (auto -> manual).
    IntentBalanced,
    /// TASKS S4: an external writer (`sv fan-profile`, `pl --clear`, a raw client) released
    /// `_FSL`: the claim moves to `auto:<curve>` and the duty is gone, behind our back.
    ExternalRelease,
}

#[derive(Debug)]
struct State {
    clock_t: u64,
    tick: u64,
    max_iters: u64,
    interval: u64,
    temps: Vec<i32>,
    events: BTreeMap<u64, EventKind>,
    // fake executor
    fan: String,
    spp: String,
    profile_config: BTreeMap<String, ProfileFanConfig>,
    ec: Option<Curve>,
    applies: Vec<Curve>,
    /// PL pairs the fake executor was asked to write (Stage A4).
    pl_writes: Vec<(u8, u8)>,
    /// Boot time of each PL attempt, for staleness assertions.
    pl_at: Vec<u64>,
    /// Set when the Resume event fires, so a test can assert the wake was followed
    /// by a PL re-send.
    resumed_at: Option<u64>,
    /// When false, `set_power_limits` refuses (models an unpatched executor).
    pl_ok: bool,
    /// When true, the temperature sensor is absent (read returns None).
    sensor_off: bool,
    /// TASKS r151: the fake CPU busy % (display since r154).
    busy_pct: Option<u8>,
    /// TASKS r154: how many of the 8 fake cores are >50 % busy.
    busy_cores: Option<u8>,
    /// Optional fake plant: `(ambient_c, gain_c_per_w)`. When set, the reported
    /// temperature is `ambient + gain * pl_last` instead of the scripted `temps`,
    /// so a closed-loop test can react to its own actuator.
    plant: Option<(f64, f64)>,
    /// The last PL the fake executor was asked to write (the plant's input).
    pl_last: u8,
    /// Warmest skin reading the fake executor reports, if any (TASKS T8 gate tests).
    skin_c: Option<i32>,
    /// The AML state the fake `state` reply reports (`CEFM`/`EPLE`), for drift tests (§7.5).
    aml: BTreeMap<String, String>,
    /// When true the fake `state` read FAILS (telemetry reports an unknown AML map), so a
    /// test can prove a read failure is not mistaken for a firmware move (§7.1 #1).
    state_read_fails: bool,
    /// How many times the fake executor was asked to pin the durable curve (§7.1 #1).
    pin_calls: usize,
    /// When false, `pin_durable_curve` refuses (TASKS S2: a refusal must be retried).
    pin_ok: bool,
    /// Boot time of every pin attempt, so a test can assert the retry spacing (TASKS S2).
    pin_at: Vec<u64>,
    /// Last CONFIRMED fan override; `None` = released (`_FSL` 0). A refused write must not
    /// change this (2026-11-05).
    fan_duty: Option<u8>,
    /// Every `set-fan-speed` attempt: `(tick, pct)`. The tick makes the retry/release
    /// assertions fail loudly instead of matching some unrelated call.
    fan_calls: Vec<(u64, u8)>,
    /// When false, `apply_profile` refuses (TASKS S3: the retry backoff).
    apply_ok: bool,
    /// Boot time of every `apply_profile` ATTEMPT, refused or not (TASKS S3).
    apply_at: Vec<u64>,
    /// When false, `set_fan_speed` refuses (models a refused or unreachable write).
    fan_ok: bool,
    /// When false, `clear_power_limits` refuses (TASKS S1: a failed PL hand-back).
    clear_ok: bool,
    /// Boot time of every `clear_power_limits` attempt (TASKS S1).
    clear_at: Vec<u64>,
    /// The durable curve each `clear_power_limits` was asked to re-assert (TASKS S1); `None`
    /// means "keep the current one". Recorded so a test can prove `mode=system` names cool.
    clear_curves: Vec<Option<Curve>>,
    /// Inclusive tick window where `telemetry()` reports the executor as down, so a test can
    /// model a restart/reconnect without a second mock.
    telemetry_down: Option<(u64, u64)>,
    /// The hermetic control-mode file, so a test can switch `system` <-> `sv` (TASKS R3).
    mode_file: std::path::PathBuf,
    /// The hermetic manual-fan marker, so an event can simulate `sv fan-speed N` mid-run
    /// (TASKS S1b).
    manual_fan_file: std::path::PathBuf,
    /// When true, the heartbeat write fails (TASKS S6: the failure must be named once).
    heartbeat_fails: bool,
    /// How many times the host published the fan source (the engine dedupes by value).
    fan_source_writes: u64,
    /// The intent file content (`auto` or a fixed tier; round 33 S3).
    intent: String,
    /// The last auto tier the governor published, for the auto tests.
    auto_tier: Option<String>,
    /// The package power the fake telemetry reports (`None` = unreadable).
    power_w: Option<f64>,
    /// The AC state the fake host reports (`Some(false)` = AC).
    on_battery: Option<bool>,
}

impl State {
    fn current_temp(&self) -> i32 {
        if let Some((ambient, gain)) = self.plant {
            return (ambient + gain * f64::from(self.pl_last)) as i32;
        }
        let idx = (self.tick as usize).min(self.temps.len().saturating_sub(1));
        self.temps[idx]
    }
}

fn apply_event(state: &mut State, kind: EventKind) {
    match kind {
        EventKind::ProfileChange => {
            state.spp = "performance".to_owned();
            state.fan = "auto:cool".to_owned();
        }
        EventKind::Manual => state.fan = "override:60".to_owned(),
        // TASKS S2: the human releases the fan (`sv fan-speed 0` clears the marker).
        EventKind::ManualClear => {
            state.fan = "auto:quiet".to_owned();
            state.fan_duty = None;
            let path = state.manual_fan_file.clone();
            let _ = std::fs::remove_file(path);
        }
        EventKind::Resume => {
            state.clock_t += 120;
            state.resumed_at = Some(state.clock_t);
        }
        // REFM(eco) wrote quiet to the EC; the daemon's state stays stale.
        EventKind::EcoFailure => state.ec = Some(Curve::Quiet),
        EventKind::SensorOff => state.sensor_off = true,
        EventKind::SensorOn => state.sensor_off = false,
        // §7.5: an external writer moved the firmware policy layer (CEFM/EPLE).
        EventKind::FirmwareMove => {
            state.aml.insert("CEFM".to_owned(), "0x1".to_owned());
            state.aml.insert("EPLE".to_owned(), "0x0".to_owned());
        }
        // TASKS S4: a single register read fails / recovers.
        EventKind::AmlDropCefm => {
            state.aml.remove("CEFM");
        }
        EventKind::AmlRestore => {
            state.aml.insert("CEFM".to_owned(), "0x0".to_owned());
            state.aml.insert("EPLE".to_owned(), "0x1".to_owned());
        }
        EventKind::ModeSystem => {
            std::fs::write(&state.mode_file, "system\n").expect("write the mode file");
        }
        EventKind::ModeSv => {
            std::fs::write(&state.mode_file, "sv\n").expect("write the mode file");
        }
        EventKind::FanOk => state.fan_ok = true,
        EventKind::FanRefuse => state.fan_ok = false,
        EventKind::ClearOk => state.clear_ok = true,
        EventKind::PinOk => state.pin_ok = true,
        EventKind::ManualMarker => {
            // What `sv fan-speed 50` leaves behind. The write was accepted, so the executor is
            // accepting fan writes again -- exactly the moment a blind retry would release the
            // human's fan (TASKS S1b).
            std::fs::write(
                &state.manual_fan_file,
                format!(
                    "source=fan-speed\nspeed=50\nboottime={}\nboot_id={}\n",
                    state.clock_t, MANUAL_BOOT
                ),
            )
            .expect("write the manual marker");
            state.fan = "override:50".to_owned();
            state.fan_duty = Some(50);
            state.fan_ok = true;
        }
        EventKind::SkinCold => state.skin_c = Some(20),
        EventKind::IntentBalanced => state.intent = "balanced".to_owned(),
        EventKind::ExternalRelease => {
            state.fan = "auto:cool".to_owned();
            state.fan_duty = None;
            state.ec = Some(Curve::Cool);
        }
    }
}

#[derive(Clone, Debug)]
struct FakeClock(Arc<Mutex<State>>);

impl Clock for FakeClock {
    fn boot_time(&self) -> BootTime {
        BootTime(self.0.lock().unwrap().clock_t)
    }
    fn sleep(&self, _d: Duration) {
        let mut state = self.0.lock().unwrap();
        state.clock_t += state.interval;
        state.tick += 1;
        let tick = state.tick;
        if let Some(kind) = state.events.get(&tick).copied() {
            apply_event(&mut state, kind);
        }
    }
    fn should_stop(&self) -> bool {
        let state = self.0.lock().unwrap();
        state.tick >= state.max_iters
    }
}

#[derive(Clone, Debug)]
struct FakeTemps(Arc<Mutex<State>>);

impl TempSource for FakeTemps {
    fn read(&self) -> Option<i32> {
        let state = self.0.lock().unwrap();
        if state.sensor_off {
            None
        } else {
            Some(state.current_temp())
        }
    }
}

/// The test's `Host` port: the same hermetic files the world already uses.
///
/// `read_intent` is deliberately `None`: the harness points `intent_file` at a nonexistent
/// path so a test can never pick up the machine's live tier.
#[derive(Clone, Debug)]
struct FakeHost(Arc<Mutex<State>>);

impl Host for FakeHost {
    fn read_mode(&self) -> PolicyRead {
        let path = self.0.lock().unwrap().mode_file.clone();
        PolicyRead::from_io(std::fs::read_to_string(path))
    }

    fn read_intent(&self) -> PolicyRead {
        // Hermetic: the file content lives in the test State, never on the machine. The default
        // is a fixed `balanced` so the pre-auto tests keep their manual semantics; the auto
        // tests set `intent = "auto"` explicitly.
        let value = self.0.lock().unwrap().intent.clone();
        PolicyRead::from_text(&value)
    }

    fn manual_fan(&self, now: u64) -> ManualFan {
        let path = self.0.lock().unwrap().manual_fan_file.clone();
        match std::fs::read_to_string(path) {
            Ok(text) => classify_manual_fan(Some(&text), Some(MANUAL_BOOT), now),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ManualFan::Inactive,
            Err(err) => ManualFan::Invalid(err.to_string()),
        }
    }

    fn clear_manual_fan(&self) -> Result<bool, String> {
        let path = self.0.lock().unwrap().manual_fan_file.clone();
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.to_string()),
        }
    }

    fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        let path = state.mode_file.with_extension("fan-source");
        std::fs::write(
            path,
            format!("source={source}\nduty={duty}\nboottime={boot_time}"),
        )
        .map_err(|err| err.to_string())?;
        state.fan_source_writes += 1;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn cpu_busy_pct(&self) -> Option<u8> {
        self.0.lock().unwrap().busy_pct
    }

    fn cpu_busy_cores(&self) -> Option<(u8, u8)> {
        self.0.lock().unwrap().busy_cores.map(|cores| (cores, 8))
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
        let load = load.map_or_else(String::new, |watts| format!("{watts:.2}"));
        let busy_line = busy.map_or_else(String::new, |pct| format!("busy={pct}\n"));
        let cores_line = match (busy_cores, ncpu) {
            (Some(busy), Some(total)) => format!("cores={busy}/{total}\n"),
            _ => String::new(),
        };
        let clock = |value: Option<u64>| value.map_or_else(String::new, |v| v.to_string());
        self.0.lock().unwrap().auto_tier = Some(format!(
            "tier={tier}\n{busy_line}{cores_line}load={load}\nreason={reason}\nboottime={boot_time}\nsince={}\nentry_since={}\nexit_since={}",
            clock(since),
            clock(entry_since),
            clock(exit_since)
        ));
        Ok(())
    }

    fn heartbeat(&self, _boot_time: u64) -> Result<(), String> {
        if self.0.lock().unwrap().heartbeat_fails {
            return Err("/run/sv-sentinel/heartbeat: read-only (fake)".to_owned());
        }
        Ok(())
    }

    fn on_battery(&self) -> Option<bool> {
        self.0.lock().unwrap().on_battery
    }
}

#[derive(Clone, Debug)]
struct FakeHw(Arc<Mutex<State>>);

impl HwClient for FakeHw {
    fn status(&self) -> Option<StatusView> {
        let state = self.0.lock().unwrap();
        Some(StatusView::new(
            state.fan.clone(),
            state.profile_config.clone(),
        ))
    }

    fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        let mut state = self.0.lock().unwrap();
        let at = state.clock_t;
        state.apply_at.push(at);
        if !state.apply_ok {
            return ApplyOutcome {
                ok: false,
                warnings: vec!["apply-profile refused (fake)".to_owned()],
            };
        }
        // TASKS S5: the real sequence is `Fsl(0)` first (platform::fan_profile_actions), so a
        // curve write RELEASES `_FSL`; modelling it as claim-only would hide `_FSL` losses.
        state.fan_duty = None;
        state.fan = format!("auto:{}", curve.name());
        state.ec = Some(curve);
        state.applies.push(curve);
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }

    fn set_power_limits(&self, limits: PowerLimits) -> ApplyOutcome {
        let mut state = self.0.lock().unwrap();
        let at = state.clock_t;
        state.pl_writes.push((limits.pl1(), limits.pl2()));
        state.pl_at.push(at);
        state.pl_last = limits.pl1();
        if state.pl_ok {
            ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        } else {
            ApplyOutcome {
                ok: false,
                warnings: vec![format!("set-power-limits {limits} refused (fake)")],
            }
        }
    }

    fn telemetry(&self) -> Option<Telemetry> {
        // One aligned snapshot, matching a real client's single status + state read (§10③).
        let state = self.0.lock().unwrap();
        if let Some((from, to)) = state.telemetry_down
            && state.tick >= from
            && state.tick <= to
        {
            return None;
        }
        Some(Telemetry {
            status: StatusView::new(state.fan.clone(), state.profile_config.clone()),
            power_watts: state.power_w,
            skin1: state.skin_c,
            skin2: state.skin_c,
            skin_raw_c: state.skin_c.map(|c| c as f32),
            vr_c: None,
            aml: if state.state_read_fails {
                None
            } else {
                Some(state.aml.clone())
            },
        })
    }

    fn pin_durable_curve(&self) -> ApplyOutcome {
        let mut state = self.0.lock().unwrap();
        state.pin_calls += 1;
        let at = state.clock_t;
        state.pin_at.push(at);
        if !state.pin_ok {
            return ApplyOutcome {
                ok: false,
                warnings: vec!["pin-durable-curve refused (fake)".to_owned()],
            };
        }
        // TASKS S3: pinning writes SEFM(0), so the EC curve really becomes cool. The fake
        // must model that or it would hide claim!=truth. TASKS S8 (round 27): the pin does
        // NOT touch `_FSL`, so an existing override keeps its claim.
        if state.fan_duty.is_none() {
            state.fan = "auto:cool".to_owned();
        }
        state.ec = Some(Curve::Cool);
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }

    fn clear_power_limits(&self, curve: Option<Curve>) -> ApplyOutcome {
        let mut state = self.0.lock().unwrap();
        let at = state.clock_t;
        state.clear_at.push(at);
        state.clear_curves.push(curve);
        if !state.clear_ok {
            // TASKS S5: a refused sequence changed nothing, so the fake must not adopt the
            // claim/curve it never wrote.
            return ApplyOutcome {
                ok: false,
                warnings: vec!["clear-power-limits refused (fake)".to_owned()],
            };
        }
        // TASKS S5: `release_to_firmware_actions` starts with `Fsl(0)` and ends by re-asserting
        // the curve (`0x79`), so the fake must release `_FSL` and move the claim/EC curve.
        state.fan_duty = None;
        if let Some(curve) = curve {
            state.ec = Some(curve);
        }
        if let Some(curve) = curve.or(state.ec) {
            state.fan = format!("auto:{}", curve.name());
        }
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }

    fn set_fan_speed(&self, pct: u8) -> ApplyOutcome {
        let mut state = self.0.lock().unwrap();
        let tick = state.tick;
        state.fan_calls.push((tick, pct));
        if state.fan_ok {
            state.fan_duty = if pct == 0 { None } else { Some(pct) };
            // TASKS S5: `SetFanSpeed` moves the claim (`claim_for`): `override:<n>`, including
            // `override:0` for an explicit zero. `auto` belongs to `ReleaseFanSpeed`.
            state.fan = format!("override:{pct}");
            ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            }
        } else {
            ApplyOutcome {
                ok: false,
                warnings: vec![format!("set-fan-speed {pct} refused (fake)")],
            }
        }
    }
}

fn all_covered() -> BTreeMap<String, ProfileFanConfig> {
    ["performance", "balanced", "power-saver"]
        .into_iter()
        .map(|spp| {
            (
                spp.to_owned(),
                ProfileFanConfig {
                    fan_profile: Some("cool".to_owned()),
                },
            )
        })
        .collect()
}

struct Setup {
    state: Arc<Mutex<State>>,
    journal: VecJournal,
    config: GovernorConfig,
}

fn setup(
    temps: Vec<i32>,
    events: BTreeMap<u64, EventKind>,
    max_iters: u64,
    cool: Option<u64>,
    quiet: Option<u64>,
) -> Setup {
    let interval = 5;
    let state = Arc::new(Mutex::new(State {
        clock_t: 1000,
        tick: 0,
        max_iters,
        interval,
        temps,
        events,
        fan: "auto:cool".to_owned(),
        spp: "balanced".to_owned(),
        profile_config: all_covered(),
        ec: Some(Curve::Cool),
        applies: Vec::new(),
        pl_writes: Vec::new(),
        pl_at: Vec::new(),
        resumed_at: None,
        pl_ok: true,
        sensor_off: false,
        busy_pct: None,
        busy_cores: None,
        plant: None,
        pl_last: 0,
        skin_c: None,
        aml: BTreeMap::new(),
        state_read_fails: false,
        pin_calls: 0,
        pin_ok: true,
        pin_at: Vec::new(),
        fan_duty: None,
        fan_calls: Vec::new(),
        fan_ok: true,
        apply_ok: true,
        apply_at: Vec::new(),
        clear_ok: true,
        clear_at: Vec::new(),
        clear_curves: Vec::new(),
        telemetry_down: None,
        mode_file: std::path::PathBuf::new(),
        manual_fan_file: std::path::PathBuf::new(),
        fan_source_writes: 0,
        heartbeat_fails: false,
        intent: "balanced".to_owned(),
        auto_tier: None,
        power_w: None,
        on_battery: Some(false),
    }));
    let mut params = Params {
        interval,
        ..Params::default()
    };
    if let Some(cool) = cool {
        params.reassert_cool = cool;
    }
    if let Some(quiet) = quiet {
        params.reassert_quiet = quiet;
    }
    // The default control mode is `system` (dormant); these tests exercise the CLOSED LOOP, so
    // point the mode file at a hermetic temp `sv` or the governor would write nothing.
    static MODE_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let mode_file = std::env::temp_dir().join(format!(
        "sv-test-mode-{}-{}",
        std::process::id(),
        MODE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&mode_file, "sv\n").expect("write the hermetic mode file");
    let manual_fan_file = mode_file.with_extension("manual-fan");
    {
        let mut state = state.lock().unwrap();
        state.mode_file = mode_file.clone();
        state.manual_fan_file = manual_fan_file.clone();
    }
    let config = GovernorConfig {
        params,
        dry_run: false,
        // Hermetic: the daemon reads the intent file every tick, so a test must NOT pick up the
        // machine's tier (it changes under a soak). A path that does not exist leaves the tier
        // at its default `balanced`.
        intent_file: std::path::PathBuf::from("/nonexistent/sv-test-intent"),
        fan_source_file: mode_file.with_extension("fan-source"),
        manual_fan_file,
        mode_file,
        ..GovernorConfig::default()
    };
    Setup {
        state,
        journal: VecJournal::default(),
        config,
    }
}

fn drive(setup: Setup) -> (Arc<Mutex<State>>, String) {
    let Setup {
        state,
        journal,
        config,
    } = setup;
    let clock = FakeClock(state.clone());
    let temps = FakeTemps(state.clone());
    let hw = FakeHw(state.clone());
    run(
        clock,
        temps,
        hw,
        journal.clone(),
        FakeHost(state.clone()),
        config,
    )
    .expect("loop should not fail");
    let log = journal.joined();
    (state, log)
}

fn applies(state: &Arc<Mutex<State>>) -> Vec<Curve> {
    state.lock().unwrap().applies.clone()
}

fn pl_writes(state: &Arc<Mutex<State>>) -> Vec<(u8, u8)> {
    state.lock().unwrap().pl_writes.clone()
}

/// Gaps between consecutive PL attempts, in seconds.
fn pl_gaps(state: &Arc<Mutex<State>>) -> Vec<u64> {
    let s = state.lock().unwrap();
    s.pl_at.windows(2).map(|w| w[1] - w[0]).collect()
}

fn pl_at(state: &Arc<Mutex<State>>) -> Vec<u64> {
    state.lock().unwrap().pl_at.clone()
}

fn fan_calls(state: &Arc<Mutex<State>>) -> Vec<(u64, u8)> {
    state.lock().unwrap().fan_calls.clone()
}

fn fan_duty(state: &Arc<Mutex<State>>) -> Option<u8> {
    state.lock().unwrap().fan_duty
}

/// The governor's published fan source (`source=...`), or an empty string when absent.
fn published_fan_source(path: &std::path::Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

// ---------------------------------------------------------------------------
// Stage A4: custom power limits ride the curve's write events
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// §7.5: external-writer drift is caught within one tick
// ---------------------------------------------------------------------------

/// OWNERSHIP.md §2.4: a change in the EC's `CEFM`/`EPLE` means an external writer (or a wake)
/// moved the firmware policy layer. The governor must catch it and re-assert, not wait for the
/// 60 s PL heartbeat. Fails if the drift check is removed.
#[test]
fn a_firmware_policy_drift_is_caught_and_reconciled() {
    let mut events = BTreeMap::new();
    events.insert(40, EventKind::FirmwareMove);
    let s = setup(vec![35], events, 70, None, None);
    // Establish a complete baseline so tick 40 is a real MOVE, not the first known pair
    // (TASKS S4: a partial/absent pair is unknown, not a move).
    {
        let mut state = s.state.lock().unwrap();
        state.aml.insert("CEFM".to_owned(), "0x0".to_owned());
        state.aml.insert("EPLE".to_owned(), "0x1".to_owned());
    }
    let (state, log) = drive(s);
    assert!(log.contains("firmware policy moved"), "{log}");
    assert!(
        log.contains("durable curve pinned"),
        "the durable curve must be pinned: {log}"
    );
    assert!(
        !applies(&state).is_empty(),
        "the drift must force a re-assert"
    );
}

/// §7.1 #1: a FAILED `state` read must be "unknown", not an empty ("moved") AML map. If it
/// were treated as moved, every transient read error would re-pin the durable curve and
/// reconcile. Fails if telemetry collapses a read failure back to an empty map.
#[test]
fn a_failed_state_read_is_unknown_not_a_firmware_move() {
    let s = setup(vec![35], BTreeMap::new(), 40, None, None);
    s.state.lock().unwrap().state_read_fails = true;
    let (state, log) = drive(s);
    assert_eq!(
        state.lock().unwrap().pin_calls,
        0,
        "a failed state read must not pin the durable curve: {log}"
    );
}

/// TASKS S3: pinning writes `SEFM(0)`, so the EC curve is cool while the governor still wants
/// quiet. The executor's claim must move to `auto:cool` and the next tick must reconcile, not
/// sit on a Noop until the 45 s bootstrap. Fails if `claim_for`/the context ignore the pin.
#[test]
fn a_pinned_curve_is_reconciled_on_the_next_tick() {
    let s = setup(vec![35], BTreeMap::new(), 4, None, None);
    {
        let mut state = s.state.lock().unwrap();
        state.fan = "auto:quiet".to_owned();
        state.ec = Some(Curve::Quiet);
        state.aml.insert("CEFM".to_owned(), "0x0".to_owned());
        state.aml.insert("EPLE".to_owned(), "0x1".to_owned());
    }
    let (state, log) = drive(s);
    assert_eq!(state.lock().unwrap().pin_calls, 1, "{log}");
    assert!(
        !applies(&state).is_empty(),
        "the pin must be reconciled within a tick, not left as a Noop: {log}"
    );
    assert!(log.contains("durable curve pinned"), "{log}");
    assert!(log.contains("reconcile:"), "{log}");
}

/// TASKS S4: one failed register (CEFM) must be "unknown", not "the firmware policy moved".
/// A partial `(None, Some(..))` pair used to differ from the previous full pair, which forced
/// two extra SEFM writes and two extra curve writes plus a lying journal line.
#[test]
fn a_single_failed_aml_register_is_not_a_firmware_move() {
    let mut events = BTreeMap::new();
    events.insert(1, EventKind::AmlDropCefm);
    events.insert(2, EventKind::AmlRestore);
    let s = setup(vec![35], events, 4, None, None);
    {
        let mut state = s.state.lock().unwrap();
        state.fan = "auto:quiet".to_owned();
        state.ec = Some(Curve::Quiet);
        state.aml.insert("CEFM".to_owned(), "0x0".to_owned());
        state.aml.insert("EPLE".to_owned(), "0x1".to_owned());
    }
    let (state, log) = drive(s);
    assert!(
        !log.contains("firmware policy moved"),
        "a missing register must not be reported as a move: {log}"
    );
    // Only the initial pin and the S3 reconcile; the failed read adds neither.
    assert_eq!(state.lock().unwrap().pin_calls, 1, "{log}");
    assert_eq!(applies(&state).len(), 1, "{log}");
}

/// R3: `system` -> `sv` must restart the trust settle window, or the first tick judges the
/// skin/die against values from before the dormant period and can fake a freeze.
#[test]
fn a_mode_switch_back_to_sv_restarts_the_trust_settle_window() {
    let mut events = BTreeMap::new();
    events.insert(70, EventKind::ModeSystem);
    events.insert(72, EventKind::ModeSv);
    let mut temps = vec![44; 120];
    for value in temps.iter_mut().skip(72) {
        *value = 57;
    }
    let s = setup(temps, events, 120, None, None);
    s.state.lock().unwrap().skin_c = Some(35);
    let (_state, log) = drive(s);
    assert!(log.contains("mode=sv: resuming the closed loop"), "{log}");
    assert!(
        !log.contains("skin trust lost"),
        "R3: note_gap must suppress the first-tick false freeze: {log}"
    );
}

// ---------------------------------------------------------------------------
// TASKS S1: `mode=system` hand-back truthfulness, cleanup and retry
// ---------------------------------------------------------------------------

/// A refused fan release must NOT be published as `ec`: the claim may still be a positive
/// override, so `released` is the truthful (pending) source. The CLI's manual marker is a
/// claim about this boot, not the EC, so entering `system` clears it either way.
#[test]
fn a_refused_system_hand_back_is_not_reported_as_ec() {
    let s = setup(vec![35], BTreeMap::new(), 3, None, None);
    let marker = s.config.manual_fan_file.clone();
    let source_file = s.config.fan_source_file.clone();
    std::fs::write(&s.config.mode_file, "system\n").expect("write the mode file");
    std::fs::write(&marker, "source=fan-speed\nspeed=50\n").expect("write the manual marker");
    {
        let mut state = s.state.lock().unwrap();
        state.fan_ok = false;
        state.clear_ok = false;
        state.fan_duty = Some(50);
        state.fan = "override:50".to_owned();
    }
    let (state, log) = drive(s);
    assert!(!marker.exists(), "entering system must clear it: {log}");
    assert_eq!(
        published_fan_source(&source_file),
        "source=released",
        "a refused release must not be reported as ec: {log}"
    );
    assert_eq!(
        fan_calls(&state),
        vec![(0, 0)],
        "one attempt in a 15 s window; retry is heartbeat-bound: {log}"
    );
    assert_eq!(state.lock().unwrap().clear_at.len(), 1, "{log}");
    assert!(log.contains("fan release was REFUSED"), "{log}");
}

/// A refused half is retried on the cool heartbeat, never every tick, until BOTH land; the
/// source follows the fan half only (`ec` once the release is confirmed).
#[test]
fn a_system_hand_back_retries_until_both_halves_land() {
    let mut events = BTreeMap::new();
    events.insert(2, EventKind::FanOk);
    events.insert(4, EventKind::ClearOk);
    let s = setup(vec![35], events, 12, Some(10), None);
    let source_file = s.config.fan_source_file.clone();
    std::fs::write(&s.config.mode_file, "system\n").expect("write the mode file");
    {
        let mut state = s.state.lock().unwrap();
        state.fan_ok = false;
        state.clear_ok = false;
        state.fan_duty = Some(50);
    }
    let (state, log) = drive(s);
    assert_eq!(
        published_fan_source(&source_file),
        "source=ec",
        "a confirmed release must publish ec: {log}"
    );
    let clear_at = state.lock().unwrap().clear_at.clone();
    assert_eq!(
        clear_at,
        vec![1000, 1010, 1020],
        "attempts 10 s apart (no 5 s storm): {log}"
    );
    assert_eq!(
        fan_calls(&state)
            .into_iter()
            .map(|(_, pct)| pct)
            .collect::<Vec<_>>(),
        vec![0, 0],
        "the fan half is not re-released once confirmed: {log}"
    );
    assert!(log.contains("retrying the hand-back"), "{log}");
}

/// Dry-run writes no EC register, so it cannot confirm a release: it logs the intent and
/// publishes NOTHING at all (TASKS S5: a shadow run must not rewrite the soak evidence, and
/// `released` in that file reads exactly like a live hand-back). It also leaves the manual
/// marker alone: a dry run must not change any state, local ones included (TASKS S1b).
#[test]
fn a_system_hand_back_dry_run_writes_no_source() {
    let mut s = setup(vec![35], BTreeMap::new(), 4, None, None);
    s.config.dry_run = true;
    let marker = s.config.manual_fan_file.clone();
    let source_file = s.config.fan_source_file.clone();
    std::fs::write(&s.config.mode_file, "system\n").expect("write the mode file");
    std::fs::write(&marker, "source=fan-speed\nspeed=50\n").expect("write the manual marker");
    let (state, log) = drive(s);
    assert!(state.lock().unwrap().fan_calls.is_empty(), "{log}");
    assert!(state.lock().unwrap().clear_at.is_empty(), "{log}");
    assert!(
        !source_file.exists(),
        "a dry run must not publish a fan source: {log}"
    );
    assert!(
        marker.exists(),
        "a dry run must not delete the marker: {log}"
    );
    assert!(log.contains("[dry-run] would release"), "{log}");
}

/// TASKS S1: `mode=system` hands the fan back on the DURABLE cool curve, not the idle quiet
/// one. The clear names cool and the closed loop must never write the quiet curve on the way
/// out -- the machine must not be hotter after a hand-back than the fail-safe baseline.
#[test]
fn the_system_hand_back_names_the_cool_curve() {
    let s = setup(vec![35], BTreeMap::new(), 3, None, None);
    std::fs::write(&s.config.mode_file, "system\n").expect("write the mode file");
    {
        let mut state = s.state.lock().unwrap();
        state.fan = "auto:quiet".to_owned();
        state.ec = Some(Curve::Quiet);
    }
    let (state, log) = drive(s);
    let st = state.lock().unwrap();
    assert_eq!(
        st.clear_curves,
        vec![Some(Curve::Cool)],
        "the hand-back must name cool: {log}"
    );
    assert!(
        !st.applies.contains(&Curve::Quiet),
        "the hand-back must not write the idle quiet curve: {log}"
    );
}

/// TASKS S1b: if a human sets a speed while our own release is still unconfirmed, THEY own the
/// fan. The retry must leave it alone, keep the marker, and publish `manual` -- releasing it
/// would both overwrite their speed and leave `manual` + `_FSL=0` (a status lie).
#[test]
fn a_manual_fan_set_while_the_release_is_pending_is_left_alone() {
    let mut events = BTreeMap::new();
    events.insert(2, EventKind::ManualMarker);
    let s = setup(vec![35], events, 8, Some(10), None);
    let marker = s.config.manual_fan_file.clone();
    let source_file = s.config.fan_source_file.clone();
    std::fs::write(&s.config.mode_file, "system\n").expect("write the mode file");
    {
        let mut state = s.state.lock().unwrap();
        state.fan_ok = false;
        // Round 31 S4: the hand-back is one `clear-power-limits` sequence. Make BOTH halves
        // fail so the fan stays pending and the human's marker arrives mid-retry (the state
        // this test is about); a successful clear would release the fan too.
        state.clear_ok = false;
        state.fan_duty = Some(20);
    }
    let (state, log) = drive(s);
    assert_eq!(
        fan_calls(&state),
        vec![(0, 0)],
        "the retry must not release a human-owned fan: {log}"
    );
    assert_eq!(
        state.lock().unwrap().fan_duty,
        Some(50),
        "the human's speed stays in force: {log}"
    );
    assert!(marker.exists(), "the marker is preserved: {log}");
    assert_eq!(
        published_fan_source(&source_file),
        "source=manual",
        "manual and _FSL agree; never ec/released: {log}"
    );
    assert!(log.contains("fan manual (left alone)"), "{log}");
}

// ---------------------------------------------------------------------------
// TASKS S2: a refused durable-curve pin is retried on the cool heartbeat
// ---------------------------------------------------------------------------

/// One refused pin must not be final: `last_firmware` advancing is not evidence that the pin
/// landed, so the loop retries once the cool heartbeat is due (and then stops on success).
#[test]
fn a_failed_pin_is_retried_on_the_cool_heartbeat() {
    let mut events = BTreeMap::new();
    events.insert(2, EventKind::PinOk);
    let s = setup(vec![35], events, 12, Some(10), None);
    {
        let mut state = s.state.lock().unwrap();
        state.pin_ok = false;
        state.aml.insert("CEFM".to_owned(), "0x0".to_owned());
        state.aml.insert("EPLE".to_owned(), "0x1".to_owned());
    }
    let (state, log) = drive(s);
    assert!(log.contains("pin_failed"), "{log}");
    assert!(log.contains("durable curve pinned"), "{log}");
    let state = state.lock().unwrap();
    assert_eq!(state.pin_at, vec![1000, 1010], "{log}");
}

/// A persistent refusal is retried at the heartbeat period, not per tick: the attempt time is
/// what bounds the rate, so the journal records one `pin_failed` per attempt.
#[test]
fn a_persistent_pin_failure_waits_between_attempts() {
    let s = setup(vec![35], BTreeMap::new(), 9, Some(10), None);
    {
        let mut state = s.state.lock().unwrap();
        state.pin_ok = false;
        state.aml.insert("CEFM".to_owned(), "0x0".to_owned());
        state.aml.insert("EPLE".to_owned(), "0x1".to_owned());
    }
    let (state, log) = drive(s);
    let state = state.lock().unwrap();
    assert_eq!(state.pin_at, vec![1000, 1010, 1020, 1030, 1040], "{log}");
    assert_eq!(log.matches("pin_failed").count(), 5, "{log}");
}

/// Off by default: the governor must not touch `0xCA`/`0xCB` unless asked.
#[test]
fn pl_is_off_unless_configured() {
    let (state, _log) = drive(setup(vec![35], BTreeMap::new(), 40, None, None));
    assert!(
        pl_writes(&state).is_empty(),
        "PL must be untouched by default"
    );
    assert!(!applies(&state).is_empty(), "the curve is still written");
}

/// ROADMAP §7 measured that the firmware clobbers a custom PL on wake, so it has
/// to be re-sent. The governor pairs every curve write with a PL write, and adds
/// a PL heartbeat for the clobbers the curve logic cannot see.
#[test]
fn pl_is_resent_with_every_curve_write_including_resume() {
    let mut events = BTreeMap::new();
    events.insert(80, EventKind::Resume);
    let mut setup = setup(vec![35], events, 90, None, None);
    setup.config.pl_watts = Some(6);
    let (state, log) = drive(setup);

    assert!(log.contains("resume: forcing"), "{log}");
    let applied = applies(&state);
    let written = pl_writes(&state);
    assert!(!applied.is_empty());
    // At least one PL write per curve write (the heartbeat may add more), and
    // never the other way round.
    assert!(written.len() >= applied.len(), "{written:?} vs {applied:?}");
    assert!(written.iter().all(|w| *w == (6, 6)), "{written:?}");
    // The point of A4: the wake must be followed by a PL re-send. Bounded
    // staleness is NOT asserted here -- a suspend necessarily creates a large
    // BOOTTIME gap (that is the clock the heartbeat is measured on); the
    // no-suspend test asserts the bound instead.
    let resumed = state
        .lock()
        .unwrap()
        .resumed_at
        .expect("resume event fired");
    let times = pl_at(&state);
    assert!(
        times.iter().any(|t| *t >= resumed),
        "PL must be re-sent after the wake: {times:?} vs resumed_at={resumed}"
    );
}

/// The PL heartbeat is what closes the short-sleep hole: a brief s2idle cycle
/// clobbers PL without tripping the 30 s resume-gap detector, and a profile
/// switch that leaves the claim equal to `desired` produces no curve write either.
#[test]
fn pl_heartbeat_bounds_staleness_without_any_curve_write() {
    // Warm, so `desired` stays Cool; a huge curve heartbeat keeps the curve quiet.
    let mut setup = setup(vec![52], BTreeMap::new(), 90, Some(100_000), None);
    setup.config.pl_watts = Some(6);
    setup.config.params.pl_reassert = 60;
    let (state, log) = drive(setup);

    let applied = applies(&state);
    let written = pl_writes(&state);
    assert!(
        written.len() > applied.len(),
        "the heartbeat must do the work: {written:?} vs {applied:?}"
    );
    let gaps = pl_gaps(&state);
    assert!(!gaps.is_empty(), "{written:?}");
    assert!(
        gaps.iter().all(|g| *g <= 60),
        "PL staleness must stay within pl_reassert: {gaps:?}"
    );
    assert!(log.contains("(heartbeat)"), "{log}");
}

/// TASKS S1 (F1): with the continuous fan holding the claim (`override:<n>`) the curve
/// write YIELDS, so `applied` is false. A firmware move was therefore only noticed by the
/// 60 s PL heartbeat; it must be paid on the SAME tick instead (≤10 s, and a 5 s tick).
#[test]
fn a_firmware_move_re_asserts_the_power_limit_without_waiting_for_the_heartbeat() {
    let mut events = BTreeMap::new();
    let moved_at_s = 1000 + 40 * 5;
    events.insert(40, EventKind::FirmwareMove);
    // Warm: the fan stays on, so the claim is `override:<n>` and the curve write yields.
    let mut setup = setup(vec![52], events, 60, None, None);
    setup.config.fan_continuous = true;
    setup.config.pl_watts = Some(6);
    setup.config.params.pl_reassert = 60;
    // The executor's view of the policy layer, as it is before the move.
    {
        let mut state = setup.state.lock().unwrap();
        state.aml.insert("CEFM".to_owned(), "0x0".to_owned());
        state.aml.insert("EPLE".to_owned(), "0x1".to_owned());
    }
    let (state, log) = drive(setup);

    assert!(log.contains("firmware policy moved"), "{log}");
    assert!(log.contains("(firmware drift)"), "{log}");
    // The fan was never released: the drift must not look like a manual hand-back.
    assert!(fan_duty(&state).is_some(), "the fan was released: {log}");
    let times = pl_at(&state);
    let after: Vec<u64> = times.iter().copied().filter(|t| *t >= moved_at_s).collect();
    assert!(
        after.first().is_some_and(|t| *t - moved_at_s <= 10),
        "the PL must be re-asserted within 10 s of the move: {times:?} moved_at={moved_at_s}"
    );
}

/// A refused PL write must be reported without failing the round: the curve is
/// the safety-relevant write, and PL's worst case is the firmware's own limit.
#[test]
fn pl_refusal_warns_but_does_not_break_the_curve_write() {
    let mut setup = setup(vec![35], BTreeMap::new(), 40, None, None);
    setup.config.pl_watts = Some(6);
    setup.state.lock().unwrap().pl_ok = false;
    setup.state.lock().unwrap().skin_c = Some(30); // comfortable: the release state is quiet
    let (state, log) = drive(setup);

    // closeout-4: the release state is QUIET, so an idle machine never writes the cooling curve.
    assert!(
        !applies(&state).is_empty() && applies(&state).iter().all(|c| *c == Curve::Quiet),
        "idle -> quiet only: {:?}",
        applies(&state)
    );
    // The curve write is what matters; the refused PL is retried at the PL
    // heartbeat, never in a tight loop.
    assert!(
        pl_writes(&state).len() >= applies(&state).len(),
        "every curve write still attempts PL: {log}"
    );
    assert!(log.contains("warn:") && log.contains("refused"), "{log}");
    assert!(!log.contains("FATAL"), "{log}");
}

/// Shadow mode must announce the PL it *would* set and touch nothing.
#[test]
fn shadow_mode_does_not_write_pl() {
    let mut setup = setup(vec![35], BTreeMap::new(), 40, None, None);
    setup.config.dry_run = true;
    setup.config.pl_watts = Some(6);
    let (state, log) = drive(setup);

    assert!(pl_writes(&state).is_empty(), "dry-run must not write PL");
    assert!(
        log.contains("pl=6/6W") && log.contains("[dry-run]"),
        "{log}"
    );
}

// ---------------------------------------------------------------------------
// S1: bootstrap / reconcile-on-profile-change / manual / resume
// ---------------------------------------------------------------------------

#[test]
fn s1_full_lifecycle() {
    let mut events = BTreeMap::new();
    events.insert(50, EventKind::ProfileChange);
    events.insert(60, EventKind::Manual);
    events.insert(70, EventKind::ManualClear);
    events.insert(80, EventKind::Resume);
    let s = setup(vec![35], events, 90, None, None);
    s.state.lock().unwrap().skin_c = Some(30); // comfortable: the release state is quiet
    let (state, log) = drive(s);

    // closeout-4: quiet IS the release state, so the whole lifecycle rides the eco curve.
    assert!(
        applies(&state).len() >= 3 && applies(&state).iter().all(|c| *c == Curve::Quiet),
        "every curve write is quiet: {:?}",
        applies(&state)
    );
    assert!(log.contains("bootstrap@45s"), "{log}");
    // r213 A-lite: the landed 45 supersedes 180, so the later bootstrap point is gone.
    assert!(
        !log.contains("bootstrap@180s"),
        "180 must be skipped after a landed 45: {log}"
    );
    assert!(
        log.contains("reconcile: cur=cool -> desired=quiet"),
        "{log}"
    );
    assert!(log.contains("resume: forcing"), "{log}");
    assert!(!log.contains("FATAL"), "{log}");
    assert!(!log.contains("warn:"), "{log}");
}

// ---------------------------------------------------------------------------
// S2: manual override held across bootstrap must not clobber
// ---------------------------------------------------------------------------

#[test]
fn s2_manual_holds_across_bootstrap() {
    let mut events = BTreeMap::new();
    events.insert(2, EventKind::Manual);
    let (state, log) = drive(setup(vec![35], events, 40, None, None));
    assert!(applies(&state).is_empty());
    assert!(log.contains("manual override active, skipping"), "{log}");
}

// ---------------------------------------------------------------------------
// S3: stale-state profile-switch failure healed by periodic re-assert
// ---------------------------------------------------------------------------

#[test]
fn s3_periodic_reassert_heals_ec() {
    let mut events = BTreeMap::new();
    events.insert(50, EventKind::EcoFailure);
    let (state, log) = drive(setup(vec![52], events, 80, Some(60), None));

    {
        let s = state.lock().unwrap();
        assert_eq!(&s.applies[..2], &[Curve::Cool, Curve::Cool]);
        assert_eq!(s.ec, Some(Curve::Cool));
        assert!(s.applies.len() >= 2);
    }
    assert!(log.contains("periodic re-assert"), "{log}");
}

// ---------------------------------------------------------------------------
// S4: periodic re-assert must NOT clobber a manual override
// ---------------------------------------------------------------------------

#[test]
fn s4_manual_blocks_periodic_and_bootstrap() {
    let mut events = BTreeMap::new();
    events.insert(2, EventKind::Manual);
    let (state, _log) = drive(setup(vec![52], events, 40, Some(30), None));
    assert!(applies(&state).is_empty());
}

// ---------------------------------------------------------------------------
// S5: asymmetric heartbeat — desired=quiet (and cool-while-cold) uses long period
// ---------------------------------------------------------------------------

#[test]
fn s5_no_periodic_in_safe_direction() {
    let s = setup(vec![35], BTreeMap::new(), 90, Some(30), Some(100_000));
    s.state.lock().unwrap().skin_c = Some(30); // comfortable: the release state is quiet
    let (state, log) = drive(s);
    assert!(!log.contains("periodic re-assert"), "{log}");
    // r213 A-lite: the first tick writes, the landed 45 supersedes 180 -> two writes.
    assert!(
        applies(&state).len() == 2 && applies(&state).iter().all(|c| *c == Curve::Quiet),
        "{log}"
    );
    assert!(
        !log.contains("bootstrap@180s"),
        "180 must be skipped after a landed 45: {log}"
    );
}

/// Shadow mode must log the decision but never touch the hardware.
#[test]
fn shadow_mode_never_writes() {
    let mut setup = setup(vec![35], BTreeMap::new(), 40, None, None);
    setup.config.dry_run = true;
    let (state, log) = drive(setup);
    assert!(applies(&state).is_empty(), "dry-run must not write");
    assert!(log.contains("would apply"), "{log}");
}

// ---------------------------------------------------------------------------
// H3: the CLI's manual marker owns the fan_source classification
// ---------------------------------------------------------------------------

#[test]
fn a_manual_marker_publishes_manual_even_with_an_auto_claim() {
    let s = setup(vec![35], BTreeMap::new(), 10, None, None);
    std::fs::write(
        &s.config.manual_fan_file,
        "source=fan-speed\nspeed=50\nboottime=999\nboot_id=test-boot\n",
    )
    .expect("write the manual marker");
    let source_file = s.config.fan_source_file.clone();
    let (_, _log) = drive(s);
    let text = std::fs::read_to_string(source_file).expect("the governor publishes a source");
    assert!(
        text.contains("source=manual"),
        "a live marker must win over the claim: {text}"
    );
}

/// TASKS S9: the reader treats a source older than 180 s as `unknown`, so an UNCHANGED value
/// must still be re-stamped -- otherwise a healthy idle governor would look dead after three
/// minutes.
#[test]
fn an_unchanged_fan_source_is_still_refreshed() {
    let s = setup(vec![35], BTreeMap::new(), 26, None, None); // 130 s at 5 s
    let (state, log) = drive(s);
    let writes = state.lock().unwrap().fan_source_writes;
    assert!(
        writes >= 2,
        "the source must be re-stamped on the 60 s heartbeat, got {writes}: {log}"
    );
}

#[test]
fn without_the_marker_the_auto_claim_stays_ec() {
    let s = setup(vec![35], BTreeMap::new(), 10, None, None);
    let source_file = s.config.fan_source_file.clone();
    let (_, _log) = drive(s);
    let text = std::fs::read_to_string(source_file).expect("the governor publishes a source");
    assert!(
        text.contains("source=ec"),
        "no marker, no continuous fan: the EC owns it: {text}"
    );
}

/// TASKS S2: a manual marker owns the fan. The continuous loop must write NOTHING while it is
/// live (the old code overwrote the human's speed on the next duty change), and must take the
/// fan back within one tick of the marker going away.
#[test]
fn a_live_manual_marker_is_never_overwritten_by_the_continuous_loop() {
    let mut events = BTreeMap::new();
    events.insert(10, EventKind::ManualMarker);
    events.insert(30, EventKind::ManualClear);
    let mut s = setup(vec![35], events, 40, None, None);
    s.config.fan_continuous = true;
    s.state.lock().unwrap().skin_c = Some(50); // the loop wants a high duty

    let (state, log) = drive(s);
    let st = state.lock().unwrap();
    let during: Vec<(u64, u8)> = st
        .fan_calls
        .iter()
        .copied()
        .filter(|(tick, _)| (10..30).contains(tick))
        .collect();
    assert!(
        during.is_empty(),
        "the continuous loop wrote the fan while the human owned it: {during:?}\n{log}"
    );
    let after: Vec<(u64, u8)> = st
        .fan_calls
        .iter()
        .copied()
        .filter(|(tick, pct)| *tick >= 30 && *pct > 0)
        .collect();
    assert!(
        !after.is_empty(),
        "the loop must re-acquire the fan after the marker is gone: {log}"
    );
    assert!(
        log.contains("_FSL acquired: sv now owns the fan"),
        "the re-acquire must be journalled: {log}"
    );
}

/// TASKS S3: a permanently refusing apply is retried on the 60 s bound, not on the 5 s loop.
/// Before this gate the failed action left `last_reassert` untouched, so `cur != desired`
/// re-triggered the whole `Fsl(0)+SEFM+SEPL+0x79` sequence every tick -- a real EC write storm.
#[test]
fn a_refused_apply_is_retried_on_the_backoff_not_every_tick() {
    let s = setup(vec![35], BTreeMap::new(), 61, None, None); // 300 s at 5 s
    {
        let mut state = s.state.lock().unwrap();
        state.fan = "auto:quiet".to_owned();
        state.ec = Some(Curve::Quiet);
        state.apply_ok = false;
    }
    let (state, log) = drive(s);
    let at = state.lock().unwrap().apply_at.clone();
    assert!(
        (2..=6).contains(&at.len()),
        "5 min of refusals must attempt <= 6 times, got {}: {at:?}\n{log}",
        at.len()
    );
    for pair in at.windows(2) {
        assert_eq!(
            pair[1] - pair[0],
            60,
            "attempts must be one minute apart, got {at:?}"
        );
    }
    assert!(
        log.matches("reconcile:").count() <= 6,
        "the journal must not repeat every tick: {log}"
    );
}

/// TASKS S5: `--dry-run` must not forge liveness or rewrite the published fan source. The old
/// code touched both unconditionally, which let a shadow run mask a dead governor and poison
/// the soak evidence.
#[test]
fn a_dry_run_writes_neither_heartbeat_nor_fan_source() {
    let mut s = setup(vec![35], BTreeMap::new(), 5, None, None);
    s.config.dry_run = true;
    let heartbeat = s.config.mode_file.with_extension("heartbeat");
    s.config.heartbeat = Some(heartbeat.clone());
    let source_file = s.config.fan_source_file.clone();
    let (state, _log) = drive(s);
    assert!(!heartbeat.exists(), "a dry run must not touch the beacon");
    assert!(
        !source_file.exists(),
        "a dry run must not publish a fan source"
    );
    assert_eq!(state.lock().unwrap().fan_source_writes, 0);
}

/// TASKS S6: a heartbeat that cannot be written used to fail silently (`let _ =`). The only
/// symptom was the sentinel restarting a healthy governor 150 s later, with no journal entry.
#[test]
fn a_failing_heartbeat_is_named_once() {
    let s = setup(vec![35], BTreeMap::new(), 10, None, None);
    s.state.lock().unwrap().heartbeat_fails = true;
    let (_state, log) = drive(s);
    assert_eq!(
        log.matches("heartbeat write failed").count(),
        1,
        "the failure must be named exactly once, not every tick: {log}"
    );
}

// ---------------------------------------------------------------------------
// S6: missing temperature sensor — skip decisions, then resume on recovery.
// (DESIGN.md §6 acceptance explicitly lists "sensor missing".)
// ---------------------------------------------------------------------------

#[test]
fn s6_missing_sensor_fails_safe_then_recovers() {
    let mut events = BTreeMap::new();
    events.insert(5, EventKind::SensorOff);
    events.insert(20, EventKind::SensorOn);
    // Stop before the 180s point so only the recovered 45s point is in scope.
    let (state, log) = drive(setup(vec![35], events, 30, None, None));

    assert!(
        log.contains("no temperature sensor; fail-safe cool + release"),
        "{log}"
    );
    // TASKS S4: the loss is the emergency, not a reason to stop writing. One fail-safe
    // action (cool curve + PL release) on the edge, then nothing until recovery.
    assert!(
        log.contains("sensor lost: fail-safe cool + release"),
        "{log}"
    );
    assert!(log.contains("temperature sensor back"), "{log}");
    assert_eq!(
        state.lock().unwrap().clear_curves,
        vec![Some(Curve::Cool)],
        "exactly one fail-safe release: {log}"
    );
    // Round 30 S8: the loss is ONE `clear_power_limits(Some(Cool))` sequence (no separate
    // `apply_profile`), so the only curve write is the recovered reconcile.
    assert_eq!(applies(&state), vec![Curve::Cool], "{log}");
    assert!(!log.contains("FATAL"), "{log}");
}

/// TASKS S4: the old code skipped `step_and_act` entirely when the sensor vanished, so
/// `mode=system` never handed back at all. The hand-back must happen anyway -- with the cool
/// curve -- because the firmware owning a cool fan is the only safe state left.
#[test]
fn a_sensor_loss_in_system_mode_still_hands_back() {
    let s = setup(vec![35], BTreeMap::new(), 4, None, None);
    let source_file = s.config.fan_source_file.clone();
    std::fs::write(&s.config.mode_file, "system\n").expect("write the mode file");
    s.state.lock().unwrap().sensor_off = true;
    let (state, log) = drive(s);
    let st = state.lock().unwrap();
    assert_eq!(st.clear_curves, vec![Some(Curve::Cool)], "{log}");
    assert!(
        st.fan_calls.is_empty(),
        "round 31 S4: the successful clear covers the fan too, no separate release: {log}"
    );
    drop(st);
    assert_eq!(published_fan_source(&source_file), "source=ec", "{log}");
}

// ---------------------------------------------------------------------------
// T8: the skin safety gate
// ---------------------------------------------------------------------------

/// 2026-11-05: the skin red line (`skin_gate_c`, default 42 C). The previous rule let a hot
/// skin stay on the eco curve because "the continuous fan owns the hot side" -- true for THIS
/// machine's config, false for the default and rollback configs, which have no fan loop. The
/// measured cost of the gap: `quiet` ran 12.9 C hotter than `cool` at 20 W (skin 48.2 C, past
/// the 43 C hard line). A skin at/above the gate now pins the cooling curve; with the
/// continuous fan the fan loop runs too and masks the curve while `_FSL` is held.
#[test]
fn a_hot_skin_pins_the_cooling_curve() {
    let setup = setup(vec![35], BTreeMap::new(), 80, None, None);
    setup.state.lock().unwrap().skin_c = Some(48);
    let (state, log) = drive(setup);
    assert!(
        !applies(&state).is_empty(),
        "the governor still writes the curve"
    );
    assert!(
        applies(&state).iter().all(|c| *c == Curve::Cool),
        "a skin above the red line must pin the cooling curve: {:?}",
        applies(&state)
    );
    assert!(!log.contains("FATAL"), "{log}");
}

/// Hysteresis: the curve starts on `cool`, and a skin inside the band (40 C, between the 42 C
/// gate and the 39 C release) must HOLD `cool`, not flap back to quiet. Without the band this
/// would apply quiet as soon as the trust vote passes.
#[test]
fn a_skin_inside_the_hysteresis_band_holds_cool() {
    let mut s = setup(vec![42], BTreeMap::new(), 6, None, None);
    // Isolate the gate from the 120 s trust settle window; the live default is true.
    s.config.skin_trust = false;
    s.state.lock().unwrap().skin_c = Some(40);
    let (state, log) = drive(s);
    assert!(
        !applies(&state).contains(&Curve::Quiet),
        "inside the band the previous cool must hold: {:?}\n{log}",
        applies(&state)
    );
}

/// T8: the curve decision follows the SKIN, not the package temperature.
#[test]
fn the_curve_decides_on_the_skin_not_the_package() {
    // Skin comfortable (30 C), package warm but below the die reflex (45 C): the release state
    // is quiet (closeout-4), so the curve follows the skin and never the package.
    let s = setup(vec![45], BTreeMap::new(), 80, None, None);
    s.state.lock().unwrap().skin_c = Some(30);
    let (state, _) = drive(s);
    assert!(
        applies(&state).contains(&Curve::Quiet),
        "a cool skin must relax to quiet: {:?}",
        applies(&state)
    );
}

/// T8: the die reflex — skin-first must still never cook the die (SKIN-THERMAL §12.1-8).
#[test]
fn the_die_reflex_wins_over_a_cool_skin() {
    let s = setup(vec![95], BTreeMap::new(), 80, None, None);
    s.state.lock().unwrap().skin_c = Some(30); // a cool skin would otherwise relax
    let (state, _) = drive(s);
    assert!(
        !applies(&state).contains(&Curve::Quiet),
        "a hot die must force cool even skin-first: {:?}",
        applies(&state)
    );
}

/// §10②: once the trust vote fails, the curve must fail SAFE to cool and never release to the
/// eco curve again. (2026-10-12 closeout-4: the release state itself is now quiet, so the EARLY
/// ticks before the settle window closes do apply quiet -- what this test pins is that no quiet
/// is applied AFTER the vote fails.)
#[test]
fn an_untrusted_skin_forces_cool_over_a_stuck_low_reading() {
    // skin stays at 3 C (below the plausible range, so the vote fails); the die is comfortable.
    let s = setup(vec![45], BTreeMap::new(), 60, None, None);
    s.state.lock().unwrap().skin_c = Some(3);
    let (state, log) = drive(s);
    assert!(
        log.contains("skin trust lost"),
        "the stuck-low sensor must lose trust: {log}"
    );
    let applied = applies(&state);
    assert_eq!(
        applied.last(),
        Some(&Curve::Cool),
        "after the vote fails the curve must pin cool: {applied:?}"
    );
    assert!(!log.contains("FATAL"), "{log}");
}

/// Configure the fake world for the continuous-fan path. The defaults are off, so without
/// this the daemon never calls `set_fan_speed` (that gap is what hid the 2026-11-05 fixes).
fn enable_fan(s: &mut Setup) {
    s.config.fan_continuous = true;
    s.config.fan_target_c = 34;
    s.config.fan_kp_pct_c = 6;
    s.config.fan_deadband_c = 0;
    s.config.fan_rate_pct = 100;
}

/// 2026-11-05 (`31421f9`): a REFUSED fan write must not become the PI baseline. If it did, the
/// next tick would compute the same duty, see `duty == fan_duty`, and never retry -- the fan
/// stays at the old speed while the log claims it moved. Fails if the `outcome.ok` branch is
/// removed: `fan_calls` would then contain a single attempt.
#[test]
fn a_refused_fan_write_is_not_recorded_and_is_retried() {
    let mut s = setup(vec![50], BTreeMap::new(), 5, None, None);
    enable_fan(&mut s);
    {
        let mut state = s.state.lock().unwrap();
        state.skin_c = Some(40); // target 34, Kp 6 -> a stable 36 % request
        state.fan_ok = false;
    }
    let (state, log) = drive(s);

    let calls = fan_calls(&state);
    // Round 27 S7: the retry is BOUNDED (RETRY_BACKOFF_S), not one write per 5 s tick.
    assert_eq!(
        calls.len(),
        1,
        "5 ticks (25 s) must make exactly one attempt, not one per tick: {calls:?}\n{log}"
    );
    assert!(calls.iter().all(|(_, pct)| *pct > 0), "{calls:?}");
    assert_eq!(
        fan_duty(&state),
        None,
        "a refusal must not be recorded as the confirmed duty"
    );
    assert!(log.contains("REFUSED"), "{log}");
    // Our own refused write must not be journalled as an external release.
    assert!(!log.contains("external release"), "{log}");
    assert!(!log.contains("claim no longer matches"), "{log}");
}

/// TASKS S7 (round 27): three refusals in a row fall back to the EC curve (pinned cool),
/// stop fighting the executor, and retry only after a cool heartbeat. Fails if the loop
/// keeps writing every 5 s or leaves the fan on the stale `quiet` curve.
#[test]
fn repeated_fan_refusals_fall_back_to_the_cool_curve() {
    let mut s = setup(vec![50], BTreeMap::new(), 40, None, None);
    enable_fan(&mut s);
    {
        let mut state = s.state.lock().unwrap();
        state.skin_c = Some(40);
        state.fan_ok = false;
    }
    let (state, log) = drive(s);

    let calls = fan_calls(&state);
    assert_eq!(
        calls.len(),
        3,
        "one attempt per RETRY_BACKOFF_S, then the fallback: {calls:?}\n{log}"
    );
    assert!(
        log.contains("falling back to the EC curve"),
        "the fallback must be named: {log}"
    );
    assert!(
        applies(&state).contains(&Curve::Cool),
        "the fallback must pin the SAFE curve: {:?}\n{log}",
        applies(&state)
    );
    assert_eq!(
        log.matches("REFUSED").count(),
        1,
        "only the first refusal is named, not every attempt: {log}"
    );
    assert_eq!(
        fan_duty(&state),
        None,
        "the fallback leaves the EC to own it"
    );
}

/// TASKS S4 (round 28): if the fallback's cool write is REFUSED too, the EC still holds the
/// old `_FSL`. The loop must keep the release pending and publish `released` -- recording a
/// release that never landed would make the next tick read our own `override:<old>` + duty 0
/// as a false `manual`.
#[test]
fn a_refused_fallback_curve_keeps_the_release_pending() {
    let mut s = setup(vec![50], BTreeMap::new(), 40, None, None);
    enable_fan(&mut s);
    let source_file = s.config.fan_source_file.clone();
    {
        let mut state = s.state.lock().unwrap();
        state.skin_c = Some(40);
        state.fan_ok = false;
        state.apply_ok = false;
    }
    let (state, log) = drive(s);

    assert!(
        log.contains("fallback curve write failed"),
        "the failed fallback must be named: {log}"
    );
    assert!(
        log.contains("_FSL may still be held"),
        "the journal must not imply a release that did not land: {log}"
    );
    assert_eq!(
        published_fan_source(&source_file),
        "source=released",
        "a refused fallback must not become a false `manual`: {log}"
    );
    assert!(
        !log.contains("external release"),
        "our own stale override is not an external release: {log}"
    );
    assert_eq!(
        fan_duty(&state),
        None,
        "a refused curve write confirms nothing"
    );
    // Bounded: one attempt per RETRY_BACKOFF_S, then the failed fallback -- not a 5 s storm.
    assert_eq!(
        fan_calls(&state).len(),
        3,
        "the fallback must not become a write storm: {:?}\n{log}",
        fan_calls(&state)
    );
}

#[test]
fn a_reconnect_forces_a_release_even_when_the_duty_is_zero() {
    let mut s = setup(vec![35], BTreeMap::new(), 8, None, None);
    enable_fan(&mut s);
    {
        let mut state = s.state.lock().unwrap();
        state.skin_c = Some(30); // below the target -> duty 0
        state.telemetry_down = Some((3, 4));
    }
    let (state, log) = drive(s);

    let calls = fan_calls(&state);
    assert!(
        calls.iter().any(|(tick, pct)| *tick == 0 && *pct == 0),
        "the fresh process must release once at startup: {calls:?}\n{log}"
    );
    assert!(
        calls.iter().any(|(tick, pct)| *tick >= 5 && *pct == 0),
        "the reconnect at tick 5 must release the EC-held _FSL again: {calls:?}\n{log}"
    );
}

/// TASKS S2 (F3): a restarted executor does not know what cap the EC still holds, and its
/// `limits_known` says so. The governor must re-send its own PL on the reconnect tick, not up
/// to `pl_reassert` later (that would leave `sv status` saying "unknown" for a minute).
#[test]
fn a_reconnect_resends_the_power_limit_on_the_same_tick() {
    let mut s = setup(vec![35], BTreeMap::new(), 10, None, None);
    s.config.pl_watts = Some(6);
    s.config.params.pl_reassert = 60;
    {
        let mut state = s.state.lock().unwrap();
        state.telemetry_down = Some((3, 4)); // the executor is away for two ticks
        state.skin_c = Some(30);
    }
    let (state, log) = drive(s);

    let rows = pl_at(&state);
    let reconnect_s = 1000 + 5 * 5;
    assert!(
        rows.contains(&reconnect_s),
        "the reconnect tick must carry a PL write: {rows:?}\n{log}"
    );
}

/// §10⑤: a protocol mismatch is fatal BY DESIGN -- the loop stops (systemd restarts the unit)
/// rather than driving the fan on a status shape it no longer understands. The stop is logged.
#[test]
fn a_protocol_mismatch_is_fatal_and_logged() {
    let s = setup(vec![40], BTreeMap::new(), 5, None, None);
    s.state.lock().unwrap().fan = "garbage".to_owned();
    let Setup {
        state,
        journal,
        config,
    } = s;
    let err = run(
        FakeClock(state.clone()),
        FakeTemps(state.clone()),
        FakeHw(state.clone()),
        journal.clone(),
        FakeHost(state.clone()),
        config,
    )
    .expect_err("a protocol mismatch must stop the loop");
    assert!(matches!(err, sv_core::DaemonError::Protocol(_)), "{err:?}");
    assert!(journal.joined().contains("FATAL"), "{}", journal.joined());
}

// ---------------------------------------------------------------------------
// Round 26: ownership family (S1/S2/S3/S4) on faithful fakes (S5)
// ---------------------------------------------------------------------------

/// TASKS S5: the fake executor must model the REAL claim/`_FSL` lifecycle, or a test can pass
/// while the governor loses the fan. `claim_for` in `sv-hw` is the truth this pins.
#[test]
fn the_fake_executor_models_the_claim_and_fsl_lifecycle() {
    let s = setup(vec![35], BTreeMap::new(), 1, None, None);
    let hw = FakeHw(s.state.clone());

    // SetFanSpeed{N} -> `override:N`, `_FSL` = N.
    assert!(hw.set_fan_speed(50).ok);
    let state = s.state.lock().unwrap();
    assert_eq!(state.fan, "override:50");
    assert_eq!(state.fan_duty, Some(50));
    drop(state);

    // A curve write starts with `Fsl(0)`: the override is gone, the claim follows the curve.
    assert!(hw.apply_profile(Curve::Quiet).ok);
    let state = s.state.lock().unwrap();
    assert_eq!(state.fan, "auto:quiet");
    assert_eq!(state.fan_duty, None);
    assert_eq!(state.ec, Some(Curve::Quiet));
    drop(state);

    // SetFanSpeed{0} is `override:0` (Unknown), NOT bare `auto` -- only ReleaseFanSpeed is.
    assert!(hw.set_fan_speed(0).ok);
    assert_eq!(s.state.lock().unwrap().fan, "override:0");

    // ClearPowerLimits starts with `Fsl(0)` and re-asserts the named curve.
    assert!(hw.set_fan_speed(40).ok);
    assert!(hw.clear_power_limits(Some(Curve::Cool)).ok);
    let state = s.state.lock().unwrap();
    assert_eq!(state.fan_duty, None);
    assert_eq!(state.fan, "auto:cool");
    assert_eq!(state.ec, Some(Curve::Cool));
    drop(state);

    // A refused clear changed nothing: no claim/curve may be adopted for a write that failed.
    s.state.lock().unwrap().clear_ok = false;
    assert!(!hw.clear_power_limits(Some(Curve::Quiet)).ok);
    let state = s.state.lock().unwrap();
    assert_eq!(state.ec, Some(Curve::Cool));
    assert_eq!(state.fan, "auto:cool");
}

/// TASKS S1 (round 26): the `mode=system` hand-back retries its PL half while a human owns the
/// fan. That half starts with `Fsl(0)`, so the old code released the human's fan and left a
/// marker claiming it was still theirs. The retry must be deferred instead.
#[test]
fn a_manual_fan_survives_the_pl_half_of_the_system_hand_back() {
    let mut events = BTreeMap::new();
    events.insert(2, EventKind::ManualMarker);
    events.insert(4, EventKind::ClearOk);
    let s = setup(vec![35], events, 12, Some(10), None);
    {
        let mut state = s.state.lock().unwrap();
        state.fan_ok = false; // the hand-back's fan release is refused
        state.clear_ok = false; // and its PL clear is refused
        std::fs::write(state.mode_file.clone(), "system\n").expect("switch to system mode");
    }
    let marker = s.config.manual_fan_file.clone();
    let source = s.config.fan_source_file.clone();
    let (state, log) = drive(s);

    assert!(marker.exists(), "the human's marker must survive: {log}");
    let st = state.lock().unwrap();
    assert_eq!(st.fan, "override:50", "the human's claim must survive");
    assert_eq!(st.fan_duty, Some(50), "the human's _FSL must survive");
    assert!(
        !st.fan_calls
            .iter()
            .any(|(tick, pct)| *tick >= 2 && *pct == 0),
        "no release may be sent while the marker owns the fan: {:?}\n{log}",
        st.fan_calls
    );
    assert!(
        !st.clear_at.iter().any(|at| *at > 1000),
        "the PL retry must be deferred, not sent: {:?}\n{log}",
        st.clear_at
    );
    drop(st);
    assert!(
        log.contains("PL retry deferred while the manual fan owns the fan"),
        "the deferral must be named, not silent: {log}"
    );
    assert!(
        !log.contains("PL ok=true"),
        "the hand-back must not claim it cleared the PL: {log}"
    );
    assert_eq!(published_fan_source(&source), "source=manual");
}

/// TASKS S3 (N1): our own continuous duty must not be consumed as a human override. The point
/// stays pending and fires once the fan is released.
#[test]
fn own_duty_does_not_consume_the_bootstrap_point() {
    let mut events = BTreeMap::new();
    events.insert(30, EventKind::SkinCold);
    let mut s = setup(vec![45], events, 45, None, None);
    s.config.fan_continuous = true;
    // Target 30 keeps the demand at 44 % (skin 41 is below the 43 C hard line): the fan is
    // clearly ours, and a cold skin can bleed it to 0 inside the run.
    s.config.fan_target_c = 30;
    s.state.lock().unwrap().skin_c = Some(41);
    let (state, log) = drive(s);

    assert!(
        !log.contains("manual override active"),
        "our own duty is not a manual override: {log}"
    );
    assert_eq!(
        log.matches("bootstrap@45s deferred").count(),
        1,
        "one deferral per point, not one per tick: {log}"
    );
    assert!(
        log.contains("bootstrap@45s: forcing desired="),
        "the deferred point must fire after the release (it was not consumed): {log}"
    );
    // The release really happened: the last duty call is 0.
    let calls = fan_calls(&state);
    assert!(
        calls.iter().any(|(_, pct)| *pct == 0),
        "the fan must be released before the catch-up: {calls:?}"
    );
}

/// TASKS S3 boundary: `fan_release_pending=true` + duty>0 + claim `override:<duty>` is still
/// OUR fan. Keying on `FanSource::Continuous` (which requires `!release_pending`) would call it
/// a manual override here.
#[test]
fn a_refused_release_does_not_look_like_a_manual_override() {
    let mut events = BTreeMap::new();
    // Acquire the fan in `sv` mode, then make the executor refuse the system hand-back so the
    // release never lands; switch back to `sv` with `_FSL` still held.
    events.insert(2, EventKind::FanRefuse);
    events.insert(3, EventKind::ModeSystem);
    events.insert(6, EventKind::ModeSv);
    let mut s = setup(vec![45], events, 20, None, None);
    s.config.fan_continuous = true;
    s.config.fan_target_c = 30;
    {
        let mut state = s.state.lock().unwrap();
        state.skin_c = Some(41);
        state.clear_ok = false; // the PL half fails too, so nothing is released
    }
    let (_state, log) = drive(s);

    assert!(
        !log.contains("manual override active"),
        "a refused release is not a human takeover: {log}"
    );
    assert!(
        log.contains("bootstrap@45s deferred"),
        "the point must be deferred, not consumed: {log}"
    );
    assert!(
        !log.contains("bootstrap@45s: forcing"),
        "the deferred point must not fire while _FSL still looks held: {log}"
    );
}

/// TASKS S4: an external writer can release `_FSL` behind the governor's back. The loop must
/// notice (the claim moved while our duty still says we own it) and re-acquire.
#[test]
fn an_external_release_is_detected_and_reacquired() {
    let mut events = BTreeMap::new();
    events.insert(30, EventKind::ExternalRelease);
    let mut s = setup(vec![45], events, 40, None, None);
    s.config.fan_continuous = true;
    s.state.lock().unwrap().skin_c = Some(45);
    let source = s.config.fan_source_file.clone();
    let (state, log) = drive(s);

    assert!(
        log.contains("claim no longer matches our duty"),
        "the release must be named (neutral wording): {log}"
    );
    let calls = fan_calls(&state);
    assert!(
        calls.iter().any(|(tick, pct)| *tick >= 30 && *pct > 0),
        "the loop must re-acquire after the external release: {calls:?}\n{log}"
    );
    assert_eq!(
        published_fan_source(&source),
        "source=continuous",
        "the published source must be continuous again: {log}"
    );
    // No external event, no release: the steady state before tick 30 must not keep writing.
    assert!(
        !calls
            .iter()
            .any(|(tick, pct)| (10..30).contains(tick) && *pct != 16),
        "a steady demand must not churn the fan: {calls:?}"
    );
}

// ---------------------------------------------------------------------------
// Round 33 S3: the `auto` intent (AC load -> performance, battery -> power-saver)
// ---------------------------------------------------------------------------

fn auto_setup(max_iters: u64, power: Option<f64>, intent: &str, battery: bool) -> Setup {
    let mut s = setup(vec![35], BTreeMap::new(), max_iters, None, None);
    // The tier's envelope is what the auto layer switches; the production config has this on.
    s.config.pl_per_tier = true;
    {
        let mut state = s.state.lock().unwrap();
        state.intent = intent.to_owned();
        state.power_w = power;
        state.on_battery = Some(battery);
    }
    s
}

#[test]
fn auto_idle_stays_balanced_and_publishes_the_choice() {
    let s = auto_setup(6, Some(3.0), "auto", false);
    s.state.lock().unwrap().busy_pct = Some(13);
    s.state.lock().unwrap().busy_cores = Some(1);
    let (state, log) = drive(s);
    assert_eq!(
        state.lock().unwrap().auto_tier.as_deref(),
        Some(
            "tier=balanced\nbusy=13\ncores=1/8\nload=3.00\nreason=idle\nboottime=1000\nsince=\nentry_since=\nexit_since="
        ),
        "{log}"
    );
    assert_eq!(
        state.lock().unwrap().pl_writes.last().copied(),
        Some((17, 17)),
        "balanced's 17 W envelope (TASKS r35 S2): {log}"
    );
    assert!(!log.contains("auto: performance"), "{log}");
}

#[test]
fn auto_load_upgrades_to_performance_after_the_entry_window() {
    // 14 W: above the 13 W entry. Round 33.2 S1: the entry window is 5 s, so the upgrade must
    // land within two 5 s ticks (tick 0 sets the timer, tick 1 is 5 s later).
    let s = auto_setup(12, Some(14.0), "auto", false);
    s.state.lock().unwrap().busy_pct = Some(100);
    s.state.lock().unwrap().busy_cores = Some(8);
    let (state, log) = drive(s);
    assert!(
        log.contains("auto: performance (load 14.0W; load)"),
        "{log}"
    );
    let st = state.lock().unwrap();
    assert!(
        st.auto_tier
            .as_deref()
            .unwrap_or("")
            .contains("tier=performance"),
        "{:?}",
        st.auto_tier
    );
    // TASKS r156 S3: the core shape is published with the same decision, not 60 s later.
    assert!(
        st.auto_tier.as_deref().unwrap_or("").contains("cores=8/8"),
        "auto_cores must be current at the upgrade: {:?}",
        st.auto_tier
    );
    let first_perf = st
        .pl_writes
        .iter()
        .zip(st.pl_at.iter())
        .find(|((pl1, pl2), _)| (*pl1, *pl2) == (17, 20))
        .map(|(_, at)| *at)
        .expect("a performance PL write");
    assert!(
        first_perf <= 1010,
        "the 10 s entry must upgrade within two ticks, got {first_perf}"
    );
    assert_eq!(
        st.pl_writes.last().copied(),
        Some((17, 20)),
        "performance's continuous 17 W + 20 W short cap (TASKS r35 S2): {log}"
    );
}

#[test]
fn auto_downgrade_has_no_high_power_tail() {
    // 15 W load: auto upgrades to performance (17/20 after TASKS r35 S2) at tick 6. At tick 10
    // the user switches to the fixed `balanced`; the very next PL write must already be 17/17,
    // not a 20 W tail for one more interval (round 33.1 S1).
    let mut events = BTreeMap::new();
    events.insert(10, EventKind::IntentBalanced);
    let mut s = setup(vec![35], events, 14, None, None);
    s.config.pl_per_tier = true;
    {
        let mut state = s.state.lock().unwrap();
        state.intent = "auto".to_owned();
        state.power_w = Some(15.0);
        state.busy_pct = Some(100);
        state.busy_cores = Some(8);
        state.on_battery = Some(false);
    }
    let (state, log) = drive(s);
    let st = state.lock().unwrap();
    assert!(
        st.pl_writes.contains(&(17, 20)),
        "the upgrade happened: {:?}",
        st.pl_writes
    );
    let after: Vec<((u8, u8), u64)> = st
        .pl_writes
        .iter()
        .copied()
        .zip(st.pl_at.iter().copied())
        .filter(|(_, at)| *at >= 1050)
        .collect();
    assert!(
        !after.is_empty(),
        "the downgrade re-asserted the PL: writes={:?} at={:?}",
        st.pl_writes,
        st.pl_at
    );
    assert!(
        after
            .iter()
            .all(|(write, _)| write.0 <= 17 && write.1 <= 17),
        "no write after the switch may exceed balanced's 17 W: {after:?} ({log})"
    );
}

#[test]
fn auto_tier_switch_never_releases_or_reacquires_the_fan() {
    // S4-1: a tier switch is PL/EPP only. A warm skin keeps the continuous loop owning the
    // fan from the first tick, so a release/re-acquire cannot hide behind a cold release.
    let mut s = setup(vec![38], BTreeMap::new(), 12, None, None);
    s.config.pl_per_tier = true;
    s.config.fan_continuous = true;
    {
        let mut state = s.state.lock().unwrap();
        state.intent = "auto".to_owned();
        state.power_w = Some(15.0);
        state.busy_pct = Some(100);
        state.busy_cores = Some(8);
        state.on_battery = Some(false);
    }
    let (state, log) = drive(s);
    let st = state.lock().unwrap();
    let first_positive = st
        .fan_calls
        .iter()
        .position(|(_, pct)| *pct > 0)
        .unwrap_or_else(|| panic!("the loop never took the fan: {:?}", st.fan_calls));
    assert!(
        st.fan_calls[first_positive..]
            .iter()
            .all(|(_, pct)| *pct > 0),
        "the tier switch must not release the fan: {:?}",
        st.fan_calls
    );
    assert!(
        st.fan_duty.is_some_and(|duty| duty > 0),
        "the loop still owns the fan after the switch: {:?}",
        st.fan_duty
    );
    assert!(
        st.clear_at.is_empty(),
        "a tier switch must not ClearPowerLimits: {:?}",
        st.clear_at
    );
    assert!(
        st.pl_writes.contains(&(17, 20)),
        "the switch did happen (17/17 -> 17/20): {:?}",
        st.pl_writes
    );
    assert!(log.contains("auto: performance"), "{log}");
}

#[test]
fn auto_manual_intent_is_never_overridden() {
    // A fixed `balanced` at 20 W must stay balanced: the auto layer only runs for `auto`.
    let s = auto_setup(12, Some(20.0), "balanced", false);
    let (state, log) = drive(s);
    assert!(!log.contains("auto: performance"), "{log}");
    let st = state.lock().unwrap();
    assert!(
        st.auto_tier.is_none(),
        "a manual intent publishes no auto choice"
    );
    assert!(st.pl_writes.iter().all(|w| w.0 <= 17), "{:?}", st.pl_writes);
}

#[test]
fn auto_unknown_power_holds_the_safe_tier() {
    let s = auto_setup(12, None, "auto", false);
    let (state, log) = drive(s);
    assert!(!log.contains("auto: performance"), "{log}");
    assert!(
        state
            .lock()
            .unwrap()
            .auto_tier
            .as_deref()
            .unwrap_or("")
            .contains("tier=balanced"),
        "{log}"
    );
}

#[test]
fn auto_on_battery_forces_power_saver_and_never_upgrades() {
    let s = auto_setup(12, Some(20.0), "auto", true);
    s.state.lock().unwrap().busy_pct = Some(100);
    s.state.lock().unwrap().busy_cores = Some(8);
    let (state, log) = drive(s);
    assert!(!log.contains("auto: performance"), "{log}");
    assert!(
        log.contains("effective tier: power-saver"),
        "the battery override still applies: {log}"
    );
    let st = state.lock().unwrap();
    assert_eq!(
        st.pl_writes.last().copied(),
        Some((10, 10)),
        "battery cap: {log}"
    );
}
