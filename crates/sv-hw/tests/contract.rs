#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::manual_let_else
)]
//! The M4 executor's contract tests.
//!
//! These are the load-bearing ones: they pin the three re-application constraints
//! from the frozen `sv-spec.md` v1 (release `_FSL` before the curve; re-write the
//! curve after a mode change; re-send custom PL after `SEPL`), the refusal wording
//! that the deployed Python uses, and the exact wire shape — because the migration
//! path is a drop-in replacement, not a new dialect.

use sv_core::{Curve, PowerLimits, Spp};
use sv_hw::acpi::{Acpi, AcpiAction, MockAcpi};
use sv_hw::planner::{Context, ReadKind, ReplyPlan, plan};
use sv_hw::platform;
use sv_ipc::{Reply, Request};

/// Execute a plan through a recording transport, exactly as the executor will.
fn execute(actions: &[AcpiAction], acpi: &mut MockAcpi) -> Vec<String> {
    for action in actions {
        let _ = acpi.call(&platform::render(action));
    }
    acpi.calls.clone()
}

fn index_of(actions: &[AcpiAction], needle: AcpiAction) -> usize {
    actions
        .iter()
        .position(|a| *a == needle)
        .unwrap_or_else(|| panic!("{needle:?} not in {actions:?}"))
}

// --- constraint 1: the EC ignores 0x79 while _FSL is non-zero ----------------

// A test that `reset` drops the custom limits was drafted here and REMOVED: the existing
// `reset_and_resume_reapply_the_current_profile` caught it. `reset` re-applies the current
// profile and the planner deliberately re-asserts the cap with it (a SEPL re-derive must be
// followed by a rewrite), which is faithful to the deployed Python. The drafted behaviour
// would have been a divergence, not a fix -- see ROADMAP for the real consequence (the CLI
// documents `pl --reset` as the undo, and under these semantics it is not one).

#[test]
fn fan_profile_releases_fsl_before_writing_the_curve() {
    let ctx = Context::default();
    let p = plan(&Request::SetFanProfile { name: Curve::Quiet }, &ctx);
    assert_eq!(
        p.actions,
        vec![
            AcpiAction::Fsl(0),
            AcpiAction::Ec88 {
                cmd: 0xB5,
                reg: 0x79,
                lo: 0x05,
                hi: 0x00
            },
        ]
    );
    assert!(matches!(&p.reply, ReplyPlan::Fixed(reply) if matches!(**reply, Reply::Ack)));
    // And the release really comes first in the rendered stream.
    assert_eq!(
        execute(&p.actions, &mut MockAcpi::new()),
        vec![
            r"\_SB.PC00.LPCB.EC0.TFN1._FSL 0".to_owned(),
            r"\_SB.PC00.LPCB.EC0.EC88 0xB5 0x79 0x05 0x00".to_owned(),
        ]
    );
}

#[test]
fn clearing_the_power_limits_keeps_the_durable_curve_cool() {
    // TASKS S10/S1: the release path must not hand the fan back as quiet (SEFM(1)) or unlock
    // PL (SEPL(0) -> 0xFF). It writes SEFM(0), SEPL(1), then re-asserts the CALLER's curve;
    // `mode=system` names cool, so the hand-back can never leave the machine on the quieter
    // curve while the executor's own context still says quiet.
    let ctx = Context {
        desired_curve: Curve::Quiet,
        spp: Spp::Performance,
        ..Context::default()
    };
    let p = plan(
        &Request::ClearPowerLimits {
            curve: Some(Curve::Cool),
        },
        &ctx,
    );
    assert!(matches!(&p.reply, ReplyPlan::Fixed(reply) if matches!(**reply, Reply::Ack)));
    let sefms: Vec<u8> = p
        .actions
        .iter()
        .filter_map(|action| match action {
            AcpiAction::Sefm(mode) => Some(*mode),
            _ => None,
        })
        .collect();
    assert_eq!(sefms, vec![0x00], "release must leave SEFM(0)");
    assert!(!p.actions.contains(&AcpiAction::Sefm(0x01)));
    assert!(p.actions.contains(&AcpiAction::Sepl(0x01)));
    assert!(!p.actions.contains(&AcpiAction::Sepl(0x00)));

    let curve_write = AcpiAction::Ec88 {
        cmd: 0xB5,
        reg: 0x79,
        lo: Curve::Cool.byte(),
        hi: 0,
    };
    let last_curve = p
        .actions
        .iter()
        .rposition(|action| matches!(action, AcpiAction::Ec88 { reg: 0x79, .. }))
        .expect("the desired curve is re-asserted");
    assert_eq!(
        p.actions[last_curve], curve_write,
        "the hand-back must end on Cool(0x00), not the idle quiet curve"
    );
}

#[test]
fn clearing_without_a_curve_keeps_the_current_one() {
    // `sv pl --clear` must not change the curve under `sv` mode: omitting the field keeps
    // whatever the executor already re-asserts (TASKS S1).
    let ctx = Context {
        desired_curve: Curve::Quiet,
        ..Context::default()
    };
    let p = plan(&Request::ClearPowerLimits { curve: None }, &ctx);
    let last = p
        .actions
        .iter()
        .rposition(|action| matches!(action, AcpiAction::Ec88 { reg: 0x79, .. }))
        .expect("the current curve is re-asserted");
    assert_eq!(
        p.actions[last],
        AcpiAction::Ec88 {
            cmd: 0xB5,
            reg: 0x79,
            lo: Curve::Quiet.byte(),
            hi: 0,
        }
    );
}

// --- constraint 2: SEFM's REFM pass re-derives 0x79 --------------------------

#[test]
fn mode_change_rewrites_the_desired_curve_after_sefm() {
    let ctx = Context {
        desired_curve: Curve::Cool,
        ..Context::default()
    };
    let p = plan(
        &Request::ApplySystemPowerProfile { spp: Spp::Balanced },
        &ctx,
    );
    let curve_write = AcpiAction::Ec88 {
        cmd: 0xB5,
        reg: 0x79,
        lo: Curve::Cool.byte(),
        hi: 0,
    };
    let sefm = index_of(&p.actions, AcpiAction::Sefm(0x01));
    let sepl = index_of(&p.actions, AcpiAction::Sepl(0x01));
    let fsl = index_of(&p.actions, AcpiAction::Fsl(0));
    let curve = index_of(&p.actions, curve_write);
    assert!(
        fsl < sefm && sefm < sepl && sepl < curve,
        "order must be release _FSL, SEFM, SEPL, curve: {:?}",
        p.actions
    );
    // The curve written is the one the CONTEXT wants, not the mode's default:
    // that is the whole point of re-asserting after REFM.
    assert_eq!(p.actions[curve], curve_write);
}

#[test]
fn perf_and_eco_map_to_their_firmware_bytes() {
    let ctx = Context::default();
    let perf = plan(
        &Request::ApplySystemPowerProfile {
            spp: Spp::Performance,
        },
        &ctx,
    );
    assert!(perf.actions.contains(&AcpiAction::Sefm(0x00)));
    assert!(perf.actions.contains(&AcpiAction::Sepl(0x00)));
    for spp in [Spp::Balanced, Spp::PowerSaver] {
        let eco = plan(&Request::ApplySystemPowerProfile { spp }, &ctx);
        assert!(eco.actions.contains(&AcpiAction::Sefm(0x01)), "{spp:?}");
        assert!(eco.actions.contains(&AcpiAction::Sepl(0x01)), "{spp:?}");
    }
}

// --- constraint 3: SEPL's REPL pass (and wake) re-derive 0xCA/0xCB -----------

#[test]
fn mode_change_resends_custom_limits_after_sepl_when_they_are_in_force() {
    let limits = PowerLimits::new(7, 9).unwrap();
    let ctx = Context {
        desired_limits: Some(limits),
        ..Context::default()
    };
    let p = plan(
        &Request::ApplySystemPowerProfile { spp: Spp::Balanced },
        &ctx,
    );
    let sepl = index_of(&p.actions, AcpiAction::Sepl(0x01));
    let pl1 = index_of(
        &p.actions,
        AcpiAction::Ec88 {
            cmd: 0xB5,
            reg: 0xCA,
            lo: 7,
            hi: platform::PL_EPLT,
        },
    );
    let pl2 = index_of(
        &p.actions,
        AcpiAction::Ec88 {
            cmd: 0xB5,
            reg: 0xCB,
            lo: 9,
            hi: 0,
        },
    );
    assert!(
        sepl < pl1 && pl1 < pl2,
        "custom limits must follow SEPL: {:?}",
        p.actions
    );

    // With no limits in force the sequence leaves 0xCA/0xCB to the firmware.
    let bare = plan(
        &Request::ApplySystemPowerProfile { spp: Spp::Balanced },
        &Context::default(),
    );
    assert!(!bare.actions.iter().any(|a| matches!(
        a,
        AcpiAction::Ec88 {
            reg: 0xCA | 0xCB,
            ..
        }
    )));
}

#[test]
fn reset_and_resume_reapply_the_current_profile() {
    let ctx = Context {
        spp: Spp::Performance,
        desired_curve: Curve::Quiet,
        desired_limits: Some(PowerLimits::new(5, 5).unwrap()),
        cap_must_leave_vendor: false,
        curve_only: false,
    };
    for request in [Request::Reset, Request::Resume] {
        let p = plan(&request, &ctx);
        assert!(p.actions.contains(&AcpiAction::Sefm(0x00)), "{request:?}");
        assert!(p.actions.contains(&AcpiAction::Sepl(0x00)), "{request:?}");
        assert!(
            p.actions.contains(&AcpiAction::Ec88 {
                cmd: 0xB5,
                reg: 0x79,
                lo: Curve::Quiet.byte(),
                hi: 0,
            }),
            "{request:?}"
        );
        assert!(
            p.actions.contains(&AcpiAction::Ec88 {
                cmd: 0xB5,
                reg: 0xCA,
                lo: 5,
                hi: platform::PL_EPLT,
            }),
            "{request:?}"
        );
    }
}

/// TASKS r121 T210: a cap written from inside the firmware's 0xFF policy must leave that
/// policy first (`SEPL(0)` makes the EC ignore `0xCA/0xCB`), and must NOT release a manual
/// fan: the sequence has no `Fsl(0)`.
#[test]
fn a_cap_written_from_vendor_leaves_0xff_without_releasing_the_fan() {
    let ctx = Context {
        desired_curve: Curve::Quiet,
        cap_must_leave_vendor: true,
        ..Context::default()
    };
    let p = plan(&Request::SetPowerLimits { pl1: 15, pl2: 15 }, &ctx);
    assert_eq!(
        p.actions,
        vec![
            AcpiAction::Sefm(0x00),
            AcpiAction::Sepl(0x01),
            AcpiAction::Ec88 {
                cmd: 0xB5,
                reg: 0x79,
                lo: Curve::Quiet.byte(),
                hi: 0,
            },
            AcpiAction::Ec88 {
                cmd: 0xB5,
                reg: 0xCA,
                lo: 15,
                hi: platform::PL_EPLT,
            },
            AcpiAction::Ec88 {
                cmd: 0xB5,
                reg: 0xCB,
                lo: 15,
                hi: 0,
            },
        ]
    );
    assert!(
        !p.actions.contains(&AcpiAction::Fsl(0)),
        "a `pl` write must not release a manual fan"
    );
    // Outside vendor the sequence is unchanged: just the two PL registers.
    let p = plan(
        &Request::SetPowerLimits { pl1: 15, pl2: 15 },
        &Context::default(),
    );
    assert_eq!(p.actions.len(), 2);
}

// --- the guard: refuse, never clamp ------------------------------------------

#[test]
fn out_of_range_limits_are_refused_with_no_actions_and_the_deployed_wording() {
    let ctx = Context::default();
    for (pl1, pl2) in [(2u8, 6u8), (6, 21), (0, 0), (255, 255)] {
        let p = plan(&Request::SetPowerLimits { pl1, pl2 }, &ctx);
        assert!(
            p.actions.is_empty(),
            "a refusal must write nothing: {pl1}/{pl2}"
        );
        let ReplyPlan::Fixed(reply) = p.reply else {
            panic!("expected a fixed reply for {pl1}/{pl2}");
        };
        let Reply::Refused { note } = *reply else {
            panic!("expected a refusal for {pl1}/{pl2}, got {reply:?}");
        };
        // The same sentence the deployed Python executor answers with, so an operator
        // reading either log sees one story.
        let expected = format!("{}; refused", PowerLimits::new(pl1, pl2).unwrap_err());
        assert_eq!(note, expected);
    }
}

#[test]
fn in_range_limits_are_written_as_pl1_eplt_then_pl2_zero() {
    let ctx = Context::default();
    let p = plan(&Request::SetPowerLimits { pl1: 6, pl2: 8 }, &ctx);
    assert_eq!(
        execute(&p.actions, &mut MockAcpi::new()),
        vec![
            r"\_SB.PC00.LPCB.EC0.EC88 0xB5 0xCA 0x06 0x0A".to_owned(),
            r"\_SB.PC00.LPCB.EC0.EC88 0xB5 0xCB 0x08 0x00".to_owned(),
        ]
    );
}

// --- read-only guarantee, re-asserted on the Rust side ------------------------

#[test]
fn state_never_reads_a_control_register() {
    let p = plan(&Request::State, &Context::default());
    let reads: Vec<u8> = p
        .actions
        .iter()
        .filter_map(|a| match a {
            AcpiAction::Ec50(reg) => Some(*reg),
            _ => None,
        })
        .collect();
    assert_eq!(reads, vec![0x66, 0x60, 0x61, 0x70, 0xA1]);
    assert!(
        !reads.iter().any(|r| [0x77, 0x79, 0xCA, 0xCB].contains(r)),
        "control registers have no non-destructive read"
    );
    assert!(matches!(p.reply, ReplyPlan::Read(ReadKind::State)));
}

#[test]
fn snapshot_plans_one_state_read_and_both_replies() {
    let p = plan(&Request::Snapshot, &Context::default());
    assert!(matches!(
        p.reply,
        sv_hw::planner::ReplyPlan::Read(sv_hw::planner::ReadKind::Snapshot)
    ));
    assert_eq!(p.actions, sv_hw::platform::state_actions());
}

#[test]
fn status_needs_no_ec_access() {
    let p = plan(&Request::Status, &Context::default());
    assert!(p.actions.is_empty());
    assert!(matches!(p.reply, ReplyPlan::Read(ReadKind::Status)));
}

// --- tables and the wire shape ------------------------------------------------

#[test]
fn tables_come_from_the_platform() {
    for (request, key) in [
        (Request::PowerModes, "eco"),
        (Request::FanProfiles, "quiet"),
    ] {
        let p = plan(&request, &Context::default());
        assert!(p.actions.is_empty(), "{request:?} is read-only");
        let ReplyPlan::Fixed(reply) = p.reply else {
            panic!("expected a fixed reply for {request:?}");
        };
        let Reply::Table { entries } = *reply else {
            panic!("expected a table for {request:?}, got {reply:?}");
        };
        assert!(entries.contains_key(key), "{request:?}: {entries:?}");
    }
}

#[test]
fn render_matches_the_deployed_wire_shape() {
    // Pinned to what the deployed Python emits: "<method> <args...>", two-digit hex,
    // decimal for the FSL step, and no EC prefix for root-scope objects.
    assert_eq!(
        platform::render(&AcpiAction::Ec88 {
            cmd: 0xB5,
            reg: 0x79,
            lo: 0x00,
            hi: 0x00
        }),
        r"\_SB.PC00.LPCB.EC0.EC88 0xB5 0x79 0x00 0x00"
    );
    assert_eq!(
        platform::render(&AcpiAction::Ec50(0x66)),
        r"\_SB.PC00.LPCB.EC0.EC50 0x66"
    );
    assert_eq!(
        platform::render(&AcpiAction::Fsl(10)),
        r"\_SB.PC00.LPCB.EC0.TFN1._FSL 10"
    );
    assert_eq!(
        platform::render(&AcpiAction::Sefm(0x01)),
        r"\_SB.PC00.LPCB.EC0.SEFM 0x01"
    );
    assert_eq!(platform::render(&AcpiAction::RootRead("PWRS")), r"\PWRS");
    assert_eq!(
        platform::render(&AcpiAction::EcRead("CEFM")),
        r"\_SB.PC00.LPCB.EC0.CEFM"
    );
}

/// The transport seam: a mock records the whole sequence, so the executor loop can
/// be exercised without a machine (and without touching this one).
#[test]
fn mock_transport_sees_the_whole_sequence() {
    let mut acpi = MockAcpi::with_responses(&["0x0c16", "0x1", "0x1", "0x0", "0x0", "0x1", "0x0"]);
    let p = plan(&Request::State, &Context::default());
    let calls = execute(&p.actions, &mut acpi);
    assert_eq!(calls.len(), 11);
    assert_eq!(calls[0], r"\_SB.PC00.LPCB.EC0.EC50 0x66");
    assert_eq!(calls[10], r"\S0IX");

    let mut failing = MockAcpi::new();
    failing.fail = true;
    assert!(
        failing
            .call(r"\_SB.PC00.LPCB.EC0.CEFM")
            .unwrap_err()
            .to_string()
            .contains("AE_NOT_FOUND")
    );
}
