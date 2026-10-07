//! The power-profiles-daemon observer — the last functional gap between `nagi-hw` and
//! the deployed Python executor (DESIGN §13.4).
//!
//! Split the same way as `acpi`: the decision is a **pure** function and the D-Bus side
//! hides behind a trait, so the mapping is testable offline and the executor does not
//! require a bus to be reasoned about.

use nagi_core::{Curve, Spp};

/// The daemon's coordinates (same ones the Python backend uses).
pub const PPD_BUS_NAME: &str = "org.freedesktop.UPower.PowerProfiles";
pub const PPD_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
pub const PPD_INTERFACE: &str = "org.freedesktop.UPower.PowerProfiles";
pub const PPD_PROPERTY: &str = "ActiveProfile";

/// A system power profile as PPD reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    PowerSaver,
    Balanced,
    Performance,
}

impl Profile {
    /// Parse PPD's `ActiveProfile` string.
    ///
    /// An unknown value is an **error, not a guess**: PPD can grow new profile names,
    /// and silently mapping an unknown one to `eco` would change the machine's behaviour
    /// on the strength of a string we did not recognise (sv1-spec §6).
    ///
    /// # Errors
    /// Returns the offending string when it is not one of the three known profiles.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "power-saver" => Ok(Self::PowerSaver),
            "balanced" => Ok(Self::Balanced),
            "performance" => Ok(Self::Performance),
            other => Err(format!(
                "unknown system profile {other:?} (expected power-saver, balanced or performance)"
            )),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PowerSaver => "power-saver",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }
}

impl From<Profile> for Spp {
    fn from(profile: Profile) -> Self {
        match profile {
            Profile::Performance => Spp::Performance,
            Profile::Balanced => Spp::Balanced,
            Profile::PowerSaver => Spp::PowerSaver,
        }
    }
}

/// What the executor would apply for a given profile.
///
/// The curve is carried along because a mode change re-derives `0x79` (sv1-spec §10
/// constraint 3), so the intent is never "just the mode".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Intent {
    pub profile: Profile,
    pub spp: Spp,
    pub curve: Curve,
}

/// The pure decision: which system profile implies which intent.
///
/// `desired_curve` is what the governor wants pinned; PPD does not choose the curve.
#[must_use]
pub fn intent_for(profile: Profile, desired_curve: Curve) -> Intent {
    Intent {
        profile,
        spp: Spp::from(profile),
        curve: desired_curve,
    }
}

/// Where the active profile comes from. A trait so the observer is testable without a bus.
pub trait ProfileSource: Send {
    /// # Errors
    /// Returns a human-readable reason when the profile cannot be read.
    fn active_profile(&self) -> Result<Profile, String>;
}

/// The real source: the property @ActiveProfile@ on the system bus.
///
/// Behind the @ppd@ feature because it drags in zbus (and zbus wants a runtime).
#[cfg(feature = "ppd")]
#[derive(Debug)]
pub struct ZbusProfileSource {
    conn: zbus::blocking::Connection,
}

#[cfg(feature = "ppd")]
impl ZbusProfileSource {
    /// # Errors
    /// Fails when the system bus is unreachable.
    pub fn connect() -> Result<Self, String> {
        let conn = zbus::blocking::Connection::system().map_err(|e| format!("system bus: {e}"))?;
        Ok(Self { conn })
    }
}

#[cfg(feature = "ppd")]
impl ProfileSource for ZbusProfileSource {
    fn active_profile(&self) -> Result<Profile, String> {
        let proxy = zbus::blocking::Proxy::new(&self.conn, PPD_BUS_NAME, PPD_PATH, PPD_INTERFACE)
            .map_err(|e| format!("proxy for {PPD_BUS_NAME}: {e}"))?;
        let raw: String = proxy
            .get_property(PPD_PROPERTY)
            .map_err(|e| format!("{PPD_PROPERTY}: {e}"))?;
        Profile::parse(&raw)
    }
}

/// What the observer has learned, shared with the socket server.
///
/// Both the intent and the last error are kept: a D-Bus that stopped answering must be
/// visible in @status@, not silently absent (which would read as "no PPD support").
#[derive(Clone, Debug, Default)]
pub struct PpdView {
    intent: std::sync::Arc<std::sync::Mutex<Option<Intent>>>,
    error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl PpdView {
    pub fn set_intent(&self, intent: Intent) {
        if let Ok(mut slot) = self.intent.lock() {
            *slot = Some(intent);
        }
        if let Ok(mut slot) = self.error.lock() {
            *slot = None;
        }
    }

    pub fn set_error(&self, message: &str) {
        if let Ok(mut slot) = self.error.lock() {
            *slot = Some(message.to_owned());
        }
    }

    #[must_use]
    pub fn intent(&self) -> Option<Intent> {
        self.intent.lock().ok().and_then(|slot| *slot)
    }

    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|slot| slot.clone())
    }
}

/// Poll @source@ every @interval@ until @stop@, recording what it reads.
///
/// **Polling rather than subscribing**: a power-profile change is a user action, not a
/// hot path, and this keeps one connection lifecycle instead of two. The Python backend
/// subscribes to @PropertiesChanged@; moving to signals is tracked as debt **D5**
/// (@ROADMAP §12.3@) rather than silently claimed.
#[must_use]
pub fn observe(
    view: PpdView,
    source: Box<dyn ProfileSource>,
    curve: Curve,
    interval: std::time::Duration,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            match source.active_profile() {
                Ok(profile) => {
                    let intent = intent_for(profile, curve);
                    if view.intent() != Some(intent) {
                        view.set_intent(intent);
                    }
                }
                Err(err) => view.set_error(&err),
            }
            std::thread::sleep(interval);
        }
    })
}

/// A recording source for tests (and for a future `--ppd-profile` override).
#[derive(Clone, Debug, Default)]
pub struct FixedProfileSource(pub Option<Profile>);

impl ProfileSource for FixedProfileSource {
    fn active_profile(&self) -> Result<Profile, String> {
        self.0
            .ok_or_else(|| "no profile configured (mock)".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exactly_the_three_documented_profiles() {
        assert_eq!(Profile::parse("power-saver"), Ok(Profile::PowerSaver));
        assert_eq!(Profile::parse("balanced"), Ok(Profile::Balanced));
        assert_eq!(Profile::parse("performance"), Ok(Profile::Performance));
        assert_eq!(Profile::parse("  balanced  "), Ok(Profile::Balanced));
    }

    #[test]
    fn an_unknown_profile_is_an_error_not_a_default() {
        // NB: "power-saver " is NOT here on purpose -- parse() trims, and the trim is
        // covered by `parses_exactly_the_three_documented_profiles`. Case matters.
        for bad in ["", "eco", "PERFORMANCE", "Performance", "turbo"] {
            let err = Profile::parse(bad).unwrap_err();
            assert!(err.contains("unknown system profile"), "{bad:?} -> {err}");
        }
        // ... and it never silently becomes Balanced.
        assert!(Profile::parse("turbo").is_err());
    }

    #[test]
    fn round_trips_through_the_wire_string() {
        for p in [Profile::PowerSaver, Profile::Balanced, Profile::Performance] {
            assert_eq!(Profile::parse(p.as_str()), Ok(p));
        }
    }

    #[test]
    fn intent_carries_the_desired_curve_not_a_profile_default() {
        // A mode change re-derives 0x79, so the curve must ride along; the curve is the
        // GOVERNOR's choice, not PPD's (sv1-spec §10 constraint 3).
        for profile in [Profile::PowerSaver, Profile::Balanced, Profile::Performance] {
            let intent = intent_for(profile, Curve::Quiet);
            assert_eq!(intent.curve, Curve::Quiet, "{profile:?}");
            assert_eq!(intent.spp, Spp::from(profile));
            assert_eq!(intent.profile, profile);
        }
    }

    #[test]
    fn performance_maps_to_performance_and_the_others_to_their_spp() {
        assert_eq!(Spp::from(Profile::Performance), Spp::Performance);
        assert_eq!(Spp::from(Profile::Balanced), Spp::Balanced);
        assert_eq!(Spp::from(Profile::PowerSaver), Spp::PowerSaver);
    }

    #[test]
    fn a_failing_source_reports_why() {
        let src = FixedProfileSource(None);
        assert!(src.active_profile().unwrap_err().contains("mock"));
        assert_eq!(
            FixedProfileSource(Some(Profile::Balanced)).active_profile(),
            Ok(Profile::Balanced)
        );
    }

    #[test]
    fn the_view_records_intent_and_clears_a_previous_error() {
        let view = PpdView::default();
        assert_eq!(view.intent(), None);
        view.set_error("bus is down");
        assert_eq!(view.error().as_deref(), Some("bus is down"));
        view.set_intent(intent_for(Profile::Performance, Curve::Cool));
        assert_eq!(view.intent().map(|i| i.profile), Some(Profile::Performance));
        assert_eq!(view.error(), None, "a successful read clears the error");
    }

    #[test]
    fn the_observer_follows_a_source_that_changes() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        /// Yields a different profile on each read, so the observer must update.
        struct Counting(Arc<AtomicUsize>);
        impl ProfileSource for Counting {
            fn active_profile(&self) -> Result<Profile, String> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                Ok(match n % 3 {
                    0 => Profile::PowerSaver,
                    1 => Profile::Balanced,
                    _ => Profile::Performance,
                })
            }
        }

        let view = PpdView::default();
        let stop = Arc::new(AtomicBool::new(false));
        let counter = Arc::new(AtomicUsize::new(0));
        let handle = observe(
            view.clone(),
            Box::new(Counting(Arc::clone(&counter))),
            Curve::Quiet,
            std::time::Duration::from_millis(5),
            Arc::clone(&stop),
        );
        // Wait for the observer to have read at least twice, then stop it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while counter.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {}
        stop.store(true, Ordering::SeqCst);
        handle.join().expect("observer thread");

        assert!(
            counter.load(Ordering::SeqCst) >= 2,
            "the observer must poll"
        );
        let intent = view.intent().expect("an intent was recorded");
        assert_eq!(
            intent.curve,
            Curve::Quiet,
            "the governor's curve rides along"
        );
    }
}
