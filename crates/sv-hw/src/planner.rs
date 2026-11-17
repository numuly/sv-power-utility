//! `Request -> Plan`, pure: no I/O, so the whole decision layer is testable
//! offline (the same discipline as `sv-core`, DESIGN.md §4.2).

use crate::acpi::AcpiAction;
use crate::platform;
use sv_core::{Curve, PowerLimits, Spp};
use sv_ipc::{Reply, Request};

/// What the executor should answer once the actions have run.
#[derive(Clone, Debug, PartialEq)]
pub enum ReplyPlan {
    /// The planner already knows the answer (acks, refusals, tables).
    ///
    /// Boxed: a `Reply::Status` carries the whole profile map and the power report, so an
    /// inline variant made the enum an order of magnitude bigger than `Read` (TASKS S4).
    Fixed(Box<Reply>),
    /// The answer is assembled from the read actions' results.
    Read(ReadKind),
}

/// Which read the planned actions represent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadKind {
    /// `EC50` temperatures + AML state + root flags.
    State,
    /// The executor's own status (mode, fan claim) — no EC access needed.
    Status,
    /// The status plus the EC telemetry, taken in one handling (round-20 P5).
    Snapshot,
    /// The governor's lean telemetry (round 29 E1/E2): the same `Snapshot` shape, but the
    /// status is the lean one (no display-only reads) and the RAPL baseline is the
    /// governor's own.
    Telemetry,
}

/// A decided plan: the ordered actions, plus how to answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub actions: Vec<AcpiAction>,
    pub reply: ReplyPlan,
}

/// What the planner needs to know to decide.
#[derive(Clone, Copy, Debug)]
pub struct Context {
    /// The curve to keep pinned. A mode change re-derives `0x79`, so the desired
    /// curve is re-asserted inside the same sequence.
    pub desired_curve: Curve,
    /// The system power profile currently in force, used by `Reset`/`Resume`.
    pub spp: Spp,
    /// Custom limits to keep in force, if any. `None` leaves `0xCA/0xCB` to the
    /// firmware (which is what upstream does).
    pub desired_limits: Option<PowerLimits>,
    /// TASKS r121 T210: the EC is currently in the firmware's own 0xFF policy
    /// (`SEPL(0)`), where it IGNORES `0xCA/0xCB`. A cap write must leave that policy
    /// first or it is a silent no-op.
    pub vendor: bool,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            desired_curve: Curve::Cool,
            spp: Spp::Balanced,
            desired_limits: None,
            vendor: false,
        }
    }
}

fn ack(actions: Vec<AcpiAction>) -> Plan {
    Plan {
        actions,
        reply: ReplyPlan::Fixed(Box::new(Reply::Ack)),
    }
}

/// The claim a curve write produces: `auto:<curve>`.
///
/// Erratum B1/B3: only `auto:<curve>` is a curve claim; bare `auto` is `Unknown`.
#[must_use]
fn curve_claim(curve: Curve) -> String {
    format!("auto:{}", curve.name())
}

/// The executor's **claim** about the EC fan state once `request` has run, in the exact
/// vocabulary the governor parses (`observe::parse_observed`): `auto:<curve>`,
/// `override:<n>`, or bare `auto`. `None` means the request does not change the claim.
///
/// A pure function beside `plan` rather than a field on `Plan`, so the existing plan
/// literals stay untouched -- but decided from the same inputs for the same reason: a
/// claim that disagreed with the actions would be **telemetry that lies**, and the
/// governor drives the fan on it (`ROADMAP §16`).
#[must_use]
pub fn claim_for(request: &Request, ctx: &Context) -> Option<String> {
    match request {
        Request::SetFanProfile { name } => Some(curve_claim(*name)),
        // Released to the firmware: bare `auto` is the honest claim (`Unknown` to the
        // governor, which then reconciles), not a leftover curve we no longer hold.
        Request::ReleaseFanSpeed => Some("auto".to_owned()),
        Request::SetFanSpeed { value } => Some(format!("override:{}", value.get())),
        // A mode change re-derives `0x79`, and the sequence re-asserts the desired curve
        // in the same breath -- so the claim follows the curve that was actually written.
        Request::ApplySystemPowerProfile { .. } | Request::Reset | Request::Resume => {
            Some(curve_claim(ctx.desired_curve))
        }
        // A clear/release ends with the durable curve re-asserted, so the claim follows it
        // (TASKS S10). TASKS S1: a caller may name that curve (`mode=system` sends cool);
        // omitting it keeps whatever the executor already pins.
        Request::ClearPowerLimits { curve } => {
            Some(curve_claim(curve.unwrap_or(ctx.desired_curve)))
        }
        // Pinning the durable curve writes `SEFM(0)`; the firmware's REFM pass then derives
        // `0x79 = 0x00`, i.e. cool. Claiming anything else here is telemetry that lies
        // (TASKS S3).
        Request::PinDurableCurve => Some(curve_claim(Curve::Cool)),
        _ => None,
    }
}

fn table(entries: &[(&str, &str)]) -> Plan {
    Plan {
        actions: Vec::new(),
        reply: ReplyPlan::Fixed(Box::new(Reply::Table {
            entries: entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        })),
    }
}

/// Decide what a request means. Pure.
#[must_use]
pub fn plan(request: &Request, ctx: &Context) -> Plan {
    match request {
        Request::Status => Plan {
            actions: Vec::new(),
            reply: ReplyPlan::Read(ReadKind::Status),
        },
        Request::State => Plan {
            actions: platform::state_actions(),
            reply: ReplyPlan::Read(ReadKind::State),
        },
        Request::StateTelemetry => Plan {
            // Round 26 S12: the governor's lean read (5 temperatures + CEFM/EPLE = 7 actions).
            // Round 29 E1/E2: a separate read kind, so the reply skips the display-only fields
            // and measures power on the governor's own RAPL baseline.
            actions: platform::governor_state_actions(),
            reply: ReplyPlan::Read(ReadKind::Telemetry),
        },
        Request::Snapshot => Plan {
            // The status needs no EC access; only the state half reads. Both replies are built
            // from this one execution, under the same server lock, so they share an instant.
            actions: platform::state_actions(),
            reply: ReplyPlan::Read(ReadKind::Snapshot),
        },
        Request::SnapshotLean => Plan {
            // Round 29 E3: the tray/soak read. Full status (the tray shows it) + the lean EC
            // state (5 temperatures + CEFM/EPLE), so a 5 s tray poll costs 7 reads, not 11.
            actions: platform::governor_state_actions(),
            reply: ReplyPlan::Read(ReadKind::Snapshot),
        },
        Request::SetFanProfile { name } => ack(platform::fan_profile_actions(*name)),
        Request::ReleaseFanSpeed => ack(platform::release_fan_speed_actions()),
        Request::SetFanSpeed { value } => ack(platform::fan_speed_actions(value.get())),
        Request::SetPowerLimits { pl1, pl2 } => match PowerLimits::new(*pl1, *pl2) {
            // TASKS r121 T210: under `SEPL(0)` the EC ignores `0xCA/0xCB`, so a cap written
            // from the vendor policy used to be a silent no-op ("pl 15 then nothing"). Leave
            // the 0xFF policy first, re-assert the curve, then write the cap. `Fsl(0)` is
            // deliberately absent: a manual fan must survive a `pl` write (r120 T209).
            Ok(limits) if ctx.vendor => ack(platform::leave_vendor_with_limits_actions(
                limits,
                ctx.desired_curve,
            )),
            Ok(limits) => ack(platform::power_limit_actions(limits)),
            // Refuse with a reason, and with NO actions: the privileged side must
            // not "helpfully" clamp (sv-spec §3; the deployed Python says the same
            // sentence, and `PowerLimits`' Display is deliberately worded to match).
            Err(err) => Plan {
                actions: Vec::new(),
                reply: ReplyPlan::Fixed(Box::new(Reply::Refused {
                    note: format!("{err}; refused"),
                })),
            },
        },
        Request::PowerModes => table(&[
            ("perf", "power limits unlocked, DPTF disabled"),
            ("eco", "DPTF power limits active"),
        ]),
        Request::FanProfiles => table(&[
            ("quiet", "firmware eco-path curve"),
            ("cool", "firmware perf-path curve"),
        ]),
        Request::ApplySystemPowerProfile { spp } => ack(platform::power_mode_actions(
            platform::mode_for(*spp),
            ctx.desired_curve,
            ctx.desired_limits,
        )),
        // Handing the registers back to the firmware is exactly what `reset` does for the
        // power mode: a SEPL re-derive restores the firmware's own table. The difference is
        // that no custom cap is written afterwards -- and, since TASKS S10, the durable fan
        // policy is left at `CEFM=0` (cool) and the bounded eco PL table, never `SEFM(1)`
        // (quiet) or `SEPL(0)` (0xFF = unlimited).
        //
        // TASKS S1: which curve is re-asserted last is the CALLER's choice when it names one.
        // `mode=system` sends `Some(Cool)`, because the alternative is inheriting the idle
        // `quiet` curve and running hotter than the durable policy after a hand-back.
        Request::ClearPowerLimits { curve } => {
            let curve = curve.unwrap_or(ctx.desired_curve);
            ack(platform::release_to_firmware_actions(curve))
        }
        // OWNERSHIP.md §2.3: pin the durable curve to `CEFM=0`; the caller re-applies its own
        // curve/limits afterwards (this op only writes `SEFM(0)` and leaves `EPLE` alone).
        Request::PinDurableCurve => ack(platform::pin_durable_curve_actions()),
        Request::Reset | Request::Resume => ack(platform::power_mode_actions(
            platform::mode_for(ctx.spp),
            ctx.desired_curve,
            ctx.desired_limits,
        )),
    }
}
