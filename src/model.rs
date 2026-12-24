use std::time::{Duration, SystemTime};

use anyhow::{Result, ensure};
use clap::ValueEnum;
use rusqlite::{
    ToSql,
    types::{Assign, FromSql, FromSqlResult, ValueRef},
};
use serde::Deserialize;

/// One agent session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentId(String);

impl AgentId {
    const SHORT_CHARS: usize = 8;

    pub fn short(&self) -> &str {
        let end = self.0.char_indices().nth(Self::SHORT_CHARS).map_or(self.0.len(), |(i, _)| i);
        &self.0[..end]
    }
}

impl From<String> for AgentId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl ToSql for AgentId {
    fn to_sql(&self, slot: Assign<'_>) -> rusqlite::Result<()> {
        self.0.to_sql(slot)
    }
}

impl FromSql for AgentId {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        String::column_result(value).map(Self)
    }
}

/// Non-blank text of at most [`Body::MAX_CHARS`] characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Body(String);

impl Body {
    pub const MAX_CHARS: usize = 1500;
}

impl TryFrom<String> for Body {
    type Error = anyhow::Error;

    fn try_from(text: String) -> Result<Self> {
        ensure!(!text.trim().is_empty(), "message is empty");
        let chars = text.chars().count();
        ensure!(
            chars <= Self::MAX_CHARS,
            "message is {chars} characters; the limit is {}. \
             Post the conclusion and point to a file, commit or line range",
            Self::MAX_CHARS
        );
        Ok(Self(text))
    }
}

impl ToSql for Body {
    fn to_sql(&self, slot: Assign<'_>) -> rusqlite::Result<()> {
        self.0.to_sql(slot)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Kind {
    /// Anything else worth knowing
    #[default]
    Note,
    /// You are blocked on another agent
    Question,
    /// You settled something that constrains others
    Decision,
    /// An approach failed and should not be retried blindly
    DeadEnd,
    /// You are stopping and passing the work on
    Handoff,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Question => "question",
            Self::Decision => "decision",
            Self::DeadEnd => "dead-end",
            Self::Handoff => "handoff",
        }
    }
}

impl ToSql for Kind {
    fn to_sql(&self, slot: Assign<'_>) -> rusqlite::Result<()> {
        self.as_str().to_sql(slot)
    }
}

/// Milliseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp(i64);

impl Timestamp {
    pub fn now() -> Self {
        Self(millis(SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default()))
    }

    /// Zero if `earlier` is later than `self`.
    pub fn since(self, earlier: Self) -> Duration {
        Duration::from_millis(self.0.saturating_sub(earlier.0).try_into().unwrap_or(0))
    }

    /// How long before `now` this was, in its largest whole unit.
    pub fn age(self, now: Self) -> String {
        let minutes = now.since(self).as_secs() / 60;
        match minutes {
            0 => "just now".to_owned(),
            1..60 => format!("{minutes}m ago"),
            60..1440 => format!("{}h ago", minutes / 60),
            _ => format!("{}d ago", minutes / 1440),
        }
    }
}

impl std::ops::Add<Duration> for Timestamp {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self {
        Self(self.0.saturating_add(millis(rhs)))
    }
}

impl std::ops::Sub<Duration> for Timestamp {
    type Output = Self;

    fn sub(self, rhs: Duration) -> Self {
        Self(self.0.saturating_sub(millis(rhs)))
    }
}

impl ToSql for Timestamp {
    fn to_sql(&self, slot: Assign<'_>) -> rusqlite::Result<()> {
        self.0.to_sql(slot)
    }
}

impl FromSql for Timestamp {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value.as_i64().map(Self)
    }
}

fn millis(d: Duration) -> i64 {
    d.as_millis().try_into().unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_limit_counts_characters_not_bytes() {
        assert!(Body::try_from("é".repeat(Body::MAX_CHARS)).is_ok());
        assert!(Body::try_from("é".repeat(Body::MAX_CHARS + 1)).is_err());
        assert!(Body::try_from("  \n".to_owned()).is_err());
    }

    #[test]
    fn short_names_respect_character_boundaries() {
        assert_eq!(AgentId::from("éééééééééé".to_owned()).short(), "éééééééé");
        assert_eq!(AgentId::from("abc".to_owned()).short(), "abc");
    }

    #[test]
    fn ages_use_the_largest_whole_unit() {
        let now = Timestamp::now();
        for (seconds, age) in [
            (59, "just now"),
            (60, "1m ago"),
            (3599, "59m ago"),
            (3600, "1h ago"),
            (86_399, "23h ago"),
            (86_400, "1d ago"),
            (86_400 * 200, "200d ago"),
        ] {
            assert_eq!((now - Duration::from_secs(seconds)).age(now), age);
        }
        assert_eq!((now + Duration::from_secs(90)).age(now), "just now");
    }

    #[test]
    fn stored_kinds_match_their_command_line_names() {
        for kind in Kind::value_variants() {
            assert_eq!(kind.to_possible_value().unwrap().get_name(), kind.as_str());
        }
    }
}
