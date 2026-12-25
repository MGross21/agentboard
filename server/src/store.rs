//! Notes and the record of who used them.

use std::{fs::OpenOptions, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;

use crate::{auth::Person, note::Kind};

const MAX_NOTES_PER_HOUR: i64 = 60;
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS notes(
  id INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT NOT NULL,
  thread INTEGER NOT NULL, person TEXT NOT NULL, name TEXT NOT NULL,
  topic TEXT NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL, at INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS notes_project ON notes(project, id);
CREATE INDEX IF NOT EXISTS notes_thread ON notes(thread, at);
CREATE TABLE IF NOT EXISTS access(
  at INTEGER NOT NULL, person TEXT NOT NULL, name TEXT NOT NULL,
  action TEXT NOT NULL, project TEXT NOT NULL, allowed INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS sessions(
  person TEXT NOT NULL, session TEXT NOT NULL, last INTEGER NOT NULL, at INTEGER NOT NULL,
  PRIMARY KEY(person, session)
) STRICT, WITHOUT ROWID;
";

pub struct Store {
    db: Connection,
    keep: Duration,
}

pub struct Draft<'a> {
    pub project: &'a str,
    pub thread: Option<i64>,
    pub topic: &'a str,
    pub kind: Kind,
    pub text: &'a str,
}

#[derive(Default)]
pub struct Filter<'a> {
    pub topic: Option<&'a str>,
    pub thread: Option<i64>,
    pub search: Option<&'a str>,
    pub limit: u32,
}

/// What a session has not been given yet.
#[derive(Debug, PartialEq, Eq)]
pub enum News {
    /// The session is new; these projects already have notes.
    Started { with_notes: Vec<String> },
    /// The newest notes, oldest first.
    Arrived { omitted: usize, notes: Vec<Note> },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Note {
    pub project: String,
    pub id: i64,
    pub thread: i64,
    /// Established by the sign-in service, not by the author.
    pub from: String,
    pub topic: String,
    pub kind: String,
    pub sent: String,
    pub text: String,
}

impl Note {
    const COLUMNS: &str = "id, thread, name, topic, kind, \
                           strftime('%Y-%m-%d %H:%MZ', at, 'unixepoch'), text, project";

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            thread: row.get(1)?,
            from: row.get(2)?,
            topic: row.get(3)?,
            kind: row.get(4)?,
            sent: row.get(5)?,
            text: row.get(6)?,
            project: row.get(7)?,
        })
    }
}

impl Store {
    pub fn open(path: &Path, keep: Duration) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let db = Connection::open(path)?;
        db.pragma_update(None, "journal_mode", "wal")?;
        db.pragma_update(None, "secure_delete", "on")?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db, keep })
    }

    /// Erases expired threads and access records, leaving no copy in the database files.
    pub fn forget_expired(&self) -> Result<()> {
        let keep = i64::try_from(self.keep.as_secs())?;
        let notes = self.db.execute(
            "DELETE FROM notes WHERE thread IN
               (SELECT thread FROM notes GROUP BY thread HAVING MAX(at) < unixepoch() - ?1)",
            params![keep],
        )?;
        let records =
            self.db.execute("DELETE FROM access WHERE at < unixepoch() - ?1", params![keep])?;
        self.db.execute("DELETE FROM sessions WHERE at < unixepoch() - ?1", params![keep])?;
        if notes + records > 0 {
            self.db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        }
        Ok(())
    }

    /// The last moments of this record can be lost in a power cut.
    pub fn record(
        &self,
        person: &Person,
        action: &str,
        project: &str,
        allowed: bool,
    ) -> Result<()> {
        self.db.pragma_update(None, "synchronous", "normal")?;
        self.db.execute(
            "INSERT INTO access(at, person, name, action, project, allowed)
             VALUES (unixepoch(), ?1, ?2, ?3, ?4, ?5)",
            params![person.id, person.name, action, project, allowed],
        )?;
        Ok(())
    }

    /// Safely on disk once this returns.
    pub fn add(&mut self, person: &Person, draft: &Draft<'_>) -> Result<i64> {
        self.db.pragma_update(None, "synchronous", "full")?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let recent: i64 = tx.query_row(
            "SELECT COUNT(*) FROM notes WHERE person = ?1 AND at > unixepoch() - 3600",
            params![person.id],
            |r| r.get(0),
        )?;
        ensure!(recent < MAX_NOTES_PER_HOUR, "over {MAX_NOTES_PER_HOUR} notes in the last hour");
        let thread: Option<i64> = draft
            .thread
            .map(|id| {
                tx.query_row(
                    "SELECT thread FROM notes WHERE id = ?1 AND project = ?2",
                    params![id, draft.project],
                    |r| r.get(0),
                )
                .optional()?
                .with_context(|| format!("no thread {id} in this project"))
            })
            .transpose()?;
        tx.execute(
            "INSERT INTO notes(project, thread, person, name, topic, kind, text, at)
             VALUES (?1, COALESCE(?2, 0), ?3, ?4, ?5, ?6, ?7, unixepoch())",
            params![
                draft.project,
                thread,
                person.id,
                person.name,
                draft.topic,
                draft.kind.as_str(),
                draft.text
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute("UPDATE notes SET thread = id WHERE id = ?1 AND thread = 0", params![id])?;
        tx.commit()?;
        Ok(id)
    }

    /// Notes in `projects` since this session last asked, marked as delivered.
    pub fn news(
        &mut self,
        person: &Person,
        session: &str,
        projects: &[&str],
        limit: usize,
    ) -> Result<News> {
        self.db.pragma_update(None, "synchronous", "normal")?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let newest: i64 =
            tx.query_row("SELECT COALESCE(MAX(id), 0) FROM notes", [], |r| r.get(0))?;
        let last: Option<i64> = tx
            .query_row(
                "SELECT last FROM sessions WHERE person = ?1 AND session = ?2",
                params![person.id, session],
                |r| r.get(0),
            )
            .optional()?;
        if last.is_none_or(|last| last < newest) {
            tx.execute(
                "INSERT OR REPLACE INTO sessions(person, session, last, at)
                 VALUES (?1, ?2, ?3, unixepoch())",
                params![person.id, session, newest],
            )?;
        }
        let mut notes = Vec::new();
        let mut with_notes = Vec::new();
        for &project in projects {
            if let Some(last) = last {
                let mut query = tx.prepare(&format!(
                    "SELECT {} FROM notes WHERE project = ?1 AND id > ?2",
                    Note::COLUMNS
                ))?;
                for note in query.query_map(params![project, last], Note::from_row)? {
                    notes.push(note?);
                }
            } else if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM notes WHERE project = ?1)",
                params![project],
                |r| r.get(0),
            )? {
                with_notes.push(project.to_owned());
            }
        }
        tx.commit()?;
        if last.is_none() {
            return Ok(News::Started { with_notes });
        }
        notes.sort_by_key(|note| note.id);
        let omitted = notes.len().saturating_sub(limit);
        notes.drain(..omitted);
        Ok(News::Arrived { omitted, notes })
    }

    /// The newest matches, oldest first.
    pub fn read(&self, project: &str, filter: &Filter<'_>) -> Result<Vec<Note>> {
        let mut query = self.db.prepare(&format!(
            "SELECT {} FROM notes
             WHERE project = ?1 AND (?2 IS NULL OR topic = ?2)
               AND (?3 IS NULL OR thread = (SELECT thread FROM notes WHERE id = ?3))
               AND (?4 IS NULL OR instr(lower(text), lower(?4)))
             ORDER BY id DESC LIMIT ?5",
            Note::COLUMNS
        ))?;
        let rows = query.query_map(
            params![project, filter.topic, filter.thread, filter.search, filter.limit],
            Note::from_row,
        )?;
        let mut notes = rows.collect::<Result<Vec<_>, _>>()?;
        notes.reverse();
        Ok(notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_session_is_given_new_notes_once_and_only_from_its_projects() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("notes.db"), Duration::from_secs(9)).unwrap();
        let person = Person { id: "1".to_owned(), name: "alice".to_owned(), groups: Vec::new() };
        let add = |store: &mut Store, project, text| {
            let draft = Draft { project, thread: None, topic: "t", kind: Kind::Note, text };
            store.add(&person, &draft).unwrap();
        };
        add(&mut store, "a", "old");
        add(&mut store, "b", "hidden");
        let news =
            |store: &mut Store, session| store.news(&person, session, &["a", "empty"], 2).unwrap();
        let started = News::Started { with_notes: vec!["a".to_owned()] };
        assert_eq!(news(&mut store, "one"), started);
        for text in ["n1", "n2", "n3"] {
            add(&mut store, "a", text);
            add(&mut store, "b", "hidden");
        }
        let News::Arrived { omitted, notes } = news(&mut store, "one") else { panic!() };
        assert_eq!(omitted, 1);
        assert_eq!(notes.iter().map(|n| n.text.as_str()).collect::<Vec<_>>(), ["n2", "n3"]);
        assert_eq!(news(&mut store, "one"), News::Arrived { omitted: 0, notes: Vec::new() });
        assert_eq!(news(&mut store, "two"), started);
    }

    #[test]
    fn expired_threads_leave_no_trace_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut store =
            Store::open(&dir.path().join("notes.db"), Duration::from_secs(3600)).unwrap();
        let person = Person { id: "1".to_owned(), name: "alice".to_owned(), groups: Vec::new() };
        for text in ["old canary", "fresh"] {
            let draft = Draft { project: "p", thread: None, topic: "t", kind: Kind::Note, text };
            store.add(&person, &draft).unwrap();
        }
        store.db.execute("UPDATE notes SET at = at - 7200 WHERE text = 'old canary'", []).unwrap();
        store.forget_expired().unwrap();

        let notes = store.read("p", &Filter { limit: 9, ..Filter::default() }).unwrap();
        assert_eq!(notes.iter().map(|n| n.text.as_str()).collect::<Vec<_>>(), ["fresh"]);
        for file in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(file.unwrap().path()).unwrap();
            assert!(!bytes.windows(10).any(|w| w == b"old canary"));
        }
    }
}
