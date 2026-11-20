#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::redundant_clone,
        clippy::manual_let_else
    )
)]
//! sv-core — the pure, I/O-free heart of sv v2.
//!
//! Everything in this crate is a plain value type or a pure function so the
//! whole governor can be replayed offline (DESIGN.md §4.2, §7). There is no
//! filesystem, socket, clock or D-Bus access here, and no language escape hatch anywhere.
//!
//! The two load-bearing ideas from the design live in [`model`]:
//!
//! * **`Observed::{Quiet,Cool}` is a *claim*, not a fact.** The EC register
//!   0x79 is write-only, so the executor can only ever *believe* the curve it
//!   asked for is in effect. [`model::Observed`] makes that distinction explicit;
//!   no code can fabricate EC confirmation.
//! * **Unknown is a first-class state.** There is no `Option`-guessing; the
//!   governor always has a concrete `Curve` it wants.
#![forbid(unsafe_code)]
#![deny(missing_debug_implementations)]

pub mod config;
pub mod curve;
pub mod engine;
pub use engine::STEPS;
pub mod error;
pub mod fan;
pub mod governor;
pub mod ini;
pub mod model;
pub mod observe;
pub mod pl;
pub mod platform;
pub mod policy;
pub mod policy_state;
pub mod port;
pub mod publish_state;
pub mod sensor_runtime;
pub mod skin_trust;
pub mod turbo_guard;
pub mod vendor;

pub use config::{parse_shipped, shipped, DEFAULT_TURBO_FILE};
pub use config::{ControlMode, GovernorConfig};
pub use error::DaemonError;

/// The retry bound for a failed reconcile/apply (TASKS S3), in seconds. Shared by the curve
/// and fan controllers; one minute is short enough not to mask a recovery and long enough to
/// keep a permanently failing action from becoming a per-tick EC write.
pub const RETRY_BACKOFF_S: u64 = 60;
pub use core::num::NonZeroU16;
pub use engine::{run, Daemon};
pub use governor::{
    applied_pl_limits, battery_envelope, battery_failsafe, due_bootstrap, effective_tier, fan_duty,
    pl_envelope_step, pl_loop_ceiling, pl_skin_backstop, plan_action, reassert_period,
    skin_desired, vendor_vr_target, wants_vendor_perf, Bootstrap, BootstrapDisposition, FanDutyCfg,
    FanOutput, Governor, Ledger, Params, SkinInputs, BATTERY_PL_CAP_W, DEFAULT_SKIN_GATE_C,
    DIE_HARD_C, DIE_PRESSURE_C, DIE_REFLEX_C, DIE_ROOM_C, INTEGRAL_ERR_CLAMP_C,
    PL_CONTINUOUS_CEILING_W, PL_DUTY_STABLE_PCT, PL_ROOM_HYST_C, PL_UP_FAST_S, PL_UP_INTERVAL_S,
    SKIN_BACKSTOP_C, SKIN_BACKSTOP_STEP_W, SKIN_HARD_LINE_C, VENDOR_VR_SHIFT_MAX_C,
    VENDOR_VR_SOFT_C, VR_HARD_C, VR_PRESSURE_C, VR_ROOM_C,
};
pub use ini::Ini;
pub use model::{
    BootTime, Curve, Intent, Observed, PowerLimitError, PowerLimitField, PowerLimits, RunMode, Spp,
    Verdict, WriteCause, PL_FLOOR_W,
};
pub use observe::{
    check_fan_profile_covers_profiles, check_protocol, parse_observed, status_fingerprint,
    PlStateView, ProfileFanConfig, StatusView,
};
pub use policy::{
    classify_auto_tier, classify_control, classify_fan_gate_read, classify_fan_source_read,
    classify_manual_fan, classify_tier, classify_turbo, AutoTierRead, ControlRead, FanGateRead,
    FanSourceRead, ManualFan, PolicyRead, PolicySource, TierRead, TurboRead,
};
pub use policy::{
    epp_for, on_battery_from, ManualFanState, PolicySnapshot, Turbo, FAN_SOURCE_MAX_AGE_S,
    FAN_SOURCE_REFRESH_S, GRACE_S, HEARTBEAT_STALE_S,
};
pub use port::{ApplyOutcome, Clock, Host, HwClient, Journal, Telemetry, TempSource};
pub use skin_trust::{
    classify_fan_source, delta_hi_c, delta_lo_c, hottest, skin_hi_c, FanSource, SkinSample,
    SkinTrust, SKIN_DEBOUNCE_TICKS, SKIN_DUTY_NONE_TICKS, SKIN_FREEZE_DIE_DELTA_C, SKIN_FREEZE_S,
    SKIN_HI_MARGIN_C, SKIN_LAG_TAU_S, SKIN_LATCH_MAX_S, SKIN_RANGE_C, SKIN_RECOVER_S,
    SKIN_SETTLE_S, VR_TOL_C,
};
pub use turbo_guard::{
    parse_turbo_guard, TurboGuard, TurboGuardInput, TurboGuardOutcome, TurboGuardState,
    TURBO_GUARD_DIE_ALLOW_C, TURBO_GUARD_DIE_DENY_C, TURBO_GUARD_FILE, TURBO_GUARD_FLIP_FILE,
    TURBO_GUARD_MAX_AGE_S, TURBO_GUARD_RECOVER_S, TURBO_GUARD_REFRESH_S, TURBO_GUARD_SKIN_ALLOW_C,
    TURBO_GUARD_SKIN_DENY_C, TURBO_GUARD_VR_ALLOW_C, TURBO_GUARD_VR_DENY_C,
};
pub use vendor::{
    decide_vendor, parse_aml_hex, reset_profile, PlClaim, ResetProfile, VendorDecision,
    VendorInput, VendorTruth,
};
