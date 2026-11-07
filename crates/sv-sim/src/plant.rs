//! The first-order thermal plant the governor is replayed against.
//!
//! Coefficients and the shape come from the task book §4.1 and the measured evidence:
//!
//! * `skin_ss = 48.73 - 0.190*duty` — measured quiet-mode anchor, r² = 0.95
//!   (`hotfix-heavy` / SKIN-THERMAL §12), at ~10 W package power and ~25 °C ambient.
//! * `tau_skin = 137 s` — the same evidence: the skin lags a duty step by minutes.
//! * `tau_die = 5 s` — the VR/die envelope responds in 2-8 s (`ROADMAP §10`), so the
//!   governor's 20 s PL step is already 3-10 tau.
//! * `power = min(pl, demand)` with the battery cap at [`BATTERY_PL_CAP_W`].
//!
//! The die/VR intercepts are fitted to `hotfix-heavy-20261013T123018Z.jsonl` by least
//! squares (die rmse 1.8 °C); unlike the skin anchor they include a chassis offset, so the
//! ambient term is explicit and the offset is a named constant. The model is validated by
//! replaying that file (see `tests/replay_hotfix.rs`); if the error budget is missed it is
//! **directional regression only**, never a tuning source.

use sv_core::BATTERY_PL_CAP_W;

/// Skin time constant, seconds (measured; SKIN-THERMAL §12).
pub const TAU_SKIN_S: f64 = 137.0;
/// VR time constant, seconds (fast side of the 2-8 s die envelope).
pub const TAU_VR_S: f64 = 15.0;
/// Die time constant, seconds.
pub const TAU_DIE_S: f64 = 5.0;
/// The EC curve's effective duty when `_FSL=0` (released): the firmware curve still spins the
/// fan. Treating a released fan as "0 %" would make the model's skin run away at idle.
pub const RELEASED_DUTY_PCT: f64 = 35.0;
/// Chassis/die offset at 25 °C ambient, fitted to the hotfix evidence.
pub const DIE_OFFSET_C: f64 = 22.5;

/// The plant state: inputs from the world (`load`, `pl`, `duty`, `ac`, `ambient`) and the four
/// temperatures the EC exposes.
#[derive(Clone, Debug)]
pub struct Plant {
    /// Ambient temperature, °C (scenario input).
    pub ambient_c: f64,
    /// Requested package load, W.
    pub load_w: f64,
    /// The power limit currently in force, W.
    pub pl_w: u8,
    /// The fan duty the governor asked for, % (`0` = `_FSL` released).
    pub duty: u8,
    /// Whether the machine is on AC (battery clamps the VR envelope).
    pub on_ac: bool,
    /// EC skin sensors, °C.
    pub skin1_c: f64,
    pub skin2_c: f64,
    /// EC VR sensor, °C.
    pub vr_c: f64,
    /// Package temperature, °C.
    pub die_c: f64,
}

impl Plant {
    /// A machine at rest, just after the governor started.
    #[must_use]
    pub fn new(ambient_c: f64, on_ac: bool) -> Self {
        Self {
            ambient_c,
            load_w: 0.0,
            pl_w: u8::MAX,
            duty: 0,
            on_ac,
            skin1_c: 31.0,
            skin2_c: 29.5,
            vr_c: 33.0,
            die_c: 36.0,
        }
    }

    /// The fan speed the EC actually runs: a released fan follows the firmware curve.
    #[must_use]
    pub fn effective_duty(&self) -> f64 {
        if self.duty == 0 {
            RELEASED_DUTY_PCT
        } else {
            f64::from(self.duty)
        }
    }

    /// Package power actually drawn under the current cap and supply.
    #[must_use]
    pub fn power_w(&self) -> f64 {
        let battery_cap = if self.on_ac {
            self.load_w
        } else {
            self.load_w.min(f64::from(BATTERY_PL_CAP_W))
        };
        battery_cap.min(f64::from(self.pl_w)).max(0.0)
    }

    /// Advance the plant by `dt` seconds, using the last commanded actuators.
    ///
    /// This is the only place time moves the temperatures: the engine only chooses `duty`/`pl`.
    pub fn step(&mut self, dt: f64) {
        let power = self.power_w();
        let duty = self.effective_duty();
        let ambient = self.ambient_c;

        // Skin: measured anchor + a small power term, with the low-power correction that keeps
        // an idle machine near ambient instead of extrapolating the anchor below its range.
        //
        // Airflow saturates: the anchor was measured at 20-52 % duty, and extrapolating its
        // -0.19 C/% slope to 100 % would put the skin *below* the VR envelope (which the trust
        // vote rightly rejects). Real skin cooling flattens above ~55 %, so the model does too.
        let skin_duty = duty.min(55.0);
        let idle = 1.5 * (10.0 - power).max(0.0);
        let skin1_ss = 48.73 - 0.190 * skin_duty + 0.15 * (power - 10.0) - idle + (ambient - 25.0);
        let skin2_ss = 47.20 - 0.190 * skin_duty + 0.12 * (power - 10.0) - idle + (ambient - 25.0);
        // VR: fitted intercept plus a power term (duty has no measurable direct effect).
        let vr_ss = ambient + 15.0 + 0.85 * power;
        // Die: the fitted plane, with the ambient dependence kept explicit. The same low-power
        // correction keeps idle near ambient instead of the fitted intercept.
        let die_ss = ambient + DIE_OFFSET_C + 1.20 * power - 0.097 * duty - idle;

        let a_skin = 1.0 - (-dt / TAU_SKIN_S).exp();
        let a_vr = 1.0 - (-dt / TAU_VR_S).exp();
        let a_die = 1.0 - (-dt / TAU_DIE_S).exp();
        self.skin1_c += (skin1_ss - self.skin1_c) * a_skin;
        self.skin2_c += (skin2_ss - self.skin2_c) * a_skin;
        self.vr_c += (vr_ss - self.vr_c) * a_vr;
        self.die_c += (die_ss - self.die_c) * a_die;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_released_fan_still_cools_through_the_firmware_curve() {
        let mut p = Plant::new(25.0, true);
        p.load_w = 0.0;
        p.pl_w = 15;
        p.duty = 0;
        assert!(p.effective_duty() > 0.0);
    }

    #[test]
    fn more_fan_or_less_power_lowers_the_steady_state() {
        let mut hot = Plant::new(25.0, true);
        hot.load_w = 25.0;
        hot.pl_w = 15;
        hot.duty = 40;
        for _ in 0..200 {
            hot.step(5.0);
        }
        let mut cool = hot.clone();
        cool.duty = 80;
        for _ in 0..200 {
            cool.step(5.0);
        }
        assert!(cool.skin1_c < hot.skin1_c);
        assert!(cool.die_c < hot.die_c);

        let mut throttled = hot.clone();
        throttled.pl_w = 5;
        for _ in 0..200 {
            throttled.step(5.0);
        }
        assert!(throttled.skin1_c < hot.skin1_c);
    }

    #[test]
    fn the_battery_caps_the_load_even_when_the_limit_is_higher() {
        let mut p = Plant::new(25.0, false);
        p.load_w = 30.0;
        p.pl_w = 15;
        assert!(p.power_w() <= f64::from(BATTERY_PL_CAP_W));
        assert!(p.power_w() < p.load_w);
    }

    #[test]
    fn a_hotter_ambient_raises_every_temperature() {
        let mut cool = Plant::new(20.0, true);
        let mut warm = Plant::new(30.0, true);
        for p in [&mut cool, &mut warm] {
            p.load_w = 10.0;
            p.pl_w = 15;
            p.duty = 40;
            for _ in 0..200 {
                p.step(5.0);
            }
        }
        assert!(warm.skin1_c > cool.skin1_c);
        assert!(warm.die_c > cool.die_c);
    }
}
