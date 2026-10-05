//! Domain model — types are the documentation (DESIGN.md §4.1).
//!
//! The central subtlety (erratum **B1**): the executor cannot read the EC fan
//! register (0x79 is write-only), so every "the fan is in curve X" signal is a
//! *claim*, never a *fact*. [`Observed`] carries claims; [`Fact`] is
//! deliberately uninhabited so no code path can conjure an EC confirmation.

use core::num::NonZeroU16;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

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
}

impl fmt::Display for Spp {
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
    /// Forced after a system power profile change.
    ProfileChange,
    /// Initial write at governor start.
    Startup,
}

impl fmt::Display for WriteCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            WriteCause::Bootstrap => "bootstrap",
            WriteCause::Reconcile => "reconcile",
            WriteCause::Reassert => "reassert",
            WriteCause::Resume => "resume",
            WriteCause::ProfileChange => "profile_change",
            WriteCause::Startup => "startup",
        };
        f.write_str(s)
    }
}

/// The governor's own internal state transition (for logs/audit).
/// Distinct from the executor→governor [`Event`] stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transition {
    ToCool,
    ToQuiet,
    QuietStart,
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

/// Executor → governor events (DESIGN.md §4.3). These are **triggers**, not
/// facts; they can only bring a heartbeat forward, never replace it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Wrote {
        curve: Curve,
        at: BootTime,
        cause: WriteCause,
    },
    ProfileChanged {
        spp: Spp,
        applied_curve: Option<Curve>,
        at: BootTime,
    },
    /// Cold-start window closed, or the executor restarted. Binds the cold-boot
    /// bootstrap to the **EC lifecycle** (erratum B6), not the governor's.
    EcInitialized,
    ManualOverride {
        speed: NonZeroU16,
    },
    ManualReleased,
}

// ---------------------------------------------------------------------------
// claim vs. truth (erratum B1, DESIGN.md §10.1)
// ---------------------------------------------------------------------------

/// **Uninhabited.** There is no value of this type, therefore no function can
/// return one: EC confirmation is unrepresentable by construction (erratum B1,
/// DESIGN.md §10.1).
///
/// The compile-fail doctest below is the machine-checked proof:
///
/// ```compile_fail
/// use nagi_core::Fact;
/// // The only variant needs an `Infallible` value, which cannot exist.
/// let _: Fact<u8> = Fact::Unconstructible(core::convert::Infallible, core::marker::PhantomData);
/// ```
#[derive(Debug)]
pub enum Fact<T> {
    #[doc(hidden)]
    Unconstructible(core::convert::Infallible, core::marker::PhantomData<T>),
}

/// What the governor knows about a write-only register: either a finite
/// [`Belief`] or nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Belief<T> {
    Known(T),
    Unknown,
}

impl<T> Belief<T> {
    #[must_use]
    pub const fn is_known(&self) -> bool {
        matches!(self, Belief::Known(_))
    }

    #[must_use]
    pub fn known(self) -> Option<T> {
        match self {
            Belief::Known(v) => Some(v),
            Belief::Unknown => None,
        }
    }
}

/// A register that can only be written. The type system offers no `read`.
#[derive(Debug)]
pub struct WriteOnly<T> {
    _marker: core::marker::PhantomData<T>,
}

impl<T> WriteOnly<T> {
    /// Constructing one is only meaningful in tests/fakes.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            _marker: core::marker::PhantomData,
        }
    }

    /// Consume a write. There is intentionally no read counterpart.
    pub fn write(self, _value: T) {}
}

impl<T> Default for WriteOnly<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_is_not_truth() {
        assert_eq!(Observed::Quiet.curve(), Some(Curve::Quiet));
        assert_eq!(Observed::Cool.curve(), Some(Curve::Cool));
        assert_eq!(Observed::Manual(60.try_into().unwrap()).curve(), None);
        assert_eq!(Observed::Unknown.curve(), None);
    }

    #[test]
    fn write_only_register_has_no_read() {
        // `WriteOnly` can only be written; the type offers no `read`. (The
        // stronger claim — that `Fact` is uninhabited — is a compile-fail
        // doctest on `Fact` itself.)
        let register: WriteOnly<Curve> = WriteOnly::new();
        register.write(Curve::Cool);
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
    fn belief_tracks_unknown() {
        let known: Belief<Curve> = Belief::Known(Curve::Cool);
        assert!(known.is_known());
        assert_eq!(known.known(), Some(Curve::Cool));
        let unknown: Belief<Curve> = Belief::Unknown;
        assert!(!unknown.is_known());
        assert_eq!(unknown.known(), None);
    }

    #[test]
    fn write_cause_display_matches_serde() {
        // `Display` and the serde `snake_case` rename are two separate mappings;
        // this locks them together so they cannot drift. It also exercises every
        // variant (including ProfileChange/Startup, which M1–M3 does not emit).
        for cause in [
            WriteCause::Bootstrap,
            WriteCause::Reconcile,
            WriteCause::Reassert,
            WriteCause::Resume,
            WriteCause::ProfileChange,
            WriteCause::Startup,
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

    #[test]
    fn event_serde_roundtrips() {
        // The M4 event contract must at least round-trip.
        let events = [
            Event::Wrote {
                curve: Curve::Cool,
                at: BootTime(1),
                cause: WriteCause::Reconcile,
            },
            Event::ProfileChanged {
                spp: Spp::Balanced,
                applied_curve: Some(Curve::Quiet),
                at: BootTime(2),
            },
            Event::EcInitialized,
            Event::ManualOverride {
                speed: 60.try_into().unwrap(),
            },
            Event::ManualReleased,
        ];
        for event in events {
            let text = serde_json::to_string(&event).unwrap();
            let back: Event = serde_json::from_str(&text).unwrap();
            assert_eq!(back, event, "roundtrip for {text}");
        }
    }
}
