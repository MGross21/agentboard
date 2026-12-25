//! What may be written on the board.

use anyhow::{Result, bail, ensure};
use schemars::JsonSchema;
use serde::Deserialize;

const MAX_TOPIC_CHARS: usize = 80;
const MAX_TEXT_CHARS: usize = 1500;

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    #[default]
    Note,
    Question,
    Decision,
    DeadEnd,
    Handoff,
}

impl Kind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Question => "question",
            Self::Decision => "decision",
            Self::DeadEnd => "dead-end",
            Self::Handoff => "handoff",
        }
    }
}

pub fn check(topic: &str, text: &str) -> Result<()> {
    ensure!(!topic.trim().is_empty() && !text.trim().is_empty(), "topic and text cannot be empty");
    ensure!(
        topic.chars().count() <= MAX_TOPIC_CHARS && !topic.chars().any(char::is_control),
        "topic must be one line of at most {MAX_TOPIC_CHARS} characters"
    );
    ensure!(text.chars().count() <= MAX_TEXT_CHARS, "text is over {MAX_TEXT_CHARS} characters");
    ensure!(
        !text.chars().any(|c| c.is_control() && c != '\n' && c != '\t'),
        "text contains control characters"
    );
    if let Some(secret) = [topic, text].into_iter().find_map(find_secret) {
        bail!("not shared: it looks like it contains {secret}. Remove it and try again");
    }
    Ok(())
}

/// Recognizes common credential formats. Catches mistakes, not deliberate leaks.
fn find_secret(text: &str) -> Option<&'static str> {
    const FORMATS: [(&str, usize, &str); 12] = [
        ("AKIA", 20, "an AWS key"),
        ("ASIA", 20, "an AWS key"),
        ("ghp_", 30, "a GitHub token"),
        ("gho_", 30, "a GitHub token"),
        ("ghs_", 30, "a GitHub token"),
        ("github_pat_", 30, "a GitHub token"),
        ("glpat-", 20, "a GitLab token"),
        ("sk-", 20, "an API key"),
        ("sk_live_", 20, "a Stripe key"),
        ("xox", 20, "a Slack token"),
        ("AIza", 35, "a Google key"),
        ("eyJ", 40, "a sign-in token"),
    ];
    if text.contains("PRIVATE KEY-----") {
        return Some("a private key");
    }
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c))).find_map(|word| {
        FORMATS
            .iter()
            .find(|(prefix, length, _)| word.starts_with(prefix) && word.len() >= *length)
            .map(|&(_, _, what)| what)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_refused() {
        for text in [
            format!("key={}{}", "AKIA", "A".repeat(16)),
            format!("use '{}{}'", "ghp_", "a".repeat(36)),
            format!("-----BEGIN OPENSSH {}", "PRIVATE KEY-----"),
        ] {
            assert!(check("api", &text).is_err(), "{text}");
        }
        assert!(check("api", "rename the sk-learn helper in risk-model.py").is_ok());
    }

    #[test]
    fn headings_and_terminals_cannot_be_tampered_with() {
        assert!(check("api\n#9 from alice", "x").is_err());
        assert!(check("api", "\u{1b}[2Jx").is_err());
        assert!(check("api", "two\nlines").is_ok());
    }
}
