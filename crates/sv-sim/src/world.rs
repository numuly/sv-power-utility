//! The scripted world: ports over a [`Plant`] and a scenario's events, plus assertion checks.
//!
//! The engine under test is the real `sv_core::engine::run`; this module only supplies the
//! adapters. Every decision, journal line and write is therefore the production code path
//! (task book §3, "sim 只调用 sv-core 的同一批函数").

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sv_core::observe::{ProfileFanConfig, StatusView};
use sv_core::{
    ApplyOutcome, BootTime, Clock, Curve, GovernorConfig, Host, HwClient, Journal, ManualFan,
    Params, PolicyRead, Telemetry, TempSource, classify_manual_fan, run,
};

use crate::plant::Plant;
use crate::scenario::{Assert, Event, Scenario};

/// The firmware's own power limit, used when the governor clears its custom limits.
pub const FIRMWARE_PL_W: u8 = 15;
/// What the firmware 0xFF policy means for the model: no cap (a high number the plant can use).
pub const VENDOR_PL_W: u8 = 60;

/// One recorded tick, for the assertions.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    pub at: u64,
    pub duty: u8,
    pub pl_w: u8,
    pub skin1_c: f64,
    pub skin2_c: f64,
    pub die_c: f64,
    pub claim: String,
    pub ec_curve: Curve,
    pub mode: String,
}

impl Sample {
    #[must_use]
    pub fn skin_c(&self) -> f64 {
        self.skin1_c.max(self.skin2_c)
    }
}

/// One journal line with the tick it was emitted on.
#[derive(Clone, Debug, PartialEq)]
pub struct JournalEvent {
    pub at: u64,
    pub text: String,
}

/// What a scenario run produced.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub journal: String,
    pub journal_events: Vec<JournalEvent>,
    pub samples: Vec<Sample>,
    /// Curves the engine asked the executor to apply, in order.
    pub applies: Vec<Curve>,
    /// Power limits the engine wrote, in order.
    pub pl_writes: Vec<u8>,
    /// `clear-power-limits` calls, with the curve they were asked to re-assert (round 31 S1).
    pub clear_curves: Vec<Option<Curve>>,
    /// Fan duties the engine set, in order.
    pub fan_calls: Vec<u8>,
    /// The last published fan source (`continuous`/`manual`/`released`/`ec`).
    pub fan_source: Option<String>,
    /// TASKS r141 S4: successful `enter-vendor-perf` calls, and the refused ones.
    pub vendor_calls: u32,
    pub vendor_refusals: u32,
    /// How many heartbeat writes the governor made (round 30 S1: the characterization trace).
    pub heartbeat_writes: u64,
    /// Assertions that failed; empty means the scenario passed.
    pub failures: Vec<String>,
}

impl Outcome {
    /// Whether every assertion passed.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }
}

#[derive(Debug)]
struct World {
    now: u64,
    interval: u64,
    duration: u64,
    plant: Plant,
    claim: String,
    ec_curve: Curve,
    duty: u8,
    pl_w: u8,
    mode: String,
    tier: String,
    /// `Some(text)` when the marker file exists; the text is classified by the governor.
    manual_marker: Option<String>,
    refuse_until: u64,
    sensor_down_until: u64,
    events: Vec<Event>,
    next_event: usize,
    aml: BTreeMap<String, String>,
    profile_config: BTreeMap<String, ProfileFanConfig>,
    applies: Vec<Curve>,
    pl_writes: Vec<u8>,
    clear_curves: Vec<Option<Curve>>,
    fan_calls: Vec<u8>,
    journal: Vec<String>,
    journal_events: Vec<JournalEvent>,
    samples: Vec<Sample>,
    fan_source: Option<String>,
    /// TASKS r141 S4: the firmware 0xFF regime this executor models (PL unlocked, `EPLE=0`).
    vendor: bool,
    vendor_refuse_until: u64,
    vendor_calls: u32,
    vendor_refusals: u32,
    /// The CPU-busy sample the governor sees (`None` = the sim has no sampler).
    busy_pct: Option<u8>,
    /// TASKS r154: cores >50 % busy; the sim models 8 CPUs.
    busy_cores: Option<u8>,
    /// The last published auto tier (`tier=...` text), for the trace/tests (round 33 S3).
    auto_tier: Option<String>,
    /// Sim-only: report `power_watts = None` (round 33 S3's unknown-evidence hold).
    power_none: bool,
    heartbeat_writes: u64,
}

impl World {
    fn new(scenario: &Scenario) -> Self {
        let profile_config = ["performance", "balanced", "power-saver"]
            .into_iter()
            .map(|spp| {
                (
                    spp.to_owned(),
                    ProfileFanConfig {
                        fan_profile: Some("cool".to_owned()),
                    },
                )
            })
            .collect();
        let mut world = Self {
            now: 0,
            interval: 5,
            duration: scenario.duration,
            plant: Plant::new(scenario.ambient_c, scenario.init.ac),
            claim: "auto:cool".to_owned(),
            ec_curve: Curve::Cool,
            duty: 0,
            pl_w: FIRMWARE_PL_W,
            mode: scenario.init.mode.clone(),
            tier: scenario.init.tier.clone(),
            manual_marker: None,
            refuse_until: 0,
            sensor_down_until: 0,
            events: scenario.events.clone(),
            next_event: 0,
            aml: BTreeMap::from([
                ("CEFM".to_owned(), "0x0".to_owned()),
                ("EPLE".to_owned(), "0x1".to_owned()),
            ]),
            profile_config,
            applies: Vec::new(),
            pl_writes: Vec::new(),
            clear_curves: Vec::new(),
            fan_calls: Vec::new(),
            journal: Vec::new(),
            journal_events: Vec::new(),
            samples: Vec::new(),
            fan_source: None,
            vendor: false,
            vendor_refuse_until: 0,
            vendor_calls: 0,
            vendor_refusals: 0,
            busy_pct: scenario.init.busy_pct,
            busy_cores: scenario.init.busy_cores,
            auto_tier: None,
            power_none: false,
            heartbeat_writes: 0,
        };
        world.plant.pl_w = world.pl_w;
        world.sample();
        world
    }

    fn sample(&mut self) {
        self.samples.push(Sample {
            at: self.now,
            duty: self.duty,
            pl_w: self.pl_w,
            skin1_c: self.plant.skin1_c,
            skin2_c: self.plant.skin2_c,
            die_c: self.plant.die_c,
            claim: self.claim.clone(),
            ec_curve: self.ec_curve,
            mode: self.mode.clone(),
        });
    }

    fn refused(&self) -> bool {
        self.now < self.refuse_until
    }

    fn advance(&mut self, seconds: u64) {
        self.now += seconds;
        while let Some(event) = self.events.get(self.next_event).cloned() {
            if event.at.unwrap_or(0) > self.now {
                break;
            }
            self.next_event += 1;
            self.apply_event(event);
        }
        self.plant.step(seconds as f64);
        self.sample();
    }

    fn apply_event(&mut self, event: Event) {
        let seconds = event.seconds.unwrap_or(60);
        match event.kind.as_str() {
            "load" => self.plant.load_w = event.watts.unwrap_or(0.0),
            // TASKS r151: the auto tier follows CPU busy; `watts` doubles as the percentage
            // in a scenario (values are 0-100).
            "busy" => {
                self.busy_pct = Some(event.watts.unwrap_or(0.0).clamp(0.0, 100.0) as u8);
            }
            // TASKS r154: `watts` doubles as the busy-core count (0-8) for a scenario event.
            "cores" => {
                self.busy_cores = Some(event.watts.unwrap_or(0.0).clamp(0.0, 8.0) as u8);
            }
            "sensor_loss" => self.sensor_down_until = self.now.saturating_add(seconds),
            "ec_refuse" => self.refuse_until = self.now.saturating_add(seconds),
            // A suspend is a BOOTTIME jump with no ticks in between; the plant is carried over
            // unchanged (the machine was asleep, not cooled by the loop).
            "suspend" => self.now = self.now.saturating_add(seconds.max(120)),
            "ac_off" => self.plant.on_ac = false,
            "ac_on" => {
                self.plant.on_ac = true;
                self.claim = "auto:quiet".to_owned();
                self.ec_curve = Curve::Quiet;
            }
            // A PPD/profile switch: REFM re-derives 0x79 to the profile's curve (quiet).
            "ppd" => {
                self.claim = "auto:quiet".to_owned();
                self.ec_curve = Curve::Quiet;
            }
            // An external writer moved the policy layer, but the executor's claim is stale:
            // this is the claim != truth case (task book §4.4 #2).
            "firmware_move" => {
                self.ec_curve = Curve::Quiet;
                self.aml.insert("CEFM".to_owned(), "0x1".to_owned());
                self.aml.insert("EPLE".to_owned(), "0x0".to_owned());
            }
            // TASKS r141 S4: a third party enters the 0xFF policy behind the governor's back
            // -- only `EPLE` moves (the pin's exact-pair expectation must not swallow it).
            "firmware_eple" => {
                self.aml.insert("EPLE".to_owned(), "0x0".to_owned());
            }
            // TASKS r141 S4: make `enter_vendor_perf` fail for `seconds`, but leave clear/set
            // working -- the selective refusal a global `ec_refuse` cannot model.
            "vendor_refuse" => self.vendor_refuse_until = self.now.saturating_add(seconds),
            // Sim-only (round 31 S1): flip the control mode so the hand-back and the resume
            // out of it are covered by the characterization trace. Production reads the file.
            "mode_system" => self.mode = "system".to_owned(),
            "mode_sv" => self.mode = "sv".to_owned(),
            // Sim-only (round 33 S3): the intent file content and a missing power reading.
            "tier_auto" => self.tier = "auto".to_owned(),
            "tier_balanced" => self.tier = "balanced".to_owned(),
            "tier_performance" => self.tier = "performance".to_owned(),
            "tier_power_saver" => self.tier = "power-saver".to_owned(),
            "power_none" => self.power_none = true,
            "power_ok" => self.power_none = false,
            // A human ran `sv fan-speed 50`.
            "manual_fan" => {
                self.manual_marker = Some(format!(
                    "source=fan-speed\nspeed=50\nboottime={}\n",
                    self.now
                ));
                self.duty = 50;
                self.plant.duty = 50;
                self.claim = "override:50".to_owned();
            }
            "manual_clear" => {
                self.manual_marker = None;
                self.duty = 0;
                self.plant.duty = 0;
                self.claim = format!("auto:{}", self.ec_curve.name());
            }
            // TASKS S4 (round 26): an external writer (`sv fan-profile`, `pl --clear/--reset`,
            // a raw client) released `_FSL`: the claim follows the EC curve and the duty is gone.
            "external_release" => {
                self.duty = 0;
                self.plant.duty = 0;
                self.claim = format!("auto:{}", self.ec_curve.name());
            }
            // The corrupt-policy scenario: the file exists but is empty (round 22).
            "manual_corrupt" => self.manual_marker = Some(String::new()),
            _ => {} // validated before the run
        }
    }
}

/// The simulated world handed to the engine, plus the scenario's assertions.
pub fn run_scenario(scenario: &Scenario) -> Result<Outcome, String> {
    for event in &scenario.events {
        if !matches!(
            event.kind.as_str(),
            "load"
                | "sensor_loss"
                | "ec_refuse"
                | "suspend"
                | "ac_off"
                | "ac_on"
                | "ppd"
                | "firmware_move"
                | "manual_fan"
                | "manual_clear"
                | "manual_corrupt"
                | "external_release"
                | "mode_system"
                | "mode_sv"
                | "tier_auto"
                | "tier_balanced"
                | "tier_performance"
                | "tier_power_saver"
                | "power_none"
                | "power_ok"
                | "firmware_eple"
                | "vendor_refuse"
                | "busy"
                | "cores"
        ) {
            return Err(format!("unknown event kind {:?}", event.kind));
        }
    }
    let world = Arc::new(Mutex::new(World::new(scenario)));
    let ticks = scenario.duration / world.lock().map_err(lock_err)?.interval;
    // TASKS C4: the shipped example IS the control law, so a replay cannot drift from what a
    // fresh machine runs (this block and systemd/sv.conf.example used to be two copies).
    // Scenario knobs override only the actuator switches and the timing the scenario needs.
    let config = GovernorConfig {
        params: Params {
            interval: world.lock().map_err(lock_err)?.interval,
            bootstrap_at: vec![45, 180],
            ..sv_core::shipped().params
        },
        fan_continuous: scenario.init.fan_continuous,
        pl_per_tier: scenario.init.pl_per_tier,
        vendor_perf: scenario.init.vendor_perf,
        max_ticks: Some(ticks),
        // The sim host serves these from memory; the paths exist only so the config is complete.
        mode_file: PathBuf::from("/sim/mode"),
        intent_file: PathBuf::from("/sim/tier"),
        manual_fan_file: PathBuf::from("/sim/manual-fan"),
        fan_source_file: PathBuf::from("/sim/fan-source"),
        heartbeat: Some(PathBuf::from("/sim/heartbeat")),
        ..sv_core::shipped()
    };

    let clock = SimClock(world.clone());
    let temps = SimTemps(world.clone());
    let hw = SimHw(world.clone());
    let journal = SimJournal(world.clone());
    let host = SimHost(world.clone());
    // A protocol mismatch is a legitimate scenario outcome; the journal/assertions decide.
    let _ = run(clock, temps, hw, journal, host, config);

    let mut world = world.lock().map_err(lock_err)?;
    let journal = std::mem::take(&mut world.journal).join("\n");
    let outcome = Outcome {
        journal,
        journal_events: world.journal_events.clone(),
        samples: world.samples.clone(),
        applies: world.applies.clone(),
        pl_writes: world.pl_writes.clone(),
        clear_curves: world.clear_curves.clone(),
        fan_calls: world.fan_calls.clone(),
        fan_source: world.fan_source.clone(),
        vendor_calls: world.vendor_calls,
        vendor_refusals: world.vendor_refusals,
        heartbeat_writes: world.heartbeat_writes,
        failures: Vec::new(),
    };
    Ok(evaluate(scenario, &outcome))
}

fn lock_err<T>(err: std::sync::PoisonError<T>) -> String {
    format!("sim world lock poisoned: {err}")
}

fn evaluate(scenario: &Scenario, outcome: &Outcome) -> Outcome {
    let mut result = outcome.clone();
    for assert in &scenario.asserts {
        if let Err(failure) = check(assert, outcome) {
            result
                .failures
                .push(format!("{}: {failure}", description(assert)));
        }
    }
    result
}

fn description(assert: &Assert) -> String {
    match assert.at {
        Some(at) => format!("{} at {at}s", assert.kind),
        None => assert.kind.clone(),
    }
}

fn check(assert: &Assert, outcome: &Outcome) -> Result<(), String> {
    let sample_at = |at: u64| {
        outcome
            .samples
            .iter()
            .find(|sample| sample.at >= at)
            .ok_or_else(|| format!("no sample at/after {at}s (run was shorter)"))
    };
    match assert.kind.as_str() {
        "duty_between" => {
            let sample = sample_at(assert.at.unwrap_or(0))?;
            between("duty", f64::from(sample.duty), assert.min, assert.max)
        }
        "pl_between" => {
            let sample = sample_at(assert.at.unwrap_or(0))?;
            between("pl", f64::from(sample.pl_w), assert.min, assert.max)
        }
        "skin_between" => {
            let sample = sample_at(assert.at.unwrap_or(0))?;
            between("skin", sample.skin_c(), assert.min, assert.max)
        }
        "die_between" => {
            let sample = sample_at(assert.at.unwrap_or(0))?;
            between("die", sample.die_c, assert.min, assert.max)
        }
        "journal_contains" => {
            let text = assert
                .text
                .as_deref()
                .ok_or("journal_contains needs text")?;
            // TASKS r141 S4: `at` restricts the search to that tick onward, and `within` adds
            // a deadline (a line that only appears 60 s late must fail).
            let from = assert.at.unwrap_or(0);
            let until = assert
                .within
                .map(|within| from.saturating_add(within))
                .unwrap_or(u64::MAX);
            let found = if assert.at.is_some() {
                outcome
                    .journal_events
                    .iter()
                    .any(|event| event.text.contains(text) && event.at >= from && event.at <= until)
            } else {
                outcome.journal.contains(text)
            };
            if found {
                Ok(())
            } else if assert.at.is_some() {
                Err(format!(
                    "journal does not contain {text:?} between {from}s and {until}s"
                ))
            } else {
                Err(format!("journal does not contain {text:?}"))
            }
        }
        "journal_count" => {
            let text = assert.text.as_deref().ok_or("journal_count needs text")?;
            let count = outcome
                .journal_events
                .iter()
                .filter(|event| event.text.contains(text))
                .count();
            between("journal count", count as f64, assert.min, assert.max)
        }
        "journal_not_contains" => {
            let text = assert
                .text
                .as_deref()
                .ok_or("journal_not_contains needs text")?;
            if outcome.journal.contains(text) {
                Err(format!("journal contains {text:?}"))
            } else {
                Ok(())
            }
        }
        "no_fatal" => {
            if outcome.journal.contains("FATAL") {
                Err("journal has a FATAL entry".to_owned())
            } else {
                Ok(())
            }
        }
        "released_after" => {
            let at = assert.at.unwrap_or(0);
            let mut released = outcome.samples.iter().filter(|s| s.at >= at);
            if released.clone().next().is_none() {
                return Err(format!("no sample at/after {at}s"));
            }
            match released.find(|s| s.duty != 0) {
                Some(sample) => Err(format!(
                    "duty is {} at {}s, not released",
                    sample.duty, sample.at
                )),
                None => Ok(()),
            }
        }
        "mode_unchanged" => {
            if outcome
                .samples
                .iter()
                .all(|s| s.mode == outcome.samples[0].mode)
            {
                Ok(())
            } else {
                Err("the control mode changed".to_owned())
            }
        }
        "applied_after" => {
            let at = assert.at.unwrap_or(0);
            // TASKS r139 S3: the correction has a DEADLINE. "Some sample after `at`" let a
            // write that only landed 60 s later pass; the trace exists to catch exactly that.
            let within = assert.within.unwrap_or(10);
            let deadline = at.saturating_add(within);
            let curve = assert.text.as_deref().ok_or("applied_after needs text")?;
            let applied = outcome
                .samples
                .iter()
                .filter(|s| s.at >= at && s.at <= deadline)
                .any(|s| s.ec_curve.name() == curve);
            // `ec_curve` is the executor's truth, so this also catches a write that was
            // refused or never requested.
            if applied {
                Ok(())
            } else {
                Err(format!(
                    "the EC curve was not {curve} between {at}s and {deadline}s"
                ))
            }
        }
        "trust_lost_at_most" => {
            let lost = outcome
                .journal_events
                .iter()
                .filter(|event| event.text.contains("skin trust lost"))
                .count();
            between(
                "trust_lost count",
                lost as f64,
                assert.min,
                assert.max.or(Some(1.0)),
            )
        }
        "trust_recovered_by" => {
            let at = assert.at.ok_or("trust_recovered_by needs at")?;
            let recovered = outcome
                .journal_events
                .iter()
                .any(|event| event.text.contains("skin trust restored") && event.at <= at);
            if recovered {
                Ok(())
            } else {
                Err(format!("no skin-trust recovery at/after {at}s"))
            }
        }
        "duty_never_above" => {
            let at = assert.at.unwrap_or(0);
            let max = assert.max.ok_or("duty_never_above needs max")?;
            match outcome
                .samples
                .iter()
                .filter(|sample| sample.at >= at)
                .find(|sample| f64::from(sample.duty) > max)
            {
                Some(sample) => Err(format!(
                    "duty is {} at {}s (above {max:.0})",
                    sample.duty, sample.at
                )),
                None => Ok(()),
            }
        }
        "ec_curve_is" => {
            let at = assert.at.unwrap_or(0);
            // TASKS r141 S4: the sample must exist inside `[at, at+within]` (default 10 s), so
            // a sparse/coarse run cannot "pass" on a much later sample.
            let within = assert.within.unwrap_or(10);
            let sample = sample_at(at)?;
            if sample.at > at.saturating_add(within) {
                return Err(format!(
                    "no sample within {within}s of {at}s (first is {}s)",
                    sample.at
                ));
            }
            let want = assert.text.as_deref().ok_or("ec_curve_is needs text")?;
            if sample.ec_curve.name() == want {
                Ok(())
            } else {
                Err(format!(
                    "EC curve is {}, expected {want}",
                    sample.ec_curve.name()
                ))
            }
        }
        "applied_count_between" => between(
            "applied count",
            outcome.applies.len() as f64,
            assert.min,
            assert.max,
        ),
        "clear_calls_between" => between(
            "clear-power-limits count",
            outcome.clear_curves.len() as f64,
            assert.min,
            assert.max,
        ),
        "vendor_calls_between" => between(
            "enter-vendor-perf successes",
            f64::from(outcome.vendor_calls),
            assert.min,
            assert.max,
        ),
        "vendor_refusals_between" => between(
            "enter-vendor-perf refusals",
            f64::from(outcome.vendor_refusals),
            assert.min,
            assert.max,
        ),
        "duty_at_least" => {
            let at = assert.at.unwrap_or(0);
            let min = assert.min.ok_or("duty_at_least needs min")?;
            match outcome
                .samples
                .iter()
                .filter(|sample| sample.at >= at)
                .find(|sample| f64::from(sample.duty) >= min)
            {
                Some(_) => Ok(()),
                None => Err(format!("duty never reached {min:.0} after {at}s")),
            }
        }
        "fan_source_is" => {
            let want = assert.text.as_deref().ok_or("fan_source_is needs text")?;
            match outcome.fan_source.as_deref() {
                Some(got) if got == want => Ok(()),
                other => Err(format!("fan source is {other:?}, expected {want:?}")),
            }
        }
        other => Err(format!("unknown assertion kind {other:?}")),
    }
}

fn between(what: &str, value: f64, min: Option<f64>, max: Option<f64>) -> Result<(), String> {
    if let Some(min) = min
        && value < min
    {
        return Err(format!("{what} {value:.1} is below {min:.1}"));
    }
    if let Some(max) = max
        && value > max
    {
        return Err(format!("{what} {value:.1} is above {max:.1}"));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct SimClock(Arc<Mutex<World>>);

impl Clock for SimClock {
    fn boot_time(&self) -> BootTime {
        match self.0.lock() {
            Ok(world) => BootTime(world.now),
            Err(_) => BootTime(0),
        }
    }

    fn sleep(&self, _d: std::time::Duration) {
        if let Ok(mut world) = self.0.lock() {
            let interval = world.interval;
            world.advance(interval);
        }
    }

    fn should_stop(&self) -> bool {
        match self.0.lock() {
            Ok(world) => world.now >= world.duration,
            Err(_) => true,
        }
    }
}

#[derive(Clone, Debug)]
struct SimTemps(Arc<Mutex<World>>);

impl TempSource for SimTemps {
    fn read(&self) -> Option<i32> {
        let world = self.0.lock().ok()?;
        if world.now < world.sensor_down_until {
            return None;
        }
        Some(world.plant.die_c.round() as i32)
    }
}

#[derive(Clone, Debug)]
struct SimHw(Arc<Mutex<World>>);

impl SimHw {
    fn outcome(ok: bool, warning: &str) -> ApplyOutcome {
        ApplyOutcome {
            ok,
            warnings: if ok {
                Vec::new()
            } else {
                vec![format!("{warning} refused (sim)")]
            },
        }
    }
}

impl HwClient for SimHw {
    fn status(&self) -> Option<StatusView> {
        let world = self.0.lock().ok()?;
        Some(StatusView::new(
            world.claim.clone(),
            world.profile_config.clone(),
        ))
    }

    fn telemetry(&self) -> Option<Telemetry> {
        let world = self.0.lock().ok()?;
        if world.refused() {
            return None;
        }
        let skin1 = world.plant.skin1_c.round() as i32;
        let skin2 = world.plant.skin2_c.round() as i32;
        Some(Telemetry {
            status: StatusView::new(world.claim.clone(), world.profile_config.clone()),
            power_watts: (!world.power_none).then(|| world.plant.power_w()),
            // The plant model has no sub-tick excursions; peak equals the average.
            power_peak_w: (!world.power_none).then(|| world.plant.power_w()),
            skin1: Some(skin1),
            skin2: Some(skin2),
            skin_raw_c: Some(world.plant.skin1_c.max(world.plant.skin2_c) as f32),
            vr_c: Some(world.plant.vr_c.round() as i32),
            aml: Some(world.aml.clone()),
        })
    }

    fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        let Ok(mut world) = self.0.lock() else {
            return Self::outcome(false, "apply-profile");
        };
        if world.refused() {
            return Self::outcome(false, "apply-profile");
        }
        // TASKS S5: the real sequence starts with `Fsl(0)`, so a curve write releases the
        // override; modelling it as claim-only hides `_FSL` losses.
        world.duty = 0;
        world.plant.duty = 0;
        world.ec_curve = curve;
        world.claim = format!("auto:{}", curve.name());
        world.applies.push(curve);
        Self::outcome(true, "apply-profile")
    }

    fn set_power_limits(&self, limits: sv_core::PowerLimits) -> ApplyOutcome {
        let Ok(mut world) = self.0.lock() else {
            return Self::outcome(false, "set-power-limits");
        };
        if world.refused() {
            return Self::outcome(false, "set-power-limits");
        }
        if world.vendor {
            // `leave_vendor_with_limits_actions`: SEFM(0) + SEPL(1) before the cap.
            world.vendor = false;
            world.aml.insert("EPLE".to_owned(), "0x1".to_owned());
        }
        world.pl_w = limits.pl1();
        world.plant.pl_w = limits.pl1();
        world.pl_writes.push(limits.pl1());
        Self::outcome(true, "set-power-limits")
    }

    fn clear_power_limits(&self, curve: Option<Curve>) -> ApplyOutcome {
        let Ok(mut world) = self.0.lock() else {
            return Self::outcome(false, "clear-power-limits");
        };
        if world.refused() {
            return Self::outcome(false, "clear-power-limits");
        }
        world.clear_curves.push(curve);
        world.vendor = false;
        world.aml.insert("EPLE".to_owned(), "0x1".to_owned());
        world.pl_w = FIRMWARE_PL_W;
        world.plant.pl_w = FIRMWARE_PL_W;
        // TASKS S5: `release_to_firmware_actions` starts with `Fsl(0)` and ends by re-asserting
        // the curve, so the override is gone and the claim follows the curve that was written.
        world.duty = 0;
        world.plant.duty = 0;
        if let Some(curve) = curve {
            world.ec_curve = curve;
        }
        world.claim = format!("auto:{}", world.ec_curve.name());
        Self::outcome(true, "clear-power-limits")
    }

    fn set_fan_speed(&self, pct: u8) -> ApplyOutcome {
        let Ok(mut world) = self.0.lock() else {
            return Self::outcome(false, "set-fan-speed");
        };
        if world.refused() {
            return Self::outcome(false, "set-fan-speed");
        }
        world.duty = pct;
        world.plant.duty = pct;
        world.fan_calls.push(pct);
        // TASKS S5: the claim follows the write (`SetFanSpeed{0}` is `override:0`, not `auto`).
        world.claim = format!("override:{pct}");
        Self::outcome(true, "set-fan-speed")
    }

    /// TASKS r141 S4: the firmware 0xFF performance policy (`SEFM(0)` + `SEPL(0)`): the PL is
    /// unlocked, `EPLE=0x0`, and the executor re-derives the curve. `vendor_refuse` models a
    /// REFUSED entry without breaking clear/set (the r138 S2 defect class).
    fn enter_vendor_perf(&self) -> ApplyOutcome {
        let Ok(mut world) = self.0.lock() else {
            return Self::outcome(false, "enter-vendor-perf");
        };
        if world.refused() {
            return Self::outcome(false, "enter-vendor-perf");
        }
        if world.now < world.vendor_refuse_until {
            world.vendor_refusals += 1;
            return Self::outcome(false, "enter-vendor-perf");
        }
        world.vendor_calls += 1;
        world.vendor = true;
        world.pl_w = VENDOR_PL_W;
        world.plant.pl_w = VENDOR_PL_W;
        world.ec_curve = Curve::Cool;
        world.claim = "auto:cool".to_owned();
        world.aml.insert("EPLE".to_owned(), "0x0".to_owned());
        Self::outcome(true, "enter-vendor-perf")
    }

    fn pin_durable_curve(&self) -> ApplyOutcome {
        let Ok(mut world) = self.0.lock() else {
            return Self::outcome(false, "pin-durable-curve");
        };
        if world.refused() {
            return Self::outcome(false, "pin-durable-curve");
        }
        world.ec_curve = Curve::Cool;
        // TASKS S8 (round 27): the pin writes SEFM only and leaves `_FSL` alone, so an active
        // override keeps its claim.
        if world.duty == 0 {
            world.claim = "auto:cool".to_owned();
        }
        world.aml.insert("CEFM".to_owned(), "0x0".to_owned());
        Self::outcome(true, "pin-durable-curve")
    }
}

#[derive(Clone, Debug)]
struct SimJournal(Arc<Mutex<World>>);

impl SimJournal {
    fn push(world: &mut World, text: String) {
        world.journal_events.push(JournalEvent {
            at: world.now,
            text: text.clone(),
        });
        world.journal.push(text);
    }
}

impl Journal for SimJournal {
    fn event(&self, msg: &str) {
        if let Ok(mut world) = self.0.lock() {
            Self::push(&mut world, msg.to_owned());
        }
    }

    fn warn(&self, msg: &str) {
        if let Ok(mut world) = self.0.lock() {
            Self::push(&mut world, format!("warn: {msg}"));
        }
    }

    fn fatal(&self, msg: &str) {
        if let Ok(mut world) = self.0.lock() {
            Self::push(&mut world, format!("FATAL: {msg}"));
        }
    }
}

#[derive(Clone, Debug)]
struct SimHost(Arc<Mutex<World>>);

impl Host for SimHost {
    fn read_mode(&self) -> PolicyRead {
        match self.0.lock() {
            Ok(world) => PolicyRead::from_text(&world.mode),
            Err(err) => PolicyRead::Invalid(err.to_string()),
        }
    }

    fn read_intent(&self) -> PolicyRead {
        match self.0.lock() {
            Ok(world) => PolicyRead::from_text(&world.tier),
            Err(err) => PolicyRead::Invalid(err.to_string()),
        }
    }

    fn manual_fan(&self, now: u64) -> ManualFan {
        match self.0.lock() {
            Ok(world) => classify_manual_fan(world.manual_marker.as_deref(), None, now),
            Err(err) => ManualFan::Invalid(err.to_string()),
        }
    }

    fn clear_manual_fan(&self) -> Result<bool, String> {
        let mut world = self.0.lock().map_err(|err| err.to_string())?;
        let had = world.manual_marker.take().is_some();
        Ok(had)
    }

    fn cpu_busy_pct(&self) -> Option<u8> {
        // TASKS r141 S4: the vendor staging gate needs a busy sample; the sim has no CPU
        // sampler, so scenarios that exercise 0xFF set `busy_pct` explicitly.
        self.0.lock().ok().and_then(|world| world.busy_pct)
    }

    fn cpu_busy_cores(&self) -> Option<(u8, u8)> {
        let world = self.0.lock().ok()?;
        world.busy_cores.map(|cores| (cores, 8))
    }

    fn write_fan_source(&self, source: &str, _duty: u8, _boot_time: u64) -> Result<(), String> {
        let mut world = self.0.lock().map_err(|err| err.to_string())?;
        world.fan_source = Some(source.to_owned());
        Ok(())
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
        let text = format!(
            "tier={tier}\n{busy_line}{cores_line}load={load}\nreason={reason}\nboottime={boot_time}\nsince={}\nentry_since={}\nexit_since={}",
            clock(since),
            clock(entry_since),
            clock(exit_since)
        );
        if let Ok(mut world) = self.0.lock() {
            world.auto_tier = Some(text);
        }
        Ok(())
    }

    fn heartbeat(&self, _boot_time: u64) -> Result<(), String> {
        let mut world = self.0.lock().map_err(|err| err.to_string())?;
        world.heartbeat_writes += 1;
        Ok(())
    }

    fn on_battery(&self) -> Option<bool> {
        self.0.lock().ok().map(|world| !world.plant.on_ac)
    }
}
