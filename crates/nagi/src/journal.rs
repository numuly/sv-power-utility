//! Logging (DESIGN.md §4.8).
//!
//! The daemon never formats journal lines itself; it emits through [`Journal`]
//! so tests can capture the exact audit trail. The production sink
//! ([`StderrJournal`]) funnels through `tracing`, which systemd captures in the
//! journal (and the `LogFilterPatterns` drop-ins can then de-noise).

use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Metadata, Subscriber};

/// Where the governor's audit trail goes.
pub trait Journal: Send + Sync {
    /// A routine, expected event (transitions, reconciles, bootstrap points).
    fn event(&self, msg: &str);
    /// Something surprising but survivable (protocol warnings, failed writes).
    fn warn(&self, msg: &str);
    /// A condition that stops the governor (protocol mismatch).
    fn fatal(&self, msg: &str);
}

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
        tracing::info!(target: "nagi", "{}", msg);
    }

    fn warn(&self, msg: &str) {
        tracing::warn!(target: "nagi", "{}", msg);
    }

    fn fatal(&self, msg: &str) {
        tracing::error!(target: "nagi", "{}", msg);
    }
}

// ---------------------------------------------------------------------------
// Minimal tracing subscriber: one line per event, no timestamps (the journal
// already stamps every line). Keeping this in-tree avoids pulling
// tracing-subscriber into the offline dependency set (DESIGN.md §5).
// ---------------------------------------------------------------------------

/// Install the stderr subscriber as the process-global default.
pub fn init_logging() {
    let _ = tracing::subscriber::set_global_default(StderrSubscriber::default());
}

#[derive(Debug)]
struct StderrSubscriber {
    max: LevelFilter,
}

impl Default for StderrSubscriber {
    fn default() -> Self {
        Self {
            max: LevelFilter::INFO,
        }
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
        let prefix = match *event.metadata().level() {
            tracing::Level::ERROR => "FATAL: ",
            tracing::Level::WARN => "warn: ",
            _ => "",
        };
        eprintln!("{prefix}{msg}");
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}
