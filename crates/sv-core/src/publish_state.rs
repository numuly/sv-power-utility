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
    /// The fan source last published, so the file is rewritten only when it changes.
    last_fan_source: Option<FanSource>,
    /// When it was last published (the file carries a freshness stamp).
    last_fan_source_at: Option<BootTime>,
    /// The last heartbeat write error, so a broken beacon is named once.
    last_heartbeat_error: Option<String>,
}

impl PublishState {
    #[must_use]
    pub fn last_fan_source(&self) -> Option<FanSource> {
        self.last_fan_source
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
        now: BootTime,
        host: &H,
        journal: &mut J,
        dry_run: bool,
    ) {
        if dry_run {
            return;
        }
        let changed = self.last_fan_source != Some(source);
        let due = self
            .last_fan_source_at
            .is_none_or(|at| now.saturating_since(at) >= crate::FAN_SOURCE_REFRESH_S);
        if !changed && !due {
            return;
        }
        self.last_fan_source = Some(source);
        self.last_fan_source_at = Some(now);
        if let Err(err) = host.write_fan_source(source.as_str(), now.0) {
            journal.warn(&format!("cannot publish fan source: {err}"));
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
