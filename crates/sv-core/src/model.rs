//! Domain model — types are the documentation (DESIGN.md §4.1).
//!
//! The central subtlety (erratum **B1**): the executor cannot read the EC fan
//! register (0x79 is write-only), so every "the fan is in curve X" signal is a
//! *claim*, never a *fact*. [`Observed`] carries only claims, so no code path
//! can conjure an EC confirmation.

use core::num::NonZeroU16;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// The lowest power limit the governor may command (the executor's safe envelope minimum,
/// TASKS r122 T213). One name for the floor used by the envelope loop and the skin backstop.
/// It is deliberately NOT `PowerLimits`' minimum: that pair is validated independently, and
/// the two must not be conflated.
pub const PL_FLOOR_W: u8 = 3;

/// A validated custom power-limit pair, in whole watts (ROADMAP Stage A4).
///
/// The envelope is the one measured on this machine (`sv-spec §3`): the
/// platform accepts 1..20 W but floors near 3.7 W, `0xFF` means "unlimited", and
/// `0x00` was never tested. An out-of-envelope request is a caller bug, so
/// construction **fails** instead of clamping: silently doing something other
/// than what was asked is the worse failure. The privileged executor enforces
/// the same envelope independently and refuses rather than clamps.
///
/// Deliberately **not** `Deserialize`: a derived impl would hand out unvalidated
/// values, defeating the point. Responses from the executor are treated as
/// claims (the registers are write-only anyway), so nothing needs to parse one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize)]
pub struct PowerLimits {
    pl1: u8,
    pl2: u8,
}

/// Which of the two limits was out of range.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PowerLimitField {
    /// The sustained limit (`0xCA`).
    Pl1,
    /// The short-term limit (`0xCB`).
    Pl2,
}

impl fmt::Display for PowerLimitField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PowerLimitField::Pl1 => "pl1",
            PowerLimitField::Pl2 => "pl2",
        })
    }
}

/// Why a [`PowerLimits`] could not be built.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PowerLimitError {
    pub which: PowerLimitField,
    pub watts: u8,
}

impl fmt::Display for PowerLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}={} W is outside the safe envelope [{}, {}] W",
            self.which,
            self.watts,
            PowerLimits::MIN_WATTS,
            PowerLimits::MAX_WATTS
        )
    }
}

impl std::error::Error for PowerLimitError {}

impl PowerLimits {
    /// Lowest accepted limit, in whole watts.
    pub const MIN_WATTS: u8 = 3;
    /// Highest accepted limit, in whole watts.
    pub const MAX_WATTS: u8 = 20;

    /// Build a validated pair. Both limits share the same envelope.
    pub fn new(pl1: u8, pl2: u8) -> Result<Self, PowerLimitError> {
        for (which, watts) in [(PowerLimitField::Pl1, pl1), (PowerLimitField::Pl2, pl2)] {
            if !(Self::MIN_WATTS..=Self::MAX_WATTS).contains(&watts) {
                return Err(PowerLimitError { which, watts });
            }
        }
        Ok(Self { pl1, pl2 })
    }

    /// The sustained limit (`0xCA`).
    #[must_use]
    pub const fn pl1(self) -> u8 {
        self.pl1
    }

    /// Clamp a wattage into the envelope, as a symmetric pair.
    ///
    /// Used by the closed loop, which must always be able to produce *some* valid
    /// pair from its own arithmetic. Note the deliberate asymmetry with [`Self::new`]:
    /// clamping is right for a controller's internal step (the envelope edges are
    /// safe, known values), while **refusing** is right at the boundary where an
    /// operator or a client asks for something out of range.
    #[must_use]
    pub fn clamped(watts: u8) -> Self {
        let w = watts.clamp(Self::MIN_WATTS, Self::MAX_WATTS);
        Self { pl1: w, pl2: w }
    }

    /// The short-term limit (`0xCB`).
    #[must_use]
    pub const fn pl2(self) -> u8 {
        self.pl2
    }
}

impl fmt::Display for PowerLimits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}W", self.pl1, self.pl2)
    }
}

/// Seconds since boot, read from `CLOCK_BOOTTIME` (DESIGN.md §4.4, erratum T1).
///
/// `CLOCK_BOOTTIME` — unlike `std::time::Instant` (`CLOCK_MONOTONIC`) — keeps
/// advancing across suspend, which is exactly what the resume-gap detector
/// needs.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BootTime(pub u64);

impl BootTime {
    /// Elapsed whole seconds since `earlier`, saturating at zero.
    #[must_use]
    pub const fn saturating_since(self, earlier: BootTime) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

impl fmt::Display for BootTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}s", self.0)
    }
}

/// The firmware fan curve we ask the EC to adopt (EC reg 0x79 bytes).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Curve {
    /// 0x05 — the firmware eco-path curve.
    Quiet,
    /// 0x00 — the firmware perf-path curve (our aggressive baseline).
    Cool,
}

impl Curve {
    /// The byte written to the EC fan-profile register.
    #[must_use]
    pub const fn byte(self) -> u8 {
        match self {
            Curve::Quiet => 0x05,
            Curve::Cool => 0x00,
        }
    }

    /// Lower-case wire name (`"quiet"` / `"cool"`), as spoken by the daemon.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Curve::Quiet => "quiet",
            Curve::Cool => "cool",
        }
    }
}

impl fmt::Display for Curve {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A declared system power profile (org.freedesktop.UPower.PowerProfiles).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Spp {
    Performance,
    Balanced,
    PowerSaver,
}

impl Spp {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Spp::Performance => "performance",
            Spp::Balanced => "balanced",
            Spp::PowerSaver => "power-saver",
        }
    }

    /// The tier's power-limit envelope in W (SKIN-THERMAL §12.1-4): eco 10 / balanced 15 /
    /// perf 20. Used by the `pl_per_tier` mode so the three tiers differ in watts, and so the
    /// VR/die constraint (which the fan barely moves) has an actuator.
    #[must_use]
    pub const fn pl_envelope_w(self) -> u8 {
        match self {
            Spp::PowerSaver => 10,
            // TASKS r35 S2 (owner 2026-11-11): balanced's long-term cap is 17 W. The S0'
            // six-arm split showed the 15 W cap alone costs ~8% clock (C: 2392 vs 2600)
            // and cannot be traded for stability (L walked the envelope down to 14). The
            // VR/die envelope still steps down on pressure, so this is a ceiling, not a floor.
            Spp::Balanced => 17,
            Spp::Performance => 20,
        }
    }

    /// Parse a tier name from the wire: the kebab-case [`Self::name`] verbs OR the
    /// Panasonic-official display names (docs/archive/UI-DESIGN.md §6.6 is a DRAFT; only its
    /// §6.4 applies), so `sv tier` takes either and a label pasted from the tray is not rejected.
    ///
    /// The user's three tiers are the SPP vocabulary, so a tier chosen in the tray and a
    /// profile reported by PPD speak one language (TASKS T3).
    ///
    /// # Errors
    /// Returns the offending string when it is not one of the known tiers.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "performance" | "best-performance" | "Best performance" => Ok(Self::Performance),
            "balanced" | "Balanced" => Ok(Self::Balanced),
            "power-saver" | "best-power-efficiency" | "Best power efficiency" => {
                Ok(Self::PowerSaver)
            }
            other => Err(format!(
                "unknown intent {other:?} (expected auto, power-saver, balanced or \
                 performance, or the official names best-power-efficiency / best-performance)"
            )),
        }
    }
}

impl fmt::Display for Spp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What the user asked for: a fixed tier, or `auto` (round 33 S3).
///
/// `auto` is a POLICY layer, not a fourth `Spp`: the controller still picks one of the three
/// tiers from the AC load, and every consumer of "the tier" keeps using [`Spp`]. The raw intent
/// is only for display ("the user chose auto/manual"); the effective tier is what drives PL
/// and EPP.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Intent {
    Auto,
    Manual(Spp),
}

impl Intent {
    /// The wire/display name (`auto` or the tier name).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual(tier) => tier.name(),
        }
    }

    /// The fixed tier, or `None` for `auto`.
    #[must_use]
    pub const fn manual(self) -> Option<Spp> {
        match self {
            Self::Auto => None,
            Self::Manual(tier) => Some(tier),
        }
    }

    /// Parse the intent file: `auto`, or any [`Spp`] name/official alias.
    ///
    /// # Errors
    /// Returns the offending string when it is neither `auto` nor a known tier.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.trim() == "auto" {
            return Ok(Self::Auto);
        }
        Spp::parse(raw).map(Self::Manual)
    }
}

impl fmt::Display for Intent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The executor's **claim** about the current fan state (DESIGN.md §4.3).
///
/// * `Quiet`/`Cool` — the executor *believes* it last selected this curve.
///   This is probabilistic: firmware (`REFM`/`WAK`) can silently overwrite the
///   register without the executor ever learning about it.
/// * `Manual(n)` — the user took over fan speed (`_FSL = n`, `n > 0`); the
///   governor yields.
/// * `Unknown` — `auto`, `override:0`, or a protocol shape we do not trust.
///   `override:0` is **not** manual (erratum B3): it releases `_FSL` back to
///   the EC while `fan == "auto"` says nothing about the curve.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Observed {
    Quiet,
    Cool,
    Manual(NonZeroU16),
    Unknown,
}

impl Observed {
    /// The claimed curve, if the claim is a curve at all.
    #[must_use]
    pub const fn curve(self) -> Option<Curve> {
        match self {
            Observed::Quiet => Some(Curve::Quiet),
            Observed::Cool => Some(Curve::Cool),
            Observed::Manual(_) | Observed::Unknown => None,
        }
    }

    /// `true` when the reported state cannot be trusted to equal `desired`
    /// (manual or unknown both trigger reconciliation; erratum B1).
    #[must_use]
    pub fn differs_from(self, desired: Curve) -> bool {
        match self {
            Observed::Unknown | Observed::Manual(_) => true,
            Observed::Quiet => desired != Curve::Quiet,
            Observed::Cool => desired != Curve::Cool,
        }
    }
}

impl fmt::Display for Observed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Observed::Quiet => f.write_str("quiet"),
            Observed::Cool => f.write_str("cool"),
            Observed::Manual(n) => write!(f, "manual:{n}"),
            Observed::Unknown => f.write_str("unknown"),
        }
    }
}

impl Serialize for Observed {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Observed::Manual(n) => s.collect_str(&format_args!("manual:{n}")),
            other => s.serialize_str(&other.to_string()),
        }
    }
}

struct ObservedVisitor;

impl Visitor<'_> for ObservedVisitor {
    type Value = Observed;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("one of quiet, cool, unknown, manual:<n>")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Observed, E> {
        match v {
            "quiet" => Ok(Observed::Quiet),
            "cool" => Ok(Observed::Cool),
            "unknown" | "auto" => Ok(Observed::Unknown),
            other => match other.strip_prefix("manual:") {
                Some(n) => n
                    .parse::<NonZeroU16>()
                    .map(Observed::Manual)
                    .map_err(|_| E::custom(format!("bad manual speed {other:?}"))),
                None => Err(E::custom(format!("unknown observed state {other:?}"))),
            },
        }
    }
}

impl<'de> Deserialize<'de> for Observed {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Observed, D::Error> {
        d.deserialize_str(ObservedVisitor)
    }
}

/// Why a curve write happened — the audit trail (DESIGN.md §4.8).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteCause {
    /// Cold-boot compensation (EC init clobbered our early write, issue #12).
    Bootstrap,
    /// Ordinary state reconciliation (`observed != desired`).
    Reconcile,
    /// Heartbeat / external trigger (periodic, resume or profile change).
    Reassert,
    /// Forced after a detected suspend/resume gap.
    Resume,
}

impl fmt::Display for WriteCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            WriteCause::Bootstrap => "bootstrap",
            WriteCause::Reconcile => "reconcile",
            WriteCause::Reassert => "reassert",
            WriteCause::Resume => "resume",
        };
        f.write_str(s)
    }
}

/// What this round should do about the curve (DESIGN.md §4.2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// Bootstrap or reconcile write.
    Apply(Curve),
    /// Forced heartbeat/external write.
    Reassert(Curve),
    /// User holds manual fan speed — stand down.
    Yield,
    /// Claim already equals desire — do nothing this round; heartbeat covers it.
    Noop,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TASKS r118 T200: `sv tier auto` is legal, so the error for a bad tier must name it.
    #[test]
    fn a_bad_tier_error_names_auto_too() {
        let err = Intent::parse("nonsense").unwrap_err();
        assert!(err.contains("auto"), "{err}");
        assert!(Intent::parse("auto").is_ok());
    }

    #[test]
    fn power_limits_reject_out_of_envelope() {
        // Both limits share the envelope; the error names the offending field.
        assert_eq!(
            PowerLimits::new(2, 6).unwrap_err(),
            PowerLimitError {
                which: PowerLimitField::Pl1,
                watts: 2
            }
        );
        assert_eq!(
            PowerLimits::new(6, 21).unwrap_err(),
            PowerLimitError {
                which: PowerLimitField::Pl2,
                watts: 21
            }
        );
        assert!(PowerLimits::new(0, 6).is_err());
        assert!(PowerLimits::new(6, 255).is_err());
    }

    #[test]
    fn power_limits_accept_the_envelope_edges() {
        for (pl1, pl2) in [(3, 3), (20, 20), (3, 20), (20, 3)] {
            let limits = PowerLimits::new(pl1, pl2).expect("in envelope");
            assert_eq!((limits.pl1(), limits.pl2()), (pl1, pl2));
        }
    }

    #[test]
    fn power_limits_serialize_flat_for_the_wire() {
        let limits = PowerLimits::new(6, 8).unwrap();
        assert_eq!(
            serde_json::to_string(&limits).unwrap(),
            r#"{"pl1":6,"pl2":8}"#
        );
        assert_eq!(limits.to_string(), "6/8W");
    }

    #[test]
    fn power_limit_error_message_matches_the_executor_wording() {
        // Same phrasing on both sides of the privileged boundary, so an operator
        // reading either log sees the same sentence.
        let e = PowerLimits::new(2, 6).unwrap_err();
        assert_eq!(
            e.to_string(),
            "pl1=2 W is outside the safe envelope [3, 20] W"
        );
    }

    #[test]
    fn power_limits_clamped_stays_inside_and_new_still_refuses() {
        // The controller clamps; the boundary refuses. Same envelope, two jobs.
        assert_eq!(PowerLimits::clamped(0).pl1(), PowerLimits::MIN_WATTS);
        assert_eq!(PowerLimits::clamped(255).pl1(), PowerLimits::MAX_WATTS);
        assert_eq!(PowerLimits::clamped(7).pl1(), 7);
        assert!(PowerLimits::new(0, 0).is_err());
    }

    #[test]
    fn claim_is_not_truth() {
        assert_eq!(Observed::Quiet.curve(), Some(Curve::Quiet));
        assert_eq!(Observed::Cool.curve(), Some(Curve::Cool));
        assert_eq!(Observed::Manual(60.try_into().unwrap()).curve(), None);
        assert_eq!(Observed::Unknown.curve(), None);
    }

    #[test]
    fn unknown_and_manual_differ_from_every_desire() {
        for desired in [Curve::Quiet, Curve::Cool] {
            assert!(Observed::Unknown.differs_from(desired));
            assert!(Observed::Manual(80.try_into().unwrap()).differs_from(desired));
        }
        assert!(!Observed::Quiet.differs_from(Curve::Quiet));
        assert!(Observed::Quiet.differs_from(Curve::Cool));
        assert!(!Observed::Cool.differs_from(Curve::Cool));
        assert!(Observed::Cool.differs_from(Curve::Quiet));
    }

    #[test]
    fn observed_serialization_roundtrips() {
        for value in [
            Observed::Quiet,
            Observed::Cool,
            Observed::Unknown,
            Observed::Manual(1.try_into().unwrap()),
            Observed::Manual(100.try_into().unwrap()),
        ] {
            let text = serde_json::to_string(&value).unwrap();
            let back: Observed = serde_json::from_str(&text).unwrap();
            assert_eq!(back, value, "roundtrip for {text}");
        }
        assert_eq!(
            serde_json::to_string(&Observed::Unknown).unwrap(),
            "\"unknown\""
        );
        assert_eq!(
            serde_json::to_string(&Observed::Manual(42.try_into().unwrap())).unwrap(),
            "\"manual:42\""
        );
        assert!(serde_json::from_str::<Observed>("\"manual:0\"").is_err());
        assert!(serde_json::from_str::<Observed>("\"nonsense\"").is_err());
    }

    #[test]
    fn curve_bytes_match_the_ec() {
        assert_eq!(Curve::Quiet.byte(), 0x05);
        assert_eq!(Curve::Cool.byte(), 0x00);
    }

    #[test]
    fn write_cause_display_matches_serde() {
        // `Display` and the serde `snake_case` rename are two separate mappings;
        // this locks them together so they cannot drift. It exercises every variant.
        for cause in [
            WriteCause::Bootstrap,
            WriteCause::Reconcile,
            WriteCause::Reassert,
            WriteCause::Resume,
        ] {
            let serde = serde_json::to_string(&cause).unwrap();
            assert_eq!(
                cause.to_string(),
                serde.trim_matches('"'),
                "Display/serde drift for {cause:?}"
            );
        }
    }

    #[test]
    fn spp_display_matches_serde() {
        for spp in [Spp::Performance, Spp::Balanced, Spp::PowerSaver] {
            let serde = serde_json::to_string(&spp).unwrap();
            assert_eq!(
                spp.to_string(),
                serde.trim_matches('"'),
                "Display/serde drift for {spp:?}"
            );
        }
    }
}

/// Whether the executor may write (the runtime axis: `live` vs `shadow`).
///
/// Deliberately distinct from [`crate::ControlMode`] (`system`/`sv`, who owns the fan): the
/// two used to share the word "mode", and conflating them is how a shadow run looks like a
/// control-mode change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    /// Decide and read, never write (DESIGN §13.5 step 1: 影子).
    Shadow,
    /// Perform the planned writes (DESIGN §13.5 step 2: the live executor).
    Live,
}

impl RunMode {
    /// Parse a mode name from configuration.
    ///
    /// # Errors
    /// Returns a message for anything but `shadow`/`live`; an unparsable mode must not
    /// silently become `live`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "shadow" => Ok(Self::Shadow),
            "live" => Ok(Self::Live),
            other => Err(format!(
                "mode={other:?} is not a mode (expected shadow or live)"
            )),
        }
    }

    /// The wire/display name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::Live => "live",
        }
    }
}
