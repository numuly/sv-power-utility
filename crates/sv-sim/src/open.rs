//! Open replay: recorded sensors in, governor decisions out (task book §4.3/P4).
//!
//! The plant is **not** used here. Each row's temperatures, claim shell and power are fed to
//! the real `sv_core::engine::run` through the ports, and its own duty/PL are compared with
//! the recorded actuators. This answers "would today's governor have made the same decision
//! on that afternoon's sensors?", which is a diagnostic, not a certification: a manual
//! `sv fan-speed` session will legitimately diverge from the loop.

use std::sync::{Arc, Mutex};

use sv_core::observe::{ProfileFanConfig, StatusView};
use sv_core::{
    ApplyOutcome, BootTime, Clock, Curve, GovernorConfig, Host, HwClient, Journal, ManualFan,
    Params, PolicyRead, PowerLimits, Telemetry, TempSource, run,
};

use crate::replay::HotfixRow;

/// Decision comparison for one evidence file.
#[derive(Clone, Debug, Default)]
pub struct DecisionReport {
    pub rows: usize,
    /// Rows whose governor duty equals the recorded duty exactly.
    pub duty_exact: usize,
    /// Rows within 5 percentage points.
    pub duty_within_5: usize,
    /// Rows whose governor PL equals the recorded PL exactly.
    pub pl_exact: usize,
    /// First timestamp where the duty differs by more than 5 points.
    pub first_divergence_s: Option<f64>,
    pub journal: String,
}

impl DecisionReport {
    /// Exact-duty match rate, 0..=1.
    #[must_use]
    pub fn match_rate(&self) -> f64 {
        if self.rows == 0 {
            0.0
        } else {
            self.duty_exact as f64 / self.rows as f64
        }
    }
}

#[derive(Debug)]
struct Rec {
    rows: Vec<HotfixRow>,
    idx: usize,
    claim: String,
    duty: u8,
    pl_w: u8,
    tier: String,
    journal: Vec<String>,
    /// `(t, duty, pl)` after the tick at row `idx`.
    decisions: Vec<(f64, u8, u8)>,
    profile_config: std::collections::BTreeMap<String, ProfileFanConfig>,
}

fn covered() -> std::collections::BTreeMap<String, ProfileFanConfig> {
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

/// Replay the governor over the recorded sensors and compare its decisions.
#[must_use]
pub fn replay_decisions(rows: &[HotfixRow]) -> DecisionReport {
    let world = Arc::new(Mutex::new(Rec {
        rows: rows.to_vec(),
        idx: 0,
        claim: "auto:cool".to_owned(),
        duty: 0,
        pl_w: rows.first().map_or(15, |row| row.pl_w),
        tier: "performance".to_owned(),
        journal: Vec::new(),
        decisions: Vec::new(),
        profile_config: covered(),
    }));
    let config = GovernorConfig {
        params: Params {
            low: 40,
            reassert_cool: 300,
            reassert_quiet: 1800,
            bootstrap_at: vec![45, 180],
            ..Params::default()
        },
        fan_continuous: true,
        pl_per_tier: true,
        fan_target_c: 34,
        fan_deadband_c: 1,
        fan_die_target_c: 88,
        fan_die_scale: 5,
        fan_kp_pct_c: 6,
        fan_ki_centi_pct_c: 20,
        fan_release_bleed_centi_pct: 500,
        fan_rate_pct: 5,
        fan_duty_min: 0,
        fan_duty_max: 100,
        skin_trust: true,
        max_ticks: Some(rows.len() as u64),
        ..GovernorConfig::default()
    };
    let _ = run(
        ReplayClock(world.clone()),
        ReplayTemps(world.clone()),
        ReplayHw(world.clone()),
        ReplayJournal(world.clone()),
        ReplayHost(world.clone()),
        config,
    );

    let Ok(mut rec) = world.lock() else {
        return DecisionReport::default();
    };
    let mut report = DecisionReport {
        rows: rec.decisions.len(),
        journal: std::mem::take(&mut rec.journal).join("\n"),
        ..DecisionReport::default()
    };
    for (i, (t, duty, pl)) in rec.decisions.iter().enumerate() {
        let Some(row) = rec.rows.get(i) else {
            break;
        };
        let diff = i16::from(*duty) - i16::from(row.duty);
        if diff == 0 {
            report.duty_exact += 1;
        }
        if diff.abs() <= 5 {
            report.duty_within_5 += 1;
        } else if report.first_divergence_s.is_none() {
            report.first_divergence_s = Some(*t);
        }
        if *pl == row.pl_w {
            report.pl_exact += 1;
        }
    }
    report
}

#[derive(Clone, Debug)]
struct ReplayClock(Arc<Mutex<Rec>>);

impl Clock for ReplayClock {
    fn boot_time(&self) -> BootTime {
        match self.0.lock() {
            Ok(rec) => BootTime(rec.rows.get(rec.idx).map_or(0, |row| row.t.max(0.0) as u64)),
            Err(_) => BootTime(0),
        }
    }

    fn sleep(&self, _d: std::time::Duration) {
        if let Ok(mut rec) = self.0.lock() {
            let t = rec.rows.get(rec.idx).map(|row| row.t);
            let (duty, pl_w) = (rec.duty, rec.pl_w);
            if let Some(t) = t {
                rec.decisions.push((t, duty, pl_w));
            }
            rec.idx += 1;
        }
    }

    fn should_stop(&self) -> bool {
        match self.0.lock() {
            Ok(rec) => rec.idx + 1 >= rec.rows.len(),
            Err(_) => true,
        }
    }
}

#[derive(Clone, Debug)]
struct ReplayTemps(Arc<Mutex<Rec>>);

impl TempSource for ReplayTemps {
    fn read(&self) -> Option<i32> {
        let rec = self.0.lock().ok()?;
        rec.rows.get(rec.idx).map(|row| row.die.round() as i32)
    }
}

#[derive(Clone, Debug)]
struct ReplayHw(Arc<Mutex<Rec>>);

impl HwClient for ReplayHw {
    fn status(&self) -> Option<StatusView> {
        let rec = self.0.lock().ok()?;
        Some(StatusView::new(
            rec.claim.clone(),
            rec.profile_config.clone(),
        ))
    }

    fn telemetry(&self) -> Option<Telemetry> {
        let rec = self.0.lock().ok()?;
        let row = rec.rows.get(rec.idx)?;
        Some(Telemetry {
            status: StatusView::new(rec.claim.clone(), rec.profile_config.clone()),
            power_watts: Some(row.power_w),
            // Replay has no 1 s sampler; the average is all it can honestly offer.
            power_peak_w: Some(row.power_w),
            skin1: Some(row.skin1.round() as i32),
            skin2: Some(row.skin2.round() as i32),
            skin_raw_c: Some(row.skin1.max(row.skin2) as f32),
            vr_c: Some(row.vr.round() as i32),
            // The hotfix record has no AML map; unknown is honest and cannot fake a drift.
            aml: None,
        })
    }

    fn apply_profile(&self, curve: Curve) -> ApplyOutcome {
        if let Ok(mut rec) = self.0.lock() {
            rec.claim = format!("auto:{}", curve.name());
        }
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }

    fn set_power_limits(&self, limits: PowerLimits) -> ApplyOutcome {
        if let Ok(mut rec) = self.0.lock() {
            rec.pl_w = limits.pl1();
        }
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }

    fn clear_power_limits(&self, _curve: Option<Curve>) -> ApplyOutcome {
        if let Ok(mut rec) = self.0.lock() {
            rec.pl_w = 15;
        }
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }

    fn set_fan_speed(&self, pct: u8) -> ApplyOutcome {
        if let Ok(mut rec) = self.0.lock() {
            rec.duty = pct;
            rec.claim = if pct == 0 {
                "auto:cool".to_owned()
            } else {
                format!("override:{pct}")
            };
        }
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }

    fn pin_durable_curve(&self) -> ApplyOutcome {
        if let Ok(mut rec) = self.0.lock() {
            rec.claim = "auto:cool".to_owned();
        }
        ApplyOutcome {
            ok: true,
            warnings: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct ReplayJournal(Arc<Mutex<Rec>>);

impl Journal for ReplayJournal {
    fn event(&self, msg: &str) {
        if let Ok(mut rec) = self.0.lock() {
            rec.journal.push(msg.to_owned());
        }
    }

    fn warn(&self, msg: &str) {
        if let Ok(mut rec) = self.0.lock() {
            rec.journal.push(format!("warn: {msg}"));
        }
    }

    fn fatal(&self, msg: &str) {
        if let Ok(mut rec) = self.0.lock() {
            rec.journal.push(format!("FATAL: {msg}"));
        }
    }
}

#[derive(Clone, Debug)]
struct ReplayHost(Arc<Mutex<Rec>>);

impl Host for ReplayHost {
    fn read_mode(&self) -> PolicyRead {
        PolicyRead::Value("sv".to_owned())
    }

    fn read_intent(&self) -> PolicyRead {
        match self.0.lock() {
            Ok(rec) => PolicyRead::from_text(&rec.tier),
            Err(err) => PolicyRead::Invalid(err.to_string()),
        }
    }

    fn manual_fan(&self, _now: u64) -> ManualFan {
        ManualFan::Inactive
    }

    fn clear_manual_fan(&self) -> Result<bool, String> {
        Ok(false)
    }

    fn write_fan_source(&self, _source: &str, _duty: u8, _boot_time: u64) -> Result<(), String> {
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
}
