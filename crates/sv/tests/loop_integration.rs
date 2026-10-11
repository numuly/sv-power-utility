//! Integration port of `test_loop_integration.py` (S1–S5): drives the real
//! `run()` loop against a fake clock, fake temperature source, fake executor
//! and capturing journal. This is the load-bearing behavioral port for
//! DESIGN.md §6 Phase 1.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use sv::client::{ApplyOutcome, HwClient};
use sv::clock::Clock;
use sv::config::GovernorConfig;
use sv::daemon::{run, TempSource};
use sv::journal::Journal;
use sv_core::{BootTime, Curve, Params, PlControl, PowerLimits};
use sv_ipc::observe::StatusView;
use sv_ipc::typed::ProfileFanConfig;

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
    /// Optional fake plant: `(ambient_c, gain_c_per_w)`. When set, the reported
    /// temperature is `ambient + gain * pl_last` instead of the scripted `temps`,
    /// so a closed-loop test can react to its own actuator.
    plant: Option<(f64, f64)>,
    /// The last PL the fake executor was asked to write (the plant's input).
    pl_last: u8,
    /// Hottest skin reading the fake executor reports, if any (TASKS T8 gate tests).
    skin_c: Option<i32>,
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
        EventKind::ManualClear => state.fan = "auto:quiet".to_owned(),
        EventKind::Resume => {
            state.clock_t += 120;
            state.resumed_at = Some(state.clock_t);
        }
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
    fn status(&self) -> Option<StatusView> {
        let state = self.0.lock().unwrap();
        Some(StatusView::new(
            state.fan.clone(),
            state.profile_config.clone(),
        ))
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

    fn skin_max_c(&self) -> Option<i32> {
        self.0.lock().unwrap().skin_c
    }

    fn skins_c(&self) -> (Option<i32>, Option<i32>) {
        // Keep the pair consistent with `skin_max_c`: the trust vote reads THESE, and a real
        // client reports the same sensors it maxes. An inconsistent fake would make the vote
        // fail for a reason the hardware never would (SKIN-THERMAL §9.1(a)-3).
        let c = self.0.lock().unwrap().skin_c;
        (c, c)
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
        plant: None,
        pl_last: 0,
        skin_c: None,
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
    let config = GovernorConfig {
        params,
        dry_run: false,
        // Hermetic: the daemon reads the intent file every tick, so a test must NOT pick up the
        // machine's tier (it changes under a soak). A path that does not exist leaves the tier
        // at its default `balanced`.
        intent_file: std::path::PathBuf::from("/nonexistent/sv-test-intent"),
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
    run(clock, temps, hw, journal.clone(), config).expect("loop should not fail");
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

// ---------------------------------------------------------------------------
// Stage A4: custom power limits ride the curve's write events
// ---------------------------------------------------------------------------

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

/// A refused PL write must be reported without failing the round: the curve is
/// the safety-relevant write, and PL's worst case is the firmware's own limit.
#[test]
fn pl_refusal_warns_but_does_not_break_the_curve_write() {
    let mut setup = setup(vec![35], BTreeMap::new(), 40, None, None);
    setup.config.pl_watts = Some(6);
    setup.state.lock().unwrap().pl_ok = false;
    let (state, log) = drive(setup);

    assert_eq!(applies(&state), vec![Curve::Cool, Curve::Quiet], "{log}");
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

// ---------------------------------------------------------------------------
// Stage B: the closed loop, against a fake plant
// ---------------------------------------------------------------------------

fn loop_cfg(target_c: i32) -> PlControl {
    PlControl {
        target_c,
        deadband_c: 1,
        max_step_w: 2,
        ceiling_c: 85,
        baseline_w: 10,
    }
}

/// The loop must walk the cap down from the baseline and stop inside the target
/// band. The fake plant is the fit measured in `ROADMAP §10`.
#[test]
fn closed_loop_moves_pl_toward_the_target_and_holds() {
    let mut setup = setup(vec![0], BTreeMap::new(), 120, Some(100_000), None);
    setup.state.lock().unwrap().plant = Some((34.2, 1.29));
    setup.config.pl_control = Some(loop_cfg(45));
    setup.config.params.pl_step_interval = 20;
    let (state, log) = drive(setup);

    assert!(log.contains("pl loop:"), "{log}");
    let writes = pl_writes(&state);
    let last = writes.last().expect("at least one PL write").0;
    assert!(
        (8..=9).contains(&last),
        "settled at {last} W, the fit predicts 8..9 W for 45 +/- 1 C: {writes:?}"
    );
    // It must not have wandered below the band either.
    assert!(
        writes.iter().all(|w| w.0 >= 8),
        "the loop overshot the band: {writes:?}"
    );
}

/// The failure mode a naive "hold the target" law would have: an idle machine whose
/// temperature never reaches the target would walk the cap to the envelope maximum.
#[test]
fn closed_loop_never_raises_the_cap_above_the_baseline() {
    let mut setup = setup(vec![30], BTreeMap::new(), 120, Some(100_000), None);
    setup.config.pl_control = Some(loop_cfg(45));
    setup.config.params.pl_step_interval = 20;
    let (state, log) = drive(setup);

    let writes = pl_writes(&state);
    assert!(!writes.is_empty(), "the baseline must still be sent");
    assert!(
        writes.iter().all(|w| w.0 <= 10),
        "never above the baseline: {writes:?}"
    );
    assert!(!log.contains("pl loop:"), "nothing to do when idle: {log}");
}

/// The ceiling reflex must fire regardless of the dead-band.
#[test]
fn closed_loop_ceiling_reflex_drops_to_the_floor() {
    let mut setup = setup(vec![90], BTreeMap::new(), 40, Some(100_000), None);
    setup.config.pl_control = Some(loop_cfg(45));
    setup.config.params.pl_step_interval = 20;
    let (state, log) = drive(setup);

    assert!(log.contains("pl loop:"), "{log}");
    assert_eq!(pl_writes(&state).last().unwrap().0, 3, "{log}");
}

// ---------------------------------------------------------------------------
// T3: the user tier is a policy preset the governor consumes, not a second writer
// ---------------------------------------------------------------------------

/// T3: the governor reads the user's tier from the intent file, journals it, and honours it
/// as a floor. With `performance` a cold machine must NOT be relaxed onto the eco curve; with
/// no tier recorded the same cold run does relax -- the control that makes the first
/// assertion mean something.
#[test]
fn performance_tier_keeps_the_governor_off_the_eco_curve() {
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    // Control: no intent file, a cold run -> the base logic relaxes to the eco curve.
    let (control_state, _control_log) = drive(setup(vec![35], BTreeMap::new(), 80, None, None));
    assert!(
        applies(&control_state).contains(&Curve::Quiet),
        "control must reach the eco curve with no tier: {:?}",
        applies(&control_state)
    );

    // With `performance` recorded, the same cold run must never apply the eco curve.
    let intent = std::env::temp_dir().join(format!("sv-intent-{}", std::process::id()));
    std::fs::write(&intent, "performance\n").unwrap();
    let _cleanup = Cleanup(intent.clone());
    let mut setup = setup(vec![35], BTreeMap::new(), 80, None, None);
    setup.config.intent_file = intent;
    let (state, log) = drive(setup);

    assert!(
        log.contains("intent: performance"),
        "the tier must be observed: {log}"
    );
    assert!(
        !applies(&state).is_empty(),
        "the governor still writes the curve"
    );
    assert!(
        applies(&state).iter().all(|c| *c == Curve::Cool),
        "performance must never apply the eco curve: {:?}",
        applies(&state)
    );
}

// ---------------------------------------------------------------------------
// T8: the skin safety gate
// ---------------------------------------------------------------------------

/// T8: with a hot skin the governor must never rest on the eco curve, even when the package
/// temperature would. Control: the same cold run relaxes to quiet with skin-first off.
#[test]
fn a_hot_skin_keeps_the_governor_off_the_eco_curve() {
    // Control: skin-first off -> a cold run relaxes to the eco curve.
    let (control, _) = drive(setup(vec![35], BTreeMap::new(), 80, None, None));
    assert!(
        applies(&control).contains(&Curve::Quiet),
        "control must reach the eco curve with skin-first off: {:?}",
        applies(&control)
    );

    // Skin-first, hard cap 44 C, skin reporting 48 C: never quiet.
    let mut setup = setup(vec![35], BTreeMap::new(), 80, None, None);
    setup.config.params.skin_first = true;
    setup.config.params.skin_gate_c = Some(44);
    setup.state.lock().unwrap().skin_c = Some(48);
    let (state, _log) = drive(setup);
    assert!(
        !applies(&state).is_empty(),
        "the governor still writes the curve"
    );
    assert!(
        !applies(&state).contains(&Curve::Quiet),
        "a hot skin must never apply the eco curve: {:?}",
        applies(&state)
    );
}

/// T8: skin-first — the curve decision follows the SKIN, not the package temperature.
#[test]
fn skin_first_decides_on_the_skin_not_the_package() {
    // Skin cold (30 C <= the window low), package warm but below the die reflex (45 C): the
    // skin-first rule relaxes to quiet...
    let mut s = setup(vec![45], BTreeMap::new(), 80, None, None);
    s.config.params.skin_first = true;
    s.state.lock().unwrap().skin_c = Some(30);
    let (state, _) = drive(s);
    assert!(
        applies(&state).contains(&Curve::Quiet),
        "a cool skin must relax to quiet: {:?}",
        applies(&state)
    );

    // ...whereas v1 (skin_first off) with the same 45 C package holds cool.
    let v1 = setup(vec![45], BTreeMap::new(), 80, None, None);
    v1.state.lock().unwrap().skin_c = Some(35);
    let (v1state, _) = drive(v1);
    assert!(
        !applies(&v1state).contains(&Curve::Quiet),
        "v1 must keep the package behaviour: {:?}",
        applies(&v1state)
    );
}

/// T8: the die reflex — skin-first must still never cook the die (SKIN-THERMAL §12.1-8).
#[test]
fn the_die_reflex_wins_over_a_cool_skin() {
    let mut s = setup(vec![95], BTreeMap::new(), 80, None, None);
    s.config.params.skin_first = true;
    s.state.lock().unwrap().skin_c = Some(30); // a cool skin would otherwise relax
    let (state, _) = drive(s);
    assert!(
        !applies(&state).contains(&Curve::Quiet),
        "a hot die must force cool even skin-first: {:?}",
        applies(&state)
    );
}

/// §10②: the curve decision must read the TRUST-VALIDATED skin, not the raw reading. A sensor
/// stuck at an implausible low value would otherwise release the fan to the eco curve -- the
/// exact leak the trust layer exists to close.
#[test]
fn an_untrusted_skin_forces_cool_over_a_stuck_low_reading() {
    // skin stays at 3 C (below the plausible range, so the vote fails); the die is comfortable.
    let mut s = setup(vec![45], BTreeMap::new(), 60, None, None);
    s.config.params.skin_first = true;
    s.state.lock().unwrap().skin_c = Some(3);
    let (state, log) = drive(s);
    assert!(
        log.contains("skin trust lost"),
        "the stuck-low sensor must lose trust: {log}"
    );
    assert!(
        !applies(&state).contains(&Curve::Quiet),
        "an untrusted skin must never release to the eco curve: {:?}",
        applies(&state)
    );
}
