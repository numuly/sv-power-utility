//! A minimal INI document — the dialect the governor, the upstream daemon and
//! `nagi-hw` all read.
//!
//! Deliberately **pure**: parsing only. Reading a file is the consumer's business,
//! because this crate's contract is "no filesystem, socket, clock or D-Bus access"
//! (see the crate docs). Sharing the parser is what keeps three config surfaces from
//! drifting apart; sharing the I/O would break the purity that makes this crate
//! replayable.

use std::collections::BTreeMap;

/// A minimal INI document.
#[derive(Clone, Debug, Default)]
pub struct Ini {
    sections: BTreeMap<String, BTreeMap<String, String>>,
}

impl Ini {
    /// Parse INI text with configparser-compatible comment handling.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut current = String::new();
        sections.entry(current.clone()).or_default();
        for raw in text.lines() {
            let line = strip_inline_comment(raw).trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(name) = rest.strip_suffix(']') {
                    current = name.trim().to_owned();
                    sections.entry(current.clone()).or_default();
                    continue;
                }
            }
            if let Some((key, value)) = line.split_once('=') {
                // Lower-case option names, matching configparser's optionxform
                // (so `HIGH = 60` is not silently ignored).
                sections
                    .entry(current.clone())
                    .or_default()
                    .insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        Self { sections }
    }

    #[must_use]
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .get(section)
            .and_then(|s| s.get(key))
            .map(String::as_str)
    }

    /// The keys present in a section, lower-cased.
    ///
    /// Exists so a consumer can tell "the operator set something I do not implement"
    /// from "the operator set nothing" — a distinction that a silent `get` miss hides.
    #[must_use]
    pub fn keys(&self, section: &str) -> Vec<&str> {
        self.sections
            .get(section)
            .map(|s| s.keys().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// The sections present, in sorted order.
    #[must_use]
    pub fn sections(&self) -> Vec<&str> {
        self.sections.keys().map(String::as_str).collect()
    }
}

/// Cut an inline comment, but only when it is preceded by whitespace.
///
/// `socket = /run/a#b.sock` must keep its hash: configparser behaves the same way, and
/// a config parser that eats half a path is worse than one that misses a comment.
fn strip_inline_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut prev_ws = true; // start-of-line counts as "preceded by whitespace"
    for (i, &b) in bytes.iter().enumerate() {
        if (b == b'#' || b == b';') && prev_ws {
            return &line[..i];
        }
        prev_ws = b == b' ' || b == b'\t';
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_keys_and_inline_comments() {
        let ini = Ini::parse("[governor]\nhigh = 50  # hot threshold\n# full line\nlow = 40\n");
        assert_eq!(ini.get("governor", "high"), Some("50"));
        assert_eq!(ini.get("governor", "low"), Some("40"));
        assert_eq!(ini.get("governor", "absent"), None);
    }

    #[test]
    fn lower_cases_option_names_like_configparser() {
        let ini = Ini::parse("[daemon]\nSOCKET = /run/x.sock\n");
        assert_eq!(ini.get("daemon", "socket"), Some("/run/x.sock"));
    }

    #[test]
    fn a_hash_inside_a_value_is_not_a_comment() {
        let ini = Ini::parse("[daemon]\nsocket = /run/a#b.sock\n");
        assert_eq!(ini.get("daemon", "socket"), Some("/run/a#b.sock"));
    }

    #[test]
    fn keys_and_sections_are_reportable() {
        let ini = Ini::parse("[daemon]\nsocket = /run/x\nunknown_key = 1\n\n[platform.x]\na = b\n");
        assert_eq!(ini.keys("daemon"), vec!["socket", "unknown_key"]);
        assert_eq!(ini.keys("missing"), Vec::<&str>::new());
        assert_eq!(ini.sections(), vec!["", "daemon", "platform.x"]);
    }

    #[test]
    fn keys_before_any_section_land_in_the_empty_section() {
        let ini = Ini::parse("top = level\n[daemon]\nsocket = /run/x\n");
        assert_eq!(ini.get("", "top"), Some("level"));
    }
}
