//! The outward-facing state (round 30 S4): the published fan source and the heartbeat.
//!
//! Both are best-effort observation channels, never control inputs. Keeping them together makes
//! "what the outside world can see" one place, and keeps the dry-run rule (publish nothing) from
//! being re-implemented per call site.

use crate::port::{Host, Journal};
use crate::{BootTime, FanSource};

/// The last published values and the heartbeat error dedup.
#[derive(Clone, Debug, Default)]
pub struct PublishState {
    /// The `(source, duty)` last published, so the file is rewritten only when either changes.
    last_fan_source: Option<(FanSource, u8)>,
    /// When it was last published (the file carries a freshness stamp).
    last_fan_source_at: Option<BootTime>,
    /// TASKS r164 S4: the last published `(gate, target_c, duty)` and its refresh clock, so
    /// `sv status` can show the decision without a record rewritten every 5 s.
    last_fan_gate: Option<(&'static str, i32, u8)>,
    last_fan_gate_at: Option<BootTime>,
    /// TASKS r237 S1: last published die vote coverage `(eligible, skipped, judged)`.
    last_die_vote: Option<(u64, u64, u64)>,
    last_die_vote_at: Option<BootTime>,
    /// The last heartbeat write error, so a broken beacon is named once.
    last_heartbeat_error: Option<String>,
    /// The last published auto tier `(tier, reason)`, so the file is rewritten on change or
    /// every 60 s (round 33 S3).
    last_auto_tier: Option<(crate::Spp, String)>,
    /// TASKS r156 S3: the last published core shape, so `auto_cores` updates immediately
    /// (the average `busy` can still wait for the 60 s refresh).
    last_auto_cores: Option<(u8, u8)>,
    /// TASKS r160 S4: the last published display values and their own (10 s) refresh clock.
    last_auto_busy: Option<u8>,
    last_auto_load: Option<f64>,
    last_auto_display_at: Option<BootTime>,
    last_auto_at: Option<BootTime>,
    /// TASKS r109 T151: the last published turbo guard `allow` (for the flip file) and when.
    last_guard: Option<bool>,
    last_guard_at: Option<BootTime>,
}

impl PublishState {
    /// Publish the turbo guard (TASKS r109 T151): the main file every 5 s, the flip file only
    /// when `allow` changes. A dry run publishes nothing.
    pub fn publish_guard<H: Host, J: Journal>(
        &mut self,
        outcome: &crate::TurboGuardOutcome,
        now: BootTime,
        host: &H,
        journal: &mut J,
        dry_run: bool,
    ) {
        if dry_run {
            return;
        }
        // TASKS r110 T155: a CHANGE is published immediately; only an unchanged refresh
        // waits for the 5 s cadence. A hot/battery flip must not wait for the next due.
        let changed = self.last_guard != Some(outcome.allow);
        let due = self
            .last_guard_at
            .is_none_or(|at| now.saturating_since(at) >= crate::TURBO_GUARD_REFRESH_S);
        if !changed && !due {
            return;
        }
        let flip = changed;
        match host.write_turbo_guard(
            outcome.allow,
            &outcome.reason,
            outcome.skin,
            outcome.vr,
            outcome.die,
            now.0,
            flip,
        ) {
            Ok(()) => {
                self.last_guard = Some(outcome.allow);
                self.last_guard_at = Some(now);
            }
            Err(err) => {
                journal.warn(&format!("cannot publish the turbo guard: {err}"));
            }
        }
    }

    /// Publish the auto controller's tier for `sv-epp`/the CLI (round 33 S3).
    ///
    /// A dry run publishes nothing (a shadow run must not rewrite the policy evidence). The
    /// file is refreshed every 60 s even when unchanged, so a reader can reject a stale record.
    pub fn publish_auto<H: Host, J: Journal>(
        &mut self,
        outcome: &crate::policy_state::AutoOutcome,
        now: BootTime,
        host: &H,
        journal: &mut J,
        dry_run: bool,
    ) {
        let (tier, load, reason) = (outcome.tier, outcome.load, outcome.reason.as_str());
        if dry_run {
            return;
        }
        let cores = match (outcome.busy_cores, outcome.ncpu) {
            (Some(busy), Some(total)) => Some((busy, total)),
            _ => None,
        };
        // TASKS r160 S4: load/busy are display values; refresh them when they move, but at
        // most once per 10 s (a 5 s write every tick would be noise). Tier/reason and the
        // core shape still bypass the debounce.
        let display_changed = self.last_auto_busy != outcome.busy
            || match (self.last_auto_load, outcome.load) {
                (Some(a), Some(b)) => (a - b).abs() >= 0.5,
                (None, None) => false,
                _ => true,
            };
        let display_due = self
            .last_auto_display_at
            .is_none_or(|at| now.saturating_since(at) >= 10);
        let changed = self.last_auto_tier.as_ref() != Some(&(tier, reason.to_owned()))
            || (cores.is_some() && self.last_auto_cores != cores)
            || (display_changed && display_due);
        let due = self
            .last_auto_at
            .is_none_or(|at| now.saturating_since(at) >= 60);
        if !changed && !due {
            return;
        }
        // TASKS r114 T172: only a LANDED write counts as published. Updating `last_*`
        // first suppressed the retry for 60 s while the reader kept an old record as fresh.
        match host.write_auto_tier(
            tier.name(),
            outcome.busy,
            outcome.busy_cores,
            outcome.ncpu,
            load,
            reason,
            now.0,
            outcome.since.map(|t| t.0),
            outcome.entry_since.map(|t| t.0),
            outcome.exit_since.map(|t| t.0),
        ) {
            Ok(()) => {
                self.last_auto_tier = Some((tier, reason.to_owned()));
                self.last_auto_cores = cores;
                self.last_auto_busy = outcome.busy;
                self.last_auto_load = outcome.load;
                self.last_auto_display_at = Some(now);
                self.last_auto_at = Some(now);
            }
            Err(err) => journal.warn(&format!("cannot publish the auto tier: {err}")),
        }
    }

    /// TASKS r237 S1: publish the die-envelope vote coverage counters.
    ///
    /// Same dedup/refresh rules as the fan source: write on change, and refresh an unchanged
    /// record before a reader would call it stale. The counters are monotonic, so "changed"
    /// is exactly "eligible/skipped/judged moved".
    #[allow(clippy::too_many_arguments)]
    pub fn publish_die_vote<H: Host, J: Journal>(
        &mut self,
        eligible: u64,
        skipped: u64,
        judged: u64,
        now: BootTime,
        host: &H,
        journal: &mut J,
        dry_run: bool,
    ) {
        if dry_run {
            return;
        }
        let changed = self.last_die_vote != Some((eligible, skipped, judged));
        let due = self
            .last_die_vote_at
            .is_none_or(|at| now.saturating_since(at) >= crate::FAN_SOURCE_REFRESH_S);
        if !changed && !due {
            return;
        }
        match host.write_die_vote(eligible, skipped, judged, now.0) {
            Ok(()) => {
                self.last_die_vote = Some((eligible, skipped, judged));
                self.last_die_vote_at = Some(now);
            }
            Err(err) => journal.warn(&format!("cannot publish the die vote coverage: {err}")),
        }
    }

    /// Publish the fan source for `sv status` / the soak sampler (2026-11-07 R2).
    ///
    /// A dry run must not touch this file: it is the soak sampler's evidence, so a shadow run
    /// writing `released` would be indistinguishable from a live hand-back. A reader treats a
    /// source older than `FAN_SOURCE_MAX_AGE_S` as `unknown`, so an unchanged value still needs
    /// its stamp refreshed.
    pub fn publish<H: Host, J: Journal>(
        &mut self,
        source: FanSource,
        duty: u8,
        now: BootTime,
        host: &H,
        journal: &mut J,
        dry_run: bool,
    ) {
        if dry_run {
            return;
        }
        // TASKS r141 S3: the DUTY is part of the record. A reader compares it with the
        // executor's claim, so a rewrite is due when either half changes.
        let changed = self.last_fan_source != Some((source, duty));
        let due = self
            .last_fan_source_at
            .is_none_or(|at| now.saturating_since(at) >= crate::FAN_SOURCE_REFRESH_S);
        if !changed && !due {
            return;
        }
        // TASKS r114 T172: the timestamp is the RETRY clock; move it only after the write
        // landed, or a transient failure hides the file being stale for a whole window.
        match host.write_fan_source(source.as_str(), duty, now.0) {
            Ok(()) => {
                self.last_fan_source = Some((source, duty));
                self.last_fan_source_at = Some(now);
            }
            Err(err) => journal.warn(&format!("cannot publish fan source: {err}")),
        }
    }

    /// TASKS r164 S4: publish the idle/load gate, the target it implies and the duty.
    ///
    /// Same rules as the fan source: no dry-run writes, dedup on change, and an unchanged
    /// record is refreshed before it can look stale. A reader that cannot tell which target
    /// the governor was aiming at had to infer the decision from the duty timeline.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_gate<H: Host, J: Journal>(
        &mut self,
        gate: &'static str,
        target_c: i32,
        duty: u8,
        now: BootTime,
        host: &H,
        journal: &mut J,
        dry_run: bool,
    ) {
        if dry_run {
            return;
        }
        let changed = self.last_fan_gate != Some((gate, target_c, duty));
        let due = self
            .last_fan_gate_at
            .is_none_or(|at| now.saturating_since(at) >= crate::FAN_SOURCE_REFRESH_S);
        if !changed && !due {
            return;
        }
        match host.write_fan_gate(gate, target_c, duty, now.0) {
            Ok(()) => {
                self.last_fan_gate = Some((gate, target_c, duty));
                self.last_fan_gate_at = Some(now);
            }
            Err(err) => journal.warn(&format!("cannot publish the fan gate: {err}")),
        }
    }

    /// Touch the heartbeat file, if configured. Best-effort: an unwritable path must not stop
    /// the control loop. A dry run must not forge liveness. The FIRST failure of a run is
    /// named; a persisting broken path stays quiet, and a recovery clears the record.
    pub fn heartbeat<H: Host, J: Journal>(
        &mut self,
        now: BootTime,
        host: &H,
        journal: &mut J,
        dry_run: bool,
    ) {
        if dry_run {
            return;
        }
        match host.heartbeat(now.0) {
            Ok(()) => self.last_heartbeat_error = None,
            Err(err) => {
                if self.last_heartbeat_error.as_deref() != Some(err.as_str()) {
                    journal.warn(&format!("heartbeat write failed: {err}"));
                    self.last_heartbeat_error = Some(err);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BootTime, ManualFan, PolicyRead};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    type GuardWrites = Arc<Mutex<Vec<(bool, String, u64, bool)>>>;
    type GateWrites = Arc<Mutex<Vec<(String, i32, u8, u64)>>>;

    #[derive(Default)]
    struct RecordingHost {
        guard: GuardWrites,
        /// TASKS r114 T172: make the NEXT publish write fail, then accept.
        fail_next: Arc<AtomicBool>,
        fan_writes: Arc<Mutex<Vec<(String, u8, u64)>>>,
        gate_writes: GateWrites,
        auto_writes: Arc<Mutex<Vec<String>>>,
    }

    impl Host for RecordingHost {
        fn read_mode(&self) -> PolicyRead {
            PolicyRead::Missing
        }
        fn read_intent(&self) -> PolicyRead {
            PolicyRead::Missing
        }
        fn manual_fan(&self, _now: u64) -> ManualFan {
            ManualFan::Inactive
        }
        fn clear_manual_fan(&self) -> Result<bool, String> {
            Ok(false)
        }
        fn write_fan_source(&self, source: &str, duty: u8, boot_time: u64) -> Result<(), String> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err("disk full (test)".to_owned());
            }
            self.fan_writes
                .lock()
                .unwrap()
                .push((source.to_owned(), duty, boot_time));
            Ok(())
        }
        fn write_fan_gate(
            &self,
            gate: &str,
            target_c: i32,
            duty: u8,
            boot_time: u64,
        ) -> Result<(), String> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err("disk full (test)".to_owned());
            }
            self.gate_writes
                .lock()
                .unwrap()
                .push((gate.to_owned(), target_c, duty, boot_time));
            Ok(())
        }
        fn write_auto_tier(
            &self,
            tier: &str,
            _busy: Option<u8>,
            _busy_cores: Option<u8>,
            _ncpu: Option<u8>,
            _load: Option<f64>,
            _reason: &str,
            boot_time: u64,
            _since: Option<u64>,
            _entry_since: Option<u64>,
            _exit_since: Option<u64>,
        ) -> Result<(), String> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err("disk full (test)".to_owned());
            }
            self.auto_writes
                .lock()
                .unwrap()
                .push(format!("{tier}@{boot_time}"));
            Ok(())
        }
        fn heartbeat(&self, _boot_time: u64) -> Result<(), String> {
            Ok(())
        }
        fn on_battery(&self) -> Option<bool> {
            Some(false)
        }
        fn write_turbo_guard(
            &self,
            allow: bool,
            reason: &str,
            _skin: Option<i32>,
            _vr: Option<i32>,
            _die: Option<i32>,
            boot_time: u64,
            flip: bool,
        ) -> Result<(), String> {
            self.guard
                .lock()
                .unwrap()
                .push((allow, reason.to_owned(), boot_time, flip));
            Ok(())
        }
    }

    #[derive(Default)]
    struct QuietJournal;
    impl Journal for QuietJournal {
        fn event(&self, _msg: &str) {}
        fn warn(&self, _msg: &str) {}
        fn fatal(&self, _msg: &str) {}
    }

    fn outcome(allow: bool, reason: &str) -> crate::TurboGuardOutcome {
        crate::TurboGuardOutcome {
            allow,
            reason: reason.to_owned(),
            skin: Some(40),
            vr: Some(45),
            die: Some(60),
            recover_since: None,
        }
    }

    #[test]
    fn the_guard_file_is_refreshed_every_five_seconds_and_the_flip_only_on_change() {
        let host = RecordingHost::default();
        let mut publish = PublishState::default();
        let mut journal = QuietJournal;
        publish.publish_guard(
            &outcome(true, "ok"),
            BootTime(100),
            &host,
            &mut journal,
            false,
        );
        publish.publish_guard(
            &outcome(true, "ok"),
            BootTime(104),
            &host,
            &mut journal,
            false,
        );
        publish.publish_guard(
            &outcome(true, "ok"),
            BootTime(105),
            &host,
            &mut journal,
            false,
        );
        // A flip before the next due is published immediately (TASKS r110 T155).
        publish.publish_guard(
            &outcome(false, "battery"),
            BootTime(101),
            &host,
            &mut journal,
            false,
        );
        publish.publish_guard(
            &outcome(false, "battery"),
            BootTime(104),
            &host,
            &mut journal,
            false,
        );
        publish.publish_guard(
            &outcome(false, "battery"),
            BootTime(106),
            &host,
            &mut journal,
            false,
        );
        publish.publish_guard(
            &outcome(true, "ok"),
            BootTime(107),
            &host,
            &mut journal,
            false,
        );
        let writes = host.guard.lock().unwrap().clone();
        assert_eq!(writes.len(), 5, "{writes:?}");
        assert_eq!(writes[0], (true, "ok".to_owned(), 100, true));
        assert_eq!(writes[1], (true, "ok".to_owned(), 105, false));
        assert_eq!(writes[2], (false, "battery".to_owned(), 101, true));
        assert_eq!(writes[3], (false, "battery".to_owned(), 106, false));
        assert_eq!(writes[4], (true, "ok".to_owned(), 107, true));
    }

    #[test]
    fn a_dry_run_publishes_nothing() {
        let host = RecordingHost::default();
        let mut publish = PublishState::default();
        let mut journal = QuietJournal;
        publish.publish_guard(
            &outcome(true, "ok"),
            BootTime(100),
            &host,
            &mut journal,
            true,
        );
        assert!(host.guard.lock().unwrap().is_empty());
    }

    /// TASKS r114 T172: a failed publish must not move the retry clock. The very next call
    /// retries (no 60 s / refresh window of silence), and only a landed write is "published".
    /// TASKS r141 S3: the DUTY is part of the record, and a duty change alone is a rewrite
    /// (the presenter compares it with the executor's claim).
    #[test]
    fn a_duty_change_alone_republishes_the_source() {
        let host = RecordingHost::default();
        let mut publish = PublishState::default();
        let mut journal = QuietJournal;
        publish.publish(
            crate::FanSource::Continuous,
            30,
            BootTime(100),
            &host,
            &mut journal,
            false,
        );
        publish.publish(
            crate::FanSource::Continuous,
            30,
            BootTime(101),
            &host,
            &mut journal,
            false,
        );
        assert_eq!(
            host.fan_writes.lock().unwrap().len(),
            1,
            "an unchanged (source, duty) is deduped"
        );
        publish.publish(
            crate::FanSource::Continuous,
            31,
            BootTime(102),
            &host,
            &mut journal,
            false,
        );
        assert_eq!(
            host.fan_writes.lock().unwrap().clone(),
            vec![
                ("continuous".to_owned(), 30, 100),
                ("continuous".to_owned(), 31, 102)
            ]
        );
    }

    /// TASKS r164 S4: the gate record is deduped on (gate, target, duty), refreshed before it
    /// can look stale, never written by a dry run, and retried on the next tick after a failure.
    #[test]
    fn the_gate_record_dedups_refreshes_and_retries() {
        let host = RecordingHost::default();
        let mut publish = PublishState::default();
        let mut journal = QuietJournal;
        publish.publish_gate("idle", 34, 0, BootTime(100), &host, &mut journal, false);
        publish.publish_gate("idle", 34, 0, BootTime(101), &host, &mut journal, false);
        assert_eq!(host.gate_writes.lock().unwrap().len(), 1, "deduped");
        publish.publish_gate("load", 28, 30, BootTime(102), &host, &mut journal, false);
        publish.publish_gate("idle", 34, 0, BootTime(200), &host, &mut journal, false);
        assert_eq!(
            host.gate_writes.lock().unwrap().clone(),
            vec![
                ("idle".to_owned(), 34, 0, 100),
                ("load".to_owned(), 28, 30, 102),
                ("idle".to_owned(), 34, 0, 200),
            ],
            "an edge is published at once; an unchanged record is refreshed before it ages out"
        );

        // Dry run writes nothing.
        publish.publish_gate("idle", 34, 0, BootTime(210), &host, &mut journal, true);
        assert_eq!(host.gate_writes.lock().unwrap().len(), 3);

        // A failed write must be retried on the very next tick (the clock moves only on success).
        host.fail_next.store(true, Ordering::SeqCst);
        publish.publish_gate("load", 28, 30, BootTime(220), &host, &mut journal, false);
        assert_eq!(host.gate_writes.lock().unwrap().len(), 3);
        publish.publish_gate("load", 28, 30, BootTime(221), &host, &mut journal, false);
        assert_eq!(
            host.gate_writes.lock().unwrap().last().cloned(),
            Some(("load".to_owned(), 28, 30, 221))
        );
    }

    /// TASKS r160 S4: load/busy follow within one 10 s display window, without turning the
    /// auto-tier file into a 5 s writer.
    #[test]
    fn load_changes_refresh_at_most_every_ten_seconds() {
        let host = RecordingHost::default();
        let mut publish = PublishState::default();
        let mut journal = QuietJournal;
        let auto = |busy, load| crate::policy_state::AutoOutcome {
            busy: Some(busy),
            busy_cores: Some(8),
            ncpu: Some(8),
            tier: crate::Spp::Balanced,
            changed: false,
            reason: "idle".to_owned(),
            load: Some(load),
            since: None,
            entry_since: None,
            exit_since: None,
        };
        publish.publish_auto(&auto(10, 2.0), BootTime(100), &host, &mut journal, false);
        assert_eq!(host.auto_writes.lock().unwrap().len(), 1);
        publish.publish_auto(&auto(50, 15.0), BootTime(105), &host, &mut journal, false);
        assert_eq!(
            host.auto_writes.lock().unwrap().len(),
            1,
            "within the 10 s window the display waits"
        );
        publish.publish_auto(&auto(50, 15.0), BootTime(110), &host, &mut journal, false);
        assert_eq!(host.auto_writes.lock().unwrap().len(), 2);
        publish.publish_auto(&auto(5, 1.0), BootTime(115), &host, &mut journal, false);
        assert_eq!(host.auto_writes.lock().unwrap().len(), 2);
        publish.publish_auto(&auto(5, 1.0), BootTime(120), &host, &mut journal, false);
        assert_eq!(host.auto_writes.lock().unwrap().len(), 3);
    }

    #[test]
    fn a_failed_publish_is_retried_on_the_next_tick() {
        let host = RecordingHost::default();
        let mut publish = PublishState::default();
        let mut journal = QuietJournal;

        host.fail_next.store(true, Ordering::SeqCst);
        publish.publish(
            crate::FanSource::Released,
            0,
            BootTime(100),
            &host,
            &mut journal,
            false,
        );
        assert!(host.fan_writes.lock().unwrap().is_empty());
        publish.publish(
            crate::FanSource::Released,
            0,
            BootTime(101),
            &host,
            &mut journal,
            false,
        );
        assert_eq!(
            host.fan_writes.lock().unwrap().clone(),
            vec![("released".to_owned(), 0, 101)],
            "the second tick must retry, not wait for the refresh window"
        );
        publish.publish(
            crate::FanSource::Released,
            0,
            BootTime(102),
            &host,
            &mut journal,
            false,
        );
        assert_eq!(host.fan_writes.lock().unwrap().len(), 1);

        let auto = crate::policy_state::AutoOutcome {
            busy: Some(30),
            busy_cores: Some(8),
            ncpu: Some(8),
            tier: crate::Spp::Balanced,
            changed: true,
            reason: "idle".to_owned(),
            load: Some(2.0),
            since: None,
            entry_since: None,
            exit_since: None,
        };
        host.fail_next.store(true, Ordering::SeqCst);
        publish.publish_auto(&auto, BootTime(200), &host, &mut journal, false);
        assert!(host.auto_writes.lock().unwrap().is_empty());
        publish.publish_auto(&auto, BootTime(201), &host, &mut journal, false);
        assert_eq!(
            host.auto_writes.lock().unwrap().clone(),
            vec!["balanced@201".to_owned()]
        );
    }
}
