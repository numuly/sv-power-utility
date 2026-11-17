//! The ONE vendor/ownership truth shared by the governor and the executor (TASKS r122 T212).
//!
//! Three bugs in three rounds came from different layers answering "is the EC inside the
//! firmware's 0xFF policy, and who owns the fan?" differently:
//!
//! * r118: the governor staged under a manual marker (the exit's `Fsl(0)` took the fan back);
//! * r120: the governor stayed in `VendorPerf` after a manual fan was set (no PL cap);
//! * r121: an external `sv pl --clear` took the EC out of 0xFF while the governor stayed in
//!   `VendorPerf` (performance tier silently at 10 W).
//!
//! This module is the shared, PURE answer. It performs no I/O and journals nothing, so the
//! table tests below pin the ORDER (trip/confirm -> exit_pending -> manual -> external truth
//! -> staging -> not-wanted) instead of a 100-line nested `if`. The engine turns a
//! [`VendorDecision`] into journal lines and EC calls; the executor uses [`VendorTruth`] alone
//! to decide whether a cap write must leave 0xFF first.
//!
//! `PlMode` stays the governor's internal loop state (it still carries staging timing and the
//! exit retry). "Is the EC in 0xFF" is [`VendorTruth`] and nothing else.

use crate::pl::PlMode;

/// What the EC/executor says about the firmware's 0xFF policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VendorTruth {
    /// Still inside: `EPLE=0x0`, or (AML unreadable) the executor claims `vendor`.
    Inside,
    /// Confirmed out: `EPLE != 0`, or (AML unreadable) the claim says `none`/`envelope`.
    /// The `&'static str` names the source for the journal (`EPLE` or `claim`).
    Left(&'static str),
    /// Neither source answered: INERT. A claim we could not read must never fake an exit
    /// (that would drop a working 0xFF and re-assert a cap the firmware is not honouring).
    Unknown,
}

/// The executor's PL claim, as it appears in `status.pl`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlClaim<'a> {
    /// `vendor`, `envelope`, `none`, or `None` when the executor has no opinion.
    pub mode: Option<&'a str>,
    /// Whether that mode was ever CONFIRMED (an executor that just started says `false`).
    pub known: bool,
}

impl VendorTruth {
    /// Whether a cap write must LEAVE the 0xFF policy first (TASKS r124 T216).
    ///
    /// `Inside` -> yes (the firmware's policy is in force and ignores `0xCA/0xCB`); `Unknown` ->
    /// yes (an extra `SEFM/SEPL` does not change the direction, while a silent no-op does);
    /// `Left` -> no, the envelope already governs.
    #[must_use]
    pub fn must_leave(self) -> bool {
        !matches!(self, Self::Left(_))
    }

    /// The EC's `EPLE` is the truth; the claim is only a fallback when AML could not be read.
    ///
    /// `eple` is the already-parsed AML value (`0x0` = 0xFF policy still in force).
    #[must_use]
    pub fn from_ec(eple: Option<u64>, claim: PlClaim<'_>) -> Self {
        if let Some(value) = eple {
            return if value == 0 {
                Self::Inside
            } else {
                Self::Left("EPLE")
            };
        }
        if !claim.known {
            return Self::Unknown;
        }
        match claim.mode {
            Some("vendor") => Self::Inside,
            Some("none") | Some("envelope") => Self::Left("claim"),
            _ => Self::Unknown,
        }
    }
}

/// Parse an AML register value as the executor writes it (`0x1`, `0X0`, `1`).
#[must_use]
pub fn parse_aml_hex(raw: &str) -> Option<u64> {
    let text = raw.trim();
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u64::from_str_radix(digits, 16).ok()
}

/// The vendor/ownership decision for ONE tick (pure: no I/O, no journal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VendorDecision {
    /// Nothing to change: stay inside 0xFF, stay in staging, or nothing is wanted.
    Keep,
    /// A refused hand-back is still owed: retry the normal exit.
    RetryExit,
    /// Hand the PL back and leave 0xFF; the release also drops a manual marker.
    Leave,
    /// Leave 0xFF and re-take this manual duty (`Fsl(0)` dropped it).
    LeaveManual(u8),
    /// A manual fan owns the fan while we are NOT in 0xFF: do not stage (journal once).
    ManualBlock,
    /// The EC already left 0xFF (external `sv pl`/mode round trip): drop the internal mode
    /// only. The source (`EPLE`/`claim`) is for the journal.
    ReconcileLeft(&'static str),
    /// Start a staging episode (the caller writes the caps and waits for the fan).
    BeginStaging,
    /// Advance the current staging episode (timeout, caps, entry).
    Stage,
}

/// What a `Reset`/`Resume` must re-apply (TASKS r124 T215).
///
/// `Reset`/`Resume` re-apply the executor's remembered system profile, which is
/// `Balanced`/`None` after a bare `sv-hw` restart. The EC's `EPLE` is the truth about the
/// 0xFF policy, so it decides here too; the executor's memory is only a fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetProfile {
    /// Re-apply this system profile (SEFM/SEPL + the remembered cap + the curve).
    Apply(crate::Spp),
    /// The EC cannot say and nothing is remembered: re-assert only the curve. Guessing
    /// `Balanced` here is what silently dropped a working 0xFF to 17/20.
    CurveOnly,
}

/// The profile a `Reset`/`Resume` must re-apply (TASKS r124 T215).
///
/// * `EPLE=0` -> the firmware 0xFF policy, i.e. `Performance` (idempotent, and never the
///   executor's default `Balanced`);
/// * `EPLE!=0` -> what the executor remembers, or the conservative `Balanced` when it does
///   not (the EC is already OUT of 0xFF, so this cannot overwrite a working 0xFF);
/// * `Unknown` -> the remembered profile, else [`ResetProfile::CurveOnly`].
#[must_use]
pub fn reset_profile(truth: VendorTruth, remembered: Option<crate::Spp>) -> ResetProfile {
    match truth {
        VendorTruth::Inside => ResetProfile::Apply(crate::Spp::Performance),
        VendorTruth::Left(_) => ResetProfile::Apply(remembered.unwrap_or(crate::Spp::Balanced)),
        VendorTruth::Unknown => remembered.map_or(ResetProfile::CurveOnly, ResetProfile::Apply),
    }
}

/// Everything [`decide_vendor`] needs. `order` is the order of the fields' use, not a
/// decoration: see the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VendorInput {
    /// The effective tier wants the firmware's 0xFF performance policy.
    pub want: bool,
    /// The active manual marker's duty, when one owns the fan.
    pub manual: Option<u8>,
    /// The governor's internal loop state.
    pub mode: PlMode,
    /// A hand-back was refused and is still owed.
    pub exit_pending: bool,
    /// What the EC/executor says about 0xFF.
    pub truth: VendorTruth,
    /// The staging entry gate is open AND no timeout blocks it (only read in `TierEnvelope`).
    pub staging_allowed: bool,
}

/// The vendor/ownership decision table. Order, as in the engine since r121:
///
/// 1. a refused hand-back (`exit_pending`) is retried first -- never stacked;
/// 2. a manual marker owns the fan: leave 0xFF keeping the duty, or block staging;
/// 3. the EC says it already left 0xFF: drop the internal mode (no EC write);
/// 4. staging (entry/advance);
/// 5. not wanted: leave an episode that is in progress.
#[must_use]
pub fn decide_vendor(input: &VendorInput) -> VendorDecision {
    // 1. A refused hand-back is still owed. With a manual fan the retry must keep the duty
    //    (the exit's `Fsl(0)` would otherwise drop it on top of a refused clear).
    if input.exit_pending {
        return match (input.want, input.manual) {
            (true, Some(speed)) => VendorDecision::LeaveManual(speed),
            _ => VendorDecision::RetryExit,
        };
    }
    // 2. A manual marker owns the fan. Inside 0xFF, leaving is the fix (r120: the fan obeyed
    //    the human while the package ran uncapped). Outside it, never stage -- every staging
    //    hand-back starts with `Fsl(0)`.
    if let Some(speed) = input.manual {
        if input.want {
            return match input.mode {
                PlMode::VendorPerf => VendorDecision::LeaveManual(speed),
                PlMode::Staging | PlMode::TierEnvelope => VendorDecision::ManualBlock,
            };
        }
        // `want == false` falls through to the normal exit below.
    }
    // 3. The EC already left 0xFF (external PL write / mode round trip): only the internal
    //    mode is stale, so no EC write is owed.
    if input.want && input.mode == PlMode::VendorPerf {
        return match input.truth {
            VendorTruth::Left(source) => VendorDecision::ReconcileLeft(source),
            VendorTruth::Inside | VendorTruth::Unknown => VendorDecision::Keep,
        };
    }
    // 4. Staging.
    if input.want {
        return match input.mode {
            PlMode::Staging => VendorDecision::Stage,
            PlMode::TierEnvelope if input.staging_allowed => VendorDecision::BeginStaging,
            // `VendorPerf` is unreachable here (handled above), listed for totality.
            PlMode::TierEnvelope | PlMode::VendorPerf => VendorDecision::Keep,
        };
    }
    // 5. Not wanted: leave an episode that is in progress (leaving 0xFF/staging is cooler).
    match input.mode {
        PlMode::Staging | PlMode::VendorPerf => VendorDecision::Leave,
        PlMode::TierEnvelope => VendorDecision::Keep,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(mode: PlMode) -> VendorInput {
        VendorInput {
            want: true,
            manual: None,
            mode,
            exit_pending: false,
            truth: VendorTruth::Inside,
            staging_allowed: false,
        }
    }

    /// TASKS r122 T212: the decision table, one row per shape the last three bugs hit.
    #[test]
    fn the_vendor_decision_table_is_the_order() {
        // exit_pending first: a manual fan keeps its duty on the retry, otherwise retry.
        let mut i = input(PlMode::Staging);
        i.exit_pending = true;
        assert_eq!(decide_vendor(&i), VendorDecision::RetryExit);
        i.want = true;
        i.manual = Some(60);
        assert_eq!(decide_vendor(&i), VendorDecision::LeaveManual(60));
        i.want = false;
        assert_eq!(decide_vendor(&i), VendorDecision::RetryExit);

        // manual + wanted: inside 0xFF leave keeping the duty; outside never stage.
        for mode in [PlMode::TierEnvelope, PlMode::Staging] {
            let mut i = input(mode);
            i.manual = Some(60);
            assert_eq!(decide_vendor(&i), VendorDecision::ManualBlock);
        }
        let mut i = input(PlMode::VendorPerf);
        i.manual = Some(45);
        assert_eq!(decide_vendor(&i), VendorDecision::LeaveManual(45));

        // manual + NOT wanted: the normal exit owns it (it clears the marker).
        let mut i = input(PlMode::VendorPerf);
        i.manual = Some(60);
        i.want = false;
        assert_eq!(decide_vendor(&i), VendorDecision::Leave);

        // external truth while in 0xFF: EPLE/claim Left reconciles, Inside/Unknown keeps.
        for (truth, expected) in [
            (
                VendorTruth::Left("EPLE"),
                VendorDecision::ReconcileLeft("EPLE"),
            ),
            (
                VendorTruth::Left("claim"),
                VendorDecision::ReconcileLeft("claim"),
            ),
            (VendorTruth::Inside, VendorDecision::Keep),
            (VendorTruth::Unknown, VendorDecision::Keep),
        ] {
            let mut i = input(PlMode::VendorPerf);
            i.truth = truth;
            assert_eq!(decide_vendor(&i), expected, "{truth:?}");
        }

        // staging: advance, or begin when the gate is open; otherwise keep.
        assert_eq!(
            decide_vendor(&input(PlMode::Staging)),
            VendorDecision::Stage
        );
        let mut i = input(PlMode::TierEnvelope);
        i.staging_allowed = true;
        assert_eq!(decide_vendor(&i), VendorDecision::BeginStaging);
        assert_eq!(
            decide_vendor(&input(PlMode::TierEnvelope)),
            VendorDecision::Keep
        );

        // not wanted: leave an episode, do nothing in the envelope.
        for (mode, expected) in [
            (PlMode::Staging, VendorDecision::Leave),
            (PlMode::VendorPerf, VendorDecision::Leave),
            (PlMode::TierEnvelope, VendorDecision::Keep),
        ] {
            let mut i = input(mode);
            i.want = false;
            assert_eq!(decide_vendor(&i), expected);
        }
    }

    /// The truth precedence: EPLE wins over any claim, and an unknown claim is INERT.
    #[test]
    fn the_ec_is_the_truth_and_an_unreadable_claim_changes_nothing() {
        let vendor = PlClaim {
            mode: Some("vendor"),
            known: true,
        };
        let none = PlClaim {
            mode: Some("none"),
            known: true,
        };
        assert_eq!(VendorTruth::from_ec(Some(0), none), VendorTruth::Inside);
        assert_eq!(
            VendorTruth::from_ec(Some(1), vendor),
            VendorTruth::Left("EPLE")
        );
        assert_eq!(VendorTruth::from_ec(None, vendor), VendorTruth::Inside);
        assert_eq!(VendorTruth::from_ec(None, none), VendorTruth::Left("claim"));
        assert_eq!(
            VendorTruth::from_ec(
                None,
                PlClaim {
                    mode: Some("envelope"),
                    known: true
                }
            ),
            VendorTruth::Left("claim")
        );
        assert_eq!(
            VendorTruth::from_ec(None, PlClaim::default()),
            VendorTruth::Unknown
        );
        assert_eq!(
            VendorTruth::from_ec(
                None,
                PlClaim {
                    mode: Some("none"),
                    known: false
                }
            ),
            VendorTruth::Unknown,
            "an unconfirmed claim must not fake an exit"
        );
    }

    /// TASKS r124 T215: a reset must follow the EC, not the executor's default profile.
    #[test]
    fn a_reset_follows_the_ec_and_never_guesses_into_0xff() {
        use crate::Spp;
        // The EC says 0xFF: Performance, whatever the executor remembers.
        assert_eq!(
            reset_profile(VendorTruth::Inside, None),
            ResetProfile::Apply(Spp::Performance)
        );
        assert_eq!(
            reset_profile(VendorTruth::Inside, Some(Spp::Balanced)),
            ResetProfile::Apply(Spp::Performance),
            "a stale remembered profile must not override the EC"
        );
        // Out of 0xFF: the remembered profile, else the conservative Balanced.
        assert_eq!(
            reset_profile(VendorTruth::Left("EPLE"), Some(Spp::PowerSaver)),
            ResetProfile::Apply(Spp::PowerSaver)
        );
        assert_eq!(
            reset_profile(VendorTruth::Left("claim"), None),
            ResetProfile::Apply(Spp::Balanced)
        );
        // Unknown: remembered, else the curve only -- never a guessed profile.
        assert_eq!(
            reset_profile(VendorTruth::Unknown, Some(Spp::Performance)),
            ResetProfile::Apply(Spp::Performance)
        );
        assert_eq!(
            reset_profile(VendorTruth::Unknown, None),
            ResetProfile::CurveOnly
        );
    }

    /// TASKS r124 T216: the context flag means "a cap write must leave 0xFF", not "the EC is
    /// in 0xFF" -- `Unknown` must take the leave path too.
    #[test]
    fn must_leave_covers_inside_and_unknown_but_not_left() {
        assert!(VendorTruth::Inside.must_leave());
        assert!(VendorTruth::Unknown.must_leave());
        assert!(!VendorTruth::Left("EPLE").must_leave());
        assert!(!VendorTruth::Left("claim").must_leave());
    }

    #[test]
    fn aml_values_parse_with_and_without_the_prefix() {
        assert_eq!(parse_aml_hex("0x0"), Some(0));
        assert_eq!(parse_aml_hex("0X1"), Some(1));
        assert_eq!(parse_aml_hex("1"), Some(1));
        assert_eq!(parse_aml_hex("0x10"), Some(16));
        assert_eq!(parse_aml_hex("garbage"), None);
        assert_eq!(parse_aml_hex("0x"), None);
    }
}
