//! Read-only power-profiles-daemon observation from the NON-privileged side (TASKS S6/F2).
//!
//! The privileged executor used to carry a `zbus` observer for this. PPD is a DISPLAY value and
//! never feeds a control decision, so it does not belong in the single EC writer: the executor
//! no longer links zbus/tokio at all, and every consumer reads PPD through `busctl` (systemd's
//! own tool, no new crate -- this machine is offline and `async-io` is not in the registry).
//!
//! Failure is `unknown`, never a remembered value (the same rule as the rest of the truth-or-
//! unknown surface): a profile that cannot be read now says so.

use std::process::Command;

/// What one PPD read produced. Exactly one of the fields is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PpdRead {
    /// The active profile, in the wire vocabulary (`power-saver|balanced|performance`).
    pub profile: Option<String>,
    /// Why the read failed. Kept separate so a broken bus is not "PPD absent".
    pub error: Option<String>,
}

impl PpdRead {
    /// The profile for display, or `unknown` when the read failed.
    #[must_use]
    pub fn display(&self) -> &str {
        self.profile.as_deref().unwrap_or("unknown")
    }
}

/// `busctl` arguments for the active PPD profile (a `s "..."` string reply).
const ACTIVE_PROFILE_ARGS: [&str; 7] = [
    "--system",
    "--timeout=2",
    "get-property",
    "net.hadess.PowerProfiles",
    "/net/hadess/PowerProfiles",
    "net.hadess.PowerProfiles",
    "ActiveProfile",
];

/// Read PPD's `ActiveProfile` through `busctl`, with a 2 s D-Bus timeout.
///
/// Never panics and never guesses: a missing `busctl`, a failed call or a reply that does not
/// parse into a known profile all come back as `error` with no `profile`.
#[must_use]
pub fn read_active_profile() -> PpdRead {
    let output = match Command::new("busctl").args(ACTIVE_PROFILE_ARGS).output() {
        Ok(output) => output,
        Err(err) => {
            return PpdRead {
                profile: None,
                error: Some(format!("busctl: {err}")),
            };
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let note = stderr.trim();
        return PpdRead {
            profile: None,
            error: Some(if note.is_empty() {
                format!("busctl exited with {}", output.status)
            } else {
                format!("busctl: {note}")
            }),
        };
    }
    match parse_active_profile(&String::from_utf8_lossy(&output.stdout)) {
        Ok(profile) => PpdRead {
            profile: Some(profile),
            error: None,
        },
        Err(err) => PpdRead {
            profile: None,
            error: Some(err),
        },
    }
}

/// Parse `busctl get-property`'s `s "balanced"` reply into a validated profile name.
///
/// # Errors
/// An empty reply, a different type signature, or a profile `Spp::parse` does not know.
pub fn parse_active_profile(stdout: &str) -> Result<String, String> {
    let text = stdout.trim();
    let Some(rest) = text.strip_prefix('s') else {
        return Err(format!(
            "unexpected PPD reply {text:?} (expected `s \"<profile>\"`)"
        ));
    };
    let rest = rest.trim();
    let Some(quoted) = rest
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return Err(format!(
            "unexpected PPD reply {text:?} (expected a quoted string)"
        ));
    };
    // Validate with the SAME classifier the intent file uses, so an unknown profile is an
    // error here rather than a string the governor cannot act on anywhere else.
    sv_core::Spp::parse(quoted).map(|spp| spp.name().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_busctl_string_reply_is_parsed_and_validated() {
        assert_eq!(
            parse_active_profile("s \"balanced\"\n").as_deref(),
            Ok("balanced")
        );
        assert_eq!(
            parse_active_profile("s \"power-saver\"").as_deref(),
            Ok("power-saver")
        );
        assert_eq!(
            parse_active_profile("s \"performance\"").as_deref(),
            Ok("performance")
        );
        // The official names normalise to the wire vocabulary.
        assert_eq!(
            parse_active_profile("s \"best-performance\"").as_deref(),
            Ok("performance")
        );
    }

    #[test]
    fn an_unexpected_or_unknown_reply_is_an_error_not_a_guess() {
        assert!(parse_active_profile("").is_err());
        assert!(parse_active_profile("balanced").is_err());
        assert!(parse_active_profile("s balanced").is_err());
        assert!(parse_active_profile("s \"turbo\"").is_err());
        assert!(parse_active_profile("i 3").is_err());
    }

    #[test]
    fn failure_is_unknown_and_never_a_remembered_profile() {
        // A default (`PpdRead::default()`) is "unknown", not an empty string or a stale value.
        assert_eq!(PpdRead::default().display(), "unknown");
        let read = PpdRead {
            profile: Some("balanced".to_owned()),
            error: None,
        };
        assert_eq!(read.display(), "balanced");
    }
}
