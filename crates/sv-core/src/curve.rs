//! The curve/firmware controller (round 30 S5).
//!
//! Owns the desired-curve ledger, the reconcile/bootstrap bookkeeping and the durable-curve pin
//! state. The step order ([`crate::STEPS`], 16) is unchanged: the orchestrator still
//! decides the skin-first `want`
//! (step 9) and calls [`CurveController::set_desired`]; this module owns steps 5 (firmware),
//! 10 (fingerprint/preflight) and 11 (N1 deferral + bootstrap/periodic/external + apply).

use crate::port::{HwClient, Journal};
use crate::{
    BootstrapDisposition, Curve, Governor, Observed, Params, StatusView, Verdict, WriteCause,
    parse_observed, plan_action, status_fingerprint,
};

/// What observing the firmware registers says about this tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FirmwareObservation {
    /// The `(CEFM, EPLE)` pair changed since the last tick: an external writer or a wake moved
    /// the policy layer, so the curve must be reconciled this tick.
    pub drift: bool,
    /// Pin `CEFM=0` now (first known tick, a drift, or a failed pin's cool-heartbeat retry).
    pub pin_now: bool,
}

/// The durable-curve pin state.
#[derive(Clone, Debug, Default)]
pub struct FirmwareState {
    /// The last COMPLETE `(CEFM, EPLE)` pair read from the EC. `None` = nothing complete yet; a
    /// partial read leaves the previous pair in place (TASKS S4).
    last: Option<(String, String)>,
    /// TASKS r138 S3: the pair OUR OWN successful write just left behind (or a wildcard for a
    /// field we cannot predict). The next observation that matches it is adopted silently:
    /// the firmware re-derives `CEFM`/`EPLE` on every `SEFM`/`SEPL`, so without this the
    /// governor reported its own `clear`/0xFF entry as "an external writer moved the policy"
    /// and re-pinned after every episode (244 lines in 14 days, ~2 per entry/exit).
    expected: Option<(Option<String>, Option<String>)>,
    /// Whether the last pin failed (retried on the cool heartbeat, never silently skipped).
    pub pin_failed: bool,
    /// When the pin was last attempted, for the retry bound.
    last_attempt: Option<crate::BootTime>,
}

impl FirmwareState {
    /// TASKS r138 S3: remember the `(CEFM, EPLE)` pair one of OUR OWN writes leaves behind.
    /// `None` is a wildcard for a field the write cannot change or the caller cannot predict
    /// (`pin_durable_curve` leaves `EPLE` alone; a `set-power-limits` may or may not leave
    /// the 0xFF policy). One observation consumes the record: if the very next complete pair
    /// differs and matches, it was ours; anything else is a third party or a wake.
    pub fn note_own_pair(&mut self, cefm: Option<&str>, eple: Option<&str>) {
        self.expected = Some((cefm.map(str::to_owned), eple.map(str::to_owned)));
    }

    fn takes_expected(&self, cur: &(String, String)) -> bool {
        let Some((cefm, eple)) = &self.expected else {
            return false;
        };
        cefm.as_ref().is_none_or(|want| want == &cur.0)
            && eple.as_ref().is_none_or(|want| want == &cur.1)
    }

    /// Observe the AML map: a change from the last tick is a drift; the first KNOWN tick and a
    /// drift pin. A failed pin is retried on the cool heartbeat (bounded by `reassert_cool`).
    pub fn observe<J: Journal>(
        &mut self,
        aml: Option<&std::collections::BTreeMap<String, String>>,
        now: crate::BootTime,
        reassert_cool: u64,
        journal: &mut J,
    ) -> FirmwareObservation {
        let mut observation = FirmwareObservation::default();
        let firmware = aml.and_then(|aml| {
            let cefm = aml.get("CEFM").cloned();
            let eple = aml.get("EPLE").cloned();
            match (cefm, eple) {
                (Some(cefm), Some(eple)) => Some((cefm, eple)),
                _ => None,
            }
        });
        if let Some(cur) = firmware {
            let own = self.takes_expected(&cur);
            observation.drift = self.last.as_ref().is_some_and(|prev| *prev != cur && !own);
            if observation.drift {
                journal.event(&format!(
                    "firmware policy moved (CEFM={:?} EPLE={:?}); re-pinning and reconciling",
                    cur.0, cur.1
                ));
            }
            // Pin on the first KNOWN tick and on any EXTERNAL drift. Only a drift forces the
            // reconcile: at startup the cold-boot bootstrap already re-applies the curve.
            observation.pin_now = self.last.is_none() || observation.drift;
            // One observation consumes the record, matched or not: an own write that changed
            // nothing must not mask a third party's change two ticks later.
            self.expected = None;
            self.last = Some(cur);
        }
        if self.pin_failed
            && !observation.pin_now
            && self
                .last_attempt
                .is_none_or(|last| now.saturating_since(last) >= reassert_cool)
        {
            observation.pin_now = true;
        }
        observation
    }

    /// Pin the durable fan policy to `CEFM=0`, remembering the attempt either way.
    /// Returns whether the pin actually LANDED (TASKS r86 T110: the caller must know, because
    /// a pin writes SEFM and the executor's fan claim becomes `auto:<curve>`).
    pub fn pin_if_needed<H: HwClient, J: Journal>(
        &mut self,
        now: crate::BootTime,
        hw: &mut H,
        journal: &mut J,
        dry_run: bool,
        reassert_cool: u64,
    ) -> bool {
        self.last_attempt = Some(now);
        if dry_run {
            journal.event("[dry-run] would pin CEFM=0 (durable cool)");
            return false;
        }
        let outcome = hw.pin_durable_curve();
        for warning in &outcome.warnings {
            journal.warn(warning);
        }
        if outcome.ok {
            self.pin_failed = false;
            // TASKS r138 S3 / r139 S1: `SEFM(0)` is OUR write; the next `CEFM` read is not a
            // drift. The pin does NOT touch `EPLE`, so its expected value is the one we just
            // observed -- record it EXACTLY. A wildcard here swallowed a third party's
            // `(0,1) -> (0,0)` (PPD/platform_profile entering 0xFF) on the very next tick:
            // no moved line, no pin, no reconcile. With no known pair we record nothing:
            // a false "moved" is the safe direction, silence is not.
            if let Some((_, eple)) = self.last.clone() {
                self.note_own_pair(Some("0x0"), Some(&eple));
            }
            journal.event("durable curve pinned: CEFM=0 (ok=true)");
        } else {
            self.pin_failed = true;
            journal.event(&format!(
                "pin_failed: CEFM=0 was refused (ok=false); retrying in {reassert_cool}s"
            ));
        }
        outcome.ok
    }
}

/// The inputs one `execute` call needs (a struct keeps the signature readable).
#[derive(Clone, Debug)]
struct ExecuteInput {
    cur: Observed,
    t: i32,
    verdict: Verdict,
    disposition: BootstrapDisposition,
    now: crate::BootTime,
    resume: bool,
    dry_run: bool,
}

/// The inputs step 11 needs (all explicit, so the controller has no hidden reads).
#[derive(Clone, Copy, Debug)]
pub struct CurveInput<'a> {
    pub t: i32,
    pub value: &'a StatusView,
    pub desired: Curve,
    pub own_duty: bool,
    pub fan_duty: u8,
    /// TASKS r164 S2: the machine is NOT load-shaped by the boot predicate (cool skin, die
    /// below `DIE_ROOM_C`, low/absent power). Only then may a due bootstrap release the
    /// governor's own continuous duty instead of deferring to it.
    pub boot_cool: bool,
    /// The caller's `pending_resume` flag (a resume forces a re-assert with its own wording).
    pub resume: bool,
    /// `periodic || firmware_drift`: another reason to force a re-assert this tick.
    pub external: bool,
    pub now: crate::BootTime,
    pub dry_run: bool,
}

/// What step 11 did (TASKS r164 S2 needed the release as a first-class outcome).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CurveOutcome {
    /// A curve write landed this tick.
    pub applied: bool,
    /// A due bootstrap released the governor's own `_FSL` this tick (the engine must make its
    /// fan controller follow, or the next fan step would re-acquire the fan).
    pub bootstrap_released: Option<u64>,
}

/// The desired-curve ledger plus the reconcile/bootstrap/fingerprint state.
#[derive(Clone, Debug)]
pub struct CurveController {
    /// The pure domain governor (ledger + params + bootstrap schedule).
    pub gov: Governor,
    /// When the curve was last successfully (re-)asserted.
    last_reassert: crate::BootTime,
    /// When a curve write (reconcile/re-assert/bootstrap release) last **FAILED**, for the
    /// retry backoff. `None` = no failed attempt since start (or since the last resume).
    ///
    /// r211 B: a SUCCESSFUL write never arms this. The field used to be "last attempt",
    /// armed on success too, so the first boot tick and the 45 s bootstrap were pushed to
    /// 60 s (and `start - 60` saturated to 0 when the governor started within 60 s of boot).
    /// The backoff exists only to stop a *failing* write from hammering the loop.
    last_failed_attempt: Option<crate::BootTime>,
    /// The bootstrap point whose N1 deferral was already journalled.
    last_deferred_boot: Option<u64>,
    /// Whether the protocol self-check has run for the current fingerprint.
    checked: bool,
    last_fp: Option<String>,
    /// The durable-curve pin state (step 5).
    pub firmware: FirmwareState,
}

impl CurveController {
    #[must_use]
    pub fn new(gov: Governor, start: crate::BootTime) -> Self {
        Self {
            gov,
            last_reassert: start,
            last_failed_attempt: None,
            last_deferred_boot: None,
            checked: false,
            last_fp: None,
            firmware: FirmwareState::default(),
        }
    }

    #[must_use]
    pub fn desired(&self) -> Curve {
        self.gov.ledger.desired
    }

    /// r209 S1 / r211 B: a suspend is a NEW event, not a retry of a failed write. Clear the
    /// failed-attempt backoff so the first post-wake re-assert is attempted on that tick,
    /// even when the governor started less than `RETRY_BACKOFF_S` after boot (the old
    /// `now - 60` saturated to 0 there). A FAILED re-assert re-arms it on the next tick.
    pub fn note_resume(&mut self) {
        self.last_failed_attempt = None;
    }

    /// Whether a write may be attempted at `now`.
    ///
    /// Only a FAILED write arms the backoff; a success leaves it untouched (`None` or the
    /// old failure time). This is the r211 B semantic: the loop, the boot reconcile and a
    /// resume are never rate-limited by a write that already worked.
    fn retry_allowed(&self, now: crate::BootTime) -> bool {
        self.last_failed_attempt
            .is_none_or(|at| now.saturating_since(at) >= crate::RETRY_BACKOFF_S)
    }

    /// r213 A-lite: after a bootstrap point actually landed, the LATER configured points are
    /// redundant: the machine has proven it can drive the curve, and the 45 s point (always
    /// kept) already covers the invisible early external writer. Only a landed, non-dry-run
    /// write may call this; `reset_bootstrap` restores the skipped points.
    fn supersede_later_bootstrap(&mut self, at: u64) {
        let points = self.gov.params.bootstrap_at.clone();
        self.gov.ledger.bootstrap.mark_later_done(at, &points);
    }

    pub fn set_desired(&mut self, curve: Curve) {
        self.gov.ledger.desired = curve;
    }

    #[must_use]
    pub fn params(&self) -> &Params {
        &self.gov.params
    }

    fn due_bootstrap(&self, now: crate::BootTime) -> Option<u64> {
        self.gov.due_bootstrap(now)
    }

    pub fn reset_bootstrap(&mut self, now: crate::BootTime) {
        self.gov.ledger.bootstrap.reset(now);
    }

    /// TASKS r164 S3: seconds since the EC lifecycle began (the bootstrap origin). A
    /// reconnect/resume that calls [`Self::reset_bootstrap`] restarts this clock, exactly as
    /// the task book requires for the boot grace.
    #[must_use]
    pub fn lifecycle_elapsed(&self, now: crate::BootTime) -> u64 {
        self.gov.ledger.bootstrap.elapsed(now)
    }

    /// Whether the tick should re-run the protocol self-check (a new fingerprint, or a caller
    /// asked for it after a reconnect/resume).
    pub fn require_self_check(&mut self) {
        self.checked = false;
    }

    /// The protocol self-check, run at most once per fingerprint (step 10).
    fn preflight<J: Journal>(
        &mut self,
        value: &StatusView,
        journal: &mut J,
    ) -> Result<(), crate::error::DaemonError> {
        let fp = status_fingerprint(value);
        if self.checked && self.last_fp.as_deref() == Some(fp.as_str()) {
            return Ok(());
        }
        if let Err(why) = crate::check_protocol(value) {
            journal.fatal(&format!(
                "protocol check failed: {why} — refusing to drive the fan"
            ));
            return Err(crate::error::DaemonError::Protocol(why));
        }
        let (covered, missing) = crate::check_fan_profile_covers_profiles(value);
        if !covered {
            if missing.is_empty() {
                journal.warn(
                    "daemon exposes no profile_config; cannot confirm every profile sets \
                     fan_profile (0x79 is write-only, REFM can overwrite)",
                );
            } else {
                journal.warn(&format!(
                    "these power profiles have no fan_profile: {} — on a switch REFM overwrites \
                     EC 0x79 with the firmware default. The governor still re-asserts on the next \
                     profile change (state goes back to 'auto'), but set fan_profile on ALL \
                     profiles in /etc/sv-profiles.conf to keep the baseline pinned.",
                    missing.join(", ")
                ));
            }
        }
        self.checked = true;
        self.last_fp = Some(fp);
        Ok(())
    }

    /// Step 11: fingerprint/preflight, N1 deferral, bootstrap/periodic/external, plan + apply.
    /// Returns what the tick did (the caller clears `pending_resume` on an applied write and
    /// makes its fan controller follow a bootstrap release).
    pub fn plan_and_apply<H: HwClient, J: Journal>(
        &mut self,
        input: CurveInput<'_>,
        hw: &mut H,
        journal: &mut J,
    ) -> Result<CurveOutcome, crate::error::DaemonError> {
        self.preflight(input.value, journal)?;
        let cur = parse_observed(input.value);
        // TASKS S3 (N1): a positive `override:<n>` can be OUR OWN continuous duty. It is not a
        // human takeover, so it must not consume a bootstrap point. The point stays pending;
        // once the fan is released the claim becomes `auto`/`override:0` and the catch-up
        // write happens then.
        //
        // TASKS r164 S2: waiting for that release turned the 45 s cold-boot compensation into
        // 73 s (the continuous fan owns the fan through the whole cool-off). TASKS r165 S1:
        // when the machine is NOT load-shaped by `boot_load_shaped` (the LOOSER predicate:
        // power<10, skin<=36, die<85 -- deliberately NOT the stricter `first_gate` Idle
        // condition), the point releases our own duty NOW and then applies the desired curve;
        // on a hot machine the old deferral still applies (releasing there would starve a
        // real load).
        let backoff_ok = self.retry_allowed(input.now);
        if let Some(at) = self.due_bootstrap(input.now)
            && input.own_duty
            && input.boot_cool
            && backoff_ok
        {
            let released = if input.dry_run {
                journal.event(&format!(
                    "[dry-run] would release the continuous fan for bootstrap@{at}s \
                         (cool/idle)"
                ));
                true
            } else {
                let outcome = hw.set_fan_speed(0);
                for warning in &outcome.warnings {
                    journal.warn(warning);
                }
                outcome.ok
            };
            if !released {
                // Nothing was proven: bound the retry exactly like a failed reconcile.
                self.last_failed_attempt = Some(input.now);
                journal.warn(&format!(
                    "bootstrap@{at}s: releasing the continuous fan failed; will retry"
                ));
                return Ok(CurveOutcome::default());
            }
            // TASKS r165 S2: only a LANDED write may be called "released". In a dry run
            // the hypothetical is already stated above; do not print a second line that
            // looks like a real hand-back in a shadow trace.
            if !input.dry_run {
                journal.event(&format!(
                    "temp={}C bootstrap@{at}s: released the continuous fan (cool/idle)",
                    input.t
                ));
            }
            // The executor's claim still says `override:<our duty>` (that is OUR write),
            // which `plan_action` would call a human takeover and consume the point
            // without writing. Apply the bootstrap directly instead.
            let applied = if input.dry_run {
                journal.event(&format!(
                    "[dry-run] would apply {} (cause=bootstrap)",
                    input.desired
                ));
                true
            } else {
                let outcome = Self::apply(
                    input.desired,
                    WriteCause::Bootstrap,
                    hw,
                    journal,
                    input.dry_run,
                );
                outcome.ok
            };
            if applied {
                if input.dry_run {
                    journal.event(&format!(
                        "[dry-run] would force desired={} for bootstrap@{at}s",
                        input.desired
                    ));
                } else {
                    journal.event(&format!(
                        "temp={}C bootstrap@{at}s: forcing desired={}",
                        input.t, input.desired
                    ));
                }
                self.gov.ledger.bootstrap.mark_done(at);
                if !input.dry_run {
                    // r213 A-lite: a LANDED point makes the later points redundant; 45 stays
                    // (it is the early invisible-writer fallback), 180 is skipped.
                    self.supersede_later_bootstrap(at);
                }
                self.last_reassert = input.now;
            } else {
                self.last_failed_attempt = Some(input.now);
                journal.event(&format!(
                    "bootstrap@{at}s apply failed; will retry next loop"
                ));
            }
            return Ok(CurveOutcome {
                applied,
                bootstrap_released: Some(at),
            });
        }
        let boot = match self.due_bootstrap(input.now) {
            Some(at) if input.own_duty => {
                if self.last_deferred_boot != Some(at) {
                    journal.event(&format!(
                        "temp={}C bootstrap@{at}s deferred: the continuous fan owns the fan \
                         (duty {}%)",
                        input.t, input.fan_duty
                    ));
                    self.last_deferred_boot = Some(at);
                }
                None
            }
            other => {
                self.last_deferred_boot = None;
                other
            }
        };
        let periodic = input.now.saturating_since(self.last_reassert)
            >= self.gov.reassert_period(Some(input.t));
        let external = input.resume || input.external || periodic;
        let (verdict, disposition) = plan_action(cur, input.desired, boot, external);
        let applied = self.execute(
            ExecuteInput {
                cur,
                t: input.t,
                verdict,
                disposition,
                now: input.now,
                resume: input.resume,
                dry_run: input.dry_run,
            },
            hw,
            journal,
        );
        if applied {
            self.last_reassert = input.now;
        }
        Ok(CurveOutcome {
            applied,
            bootstrap_released: None,
        })
    }

    fn execute<H: HwClient, J: Journal>(
        &mut self,
        input: ExecuteInput,
        hw: &mut H,
        journal: &mut J,
    ) -> bool {
        let ExecuteInput {
            cur,
            t,
            verdict,
            disposition,
            now,
            resume,
            dry_run,
        } = input;
        match verdict {
            Verdict::Yield => {
                // A manual override consumes a pending bootstrap point without re-issuing it
                // later (A6).
                if let BootstrapDisposition::Consumed(at) = disposition {
                    journal.event(&format!(
                        "temp={t}C bootstrap@{at}s: manual override active, skipping"
                    ));
                    self.gov.ledger.bootstrap.mark_done(at);
                }
                false
            }
            Verdict::Noop => false,
            Verdict::Apply(desired) => {
                // r211 B: only a FAILED write is retried on a BACKOFF, never the loop.
                if !self.retry_allowed(now) {
                    return false;
                }
                match disposition {
                    BootstrapDisposition::Attempt(at) => {
                        journal.event(&format!(
                            "temp={t}C bootstrap@{at}s: forcing desired={desired}"
                        ));
                        let outcome =
                            Self::apply(desired, WriteCause::Bootstrap, hw, journal, dry_run);
                        if outcome.ok {
                            self.gov.ledger.bootstrap.mark_done(at);
                            if !dry_run {
                                // r213 A-lite: only a landed point supersedes the later ones.
                                self.supersede_later_bootstrap(at);
                            }
                            true
                        } else {
                            self.last_failed_attempt = Some(now);
                            journal.event(&format!(
                                "bootstrap@{at}s apply failed; will retry next loop"
                            ));
                            false
                        }
                    }
                    _ => {
                        journal.event(&format!(
                            "temp={t}C reconcile: cur={cur} -> desired={desired}"
                        ));
                        let outcome =
                            Self::apply(desired, WriteCause::Reconcile, hw, journal, dry_run);
                        if !outcome.ok {
                            self.last_failed_attempt = Some(now);
                            journal.event("apply_profile failed (daemon not ready?)");
                        }
                        outcome.ok
                    }
                }
            }
            Verdict::Reassert(desired) => {
                if !self.retry_allowed(now) {
                    return false;
                }
                let why = if resume {
                    "resume"
                } else {
                    "periodic re-assert"
                };
                let cause = if resume {
                    WriteCause::Resume
                } else {
                    WriteCause::Reassert
                };
                journal.event(&format!("temp={t}C {why}: forcing desired={desired}"));
                let outcome = Self::apply(desired, cause, hw, journal, dry_run);
                if !outcome.ok {
                    self.last_failed_attempt = Some(now);
                    journal.event(&format!("{why}: apply failed; will retry next loop"));
                }
                outcome.ok
            }
        }
    }

    /// Apply one curve, honouring dry-run and journalling warnings.
    pub fn apply<H: HwClient, J: Journal>(
        curve: Curve,
        cause: WriteCause,
        hw: &mut H,
        journal: &mut J,
        dry_run: bool,
    ) -> crate::ApplyOutcome {
        if dry_run {
            journal.event(&format!("would apply {curve} (cause={cause})"));
            return crate::ApplyOutcome {
                ok: true,
                warnings: Vec::new(),
            };
        }
        let outcome = hw.apply_profile(curve);
        for warning in &outcome.warnings {
            journal.warn(warning);
        }
        outcome
    }
}
