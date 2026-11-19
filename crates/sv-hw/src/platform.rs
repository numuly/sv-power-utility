//! The SV1 platform: constants and the **ordered** action sequences.
//!
//! This is where the frozen hardware contract (`sv-spec.md` v1) is encoded, and
//! where the three re-application constraints live — each next to its reason,
//! because the reason is the part that is easy to lose:
//!
//! 1. the EC **ignores `0x79` while `_FSL` is non-zero** -> release the override
//!    first (sv-spec §6);
//! 2. `SEFM`'s `REFM` pass re-derives `0x79` from `CEFM` -> a desired curve must be
//!    re-written *after* a mode change (sv-spec §10 constraint 3);
//! 3. `SEPL`'s `REPL` pass re-derives `0xCA/0xCB` (and wake does too) -> custom PL
//!    must be re-sent after either (sv-spec §10 constraint 2, measured ROADMAP §7).

use crate::acpi::AcpiAction;
use sv_core::{Curve, PowerLimits, Spp};

/// TASKS r145 S2 / r147 S1: read `/sys/class/dmi/id/product_name` (or a drill directory) and
/// decide whether this is a supported model. The ALLOWLIST lives in
/// [`sv_core::platform`] -- this is only the I/O half.
///
/// # Errors
/// The file is unreadable/empty, or the model is outside the allowlist.
pub fn product_name(dmi_dir: &std::path::Path) -> Result<String, String> {
    let path = dmi_dir.join("product_name");
    let name = std::fs::read_to_string(&path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?
        .trim()
        .to_owned();
    if name.is_empty() {
        return Err(format!("{} is empty", path.display()));
    }
    Ok(name)
}

pub fn detect(dmi_dir: &std::path::Path) -> Result<String, String> {
    let name = product_name(dmi_dir)?;
    if sv_core::platform::platform_support(&name) {
        Ok(name)
    } else {
        Err(format!(
            "unsupported platform {name:?} (this build writes the {} EC contract)",
            sv_core::platform::SUPPORTED_PREFIX
        ))
    }
}

/// TASKS r147 S1: where the executor records its platform decision, for every OTHER writer
/// (the governor, `sv-epp`, the CLI/tray). 0644 so an unprivileged reader can see WHY the
/// machine is not driven. `SV_PLATFORM_RECORD` is the test/drill seam.
pub const RECORD_PATH: &str = "/run/sv-platform/platform";
/// Default DMI directory (`SV_HW_DMI_DIR` overrides it for tests/drills).
pub const DMI_DIR: &str = "/sys/class/dmi/id";

/// The DMI directory this process checks.
#[must_use]
pub fn dmi_dir() -> std::path::PathBuf {
    std::env::var_os("SV_HW_DMI_DIR").map_or_else(
        || std::path::PathBuf::from(DMI_DIR),
        std::path::PathBuf::from,
    )
}

/// The record path (`SV_PLATFORM_RECORD` overrides).
#[must_use]
pub fn record_path() -> std::path::PathBuf {
    std::env::var_os("SV_PLATFORM_RECORD").map_or_else(
        || std::path::PathBuf::from(RECORD_PATH),
        std::path::PathBuf::from,
    )
}

/// Write the platform record (atomic rename, 0644). Best-effort: the caller journals a
/// warning, but a record failure must not change the platform DECISION.
///
/// # Errors
/// The file could not be written/renamed.
pub fn write_record(id: Option<&str>, supported: bool, forced: bool) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    let path = record_path();
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let text = format!(
        "id={}\nsupported={}\nforced={}\npid={}\nboot_id={boot_id}\n",
        id.unwrap_or("unknown"),
        if supported { "yes" } else { "no" },
        if forced { "yes" } else { "no" },
        std::process::id(),
    );
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        file.flush()?;
        Ok(())
    };
    if let Err(err) = write().and_then(|()| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {err}", path.display()));
    }
    Ok(())
}

/// The EC namespace (DSDT-defined).
pub const EC_PATH: &str = r"\_SB.PC00.LPCB.EC0";
/// The fan-speed override path; `0` releases the curve.
pub const FSL_PATH: &str = r"\_SB.PC00.LPCB.EC0.TFN1._FSL";
/// The EC mailbox command byte for the data ("bank Y") space.
pub const FAN_REG_CMD: u8 = 0xB5;
/// The fan-curve register.
pub const FAN_PROFILE_REG: u8 = 0x79;
/// The sustained power limit.
pub const PL1_REG: u8 = 0xCA;
/// The short-term power limit.
pub const PL2_REG: u8 = 0xCB;
/// `EPLT` is `REPL`'s high byte for `0xCA`; eco uses `CTN2(1)` = 10, and the
/// measured effect of {0, 10, 30, 60} is identical (sv-spec §3).
pub const PL_EPLT: u8 = 10;

/// Temperature registers readable with `EC50`. **Temperature bank only**: the
/// control registers have no non-destructive read, so they must never appear here.
pub const TEMPERATURE_REGISTERS: [(&str, u8); 5] = [
    ("memory", 0x66),
    ("skin1", 0x60),
    ("skin2", 0x61),
    ("vr", 0x70),
    ("charger1", 0xA1),
];
/// EC0-scope state variables (only trustworthy when written through the setters).
pub const AML_STATE_VARIABLES: [&str; 4] = ["CEFM", "EPLE", "PEN1", "PEN2"];
/// Root-scope flags; `REPL` reads them to pick its S0i1/S0i3 branch.
pub const ROOT_FLAGS: [&str; 2] = ["PWRS", "S0IX"];

/// A firmware power mode (`SEFM`/`SEPL` byte pair).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerMode {
    pub sefm: u8,
    pub sepl: u8,
}

/// `perf`: limits unlocked, DPTF disabled.
pub const MODE_PERF: PowerMode = PowerMode {
    sefm: 0x00,
    sepl: 0x00,
};
/// `eco`: DPTF power limits active.
pub const MODE_ECO: PowerMode = PowerMode {
    sefm: 0x01,
    sepl: 0x01,
};

/// The system power profile -> firmware mode mapping (sv-spec §6).
#[must_use]
pub fn mode_for(spp: Spp) -> PowerMode {
    match spp {
        Spp::Performance => MODE_PERF,
        Spp::Balanced | Spp::PowerSaver => MODE_ECO,
    }
}

/// Render an action to its exact `/proc/acpi/call` payload.
///
/// The shape is pinned to what the deployed Python executor emits
/// (`" ".join([method, *args])`, two-digit hex), because the migration path is a
/// drop-in replacement, not a new dialect.
#[must_use]
pub fn render(action: &AcpiAction) -> String {
    match action {
        AcpiAction::Ec88 { cmd, reg, lo, hi } => {
            format!("{EC_PATH}.EC88 {cmd:#04X} {reg:#04X} {lo:#04X} {hi:#04X}")
        }
        AcpiAction::Sefm(mode) => format!("{EC_PATH}.SEFM {mode:#04X}"),
        AcpiAction::Sepl(mode) => format!("{EC_PATH}.SEPL {mode:#04X}"),
        AcpiAction::Fsl(step) => format!("{FSL_PATH} {step}"),
        AcpiAction::Ec50(reg) => format!("{EC_PATH}.EC50 {reg:#04X}"),
        AcpiAction::EcRead(name) => format!("{EC_PATH}.{name}"),
        AcpiAction::RootRead(name) => format!("\\{name}"),
    }
}

/// Select a fan curve (constraint 1: release `_FSL` first).
#[must_use]
pub fn fan_profile_actions(curve: Curve) -> Vec<AcpiAction> {
    vec![
        AcpiAction::Fsl(0),
        AcpiAction::Ec88 {
            cmd: FAN_REG_CMD,
            reg: FAN_PROFILE_REG,
            lo: curve.byte(),
            hi: 0,
        },
    ]
}

/// Change the firmware power mode, then re-assert the desired curve
/// (constraint 2), then re-send custom limits if any are in force (constraint 3).
///
/// One sequence, in this order, because the mode change clobbers both the curve
/// and the limits: doing it as separate calls would leave a window where the
/// machine runs on firmware defaults.
#[must_use]
pub fn power_mode_actions(
    mode: PowerMode,
    desired_curve: Curve,
    desired_limits: Option<PowerLimits>,
) -> Vec<AcpiAction> {
    let mut actions = vec![
        AcpiAction::Fsl(0),
        AcpiAction::Sefm(mode.sefm),
        AcpiAction::Sepl(mode.sepl),
        AcpiAction::Ec88 {
            cmd: FAN_REG_CMD,
            reg: FAN_PROFILE_REG,
            lo: desired_curve.byte(),
            hi: 0,
        },
    ];
    if let Some(limits) = desired_limits {
        actions.extend(power_limit_actions(limits));
    }
    actions
}

/// Release the power policy to the firmware while keeping the durable fan policy cool
/// (TASKS S10; OWNERSHIP.md §2.3).
///
/// Used by `sv pl --clear`, `sv restore` and `mode=system`. `SEFM(0)` makes the firmware's
/// REFM pass derive `0x79 = 0x00` (cool), and `SEPL(1)` makes REPL restore the firmware's
/// **bounded** eco table (10/10 W). `SEPL(0)` is deliberately NOT used: its re-derive writes
/// `0xFF` (no limit), which is not the fail-safe direction. The desired curve is re-asserted
/// last, so the sequence never leaves the machine on a firmware default.
#[must_use]
pub fn release_to_firmware_actions(desired_curve: Curve) -> Vec<AcpiAction> {
    vec![
        AcpiAction::Fsl(0),
        AcpiAction::Sefm(0x00),
        AcpiAction::Sepl(0x01),
        AcpiAction::Ec88 {
            cmd: FAN_REG_CMD,
            reg: FAN_PROFILE_REG,
            lo: desired_curve.byte(),
            hi: 0,
        },
    ]
}

/// Write a custom cap FROM the firmware's 0xFF policy (TASKS r121 T210).
///
/// While `SEPL(0)` is in force the EC ignores `0xCA/0xCB`, so a bare `SetPowerLimits` is a
/// silent no-op. This sequence leaves 0xFF first (`SEFM(0)` + `SEPL(1)`, whose REPL re-derive
/// also rebuilds the PL table), re-asserts the durable curve, and only then writes the cap.
/// `Fsl(0)` is NOT here on purpose: a manual fan override must survive a `pl` write (r120).
#[must_use]
pub fn leave_vendor_with_limits_actions(
    limits: PowerLimits,
    desired_curve: Curve,
) -> Vec<AcpiAction> {
    let mut actions = vec![
        AcpiAction::Sefm(0x00),
        AcpiAction::Sepl(0x01),
        AcpiAction::Ec88 {
            cmd: FAN_REG_CMD,
            reg: FAN_PROFILE_REG,
            lo: desired_curve.byte(),
            hi: 0,
        },
    ];
    actions.extend(power_limit_actions(limits));
    actions
}

/// Write guarded custom power limits: PL1 with `EPLT`, PL2 with `0` (sv-spec §3).
#[must_use]
pub fn power_limit_actions(limits: PowerLimits) -> Vec<AcpiAction> {
    vec![
        AcpiAction::Ec88 {
            cmd: FAN_REG_CMD,
            reg: PL1_REG,
            lo: limits.pl1(),
            hi: PL_EPLT,
        },
        AcpiAction::Ec88 {
            cmd: FAN_REG_CMD,
            reg: PL2_REG,
            lo: limits.pl2(),
            hi: 0,
        },
    ]
}

/// Release the fan-speed override (`_FSL = 0`), handing the curve back to the EC.
#[must_use]
pub fn release_fan_speed_actions() -> Vec<AcpiAction> {
    vec![AcpiAction::Fsl(0)]
}

/// Pin the durable fan policy to `CEFM=0` (OWNERSHIP.md §2.3).
///
/// Only `SEFM` is written: the firmware's `REFM` pass then re-derives `0x79` to `0x00` (cool)
/// on every `WAK`/`SEFM`, so the worst case after any re-derivation is the safe curve.
/// `SEPL` is deliberately left alone -- a `SEPL(0)` re-derive sets `EPLE=0` and the firmware's
/// `REPL` then writes `0xFF` (no limit), which is not the fail-safe direction.
#[must_use]
pub fn pin_durable_curve_actions() -> Vec<AcpiAction> {
    vec![AcpiAction::Sefm(0)]
}

/// Set a fan-speed override. Note this intentionally leaves `0x79` alone: a
/// non-zero `_FSL` is what makes the EC ignore the curve, which is the point.
#[must_use]
pub fn fan_speed_actions(step: u8) -> Vec<AcpiAction> {
    vec![AcpiAction::Fsl(step)]
}

/// The governor's LEAN read (round 26 S12): every EC temperature plus only the two AML
/// variables it consumes (`CEFM`/`EPLE`). 7 reads instead of `state_actions`' 11; the CLI and
/// the tray keep the full `state`/`snapshot`.
#[must_use]
pub fn governor_state_actions() -> Vec<AcpiAction> {
    let mut actions: Vec<AcpiAction> = TEMPERATURE_REGISTERS
        .iter()
        .map(|(_, reg)| AcpiAction::Ec50(*reg))
        .collect();
    for name in ["CEFM", "EPLE"] {
        actions.push(AcpiAction::EcRead(name));
    }
    actions
}

/// Read-only telemetry: temperatures, then the EC0 AML state, then root flags.
#[must_use]
pub fn state_actions() -> Vec<AcpiAction> {
    let mut actions: Vec<AcpiAction> = TEMPERATURE_REGISTERS
        .iter()
        .map(|(_, reg)| AcpiAction::Ec50(*reg))
        .collect();
    actions.extend(AML_STATE_VARIABLES.iter().map(|n| AcpiAction::EcRead(n)));
    actions.extend(ROOT_FLAGS.iter().map(|n| AcpiAction::RootRead(n)));
    actions
}

#[cfg(test)]
mod detect_tests {
    use super::detect;

    #[test]
    fn accepts_the_sv1_family_and_refuses_anything_else() {
        let dir = std::env::temp_dir().join(format!("sv-dmi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmpdir");
        std::fs::write(dir.join("product_name"), "CFSV1-2\n").expect("product");
        assert_eq!(detect(&dir).expect("an SV1"), "CFSV1-2");
        std::fs::write(dir.join("product_name"), "XPS-13-9310\n").expect("product");
        let err = detect(&dir).expect_err("another vendor");
        assert!(err.contains("unsupported platform"), "{err}");
        std::fs::write(dir.join("product_name"), "   \n").expect("product");
        assert!(detect(&dir).is_err(), "an empty model is not an SV1");
        std::fs::remove_file(dir.join("product_name")).expect("remove");
        assert!(detect(&dir).is_err(), "a missing model is not an SV1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
