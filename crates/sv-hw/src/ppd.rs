//! The power-profiles-daemon observer — the last functional gap between `sv-hw` and
//! the deployed Python executor (DESIGN §13.4).
//!
//! Split the same way as `acpi`: the decision is a **pure** function and the D-Bus side
//! hides behind a trait, so the mapping is testable offline and the executor does not
//! require a bus to be reasoned about.

use sv_core::Spp;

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
/// The curve is NOT carried: `Intent` names only the mode/profile. The curve is re-derived from
/// the governor's own desire when a mode change re-writes `0x79` (sv-spec §10 constraint 3), so a
/// field here would only ever hold a hardcoded default rather than the governor's real curve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Intent {
    pub profile: Profile,
}

/// The pure decision: which system profile implies which intent.
///
/// PPD does not choose the curve; it only names the profile.
#[must_use]
pub fn intent_for(profile: Profile) -> Intent {
    Intent { profile }
}

/// Where the active profile comes from. A trait so the observer is testable without a bus.
pub trait ProfileSource: Send {
    /// # Errors
    /// Returns a human-readable reason when the profile cannot be read.
    fn active_profile(&self) -> Result<Profile, String>;
}

/// What one `next_change` call saw (TASKS S7).
///
/// The old `Option<Profile>` collapsed "no signal yet" and "the stream is gone" into the same
/// `None`, so after PPD restarted the subscription loop spun on `Err(Disconnected)` -- a full
/// core, forever, with no error visible anywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Watch {
    /// A new profile was signalled.
    Changed(Profile),
    /// Nothing arrived before the timeout; the caller should keep waiting.
    Timeout,
    /// The signal stream ended (PPD exited or the bus went away): stop waiting on it.
    Closed,
}

/// A source that can **wait** for a change instead of being polled.
///
/// The Python backend subscribes to `PropertiesChanged`; polling was this executor's
/// documented difference from it (debt **D5**, `ROADMAP §12.3`). The value is not latency
/// -- a profile switch is a user action, not a hot path -- it is that "we follow the
/// daemon" is the same *mechanism* on both sides, so a switch cannot be missed for up to
/// an interval and the two implementations cannot drift apart in behaviour.
pub trait ProfileWatcher: Send {
    /// Block until the profile changes, or `timeout` elapses.
    ///
    /// A timeout rather than an indefinite block, so the observer can still notice `stop`
    /// and exit; the caller loops. A closed stream is reported distinctly, so the caller can
    /// stop instead of spinning (TASKS S7).
    fn next_change(&mut self, timeout: std::time::Duration) -> Watch;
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

/// The real subscription: a `PropertiesChanged` stream on the system bus.
///
/// A blocking `SignalStream::next()` cannot be handed a timeout, so this runs a
/// **feeder thread** that owns the stream and forwards each parsed profile over a
/// channel; [`next_change`](ProfileWatcher::next_change) then waits on that channel with
/// a real `recv_timeout`. The timeout has to be the channel's -- otherwise the "wait at
/// most `timeout`" contract of [`ProfileWatcher`] is a lie (the stream iterator's
/// `next()` blocks indefinitely, which is exactly the defect this replaced).
#[cfg(feature = "ppd")]
#[derive(Debug)]
pub struct ZbusProfileWatcher {
    rx: std::sync::mpsc::Receiver<Profile>,
}

#[cfg(feature = "ppd")]
impl ZbusProfileWatcher {
    /// # Errors
    /// Fails when the system bus is unreachable or the signal cannot be subscribed.
    pub fn connect() -> Result<Self, String> {
        let conn = zbus::blocking::Connection::system().map_err(|e| format!("system bus: {e}"))?;
        let proxy = zbus::blocking::Proxy::new(&conn, PPD_BUS_NAME, PPD_PATH, PPD_INTERFACE)
            .map_err(|e| format!("proxy for {PPD_BUS_NAME}: {e}"))?;
        let signals = proxy
            .receive_signal("PropertiesChanged")
            .map_err(|e| format!("subscribe PropertiesChanged: {e}"))?;
        let (tx, rx) = std::sync::mpsc::channel();
        // A detached feeder: it ends when the signal stream ends or the receiver is gone.
        std::thread::spawn(move || {
            for message in signals {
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
                    if tx.send(profile).is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Self { rx })
    }
}

#[cfg(feature = "ppd")]
impl ProfileWatcher for ZbusProfileWatcher {
    fn next_change(&mut self, timeout: std::time::Duration) -> Watch {
        // A genuine timeout: this returns within `timeout` even when no signal ever
        // arrives, which is what lets the observer's periodic re-read run. `Disconnected`
        // is NOT a timeout: the feeder thread ends when PPD's stream ends, and spinning on
        // a disconnected channel would burn a core (TASKS S7).
        match self.rx.recv_timeout(timeout) {
            Ok(profile) => Watch::Changed(profile),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Watch::Timeout,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Watch::Closed,
        }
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
    /// True while either lock carries a poison marker (a panic happened while it was held).
    ///
    /// `Mutex::is_poisoned` never clears, which is the right answer here: a state we know was
    /// torn by a panic is not something to start trusting again by itself.
    #[must_use]
    pub fn poisoned(&self) -> bool {
        self.intent.is_poisoned() || self.error.is_poisoned()
    }

    /// Take the guard, recovering the plain data on poison instead of dropping the write
    /// (TASKS S16: `if let Ok` made a poisoned observer look like "no PPD support").
    fn recover<'a, T>(lock: &'a std::sync::Mutex<T>) -> std::sync::MutexGuard<'a, T> {
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn set_intent(&self, intent: Intent) {
        *Self::recover(&self.intent) = Some(intent);
        *Self::recover(&self.error) = None;
    }

    pub fn set_error(&self, message: &str) {
        *Self::recover(&self.error) = Some(message.to_owned());
        // A failed observation must not leave the last good profile standing: the status
        // would then report a stale profile even as it reports the error (HISTORY §31.1:
        // `ppd` said power-saver while the system was balanced). Keeping the invariant
        // "`intent()` is `Some` only while the latest observation succeeded" is what makes
        // the reported value truth-or-unknown instead of a stale claim.
        *Self::recover(&self.intent) = None;
    }

    #[must_use]
    pub fn intent(&self) -> Option<Intent> {
        if self.poisoned() {
            return None;
        }
        *Self::recover(&self.intent)
    }

    #[must_use]
    pub fn error(&self) -> Option<String> {
        if self.poisoned() {
            return Some("PPD state lock poisoned".to_owned());
        }
        Self::recover(&self.error).clone()
    }
}

/// Follow `source` until `stop`, recording what it reads.
///
/// **Truth is the re-read, not the signal.** The property is re-read on a fixed `period`
/// cadence no matter what the subscription does; the subscription only lowers latency.
/// Two independent rules keep the reported profile honest:
///
/// * the re-read loop is the authority, so a `PropertiesChanged` that lands in the gap
///   between two short-lived signal streams (which is never signalled) is corrected within
///   one period -- the "claim≠truth" half T2 did not cover (HISTORY §31.1);
/// * the subscription runs on its **own** thread, so a watcher that blocks -- or a timeout it
///   does not honour -- can never stall the re-read (the defect this replaced: `next_change`
///   was called from the read loop, and the zbus stream's `next()` blocked forever, so the
///   profile in force on a battery switch was never re-read and `status` lied indefinitely).
///
/// A failed read clears the last good profile and records the reason ([`PpdView`]), so the
/// status stays truth-or-unknown instead of reporting a stale claim.
#[must_use]
pub fn observe(
    view: PpdView,
    source: Box<dyn ProfileSource>,
    watcher: Box<dyn ProfileWatcher>,
    period: std::time::Duration,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // The subscription: LOW LATENCY only, on its OWN thread so a blocking watcher (or a
        // signal gap) cannot stall the re-read below. It ends when `stop` is set or when the
        // thread's watcher would block forever and the process exits.
        {
            let view = view.clone();
            let stop = std::sync::Arc::clone(&stop);
            let mut watcher = watcher;
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    match watcher.next_change(period) {
                        Watch::Changed(profile) => {
                            let intent = intent_for(profile);
                            if view.intent() != Some(intent) {
                                view.set_intent(intent);
                            }
                        }
                        // A watcher that honours its contract returns within `period`; one
                        // that returns early just spins here, harmlessly isolated from the
                        // re-read.
                        Watch::Timeout => {}
                        // TASKS S7: the stream is gone. Say so (the status must not read as
                        // "no PPD support") and stop: the re-read thread below is the truth
                        // and a later success clears the error.
                        Watch::Closed => {
                            view.set_error("PPD subscription closed");
                            break;
                        }
                    }
                }
            });
        }
        // The truth: re-read unconditionally every `period`, waking early when `stop` is set.
        loop {
            match source.active_profile() {
                Ok(profile) => {
                    let intent = intent_for(profile);
                    if view.intent() != Some(intent) {
                        view.set_intent(intent);
                    }
                }
                Err(err) => view.set_error(&err),
            }
            let deadline = std::time::Instant::now() + period;
            while std::time::Instant::now() < deadline {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(period.min(std::time::Duration::from_millis(50)));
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
    fn intent_names_the_profile_not_a_curve() {
        // `Intent` carries only the mode/profile; a mode change re-derives `0x79` from the
        // governor's own desire, so a curve field here would only ever hold a hardcoded default
        // (sv-spec §20 constraint 3).
        for profile in [Profile::PowerSaver, Profile::Balanced, Profile::Performance] {
            let intent = intent_for(profile);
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
        view.set_intent(intent_for(Profile::PowerSaver));
        assert_eq!(view.intent().map(|i| i.profile), Some(Profile::PowerSaver));

        view.set_error("system bus: not available");
        assert_eq!(
            view.intent(),
            None,
            "a stale profile must not survive the error"
        );
        assert!(view.error().is_some());
    }

    /// TASKS S16: a poisoned lock used to be dropped on the floor (`if let Ok`), so the status
    /// quietly said "PPD not supported" while the observer was merely broken.
    #[test]
    fn a_poisoned_view_reports_the_poison_instead_of_looking_absent() {
        let view = PpdView::default();
        view.set_intent(intent_for(Profile::Performance));
        let shared = view.clone();
        let _ = std::thread::spawn(move || {
            let _guard = shared.intent.lock().expect("fresh lock");
            panic!("poison the intent lock");
        })
        .join();
        assert_eq!(
            view.intent(),
            None,
            "a poisoned profile is unknown, not a guess"
        );
        assert_eq!(view.error().as_deref(), Some("PPD state lock poisoned"));
        // Recovery does not panic, and the poison stays visible.
        view.set_intent(intent_for(Profile::Balanced));
        assert_eq!(view.intent(), None);
        assert_eq!(view.error().as_deref(), Some("PPD state lock poisoned"));
    }

    #[test]
    fn the_view_records_intent_and_clears_a_previous_error() {
        let view = PpdView::default();
        assert_eq!(view.intent(), None);
        view.set_error("bus is down");
        assert_eq!(view.error().as_deref(), Some("bus is down"));
        view.set_intent(intent_for(Profile::Performance));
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
            fn next_change(&mut self, _timeout: std::time::Duration) -> Watch {
                self.asked.fetch_add(1, Ordering::SeqCst);
                let next = self.queue.pop_front();
                if let Some(p) = next {
                    *self.cell.lock().unwrap() = Some(p);
                }
                next.map_or(Watch::Timeout, Watch::Changed)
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
            fn next_change(&mut self, _timeout: std::time::Duration) -> Watch {
                Watch::Timeout
            }
        }

        let view = PpdView::default();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = observe(
            view.clone(),
            Box::new(FlipSource(Arc::new(AtomicUsize::new(0)))),
            Box::new(NoSignal),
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

    /// The `timeout` contract of [`ProfileWatcher`] must be load-bearing: a watcher that
    /// blocks (ignoring its timeout) must NOT stall the periodic re-read. This is the
    /// defect that made `ppd` lie on battery -- `next_change` blocked forever inside the
    /// read loop, so a change landing in the signal gap was never re-read.
    ///
    /// Fails on the pre-fix code: there the read loop *was* `next_change`, so the seed
    /// (Balanced) would be the last value it could ever record.
    #[test]
    fn a_blocking_watcher_does_not_stall_the_periodic_re_read() {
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

        /// Ignores its timeout entirely and blocks until released -- the historical bug.
        struct BlockingWatcher(Arc<AtomicBool>);
        impl ProfileWatcher for BlockingWatcher {
            fn next_change(&mut self, _timeout: std::time::Duration) -> Watch {
                while !self.0.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Watch::Timeout
            }
        }

        let view = PpdView::default();
        let stop = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let handle = observe(
            view.clone(),
            Box::new(FlipSource(Arc::new(AtomicUsize::new(0)))),
            Box::new(BlockingWatcher(Arc::clone(&release))),
            std::time::Duration::from_millis(10),
            Arc::clone(&stop),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut converged = false;
        while std::time::Instant::now() < deadline {
            if view.intent().map(|i| i.profile) == Some(Profile::PowerSaver) {
                converged = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Unblock the stuck watcher and stop the observer before judging.
        release.store(true, Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        handle.join().expect("observer thread");
        assert!(
            converged,
            "a watcher that blocks must not stall the periodic re-read of the property"
        );
    }

    /// TASKS S7: a closed stream must stop the subscription thread and be visible in the view,
    /// not spin on `Err(Disconnected)` for the life of the process.
    #[test]
    fn a_closed_stream_stops_the_subscription_and_records_it() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        struct ClosedWatcher(Arc<AtomicUsize>);
        impl ProfileWatcher for ClosedWatcher {
            fn next_change(&mut self, _timeout: std::time::Duration) -> Watch {
                self.0.fetch_add(1, Ordering::SeqCst);
                Watch::Closed
            }
        }

        let view = PpdView::default();
        let stop = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicUsize::new(0));
        let handle = observe(
            view.clone(),
            Box::new(FixedProfileSource(Some(Profile::Balanced))),
            Box::new(ClosedWatcher(Arc::clone(&asked))),
            std::time::Duration::from_millis(5),
            Arc::clone(&stop),
        );
        // Give the subscription thread time to see `Closed` and exit, then let the re-read
        // thread record one successful read (which clears the error attached to it).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while asked.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {}
        std::thread::sleep(std::time::Duration::from_millis(30));
        let calls = asked.load(Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        handle.join().expect("observer thread");
        assert_eq!(
            calls, 1,
            "a closed stream must be polled once, not in a loop"
        );
        assert_eq!(
            view.error(),
            None,
            "the successful re-read is the truth and clears the subscription error"
        );
    }

    #[test]
    fn a_watcher_that_says_nothing_leaves_the_seed_in_place() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct SilentWatcher;
        impl ProfileWatcher for SilentWatcher {
            fn next_change(&mut self, _timeout: std::time::Duration) -> Watch {
                Watch::Timeout
            }
        }

        let view = PpdView::default();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = observe(
            view.clone(),
            Box::new(FixedProfileSource(Some(Profile::Balanced))),
            Box::new(SilentWatcher),
            std::time::Duration::from_millis(5),
            Arc::clone(&stop),
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
        stop.store(true, Ordering::SeqCst);
        handle.join().expect("observer thread");
        assert_eq!(view.intent().map(|i| i.profile), Some(Profile::Balanced));
    }
}
