//! Integration port of `test_loop_integration.py` (S1–S5): drives the real
//! `run()` loop against a fake clock, fake temperature source, fake executor
//! and capturing journal. This is the load-bearing behavioral port for
//! DESIGN.md §6 Phase 1.

use nagi::client::{ApplyOutcome, HwClient};
use nagi::clock::Clock;
use nagi::config::GovernorConfig;
use nagi::daemon::{run, TempSource};
use nagi::journal::Journal;
use nagi_core::{BootTime, Curve, Params};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventKind {
    ProfileChange,
    Manual,
    ManualClear,
    Resume,
    EcoFailure,
    SensorOff,
    SensorOn,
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
    profile_config: Value,
    ec: Option<Curve>,
    applies: Vec<Curve>,
    /// When true, the temperature sensor is absent (read returns None).
    sensor_off: bool,
}

impl State {
    fn current_temp(&self) -> i32 {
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
        EventKind::ManualClear => state.fan = "auto:quiet".to_owned(),
        EventKind::Resume => state.clock_t += 120,
        // REFM(eco) wrote quiet to the EC; the daemon's state stays stale.
        EventKind::EcoFailure => state.ec = Some(Curve::Quiet),
        EventKind::SensorOff => state.sensor_off = true,
        EventKind::SensorOn => state.sensor_off = false,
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

#[derive(Clone, Debug)]
struct FakeHw(Arc<Mutex<State>>);

impl HwClient for FakeHw {
    fn status(&self) -> Option<Value> {
        let state = self.0.lock().unwrap();
        Some(json!({
            "fan": state.fan,
            "system_power_profile": state.spp,
            "profile_config": state.profile_config,
        }))
    }

    fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        let mut state = self.0.lock().unwrap();
        state.fan = format!("auto:{}", curve.name());
        state.ec = Some(curve);
        state.applies.push(curve);
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }
}

fn all_covered() -> Value {
    json!({
        "performance": {"fan_profile": "cool"},
        "balanced": {"fan_profile": "cool"},
        "power-saver": {"fan_profile": "cool"},
    })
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
        sensor_off: false,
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
    let config = GovernorConfig {
        params,
        dry_run: false,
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
    run(clock, temps, hw, journal.clone(), config).expect("loop should not fail");
    let log = journal.joined();
    (state, log)
}

fn applies(state: &Arc<Mutex<State>>) -> Vec<Curve> {
    state.lock().unwrap().applies.clone()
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
    let (state, log) = drive(setup(vec![35], events, 90, None, None));

    assert_eq!(
        applies(&state),
        vec![Curve::Cool, Curve::Quiet, Curve::Quiet, Curve::Quiet]
    );
    assert!(log.contains("bootstrap@45s"), "{log}");
    assert!(log.contains("bootstrap@180s"), "{log}");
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
    let (state, log) = drive(setup(
        vec![35],
        BTreeMap::new(),
        90,
        Some(30),
        Some(100_000),
    ));
    assert!(!log.contains("periodic re-assert"), "{log}");
    // Only the two bootstrap points fire.
    assert_eq!(applies(&state), vec![Curve::Cool, Curve::Quiet], "{log}");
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
// S6: missing temperature sensor — skip decisions, then resume on recovery.
// (DESIGN.md §6 acceptance explicitly lists "sensor missing".)
// ---------------------------------------------------------------------------

#[test]
fn s6_missing_sensor_skips_then_recovers() {
    let mut events = BTreeMap::new();
    events.insert(5, EventKind::SensorOff);
    events.insert(20, EventKind::SensorOn);
    // Stop before the 180s point so only the recovered 45s point is in scope.
    let (state, log) = drive(setup(vec![35], events, 30, None, None));

    assert!(log.contains("no temperature sensor; skip"), "{log}");
    assert!(log.contains("temperature sensor back"), "{log}");
    // While the sensor was missing, the 45s bootstrap point could not fire; once
    // it returns, the (still-pending) point fires exactly once.
    assert_eq!(applies(&state), vec![Curve::Cool], "{log}");
    assert!(!log.contains("FATAL"), "{log}");
}
