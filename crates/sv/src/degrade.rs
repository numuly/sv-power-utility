//! TASKS r129 T222: the ONE classification behind "is there an EC writer at all?".
//!
//! `sv status` and `sv doctor` must agree, so the decision is a pure function of two facts:
//! did the executor's socket answer, and does the acpi_call mailbox exist? The probe itself is
//! [`sv_client::acpi::writer_present`], which checks presence (not read permission: the
//! governor runs as uid 970 and the node is 0660 root:root).
//!
//! * [`WriterState::Live`] — the socket answered; behavior is unchanged.
//! * [`WriterState::Dark`] — no answer AND no mailbox: fan/PL are the firmware's. This is a
//!   working machine without our controller, **not** a broken one (0 fail, exit 0).
//! * [`WriterState::Broken`] — no answer BUT the mailbox exists: the executor should be
//!   there. Keep the existing failure (exit 3/1), and keep turbo denied.

/// What the machine's EC-writer situation is, from two read-only facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriterState {
    /// The executor answered on its socket.
    Live,
    /// No answer and no `/proc/acpi/call`: there is no EC writer to miss.
    Dark,
    /// No answer, but the mailbox is there: an executor is expected and is not answering.
    Broken,
}

impl WriterState {
    /// `socket_answered` = the executor's reply arrived; `acpi_present` = the mailbox exists
    /// (see [`sv_client::acpi::writer_present`]). The socket decides on its own: a reply is
    /// `Live` even when the mailbox cannot be opened by this user.
    #[must_use]
    pub const fn classify(socket_answered: bool, acpi_present: bool) -> Self {
        match (socket_answered, acpi_present) {
            (true, _) => WriterState::Live,
            (false, true) => WriterState::Broken,
            (false, false) => WriterState::Dark,
        }
    }

    /// The word used in logs and tests.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            WriterState::Live => "live",
            WriterState::Dark => "dark",
            WriterState::Broken => "broken",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TASKS r129 T222: four combinations of (acpi present × socket answers) reduce to
    /// three states. A reply always wins: the mailbox's readability is then irrelevant.
    #[test]
    fn the_socket_decides_and_a_missing_mailbox_is_dark() {
        assert_eq!(WriterState::classify(true, true), WriterState::Live);
        assert_eq!(
            WriterState::classify(true, false),
            WriterState::Live,
            "a reply is live even when this user cannot open the mailbox"
        );
        assert_eq!(WriterState::classify(false, true), WriterState::Broken);
        assert_eq!(WriterState::classify(false, false), WriterState::Dark);
        assert_eq!(WriterState::Dark.name(), "dark");
    }
}
