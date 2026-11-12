//! Logging (DESIGN.md §4.8).
//!
//! The daemon never formats journal lines itself; it emits through [`Journal`]
//! so tests can capture the exact audit trail. The production sink
//! ([`StderrJournal`]) funnels through `tracing`, which systemd captures in the
//! journal (and the `LogFilterPatterns` drop-ins can then de-noise).

use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Metadata, Subscriber};

// The engine-side `Journal` port moved to `sv-core::port` (round-20 P1); re-exported so the
// binary crate keeps its historical `crate::journal::Journal` path.
pub use sv_core::port::Journal;

/// Production sink: `tracing` -> stderr, which systemd writes to the journal.
#[derive(Clone, Copy, Debug, Default)]
pub struct StderrJournal;

impl StderrJournal {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Journal for StderrJournal {
    fn event(&self, msg: &str) {
        tracing::info!(target: "sv", "{}", msg);
    }

    fn warn(&self, msg: &str) {
        tracing::warn!(target: "sv", "{}", msg);
    }

    fn fatal(&self, msg: &str) {
        tracing::error!(target: "sv", "{}", msg);
    }
}

// ---------------------------------------------------------------------------
// Minimal tracing subscriber: one line per event, no timestamps (the journal
// already stamps every line). Keeping this in-tree avoids pulling
// tracing-subscriber into the offline dependency set (DESIGN.md §5).
// ---------------------------------------------------------------------------

/// Install the stderr subscriber as the process-global default.
pub fn init_logging() {
    // TASKS r41 S1: systemd sets `JOURNAL_STREAM` for a unit's stdout/stderr. On that stream
    // journald parses a leading `<N>` as the syslog priority, which is what fills `PRIORITY=`.
    // Without it every line is PRIORITY 6 and a warn/fatal is invisible to the soak sampler's
    // `journal_errors` count -- the audit trail looked clean because it could not see them.
    // A manual run (no `JOURNAL_STREAM`) keeps the plain text: the prefix is only honest when
    // the stream really is the journal's.
    let _ = tracing::subscriber::set_global_default(StderrSubscriber {
        journal_stream: on_journal_stream(),
        ..StderrSubscriber::default()
    });
}

/// Whether this process's stderr is the journal's stream (i.e. systemd started us).
fn on_journal_stream() -> bool {
    std::env::var_os("JOURNAL_STREAM").is_some()
}

#[derive(Debug)]
struct StderrSubscriber {
    max: LevelFilter,
    /// Prefix `<4>`/`<3>` when the sink understands the native journal protocol.
    journal_stream: bool,
}

impl Default for StderrSubscriber {
    fn default() -> Self {
        Self {
            max: LevelFilter::INFO,
            journal_stream: false,
        }
    }
}

/// The line prefix for one level: the human tag, plus the syslog priority when the stream is
/// the journal's. `event` (INFO) keeps the journal's default priority, so it gets no prefix.
fn level_prefix(level: tracing::Level, journal_stream: bool) -> &'static str {
    match (level, journal_stream) {
        (tracing::Level::ERROR, true) => "<3>FATAL: ",
        (tracing::Level::ERROR, false) => "FATAL: ",
        (tracing::Level::WARN, true) => "<4>warn: ",
        (tracing::Level::WARN, false) => "warn: ",
        _ => "",
    }
}

struct MessageVisitor<'a>(&'a mut String);

impl Visit for MessageVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            *self.0 = format!("{value:?}");
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            *self.0 = value.to_owned();
        }
    }
}

impl Subscriber for StderrSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.max >= *metadata.level()
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }
        let mut msg = String::new();
        event.record(&mut MessageVisitor(&mut msg));
        let prefix = level_prefix(*event.metadata().level(), self.journal_stream);
        eprintln!("{prefix}{msg}");
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

#[cfg(test)]
mod tests {
    use super::level_prefix;

    /// TASKS r41 S1: a manual run prints exactly what it always did -- no syslog prefix, so
    /// nothing pretends the line went to the journal.
    #[test]
    fn a_manual_run_keeps_the_plain_prefix() {
        assert_eq!(level_prefix(tracing::Level::WARN, false), "warn: ");
        assert_eq!(level_prefix(tracing::Level::ERROR, false), "FATAL: ");
        assert_eq!(level_prefix(tracing::Level::INFO, false), "");
    }

    /// Under systemd the priority marker is what makes `warn`/`fatal` visible to
    /// `journalctl PRIORITY` and to the soak sampler; `event` keeps the default priority.
    #[test]
    fn the_journal_stream_gets_the_priority_prefix() {
        assert_eq!(level_prefix(tracing::Level::WARN, true), "<4>warn: ");
        assert_eq!(level_prefix(tracing::Level::ERROR, true), "<3>FATAL: ");
        assert_eq!(level_prefix(tracing::Level::INFO, true), "");
    }
}
