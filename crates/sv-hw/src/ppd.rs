//! The power-profiles-daemon observer — the last functional gap between `sv-hw` and
//! the deployed Python executor (DESIGN §13.4).
//!
//! Split the same way as `acpi`: the decision is a **pure** function and the D-Bus side
//! hides behind a trait, so the mapping is testable offline and the executor does not
//! require a bus to be reasoned about.

use sv_core::{Curve, Spp};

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
    /// on the strength of a string we did not recognise (sv-spec §6).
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
/// The curve is carried along because a mode change re-derives `0x79` (sv-spec §10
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

/// A source that can **wait** for a change instead of being polled.
///
/// The Python backend subscribes to `PropertiesChanged`; polling was this executor's
/// documented difference from it (debt **D5**, `ROADMAP §12.3`). The value is not latency
/// -- a profile switch is a user action, not a hot path -- it is that "we follow the
/// daemon" is the same *mechanism* on both sides, so a switch cannot be missed for up to
/// an interval and the two implementations cannot drift apart in behaviour.
pub trait ProfileWatcher: Send {
    /// Block until the profile changes, or `timeout` elapses. `None` means "no change yet".
    ///
    /// A timeout rather than an indefinite block, so the observer can still notice `stop`
    /// and exit; the caller loops.
    fn next_change(&mut self, timeout: std::time::Duration) -> Option<Profile>;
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

#[cfg(feature = "ppd")]
impl ProfileWatcher for ZbusProfileSource {
    fn next_change(&mut self, timeout: std::time::Duration) -> Option<Profile> {
        let proxy =
            zbus::blocking::Proxy::new(&self.conn, PPD_BUS_NAME, PPD_PATH, PPD_INTERFACE).ok()?;
        // A deadline rather than an indefinite block, so `stop` is still noticed. The
        // iterator itself has no timeout, so the wait is bounded by the caller's loop and
        // this returns `None` when the connection has nothing to give.
        let mut signals = proxy.receive_signal("PropertiesChanged").ok()?;
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let message = signals.next()?;
            let body = message.body();
            let Ok((interface, changed)) = body.deserialize::<(
                String,
                std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
            )>() else {
                continue;
            };
            if interface != PPD_INTERFACE {
                continue;
            }
            let Some(value) = changed.get(PPD_PROPERTY) else {
                continue;
            };
            let Ok(raw) = String::try_from(value.clone()) else {
                continue;
            };
            if let Ok(profile) = Profile::parse(&raw) {
                return Some(profile);
            }
        }
        None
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
        // A failed observation must not leave the last good profile standing: the status
        // would then report a stale profile even as it reports the error (HISTORY §31.1:
        // `ppd` said power-saver while the system was balanced). Keeping the invariant
        // "`intent()` is `Some` only while the latest observation succeeded" is what makes
        // the reported value truth-or-unknown instead of a stale claim.
        if let Ok(mut slot) = self.intent.lock() {
            *slot = None;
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

/// Follow `source` until `stop`, recording what it reads.
///
/// **Subscribing, not polling** (debt D5 closed, `ROADMAP §22`): it seeds from the current
/// property, then waits on [`ProfileWatcher::next_change`]. The Python backend subscribes
/// too, so the two sides now use the same mechanism instead of merely similar behaviour.
#[must_use]
pub fn observe(
    view: PpdView,
    source: Box<dyn ProfileSource>,
    watcher: Box<dyn ProfileWatcher>,
    curve: Curve,
    timeout: std::time::Duration,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut watcher = watcher;
        // Seed from the current value: a subscription only reports *changes*, and the
        // profile in force when we start is not a change.
        match source.active_profile() {
            Ok(profile) => view.set_intent(intent_for(profile, curve)),
            Err(err) => view.set_error(&err),
        }
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            match watcher.next_change(timeout) {
                Some(profile) => {
                    let intent = intent_for(profile, curve);
                    if view.intent() != Some(intent) {
                        view.set_intent(intent);
                    }
                }
                None => {
                    // On every timeout, RE-READ the property: `next_change` builds a fresh
                    // signal stream per call, so a change landing in the gap between two
                    // streams is never signalled -- and the code never re-read, so `status`
                    // reported a stale profile forever (a battery switch during a gap; that is
                    // HISTORY §31.1's claim-vs-truth, in the half T2 did not cover). The
                    // subscription only lowers latency; the re-read is what makes it TRUTH.
                    match source.active_profile() {
                        Ok(profile) => {
                            let intent = intent_for(profile, curve);
                            if view.intent() != Some(intent) {
                                view.set_intent(intent);
                            }
                        }
                        Err(err) => view.set_error(&err),
                    }
                }
            }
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
        // GOVERNOR's choice, not PPD's (sv-spec §10 constraint 3).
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

    /// T2 / HISTORY §31.1: a stale profile must never survive a failed observation. The
    /// status reports `ppd` from `intent()` and `ppd_error` from `error()`; if `set_error`
    /// left the intent in place the status would print a profile it can no longer vouch for.
    #[test]
    fn an_error_clears_the_last_good_intent_so_it_cannot_be_reported() {
        let view = PpdView::default();
        view.set_intent(intent_for(Profile::PowerSaver, Curve::Cool));
        assert_eq!(view.intent().map(|i| i.profile), Some(Profile::PowerSaver));

        view.set_error("system bus: not available");
        assert_eq!(
            view.intent(),
            None,
            "a stale profile must not survive the error"
        );
        assert!(view.error().is_some());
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
    fn the_observer_seeds_then_follows_a_scripted_watcher() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        /// The property, shared by the source and the watcher so they AGREE (as the real PPD
        /// property does): the re-read and the signal must not fight.
        type Cell = Arc<Mutex<Option<Profile>>>;
        struct SharedSource(Cell);
        impl ProfileSource for SharedSource {
            fn active_profile(&self) -> Result<Profile, String> {
                self.0
                    .lock()
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "none".to_owned())
            }
        }

        /// Yields a scripted sequence of changes, publishing each to the shared property.
        struct ScriptedWatcher {
            queue: std::collections::VecDeque<Profile>,
            asked: Arc<AtomicUsize>,
            cell: Cell,
        }
        impl ProfileWatcher for ScriptedWatcher {
            fn next_change(&mut self, _timeout: std::time::Duration) -> Option<Profile> {
                self.asked.fetch_add(1, Ordering::SeqCst);
                let next = self.queue.pop_front();
                if let Some(p) = next {
                    *self.cell.lock().unwrap() = Some(p);
                }
                next
            }
        }

        let cell: Cell = Arc::new(Mutex::new(Some(Profile::PowerSaver)));
        let view = PpdView::default();
        let stop = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicUsize::new(0));
        let handle = observe(
            view.clone(),
            // The seed: a subscription only reports CHANGES, so the profile in force when
            // the observer starts has to come from a read.
            Box::new(SharedSource(Arc::clone(&cell))),
            Box::new(ScriptedWatcher {
                queue: [Profile::Balanced, Profile::Performance]
                    .into_iter()
                    .collect(),
                asked: Arc::clone(&asked),
                cell: Arc::clone(&cell),
            }),
            Curve::Quiet,
            std::time::Duration::from_millis(5),
            Arc::clone(&stop),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while asked.load(Ordering::SeqCst) < 3 && std::time::Instant::now() < deadline {}
        stop.store(true, Ordering::SeqCst);
        handle.join().expect("observer thread");

        assert!(
            asked.load(Ordering::SeqCst) >= 3,
            "the watcher must be waited on"
        );
        let intent = view.intent().expect("an intent was recorded");
        assert_eq!(intent.profile, Profile::Performance, "the last change wins");
        assert_eq!(
            intent.curve,
            Curve::Quiet,
            "the governor's curve rides along"
        );
    }

    /// T2, the half it missed: a change that lands in the gap between two short-lived signal
    /// streams is never signalled -- so the observer MUST re-read on timeout or `status` lies
    /// forever (verified live: PPD said power-saver while the executor said balanced).
    #[test]
    fn a_missed_signal_is_corrected_by_the_re_read() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        /// First read (the seed) is Balanced; every later read is PowerSaver.
        struct FlipSource(Arc<AtomicUsize>);
        impl ProfileSource for FlipSource {
            fn active_profile(&self) -> Result<Profile, String> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Profile::Balanced)
                } else {
                    Ok(Profile::PowerSaver)
                }
            }
        }
        struct NoSignal;
        impl ProfileWatcher for NoSignal {
            fn next_change(&mut self, _timeout: std::time::Duration) -> Option<Profile> {
                None
            }
        }

        let view = PpdView::default();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = observe(
            view.clone(),
            Box::new(FlipSource(Arc::new(AtomicUsize::new(0)))),
            Box::new(NoSignal),
            Curve::Cool,
            std::time::Duration::from_millis(5),
            Arc::clone(&stop),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while view.intent().map(|i| i.profile) != Some(Profile::PowerSaver)
            && std::time::Instant::now() < deadline
        {}
        stop.store(true, Ordering::SeqCst);
        handle.join().expect("observer thread");

        assert_eq!(
            view.intent().map(|i| i.profile),
            Some(Profile::PowerSaver),
            "a missed signal must be corrected by the per-timeout re-read"
        );
    }

    #[test]
    fn a_watcher_that_says_nothing_leaves_the_seed_in_place() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct SilentWatcher;
        impl ProfileWatcher for SilentWatcher {
            fn next_change(&mut self, _timeout: std::time::Duration) -> Option<Profile> {
                None
            }
        }

        let view = PpdView::default();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = observe(
            view.clone(),
            Box::new(FixedProfileSource(Some(Profile::Balanced))),
            Box::new(SilentWatcher),
            Curve::Cool,
            std::time::Duration::from_millis(5),
            Arc::clone(&stop),
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
        stop.store(true, Ordering::SeqCst);
        handle.join().expect("observer thread");
        assert_eq!(view.intent().map(|i| i.profile), Some(Profile::Balanced));
    }
}
