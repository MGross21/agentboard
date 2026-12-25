use std::{
    fmt::Write,
    fs::{DirBuilder, File, OpenOptions},
    io,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};

use crate::{
    model::{AgentId, Body, Kind, Timestamp},
    workspace::{Head, Target, Workspace},
};

/// Every agentboard refuses a database with a different version.
const SCHEMA_VERSION: i64 = 1;
/// Kept in `application_id`. Counts additions that older agentboards can ignore.
const SCHEMA_REVISION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);
const FORGET_AGENTS_AFTER: Duration = Duration::from_hours(30 * 24);

/// Heartbeats within `ttl / HEARTBEAT_FRACTION` of the last one write nothing, so a claim can
/// lapse that much early.
const HEARTBEAT_FRACTION: u32 = 16;

/// `messages.thread` is NULL on the message that opens a thread; `messages.author` is NULL for
/// the person at the keyboard.
const SCHEMA: &str = "
CREATE TABLE agents(
  id TEXT PRIMARY KEY, repo TEXT NOT NULL, tree TEXT NOT NULL,
  seen INTEGER NOT NULL, cursor INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TABLE messages(
  id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL,
  thread INTEGER REFERENCES messages(id), topic TEXT NOT NULL, kind TEXT NOT NULL,
  author TEXT, body TEXT NOT NULL, at INTEGER NOT NULL
) STRICT;
CREATE INDEX messages_repo ON messages(repo, id);
CREATE TABLE claims(
  repo TEXT NOT NULL, path TEXT NOT NULL, tree TEXT NOT NULL,
  agent TEXT NOT NULL, expires INTEGER NOT NULL,
  PRIMARY KEY(repo, path, tree)
) STRICT, WITHOUT ROWID;
CREATE INDEX claims_agent ON claims(agent);
";

/// `shown` records which notes about files an agent has seen; `reader` is the subagent, or empty.
const REVISION_1: &str = "
ALTER TABLE messages ADD COLUMN branch TEXT;
ALTER TABLE messages ADD COLUMN commit_id TEXT;
ALTER TABLE messages ADD COLUMN replaced_by INTEGER REFERENCES messages(id);
CREATE TABLE message_files(
  repo TEXT NOT NULL, path TEXT NOT NULL, message INTEGER NOT NULL REFERENCES messages(id),
  PRIMARY KEY(repo, path, message)
) STRICT, WITHOUT ROWID;
CREATE INDEX message_files_message ON message_files(message);
CREATE TABLE shown(
  agent TEXT NOT NULL, reader TEXT NOT NULL, message INTEGER NOT NULL,
  PRIMARY KEY(agent, reader, message)
) STRICT, WITHOUT ROWID;
";

#[derive(Debug)]
pub struct Message {
    pub id: i64,
    /// The id of the message that opened the thread.
    pub thread: i64,
    pub topic: String,
    pub kind: String,
    /// `None` is the person at the keyboard.
    pub author: Option<AgentId>,
    pub body: String,
    pub at: Timestamp,
    pub head: Head,
    pub replaced_by: Option<i64>,
}

impl Message {
    const COLUMNS: &str = "id, COALESCE(thread, id), topic, kind, author, body, at, branch, \
                           commit_id, replaced_by";
    const COMMIT_CHARS: usize = 8;

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            thread: row.get(1)?,
            topic: row.get(2)?,
            kind: row.get(3)?,
            author: row.get(4)?,
            body: row.get(5)?,
            at: row.get(6)?,
            head: Head { branch: row.get(7)?, commit: row.get(8)? },
            replaced_by: row.get(9)?,
        })
    }

    /// Everything but the body, on one line.
    pub fn header(&self, now: Timestamp) -> String {
        let Self { id, thread, topic, kind, author, at, head, replaced_by, .. } = self;
        let author = author.as_ref().map_or("human", AgentId::short);
        let mut line = format!("#{id} thread {thread} [{topic}/{kind}] {author}, {}", at.age(now));
        let commit = head.commit.as_ref().map(|id| &id[..Self::COMMIT_CHARS.min(id.len())]);
        match (&head.branch, commit) {
            (Some(branch), Some(commit)) => line.extend([", ", branch, "@", commit]),
            (Some(name), None) => line.extend([", ", name]),
            (None, Some(commit)) => line.extend([", ", commit]),
            (None, None) => {}
        }
        if let Some(newer) = replaced_by {
            let _ = write!(line, ", replaced by #{newer}");
        }
        line
    }
}

#[derive(Debug)]
pub struct Draft {
    /// Any message in the thread to reply to.
    pub thread: Option<i64>,
    pub topic: String,
    pub kind: Kind,
    pub body: Body,
    pub head: Head,
    /// Paths within the checkout.
    pub files: Vec<String>,
    /// The message this makes obsolete.
    pub replaces: Option<i64>,
}

/// Conditions that must all hold; `None` matches everything. Replaced messages are left out unless
/// a thread is named.
#[derive(Debug, Default)]
pub struct Filter {
    pub thread: Option<i64>,
    pub topic: Option<String>,
    /// Matched ignoring ASCII case.
    pub text: Option<String>,
    /// Path within the checkout.
    pub file: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum Outcome {
    /// Every file is now ours.
    Granted {
        /// Files newly claimed here that an agent in another worktree also holds.
        elsewhere: Vec<Holder>,
    },
    /// Nothing was claimed, because of this file.
    Held(Holder),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Holder {
    pub agent: AgentId,
    pub path: String,
    pub expires: Timestamp,
}

#[derive(Debug)]
pub struct Claim {
    pub holder: Holder,
    pub tree: String,
}

#[derive(Debug)]
pub struct Agent {
    pub id: AgentId,
    pub tree: String,
    pub seen: Timestamp,
}

#[derive(Debug)]
pub struct Unread {
    /// How many older messages were left out.
    pub omitted: u32,
    /// Oldest first, never empty.
    pub newest: Vec<Message>,
}

#[derive(Debug)]
pub struct Board {
    db: Connection,
    ttl: Duration,
}

impl Board {
    /// `ttl` is how long claims outlive their holder's last activity.
    pub fn open(path: &Path, ttl: Duration) -> Result<Self> {
        let db = match connect(path) {
            Ok(db) if is_current(&db)? => db,
            _ => create(path).with_context(|| format!("cannot open {}", path.display()))?,
        };
        Ok(Self { db, ttl })
    }

    /// Marks `agent` as active and renews its claims. Nothing is saved until [`Session::commit`].
    pub fn check_in<'b>(
        &'b mut self,
        agent: &'b AgentId,
        workspace: &'b Workspace,
    ) -> Result<Session<'b>> {
        let ttl = self.ttl;
        let slack = ttl / HEARTBEAT_FRACTION;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Timestamp::now();
        // New agents start at the end of the board.
        tx.execute(
            "INSERT INTO agents(id, repo, tree, seen, cursor)
             VALUES (?1, ?2, ?3, ?4, (SELECT COALESCE(MAX(id), 0) FROM messages))
             ON CONFLICT(id) DO UPDATE SET repo = ?2, tree = ?3, seen = ?4
             WHERE seen <= ?5 OR repo <> ?2 OR tree <> ?3",
            params![agent, workspace.repo, workspace.tree, now, now - slack],
        )?;
        tx.execute(
            "UPDATE claims SET expires = ?1 WHERE agent = ?2 AND expires > ?3 AND expires <= ?4",
            params![now + ttl, agent, now, now + ttl - slack],
        )?;
        Ok(Session { tx, agent, repo: &workspace.repo, now, ttl })
    }

    pub fn release_all(&self, agent: &AgentId) -> Result<()> {
        self.db.execute("DELETE FROM claims WHERE agent = ?1", params![agent])?;
        Ok(())
    }

    /// Releases everything `agent` holds and clears out stale records.
    pub fn check_out(&mut self, agent: &AgentId) -> Result<()> {
        let now = Timestamp::now();
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM claims WHERE agent = ?1 OR expires <= ?2", params![agent, now])?;
        tx.execute(
            "UPDATE agents SET seen = ?1 WHERE id = ?2 AND seen > ?1",
            params![now - self.ttl, agent],
        )?;
        let forgotten =
            tx.execute("DELETE FROM agents WHERE seen < ?1", params![now - FORGET_AGENTS_AFTER])?;
        if forgotten > 0 {
            tx.execute("DELETE FROM shown WHERE agent NOT IN (SELECT id FROM agents)", [])?;
        }
        Ok(tx.commit()?)
    }

    /// `author` is `None` for the person at the keyboard.
    pub fn post(&mut self, author: Option<&AgentId>, repo: &str, draft: &Draft) -> Result<i64> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(old) = draft.replaces {
            check_replaceable(&tx, author, repo, old)?;
        }
        let thread: Option<i64> = draft
            .thread
            .or(draft.replaces)
            .map(|id| {
                tx.query_row(
                    "SELECT COALESCE(thread, id) FROM messages WHERE id = ?1 AND repo = ?2",
                    params![id, repo],
                    |r| r.get(0),
                )
                .optional()?
                .with_context(|| format!("no thread {id} in this repository"))
            })
            .transpose()?;
        tx.execute(
            "INSERT INTO messages(repo, thread, topic, kind, author, body, at, branch, commit_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                repo,
                thread,
                draft.topic,
                draft.kind,
                author,
                draft.body,
                Timestamp::now(),
                draft.head.branch,
                draft.head.commit
            ],
        )?;
        let id = tx.last_insert_rowid();
        for file in &draft.files {
            tx.execute(
                "INSERT OR IGNORE INTO message_files(repo, path, message) VALUES (?1, ?2, ?3)",
                params![repo, file, id],
            )?;
        }
        if let Some(old) = draft.replaces {
            tx.execute("UPDATE messages SET replaced_by = ?1 WHERE id = ?2", params![id, old])?;
            if draft.files.is_empty() {
                tx.execute(
                    "INSERT INTO message_files(repo, path, message)
                     SELECT repo, path, ?1 FROM message_files WHERE message = ?2",
                    params![id, old],
                )?;
            }
        }
        tx.commit()?;
        Ok(id)
    }

    /// The newest `limit` matches, oldest first.
    pub fn messages(&self, repo: &str, filter: &Filter, limit: u32) -> Result<Vec<Message>> {
        let mut query = self.db.prepare(&format!(
            "SELECT {} FROM messages
             WHERE repo = ?1
               AND CASE WHEN ?2 IS NULL THEN replaced_by IS NULL ELSE ?2 IN (id, thread) END
               AND (?3 IS NULL OR topic = ?3)
               AND (?4 IS NULL OR instr(lower(body), lower(?4)))
               AND (?5 IS NULL OR id IN
                 (SELECT message FROM message_files WHERE repo = ?1 AND path = ?5))
             ORDER BY id DESC LIMIT ?6",
            Message::COLUMNS
        ))?;
        let rows = query.query_map(
            params![repo, filter.thread, filter.topic, filter.text, filter.file, limit],
            Message::from_row,
        )?;
        oldest_first(rows)
    }

    pub fn has_messages(&self, repo: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE repo = ?1)",
            params![repo],
            |r| r.get(0),
        )?)
    }

    pub fn claims(&self, repo: &str) -> Result<Vec<Claim>> {
        let mut query = self.db.prepare(
            "SELECT agent, path, expires, tree FROM claims
             WHERE repo = ?1 AND expires > ?2 ORDER BY path, tree",
        )?;
        let rows = query.query_map(params![repo, Timestamp::now()], |r| {
            Ok(Claim { holder: holder(r)?, tree: r.get(3)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Agents active in `repo` within the claim lifetime, most recent first.
    pub fn agents(&self, repo: &str) -> Result<Vec<Agent>> {
        let mut query = self.db.prepare(
            "SELECT id, tree, seen FROM agents WHERE repo = ?1 AND seen > ?2 ORDER BY seen DESC",
        )?;
        let rows = query.query_map(params![repo, Timestamp::now() - self.ttl], |r| {
            Ok(Agent { id: r.get(0)?, tree: r.get(1)?, seen: r.get(2)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Returns whether a claim was removed. Agents can remove only their own; `None`, the person
    /// at the keyboard, can remove any.
    pub fn release(&self, agent: Option<&AgentId>, target: &Target) -> Result<bool> {
        let Target { workspace: Workspace { repo, tree }, path } = target;
        let removed = self.db.execute(
            "DELETE FROM claims
             WHERE repo = ?1 AND path = ?2 AND tree = ?3 AND (?4 IS NULL OR agent = ?4)",
            params![repo, path, tree, agent],
        )?;
        Ok(removed > 0)
    }
}

/// One agent's turn at the board, holding the write lock.
#[derive(Debug)]
#[must_use = "changes are discarded unless the session is committed"]
pub struct Session<'b> {
    tx: Transaction<'b>,
    agent: &'b AgentId,
    repo: &'b str,
    now: Timestamp,
    ttl: Duration,
}

impl Session<'_> {
    /// Claims all of `targets` or none of them.
    pub fn claim(&self, targets: &[Target]) -> Result<Outcome> {
        let mut free = Vec::with_capacity(targets.len());
        for target in targets {
            match self.holder(target)? {
                Some(holder) if holder.agent != *self.agent => return Ok(Outcome::Held(holder)),
                Some(_) => {}
                None => free.push(target),
            }
        }
        let mut elsewhere = Vec::new();
        for Target { workspace: Workspace { repo, tree }, path } in free {
            self.tx.execute(
                "INSERT OR REPLACE INTO claims(repo, path, tree, agent, expires)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![repo, path, tree, self.agent, self.now + self.ttl],
            )?;
            let mut query = self.tx.prepare(
                "SELECT agent, path, expires FROM claims
                 WHERE repo = ?1 AND path = ?2 AND tree <> ?3 AND agent <> ?4 AND expires > ?5",
            )?;
            for found in query.query_map(params![repo, path, tree, self.agent, self.now], holder)? {
                elsewhere.push(found?);
            }
        }
        Ok(Outcome::Granted { elsewhere })
    }

    fn holder(&self, target: &Target) -> Result<Option<Holder>> {
        let Target { workspace: Workspace { repo, tree }, path } = target;
        Ok(self
            .tx
            .prepare(
                "SELECT agent, path, expires FROM claims
                 WHERE repo = ?1 AND path = ?2 AND tree = ?3 AND expires > ?4",
            )?
            .query_row(params![repo, path, tree, self.now], holder)
            .optional()?)
    }

    /// Returns the newest `limit` messages from others and marks everything as read.
    pub fn take_unread(&self, limit: u32) -> Result<Option<Unread>> {
        let (cursor, last): (i64, i64) = self.tx.query_row(
            "SELECT cursor, (SELECT COALESCE(MAX(id), 0) FROM messages)
             FROM agents WHERE id = ?1",
            params![self.agent],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if last <= cursor {
            return Ok(None);
        }
        self.tx
            .execute("UPDATE agents SET cursor = ?1 WHERE id = ?2", params![last, self.agent])?;

        let total: u32 = self.tx.query_row(
            "SELECT COUNT(*) FROM messages
             WHERE repo = ?1 AND id > ?2 AND author IS NOT ?3 AND replaced_by IS NULL",
            params![self.repo, cursor, self.agent],
            |r| r.get(0),
        )?;
        if total == 0 {
            return Ok(None);
        }
        let mut query = self.tx.prepare(&format!(
            "SELECT {} FROM messages
             WHERE repo = ?1 AND id > ?2 AND author IS NOT ?3 AND replaced_by IS NULL
             ORDER BY id DESC LIMIT ?4",
            Message::COLUMNS
        ))?;
        let rows =
            query.query_map(params![self.repo, cursor, self.agent, limit], Message::from_row)?;
        let newest = oldest_first(rows)?;
        for message in &newest {
            self.tx.execute(
                "INSERT OR IGNORE INTO shown(agent, reader, message)
                 SELECT DISTINCT ?1, '', message FROM message_files WHERE message = ?2",
                params![self.agent, message.id],
            )?;
        }
        Ok(Some(Unread { omitted: total.saturating_sub(limit), newest }))
    }

    /// Returns the newest `limit` messages from others about `target` that `reader` has not been
    /// shown, and marks them all as shown. `reader` is the subagent, if any.
    pub fn take_notes_about(
        &self,
        target: &Target,
        reader: Option<&str>,
        limit: u32,
    ) -> Result<Option<Unread>> {
        let Target { workspace: Workspace { repo, .. }, path } = target;
        let reader = reader.unwrap_or_default();
        let mut query = self.tx.prepare(&format!(
            "SELECT {} FROM messages
             WHERE id IN (SELECT message FROM message_files WHERE repo = ?1 AND path = ?2)
               AND author IS NOT ?3 AND replaced_by IS NULL
               AND id NOT IN (SELECT message FROM shown WHERE agent = ?3 AND reader = ?4)
             ORDER BY id DESC",
            Message::COLUMNS
        ))?;
        let rows = query.query_map(params![repo, path, self.agent, reader], Message::from_row)?;
        let mut newest = oldest_first(rows)?;
        if newest.is_empty() {
            return Ok(None);
        }
        for message in &newest {
            self.tx.execute(
                "INSERT INTO shown(agent, reader, message) VALUES (?1, ?2, ?3)",
                params![self.agent, reader, message.id],
            )?;
        }
        let omitted = newest.len().saturating_sub(limit as usize);
        newest.drain(..omitted);
        Ok(Some(Unread { omitted: u32::try_from(omitted)?, newest }))
    }

    pub fn commit(self) -> Result<()> {
        Ok(self.tx.commit()?)
    }
}

/// Fails if the file does not exist.
fn connect(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = Connection::open_with_flags(path, flags)?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    db.pragma_update(None, "synchronous", "normal")?;
    Ok(db)
}

fn schema_version(db: &Connection) -> rusqlite::Result<i64> {
    db.pragma_query_value(None, "user_version", |r| r.get(0))
}

fn schema_revision(db: &Connection) -> rusqlite::Result<i64> {
    db.pragma_query_value(None, "application_id", |r| r.get(0))
}

fn is_current(db: &Connection) -> rusqlite::Result<bool> {
    Ok(schema_version(db)? == SCHEMA_VERSION && schema_revision(db)? >= SCHEMA_REVISION)
}

fn check_replaceable(
    tx: &Transaction<'_>,
    author: Option<&AgentId>,
    repo: &str,
    id: i64,
) -> Result<()> {
    let (by, replaced_by): (Option<AgentId>, Option<i64>) = tx
        .query_row(
            "SELECT author, replaced_by FROM messages WHERE id = ?1 AND repo = ?2",
            params![id, repo],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .with_context(|| format!("no message {id} in this repository"))?;
    if let Some(newer) = replaced_by {
        bail!("#{id} was already replaced by #{newer}");
    }
    ensure!(by.is_some() || author.is_none(), "#{id} is from the user; only they can replace it");
    Ok(())
}

fn create(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        private_dir().create(dir)?;
    }
    // Closing a second handle on the database itself would drop SQLite's own locks.
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock = private_file(Path::new(&lock_path))?;
    lock.lock()?;

    if !path.try_exists()? {
        private_file(path)?;
    }
    let mut db = connect(path)?;
    let found = schema_version(&db)?;
    if found == 0 {
        db.pragma_update(None, "journal_mode", "wal")?;
        let tx = db.transaction()?;
        tx.execute_batch(SCHEMA)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
    } else {
        ensure!(
            found == SCHEMA_VERSION,
            "its format is version {found}, but this agentboard uses version {SCHEMA_VERSION}"
        );
    }
    if schema_revision(&db)? < SCHEMA_REVISION {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(REVISION_1)?;
        tx.pragma_update(None, "application_id", SCHEMA_REVISION)?;
        tx.commit()?;
    }
    Ok(db)
}

fn private_dir() -> DirBuilder {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn holder(row: &Row<'_>) -> rusqlite::Result<Holder> {
    Ok(Holder { agent: row.get(0)?, path: row.get(1)?, expires: row.get(2)? })
}

fn oldest_first(
    newest_first: impl Iterator<Item = rusqlite::Result<Message>>,
) -> Result<Vec<Message>> {
    let mut messages = newest_first.collect::<Result<Vec<_>, _>>()?;
    messages.reverse();
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_mins(15);

    fn open() -> (tempfile::TempDir, Board) {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::open(&dir.path().join("board.db"), TTL).unwrap();
        (dir, board)
    }

    fn agent(name: &str) -> AgentId {
        name.to_owned().into()
    }

    fn target(path: &str) -> Target {
        let workspace = Workspace { repo: "/r/.git".into(), tree: "/r".into() };
        Target { workspace, path: path.into() }
    }

    fn claim(board: &mut Board, agent: &AgentId, targets: &[Target]) -> Outcome {
        let session = board.check_in(agent, &targets[0].workspace).unwrap();
        let outcome = session.claim(targets).unwrap();
        session.commit().unwrap();
        outcome
    }

    #[test]
    fn repeating_an_edit_writes_nothing_until_renewal_is_due() {
        let (_dir, mut board) = open();
        let writes = |board: &mut Board| {
            let before = board.db.total_changes();
            let outcome = claim(board, &agent("one"), &[target("a.rs")]);
            assert_eq!(outcome, Outcome::Granted { elsewhere: vec![] });
            board.db.total_changes() - before
        };
        assert_eq!(writes(&mut board), 2);
        assert_eq!(writes(&mut board), 0);

        board
            .db
            .execute_batch(
                "UPDATE agents SET seen = seen - 120000;
                 UPDATE claims SET expires = expires - 120000;",
            )
            .unwrap();
        assert_eq!(writes(&mut board), 2);
        let left = board.claims("/r/.git").unwrap()[0].holder.expires.since(Timestamp::now());
        assert!(left + Duration::from_secs(5) > TTL, "{left:?}");
    }

    #[test]
    fn an_uncommitted_session_leaves_no_trace() {
        let (_dir, mut board) = open();
        let (agent, target) = (agent("one"), target("a.rs"));
        let session = board.check_in(&agent, &target.workspace).unwrap();
        let _ = session.claim(std::slice::from_ref(&target)).unwrap();
        drop(session);
        assert!(board.claims("/r/.git").unwrap().is_empty());
        assert!(board.agents("/r/.git").unwrap().is_empty());
    }

    #[test]
    fn several_files_are_claimed_together_or_not_at_all() {
        let (_dir, mut board) = open();
        let _ = claim(&mut board, &agent("one"), &[target("b.rs")]);
        let outcome = claim(&mut board, &agent("two"), &[target("a.rs"), target("b.rs")]);
        assert!(matches!(outcome, Outcome::Held(h) if h.path == "b.rs"));
        assert_eq!(board.claims("/r/.git").unwrap().len(), 1);
    }

    #[test]
    fn checking_out_clears_expired_claims_but_keeps_the_read_position() {
        let (_dir, mut board) = open();
        let (one, two) = (agent("one"), agent("two"));
        let _ = claim(&mut board, &one, &[target("a.rs")]);
        let _ = claim(&mut board, &two, &[target("b.rs")]);
        board.db.execute("UPDATE claims SET expires = 0 WHERE agent = 'two'", []).unwrap();
        board.check_out(&one).unwrap();

        let count = |table| -> i64 {
            board.db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
        };
        assert_eq!((count("claims"), count("agents")), (0, 2));
        assert_eq!(board.agents("/r/.git").unwrap().len(), 1);
    }

    #[test]
    fn a_board_from_before_file_notes_is_upgraded_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.db");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(SCHEMA).unwrap();
        old.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
        let old_insert = "INSERT INTO messages(repo, thread, topic, kind, author, body, at)
                          VALUES ('/r/.git', NULL, 't', 'note', NULL, 'old', 0)";
        old.execute(old_insert, []).unwrap();

        let boards: Vec<_> = std::thread::scope(|scope| {
            let openers: Vec<_> = (0..8).map(|_| scope.spawn(|| Board::open(&path, TTL))).collect();
            openers.into_iter().map(|o| o.join().unwrap().unwrap()).collect()
        });
        old.execute(old_insert, []).unwrap();
        let notes = boards[0].messages("/r/.git", &Filter::default(), 9).unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].head, Head::default());
    }

    #[test]
    fn a_newer_format_is_refused_untouched() {
        let (dir, board) = open();
        board.db.pragma_update(None, "user_version", 99).unwrap();
        let err = Board::open(&dir.path().join("board.db"), TTL).unwrap_err();
        assert!(format!("{err:#}").contains("version 99"), "{err:#}");
    }
}
